use super::utils::{value_to_datetime, value_to_decimal};
use anyhow::{anyhow, Result};
use duckdb::{params, types::Value, Connection};
use rengine_types::{db::BridgeEventDb, BridgeProtocol};

pub(super) const CREATE_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS bridge_event (
        label            TEXT NOT NULL,
        protocol         TEXT NOT NULL,
        event_type       TEXT NOT NULL,
        src_venue        TEXT NOT NULL,
        dst_venue        TEXT NOT NULL,
        src_chain_id     BIGINT NOT NULL,
        dst_chain_id     BIGINT NOT NULL,
        symbol           TEXT NOT NULL,
        amount           DECIMAL(28,18) NOT NULL,
        expected_out     DECIMAL(28,18),
        tx_hash          TEXT NOT NULL,
        deposit_tx_hash  TEXT,
        transfer_id      TEXT,
        request_json     TEXT,
        created_at       TIMESTAMP NOT NULL,
        PRIMARY KEY (protocol, tx_hash, event_type)
    );
"#;

pub(super) fn insert(conn: &Connection, event: BridgeEventDb) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO bridge_event (
            label, protocol, event_type, src_venue, dst_venue,
            src_chain_id, dst_chain_id, symbol, amount, expected_out,
            tx_hash, deposit_tx_hash, transfer_id, request_json, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15);",
        params![
            event.label,
            event.protocol,
            event.event_type,
            event.src_venue,
            event.dst_venue,
            event.src_chain_id,
            event.dst_chain_id,
            event.symbol,
            event.amount.to_string(),
            event.expected_out.map(|d| d.to_string()),
            event.tx_hash,
            event.deposit_tx_hash,
            event.transfer_id,
            event.request_json,
            event.created_at.to_string(),
        ],
    )
    .map_err(|err| anyhow!("couldn't insert bridge event: {err:?}"))?;
    Ok(())
}

pub(super) fn set_transfer_id(
    conn: &Connection,
    protocol: BridgeProtocol,
    tx_hash: String,
    transfer_id: String,
) -> Result<()> {
    conn.execute(
        "UPDATE bridge_event SET transfer_id = ?1
         WHERE protocol = ?2 AND tx_hash = ?3 AND event_type = 'deposit';",
        params![transfer_id, protocol.as_str(), tx_hash],
    )
    .map_err(|err| anyhow!("couldn't set bridge transfer id: {err:?}"))?;
    Ok(())
}

/// Deposits from the last 48 h that no `receive`/`failed` row settles yet.
/// 48 h matches the widest window the legacy engine used (Stargate); older
/// stragglers are considered lost-to-manual-ops rather than auto-restored.
pub(super) fn pending_deposits(conn: &Connection) -> Result<Vec<BridgeEventDb>> {
    let mut stmt = conn.prepare(
        "SELECT
            d.label, d.protocol, d.event_type, d.src_venue, d.dst_venue,
            d.src_chain_id, d.dst_chain_id, d.symbol, d.amount, d.expected_out,
            d.tx_hash, d.deposit_tx_hash, d.transfer_id, d.request_json, d.created_at
         FROM bridge_event d
         WHERE d.event_type = 'deposit'
           AND d.created_at > now() - INTERVAL 48 HOUR
           AND NOT EXISTS (
               SELECT 1 FROM bridge_event s
               WHERE s.protocol = d.protocol
                 AND s.deposit_tx_hash = d.tx_hash
                 AND s.event_type IN ('receive', 'failed')
           )
         ORDER BY d.created_at;",
    )?;

    let rows = stmt.query_map([], |row| {
        Ok(BridgeEventDb {
            label: row.get(0)?,
            protocol: row.get(1)?,
            event_type: row.get(2)?,
            src_venue: row.get(3)?,
            dst_venue: row.get(4)?,
            src_chain_id: row.get(5)?,
            dst_chain_id: row.get(6)?,
            symbol: row.get(7)?,
            amount: value_to_decimal(row.get::<_, Value>(8)?)?,
            expected_out: match row.get::<_, Value>(9)? {
                Value::Null => None,
                v => Some(value_to_decimal(v)?),
            },
            tx_hash: row.get(10)?,
            deposit_tx_hash: row.get(11)?,
            transfer_id: row.get(12)?,
            request_json: row.get(13)?,
            created_at: value_to_datetime(row.get::<_, Value>(14)?)?,
        })
    })?;

    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}
