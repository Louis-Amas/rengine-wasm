//! Cross-chain inventory bridging: Circle CCTP v2, Stargate v2, `LayerZero`
//! OFT. Port of the legacy engine's `rebalancer_v2` protocol handlers onto
//! rengine's pending-operations model.
//!
//! The engine dispatches a bridge by inserting the pending operation into
//! state and spawning [`run_bridge`]; crash/outage recovery re-drives the
//! destination leg of surviving `deposit` rows through [`restore_bridge`].
//! Idempotency between the live monitor and the periodic restore pass comes
//! from [`ActiveBridges`], a shared registry of deposit tx hashes with an
//! in-flight monitor.
//!
//! Failure → action policy (mirrors the legacy engine):
//! - failure **before** the source bridge tx mines → `Action::EndOperation`
//!   is emitted (nothing is in flight; the reservation is released) and the
//!   error is returned;
//! - failure **after** (attestation / scan / redeem) → the operation stays
//!   pending, no `EndOperation`; the restore pass retries later;
//! - success → a `receive` row is persisted, then `EndOperation`.

use alloy::{
    primitives::{Address, B256, U256},
    providers::{Provider, RootProvider},
    sol_types::SolEvent,
};
use anyhow::Result;
use chrono::Utc;
use evm::{executor::TxSettlement, AnyEvmExecutor};
use rengine_config::BridgeConfig;
use rengine_interfaces::db::BridgeRepository;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    db::BridgeEventDb, Action, BridgeProtocol, BridgeStatus, ExecutionLabel, PendingBridge,
    PendingOperation,
};
use rust_decimal::Decimal;
use std::sync::Arc;
use tracing::{error, info, warn};

pub mod active;
mod amounts;
mod cctp;
mod iris;
mod lzscan;
mod oft;
mod stargate;

pub use active::ActiveBridges;

/// Minimal ERC20 surface the bridge flows touch: approvals on the source
/// chain and `Transfer` decoding on destination receipts.
#[allow(unreachable_pub)]
pub(crate) mod abi {
    alloy::sol! {
        function approve(address spender, uint256 amount) external returns (bool);
        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

/// Everything a bridge monitor task needs, resolved by the engine at
/// dispatch/restore time. Cheap to move into the spawned task.
pub struct BridgeCtx {
    pub config: Arc<BridgeConfig>,
    pub src_executor: Arc<AnyEvmExecutor>,
    /// Destination-chain executor: submits the CCTP redeem, and its
    /// `monitored_address` is the recipient funds arrive at.
    pub dst_executor: Arc<AnyEvmExecutor>,
    /// Source-chain read provider. Needed because OFT's `quoteSend` is a
    /// *source-chain* `eth_call` and executors only submit transactions — the
    /// engine passes the source reader's provider alongside the destination
    /// one.
    pub src_provider: RootProvider,
    /// Destination-chain read provider (receipt lookups for received amount).
    pub dst_provider: RootProvider,
    pub changes_tx: ChangesTx,
    pub repo: Arc<dyn BridgeRepository>,
    pub http: reqwest::Client,
    pub active: ActiveBridges,
}

/// Outcome of a protocol's destination leg.
pub(crate) struct DstOutcome {
    pub(crate) dst_tx_hash: String,
    /// Actual received amount (human units) decoded from the destination
    /// receipt's `Transfer` logs; `None` when not recoverable.
    pub(crate) received: Option<Decimal>,
}

/// Drive a freshly-dispatched bridge to completion. The engine has ALREADY
/// inserted the pending operation into state; this function:
///
/// 1. resolves protocol config and quotes, then submits the source txs
///    sequentially via `execute_confirmed` (approve first when allowance
///    semantics require it, then the bridge call). Any failure before the
///    bridge tx mines emits [`Action::EndOperation`] and returns `Err`;
/// 2. once the bridge tx mines: persists the `deposit` row, registers the
///    deposit tx hash in [`BridgeCtx::active`], and emits
///    [`Action::SetPendingOperation`] with status
///    [`BridgeStatus::SourceConfirmed`] (`dst_indicator_key` and
///    `expected_amount_out` are kept unchanged);
/// 3. runs the destination leg. Success persists a `receive` row and emits
///    `EndOperation`; failure leaves the operation pending for the restore
///    pass and returns `Err`.
///
/// The active-registry claim is RAII — it is always released on return.
pub async fn run_bridge(
    ctx: BridgeCtx,
    label: ExecutionLabel,
    pending: PendingBridge,
) -> Result<()> {
    info!(
        %label,
        protocol = %pending.request.protocol,
        symbol = %pending.request.symbol,
        amount = %pending.request.amount,
        src = %pending.request.src.venue,
        dst = %pending.request.dst.venue,
        "bridge dispatched"
    );

    let settlement = match dispatch_source(&ctx, &label, &pending).await {
        Ok(settlement) => settlement,
        Err(e) => {
            warn!(%label, "bridge failed before the deposit tx mined: {e:#}");
            send_changes(&ctx.changes_tx, vec![Action::EndOperation(label.clone())]);
            return Err(e);
        }
    };
    let src_tx_hash = format!("{:#x}", settlement.tx_hash);
    info!(%label, %src_tx_hash, block = settlement.block_number, "bridge deposit tx mined");

    // Durable record first: restore derives "pending" from this row.
    let request_json = match serde_json::to_string(&pending.request) {
        Ok(json) => Some(json),
        Err(e) => {
            error!(%label, "failed to serialize BridgeRequest for the deposit row: {e}");
            None
        }
    };
    let deposit_row = BridgeEventDb {
        label: label.to_string(),
        protocol: pending.request.protocol.as_str().to_string(),
        event_type: "deposit".to_string(),
        src_venue: pending.request.src.venue.to_string(),
        dst_venue: pending.request.dst.venue.to_string(),
        src_chain_id: ctx.src_executor.chain_id(),
        dst_chain_id: ctx.dst_executor.chain_id(),
        symbol: pending.request.symbol.to_string(),
        amount: pending.request.amount,
        expected_out: Some(pending.expected_amount_out),
        tx_hash: src_tx_hash.clone(),
        deposit_tx_hash: None,
        transfer_id: None,
        request_json,
        created_at: Utc::now(),
    };
    if let Err(e) = ctx.repo.insert_bridge_event(deposit_row).await {
        error!(%label, %src_tx_hash, "failed to persist bridge deposit row: {e:#}");
    }

    let Some(_guard) = ctx.active.try_register(&src_tx_hash) else {
        warn!(%label, %src_tx_hash, "deposit already has a live monitor; skipping destination leg");
        return Ok(());
    };

    let mut pending = pending;
    pending.status = BridgeStatus::SourceConfirmed;
    pending.src_tx_hash = Some(src_tx_hash.clone());
    send_changes(
        &ctx.changes_tx,
        vec![Action::SetPendingOperation(
            label.clone(),
            PendingOperation::Bridge(pending.clone()),
        )],
    );

    complete_destination(&ctx, &label, &mut pending, &src_tx_hash).await
}

/// Finish the destination leg of a bridge whose `deposit` row survived a
/// restart (or whose monitor died). `pending` was rebuilt by the engine and
/// is already in state. Returns `Ok(())` without doing anything when the
/// deposit tx hash already has a live monitor. For CCTP, a missing
/// `transfer_id` is backfilled from the attestation poll the destination leg
/// performs anyway. Completion and failure semantics are identical to
/// [`run_bridge`]'s destination leg.
pub async fn restore_bridge(
    ctx: BridgeCtx,
    label: ExecutionLabel,
    pending: PendingBridge,
    deposit: BridgeEventDb,
) -> Result<()> {
    let Some(_guard) = ctx.active.try_register(&deposit.tx_hash) else {
        return Ok(());
    };
    info!(
        %label,
        src_tx_hash = %deposit.tx_hash,
        protocol = %pending.request.protocol,
        "restoring bridge destination leg"
    );

    let mut pending = pending;
    if pending.src_tx_hash.is_none() {
        pending.src_tx_hash = Some(deposit.tx_hash.clone());
    }
    complete_destination(&ctx, &label, &mut pending, &deposit.tx_hash).await
}

/// Per-protocol source leg. Returns the settlement of the bridge deposit tx.
async fn dispatch_source(
    ctx: &BridgeCtx,
    label: &ExecutionLabel,
    pending: &PendingBridge,
) -> Result<TxSettlement> {
    match pending.request.protocol {
        BridgeProtocol::Cctp => cctp::send_source(ctx, label, pending).await,
        BridgeProtocol::Stargate => stargate::send_source(ctx, label, pending).await,
        BridgeProtocol::Oft => oft::send_source(ctx, label, pending).await,
    }
}

/// Shared destination leg: run the protocol's cross-chain wait + settlement,
/// persist the `receive` row, then emit `EndOperation`. Errors propagate
/// WITHOUT `EndOperation` so the restore pass retries.
async fn complete_destination(
    ctx: &BridgeCtx,
    label: &ExecutionLabel,
    pending: &mut PendingBridge,
    src_tx_hash: &str,
) -> Result<()> {
    let outcome = match pending.request.protocol {
        BridgeProtocol::Cctp => cctp::complete(ctx, label, pending, src_tx_hash).await?,
        BridgeProtocol::Stargate => stargate::complete(ctx, pending, src_tx_hash).await?,
        BridgeProtocol::Oft => oft::complete(ctx, pending, src_tx_hash).await?,
    };

    if outcome.received.is_none() {
        warn!(
            %label,
            %src_tx_hash,
            dst_tx_hash = %outcome.dst_tx_hash,
            expected = %pending.expected_amount_out,
            "received amount not recoverable from destination receipt; persisting expected amount"
        );
    }
    let receive_row = BridgeEventDb {
        label: label.to_string(),
        protocol: pending.request.protocol.as_str().to_string(),
        event_type: "receive".to_string(),
        src_venue: pending.request.src.venue.to_string(),
        dst_venue: pending.request.dst.venue.to_string(),
        src_chain_id: ctx.src_executor.chain_id(),
        dst_chain_id: ctx.dst_executor.chain_id(),
        symbol: pending.request.symbol.to_string(),
        amount: outcome.received.unwrap_or(pending.expected_amount_out),
        expected_out: None,
        tx_hash: outcome.dst_tx_hash.clone(),
        deposit_tx_hash: Some(src_tx_hash.to_string()),
        transfer_id: pending.transfer_id.clone(),
        request_json: None,
        created_at: Utc::now(),
    };
    // Mirrors legacy: a failed insert is logged, not fatal — the funds have
    // arrived and the operation must clear either way.
    if let Err(e) = ctx.repo.insert_bridge_event(receive_row).await {
        error!(%label, %src_tx_hash, "failed to persist bridge receive row: {e:#}");
    }

    send_changes(&ctx.changes_tx, vec![Action::EndOperation(label.clone())]);
    info!(
        %label,
        %src_tx_hash,
        dst_tx_hash = %outcome.dst_tx_hash,
        received = %outcome.received.unwrap_or(pending.expected_amount_out),
        "bridge completed"
    );
    Ok(())
}

/// Delivered ERC20 amount: the first `Transfer` of `token` to `recipient` in
/// the receipt of `tx_hash`. `None` (with a warning) on any lookup/decode
/// miss — callers fall back to the expected amount.
pub(crate) async fn received_amount(
    provider: &RootProvider,
    tx_hash: B256,
    token: Address,
    recipient: Address,
) -> Option<U256> {
    let receipt = match provider.get_transaction_receipt(tx_hash).await {
        Ok(Some(receipt)) => receipt,
        Ok(None) => {
            warn!(%tx_hash, "destination receipt not found");
            return None;
        }
        Err(e) => {
            warn!(%tx_hash, "destination receipt fetch failed: {e}");
            return None;
        }
    };
    for log in receipt.inner.logs() {
        if log.address() != token {
            continue;
        }
        if let Ok(transfer) = abi::Transfer::decode_raw_log(log.topics(), &log.data().data) {
            if transfer.to == recipient {
                return Some(transfer.value);
            }
        }
    }
    warn!(%tx_hash, %token, %recipient, "no ERC20 Transfer to recipient in destination receipt");
    None
}
