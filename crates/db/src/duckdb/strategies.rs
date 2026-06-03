use anyhow::Result;
use duckdb::{params, Connection};
use rengine_types::db::StrategyDb;

pub(super) fn add(conn: &Connection, strategy: StrategyDb) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO strategy (strategy_name, wasm, enabled, source, config_toml) VALUES (?1, ?2, ?3, ?4, ?5);",
        params![strategy.strategy_name, strategy.wasm, strategy.enabled, strategy.source, strategy.config_toml],
    )?;
    Ok(())
}

pub(super) fn update_config(conn: &Connection, name: String, config_toml: String) -> Result<()> {
    conn.execute(
        "UPDATE strategy SET config_toml = ?1 WHERE strategy_name = ?2;",
        params![config_toml, name],
    )?;
    Ok(())
}

pub(super) fn toggle(conn: &Connection, name: String, enabled: bool) -> Result<()> {
    conn.execute(
        "UPDATE strategy SET enabled = ?1 WHERE strategy_name = ?2;",
        params![enabled, name],
    )?;
    Ok(())
}

pub(super) fn list(conn: &Connection) -> Result<Vec<StrategyDb>> {
    let mut stmt =
        conn.prepare("SELECT strategy_name, wasm, enabled, source, config_toml FROM strategy;")?;
    let rows = stmt.query_map([], |row| {
        Ok(StrategyDb {
            strategy_name: row.get(0)?,
            wasm: row.get(1)?,
            enabled: row.get(2)?,
            source: row.get(3)?,
            config_toml: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        })
    })?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}
