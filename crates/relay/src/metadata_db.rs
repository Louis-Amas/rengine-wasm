//! Read currencies once at startup in a read-only, repeatable-read transaction.
use crate::source::CurrencyRow;
use anyhow::{ensure, Context, Result};
use rengine_config::RelayMetadataConfig;
use rengine_types::relay::MetadataSource;
use std::{str::FromStr, time::Duration};
use tokio::time::timeout;
use tokio_postgres::{config::Host, Config, IsolationLevel};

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
    let mut pg = Config::from_str(&config.database_url)
        .context("invalid metadata database configuration")?;
    pg.connect_timeout(Duration::from_secs(10));
    pg.options("-c default_transaction_read_only=on -c statement_timeout=10000");
    if let Some(profile) = &config.aws_profile {
        let host = match pg.get_hosts() {
            [Host::Tcp(host)] => host.clone(),
            _ => anyhow::bail!("RDS requires one TCP host"),
        };
        let user = pg
            .get_user()
            .context("RDS database user required")?
            .to_string();
        let port = pg.get_ports().first().copied().unwrap_or(5432).to_string();
        let region = config
            .aws_region
            .as_deref()
            .context("RDS region required")?;
        let output = tokio::process::Command::new("aws")
            .kill_on_drop(true)
            .args([
                "--profile",
                profile,
                "--region",
                region,
                "rds",
                "generate-db-auth-token",
                "--hostname",
                &host,
                "--port",
                &port,
                "--username",
                &user,
            ])
            .output()
            .await
            .context("could not run RDS token provider")?;
        ensure!(
            output.status.success(),
            "RDS token provider failed; check AWS session"
        );
        pg.password(String::from_utf8(output.stdout)?.trim());
    }
    let mut tls = native_tls::TlsConnector::builder();
    if let Some(path) = &config.root_certificate {
        tls.add_root_certificate(native_tls::Certificate::from_pem(
            &tokio::fs::read(path).await?,
        )?);
    }
    let (mut client, connection) = pg
        .connect(postgres_native_tls::MakeTlsConnector::new(tls.build()?))
        .await
        .context("metadata database connection failed")?;
    // Abort the connection driver on success, failure or cancellation.
    struct Driver(tokio::task::JoinHandle<()>);
    impl Drop for Driver {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _driver = Driver(tokio::spawn(async move {
        let _ = connection.await;
    }));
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
    }
    transaction.commit().await?;
    ensure!(
        !rows.is_empty(),
        "no currency metadata for configured chains"
    );
    Ok(rows)
}
