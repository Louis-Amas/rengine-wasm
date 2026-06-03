use crate::duckdb::MultiCallId;
use anyhow::Result;
use duckdb::{params, Connection};
use rengine_types::{db::MultiCallDb, Venue};

pub(super) fn add(conn: &Connection, multicall: MultiCallDb) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO multicall (venue, name, wasm, source, config_toml) \
         VALUES (?1, ?2, ?3, ?4, ?5);",
        params![
            multicall.venue,
            multicall.name,
            multicall.wasm,
            multicall.source,
            multicall.config_toml,
        ],
    )?;
    Ok(())
}

pub(super) fn update_config(
    conn: &Connection,
    venue: Venue,
    name: MultiCallId,
    config_toml: String,
) -> Result<()> {
    conn.execute(
        "UPDATE multicall SET config_toml = ?1 WHERE venue = ?2 AND name = ?3;",
        params![config_toml, venue.to_string(), name.to_string()],
    )?;
    Ok(())
}

pub(super) fn remove(conn: &Connection, venue: Venue, name: MultiCallId) -> Result<()> {
    conn.execute(
        "DELETE FROM multicall WHERE venue = ?1 AND name = ?2;",
        params![venue.to_string(), name.to_string()],
    )?;
    Ok(())
}

pub(super) fn list(conn: &Connection, venue: Venue) -> Result<Vec<MultiCallDb>> {
    let mut stmt = conn
        .prepare("SELECT venue, name, wasm, source, config_toml FROM multicall WHERE venue = ?1;")?;
    let rows = stmt.query_map(params![venue.to_string()], |row| {
        Ok(MultiCallDb {
            venue: row.get(0)?,
            name: row.get(1)?,
            wasm: row.get(2)?,
            source: row.get(3)?,
            config_toml: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        })
    })?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}
