//! The startup snapshot uses real PostgreSQL types and read-only transactions.
use anyhow::Result;
use relay::metadata_db::read_metadata;
use rengine_config::RelayMetadataConfig;
use rengine_types::relay::MetadataSource;
use std::time::{Duration, Instant};
use testcontainers::{
    core::{ContainerPort, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};
use tokio::time::sleep;

#[tokio::test]
#[ignore = "requires Docker"]
async fn startup_metadata_is_scoped_read_only_optional_and_refreshed_on_restart() -> Result<()> {
    let container = GenericImage::new("postgres", "16-alpine")
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "metadata-test")
        .start()
        .await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url =
        format!("postgresql://postgres:metadata-test@127.0.0.1:{port}/postgres?sslmode=disable");
    let deadline = Instant::now() + Duration::from_secs(30);
    let (client, connection) = loop {
        match tokio_postgres::connect(&url, tokio_postgres::NoTls).await {
            Ok(c) => break c,
            Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(100)).await,
            Err(e) => return Err(e.into()),
        }
    };
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    client.batch_execute(r#"
        CREATE TABLE currency_rows(chain_id bigint, address bytea, symbol text, name text, decimals smallint);
        INSERT INTO currency_rows VALUES
          (8453, decode(repeat('11',20),'hex'), 'USDC', 'USD Coin', 6),
          (42161, decode(repeat('22',20),'hex'), 'ETH', 'Ether', 18);
        CREATE VIEW currencies AS SELECT chain_id,address,symbol,
          CASE WHEN current_setting('transaction_read_only')='on'
                 AND current_setting('transaction_isolation')='repeatable read'
               THEN name ELSE NULL END AS name, decimals FROM currency_rows;
    "#).await?;
    let config: RelayMetadataConfig = toml::from_str(&format!("database_url='{url}'"))?;
    // swap_currencies deliberately does not exist: disabling it must skip the query.
    let first = read_metadata(&config, &[8453], false).await?;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].address, vec![0x11; 20]);
    assert_eq!(first[0].decimals, 6);
    assert_eq!(first[0].name, "USD Coin");
    assert_eq!(first[0].source, MetadataSource::Currencies);
    assert!(read_metadata(&config, &[8453], true).await.is_err());
    assert!(read_metadata(&config, &[999], false).await.is_err());

    client
        .batch_execute(
            r#"
        CREATE TABLE swap_currencies (LIKE currency_rows);
        INSERT INTO swap_currencies VALUES
          (8453, decode(repeat('33',20),'hex'), 'WETH', 'Wrapped Ether', 18);
        UPDATE currency_rows SET name='Updated USDC' WHERE chain_id=8453;
    "#,
        )
        .await?;
    // The returned snapshot stays immutable; a new startup read sees the change.
    assert_eq!(first[0].name, "USD Coin");
    let restarted = read_metadata(&config, &[8453], true).await?;
    assert_eq!(restarted.len(), 2);
    assert_eq!(restarted[0].name, "Updated USDC");
    assert_eq!(restarted[1].source, MetadataSource::SwapCurrencies);
    assert_eq!(restarted[1].decimals, 18);
    client
        .batch_execute("UPDATE currency_rows SET decimals=NULL WHERE chain_id=8453")
        .await?;
    assert!(read_metadata(&config, &[8453], false).await.is_err());
    drop(client);
    driver.abort();
    Ok(())
}
