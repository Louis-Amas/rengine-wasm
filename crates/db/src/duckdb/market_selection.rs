use anyhow::Result;
use duckdb::{params, types::Type as DuckDbType, Connection};
use rengine_types::{db::MarketSelectionDb, MarketType, Venue};

/// Replace the entire selection for `venue`: a transactional delete + insert.
/// An empty `markets` vec just clears the row set.
pub(super) fn set_markets(
    conn: &mut Connection,
    venue: Venue,
    markets: Vec<MarketSelectionDb>,
) -> Result<()> {
    let tx = conn.transaction()?;

    tx.execute(
        "DELETE FROM market_selection WHERE venue = ?1;",
        params![venue.as_str()],
    )?;

    for m in &markets {
        // Guard against cross-venue inserts sneaking in.
        if m.venue != venue {
            anyhow::bail!(
                "market_selection row venue {} doesn't match request venue {}",
                m.venue,
                venue
            );
        }
        tx.execute(
            "INSERT INTO market_selection (venue, instrument, market_type) VALUES (?1, ?2, ?3);",
            params![
                m.venue.as_str(),
                m.instrument.as_str(),
                m.market_type.to_string(),
            ],
        )?;
    }

    tx.commit()?;
    Ok(())
}

pub(super) fn list_markets(conn: &Connection, venue: Venue) -> Result<Vec<MarketSelectionDb>> {
    let mut stmt = conn
        .prepare("SELECT venue, instrument, market_type FROM market_selection WHERE venue = ?1;")?;
    let rows = stmt.query_map(params![venue.as_str()], map_row)?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}

pub(super) fn list_all_markets(conn: &Connection) -> Result<Vec<MarketSelectionDb>> {
    let mut stmt = conn.prepare("SELECT venue, instrument, market_type FROM market_selection;")?;
    let rows = stmt.query_map([], map_row)?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}

fn map_row(row: &duckdb::Row<'_>) -> duckdb::Result<MarketSelectionDb> {
    let venue: String = row.get(0)?;
    let instrument: String = row.get(1)?;
    let market_type: String = row.get(2)?;
    let market_type = market_type
        .parse::<MarketType>()
        .map_err(|e: anyhow::Error| {
            duckdb::Error::FromSqlConversionFailure(2, DuckDbType::Text, e.into())
        })?;
    Ok(MarketSelectionDb {
        venue: venue.into(),
        instrument: instrument.into(),
        market_type,
    })
}
