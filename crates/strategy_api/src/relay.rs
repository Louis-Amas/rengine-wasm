//! Relay tracking views for strategies.
//!
//! Thin wrappers over the `relay-*` host imports. All values come straight
//! from the engine's `State.relay` (see `docs/relay-tracking.md`) and are
//! exact: balances are [`Amount`]s scaled by the asset registry, never
//! floats, and every checkpoint carries the block it was read at.
//!
//! Conventions:
//!
//! * A malformed key is `Err` — the strategy is misconfigured.
//! * An unknown key is `Ok(None)` — the holding / execution / order is not
//!   tracked. It is never a zero balance.
//! * Views that depend on balance freshness ([`summary`], [`holdings`],
//!   [`holding`], [`reconciliations`], [`exposure`]) exclude stale chains,
//!   exactly like the HTTP routes. [`balance`] and [`opening_balance`]
//!   return the raw checkpoint regardless of age so a strategy can apply
//!   its own staleness rule from `observed_at` / `at.pinned`.
//!
//! Key formats:
//!
//! | kind | format | example |
//! |---|---|---|
//! | holding | `<chain_id>:<native\|token>\|<wallet>` | `8453:0x8335…2913\|0x95Dd…20F2` |
//! | execution | `<chain_id>\|<tx hash>` | `8453\|0xabc…` |
//! | order | Relay request id | `0x1234…` |
//! | cursor | cursor name | `relay:exposure_reset` |

use crate::bindings;
use borsh::BorshDeserialize;
use rengine_types::relay::{
    liquidity::Exposure as LiquidityExposure, AssetMetaAction, BalanceCheckpoint, Claim,
    CoverageGap, Cursor, ExecutionWithMovements, ExposureView, HoldingSummary, InternalBalance,
    InternalEvent, OrderWithExecutions, Reconciliation, ReconciliationStatusFilter, RelaySummary,
    Reservation, TrackedWallet,
};

#[allow(unused_imports)]
use rengine_types::relay::Amount;

fn decode<T: BorshDeserialize>(bytes: Result<Vec<u8>, String>) -> Result<T, String> {
    borsh::from_slice(&bytes?).map_err(|err| err.to_string())
}

/// Compact overview: counters, stale chains, fresh holdings, cursors.
pub fn summary() -> Result<RelaySummary, String> {
    decode(bindings::relay_summary())
}

/// Holdings of fresh chains, optionally restricted to one chain and/or one
/// wallet (`0x…` EVM or base58 SVM).
pub fn holdings(
    chain_id: Option<u64>,
    wallet: Option<&str>,
) -> Result<Vec<HoldingSummary>, String> {
    decode(bindings::relay_holdings(chain_id, wallet))
}

/// One holding's opening / latest balance and reconciliation. `None` when
/// the holding has no checkpoint or its chain is stale.
pub fn holding(key: &str) -> Result<Option<HoldingSummary>, String> {
    decode(bindings::relay_holding(key))
}

/// Most recent balance checkpoint of a holding, whatever its age.
pub fn balance(key: &str) -> Result<Option<BalanceCheckpoint>, String> {
    decode(bindings::relay_balance(key))
}

/// The pinned checkpoint that opened a holding's ledger.
pub fn opening_balance(key: &str) -> Result<Option<BalanceCheckpoint>, String> {
    decode(bindings::relay_opening_balance(key))
}

/// Latest reconciliation of one holding.
pub fn reconciliation(key: &str) -> Result<Option<Reconciliation>, String> {
    decode(bindings::relay_reconciliation(key))
}

/// Reconciliations of fresh chains, optionally filtered by status.
pub fn reconciliations(
    status: Option<ReconciliationStatusFilter>,
) -> Result<Vec<Reconciliation>, String> {
    decode(bindings::relay_reconciliations(
        status.map(|s| s.to_string()).as_deref(),
    ))
}

/// Executions newest block first with their movements. `wallet` matches
/// executions with a movement of that wallet or whose fee it paid. `limit`
/// is clamped by the host to `1..=1000`.
pub fn executions(
    chain_id: Option<u64>,
    wallet: Option<&str>,
    limit: u32,
) -> Result<Vec<ExecutionWithMovements>, String> {
    decode(bindings::relay_executions(chain_id, wallet, limit))
}

/// One execution (`<chain_id>|<tx>`) with its movements.
pub fn execution(id: &str) -> Result<Option<ExecutionWithMovements>, String> {
    decode(bindings::relay_execution(id))
}

/// One Relay order link plus the executions its legs resolve to.
pub fn order(request_id: &str) -> Result<Option<OrderWithExecutions>, String> {
    decode(bindings::relay_order(request_id))
}

/// Every open coverage gap.
pub fn coverage() -> Result<Vec<CoverageGap>, String> {
    decode(bindings::relay_coverage())
}

/// Trade-only exposure since the last reset. `Err` when the persisted
/// reset boundary is unreadable; `complete == false` when a chain is stale.
pub fn exposure() -> Result<ExposureView, String> {
    decode(bindings::relay_exposure())
}

/// Liquidity-ledger positions against production targets. `Err` when the
/// liquidity accounting has recorded an error.
pub fn liquidity() -> Result<LiquidityExposure, String> {
    decode(bindings::relay_liquidity())
}

/// Internal-ledger baseline of one holding.
pub fn internal_balance(key: &str) -> Result<Option<InternalBalance>, String> {
    decode(bindings::relay_internal_balance(key))
}

/// Internal-ledger events of one holding, newest first. `limit` is clamped
/// by the host to `1..=1000`.
pub fn internal_events(key: &str, limit: u32) -> Result<Vec<InternalEvent>, String> {
    decode(bindings::relay_internal_events(key, limit))
}

/// Every app-fee claim.
pub fn claims() -> Result<Vec<Claim>, String> {
    decode(bindings::relay_claims())
}

/// Every reservation (pending-amount debits) known to the internal ledger.
pub fn reservations() -> Result<Vec<Reservation>, String> {
    decode(bindings::relay_reservations())
}

/// Wallets the tracker watches.
pub fn wallets() -> Result<Vec<TrackedWallet>, String> {
    decode(bindings::relay_wallets())
}

/// Assets with usable metadata (decimals, symbol).
pub fn assets() -> Result<Vec<AssetMetaAction>, String> {
    decode(bindings::relay_assets())
}

/// One persisted cursor by name.
pub fn cursor(name: &str) -> Result<Option<Cursor>, String> {
    decode(bindings::relay_cursor(name))
}
