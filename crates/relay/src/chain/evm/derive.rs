//! Pure derivation of Relay execution evidence from decoded EVM RPC payloads.
//!
//! Nothing in here talks to a node. Inputs are `alloy` RPC types (the
//! transaction, its receipt, the block timestamp and — when available — a
//! call trace) plus the [`TrackedSet`]; the output is the
//! [`ExecutionEvidence`] the tracker turns into `Action::Relay`. Keeping the
//! derivation side-effect free is what makes it testable without a node.
//!
//! Movement rules (one movement per tracked side, exact amounts through the
//! registry, never a default decimal):
//!
//! * gas fee — `gas_used × effective_gas_price` (+ EIP-4844 blob fee, + the
//!   OP-stack `l1Fee` when the raw receipt carries one), debited from the
//!   sender on success **and** failure;
//! * ERC-20 `Transfer(address,address,uint256)` logs of successful
//!   transactions, keyed by the receipt log index;
//! * the top-level call value of successful transactions;
//! * internal native transfers from a `callTracer` frame tree or from
//!   parity-style flat traces, keyed by the frame's trace path (`"0.2.1"`).
//!   Reverted frames (and everything beneath them), zero values and frame
//!   types that cannot move value (`DELEGATECALL`, `STATICCALL`,
//!   `CALLCODE`) are skipped.
//!
//! Failed transactions contribute only their gas fee. A wallet paying itself
//! nets to zero and records nothing. When one transfer moves value between
//! two *different* tracked wallets both sides are recorded: the wallet is
//! part of [`MovementId`], so the debit and the credit share the position
//! without colliding.
//!
//! A missing trace is reported at the right width: when no execution on the
//! chain can be traced (`TraceEvidence::Unsupported`) the execution and
//! every tracked wallet get a `TraceUnavailable` gap; when only this trace
//! call failed (`TraceEvidence::Unavailable`) the gap stays on the execution.

use crate::chain::{ExecutionEvidence, TrackedSet};
use alloy::{
    consensus::Transaction as TransactionTrait,
    primitives::{Address as EvmAddress, B256, U256},
    rpc::types::{
        trace::{
            geth::CallFrame,
            parity::{Action as TraceAction, CallType, LocalizedTransactionTrace, TraceOutput},
        },
        Log, Transaction, TransactionReceipt,
    },
    sol_types::SolEvent,
};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{TimeZone, Utc};
use evm_types::erc20::ERC20Mock::Transfer;
use rengine_types::{
    relay::{
        Address, Amount, AssetId, ChainId, ConversionError, CoverageGap, CoverageScope,
        EvidenceGap, Execution, ExecutionFee, ExecutionId, ExecutionStatus, Finality, GapKind,
        Movement, MovementId, MovementKind, MovementSource, RawUnits, TxId, VmKind, WalletKey,
    },
    Timestamp,
};
use serde_json::Value;
use std::collections::BTreeSet;

/// Canonical Relay address of an alloy address (20 bytes, always valid).
pub(crate) fn from_evm(address: EvmAddress) -> Address {
    Address::from_bytes(VmKind::Evm, address.as_slice()).expect("an evm address is 20 bytes")
}

/// Alloy address of a canonical Relay address; `None` for non-EVM addresses.
pub(crate) fn to_evm(address: &Address) -> Option<EvmAddress> {
    (address.vm() == VmKind::Evm).then(|| EvmAddress::from_slice(&address.to_bytes()))
}

/// Exact base units of a `uint256` word.
pub(crate) fn u256_to_raw(value: U256) -> RawUnits {
    RawUnits::from_be_bytes(&value.to_be_bytes::<32>())
}

/// Chain-native transaction id of a 32-byte hash.
pub(crate) fn tx_id(hash: B256) -> Result<TxId> {
    TxId::evm(&hash.to_string()).map_err(|err| anyhow!("{err}"))
}

/// Block header `timestamp` (unix seconds) as an engine timestamp.
pub(crate) fn unix_to_timestamp(seconds: u64) -> Option<Timestamp> {
    i64::try_from(seconds)
        .ok()
        .and_then(|secs| Utc.timestamp_opt(secs, 0).single())
        .map(Timestamp::from)
}

/// `Final` once `head - block` reaches the configured confirmations.
pub(crate) const fn finality_for(block: u64, head: u64, required_confirmations: u64) -> Finality {
    let confirmations = head.saturating_sub(block);
    if confirmations >= required_confirmations {
        Finality::Final
    } else {
        Finality::Pending { confirmations }
    }
}

/// OP-stack L1 data fee from the raw `eth_getTransactionReceipt` JSON
/// (`l1Fee`, hex quantity). `None` when the chain does not report one.
pub(crate) fn l1_fee_from_receipt_json(receipt: &Value) -> Result<Option<RawUnits>> {
    match receipt.get("l1Fee") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => RawUnits::parse_hex(text)
            .map(Some)
            .map_err(|err| anyhow!("receipt l1Fee `{text}`: {err}")),
        Some(other) => bail!("receipt l1Fee has an unexpected JSON type: {other}"),
    }
}

/// Exact fee paid by the sender: execution gas, plus blob gas for EIP-4844
/// transactions, plus the L1 data fee where the chain reports one. All
/// arithmetic is checked `uint256`; nothing is truncated.
pub(crate) fn execution_fee_raw(
    gas_used: u64,
    effective_gas_price: u128,
    blob: Option<(u64, u128)>,
    l1_fee: Option<&RawUnits>,
) -> Result<RawUnits> {
    let mut total = U256::from(gas_used)
        .checked_mul(U256::from(effective_gas_price))
        .context("gas fee overflows uint256")?;
    if let Some((blob_gas_used, blob_gas_price)) = blob {
        let blob_fee = U256::from(blob_gas_used)
            .checked_mul(U256::from(blob_gas_price))
            .context("blob fee overflows uint256")?;
        total = total
            .checked_add(blob_fee)
            .context("fee overflows uint256")?;
    }
    if let Some(l1_fee) = l1_fee {
        let l1_fee = U256::from_str_radix(l1_fee.digits(), 10)
            .map_err(|err| anyhow!("l1Fee {l1_fee} does not fit uint256: {err}"))?;
        total = total.checked_add(l1_fee).context("fee overflows uint256")?;
    }
    Ok(u256_to_raw(total))
}

/// Where the reader got (or failed to get) internal-call evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TraceEvidence {
    /// Deliberately outside the requested observation scope.
    Disabled,
    /// `debug_traceTransaction` with the `callTracer`: the root frame.
    CallTracer(Box<CallFrame>),
    /// Parity-style flat traces (`trace_transaction`).
    Flat(Vec<LocalizedTransactionTrace>),
    /// No execution on this chain gets a trace: tracing is off or the
    /// endpoint does not offer any of the configured trace methods. Flags
    /// the execution *and* every tracked wallet (once per chain).
    Unsupported { detail: String },
    /// This one trace call failed or was declined (missing historical
    /// state, timeout, gated call); internal native transfers of this
    /// execution are unknown. Flags only the execution — the next execution
    /// asks again.
    Unavailable { detail: String },
    /// Not attempted because the transaction failed: a reverted transaction
    /// moves nothing besides gas, so no trace is needed.
    NotAttempted,
}

/// Everything the reader fetched for one transaction.
pub(crate) struct ExecutionInputs<'a> {
    pub(crate) chain_id: ChainId,
    pub(crate) tx: &'a Transaction,
    pub(crate) receipt: &'a TransactionReceipt,
    /// OP-stack `l1Fee` from the raw receipt JSON, already decoded.
    pub(crate) l1_fee: Option<RawUnits>,
    /// `timestamp` of the including block header, unix seconds.
    pub(crate) block_timestamp: Option<u64>,
    /// Latest block number, for finality.
    pub(crate) head: u64,
    pub(crate) finality_confirmations: u64,
    pub(crate) trace: TraceEvidence,
    pub(crate) now: Timestamp,
}

/// Turn one mined transaction into an execution plus the movements of the
/// tracked wallets. Never guesses: anything that cannot be converted or
/// represented becomes an evidence / coverage gap.
pub(crate) fn derive_execution(
    inputs: ExecutionInputs<'_>,
    tracked: &TrackedSet,
) -> Result<ExecutionEvidence> {
    let ExecutionInputs {
        chain_id,
        tx,
        receipt,
        l1_fee,
        block_timestamp,
        head,
        finality_confirmations,
        trace,
        now,
    } = inputs;

    let block = receipt
        .block_number
        .context("receipt carries no block number: the transaction is still pending")?;
    if let Some(tx_block) = tx.block_number {
        if tx_block != block {
            bail!("transaction reports block {tx_block} but its receipt block {block}: re-fetch");
        }
    }
    if matches!((tx.block_hash, receipt.block_hash), (Some(a), Some(b)) if a != b) {
        bail!("transaction and receipt report different block hashes: re-fetch");
    }
    let id = ExecutionId {
        chain_id,
        tx: tx_id(receipt.transaction_hash)?,
    };
    let status = if receipt.status() {
        ExecutionStatus::Success
    } else {
        ExecutionStatus::Failed
    };
    let payer = tx.inner.signer();

    let mut sink = MovementSink::new(id.clone(), chain_id, block, tracked, now);

    // Gas is paid whether or not the transaction succeeded.
    let fee_raw = execution_fee_raw(
        receipt.gas_used,
        receipt.effective_gas_price,
        receipt.blob_gas_used.zip(receipt.blob_gas_price),
        l1_fee.as_ref(),
    )?;
    let fee = sink.gas_fee(payer, &fee_raw);

    if status == ExecutionStatus::Success {
        for log in receipt.inner.logs() {
            sink.transfer_log(log);
        }
        let value = tx.value();
        if !value.is_zero() {
            let native = sink.native();
            sink.transfer(
                MovementSource::EvmCallValue,
                native,
                payer,
                tx.to().or(receipt.contract_address),
                &u256_to_raw(value),
                MovementKind::Transfer,
            );
        }
        match &trace {
            TraceEvidence::Disabled => {}
            TraceEvidence::CallTracer(root) => sink.walk_call_frame(root),
            TraceEvidence::Flat(traces) => sink.walk_flat_traces(traces),
            TraceEvidence::Unsupported { detail } => sink.trace_unsupported(detail),
            TraceEvidence::Unavailable { detail } => sink.trace_unavailable(detail),
            TraceEvidence::NotAttempted => sink.trace_unavailable("trace not attempted"),
        }
    }

    let (movements, gaps, coverage) = sink.finish();
    let execution = Execution {
        block_hash: receipt.block_hash.map(|hash| hash.to_string().into()),
        id,
        block,
        timestamp: block_timestamp.and_then(unix_to_timestamp),
        status,
        fee,
        fee_included_in_movements: false,
        finality: finality_for(block, head, finality_confirmations),
        order_refs: BTreeSet::new(),
        roles: BTreeSet::new(),
        discovered_via: BTreeSet::new(),
        gaps,
    };
    Ok(ExecutionEvidence {
        execution,
        movements,
        gaps: coverage,
    })
}

/// Frame types that actually move the reported `value`. `DELEGATECALL`
/// frames inherit the parent's value in `callTracer` output without moving
/// it, `STATICCALL` cannot carry value and `CALLCODE` runs in the caller's
/// own balance context.
fn frame_type_moves_value(typ: &str) -> bool {
    ["CALL", "CREATE", "CREATE2", "SELFDESTRUCT"]
        .iter()
        .any(|moving| typ.eq_ignore_ascii_case(moving))
}

/// `[0, 2, 1]` → `"0.2.1"`.
fn join_path(path: &[usize]) -> String {
    path.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// Collects movements and gaps for one execution.
struct MovementSink<'a> {
    execution: ExecutionId,
    chain_id: ChainId,
    block: u64,
    tracked: &'a TrackedSet,
    now: Timestamp,
    movements: Vec<Movement>,
    evidence: BTreeSet<EvidenceGap>,
    coverage: Vec<CoverageGap>,
}

impl<'a> MovementSink<'a> {
    const fn new(
        execution: ExecutionId,
        chain_id: ChainId,
        block: u64,
        tracked: &'a TrackedSet,
        now: Timestamp,
    ) -> Self {
        Self {
            execution,
            chain_id,
            block,
            tracked,
            now,
            movements: Vec::new(),
            evidence: BTreeSet::new(),
            coverage: Vec::new(),
        }
    }

    fn finish(self) -> (Vec<Movement>, BTreeSet<EvidenceGap>, Vec<CoverageGap>) {
        (self.movements, self.evidence, self.coverage)
    }

    const fn native(&self) -> AssetId {
        AssetId::native(self.chain_id)
    }

    /// The canonical address when `address` is a tracked wallet.
    fn tracked_party(&self, address: EvmAddress) -> Option<Address> {
        let address = from_evm(address);
        self.tracked.is_tracked(&address).then_some(address)
    }

    fn push(
        &mut self,
        source: MovementSource,
        wallet: Address,
        asset: AssetId,
        delta: Amount,
        kind: MovementKind,
        counterparty: Option<Address>,
    ) {
        self.movements.push(Movement {
            id: MovementId {
                execution: self.execution.clone(),
                source,
                wallet: wallet.clone(),
            },
            wallet,
            asset,
            delta,
            kind,
            counterparty,
            block: self.block,
            pre_baseline: false,
        });
    }

    fn accounting_error(&mut self, detail: String) {
        self.evidence.insert(EvidenceGap::Other {
            detail: detail.clone().into(),
        });
        self.coverage.push(CoverageGap::new(
            CoverageScope::Execution(self.execution.clone()),
            GapKind::AccountingError,
            detail,
            self.now,
        ));
    }

    /// Exact conversion through the registry; failures become gaps and
    /// `None` (never a zero or default-scaled amount).
    fn convert(&mut self, asset: &AssetId, raw: &RawUnits, what: &str) -> Option<Amount> {
        match self.tracked.registry.convert(asset, raw) {
            Ok(amount) => Some(amount),
            Err(ConversionError::Unsupported { id, reason }) => {
                self.evidence
                    .insert(EvidenceGap::UnsupportedAsset { asset: id.clone() });
                self.coverage.push(CoverageGap::new(
                    CoverageScope::Asset(id),
                    GapKind::UnsupportedAsset,
                    format!("{what}: {reason}; movement not recorded"),
                    self.now,
                ));
                None
            }
            Err(ConversionError::Amount { id, source }) => {
                self.accounting_error(format!("{what}: {id}: {source}; movement not recorded"));
                None
            }
        }
    }

    /// Gas fee of the execution; a fee movement when the payer is tracked.
    fn gas_fee(&mut self, payer: EvmAddress, raw: &RawUnits) -> Option<ExecutionFee> {
        let native = self.native();
        let amount = self.convert(&native, raw, "gas fee")?;
        if let Some(wallet) = self.tracked_party(payer) {
            match amount.checked_neg() {
                Ok(delta) => self.push(
                    MovementSource::EvmGasFee,
                    wallet,
                    native.clone(),
                    delta,
                    MovementKind::Fee,
                    None,
                ),
                Err(err) => self.accounting_error(format!("gas fee: {err}")),
            }
        }
        Some(ExecutionFee {
            payer: from_evm(payer),
            asset: native,
            amount,
        })
    }

    /// `raw` units of `asset` moving `from → to`: one movement per tracked
    /// side.
    fn transfer(
        &mut self,
        source: MovementSource,
        asset: AssetId,
        from: EvmAddress,
        to: Option<EvmAddress>,
        raw: &RawUnits,
        kind: MovementKind,
    ) {
        let debit = self.tracked_party(from);
        let credit = to.and_then(|to| self.tracked_party(to));
        if raw.is_zero() || (debit.is_none() && credit.is_none()) {
            return;
        }
        if debit.is_some() && debit == credit {
            // A wallet paying itself nets to zero; there is nothing to record.
            return;
        }
        let what = format!("{source} {asset}");
        let Some(amount) = self.convert(&asset, raw, &what) else {
            return;
        };
        let negated = match amount.checked_neg() {
            Ok(negated) => negated,
            Err(err) => {
                self.accounting_error(format!("{what}: {err}"));
                return;
            }
        };
        match (debit, credit) {
            (None, None) => {}
            (Some(wallet), None) => {
                self.push(source, wallet, asset, negated, kind, to.map(from_evm));
            }
            (None, Some(wallet)) => {
                self.push(source, wallet, asset, amount, kind, Some(from_evm(from)));
            }
            (Some(debited), Some(credited)) => {
                // Both sides are tracked: two movements at the same position,
                // distinguished by the wallet in their ids.
                self.push(
                    source.clone(),
                    debited.clone(),
                    asset.clone(),
                    negated,
                    kind,
                    Some(credited.clone()),
                );
                self.push(source, credited, asset, amount, kind, Some(debited));
            }
        }
    }

    /// ERC-20 `Transfer` log → token movement(s). Non-fungible look-alikes
    /// (ERC-721 `Transfer` has four topics) and undecodable payloads that
    /// touch a tracked wallet are reported as unsupported protocol evidence.
    fn transfer_log(&mut self, log: &Log) {
        if log.removed {
            return;
        }
        let topics = log.topics();
        if topics.first() != Some(&Transfer::SIGNATURE_HASH) {
            return;
        }
        let Some(log_index) = log.log_index else {
            self.evidence.insert(EvidenceGap::Other {
                detail: "receipt log without logIndex: transfer skipped".into(),
            });
            return;
        };
        let touches_tracked = topics
            .iter()
            .skip(1)
            .any(|topic| self.tracked_party(EvmAddress::from_word(*topic)).is_some());
        if topics.len() != 3 {
            if touches_tracked {
                self.evidence.insert(EvidenceGap::UnsupportedProtocol {
                    detail: format!(
                        "log {log_index}: Transfer with {} topics (erc721-style) is not a \
                         fungible transfer",
                        topics.len()
                    )
                    .into(),
                });
            }
            return;
        }
        let transfer = match Transfer::decode_raw_log(topics.iter().copied(), &log.data().data) {
            Ok(transfer) => transfer,
            Err(err) => {
                if touches_tracked {
                    self.evidence.insert(EvidenceGap::UnsupportedProtocol {
                        detail: format!("log {log_index}: undecodable erc20 Transfer: {err}")
                            .into(),
                    });
                }
                return;
            }
        };
        let token = AssetId::token(self.chain_id, from_evm(log.address()));
        self.transfer(
            MovementSource::EvmLog { log_index },
            token,
            transfer.from,
            Some(transfer.to),
            &u256_to_raw(transfer.value),
            MovementKind::Transfer,
        );
    }

    /// Internal native transfers of a `callTracer` tree. The root frame is
    /// the top-level call (already recorded as `EvmCallValue`); children are
    /// addressed by their index path.
    fn walk_call_frame(&mut self, root: &CallFrame) {
        let mut path = Vec::new();
        for (index, child) in root.calls.iter().enumerate() {
            path.push(index);
            self.visit_frame(child, &mut path);
            path.pop();
        }
    }

    fn visit_frame(&mut self, frame: &CallFrame, path: &mut Vec<usize>) {
        if frame.error.is_some() || frame.revert_reason.is_some() {
            // Everything beneath a reverted frame was rolled back too.
            return;
        }
        if frame_type_moves_value(&frame.typ) {
            if let Some(value) = frame.value.filter(|value| !value.is_zero()) {
                let native = self.native();
                self.transfer(
                    MovementSource::EvmInternalCall {
                        trace_path: join_path(path).into(),
                    },
                    native,
                    frame.from,
                    frame.to,
                    &u256_to_raw(value),
                    MovementKind::Transfer,
                );
            }
        }
        for (index, child) in frame.calls.iter().enumerate() {
            path.push(index);
            self.visit_frame(child, path);
            path.pop();
        }
    }

    /// Same as [`Self::walk_call_frame`] for parity-style flat traces, whose
    /// `trace_address` is the index path directly.
    fn walk_flat_traces(&mut self, traces: &[LocalizedTransactionTrace]) {
        let reverted: Vec<&[usize]> = traces
            .iter()
            .filter(|localized| localized.trace.error.is_some())
            .map(|localized| localized.trace.trace_address.as_slice())
            .collect();
        for localized in traces {
            let trace = &localized.trace;
            if trace.trace_address.is_empty()
                || reverted
                    .iter()
                    .any(|prefix| trace.trace_address.starts_with(prefix))
            {
                continue;
            }
            let (from, to, value) = match &trace.action {
                TraceAction::Call(call) if call.call_type == CallType::Call => {
                    (call.from, Some(call.to), call.value)
                }
                TraceAction::Create(create) => (
                    create.from,
                    trace
                        .result
                        .as_ref()
                        .and_then(TraceOutput::created_contract),
                    create.value,
                ),
                TraceAction::Selfdestruct(destroyed) => (
                    destroyed.address,
                    Some(destroyed.refund_address),
                    destroyed.balance,
                ),
                TraceAction::Call(_) | TraceAction::Reward(_) => continue,
            };
            if value.is_zero() {
                continue;
            }
            let native = self.native();
            self.transfer(
                MovementSource::EvmInternalCall {
                    trace_path: join_path(&trace.trace_address).into(),
                },
                native,
                from,
                to,
                &u256_to_raw(value),
                MovementKind::Transfer,
            );
        }
    }

    /// Internal native transfers of this execution could not be read because
    /// this one trace call failed or was declined: flag the execution only.
    /// The next execution asks the node again, so no wallet-wide gap is
    /// raised.
    fn trace_unavailable(&mut self, detail: &str) {
        self.evidence.insert(EvidenceGap::TraceUnavailable);
        self.coverage.push(CoverageGap::new(
            CoverageScope::Execution(self.execution.clone()),
            GapKind::TraceUnavailable,
            format!("internal native transfers of this execution not readable: {detail}"),
            self.now,
        ));
    }

    /// No execution on this chain gets a trace (tracing is off or the node
    /// does not offer the method): flag the execution and every tracked
    /// wallet on the chain (the reader dedupes the wallet gaps to once per
    /// chain).
    fn trace_unsupported(&mut self, detail: &str) {
        self.evidence.insert(EvidenceGap::TraceUnavailable);
        let tracked: &'a TrackedSet = self.tracked;
        for wallet in &tracked.wallets {
            self.coverage.push(CoverageGap::new(
                CoverageScope::Wallet(WalletKey {
                    chain_id: self.chain_id,
                    wallet: wallet.clone(),
                }),
                GapKind::TraceUnavailable,
                format!("internal native transfers not readable: {detail}"),
                self.now,
            ));
        }
    }
}
