use anyhow::Result;
use duckdb::{params, Connection};
use rengine_types::db::TransformerDb;

pub(super) fn add(conn: &Connection, transformer: TransformerDb) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO transformer (transformer_name, wasm, enabled, source, config_toml) VALUES (?1, ?2, ?3, ?4, ?5);",
        params![
            transformer.transformer_name,
            transformer.wasm,
            transformer.enabled,
            transformer.source,
            transformer.config_toml,
        ],
    )?;
    Ok(())
}

pub(super) fn toggle(conn: &Connection, name: String, enabled: bool) -> Result<()> {
    conn.execute(
        "UPDATE transformer SET enabled = ?1 WHERE transformer_name = ?2;",
        params![enabled, name],
    )?;
    Ok(())
}

pub(super) fn update_config(conn: &Connection, name: String, config_toml: String) -> Result<()> {
    conn.execute(
        "UPDATE transformer SET config_toml = ?1 WHERE transformer_name = ?2;",
        params![config_toml, name],
    )?;
    Ok(())
}

pub(super) fn list(conn: &Connection) -> Result<Vec<TransformerDb>> {
    let mut stmt = conn.prepare(
        "SELECT transformer_name, wasm, enabled, source, config_toml FROM transformer;",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(TransformerDb {
            transformer_name: row.get(0)?,
            wasm: row.get(1)?,
            enabled: row.get(2)?,
            source: row.get(3)?,
            config_toml: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        })
    })?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}
