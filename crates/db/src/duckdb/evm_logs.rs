use anyhow::Result;
use duckdb::{params, Connection};
use rengine_types::{db::EvmLogsDb, Venue};

pub(super) fn add(conn: &Connection, evm_logs: EvmLogsDb) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO evm_logs (venue, name, wasm, source) VALUES (?1, ?2, ?3, ?4);",
        params![evm_logs.venue, evm_logs.name, evm_logs.wasm, evm_logs.source],
    )?;
    Ok(())
}

pub(super) fn remove(conn: &Connection, venue: Venue, name: String) -> Result<()> {
    conn.execute(
        "DELETE FROM evm_logs WHERE venue = ?1 AND name = ?2;",
        params![venue.to_string(), name],
    )?;
    Ok(())
}

pub(super) fn list(conn: &Connection, venue: Venue) -> Result<Vec<EvmLogsDb>> {
    let mut stmt =
        conn.prepare("SELECT venue, name, wasm, source FROM evm_logs WHERE venue = ?1;")?;
    let rows = stmt.query_map(params![venue.to_string()], |row| {
        Ok(EvmLogsDb {
            venue: row.get(0)?,
            name: row.get(1)?,
            wasm: row.get(2)?,
            source: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}
