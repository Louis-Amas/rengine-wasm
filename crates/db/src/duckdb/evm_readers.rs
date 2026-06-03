use anyhow::Result;
use duckdb::{params, Connection};
use rengine_types::{db::EvmReaderDb, Venue};

/// Insert or replace a dynamically-added EVM reader, keyed by venue.
pub(super) fn upsert(conn: &Connection, reader: EvmReaderDb) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO evm_reader (venue, config_json) VALUES (?1, ?2);",
        params![reader.venue.as_str(), reader.config_json.as_str()],
    )?;
    Ok(())
}

pub(super) fn remove(conn: &Connection, venue: Venue) -> Result<()> {
    conn.execute(
        "DELETE FROM evm_reader WHERE venue = ?1;",
        params![venue.as_str()],
    )?;
    Ok(())
}

pub(super) fn list(conn: &Connection) -> Result<Vec<EvmReaderDb>> {
    let mut stmt = conn.prepare("SELECT venue, config_json FROM evm_reader;")?;
    let rows = stmt.query_map([], |row| {
        Ok(EvmReaderDb {
            venue: row.get(0)?,
            config_json: row.get(1)?,
        })
    })?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}
