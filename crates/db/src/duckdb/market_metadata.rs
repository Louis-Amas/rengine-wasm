use super::utils::{value_to_datetime, value_to_decimal};
use anyhow::Result;
use chrono::{DateTime, Utc};
use duckdb::{
    params,
    types::{Type as DuckDbType, Value},
    Connection,
};
use rengine_types::{db::MarketMetadataDb, Instrument, MarketType, Venue};
use rust_decimal::Decimal;
use std::result::Result as StdResult;
use tokio::sync::oneshot;

// DECIMAL(28, 2): 26 digits before the decimal, 2 after. That's enough
// for multi-trillion market caps and billions-of-tokens base volumes —
// we don't need 18 decimals for aggregate stats. Values are rounded to
// 2dp on the way in so the column never rejects a well-formed amount.
pub(super) const CREATE_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS market_metadata (
        venue             TEXT           NOT NULL,
        instrument        TEXT           NOT NULL,
        market_type       TEXT           NOT NULL,
        base_volume_24h   DECIMAL(28, 2),
        quote_volume_24h  DECIMAL(28, 2),
        open_interest     DECIMAL(28, 2),
        expiry            TIMESTAMP,
        resolution_source TEXT,
        extra_json        TEXT           NOT NULL DEFAULT '',
        updated_at        TIMESTAMP      NOT NULL,
        PRIMARY KEY (venue, instrument)
    );
"#;

/// Round to the column scale (2dp) and stringify. `DuckDB` parses the TEXT
/// into `DECIMAL(28, 2)`; anything deeper than 2 decimals would be
/// rejected with a narrow-scale conversion error.
fn decimal_as_text(d: Option<Decimal>) -> Option<String> {
    d.map(|v| v.round_dp(2).to_string())
}

fn timestamp_as_text(t: Option<DateTime<Utc>>) -> Option<String> {
    t.map(|v| v.to_rfc3339())
}

pub(super) fn handle_upsert(
    conn: &mut Connection,
    rows: Vec<MarketMetadataDb>,
    resp: oneshot::Sender<Result<()>>,
) {
    let tx = match conn.transaction() {
        Ok(tx) => tx,
        Err(e) => {
            let _ = resp.send(Err(e.into()));
            return;
        }
    };

    // DuckDB's upsert: delete-then-insert keeps the handler symmetric with
    // market_selection and avoids relying on `ON CONFLICT` column-list
    // dialect quirks.
    for row in &rows {
        if let Err(e) = tx.execute(
            "DELETE FROM market_metadata WHERE venue = ?1 AND instrument = ?2;",
            params![row.venue.as_str(), row.instrument.as_str()],
        ) {
            let _ = resp.send(Err(e.into()));
            return;
        }
        if let Err(e) = tx.execute(
            r#"INSERT INTO market_metadata (
                    venue, instrument, market_type,
                    base_volume_24h, quote_volume_24h, open_interest,
                    expiry, resolution_source, extra_json, updated_at
               ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10);"#,
            params![
                row.venue.as_str(),
                row.instrument.as_str(),
                row.market_type.to_string(),
                decimal_as_text(row.base_volume_24h),
                decimal_as_text(row.quote_volume_24h),
                decimal_as_text(row.open_interest),
                timestamp_as_text(row.expiry),
                row.resolution_source.as_deref(),
                row.extra_json.as_str(),
                row.updated_at.to_rfc3339(),
            ],
        ) {
            let _ = resp.send(Err(e.into()));
            return;
        }
    }

    let _ = resp.send(tx.commit().map_err(Into::into));
}

pub(super) fn handle_list(
    conn: &Connection,
    venue: Venue,
    resp: oneshot::Sender<Result<Vec<MarketMetadataDb>>>,
) {
    let mut stmt = match conn.prepare(
        r#"SELECT venue, instrument, market_type,
                  base_volume_24h, quote_volume_24h, open_interest,
                  expiry, resolution_source, extra_json, updated_at
             FROM market_metadata WHERE venue = ?1;"#,
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = resp.send(Err(e.into()));
            return;
        }
    };
    let rows = stmt.query_map(params![venue.as_str()], map_row);
    finish_many(rows, resp);
}

pub(super) fn handle_get(
    conn: &Connection,
    venue: Venue,
    instrument: Instrument,
    resp: oneshot::Sender<Result<Option<MarketMetadataDb>>>,
) {
    let mut stmt = match conn.prepare(
        r#"SELECT venue, instrument, market_type,
                  base_volume_24h, quote_volume_24h, open_interest,
                  expiry, resolution_source, extra_json, updated_at
             FROM market_metadata WHERE venue = ?1 AND instrument = ?2;"#,
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = resp.send(Err(e.into()));
            return;
        }
    };
    let res = stmt.query_row(params![venue.as_str(), instrument.as_str()], map_row);
    match res {
        Ok(row) => {
            let _ = resp.send(Ok(Some(row)));
        }
        Err(duckdb::Error::QueryReturnedNoRows) => {
            let _ = resp.send(Ok(None));
        }
        Err(e) => {
            let _ = resp.send(Err(e.into()));
        }
    }
}

pub(super) fn handle_purge(
    conn: &mut Connection,
    venue: Venue,
    keep: Vec<Instrument>,
    resp: oneshot::Sender<Result<()>>,
) {
    let tx = match conn.transaction() {
        Ok(tx) => tx,
        Err(e) => {
            let _ = resp.send(Err(e.into()));
            return;
        }
    };

    if keep.is_empty() {
        if let Err(e) = tx.execute(
            "DELETE FROM market_metadata WHERE venue = ?1;",
            params![venue.as_str()],
        ) {
            let _ = resp.send(Err(e.into()));
            return;
        }
    } else {
        // Build an IN-list rather than running one delete per kept row —
        // instrument lists stay short (dozens to low thousands) so a single
        // parametrised NOT IN is easier to reason about.
        let placeholders: Vec<String> = (0..keep.len()).map(|i| format!("?{}", i + 2)).collect();
        let sql = format!(
            "DELETE FROM market_metadata WHERE venue = ?1 AND instrument NOT IN ({});",
            placeholders.join(",")
        );
        let mut params_vec: Vec<&dyn duckdb::ToSql> = Vec::with_capacity(keep.len() + 1);
        let venue_str = venue.to_string();
        params_vec.push(&venue_str);
        let keep_strs: Vec<String> = keep.iter().map(|i| i.to_string()).collect();
        for s in &keep_strs {
            params_vec.push(s);
        }
        if let Err(e) = tx.execute(&sql, params_vec.as_slice()) {
            let _ = resp.send(Err(e.into()));
            return;
        }
    }

    let _ = resp.send(tx.commit().map_err(Into::into));
}

fn opt_decimal(v: Value) -> duckdb::Result<Option<Decimal>> {
    match v {
        Value::Null => Ok(None),
        other => value_to_decimal(other).map(Some),
    }
}

fn opt_datetime(v: Value) -> duckdb::Result<Option<DateTime<Utc>>> {
    match v {
        Value::Null => Ok(None),
        other => value_to_datetime(other).map(Some),
    }
}

fn map_row(row: &duckdb::Row<'_>) -> duckdb::Result<MarketMetadataDb> {
    let venue: String = row.get(0)?;
    let instrument: String = row.get(1)?;
    let market_type_str: String = row.get(2)?;
    let market_type = market_type_str
        .parse::<MarketType>()
        .map_err(|e| duckdb::Error::FromSqlConversionFailure(2, DuckDbType::Text, e.into()))?;
    let base_volume_24h = opt_decimal(row.get::<_, Value>(3)?)?;
    let quote_volume_24h = opt_decimal(row.get::<_, Value>(4)?)?;
    let open_interest = opt_decimal(row.get::<_, Value>(5)?)?;
    let expiry = opt_datetime(row.get::<_, Value>(6)?)?;
    let resolution_source: Option<String> = row.get(7)?;
    let extra_json: String = row.get(8)?;
    let updated_at = value_to_datetime(row.get::<_, Value>(9)?)?;
    Ok(MarketMetadataDb {
        venue: venue.into(),
        instrument: instrument.into(),
        market_type,
        base_volume_24h,
        quote_volume_24h,
        open_interest,
        expiry,
        resolution_source,
        extra_json,
        updated_at,
    })
}

fn finish_many<I>(
    rows: StdResult<I, duckdb::Error>,
    resp: oneshot::Sender<Result<Vec<MarketMetadataDb>>>,
) where
    I: Iterator<Item = StdResult<MarketMetadataDb, duckdb::Error>>,
{
    match rows {
        Ok(mapped) => {
            let collected: StdResult<Vec<_>, duckdb::Error> = mapped.collect();
            let _ = resp.send(collected.map_err(Into::into));
        }
        Err(err) => {
            let _ = resp.send(Err(err.into()));
        }
    }
}
