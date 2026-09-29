//! Read currencies once at startup in a read-only, repeatable-read transaction.
use crate::source::CurrencyRow;
use anyhow::{ensure, Context, Result};
use rengine_config::RelayMetadataConfig;
use rengine_types::relay::MetadataSource;
use std::time::Duration;
use tokio::time::timeout;
use tokio_postgres::IsolationLevel;

pub async fn read_metadata(
    config: &RelayMetadataConfig,
    chain_ids: &[i64],
    include_swap: bool,
) -> Result<Vec<CurrencyRow>> {
    timeout(
        Duration::from_secs(25),
        read_inner(config, chain_ids, include_swap),
    )
    .await
    .context("metadata snapshot timed out")?
}

async fn read_inner(
    config: &RelayMetadataConfig,
    chain_ids: &[i64],
    include_swap: bool,
) -> Result<Vec<CurrencyRow>> {
    let (mut client, _driver) = crate::postgres_connection::connect(config).await?;
    let transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let mut rows = Vec::new();
    let tables = [
        ("currencies", MetadataSource::Currencies),
        ("swap_currencies", MetadataSource::SwapCurrencies),
    ];
    for (table, source) in tables {
        if table == "swap_currencies" && !include_swap {
            continue;
        }
        // Table identifiers come only from the fixed list above; chain ids are parameters.
        let sql = format!("SELECT chain_id::bigint AS chain_id, address, symbol, name, decimals::smallint AS decimals FROM {table} WHERE chain_id = ANY($1::bigint[]) ORDER BY chain_id, address");
        let started = std::time::Instant::now();
        let initial_rows = rows.len();
        for row in transaction
            .query(&sql, &[&chain_ids])
            .await
            .with_context(|| format!("reading {table} metadata"))?
        {
            rows.push(CurrencyRow {
                chain_id: row.try_get("chain_id")?,
                address: row.try_get("address")?,
                symbol: row.try_get("symbol")?,
                name: row.try_get("name")?,
                decimals: row.try_get("decimals")?,
                source,
            });
        }
        tracing::info!(table, rows = rows.len() - initial_rows, elapsed_ms = started.elapsed().as_millis(), "metadata transfer complete");
    }
    transaction.commit().await?;
    ensure!(
        !rows.is_empty(),
        "no currency metadata for configured chains"
    );
    Ok(rows)
}
