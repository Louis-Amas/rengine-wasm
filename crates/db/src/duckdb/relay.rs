//! `DuckDB` recovery store for Relay tracking events.
//!
//! One table per [`RelayEvent`] variant. Each row carries the typed columns
//! that form the upsert key (plus a few inspection columns) and a
//! `payload_json` column holding the exact `serde_json` encoding of the
//! event. Loading deserializes `payload_json` back into [`RelayEvent`], so
//! every field — amounts, chain points, gaps, roles, cursors — round-trips
//! exactly and nothing is re-assembled from typed columns.
//!
//! Money is stored as canonical `Amount` text (`VARCHAR`), never as
//! `DECIMAL(28,18)`: Relay assets range from 0 to 28 decimals and mantissas
//! run to 29 digits, which a fixed-scale `DECIMAL` would either reject or
//! silently round. Enum columns (`status`, `kind`, `finality`) hold the
//! variant's `serde` form: the bare name for plain enums (`success`,
//! `transfer`), compact JSON for tagged ones (`{"kind":"final"}`,
//! `{"kind":"pending","confirmations":3}`).
//! `TIMESTAMP` columns (microsecond precision) exist for inspection only;
//! `payload_json` keeps the exact value.
//!
//! Upsert semantics: one transaction per batch, `INSERT … ON CONFLICT DO
//! UPDATE` per table using vectorized staging, keyed as documented on each payload type. A batch that
//! carries the same key twice (an execution re-emitted after an order linked
//! it, a coverage gap bumped twice in one crank) collapses to its last
//! occurrence before writing, so replaying a batch leaves the recovery projection unchanged and
//! mutable rows (orders, claims, executions, coverage counters,
//! reconciliations, cursors) are updated in place. Analytic history is appended
//! before this collapse, in the same transaction; source deduplication belongs
//! to RelayState.

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use duckdb::{params, Connection};
use rengine_types::{relay::RelayEvent, Timestamp};
use serde::Serialize;
use serde_json::Value;
use std::collections::{hash_map::Entry, HashMap};

/// Table DDL, run once when the actor opens its connection. Idempotent.
pub(super) const CREATE_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS relay_liquidity (
    sequence UBIGINT PRIMARY KEY, payload_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_liquidity_targets (
    singleton BOOLEAN PRIMARY KEY, payload_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_invalidated_evidence (
    payload_json TEXT NOT NULL PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS relay_asset (
    asset        TEXT     NOT NULL PRIMARY KEY,
    chain_id     UBIGINT  NOT NULL,
    decimals     UTINYINT NOT NULL,
    symbol       TEXT     NOT NULL,
    payload_json TEXT     NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_wallet (
    chain_id     UBIGINT NOT NULL,
    wallet       TEXT    NOT NULL,
    label        TEXT    NOT NULL,
    payload_json TEXT    NOT NULL,
    PRIMARY KEY (chain_id, wallet)
);
CREATE TABLE IF NOT EXISTS relay_checkpoint (
    chain_id     UBIGINT   NOT NULL,
    wallet       TEXT      NOT NULL,
    asset        TEXT      NOT NULL,
    block        UBIGINT   NOT NULL,
    balance      VARCHAR   NOT NULL,
    pinned       BOOLEAN   NOT NULL,
    hash         TEXT,
    observed_at  TIMESTAMP NOT NULL,
    source_json  TEXT      NOT NULL,
    payload_json TEXT      NOT NULL,
    PRIMARY KEY (chain_id, wallet, asset, block)
);
CREATE TABLE IF NOT EXISTS relay_execution (
    chain_id     UBIGINT NOT NULL,
    tx_id        TEXT    NOT NULL,
    block        UBIGINT NOT NULL,
    status       TEXT    NOT NULL,
    finality     TEXT    NOT NULL,
    fee_payer    TEXT,
    fee_asset    TEXT,
    fee_amount   VARCHAR,
    payload_json TEXT    NOT NULL,
    PRIMARY KEY (chain_id, tx_id)
);
CREATE TABLE IF NOT EXISTS relay_movement (
    chain_id     UBIGINT NOT NULL,
    tx_id        TEXT    NOT NULL,
    position     TEXT    NOT NULL,
    wallet       TEXT    NOT NULL,
    asset        TEXT    NOT NULL,
    delta        VARCHAR NOT NULL,
    kind         TEXT    NOT NULL,
    block        UBIGINT NOT NULL,
    pre_baseline BOOLEAN NOT NULL,
    payload_json TEXT    NOT NULL,
    PRIMARY KEY (chain_id, tx_id, position, wallet)
);
CREATE TABLE IF NOT EXISTS relay_order (
    request_id   TEXT      NOT NULL PRIMARY KEY,
    status       TEXT      NOT NULL,
    updated_at   TIMESTAMP NOT NULL,
    payload_json TEXT      NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_internal_event (
    event_id     BIGINT    NOT NULL PRIMARY KEY,
    chain_id     UBIGINT   NOT NULL,
    wallet       TEXT      NOT NULL,
    asset        TEXT      NOT NULL,
    delta        VARCHAR   NOT NULL,
    context      TEXT      NOT NULL,
    request_id   TEXT,
    created_at   TIMESTAMP NOT NULL,
    payload_json TEXT      NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_internal_baseline (
    chain_id     UBIGINT   NOT NULL,
    wallet       TEXT      NOT NULL,
    asset        TEXT      NOT NULL,
    amount       VARCHAR   NOT NULL,
    read_at      TIMESTAMP NOT NULL,
    payload_json TEXT      NOT NULL,
    PRIMARY KEY (chain_id, wallet, asset)
);
CREATE TABLE IF NOT EXISTS relay_claim (
    claim_id     TEXT      NOT NULL PRIMARY KEY,
    chain_id     UBIGINT   NOT NULL,
    wallet       TEXT      NOT NULL,
    asset        TEXT      NOT NULL,
    amount       VARCHAR   NOT NULL,
    status       TEXT      NOT NULL,
    tx_id        TEXT,
    updated_at   TIMESTAMP NOT NULL,
    payload_json TEXT      NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_coverage (
    gap_key      TEXT      NOT NULL PRIMARY KEY,
    occurrences  UINTEGER  NOT NULL,
    last_seen    TIMESTAMP NOT NULL,
    payload_json TEXT      NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_reconciliation (
    chain_id     UBIGINT   NOT NULL,
    wallet       TEXT      NOT NULL,
    asset        TEXT      NOT NULL,
    status       TEXT      NOT NULL,
    difference   VARCHAR   NOT NULL,
    block        UBIGINT   NOT NULL,
    computed_at  TIMESTAMP NOT NULL,
    payload_json TEXT      NOT NULL,
    PRIMARY KEY (chain_id, wallet, asset)
);
CREATE TABLE IF NOT EXISTS relay_cursor (
    name         TEXT      NOT NULL PRIMARY KEY,
    value        TEXT      NOT NULL,
    updated_at   TIMESTAMP NOT NULL,
    payload_json TEXT      NOT NULL
);
"#;

/// Tables in the order `RelayState::restore_event` wants them replayed
/// (assets, wallets, checkpoints, executions, movements, orders, internal
/// events, baselines, claims, coverage, reconciliations, cursors), each with
/// the `ORDER BY` that makes its replay deterministic.
const LOAD_ORDER: &[(&str, &str)] = &[
    ("relay_liquidity", "sequence"),
    ("relay_liquidity_targets", "singleton"),
    ("relay_asset", "asset"),
    ("relay_wallet", "chain_id, wallet"),
    ("relay_checkpoint", "block, chain_id, wallet, asset"),
    ("relay_execution", "chain_id, tx_id"),
    ("relay_movement", "chain_id, tx_id, position, wallet"),
    ("relay_order", "request_id"),
    ("relay_internal_event", "event_id"),
    ("relay_internal_baseline", "chain_id, wallet, asset"),
    ("relay_claim", "claim_id"),
    ("relay_coverage", "gap_key"),
    ("relay_reconciliation", "chain_id, wallet, asset"),
    ("relay_cursor", "name"),
];

const UPSERT_ASSET: &str = r#"
INSERT INTO relay_asset (asset, chain_id, decimals, symbol, payload_json)
VALUES (?1, ?2, ?3, ?4, ?5)
ON CONFLICT (asset) DO UPDATE SET
    chain_id = EXCLUDED.chain_id,
    decimals = EXCLUDED.decimals,
    symbol = EXCLUDED.symbol,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_WALLET: &str = r#"
INSERT INTO relay_wallet (chain_id, wallet, label, payload_json)
VALUES (?1, ?2, ?3, ?4)
ON CONFLICT (chain_id, wallet) DO UPDATE SET
    label = EXCLUDED.label,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_CHECKPOINT: &str = r#"
INSERT INTO relay_checkpoint (
    chain_id, wallet, asset, block, balance, pinned, hash, observed_at, source_json, payload_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
ON CONFLICT (chain_id, wallet, asset, block) DO UPDATE SET
    balance = EXCLUDED.balance,
    pinned = EXCLUDED.pinned,
    hash = EXCLUDED.hash,
    observed_at = EXCLUDED.observed_at,
    source_json = EXCLUDED.source_json,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_EXECUTION: &str = r#"
INSERT INTO relay_execution (
    chain_id, tx_id, block, status, finality, fee_payer, fee_asset, fee_amount, payload_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
ON CONFLICT (chain_id, tx_id) DO UPDATE SET
    block = EXCLUDED.block,
    status = EXCLUDED.status,
    finality = EXCLUDED.finality,
    fee_payer = EXCLUDED.fee_payer,
    fee_asset = EXCLUDED.fee_asset,
    fee_amount = EXCLUDED.fee_amount,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_MOVEMENT: &str = r#"
INSERT INTO relay_movement (
    chain_id, tx_id, position, wallet, asset, delta, kind, block, pre_baseline, payload_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
ON CONFLICT (chain_id, tx_id, position, wallet) DO UPDATE SET
    asset = EXCLUDED.asset,
    delta = EXCLUDED.delta,
    kind = EXCLUDED.kind,
    block = EXCLUDED.block,
    pre_baseline = EXCLUDED.pre_baseline,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_ORDER: &str = r#"
INSERT INTO relay_order (request_id, status, updated_at, payload_json)
VALUES (?1, ?2, ?3, ?4)
ON CONFLICT (request_id) DO UPDATE SET
    status = EXCLUDED.status,
    updated_at = EXCLUDED.updated_at,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_INTERNAL_EVENT: &str = r#"
INSERT INTO relay_internal_event (
    event_id, chain_id, wallet, asset, delta, context, request_id, created_at, payload_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
ON CONFLICT (event_id) DO UPDATE SET
    chain_id = EXCLUDED.chain_id,
    wallet = EXCLUDED.wallet,
    asset = EXCLUDED.asset,
    delta = EXCLUDED.delta,
    context = EXCLUDED.context,
    request_id = EXCLUDED.request_id,
    created_at = EXCLUDED.created_at,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_INTERNAL_BASELINE: &str = r#"
INSERT INTO relay_internal_baseline (chain_id, wallet, asset, amount, read_at, payload_json)
VALUES (?1, ?2, ?3, ?4, ?5, ?6)
ON CONFLICT (chain_id, wallet, asset) DO UPDATE SET
    amount = EXCLUDED.amount,
    read_at = EXCLUDED.read_at,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_CLAIM: &str = r#"
INSERT INTO relay_claim (
    claim_id, chain_id, wallet, asset, amount, status, tx_id, updated_at, payload_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
ON CONFLICT (claim_id) DO UPDATE SET
    chain_id = EXCLUDED.chain_id,
    wallet = EXCLUDED.wallet,
    asset = EXCLUDED.asset,
    amount = EXCLUDED.amount,
    status = EXCLUDED.status,
    tx_id = EXCLUDED.tx_id,
    updated_at = EXCLUDED.updated_at,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_COVERAGE: &str = r#"
INSERT INTO relay_coverage (gap_key, occurrences, last_seen, payload_json)
VALUES (?1, ?2, ?3, ?4)
ON CONFLICT (gap_key) DO UPDATE SET
    occurrences = EXCLUDED.occurrences,
    last_seen = EXCLUDED.last_seen,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_RECONCILIATION: &str = r#"
INSERT INTO relay_reconciliation (
    chain_id, wallet, asset, status, difference, block, computed_at, payload_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
ON CONFLICT (chain_id, wallet, asset) DO UPDATE SET
    status = EXCLUDED.status,
    difference = EXCLUDED.difference,
    block = EXCLUDED.block,
    computed_at = EXCLUDED.computed_at,
    payload_json = EXCLUDED.payload_json;"#;

const UPSERT_CURSOR: &str = r#"
INSERT INTO relay_cursor (name, value, updated_at, payload_json)
VALUES (?1, ?2, ?3, ?4)
ON CONFLICT (name) DO UPDATE SET
    value = EXCLUDED.value,
    updated_at = EXCLUDED.updated_at,
    payload_json = EXCLUDED.payload_json;"#;

/// Create every recovery table (no-op when they already exist).
pub(super) fn create_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(CREATE_SQL)
        .context("create relay recovery tables")
}

/// Persist a batch in one transaction. Duplicate keys inside the batch keep
/// their last occurrence; a key that already exists in the table is updated
/// in place. An empty batch commits nothing.
pub(super) fn upsert(
    conn: &mut Connection,
    events: Vec<RelayEvent>,
    outbox_limit: u64,
) -> Result<()> {
    commit_batches(
        conn,
        vec![rengine_types::db::RelayWriteBatch {
            events,
            recorded_at: chrono::Utc::now(),
        }],
        outbox_limit,
    )
}

pub(super) fn commit_batches(
    conn: &mut Connection,
    batches: Vec<rengine_types::db::RelayWriteBatch>,
    outbox_limit: u64,
) -> Result<()> {
    let encoding_started = std::time::Instant::now();
    // Capture every transition before collapsing the recovery projection.
    let records: Vec<_> = batches.iter().flat_map(|batch| batch.events.iter()
        .filter(|event| !matches!(event, RelayEvent::Cursor(c) if c.name.starts_with("relay:kafka:row:")))
        .flat_map(|event| rengine_types::db::relay_records(event, batch.recorded_at))).collect();
    let pending = crate::outbox::encode(&records)?;
    rengine_metrics::latencies::record_latency("relay|persistence|encode", encoding_started);
    rengine_metrics::counters::add_counter(
        "relay|persistence|encoded_bytes",
        crate::outbox::size(&pending),
    );
    let _commit_timer =
        rengine_metrics::operational::Timer::new("relay|persistence|duckdb_transaction");
    let events = batches.into_iter().flat_map(|batch| batch.events).collect();
    let tx = conn.transaction()?;
    let export_sequence = crate::outbox::append(&tx, &pending, outbox_limit)?;
    let (events, invalidated) = collapse_batch(events);
    // Evidence observed and invalidated within one crank never reaches the
    // projection tables; archive it like evidence invalidated later.
    for event in &invalidated {
        tx.execute(
            "INSERT OR IGNORE INTO relay_invalidated_evidence VALUES (?1)",
            params![serde_json::to_string(event)?],
        )?;
    }
    let mut bulk = BulkUpserts::new(&tx);
    for event in &events {
        upsert_one(&tx, &mut bulk, event)
            .with_context(|| format!("relay upsert `{}`", row_key(event)))?;
    }
    bulk.flush()?;
    drop(bulk);
    if let Some(sequence) = export_sequence {
        // Receipts are part of the same recovery transaction. Appending them
        // as a vector avoids one DuckDB statement execution per event.
        let mut receipts = BulkUpserts::new(&tx);
        let mut keys = std::collections::BTreeSet::new();
        for event in &events {
            if let Some(key) = rengine_types::relay::compaction::recovery_key(event) {
                keys.insert(key);
            }
        }
        for key in keys {
            receipts.append(
                "INSERT INTO relay_export_receipt VALUES (?, ?) ON CONFLICT (event_key) DO UPDATE SET required_sequence = excluded.required_sequence;",
                params![key, sequence],
            )?;
        }
        receipts.flush()?;
    }
    tx.commit().context("commit relay upsert")
}

/// Every persisted event in [`LOAD_ORDER`]. A row whose payload no longer
/// deserializes fails the whole load: a recovery store that silently skips
/// rows would restart the tracker from a state it cannot vouch for.
pub(super) fn load(conn: &Connection) -> Result<Vec<RelayEvent>> {
    let mut events = Vec::new();
    for (table, order_by) in LOAD_ORDER {
        let mut stmt = conn.prepare(&format!(
            "SELECT payload_json FROM {table} ORDER BY {order_by};"
        ))?;
        let payloads = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for payload in payloads {
            let payload = payload?;
            let event = serde_json::from_str::<RelayEvent>(&payload)
                .with_context(|| format!("corrupt `{table}` payload: {payload}"))?;
            events.push(event);
        }
    }
    Ok(events)
}

/// Row identity as `<kind>|<primary key>`: the batch-collapse key, and the
/// name a failing row gets in errors.
pub(super) fn row_key(event: &RelayEvent) -> String {
    let kind = event.kind();
    match event {
        RelayEvent::Liquidity(record) => format!("{kind}|{}", record.sequence),
        RelayEvent::LiquidityTargets(_) => kind.to_string(),
        RelayEvent::Asset(meta) => format!("{kind}|{}", meta.id),
        RelayEvent::Wallet(wallet) => format!("{kind}|{}", wallet.key()),
        RelayEvent::Checkpoint(checkpoint) => {
            format!("{kind}|{}|{}", checkpoint.key, checkpoint.at.number)
        }
        RelayEvent::Execution(execution) => format!("{kind}|{}", execution.id),
        RelayEvent::Movement(movement) => format!("{kind}|{}", movement.id),
        RelayEvent::Order(order) => format!("{kind}|{}", order.request_id),
        RelayEvent::InternalEvent(event) => format!("{kind}|{}", event.id),
        RelayEvent::InternalBaseline(baseline) => format!("{kind}|{}", baseline.key),
        RelayEvent::Claim(claim) => format!("{kind}|{}", claim.claim_id),
        RelayEvent::Coverage(gap) => format!("{kind}|{}", gap.key()),
        RelayEvent::Reconciliation(reconciliation) => format!("{kind}|{}", reconciliation.key),
        RelayEvent::Cursor(cursor) => format!("{kind}|{}", cursor.name),
        RelayEvent::MovementsInvalidated(id) => format!("{kind}|{id}"),
        RelayEvent::CheckpointsInvalidated {
            chain_id,
            from_block,
        } => format!("{kind}|{chain_id}|{from_block}"),
        RelayEvent::CoverageResolved(key) => format!("{kind}|{key}"),
    }
}

/// Keep the last event per row key, preserving first-seen order otherwise.
/// `DuckDB` must never see the same key twice in one transaction, and the
/// last emission is the freshest state anyway. Movements and checkpoints
/// that an invalidation later in the same batch orphans are returned
/// separately so the caller can archive them.
fn collapse_batch(events: Vec<RelayEvent>) -> (Vec<RelayEvent>, Vec<RelayEvent>) {
    let mut slots: HashMap<String, usize> = HashMap::with_capacity(events.len());
    let mut collapsed: Vec<RelayEvent> = Vec::with_capacity(events.len());
    let mut invalidated: Vec<RelayEvent> = Vec::new();
    for event in events {
        if matches!(
            event,
            RelayEvent::MovementsInvalidated(_) | RelayEvent::CheckpointsInvalidated { .. }
        ) {
            let orphaned = |prior: &RelayEvent| match (&event, prior) {
                (RelayEvent::MovementsInvalidated(id), RelayEvent::Movement(m)) => {
                    &m.id.execution == id
                }
                (
                    RelayEvent::CheckpointsInvalidated {
                        chain_id,
                        from_block,
                    },
                    RelayEvent::Checkpoint(cp),
                ) => cp.key.chain_id() == *chain_id && cp.at.number >= *from_block,
                _ => false,
            };
            let (dropped, kept): (Vec<_>, Vec<_>) =
                collapsed.into_iter().partition(|prior| orphaned(prior));
            invalidated.extend(dropped);
            collapsed = kept;
            slots = collapsed
                .iter()
                .enumerate()
                .map(|(index, e)| (row_key(e), index))
                .collect();
        }
        match slots.entry(row_key(&event)) {
            Entry::Occupied(slot) => collapsed[*slot.get()] = event,
            Entry::Vacant(slot) => {
                slot.insert(collapsed.len());
                collapsed.push(event);
            }
        }
    }
    (collapsed, invalidated)
}

/// The variant's `serde` form: the bare name when it serializes as a string
/// (`success`, `transfer`), compact JSON otherwise (`{"kind":"final"}`,
/// `{"kind":"pending","confirmations":3}`).
fn enum_text<T: Serialize>(value: &T) -> Result<String> {
    Ok(match serde_json::to_value(value)? {
        Value::String(text) => text,
        other => other.to_string(),
    })
}

/// RFC 3339 at microsecond precision — what the `TIMESTAMP` inspection
/// columns can hold. The exact instant lives in `payload_json`.
fn timestamp_text(at: Timestamp) -> String {
    DateTime::<Utc>::from(at).to_rfc3339_opts(SecondsFormat::Micros, false)
}

// Append normal projections in vectors. Flush before any invalidation so
// archive/delete/replacement order remains exactly the event order, in the
// same transaction as the source acknowledgement. SQL comes only from the
// static UPSERT_* statements below, never from a payload.
struct BulkUpserts<'a> {
    conn: &'a Connection,
    pending: HashMap<&'static str, duckdb::Appender<'a>>,
}
impl<'a> BulkUpserts<'a> {
    fn new(conn: &'a Connection) -> Self {
        Self {
            conn,
            pending: HashMap::new(),
        }
    }
    fn append(&mut self, sql: &'static str, params: impl duckdb::AppenderParams) -> Result<()> {
        if !self.pending.contains_key(sql) {
            let table = sql
                .split_whitespace()
                .nth(2)
                .expect("static INSERT INTO table");
            let stage = format!("{table}_staging");
            self.conn.execute_batch(&format!("CREATE TEMP TABLE IF NOT EXISTS {stage} AS SELECT * FROM {table} WHERE FALSE; DELETE FROM {stage};"))?;
            self.pending.insert(sql, self.conn.appender(&stage)?);
        }
        self.pending
            .get_mut(sql)
            .expect("created")
            .append_row(params)?;
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        for (sql, mut appender) in self.pending.drain() {
            appender.flush()?;
            drop(appender);
            let table = sql
                .split_whitespace()
                .nth(2)
                .expect("static INSERT INTO table");
            let conflict = sql.split_once("ON CONFLICT").expect("static upsert").1;
            self.conn.execute_batch(&format!("INSERT INTO {table} SELECT * FROM {table}_staging ON CONFLICT{conflict} DELETE FROM {table}_staging;"))?;
        }
        Ok(())
    }
}

fn upsert_one(conn: &Connection, bulk: &mut BulkUpserts<'_>, event: &RelayEvent) -> Result<()> {
    if matches!(
        event,
        RelayEvent::Liquidity(_)
            | RelayEvent::LiquidityTargets(_)
            | RelayEvent::MovementsInvalidated(_)
            | RelayEvent::CheckpointsInvalidated { .. }
            | RelayEvent::CoverageResolved(_)
    ) {
        bulk.flush()?;
    }
    let payload = serde_json::to_string(event).context("serialize relay event")?;
    match event {
        RelayEvent::Liquidity(record) => {
            let mut query =
                conn.prepare("SELECT payload_json FROM relay_liquidity WHERE sequence = ?1")?;
            let mut rows = query.query(params![record.sequence])?;
            if let Some(row) = rows.next()? {
                let old: String = row.get(0)?;
                anyhow::ensure!(
                    old == payload,
                    "conflicting liquidity journal sequence {}",
                    record.sequence
                );
                return Ok(());
            }
            drop(rows);
            drop(query);
            conn.execute(
                "INSERT INTO relay_liquidity VALUES (?1, ?2)",
                params![record.sequence, payload],
            )?;
        }
        RelayEvent::LiquidityTargets(_) => {
            conn.execute("INSERT INTO relay_liquidity_targets VALUES (true, ?1) ON CONFLICT (singleton) DO UPDATE SET payload_json = EXCLUDED.payload_json",
                params![payload])?;
        }
        RelayEvent::MovementsInvalidated(id) => {
            for table in ["relay_movement", "relay_execution"] {
                conn.execute(&format!("INSERT OR IGNORE INTO relay_invalidated_evidence SELECT payload_json FROM {table} WHERE chain_id = ?1 AND tx_id = ?2"), params![id.chain_id, id.tx.to_string()])?;
            }
            conn.execute(
                "DELETE FROM relay_movement WHERE chain_id = ?1 AND tx_id = ?2",
                params![id.chain_id, id.tx.to_string()],
            )?;
        }
        RelayEvent::CheckpointsInvalidated {
            chain_id,
            from_block,
        } => {
            conn.execute("INSERT OR IGNORE INTO relay_invalidated_evidence SELECT payload_json FROM relay_checkpoint WHERE chain_id = ?1 AND block >= ?2", params![chain_id, from_block])?;
            conn.execute(
                "DELETE FROM relay_checkpoint WHERE chain_id = ?1 AND block >= ?2",
                params![chain_id, from_block],
            )?;
        }
        RelayEvent::CoverageResolved(key) => {
            conn.execute(
                "DELETE FROM relay_coverage WHERE gap_key = ?1",
                params![key.as_str()],
            )?;
        }
        RelayEvent::Asset(meta) => {
            bulk.append(
                UPSERT_ASSET,
                params![
                    meta.id.to_string(),
                    meta.id.chain_id,
                    meta.decimals,
                    meta.symbol.as_str(),
                    payload,
                ],
            )?;
        }
        RelayEvent::Wallet(wallet) => {
            bulk.append(
                UPSERT_WALLET,
                params![
                    wallet.chain_id,
                    wallet.wallet.to_string(),
                    wallet.label.as_str(),
                    payload,
                ],
            )?;
        }
        RelayEvent::Checkpoint(checkpoint) => {
            bulk.append(
                UPSERT_CHECKPOINT,
                params![
                    checkpoint.key.chain_id(),
                    checkpoint.key.wallet.to_string(),
                    checkpoint.key.asset.to_string(),
                    checkpoint.at.number,
                    checkpoint.balance.to_string(),
                    checkpoint.at.pinned,
                    checkpoint.at.hash.as_deref(),
                    timestamp_text(checkpoint.observed_at),
                    serde_json::to_string(&checkpoint.source)?,
                    payload,
                ],
            )?;
        }
        RelayEvent::Execution(execution) => {
            let (fee_payer, fee_asset, fee_amount) = match &execution.fee {
                Some(fee) => (
                    Some(fee.payer.to_string()),
                    Some(fee.asset.to_string()),
                    Some(fee.amount.to_string()),
                ),
                None => (None, None, None),
            };
            bulk.append(
                UPSERT_EXECUTION,
                params![
                    execution.id.chain_id,
                    execution.id.tx.to_string(),
                    execution.block,
                    enum_text(&execution.status)?,
                    enum_text(&execution.finality)?,
                    fee_payer,
                    fee_asset,
                    fee_amount,
                    payload,
                ],
            )?;
        }
        RelayEvent::Movement(movement) => {
            bulk.append(
                UPSERT_MOVEMENT,
                params![
                    movement.id.execution.chain_id,
                    movement.id.execution.tx.to_string(),
                    movement.id.source.to_string(),
                    movement.wallet.to_string(),
                    movement.asset.to_string(),
                    movement.delta.to_string(),
                    enum_text(&movement.kind)?,
                    movement.block,
                    movement.pre_baseline,
                    payload,
                ],
            )?;
        }
        RelayEvent::Order(order) => {
            bulk.append(
                UPSERT_ORDER,
                params![
                    order.request_id.as_str(),
                    order.status.as_str(),
                    timestamp_text(order.source_updated_at),
                    payload,
                ],
            )?;
        }
        RelayEvent::InternalEvent(internal) => {
            bulk.append(
                UPSERT_INTERNAL_EVENT,
                params![
                    internal.id,
                    internal.key.chain_id(),
                    internal.key.wallet.to_string(),
                    internal.key.asset.to_string(),
                    internal.delta.to_string(),
                    internal.context.as_str(),
                    internal.request_id.as_deref(),
                    timestamp_text(internal.created_at),
                    payload,
                ],
            )?;
        }
        RelayEvent::InternalBaseline(baseline) => {
            bulk.append(
                UPSERT_INTERNAL_BASELINE,
                params![
                    baseline.key.chain_id(),
                    baseline.key.wallet.to_string(),
                    baseline.key.asset.to_string(),
                    baseline.amount.to_string(),
                    timestamp_text(baseline.read_at),
                    payload,
                ],
            )?;
        }
        RelayEvent::Claim(claim) => {
            bulk.append(
                UPSERT_CLAIM,
                params![
                    claim.claim_id.as_str(),
                    claim.asset.chain_id,
                    claim.wallet.to_string(),
                    claim.asset.to_string(),
                    claim.amount.to_string(),
                    enum_text(&claim.status)?,
                    claim.tx.as_ref().map(ToString::to_string),
                    timestamp_text(claim.source_updated_at),
                    payload,
                ],
            )?;
        }
        RelayEvent::Coverage(gap) => {
            bulk.append(
                UPSERT_COVERAGE,
                params![
                    gap.key(),
                    gap.occurrences,
                    timestamp_text(gap.last_seen),
                    payload,
                ],
            )?;
        }
        RelayEvent::Reconciliation(reconciliation) => {
            bulk.append(
                UPSERT_RECONCILIATION,
                params![
                    reconciliation.key.chain_id(),
                    reconciliation.key.wallet.to_string(),
                    reconciliation.key.asset.to_string(),
                    enum_text(&reconciliation.status)?,
                    reconciliation.difference.to_string(),
                    reconciliation.observed.at.number,
                    timestamp_text(reconciliation.computed_at),
                    payload,
                ],
            )?;
        }
        RelayEvent::Cursor(cursor) => {
            bulk.append(
                UPSERT_CURSOR,
                params![
                    cursor.name.as_str(),
                    cursor.value.as_str(),
                    timestamp_text(cursor.updated_at),
                    payload,
                ],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duckdb::DuckDb;
    use chrono::TimeZone;
    use rengine_interfaces::db::RelayRepository;
    use rengine_types::relay::{
        Address, Amount, AssetId, AssetMetaAction, BalanceCheckpoint, Certainty, ChainPoint, Claim,
        ClaimStatus, CoverageGap, CoverageScope, Cursor, DiscoverySource, EvidenceGap, Execution,
        ExecutionFee, ExecutionId, ExecutionStatus, Finality, GapKind, HoldingKey, InternalBalance,
        InternalEvent, LedgerSemantics, LegRole, Movement, MovementId, MovementKind,
        MovementSource, ObservationSource, OrderLeg, OrderLink, RawUnits, Reconciliation,
        ReconciliationStatus, RelayState, RequestIdSource, TrackedWallet, TxId, WalletKey,
        SOLANA_CHAIN_ID,
    };
    use std::collections::BTreeSet;

    #[tokio::test]
    async fn large_registry_bulk_upsert_preserves_replay_and_last_value() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let mut events: Vec<_> = (1..=20_000)
            .map(|chain_id| {
                RelayEvent::Asset(AssetMetaAction {
                    id: AssetId::native(chain_id),
                    decimals: 18,
                    symbol: "ETH".into(),
                    name: "Ether".into(),
                })
            })
            .collect();
        let replacement = RelayEvent::Asset(AssetMetaAction {
            id: AssetId::native(1),
            decimals: 6,
            symbol: "UPDATED".into(),
            name: "Updated".into(),
        });
        events.push(replacement.clone());
        events.push(RelayEvent::Cursor(Cursor {
            name: "registry-durable".into(),
            value: "yes".into(),
            updated_at: Timestamp::now(),
        }));
        db.upsert_relay_events(events.clone()).await.unwrap();
        db.upsert_relay_events(events).await.unwrap();
        let restored = db.load_relay_events().await.unwrap();
        assert_eq!(restored.len(), 20_001);
        assert!(restored.contains(&replacement));
    }

    #[tokio::test]
    async fn liquidity_journal_and_targets_survive_replay_with_atomic_offsets() {
        use rengine_types::relay::{liquidity::*, RelayAction};
        let db = DuckDb::new(":memory:").await.unwrap();
        let mut state = RelayState::default();
        let at = Timestamp::now();
        let operation = Operation {
            operation_id: operation_id(&["request_hedge", "req", "solve"]),
            operation_kind: OperationKind::RequestHedge,
            source_id: "req".into(),
            legs: vec![Leg {
                role: EntryRole::Principal,
                asset: "eth".into(),
                chain_id: 1,
                amount: "1000000000000000000".into(),
                asset_decimals: Some(18),
                correction_of: None,
            }],
        };
        let mut events = state.apply(
            RelayAction::LiquidityCommand(Command::Record { params: operation }),
            at,
        );
        events.extend(state.apply(
            RelayAction::LiquidityCommand(Command::RollbackRequest {
                request_id: "req".into(),
            }),
            at,
        ));
        let expires = (DateTime::<Utc>::from(at) + chrono::TimeDelta::seconds(90)).into();
        events.extend(state.apply(
            RelayAction::LiquidityTargets(TargetSnapshot {
                observed_at: at,
                expires_at: expires,
                targets: vec![Target {
                    asset: "eth".into(),
                    chain_id: None,
                    amount: "0".into(),
                    source: "test".into(),
                }],
            }),
            at,
        ));
        events.extend(state.apply(
            RelayAction::SetCursor(Cursor {
                name: "relay:kafka:offset:ledger:0".into(),
                value: "2".into(),
                updated_at: at,
            }),
            at,
        ));
        db.upsert_relay_events(events.clone()).await.unwrap();
        db.upsert_relay_events(events).await.unwrap();
        let mut restored = RelayState::default();
        for event in db.load_relay_events().await.unwrap() {
            restored.restore_event(event);
        }
        assert_eq!(restored, state);
        assert_eq!(
            restored.liquidity.positions().unwrap()[&("eth".into(), 1)],
            "0"
        );
        assert!(restored.liquidity_error.is_none());
        assert_eq!(restored.liquidity.sequence, 2);
    }

    #[tokio::test]
    async fn chain_settlement_survives_durable_restart_and_duplicate_delivery() {
        use rengine_types::relay::{liquidity, settlement, RelayEvent};
        let db = DuckDb::new(":memory:").await.unwrap();
        let mut book = liquidity::Book::default();
        let holding = |chain_id| rengine_types::relay::HoldingKey {
            wallet: rengine_types::relay::Address::evm(WALLET).unwrap(),
            asset: rengine_types::relay::AssetId {
                chain_id,
                asset: rengine_types::relay::AssetRef::Native,
            },
        };
        let transfer = settlement::Transfer {
            id: "persisted-transfer".into(),
            provider: "test".into(),
            source: holding(1),
            destination: holding(10),
            source_amount: Amount::parse_exact("40", 18).unwrap(),
            expected_output: Amount::parse_exact("39", 18).unwrap(),
        };
        let mut events = Vec::new();
        for command in [
            settlement::Command::Register { transfer },
            settlement::Command::Submit {
                id: "persisted-transfer".into(),
                tx: TxId::evm(TX_A).unwrap(),
            },
            settlement::Command::MarkUncertain {
                id: "persisted-transfer".into(),
            },
        ] {
            let record = book
                .apply(liquidity::Command::ChainSettlement { command })
                .unwrap()
                .unwrap();
            events.push(RelayEvent::Liquidity(record));
        }
        // Use the production commit/outbox path, then repeat its delivery.
        let batch = rengine_types::db::RelayWriteBatch {
            events,
            recorded_at: Utc::now(),
        };
        db.commit_relay_batches(vec![batch.clone()]).await.unwrap();
        db.commit_relay_batches(vec![batch]).await.unwrap();
        let mut restored = RelayState::default();
        for event in db.load_relay_events().await.unwrap() {
            restored.restore_event(event);
        }
        assert_eq!(restored.liquidity, book);
        assert!(restored.liquidity_error.is_none());
        let transfer = &restored.liquidity.settlement.operations["persisted-transfer"];
        assert_eq!(transfer.phase(), settlement::Phase::Submitted);
        assert!(transfer.uncertain);
        assert_eq!(
            transfer.view(None, None).unwrap().reserved,
            Amount::parse_exact("40", 18).unwrap()
        );
    }

    const BASE: u64 = 8453;
    const WALLET: &str = "0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2";
    const USER: &str = "0x1111111111111111111111111111111111111111";
    const RECIPIENT: &str = "0x2222222222222222222222222222222222222222";
    const USDC_BASE: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
    /// Synthetic 28-decimal and 0-decimal tokens: the two ends of the
    /// supported scale range.
    const TOKEN_28: &str = "0x3333333333333333333333333333333333333333";
    const TOKEN_0: &str = "0x4444444444444444444444444444444444444444";
    const SOL_WALLET: &str = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
    const USDC_SOL: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
    const TX_A: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";
    const TX_B: &str = "0x00000000000000000000000000000000000000000000000000000000000000bb";
    const TX_CLAIM: &str = "0x00000000000000000000000000000000000000000000000000000000000000cc";
    const SIG: &str =
        "5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW";
    const REQUEST: &str = "0x7d2a1f0c9b8e7d6c5b4a39281706f5e4d3c2b1a0";
    /// `Decimal`'s 96-bit mantissa limit: 29 digits.
    const MAX_MANTISSA: &str = "79228162514264337593543950335";
    const MAX_AT_28: &str = "7.9228162514264337593543950335";
    const MAX_AT_18: &str = "79228162514.264337593543950335";

    fn now() -> Timestamp {
        Utc.timestamp_opt(1_700_000_000, 123_456_789)
            .unwrap()
            .into()
    }

    fn later() -> Timestamp {
        Utc.timestamp_opt(1_700_000_600, 987_654_321)
            .unwrap()
            .into()
    }

    fn amount(raw: &str, decimals: u8) -> Amount {
        Amount::from_raw(&RawUnits::parse(raw).unwrap(), decimals).unwrap()
    }

    fn negative(raw: &str, decimals: u8) -> Amount {
        amount(raw, decimals).checked_neg().unwrap()
    }

    fn wallet() -> Address {
        Address::evm(WALLET).unwrap()
    }

    fn sol_wallet() -> Address {
        Address::svm(SOL_WALLET).unwrap()
    }

    fn eth() -> AssetId {
        AssetId::native(BASE)
    }

    fn usdc() -> AssetId {
        AssetId::token(BASE, Address::evm(USDC_BASE).unwrap())
    }

    fn token_28() -> AssetId {
        AssetId::token(BASE, Address::evm(TOKEN_28).unwrap())
    }

    fn token_0() -> AssetId {
        AssetId::token(BASE, Address::evm(TOKEN_0).unwrap())
    }

    fn sol() -> AssetId {
        AssetId::native(SOLANA_CHAIN_ID)
    }

    fn sol_usdc() -> AssetId {
        AssetId::token(SOLANA_CHAIN_ID, Address::svm(USDC_SOL).unwrap())
    }

    fn holding(asset: AssetId) -> HoldingKey {
        HoldingKey {
            wallet: wallet(),
            asset,
        }
    }

    fn evm_tx(tx: &str) -> TxId {
        TxId::evm(tx).unwrap()
    }

    fn checkpoint(asset: AssetId, block: u64, balance: Amount, pinned: bool) -> BalanceCheckpoint {
        BalanceCheckpoint {
            key: holding(asset),
            balance,
            at: ChainPoint {
                number: block,
                pinned,
                hash: pinned.then(|| format!("0x{block:064x}").into()),
            },
            observed_at: now(),
            source: ObservationSource::EvmMulticall,
        }
    }

    fn execution(tx: &str, block: u64, roles: &[LegRole]) -> Execution {
        Execution {
            block_hash: None,
            id: ExecutionId {
                chain_id: BASE,
                tx: evm_tx(tx),
            },
            block,
            timestamp: Some(now()),
            status: ExecutionStatus::Success,
            fee: Some(ExecutionFee {
                payer: wallet(),
                asset: eth(),
                amount: amount("21000000000000", 18),
            }),
            fee_included_in_movements: false,
            finality: Finality::Pending { confirmations: 3 },
            order_refs: BTreeSet::from([REQUEST.into()]),
            roles: roles.iter().copied().collect(),
            discovered_via: BTreeSet::from([DiscoverySource::RelayOrder, DiscoverySource::LogScan]),
            gaps: BTreeSet::from([EvidenceGap::TraceUnavailable]),
        }
    }

    fn solana_execution() -> Execution {
        Execution {
            block_hash: None,
            id: ExecutionId {
                chain_id: SOLANA_CHAIN_ID,
                tx: TxId::svm(SIG).unwrap(),
            },
            block: 250_000_000,
            timestamp: None,
            status: ExecutionStatus::Failed,
            fee: Some(ExecutionFee {
                payer: sol_wallet(),
                asset: sol(),
                amount: amount("5000", 9),
            }),
            fee_included_in_movements: true,
            finality: Finality::Final,
            order_refs: BTreeSet::new(),
            roles: BTreeSet::from([LegRole::Unlinked]),
            discovered_via: BTreeSet::from([DiscoverySource::WalletHistory]),
            gaps: BTreeSet::from([
                EvidenceGap::UnsupportedAsset { asset: sol_usdc() },
                EvidenceGap::FeeDoubleCountPrevented,
            ]),
        }
    }

    fn movements() -> Vec<Movement> {
        let base = |tx: &str, source: MovementSource| MovementId {
            execution: ExecutionId {
                chain_id: BASE,
                tx: evm_tx(tx),
            },
            source,
            wallet: wallet(),
        };
        let solana = |source: MovementSource| MovementId {
            execution: ExecutionId {
                chain_id: SOLANA_CHAIN_ID,
                tx: TxId::svm(SIG).unwrap(),
            },
            source,
            wallet: sol_wallet(),
        };
        vec![
            Movement {
                id: base(TX_A, MovementSource::EvmLog { log_index: 7 }),
                wallet: wallet(),
                asset: usdc(),
                delta: amount("1500000", 6),
                kind: MovementKind::Transfer,
                counterparty: Some(Address::evm(USER).unwrap()),
                block: 100,
                pre_baseline: false,
            },
            Movement {
                id: base(TX_A, MovementSource::EvmGasFee),
                wallet: wallet(),
                asset: eth(),
                delta: negative("21000000000000", 18),
                kind: MovementKind::Fee,
                counterparty: None,
                block: 100,
                pre_baseline: false,
            },
            Movement {
                id: base(
                    TX_B,
                    MovementSource::EvmInternalCall {
                        trace_path: "0.2.1".into(),
                    },
                ),
                wallet: wallet(),
                asset: eth(),
                delta: amount(MAX_MANTISSA, 18),
                kind: MovementKind::Transfer,
                counterparty: Some(Address::evm(USER).unwrap()),
                block: 90,
                pre_baseline: true,
            },
            Movement {
                id: solana(MovementSource::SvmToken { account_index: 4 }),
                wallet: sol_wallet(),
                asset: sol_usdc(),
                delta: negative("250000", 6),
                kind: MovementKind::Transfer,
                counterparty: None,
                block: 250_000_000,
                pre_baseline: false,
            },
            Movement {
                id: solana(MovementSource::SvmLamports { account_index: 0 }),
                wallet: sol_wallet(),
                asset: sol(),
                delta: negative("2039280", 9),
                kind: MovementKind::RentReserve,
                counterparty: None,
                block: 250_000_000,
                pre_baseline: false,
            },
        ]
    }

    fn leg(chain_id: u64, tx: TxId, role: LegRole, status: ExecutionStatus) -> OrderLeg {
        OrderLeg {
            role,
            chain_id,
            tx,
            block: Some(100),
            status,
        }
    }

    fn order(status: &str, legs: Vec<OrderLeg>, updated_at: Timestamp) -> OrderLink {
        OrderLink {
            request_id: REQUEST.into(),
            status: status.into(),
            origin_chain_id: Some(BASE),
            destination_chain_id: Some(SOLANA_CHAIN_ID),
            user: Some(Address::evm(USER).unwrap()),
            recipient: Some(sol_wallet()),
            sponsor: None,
            legs,
            fail_reason: (status == "failure").then(|| "slippage exceeded".into()),
            source_updated_at: updated_at,
        }
    }

    fn pending_order() -> OrderLink {
        order(
            "pending",
            vec![leg(
                BASE,
                evm_tx(TX_A),
                LegRole::Deposit,
                ExecutionStatus::Success,
            )],
            now(),
        )
    }

    fn failed_order() -> OrderLink {
        order(
            "failure",
            vec![
                leg(
                    BASE,
                    evm_tx(TX_A),
                    LegRole::Deposit,
                    ExecutionStatus::Success,
                ),
                leg(
                    SOLANA_CHAIN_ID,
                    TxId::svm(SIG).unwrap(),
                    LegRole::FailedAttempt,
                    ExecutionStatus::Failed,
                ),
                leg(
                    BASE,
                    evm_tx(TX_B),
                    LegRole::Refund,
                    ExecutionStatus::Success,
                ),
            ],
            later(),
        )
    }

    fn internal_event(id: i64) -> InternalEvent {
        InternalEvent {
            id,
            key: holding(usdc()),
            delta: negative("60000000", 6),
            balance_after: amount("940000000", 6),
            context: "set-pending-amount".into(),
            request_id: Some(REQUEST.into()),
            request_id_source: RequestIdSource::ContextData,
            created_at: now(),
            semantics: LedgerSemantics::Reservation,
            certainty: Certainty::Inferred,
        }
    }

    fn baseline() -> InternalBalance {
        InternalBalance {
            key: holding(usdc()),
            amount: amount("1000000000", 6),
            read_at: now(),
        }
    }

    fn claim(status: ClaimStatus, tx: Option<TxId>, payout: Option<ExecutionId>) -> Claim {
        Claim {
            claim_id: "claim-0001".into(),
            wallet: wallet(),
            recipient: Address::evm(RECIPIENT).unwrap(),
            asset: usdc(),
            amount: amount("12345678", 6),
            tx,
            status,
            created_at: now(),
            source_updated_at: later(),
            payout_execution: payout,
        }
    }

    fn coverage(occurrences: u32) -> CoverageGap {
        let mut gap = CoverageGap::new(
            CoverageScope::Wallet(WalletKey {
                chain_id: BASE,
                wallet: wallet(),
            }),
            GapKind::MissingHistory { from: 90, to: 100 },
            "native transfers without traces",
            now(),
        );
        gap.occurrences = occurrences;
        gap.last_seen = later();
        gap
    }

    /// Opening `MAX` at 28 decimals, observed zero: the difference is the
    /// negative 29-digit mantissa, preserved as-is.
    fn reconciliation() -> Reconciliation {
        Reconciliation {
            key: holding(token_28()),
            opening: checkpoint(token_28(), 100, amount(MAX_MANTISSA, 28), true),
            observed: checkpoint(token_28(), 110, amount("0", 28), true),
            covered_movements: amount("0", 28),
            movements_counted: 0,
            expected: amount(MAX_MANTISSA, 28),
            difference: negative(MAX_MANTISSA, 28),
            status: ReconciliationStatus::Discrepancy,
            caveats: vec![
                "MissingHistory { from: 90, to: 100 }: native transfers without traces".into(),
            ],
            computed_at: later(),
        }
    }

    fn cursor(value: &str) -> Cursor {
        Cursor {
            name: "relay:orders".into(),
            value: value.into(),
            updated_at: now(),
        }
    }

    /// One of every variant (several of the multi-row ones), deliberately
    /// out of restore order and spanning 0, 6, 9, 18 and 28 decimals.
    fn fixture_events() -> Vec<RelayEvent> {
        let mut events = vec![
            RelayEvent::Cursor(cursor("2024-01-01T00:00:00Z|req-0")),
            RelayEvent::Reconciliation(reconciliation()),
            RelayEvent::Coverage(coverage(1)),
            RelayEvent::Claim(claim(ClaimStatus::Pending, None, None)),
            RelayEvent::InternalBaseline(baseline()),
            RelayEvent::InternalEvent(internal_event(2)),
            RelayEvent::InternalEvent(internal_event(1)),
            RelayEvent::Order(pending_order()),
            RelayEvent::Execution(solana_execution()),
            RelayEvent::Execution(execution(TX_A, 100, &[LegRole::Deposit])),
            RelayEvent::Checkpoint(checkpoint(usdc(), 110, amount("1001500000", 6), true)),
            RelayEvent::Checkpoint(checkpoint(usdc(), 100, amount("1000000000", 6), true)),
            RelayEvent::Checkpoint(checkpoint(eth(), 100, amount("1", 18), false)),
            RelayEvent::Checkpoint(checkpoint(token_28(), 100, amount(MAX_MANTISSA, 28), true)),
            RelayEvent::Checkpoint(checkpoint(token_0(), 100, amount("42", 0), true)),
            RelayEvent::Wallet(TrackedWallet {
                chain_id: SOLANA_CHAIN_ID,
                wallet: sol_wallet(),
                label: "solver-solana".into(),
            }),
            RelayEvent::Wallet(TrackedWallet {
                chain_id: BASE,
                wallet: wallet(),
                label: "solver-base".into(),
            }),
            RelayEvent::Asset(AssetMetaAction {
                id: sol_usdc(),
                decimals: 6,
                symbol: "USDC".into(),
                name: "USD Coin (Solana)".into(),
            }),
            RelayEvent::Asset(AssetMetaAction {
                id: usdc(),
                decimals: 6,
                symbol: "USDC".into(),
                name: "USD Coin".into(),
            }),
        ];
        events.extend(movements().into_iter().map(RelayEvent::Movement));
        events
    }

    fn restore_rank(event: &RelayEvent) -> usize {
        let table = format!("relay_{}", event.kind());
        LOAD_ORDER
            .iter()
            .position(|(name, _)| *name == table)
            .unwrap_or_else(|| panic!("{table} is not a recovery table"))
    }

    fn keyed(events: &[RelayEvent]) -> Vec<(String, RelayEvent)> {
        let mut keyed: Vec<(String, RelayEvent)> =
            events.iter().map(|e| (row_key(e), e.clone())).collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        keyed
    }

    async fn count(db: &DuckDb, table: &'static str) -> i64 {
        db.call(move |conn| {
            Ok(
                conn.query_row(&format!("SELECT count(*) FROM {table};"), [], |row| {
                    row.get::<_, i64>(0)
                })?,
            )
        })
        .await
        .unwrap()
    }

    async fn text(db: &DuckDb, sql: &'static str) -> String {
        db.call(move |conn| Ok(conn.query_row(sql, [], |row| row.get::<_, String>(0))?))
            .await
            .unwrap()
    }

    async fn table_counts(db: &DuckDb) -> Vec<(&'static str, i64)> {
        let mut counts = Vec::with_capacity(LOAD_ORDER.len());
        for (table, _) in LOAD_ORDER {
            counts.push((*table, count(db, table).await));
        }
        counts
    }

    #[tokio::test]
    async fn round_trip_every_variant_exactly() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let events = fixture_events();
        db.upsert_relay_events(events.clone()).await.unwrap();

        let loaded = db.load_relay_events().await.unwrap();
        assert_eq!(loaded.len(), events.len());
        assert_eq!(
            keyed(&loaded),
            keyed(&events),
            "every field survives the round trip"
        );

        // Emitted in the order `restore_event` wants: assets, wallets,
        // checkpoints, executions, movements, orders, internal events,
        // baselines, claims, coverage, reconciliations, cursors.
        let ranks: Vec<usize> = loaded.iter().map(restore_rank).collect();
        assert!(ranks.windows(2).all(|w| w[0] <= w[1]), "{ranks:?}");
        let kinds: BTreeSet<&str> = loaded.iter().map(RelayEvent::kind).collect();
        assert_eq!(kinds.len(), 12, "all twelve variants present: {kinds:?}");

        // Checkpoints come back ascending by block, internal events by id.
        let blocks: Vec<u64> = loaded
            .iter()
            .filter_map(|e| match e {
                RelayEvent::Checkpoint(c) => Some(c.at.number),
                _ => None,
            })
            .collect();
        assert_eq!(blocks, vec![100, 100, 100, 100, 110]);
        let ids: Vec<i64> = loaded
            .iter()
            .filter_map(|e| match e {
                RelayEvent::InternalEvent(i) => Some(i.id),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec![1, 2]);

        // Scale survives: 0, 18 and 28 decimals, 29-digit mantissas, signs.
        let balances: Vec<(String, u8)> = loaded
            .iter()
            .filter_map(|e| match e {
                RelayEvent::Checkpoint(c) if c.at.number == 100 => {
                    Some((c.balance.to_string(), c.balance.decimals()))
                }
                _ => None,
            })
            .collect();
        assert!(balances.contains(&("42".to_string(), 0)));
        assert!(balances.contains(&("0.000000000000000001".to_string(), 18)));
        assert!(balances.contains(&(MAX_AT_28.to_string(), 28)));
        let reconciled = loaded
            .iter()
            .find_map(|e| match e {
                RelayEvent::Reconciliation(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(reconciled.difference.to_string(), format!("-{MAX_AT_28}"));
        assert_eq!(reconciled.status, ReconciliationStatus::Discrepancy);
        let internal_call = loaded
            .iter()
            .find_map(|e| match e {
                RelayEvent::Movement(m) if m.pre_baseline => Some(m),
                _ => None,
            })
            .unwrap();
        assert_eq!(internal_call.delta.to_string(), MAX_AT_18);
        assert_eq!(
            internal_call.id.source,
            MovementSource::EvmInternalCall {
                trace_path: "0.2.1".into()
            }
        );
    }

    #[tokio::test]
    async fn restored_state_matches_the_in_memory_state() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let events = fixture_events();
        db.upsert_relay_events(events.clone()).await.unwrap();

        let mut from_memory = RelayState::default();
        for event in events {
            from_memory.restore_event(event);
        }
        let mut from_db = RelayState::default();
        for event in db.load_relay_events().await.unwrap() {
            from_db.restore_event(event);
        }
        assert_eq!(from_db, from_memory);

        let summary = from_db.summary();
        assert_eq!(summary.tracked_wallets, 2);
        assert_eq!(summary.assets, 2);
        assert_eq!(summary.executions, 2);
        assert_eq!(summary.movements, 5);
        assert_eq!(summary.orders, 1);
        assert_eq!(summary.internal_events, 2);
        assert_eq!(summary.claims, 1);
        assert_eq!(summary.open_reservations, 1, "two debits, no release");
        assert_eq!(summary.discrepancies, 1);
        assert_eq!(summary.coverage_gaps, 1);
        // Runtime freshness policies are installed from config after recovery.
        // Checkpoints survive, but are not usable holdings before that step.
        assert_eq!(from_db.latest.len(), 4);
        assert!(summary.holdings.is_empty());
        assert_eq!(summary.cursors.len(), 1);
        // Opening/latest per holding come from the checkpoint blocks.
        assert_eq!(from_db.openings[&holding(usdc())].at.number, 100);
        assert_eq!(from_db.latest[&holding(usdc())].at.number, 110);
    }

    #[tokio::test]
    async fn duplicate_upsert_is_a_noop() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let events = fixture_events();
        db.upsert_relay_events(events.clone()).await.unwrap();
        let first = db.load_relay_events().await.unwrap();
        let counts = table_counts(&db).await;

        // Same batch again, then the same events one by one, then reversed.
        db.upsert_relay_events(events.clone()).await.unwrap();
        for event in &events {
            db.upsert_relay_events(vec![event.clone()]).await.unwrap();
        }
        db.upsert_relay_events(events.iter().rev().cloned().collect())
            .await
            .unwrap();

        assert_eq!(db.load_relay_events().await.unwrap(), first);
        assert_eq!(table_counts(&db).await, counts);
        assert_eq!(count(&db, "relay_checkpoint").await, 5);
        assert_eq!(count(&db, "relay_movement").await, 5);
        assert_eq!(count(&db, "relay_execution").await, 2);
    }

    #[tokio::test]
    async fn empty_batch_is_a_noop() {
        let db = DuckDb::new(":memory:").await.unwrap();
        db.upsert_relay_events(Vec::new()).await.unwrap();
        assert!(db.load_relay_events().await.unwrap().is_empty());
        assert!(table_counts(&db).await.iter().all(|(_, n)| *n == 0));
    }

    #[tokio::test]
    async fn mutable_rows_update_in_place() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let payout = ExecutionId {
            chain_id: BASE,
            tx: evm_tx(TX_CLAIM),
        };
        db.upsert_relay_events(vec![
            RelayEvent::Order(pending_order()),
            RelayEvent::Claim(claim(ClaimStatus::Pending, None, None)),
            RelayEvent::Execution(execution(TX_A, 100, &[LegRole::Deposit])),
            RelayEvent::Coverage(coverage(1)),
            RelayEvent::Cursor(cursor("2024-01-01T00:00:00Z|req-0")),
        ])
        .await
        .unwrap();

        // Relay mutates its rows: the order fails and grows two legs, the
        // claim is paid out, the execution gains a role and finalizes, the
        // gap is seen again, the cursor advances.
        let mut finalized = execution(TX_A, 100, &[LegRole::Deposit, LegRole::Fill]);
        finalized.finality = Finality::Final;
        finalized.order_refs.insert("req-2".into());
        let confirmed = claim(
            ClaimStatus::Confirmed,
            Some(evm_tx(TX_CLAIM)),
            Some(payout.clone()),
        );
        let updates = vec![
            RelayEvent::Order(failed_order()),
            RelayEvent::Claim(confirmed.clone()),
            RelayEvent::Execution(finalized.clone()),
            RelayEvent::Coverage(coverage(3)),
            RelayEvent::Cursor(cursor("2024-01-02T00:00:00Z|req-9")),
        ];
        db.upsert_relay_events(updates.clone()).await.unwrap();

        let loaded = db.load_relay_events().await.unwrap();
        assert_eq!(loaded.len(), 5, "one row per key: {loaded:?}");
        assert_eq!(keyed(&loaded), keyed(&updates));
        assert_eq!(count(&db, "relay_order").await, 1);
        assert_eq!(count(&db, "relay_claim").await, 1);
        assert_eq!(count(&db, "relay_execution").await, 1);
        assert_eq!(count(&db, "relay_coverage").await, 1);
        assert_eq!(count(&db, "relay_cursor").await, 1);

        // Typed inspection columns follow the payload.
        assert_eq!(
            text(&db, "SELECT status FROM relay_order;").await,
            "failure"
        );
        assert_eq!(
            text(&db, "SELECT status FROM relay_claim;").await,
            r#"{"kind":"confirmed"}"#
        );
        assert_eq!(text(&db, "SELECT tx_id FROM relay_claim;").await, TX_CLAIM);
        assert_eq!(
            text(&db, "SELECT finality FROM relay_execution;").await,
            r#"{"kind":"final"}"#
        );
        assert_eq!(
            text(&db, "SELECT status FROM relay_execution;").await,
            "success"
        );
        assert_eq!(
            text(&db, "SELECT CAST(occurrences AS TEXT) FROM relay_coverage;").await,
            "3"
        );
        assert_eq!(
            text(&db, "SELECT value FROM relay_cursor;").await,
            "2024-01-02T00:00:00Z|req-9"
        );
    }

    #[tokio::test]
    async fn same_key_twice_in_one_batch_keeps_the_last_occurrence() {
        let db = DuckDb::new(":memory:").await.unwrap();
        db.upsert_relay_events(vec![
            RelayEvent::Order(pending_order()),
            RelayEvent::Cursor(cursor("a")),
            RelayEvent::Order(failed_order()),
            RelayEvent::Cursor(cursor("b")),
            RelayEvent::Cursor(cursor("c")),
        ])
        .await
        .unwrap();
        let loaded = db.load_relay_events().await.unwrap();
        assert_eq!(
            loaded,
            vec![
                RelayEvent::Order(failed_order()),
                RelayEvent::Cursor(cursor("c"))
            ]
        );

        // Order inside the batch decides, not any notion of "newer".
        db.upsert_relay_events(vec![
            RelayEvent::Order(failed_order()),
            RelayEvent::Order(pending_order()),
        ])
        .await
        .unwrap();
        assert_eq!(
            db.load_relay_events().await.unwrap()[0],
            RelayEvent::Order(pending_order())
        );
        assert_eq!(count(&db, "relay_order").await, 1);
    }

    #[tokio::test]
    async fn checkpoints_of_one_holding_are_keyed_by_block() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let at_110 = checkpoint(usdc(), 110, amount("1001500000", 6), true);
        let at_100 = checkpoint(usdc(), 100, amount("1000000000", 6), true);
        // Re-observing block 100 unpinned replaces that row only.
        let at_100_unpinned = checkpoint(usdc(), 100, amount("1000000001", 6), false);
        db.upsert_relay_events(vec![
            RelayEvent::Checkpoint(at_110.clone()),
            RelayEvent::Checkpoint(at_100),
        ])
        .await
        .unwrap();
        db.upsert_relay_events(vec![RelayEvent::Checkpoint(at_100_unpinned.clone())])
            .await
            .unwrap();

        let loaded = db.load_relay_events().await.unwrap();
        assert_eq!(
            loaded,
            vec![
                RelayEvent::Checkpoint(at_100_unpinned),
                RelayEvent::Checkpoint(at_110)
            ]
        );
        assert_eq!(
            text(
                &db,
                "SELECT CAST(pinned AS TEXT) FROM relay_checkpoint WHERE block = 100;"
            )
            .await,
            "false"
        );
        assert_eq!(
            text(&db, "SELECT hash FROM relay_checkpoint WHERE block = 110;").await,
            format!("0x{:064x}", 110)
        );
    }

    #[tokio::test]
    async fn amounts_are_stored_as_exact_text_columns() {
        let db = DuckDb::new(":memory:").await.unwrap();
        db.upsert_relay_events(fixture_events()).await.unwrap();

        let token_28_key = token_28().to_string();
        assert_eq!(
            db.call(move |conn| {
                Ok(conn.query_row(
                    "SELECT balance FROM relay_checkpoint WHERE asset = ?1 AND block = 100;",
                    [token_28_key],
                    |row| row.get::<_, String>(0),
                )?)
            })
            .await
            .unwrap(),
            MAX_AT_28
        );
        assert_eq!(
            text(
                &db,
                "SELECT balance FROM relay_checkpoint WHERE asset LIKE '%4444';"
            )
            .await,
            "42"
        );
        assert_eq!(
            text(&db, "SELECT balance FROM relay_checkpoint WHERE asset LIKE '%:native' AND chain_id = 8453;").await,
            "0.000000000000000001"
        );
        assert_eq!(
            text(
                &db,
                "SELECT delta FROM relay_movement WHERE position = 'trace:0.2.1';"
            )
            .await,
            MAX_AT_18
        );
        assert_eq!(
            text(
                &db,
                "SELECT delta FROM relay_movement WHERE position = 'svm-token:4';"
            )
            .await,
            "-0.250000"
        );
        assert_eq!(
            text(
                &db,
                "SELECT delta FROM relay_movement WHERE position = 'gas';"
            )
            .await,
            "-0.000021000000000000"
        );
        assert_eq!(
            text(&db, "SELECT difference FROM relay_reconciliation;").await,
            format!("-{MAX_AT_28}")
        );
        assert_eq!(
            text(
                &db,
                "SELECT fee_amount FROM relay_execution WHERE chain_id = 792703809;"
            )
            .await,
            "0.000005000"
        );
        assert_eq!(
            text(
                &db,
                "SELECT delta FROM relay_internal_event WHERE event_id = 1;"
            )
            .await,
            "-60.000000"
        );
        assert_eq!(
            text(&db, "SELECT amount FROM relay_internal_baseline;").await,
            "1000.000000"
        );
        assert_eq!(
            text(&db, "SELECT amount FROM relay_claim;").await,
            "12.345678"
        );
        // Nothing is a DECIMAL column: the text is what was written.
        assert_eq!(
            text(&db, "SELECT data_type FROM information_schema.columns WHERE table_name = 'relay_checkpoint' AND column_name = 'balance';").await,
            "VARCHAR"
        );
    }

    #[tokio::test]
    async fn resolved_coverage_gap_is_removed_from_the_projection() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let gap = coverage(1);
        db.upsert_relay_events(vec![RelayEvent::Coverage(gap.clone())])
            .await
            .unwrap();
        assert_eq!(count(&db, "relay_coverage").await, 1);
        db.upsert_relay_events(vec![RelayEvent::CoverageResolved(gap.key().into())])
            .await
            .unwrap();
        assert_eq!(count(&db, "relay_coverage").await, 0);
        assert!(db.load_relay_events().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_orphaned_evidence_is_archived() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let original = movements().remove(0);
        let id = original.id.execution.clone();
        let mut replacement = original.clone();
        replacement.delta = amount("777", 6);
        db.upsert_relay_events(vec![
            RelayEvent::Movement(original.clone()),
            RelayEvent::MovementsInvalidated(id),
            RelayEvent::Movement(replacement.clone()),
        ])
        .await
        .unwrap();
        assert_eq!(count(&db, "relay_invalidated_evidence").await, 1);
        assert_eq!(
            text(&db, "SELECT payload_json FROM relay_invalidated_evidence;").await,
            serde_json::to_string(&RelayEvent::Movement(original)).unwrap()
        );
        assert_eq!(count(&db, "relay_movement").await, 1);
    }

    #[tokio::test]
    async fn invalidations_survive_recovery_and_same_batch_replacements() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let old_checkpoint = checkpoint(usdc(), 100, amount("1000", 6), true);
        let new_checkpoint = checkpoint(usdc(), 110, amount("900", 6), true);
        let original = movements().remove(0);
        let id = original.id.execution.clone();
        db.upsert_relay_events(vec![
            RelayEvent::Checkpoint(old_checkpoint.clone()),
            RelayEvent::Movement(original.clone()),
        ])
        .await
        .unwrap();
        let mut replacement = original.clone();
        replacement.delta = amount("777", 6);
        replacement.block = 110;
        let batch = vec![
            RelayEvent::Checkpoint(old_checkpoint),
            RelayEvent::Movement(original),
            RelayEvent::CheckpointsInvalidated {
                chain_id: BASE,
                from_block: 100,
            },
            RelayEvent::MovementsInvalidated(id.clone()),
            RelayEvent::Checkpoint(new_checkpoint),
            RelayEvent::Movement(replacement.clone()),
        ];
        db.upsert_relay_events(batch.clone()).await.unwrap();
        // Ambiguous success followed by retry must preserve the same result.
        db.upsert_relay_events(batch).await.unwrap();
        let mut restored = RelayState::default();
        for event in db.load_relay_events().await.unwrap() {
            restored.restore_event(event);
        }
        assert_eq!(restored.openings[&holding(usdc())].at.number, 110);
        assert_eq!(restored.movements.len(), 1);
        assert_eq!(restored.movements[&replacement.id].delta, amount("777", 6));
        assert!(count(&db, "relay_invalidated_evidence").await >= 2);
        db.upsert_relay_events(vec![RelayEvent::MovementsInvalidated(id)])
            .await
            .unwrap();
        assert_eq!(count(&db, "relay_movement").await, 0);
    }

    #[tokio::test]
    async fn corrupt_payload_fails_the_load_loudly() {
        let db = DuckDb::new(":memory:").await.unwrap();
        db.upsert_relay_events(vec![RelayEvent::Cursor(cursor("ok"))])
            .await
            .unwrap();
        db.call(|conn| {
            conn.execute(
                "UPDATE relay_cursor SET payload_json = '{\"kind\":\"cursor\",\"payload\":{}}';",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let err = db.load_relay_events().await.unwrap_err().to_string();
        assert!(err.contains("relay_cursor"), "{err}");
    }
}
