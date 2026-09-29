//! Relay balance checkpoints inside the venue's `aggregate3` batch.
//!
//! The venue's `EvmReader` already issues one pinned `eth_call` per trigger
//! block; this reader adds `getEthBalance(wallet)` (a `Multicall3` helper)
//! and `balanceOf(wallet)` for every tracked `(wallet, asset)` and turns the
//! results into `BalanceObserved` checkpoints whose [`ChainPoint`] is the
//! trigger block. `pinned` is whatever the dispatcher reports: when the node
//! refused the pinned call and the batch ran at `latest`, the checkpoint
//! says so and the state marks the holding unverifiable instead of trusting
//! a balance of unknown provenance.
//!
//! A failed sub-call, undecodable return data or an asset without usable
//! metadata never produces a zero balance — it produces a coverage gap.

use super::derive::{to_evm, u256_to_raw};
use crate::chain::TrackedSet;
use alloy::{
    primitives::{Address as EvmAddress, U256},
    providers::bindings::IMulticall3::{getEthBalanceCall, Call3, Result as MulticallResult},
    sol_types::{SolCall, SolValue},
};
use anyhow::{bail, Result};
use evm::native_multicall::NativeMulticallReader;
use evm_types::erc20::ERC20Mock::balanceOfCall;
use rengine_types::{
    evm::MulticallPluginConfig,
    relay::{
        AssetRef, AssetRegistry, BalanceCheckpoint, ChainPoint, ConversionError, CoverageGap,
        CoverageScope, GapKind, HoldingKey, ObservationSource, RelayAction,
    },
    Action, Timestamp,
};

/// One holding in batch order with its alloy-typed addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BatchEntry {
    pub(crate) key: HoldingKey,
    pub(crate) wallet: EvmAddress,
    /// `None` for the native asset.
    pub(crate) token: Option<EvmAddress>,
}

/// Holdings in batch order plus the ones that cannot be queried because a
/// wallet or token is not an EVM address. Both `requests` and
/// `handle_at_block` derive their layout from this, so results always line
/// up with their holding.
pub(crate) fn batch_plan(tracked: &TrackedSet) -> (Vec<BatchEntry>, Vec<HoldingKey>) {
    let mut plan = Vec::new();
    let mut skipped = Vec::new();
    for key in tracked.holdings() {
        let wallet = to_evm(&key.wallet);
        let token = match &key.asset.asset {
            AssetRef::Native => Some(None),
            AssetRef::Token(address) => to_evm(address).map(Some),
        };
        match (wallet, token) {
            (Some(wallet), Some(token)) => plan.push(BatchEntry { key, wallet, token }),
            _ => skipped.push(key),
        }
    }
    (plan, skipped)
}

/// Decode one batch of results into `BalanceObserved` / `CoverageGap`
/// actions at the explicit chain point `at`.
pub(crate) fn decode_balance_results(
    plan: &[BatchEntry],
    skipped: &[HoldingKey],
    registry: &AssetRegistry,
    at: &ChainPoint,
    results: &[MulticallResult],
    now: Timestamp,
) -> Result<Vec<Action>> {
    if results.len() != plan.len() {
        bail!(
            "relay balance multicall: {} results for {} calls",
            results.len(),
            plan.len()
        );
    }
    let gap = |scope: CoverageScope, kind: GapKind, detail: String| {
        Action::Relay(RelayAction::CoverageGap(CoverageGap::new(
            scope, kind, detail, now,
        )))
    };
    let mut actions = Vec::with_capacity(plan.len() + skipped.len());
    for key in skipped {
        actions.push(gap(
            CoverageScope::Holding(key.clone()),
            GapKind::Other,
            format!("{key}: wallet or token is not an evm address; balance not queried"),
        ));
    }
    for (entry, result) in plan.iter().zip(results) {
        let key = &entry.key;
        if !result.success {
            rengine_metrics::counters::increment_counter(format!(
                "relay|{}|multicall_subcall|error",
                key.chain_id()
            ));
            actions.push(gap(
                CoverageScope::Holding(key.clone()),
                GapKind::RpcError,
                format!(
                    "{key}: multicall sub-call failed ({} bytes of revert data); balance not recorded",
                    result.returnData.len()
                ),
            ));
            continue;
        }
        let Ok(value) = U256::abi_decode(&result.returnData) else {
            rengine_metrics::counters::increment_counter(format!(
                "relay|{}|multicall_subcall|decode_error",
                key.chain_id()
            ));
            actions.push(gap(
                CoverageScope::Holding(key.clone()),
                GapKind::RpcError,
                format!(
                    "{key}: sub-call returned {} bytes, not a uint256; balance not recorded",
                    result.returnData.len()
                ),
            ));
            continue;
        };
        rengine_metrics::counters::increment_counter(format!(
            "relay|{}|multicall_subcall|ok",
            key.chain_id()
        ));
        match registry.convert(&key.asset, &u256_to_raw(value)) {
            Ok(balance) => actions.push(Action::Relay(RelayAction::BalanceObserved(
                BalanceCheckpoint {
                    key: key.clone(),
                    balance,
                    at: at.clone(),
                    observed_at: now,
                    source: ObservationSource::EvmMulticall,
                },
            ))),
            Err(ConversionError::Unsupported { id, reason }) => actions.push(gap(
                CoverageScope::Asset(id),
                GapKind::UnsupportedAsset,
                format!("{key}: {reason}; balance not recorded"),
            )),
            Err(ConversionError::Amount { id, source }) => actions.push(gap(
                CoverageScope::Holding(key.clone()),
                GapKind::AccountingError,
                format!("{id}: {source}; balance not recorded"),
            )),
        }
    }
    Ok(actions)
}

/// Native multicall reader registered on the venue's `EvmReaderHandler`.
/// Emits `Action::Relay(RelayAction::BalanceObserved(..))` for every tracked
/// (wallet, asset) with the trigger block as the explicit observation
/// boundary (`ChainPoint { number: block, pinned }`).
pub struct RelayBalanceMulticall {
    multicall_address: EvmAddress,
    tracked: TrackedSet,
    every_x_block: u64,
}

impl RelayBalanceMulticall {
    pub const fn new(
        multicall_address: EvmAddress,
        tracked: TrackedSet,
        every_x_block: u64,
    ) -> Self {
        Self {
            multicall_address,
            tracked,
            every_x_block,
        }
    }
}

impl NativeMulticallReader for RelayBalanceMulticall {
    fn config(&self) -> MulticallPluginConfig {
        MulticallPluginConfig {
            every_x_block: self.every_x_block,
        }
    }

    fn requests(&self) -> Vec<Call3> {
        let (plan, _) = batch_plan(&self.tracked);
        plan.iter()
            .map(|entry| match entry.token {
                None => Call3 {
                    target: self.multicall_address,
                    allowFailure: true,
                    callData: getEthBalanceCall { addr: entry.wallet }.abi_encode().into(),
                },
                Some(token) => Call3 {
                    target: token,
                    allowFailure: true,
                    callData: balanceOfCall {
                        account: entry.wallet,
                    }
                    .abi_encode()
                    .into(),
                },
            })
            .collect()
    }

    fn handle(&self, _results: &[MulticallResult]) -> Result<Vec<Action>> {
        bail!(
            "RelayBalanceMulticall needs the block-aware handle_at_block: a balance without an \
             explicit chain point cannot anchor a reconciliation"
        )
    }

    fn handle_at_block(
        &self,
        block_number: u64,
        pinned: bool,
        results: &[MulticallResult],
    ) -> Result<Vec<Action>> {
        let (plan, skipped) = batch_plan(&self.tracked);
        decode_balance_results(
            &plan,
            &skipped,
            &self.tracked.registry,
            &ChainPoint {
                number: block_number,
                pinned,
                hash: None,
            },
            results,
            Timestamp::now(),
        )
    }
}
