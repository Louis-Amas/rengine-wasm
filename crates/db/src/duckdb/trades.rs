use super::utils::{value_to_datetime, value_to_decimal};
use anyhow::{anyhow, Result};
use chrono::Utc;
use duckdb::{params, Connection};
use rengine_types::{
    db::{Exposure, InitialCexBalance, TradeDb},
    Account, Symbol,
};
use rust_decimal::Decimal;

const CREATE_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS trade (
        received_at   TIMESTAMP    NOT NULL,
        emitted_at    TIMESTAMP    NOT NULL,
        order_id      BIGINT       NOT NULL,
        trade_id      BIGINT       NOT NULL,
        account       TEXT         NOT NULL,
        base          TEXT         NOT NULL,
        quote         TEXT         NOT NULL,
        side          TEXT         NOT NULL,
        market_type   TEXT         NOT NULL,
        price         DECIMAL(28,18) NOT NULL,
        size          DECIMAL(28,18) NOT NULL,
        fee           DECIMAL(28,18) NOT NULL,
        fee_symbol    TEXT         NOT NULL,
        UNIQUE (account, trade_id)
    );
"#;

pub(super) fn initialize(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(CREATE_SQL)?;
    let legacy_unique: bool = tx.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM duckdb_constraints()
            WHERE database_name = current_database()
              AND schema_name = current_schema()
              AND table_name = 'trade'
              AND constraint_type = 'UNIQUE'
              AND constraint_column_names = ['trade_id']
        )",
        [],
        |row| row.get(0),
    )?;

    if legacy_unique {
        // DuckDB cannot DROP CONSTRAINT. Rebuild in one transaction so any
        // failure restores the original table and its rows. Copy in SQL to
        // preserve timestamp/decimal precision; BY NAME also tolerates column
        // reordering and rejects unexpected columns rather than losing them.
        tx.execute_batch("ALTER TABLE trade RENAME TO trade_legacy_global_id;")?;
        tx.execute_batch(CREATE_SQL)?;
        tx.execute_batch(
            "INSERT INTO trade BY NAME SELECT * FROM trade_legacy_global_id;
             DROP TABLE trade_legacy_global_id;",
        )?;
    }

    tx.commit()?;
    Ok(())
}

pub(super) fn add_trades(conn: &mut Connection, trades: Vec<TradeDb>) -> Result<()> {
    let tx = conn.transaction()?;

    for trade in trades {
        tx.execute(
            "INSERT INTO trade (
                    received_at,
                    emitted_at,
                    order_id,
                    trade_id,
                    account,
                    base,
                    quote,
                    side,
                    market_type,
                    price,
                    size,
                    fee,
                    fee_symbol
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13);",
            params![
                trade.received_at.to_string(),
                trade.emitted_at.to_string(),
                trade.order_id.to_string(),
                trade.trade_id.to_string(),
                trade.account,
                trade.base.to_string(),
                trade.quote.to_string(),
                trade.side,
                trade.market_type,
                trade.price.to_string(),
                trade.size.to_string(),
                trade.fee.to_string(),
                trade.fee_symbol.to_string(),
            ],
        )
        .map_err(|err| anyhow!("couldn't insert trade {err:?}"))?;
    }

    tx.commit()?;
    Ok(())
}

pub(super) fn list_trades(conn: &Connection, account: Account) -> Result<Vec<TradeDb>> {
    let mut stmt = conn.prepare(
        "SELECT
                received_at,
                emitted_at,
                order_id,
                trade_id,
                account,
                base,
                quote,
                side,
                market_type,
                price,
                size,
                fee,
                fee_symbol
            FROM trade
            WHERE account = ?1
        ORDER BY received_at DESC;",
    )?;

    let rows = stmt.query_map(params![account.to_string()], |row| {
        Ok(TradeDb {
            received_at: value_to_datetime(row.get(0)?)?,
            emitted_at: value_to_datetime(row.get(1)?)?,
            order_id: row.get::<_, i64>(2)?,
            trade_id: row.get::<_, i64>(3)?,
            account: row.get(4)?,
            base: row.get::<_, String>(5)?.into(),
            quote: row.get::<_, String>(6)?.into(),
            side: row.get(7)?,
            market_type: row.get(8)?,
            price: value_to_decimal(row.get(9)?)?,
            size: value_to_decimal(row.get(10)?)?,
            fee: value_to_decimal(row.get(11)?)?,
            fee_symbol: row.get::<_, String>(12)?.into(),
        })
    })?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}

pub(super) fn load_exposures(conn: &Connection, account: Account) -> Result<Vec<Exposure>> {
    const EXPOSURE_QUERY: &str = r#"
    SELECT
        account,
        base,
        quote,
        CAST(
            SUM(
                CASE WHEN side = 'bid' THEN CAST(size AS DECIMAL(28,18))
                     WHEN side = 'ask' THEN -CAST(size AS DECIMAL(28,18))
                     ELSE CAST(0 AS DECIMAL(28,18)) END
                - CASE WHEN fee > 0 AND fee_symbol = base THEN CAST(fee AS DECIMAL(28,18))
                       ELSE CAST(0 AS DECIMAL(28,18)) END
            ) AS DECIMAL(28,18)
        ) AS base_exposure,
        CAST(
            SUM(
                CASE WHEN side = 'bid' THEN -(
                    CAST(size AS DECIMAL(28,18)) * CAST(price AS DECIMAL(28,10))
                )
                WHEN side = 'ask' THEN (
                    CAST(size AS DECIMAL(28,18)) * CAST(price AS DECIMAL(28,10))
                )
                ELSE CAST(0 AS DECIMAL(28,18)) END
                - CASE WHEN fee > 0 AND fee_symbol = quote THEN CAST(fee AS DECIMAL(28,18))
                       ELSE CAST(0 AS DECIMAL(28,18)) END
            ) AS DECIMAL(28,18)
        ) AS quote_exposure,
        MAX(emitted_at) as latest_emitted,
    FROM trade
    WHERE account = ?1
    GROUP BY account, base, quote
    ORDER BY account, base, quote
"#;

    let mut stmt = conn.prepare(EXPOSURE_QUERY)?;

    let rows = stmt.query_map([account.to_string()], |row| {
        Ok(Exposure {
            account: row.get::<_, String>(0)?.parse().unwrap(),
            base: row.get::<_, String>(1)?.into(),
            quote: row.get::<_, String>(2)?.into(),
            base_exposure: value_to_decimal(row.get(3)?)?,
            quote_exposure: value_to_decimal(row.get(4)?)?,
            at: Utc::now().into(),
            latest_emitted_at: value_to_datetime(row.get(5)?)?.into(),
        })
    })?;
    Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
}

pub(super) fn upsert_initial_cex_balance(
    conn: &Connection,
    account: Account,
    symbol: Symbol,
    amount: Decimal,
) -> Result<()> {
    let now = Utc::now();
    conn.execute(
        r#"INSERT INTO initial_cex_balance (account, symbol, amount, updated_at)
           VALUES (?1, ?2, ?3, ?4)
           ON CONFLICT (account, symbol)
           DO UPDATE SET amount = EXCLUDED.amount, updated_at = EXCLUDED.updated_at"#,
        params![
            account.to_string(),
            symbol.to_string(),
            amount.to_string(),
            now.to_string(),
        ],
    )?;
    Ok(())
}

pub(super) fn load_initial_cex_balances(
    conn: &Connection,
    account: Account,
) -> Result<Vec<InitialCexBalance>> {
    let mut stmt = conn
        .prepare("SELECT account, symbol, amount FROM initial_cex_balance WHERE account = ?1")?;
    let rows = stmt.query_map([account.to_string()], |row| {
        let account_str: String = row.get(0)?;
        let symbol_str: String = row.get(1)?;
        let amount = value_to_decimal(row.get(2)?)?;
        Ok((account_str, symbol_str, amount))
    })?;
    let raw = rows.collect::<duckdb::Result<Vec<_>>>()?;
    let out: Vec<InitialCexBalance> = raw
        .into_iter()
        .filter_map(|(acc, sym, amt)| {
            let account = acc.parse().ok()?;
            Some(InitialCexBalance {
                account,
                symbol: sym.into(),
                amount: amt,
            })
        })
        .collect();
    Ok(out)
}

pub(super) fn delete_initial_cex_balance(
    conn: &Connection,
    account: Account,
    symbol: Symbol,
) -> Result<bool> {
    let n = conn.execute(
        "DELETE FROM initial_cex_balance WHERE account = ?1 AND symbol = ?2",
        params![account.to_string(), symbol.to_string()],
    )?;
    Ok(n > 0)
}
