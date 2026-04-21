use anyhow::Result;
use duckdb::{params, types::Type as DuckDbType, Connection};
use rengine_types::{db::MarketSelectionDb, MarketType, Venue};
use std::result::Result as StdResult;
use tokio::sync::oneshot;
use tracing::error;

/// Replace the entire selection for `venue`: a transactional delete + insert.
/// An empty `markets` vec just clears the row set.
pub(super) fn handle_set_markets(
    conn: &mut Connection,
    venue: Venue,
    markets: Vec<MarketSelectionDb>,
    resp: oneshot::Sender<Result<()>>,
) {
    let tx = match conn.transaction() {
        Ok(tx) => tx,
        Err(e) => {
            let _ = resp.send(Err(e.into()));
            return;
        }
    };

    if let Err(e) = tx.execute(
        "DELETE FROM market_selection WHERE venue = ?1;",
        params![venue.as_str()],
    ) {
        let _ = resp.send(Err(e.into()));
        return;
    }

    for m in &markets {
        // Guard against cross-venue inserts sneaking in.
        if m.venue != venue {
            let _ = resp.send(Err(anyhow::anyhow!(
                "market_selection row venue {} doesn't match request venue {}",
                m.venue,
                venue
            )));
            return;
        }
        if let Err(e) = tx.execute(
            "INSERT INTO market_selection (venue, instrument, market_type) VALUES (?1, ?2, ?3);",
            params![
                m.venue.as_str(),
                m.instrument.as_str(),
                m.market_type.to_string(),
            ],
        ) {
            let _ = resp.send(Err(e.into()));
            return;
        }
    }

    let _ = resp.send(tx.commit().map_err(Into::into));
}

pub(super) fn handle_list_markets(
    conn: &Connection,
    venue: Venue,
    resp: oneshot::Sender<Result<Vec<MarketSelectionDb>>>,
) {
    let mut stmt = match conn
        .prepare("SELECT venue, instrument, market_type FROM market_selection WHERE venue = ?1;")
    {
        Ok(s) => s,
        Err(e) => {
            let _ = resp.send(Err(e.into()));
            return;
        }
    };

    let rows = stmt.query_map(params![venue.as_str()], map_row);
    finish(rows, resp);
}

pub(super) fn handle_list_all_markets(
    conn: &Connection,
    resp: oneshot::Sender<Result<Vec<MarketSelectionDb>>>,
) {
    let mut stmt =
        match conn.prepare("SELECT venue, instrument, market_type FROM market_selection;") {
            Ok(s) => s,
            Err(e) => {
                let _ = resp.send(Err(e.into()));
                return;
            }
        };

    let rows = stmt.query_map([], map_row);
    finish(rows, resp);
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

fn finish<I>(
    rows: StdResult<I, duckdb::Error>,
    resp: oneshot::Sender<Result<Vec<MarketSelectionDb>>>,
) where
    I: Iterator<Item = StdResult<MarketSelectionDb, duckdb::Error>>,
{
    match rows {
        Ok(mapped) => {
            let collected: StdResult<Vec<_>, duckdb::Error> = mapped.collect();
            match collected {
                Ok(v) => {
                    if let Err(err) = resp.send(Ok(v)) {
                        error!("market_selection: response dropped: {err:?}");
                    }
                }
                Err(err) => {
                    let _ = resp.send(Err(err.into()));
                }
            }
        }
        Err(err) => {
            let _ = resp.send(Err(err.into()));
        }
    }
}
