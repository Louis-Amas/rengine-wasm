//! Typed `ClickHouse` rows for every Relay tracking struct.
//!
//! [`super::RelayEventDb`] (`relay_event`) is the generic, one-table history
//! of every [`RelayEvent`]: a few shared query keys plus the whole event as
//! JSON. The rows here are the typed complement: one table per persisted
//! Relay struct, mirroring the `DuckDB` recovery tables
//! (`crates/db/src/duckdb/relay.rs`) column for column, so analytics can
//! filter and aggregate on real columns instead of `JSONExtract`.
//!
//! Every table is **append-only history**: a row per emission, stamped with
//! `recorded_at`. Mutable Relay rows (orders, claims, executions, coverage
//! counters, reconciliations, cursors) therefore appear once per change;
//! `argMax(..., recorded_at)` gives the latest state. Nothing is ever
//! deleted, so invalidations (`MovementsInvalidated`,
//! `CheckpointsInvalidated`, `CoverageResolved`) are recorded as rows of
//! `relay_invalidation` rather than applied to earlier rows.
//!
//! Money is exact fixed-scale decimal **text**, never a numeric column:
//! Relay assets range from 0 to 28 decimals and raw values exceed what
//! `Decimal(38,18)` holds. Enum columns hold the variant's `serde` name
//! (`success`, `transfer`, `missing_history`); tagged variants keep their
//! extra fields in `payload_json`, which always carries the exact
//! `serde_json` encoding of the persisted struct (or of the row's own
//! sub-struct for per-leg / per-target tables).

use super::Record;
use crate::relay::{
    liquidity::{Command, Leg, Target},
    Address, BalanceCheckpoint, Claim, ClaimStatus, CoverageGap, CoverageScope, Cursor, Execution,
    Finality, InternalBalance, InternalEvent, Movement, OrderLeg, OrderLink, Reconciliation,
    ReconciliationStatus, RelayEvent, TrackedWallet,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The variant's `serde` name: the string itself for plain enums
/// (`success`), the `kind` tag for internally tagged ones
/// (`{"kind":"missing_history",...}` → `missing_history`), compact JSON
/// otherwise. Never fails: a value that cannot serialize yields `""`.
pub fn variant_name<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => name,
        Ok(Value::Object(map)) => match map.get("kind") {
            Some(Value::String(name)) => name.clone(),
            _ => Value::Object(map).to_string(),
        },
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

fn json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn at(ts: crate::Timestamp) -> DateTime<Utc> {
    ts.into()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetExposureRow {
    pub chain_id: crate::relay::ChainId,
    pub asset: crate::relay::AssetId,
    pub net: crate::relay::Amount,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldingExposureRow {
    pub chain_id: crate::relay::ChainId,
    pub wallet: crate::relay::WalletAddress,
    pub asset: crate::relay::AssetId,
    pub net: crate::relay::Amount,
}

// ClickHouse RowBinary requires tuple serialization for nested row values.
// Keep that positional wire format here; callers use named, domain-typed fields.
macro_rules! exposure_tuple_wire {
    ($row:ident { $($field:ident: $ty:ty),+ $(,)? }) => {
        impl Serialize for $row {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                ($(&self.$field,)+).serialize(serializer)
            }
        }
        impl<'de> Deserialize<'de> for $row {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let ($($field,)+) = <($($ty,)+)>::deserialize(deserializer)?;
                Ok(Self { $($field,)+ })
            }
        }
    };
}

exposure_tuple_wire!(AssetExposureRow {
    chain_id: crate::relay::ChainId,
    asset: crate::relay::AssetId,
    net: crate::relay::Amount,
});
exposure_tuple_wire!(HoldingExposureRow {
    chain_id: crate::relay::ChainId,
    wallet: crate::relay::WalletAddress,
    asset: crate::relay::AssetId,
    net: crate::relay::Amount,
});

/// One whole observed-exposure snapshot. Empty/partial snapshots are retained so
/// selecting the latest row never resurrects stale holdings from an older one.
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayExposureDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub complete: bool,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos::option")]
    pub expires_at: Option<DateTime<Utc>>,
    pub stale_chains: Vec<u64>,
    pub assets: Vec<AssetExposureRow>,
    pub holdings: Vec<HoldingExposureRow>,
    pub reset_json: String,
    /// Calculation failure; a failed snapshot has no usable amounts.
    pub error: String,
}

impl RelayExposureDb {
    pub fn from_result(
        result: anyhow::Result<crate::relay::ExposureView>,
        recorded_at: DateTime<Utc>,
    ) -> Self {
        let mut row = Self {
            recorded_at,
            complete: false,
            expires_at: None,
            stale_chains: Vec::new(),
            assets: Vec::new(),
            holdings: Vec::new(),
            reset_json: "null".into(),
            error: String::new(),
        };
        match result {
            Ok(view) => {
                row.complete = view.complete;
                row.expires_at = view.expires_at.map(at);
                row.stale_chains = view.stale_chains;
                row.assets = view
                    .assets
                    .into_iter()
                    .map(|a| AssetExposureRow {
                        chain_id: a.asset.chain_id,
                        asset: a.asset,
                        net: a.net,
                    })
                    .collect();
                row.holdings = view
                    .holdings
                    .into_iter()
                    .map(|h| HoldingExposureRow {
                        chain_id: h.key.asset.chain_id,
                        wallet: h.key.wallet,
                        asset: h.key.asset,
                        net: h.net,
                    })
                    .collect();
                row.reset_json = json(&view.reset);
            }
            Err(error) => row.error = error.to_string(),
        }
        row
    }
}

/// `relay_liquidity`: one row per liquidity journal command
/// (`RelayEvent::Liquidity`). `sequence` is the durable journal position.
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayLiquidityDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub sequence: u64,
    /// `record | rollback-request | settle | release | void | request-status`.
    pub action: String,
    /// Empty when the command has none.
    pub operation_id: String,
    pub request_id: String,
    pub source_id: String,
    /// `OperationKind` name for `record`, empty otherwise.
    pub operation_kind: String,
    /// Relay request status for `request-status`, empty otherwise.
    pub status: String,
    /// Number of legs (`record`) or settled amounts (`settle`).
    pub legs: u32,
    /// The whole `JournalRecord`.
    pub payload_json: String,
}

/// `relay_liquidity_leg`: one row per leg of a recorded liquidity operation.
/// `amount` is the raw integer amount in the ledger's own units.
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayLiquidityLegDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub sequence: u64,
    pub operation_id: String,
    pub source_id: String,
    pub operation_kind: String,
    pub leg_index: u32,
    /// `principal | fee | gas`.
    pub role: String,
    /// Relay currency id (lowercase).
    pub asset: String,
    pub chain_id: u64,
    /// Raw integer text.
    pub amount: String,
    pub correction_of: Option<u64>,
    pub asset_decimals: Option<u8>,
    /// The `Leg`.
    pub payload_json: String,
}

/// `relay_liquidity_target`: one row per target of a
/// `RelayEvent::LiquidityTargets` snapshot. `chain_id` is `NULL` for a
/// global (cross-chain) target.
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayLiquidityTargetDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub observed_at: DateTime<Utc>,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub expires_at: DateTime<Utc>,
    pub asset: String,
    pub chain_id: Option<u64>,
    /// Raw integer text.
    pub amount: String,
    pub source: String,
    /// Targets in the snapshot this row belongs to.
    pub snapshot_targets: u32,
    /// The `Target`.
    pub payload_json: String,
}

/// `relay_asset`: `RelayEvent::Asset` (validated token metadata).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayAssetDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    /// `AssetId` text (`chain:native` / `chain:address`).
    pub asset: String,
    pub chain_id: u64,
    pub decimals: u8,
    pub symbol: String,
    pub name: String,
    pub payload_json: String,
}

/// `relay_wallet`: `RelayEvent::Wallet` (a tracked solver wallet).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayWalletDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub chain_id: u64,
    pub wallet: String,
    pub label: String,
    pub payload_json: String,
}

/// `relay_checkpoint`: `RelayEvent::Checkpoint` (one balance observation at
/// an explicit chain point).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayCheckpointDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub chain_id: u64,
    pub wallet: String,
    pub asset: String,
    pub block: u64,
    /// Exact fixed-scale decimal text.
    pub balance: String,
    pub pinned: bool,
    /// Block hash when the reader had one, else empty.
    pub block_hash: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub observed_at: DateTime<Utc>,
    /// `ObservationSource` name.
    pub source: String,
    pub payload_json: String,
}

/// `relay_execution`: `RelayEvent::Execution`. Emitted once per change
/// (provisional, then final, then after order linking), so count distinct
/// `tx_id` for "how many transactions".
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayExecutionDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub chain_id: u64,
    pub tx_id: String,
    pub block: u64,
    pub block_hash: String,
    /// Block timestamp when known.
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos::option")]
    pub timestamp: Option<DateTime<Utc>>,
    /// `success | failed | unknown`.
    pub status: String,
    /// `pending | final | reorged`.
    pub finality: String,
    /// Confirmations while `pending`, else 0.
    pub confirmations: u64,
    pub fee_payer: String,
    pub fee_asset: String,
    /// Exact fixed-scale decimal text; empty when no fee is known.
    pub fee_amount: String,
    pub fee_included_in_movements: bool,
    pub order_refs: Vec<String>,
    /// `LegRole` names.
    pub roles: Vec<String>,
    /// `DiscoverySource` names.
    pub discovered_via: Vec<String>,
    /// `EvidenceGap` names (details in `payload_json`).
    pub gaps: Vec<String>,
    pub payload_json: String,
}

/// `relay_movement`: `RelayEvent::Movement` (one wallet's balance change at
/// one position of one execution).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayMovementDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub chain_id: u64,
    pub tx_id: String,
    /// `MovementSource` text (`log:7`, `call_value`, …).
    pub position: String,
    pub wallet: String,
    pub asset: String,
    /// Signed exact fixed-scale decimal text.
    pub delta: String,
    /// `MovementKind` name.
    pub kind: String,
    /// Other side of the transfer when known, else empty.
    pub counterparty: String,
    pub block: u64,
    pub pre_baseline: bool,
    pub payload_json: String,
}

/// `relay_order`: `RelayEvent::Order` (a Relay `processed_requests` row
/// reduced to identity, status and leg references).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayOrderDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub request_id: String,
    /// Relay status text.
    pub status: String,
    pub origin_chain_id: Option<u64>,
    pub destination_chain_id: Option<u64>,
    pub user: String,
    pub recipient: String,
    pub sponsor: String,
    pub legs: u32,
    pub fail_reason: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub source_updated_at: DateTime<Utc>,
    pub payload_json: String,
}

/// `relay_order_leg`: one row per leg of an emitted `OrderLink`.
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayOrderLegDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub request_id: String,
    /// Order status at emission time.
    pub order_status: String,
    pub leg_index: u32,
    /// `LegRole` name.
    pub role: String,
    pub chain_id: u64,
    pub tx_id: String,
    pub block: Option<u64>,
    /// `ExecutionStatus` name.
    pub status: String,
    /// The `OrderLeg`.
    pub payload_json: String,
}

/// `relay_internal_event`: `RelayEvent::InternalEvent` (a Relay
/// `balance_events` row).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayInternalEventDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    /// `balance_events.id`.
    pub event_id: i64,
    pub chain_id: u64,
    pub wallet: String,
    pub asset: String,
    pub delta: String,
    pub balance_after: String,
    pub context: String,
    pub request_id: String,
    /// `RequestIdSource` name.
    pub request_id_source: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub created_at: DateTime<Utc>,
    /// `LedgerSemantics` name.
    pub semantics: String,
    /// `certain | inferred`.
    pub certainty: String,
    pub payload_json: String,
}

/// `relay_internal_baseline`: `RelayEvent::InternalBaseline` (a Relay
/// `balances` row snapshot).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayInternalBaselineDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub chain_id: u64,
    pub wallet: String,
    pub asset: String,
    pub amount: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub read_at: DateTime<Utc>,
    pub payload_json: String,
}

/// `relay_claim`: `RelayEvent::Claim` (an `app_fee_claims` row).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayClaimDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub claim_id: String,
    pub chain_id: u64,
    pub wallet: String,
    pub recipient: String,
    pub asset: String,
    pub amount: String,
    /// Payout tx when known, else empty.
    pub tx_id: String,
    /// `pending | confirmed | <relay status text>`.
    pub status: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub source_updated_at: DateTime<Utc>,
    /// `ExecutionId` text once the payout was seen on chain, else empty.
    pub payout_execution: String,
    pub payload_json: String,
}

/// `relay_coverage`: `RelayEvent::Coverage`. `gap_key` is the dedup key
/// (`CoverageGap::key`), so the latest row per key is the live counter.
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayCoverageDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub gap_key: String,
    /// `wallet | holding | execution | asset | order | source`.
    pub scope_kind: String,
    /// The scope's identity text (`chain|wallet`, `asset|wallet`, …).
    pub scope: String,
    /// `GapKind` name.
    pub kind: String,
    pub detail: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub first_seen: DateTime<Utc>,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub last_seen: DateTime<Utc>,
    pub occurrences: u32,
    pub payload_json: String,
}

/// `relay_reconciliation`: `RelayEvent::Reconciliation` (`observed` vs
/// `opening + covered movements` for one holding).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayReconciliationDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub chain_id: u64,
    pub wallet: String,
    pub asset: String,
    /// `reconciled | discrepancy | unverifiable`.
    pub status: String,
    /// Why it is `unverifiable`, else empty.
    pub status_reason: String,
    pub opening_block: u64,
    pub opening_balance: String,
    pub observed_block: u64,
    pub observed_balance: String,
    pub covered_movements: String,
    pub movements_counted: u32,
    pub expected: String,
    /// `observed - expected`, exact.
    pub difference: String,
    pub caveats: Vec<String>,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub computed_at: DateTime<Utc>,
    pub payload_json: String,
}

/// `relay_cursor`: `RelayEvent::Cursor` (source positions and health
/// markers).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayCursorDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub name: String,
    pub value: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub updated_at: DateTime<Utc>,
    pub payload_json: String,
}

/// `relay_invalidation`: the evidence-removal events
/// (`MovementsInvalidated`, `CheckpointsInvalidated`, `CoverageResolved`).
/// Earlier `relay_movement` / `relay_checkpoint` / `relay_coverage` rows are
/// history and stay; join on these to know which of them the tracker no
/// longer counts.
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayInvalidationDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    /// `movements_invalidated | checkpoints_invalidated | coverage_resolved`.
    pub kind: String,
    pub chain_id: u64,
    /// `movements_invalidated` only.
    pub tx_id: String,
    /// `checkpoints_invalidated` only.
    pub from_block: u64,
    /// `coverage_resolved` only.
    pub gap_key: String,
    pub payload_json: String,
}

/// Every `ClickHouse` record one Relay event produces: the generic
/// `relay_event` row first, then the typed row(s) for the struct it carries
/// (one per leg / target for the per-item tables).
pub fn relay_records(event: &RelayEvent, recorded_at: DateTime<Utc>) -> Vec<Record> {
    let mut records = vec![Record::RelayEvent(super::RelayEventDb::from_event(
        event,
        recorded_at,
    ))];
    let payload_json = json(event);
    match event {
        RelayEvent::Liquidity(record) => {
            let sequence = record.sequence;
            let mut row = RelayLiquidityDb {
                recorded_at,
                sequence,
                action: String::new(),
                operation_id: String::new(),
                request_id: String::new(),
                source_id: String::new(),
                operation_kind: String::new(),
                status: String::new(),
                legs: 0,
                payload_json,
            };
            match &record.command {
                Command::ChainSettlement { .. } => {
                    row.action = "chain-settlement".into();
                }
                Command::Record { params } => {
                    row.action = "record".into();
                    row.operation_id = params.operation_id.clone();
                    row.source_id = params.source_id.clone();
                    row.operation_kind = variant_name(&params.operation_kind);
                    row.legs = params.legs.len() as u32;
                    let legs: Vec<Record> = params
                        .legs
                        .iter()
                        .enumerate()
                        .map(|(index, leg)| {
                            Record::RelayLiquidityLeg(liquidity_leg(
                                recorded_at,
                                sequence,
                                &row.operation_id,
                                &row.source_id,
                                &row.operation_kind,
                                index as u32,
                                leg,
                            ))
                        })
                        .collect();
                    records.push(Record::RelayLiquidity(row));
                    records.extend(legs);
                    return records;
                }
                Command::RollbackRequest { request_id } => {
                    row.action = "rollback-request".into();
                    row.request_id = request_id.clone();
                }
                Command::Settle {
                    operation_id,
                    amounts,
                } => {
                    row.action = "settle".into();
                    row.operation_id = operation_id.clone();
                    row.legs = amounts.len() as u32;
                }
                Command::Release { operation_id } => {
                    row.action = "release".into();
                    row.operation_id = operation_id.clone();
                }
                Command::Void { operation_id } => {
                    row.action = "void".into();
                    row.operation_id = operation_id.clone();
                }
                Command::RequestStatus {
                    request_id, status, ..
                } => {
                    row.action = "request-status".into();
                    row.request_id = request_id.clone();
                    row.status = status.clone();
                }
            }
            records.push(Record::RelayLiquidity(row));
        }
        RelayEvent::LiquidityTargets(snapshot) => {
            let count = snapshot.targets.len() as u32;
            records.extend(snapshot.targets.iter().map(|target| {
                Record::RelayLiquidityTarget(liquidity_target(
                    recorded_at,
                    snapshot.observed_at,
                    snapshot.expires_at,
                    count,
                    target,
                ))
            }));
        }
        RelayEvent::Asset(meta) => records.push(Record::RelayAsset(RelayAssetDb {
            recorded_at,
            asset: meta.id.to_string(),
            chain_id: meta.id.chain_id,
            decimals: meta.decimals,
            symbol: meta.symbol.to_string(),
            name: meta.name.to_string(),
            payload_json,
        })),
        RelayEvent::Wallet(wallet) => {
            records.push(Record::RelayWallet(tracked_wallet(
                recorded_at,
                wallet,
                payload_json,
            )));
        }
        RelayEvent::Checkpoint(checkpoint) => records.push(Record::RelayCheckpoint(
            checkpoint_row(recorded_at, checkpoint, payload_json),
        )),
        RelayEvent::Execution(execution) => records.push(Record::RelayExecution(execution_row(
            recorded_at,
            execution,
            payload_json,
        ))),
        RelayEvent::Movement(movement) => records.push(Record::RelayMovement(movement_row(
            recorded_at,
            movement,
            payload_json,
        ))),
        RelayEvent::Order(order) => {
            records.push(Record::RelayOrder(order_row(
                recorded_at,
                order,
                payload_json,
            )));
            records.extend(order.legs.iter().enumerate().map(|(index, leg)| {
                Record::RelayOrderLeg(order_leg(recorded_at, order, index as u32, leg))
            }));
        }
        RelayEvent::InternalEvent(internal) => records.push(Record::RelayInternalEvent(
            internal_event_row(recorded_at, internal, payload_json),
        )),
        RelayEvent::InternalBaseline(baseline) => records.push(Record::RelayInternalBaseline(
            internal_baseline_row(recorded_at, baseline, payload_json),
        )),
        RelayEvent::Claim(claim) => {
            records.push(Record::RelayClaim(claim_row(
                recorded_at,
                claim,
                payload_json,
            )));
        }
        RelayEvent::Coverage(gap) => {
            records.push(Record::RelayCoverage(coverage_row(
                recorded_at,
                gap,
                payload_json,
            )));
        }
        RelayEvent::Reconciliation(reconciliation) => records.push(Record::RelayReconciliation(
            reconciliation_row(recorded_at, reconciliation, payload_json),
        )),
        RelayEvent::Cursor(cursor) => {
            records.push(Record::RelayCursor(cursor_row(
                recorded_at,
                cursor,
                payload_json,
            )));
        }
        RelayEvent::MovementsInvalidated(id) => {
            records.push(Record::RelayInvalidation(RelayInvalidationDb {
                recorded_at,
                kind: event.kind().to_string(),
                chain_id: id.chain_id,
                tx_id: id.tx.to_string(),
                from_block: 0,
                gap_key: String::new(),
                payload_json,
            }));
        }
        RelayEvent::CheckpointsInvalidated {
            chain_id,
            from_block,
        } => records.push(Record::RelayInvalidation(RelayInvalidationDb {
            recorded_at,
            kind: event.kind().to_string(),
            chain_id: *chain_id,
            tx_id: String::new(),
            from_block: *from_block,
            gap_key: String::new(),
            payload_json,
        })),
        RelayEvent::CoverageResolved(key) => {
            records.push(Record::RelayInvalidation(RelayInvalidationDb {
                recorded_at,
                kind: event.kind().to_string(),
                chain_id: 0,
                tx_id: String::new(),
                from_block: 0,
                gap_key: key.to_string(),
                payload_json,
            }));
        }
    }
    records
}

fn liquidity_leg(
    recorded_at: DateTime<Utc>,
    sequence: u64,
    operation_id: &str,
    source_id: &str,
    operation_kind: &str,
    leg_index: u32,
    leg: &Leg,
) -> RelayLiquidityLegDb {
    RelayLiquidityLegDb {
        recorded_at,
        sequence,
        operation_id: operation_id.to_owned(),
        source_id: source_id.to_owned(),
        operation_kind: operation_kind.to_owned(),
        leg_index,
        role: variant_name(&leg.role),
        asset: leg.asset.clone(),
        chain_id: leg.chain_id,
        amount: leg.amount.clone(),
        correction_of: leg.correction_of,
        asset_decimals: leg.asset_decimals,
        payload_json: json(leg),
    }
}

fn liquidity_target(
    recorded_at: DateTime<Utc>,
    observed_at: crate::Timestamp,
    expires_at: crate::Timestamp,
    snapshot_targets: u32,
    target: &Target,
) -> RelayLiquidityTargetDb {
    RelayLiquidityTargetDb {
        recorded_at,
        observed_at: at(observed_at),
        expires_at: at(expires_at),
        asset: target.asset.clone(),
        chain_id: target.chain_id,
        amount: target.amount.clone(),
        source: target.source.clone(),
        snapshot_targets,
        payload_json: json(target),
    }
}

fn tracked_wallet(
    recorded_at: DateTime<Utc>,
    wallet: &TrackedWallet,
    payload_json: String,
) -> RelayWalletDb {
    RelayWalletDb {
        recorded_at,
        chain_id: wallet.chain_id,
        wallet: wallet.wallet.to_string(),
        label: wallet.label.to_string(),
        payload_json,
    }
}

fn checkpoint_row(
    recorded_at: DateTime<Utc>,
    checkpoint: &BalanceCheckpoint,
    payload_json: String,
) -> RelayCheckpointDb {
    RelayCheckpointDb {
        recorded_at,
        chain_id: checkpoint.key.chain_id(),
        wallet: checkpoint.key.wallet.to_string(),
        asset: checkpoint.key.asset.to_string(),
        block: checkpoint.at.number,
        balance: checkpoint.balance.to_string(),
        pinned: checkpoint.at.pinned,
        block_hash: checkpoint
            .at
            .hash
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        observed_at: at(checkpoint.observed_at),
        source: variant_name(&checkpoint.source),
        payload_json,
    }
}

fn execution_row(
    recorded_at: DateTime<Utc>,
    execution: &Execution,
    payload_json: String,
) -> RelayExecutionDb {
    let (fee_payer, fee_asset, fee_amount) = match &execution.fee {
        Some(fee) => (
            fee.payer.to_string(),
            fee.asset.to_string(),
            fee.amount.to_string(),
        ),
        None => (String::new(), String::new(), String::new()),
    };
    let confirmations = match &execution.finality {
        Finality::Pending { confirmations } => *confirmations,
        _ => 0,
    };
    RelayExecutionDb {
        recorded_at,
        chain_id: execution.id.chain_id,
        tx_id: execution.id.tx.to_string(),
        block: execution.block,
        block_hash: execution
            .block_hash
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        timestamp: execution.timestamp.map(at),
        status: variant_name(&execution.status),
        finality: variant_name(&execution.finality),
        confirmations,
        fee_payer,
        fee_asset,
        fee_amount,
        fee_included_in_movements: execution.fee_included_in_movements,
        order_refs: execution
            .order_refs
            .iter()
            .map(ToString::to_string)
            .collect(),
        roles: execution.roles.iter().map(variant_name).collect(),
        discovered_via: execution.discovered_via.iter().map(variant_name).collect(),
        gaps: execution.gaps.iter().map(variant_name).collect(),
        payload_json,
    }
}

fn movement_row(
    recorded_at: DateTime<Utc>,
    movement: &Movement,
    payload_json: String,
) -> RelayMovementDb {
    RelayMovementDb {
        recorded_at,
        chain_id: movement.id.execution.chain_id,
        tx_id: movement.id.execution.tx.to_string(),
        position: movement.id.source.to_string(),
        wallet: movement.wallet.to_string(),
        asset: movement.asset.to_string(),
        delta: movement.delta.to_string(),
        kind: variant_name(&movement.kind),
        counterparty: movement
            .counterparty
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        block: movement.block,
        pre_baseline: movement.pre_baseline,
        payload_json,
    }
}

fn order_row(recorded_at: DateTime<Utc>, order: &OrderLink, payload_json: String) -> RelayOrderDb {
    let text = |address: &Option<Address>| {
        address
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default()
    };
    RelayOrderDb {
        recorded_at,
        request_id: order.request_id.to_string(),
        status: order.status.to_string(),
        origin_chain_id: order.origin_chain_id,
        destination_chain_id: order.destination_chain_id,
        user: text(&order.user),
        recipient: text(&order.recipient),
        sponsor: text(&order.sponsor),
        legs: order.legs.len() as u32,
        fail_reason: order
            .fail_reason
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        source_updated_at: at(order.source_updated_at),
        payload_json,
    }
}

fn order_leg(
    recorded_at: DateTime<Utc>,
    order: &OrderLink,
    leg_index: u32,
    leg: &OrderLeg,
) -> RelayOrderLegDb {
    RelayOrderLegDb {
        recorded_at,
        request_id: order.request_id.to_string(),
        order_status: order.status.to_string(),
        leg_index,
        role: variant_name(&leg.role),
        chain_id: leg.chain_id,
        tx_id: leg.tx.to_string(),
        block: leg.block,
        status: variant_name(&leg.status),
        payload_json: json(leg),
    }
}

fn internal_event_row(
    recorded_at: DateTime<Utc>,
    internal: &InternalEvent,
    payload_json: String,
) -> RelayInternalEventDb {
    RelayInternalEventDb {
        recorded_at,
        event_id: internal.id,
        chain_id: internal.key.chain_id(),
        wallet: internal.key.wallet.to_string(),
        asset: internal.key.asset.to_string(),
        delta: internal.delta.to_string(),
        balance_after: internal.balance_after.to_string(),
        context: internal.context.to_string(),
        request_id: internal
            .request_id
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        request_id_source: variant_name(&internal.request_id_source),
        created_at: at(internal.created_at),
        semantics: variant_name(&internal.semantics),
        certainty: variant_name(&internal.certainty),
        payload_json,
    }
}

fn internal_baseline_row(
    recorded_at: DateTime<Utc>,
    baseline: &InternalBalance,
    payload_json: String,
) -> RelayInternalBaselineDb {
    RelayInternalBaselineDb {
        recorded_at,
        chain_id: baseline.key.chain_id(),
        wallet: baseline.key.wallet.to_string(),
        asset: baseline.key.asset.to_string(),
        amount: baseline.amount.to_string(),
        read_at: at(baseline.read_at),
        payload_json,
    }
}

fn claim_row(recorded_at: DateTime<Utc>, claim: &Claim, payload_json: String) -> RelayClaimDb {
    RelayClaimDb {
        recorded_at,
        claim_id: claim.claim_id.to_string(),
        chain_id: claim.asset.chain_id,
        wallet: claim.wallet.to_string(),
        recipient: claim.recipient.to_string(),
        asset: claim.asset.to_string(),
        amount: claim.amount.to_string(),
        tx_id: claim
            .tx
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        status: match &claim.status {
            ClaimStatus::Pending => "pending".to_owned(),
            ClaimStatus::Confirmed => "confirmed".to_owned(),
            ClaimStatus::Other(text) => text.to_string(),
        },
        created_at: at(claim.created_at),
        source_updated_at: at(claim.source_updated_at),
        payout_execution: claim
            .payout_execution
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        payload_json,
    }
}

fn coverage_row(
    recorded_at: DateTime<Utc>,
    gap: &CoverageGap,
    payload_json: String,
) -> RelayCoverageDb {
    let (scope_kind, scope) = match &gap.scope {
        CoverageScope::Wallet(key) => ("wallet", key.to_string()),
        CoverageScope::Holding(key) => ("holding", key.to_string()),
        CoverageScope::Execution(id) => ("execution", id.to_string()),
        CoverageScope::Asset(asset) => ("asset", asset.to_string()),
        CoverageScope::Order(request_id) => ("order", request_id.to_string()),
        CoverageScope::Source(source) => ("source", source.to_string()),
    };
    RelayCoverageDb {
        recorded_at,
        gap_key: gap.key(),
        scope_kind: scope_kind.to_owned(),
        scope,
        kind: variant_name(&gap.kind),
        detail: gap.detail.to_string(),
        first_seen: at(gap.first_seen),
        last_seen: at(gap.last_seen),
        occurrences: gap.occurrences,
        payload_json,
    }
}

fn reconciliation_row(
    recorded_at: DateTime<Utc>,
    reconciliation: &Reconciliation,
    payload_json: String,
) -> RelayReconciliationDb {
    let (status, status_reason) = match &reconciliation.status {
        ReconciliationStatus::Reconciled => ("reconciled", String::new()),
        ReconciliationStatus::Discrepancy => ("discrepancy", String::new()),
        ReconciliationStatus::Unverifiable(reason) => ("unverifiable", reason.to_string()),
    };
    RelayReconciliationDb {
        recorded_at,
        chain_id: reconciliation.key.chain_id(),
        wallet: reconciliation.key.wallet.to_string(),
        asset: reconciliation.key.asset.to_string(),
        status: status.to_owned(),
        status_reason,
        opening_block: reconciliation.opening.at.number,
        opening_balance: reconciliation.opening.balance.to_string(),
        observed_block: reconciliation.observed.at.number,
        observed_balance: reconciliation.observed.balance.to_string(),
        covered_movements: reconciliation.covered_movements.to_string(),
        movements_counted: reconciliation.movements_counted,
        expected: reconciliation.expected.to_string(),
        difference: reconciliation.difference.to_string(),
        caveats: reconciliation
            .caveats
            .iter()
            .map(ToString::to_string)
            .collect(),
        computed_at: at(reconciliation.computed_at),
        payload_json,
    }
}

fn cursor_row(recorded_at: DateTime<Utc>, cursor: &Cursor, payload_json: String) -> RelayCursorDb {
    RelayCursorDb {
        recorded_at,
        name: cursor.name.to_string(),
        value: cursor.value.to_string(),
        updated_at: at(cursor.updated_at),
        payload_json,
    }
}
