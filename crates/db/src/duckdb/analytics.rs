use super::FetchAnalyticsResult;
use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use duckdb::{params, Connection};
use rengine_types::{
    db::{IndicatorDb, Record},
    IndicatorKey,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tracing::error;

/// On-disk representation of `Record::Indicator` for the DuckDB analytic queue.
/// `IndicatorDb` itself encodes `value` as a 1e18-scaled `i128` for ClickHouse —
/// but indicators routinely overflow `Decimal`'s 96-bit mantissa once scaled,
/// which panics on the read-back path. Stringifying the value sidesteps that
/// without touching the ClickHouse wire format.
#[derive(Serialize, Deserialize)]
struct IndicatorDuckPayload {
    set_at: DateTime<Utc>,
    key: IndicatorKey,
    value: Decimal,
}

fn record_to_json(record: &Record) -> Result<String> {
    match record {
        Record::Indicator(idb) => {
            let payload = IndicatorDuckPayload {
                set_at: idb.set_at,
                key: idb.key.clone(),
                value: idb.value,
            };
            Ok(serde_json::to_string(&serde_json::json!({
                "kind": "indicator",
                "payload": payload,
            }))?)
        }
        _ => Ok(serde_json::to_string(record)?),
    }
}

fn record_from_json(payload: &str) -> Result<Record> {
    let value: serde_json::Value = serde_json::from_str(payload)?;
    if value.get("kind").and_then(|k| k.as_str()) == Some("indicator") {
        let p = value
            .get("payload")
            .ok_or_else(|| anyhow!("indicator record missing payload"))?;
        let duck: IndicatorDuckPayload = serde_json::from_value(p.clone())?;
        Ok(Record::Indicator(IndicatorDb {
            set_at: duck.set_at,
            key: duck.key,
            value: duck.value,
        }))
    } else {
        Ok(serde_json::from_value(value)?)
    }
}

pub(super) const INIT_SQL: &str = r#"
CREATE SEQUENCE IF NOT EXISTS seq_analytic_queue START 1;
CREATE TABLE IF NOT EXISTS analytic_queue (
    seq        BIGINT    PRIMARY KEY DEFAULT nextval('seq_analytic_queue'),
    kind       TEXT      NOT NULL,
    payload    TEXT      NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_analytic_queue_seq ON analytic_queue(seq);
"#;

pub(super) fn handle_record_analytics(
    conn: &mut Connection,
    records: Vec<Record>,
    resp: oneshot::Sender<Result<()>>,
) {
    let tx = match conn.transaction() {
        Ok(tx) => tx,
        Err(err) => {
            let _ = resp.send(Err(err.into()));
            return;
        }
    };

    for record in records {
        let kind = record.kind();
        let payload = match record_to_json(&record) {
            Ok(s) => s,
            Err(err) => {
                if let Err(rollback) = tx.rollback() {
                    error!("analytics rollback failed: {rollback:?}");
                }
                let _ = resp.send(Err(anyhow!("serialize record {kind}: {err}")));
                return;
            }
        };

        if let Err(err) = tx.execute(
            "INSERT INTO analytic_queue (kind, payload) VALUES (?1, ?2);",
            params![kind, payload],
        ) {
            if let Err(rollback) = tx.rollback() {
                error!("analytics rollback failed: {rollback:?}");
            }
            let _ = resp.send(Err(anyhow!("insert analytic row: {err}")));
            return;
        }
    }

    let _ = resp.send(tx.commit().map(|_| ()).map_err(Into::into));
}

pub(super) fn handle_fetch_analytics(
    conn: &Connection,
    limit: usize,
    resp: oneshot::Sender<FetchAnalyticsResult>,
) {
    let mut stmt = match conn
        .prepare("SELECT seq, kind, payload FROM analytic_queue ORDER BY seq ASC LIMIT ?1;")
    {
        Ok(stmt) => stmt,
        Err(err) => {
            let _ = resp.send(Err(err.into()));
            return;
        }
    };

    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = stmt.query_map(params![limit_i64], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(2)?))
    });

    let rows = match rows {
        Ok(rows) => rows,
        Err(err) => {
            let _ = resp.send(Err(err.into()));
            return;
        }
    };

    let mut records = Vec::with_capacity(limit);
    let mut max_seq = 0i64;

    for row in rows {
        match row {
            Ok((seq, payload)) => match record_from_json(&payload) {
                Ok(rec) => {
                    if seq > max_seq {
                        max_seq = seq;
                    }
                    records.push(rec);
                }
                Err(err) => {
                    let _ = resp.send(Err(anyhow!("corrupt analytic payload seq={seq}: {err}")));
                    return;
                }
            },
            Err(err) => {
                let _ = resp.send(Err(err.into()));
                return;
            }
        }
    }

    if records.is_empty() {
        let _ = resp.send(Ok(None));
    } else {
        let _ = resp.send(Ok(Some((max_seq, records))));
    }
}

pub(super) fn handle_delete_analytics(
    conn: &Connection,
    up_to_seq: i64,
    resp: oneshot::Sender<Result<()>>,
) {
    let result = conn.execute(
        "DELETE FROM analytic_queue WHERE seq <= ?1;",
        params![up_to_seq],
    );
    let _ = resp.send(result.map(|_| ()).map_err(Into::into));
}

pub(super) fn handle_purge_old_analytics(
    conn: &Connection,
    retention_seconds: i64,
    resp: oneshot::Sender<Result<u64>>,
) {
    let result = conn
        .execute(
            "DELETE FROM analytic_queue \
             WHERE created_at < CURRENT_TIMESTAMP - INTERVAL (?1) SECOND;",
            params![retention_seconds],
        )
        .map(|n| u64::try_from(n).unwrap_or(0))
        .map_err(Into::into);
    let _ = resp.send(result);
}

pub(super) fn handle_queue_size(conn: &Connection, resp: oneshot::Sender<Result<u64>>) {
    let result = conn
        .query_row("SELECT COUNT(*) FROM analytic_queue;", [], |row| {
            row.get::<_, i64>(0)
        })
        .map(|n| u64::try_from(n).unwrap_or(0))
        .map_err(Into::into);
    let _ = resp.send(result);
}
