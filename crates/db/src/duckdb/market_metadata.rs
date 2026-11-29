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
use std::collections::HashMap;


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


fn decimal_as_text(d: Option<Decimal>) -> Option<String> {
    d.map(|v| v.round_dp(2).to_string())
}

fn timestamp_as_text(t: Option<DateTime<Utc>>) -> Option<String> {
    t.map(|v| v.to_rfc3339())
}

pub(super) fn upsert(conn: &mut Connection, rows: Vec<MarketMetadataDb>) -> Result<()> {


    let rows: Vec<MarketMetadataDb> = {
        let mut by_key: HashMap<(Venue, Instrument), MarketMetadataDb> =
            HashMap::with_capacity(rows.len());
        for row in rows {
            by_key.insert((row.venue.clone(), row.instrument.clone()), row);
        }
        by_key.into_values().collect()
    };

    let tx = conn.transaction()?;


    for row in &rows {
        tx.execute(
            "DELETE FROM market_metadata WHERE venue = ?1 AND instrument = ?2;",
            params![row.venue.as_str(), row.instrument.as_str()],
        )?;
        tx.execute(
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
        )?;
    }

    tx.commit()?;
    Ok(())
}

pub(super) fn list(conn: &Connection, venue: Venue) -> Result<Vec<MarketMetadataDb>> {
    let mut stmt = conn.prepare(
        r#"SELECT venue, instrument, market_type,
                  base_volume_24h, quote_volume_24h, open_interest,
                  expiry, resolution_source, extra_json, updated_at
             FROM market_metadata WHERE venue = ?1;"#,
    )?;
    let rows = stmt.query_map(params![venue.as_str()], map_row)?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}

pub(super) fn get(
    conn: &Connection,
    venue: Venue,
    instrument: Instrument,
) -> Result<Option<MarketMetadataDb>> {
    let mut stmt = conn.prepare(
        r#"SELECT venue, instrument, market_type,
                  base_volume_24h, quote_volume_24h, open_interest,
                  expiry, resolution_source, extra_json, updated_at
             FROM market_metadata WHERE venue = ?1 AND instrument = ?2;"#,
    )?;
    match stmt.query_row(params![venue.as_str(), instrument.as_str()], map_row) {
        Ok(row) => Ok(Some(row)),
        Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn purge(conn: &mut Connection, venue: Venue, keep: Vec<Instrument>) -> Result<()> {
    let tx = conn.transaction()?;

    if keep.is_empty() {
        tx.execute(
            "DELETE FROM market_metadata WHERE venue = ?1;",
            params![venue.as_str()],
        )?;
    } else {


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
        tx.execute(&sql, params_vec.as_slice())?;
    }

    tx.commit()?;
    Ok(())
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
