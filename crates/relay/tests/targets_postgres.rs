//! Dedicated disposable Postgres: never uses a developer or production database.
use anyhow::Result;
use rengine_config::RelayTargetsConfig;
use testcontainers::{
    core::{ContainerPort, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};
use tokio::time::{sleep, Duration, Instant};

#[tokio::test]
async fn production_target_shapes_are_read_exactly_without_inventing_global_targets() -> Result<()>
{
    let container = GenericImage::new("postgres", "16-alpine")
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "liquidity-test")
        .start()
        .await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url =
        format!("postgresql://postgres:liquidity-test@127.0.0.1:{port}/postgres?sslmode=disable");
    let deadline = Instant::now() + Duration::from_secs(30);
    let (client, connection) = loop {
        match tokio_postgres::connect(&url, tokio_postgres::NoTls).await {
            Ok(c) => break c,
            Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(100)).await,
            Err(e) => return Err(e.into()),
        }
    };
    let driver = tokio::spawn(async move {
        connection.await.unwrap();
    });
    client.batch_execute(r#"
      CREATE TABLE chain_rows(id bigint, target_balance numeric, metadata jsonb);
      CREATE VIEW chains AS SELECT id, metadata,
        CASE WHEN current_setting('transaction_read_only')='on' THEN target_balance ELSE -999 END AS target_balance
        FROM chain_rows;
      CREATE TABLE currencies(chain_id bigint,id text,address bytea,decimals smallint);
      INSERT INTO currencies VALUES
        (1,'eth',decode(repeat('00',20),'hex'),18),
        (1,'usdc',decode(repeat('11',20),'hex'),6),
        (56,'usdc',decode(repeat('22',20),'hex'),18);
      INSERT INTO chain_rows VALUES (1,1000000000000000000,
        '{"balanceConfiguration":{"usdc":{"targetBalance":"2500000000"},"usdg":{"targetBalance":"0","totalInventory":{"targetBalance":"10000000000000"}}}}');
      CREATE TABLE liquidity_positions(asset text, target_amount numeric);
      CREATE TABLE liquidity_chain_balances(asset text,chain_id int,target_amount numeric);
      INSERT INTO liquidity_positions VALUES ('eth',-1000000000000000000);
      INSERT INTO liquidity_chain_balances VALUES ('eth',1,0);
    "#).await?;
    let mut config: RelayTargetsConfig = toml::from_str(&format!("database_url='{url}'"))?;
    let snapshot = relay::targets::read_snapshot(&config, &[1]).await?;
    let find = |asset: &str, chain| {
        snapshot
            .targets
            .iter()
            .find(|t| t.asset == asset && t.chain_id == chain)
            .unwrap()
    };
    assert_eq!(
        find("eth", Some(1)).amount,
        "1000000000000000000",
        "native fallback and read-only transaction"
    );
    assert_eq!(
        find("usdc", Some(1)).amount,
        "2500000000000000000000",
        "canonical USDC precision, not BNB precision"
    );
    assert_eq!(
        find("usdg", Some(1)).amount,
        "0",
        "explicit zero is not missing"
    );
    assert_eq!(
        find("usdg", None).amount,
        "10000000000000000000000000",
        "explicit aggregate USDG target"
    );
    assert!(!snapshot
        .targets
        .iter()
        .any(|t| t.asset == "eth" && t.chain_id.is_none()));
    client.batch_execute("UPDATE chain_rows SET metadata=jsonb_set(metadata,'{balanceConfiguration,usdc,targetBalance}','\"1.5\"')").await?;
    assert!(
        relay::targets::read_snapshot(&config, &[1]).await.is_err(),
        "fractional base units are refused"
    );
    config.liquidity_database = true;
    let ledger = relay::targets::read_snapshot(&config, &[1]).await?;
    assert_eq!(ledger.targets.len(), 2);
    assert_eq!(
        ledger
            .targets
            .iter()
            .find(|t| t.chain_id.is_none())
            .unwrap()
            .amount,
        "-1000000000000000000"
    );
    assert_eq!(
        ledger
            .targets
            .iter()
            .find(|t| t.chain_id == Some(1))
            .unwrap()
            .amount,
        "0"
    );
    drop(client);
    driver.await?;
    Ok(())
}
