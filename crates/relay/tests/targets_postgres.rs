//! Dedicated disposable Postgres: never uses a developer or production database.
use anyhow::Result;
use rengine_config::RelayTargetsConfig;
use rengine_types::{
    relay::{RelayAction, RelayState},
    Action, Timestamp,
};
use testcontainers::{
    core::{ContainerPort, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};
use tokio::time::{sleep, timeout, Duration, Instant};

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
      CREATE TABLE currencies(chain_id bigint,id text,address bytea,decimals smallint,bridgeable boolean DEFAULT true,canonical boolean DEFAULT false);
      INSERT INTO currencies(chain_id,id,address,decimals) VALUES
        (1,'eth',decode(repeat('00',20),'hex'),18),
        (1,'usdc',decode(repeat('11',20),'hex'),6),
        (56,'usdc',decode(repeat('22',20),'hex'),18);
      INSERT INTO currencies(chain_id,id,address,decimals,bridgeable) VALUES
        (1,'anime',decode(repeat('33',20),'hex'),18,false),
        (2741,'pengu',decode(repeat('44',20),'hex'),18,true),
        (792703809,'pengu',decode(repeat('55',32),'hex'),6,true);
      INSERT INTO chain_rows VALUES (1,1000000000000000000,
        '{"balanceConfiguration":{"anime":{"targetBalance":"1000000000000000000"},"usdc":{"targetBalance":"2500000000"},"usdg":{"targetBalance":"0","totalInventory":{"targetBalance":"10000000000000"}}}}');
      INSERT INTO chain_rows VALUES
        (2741,NULL,'{"balanceConfiguration":{"pengu":{"targetBalance":"1000000000000000000"}}}'),
        (792703809,NULL,'{"balanceConfiguration":{"pengu":{"targetBalance":"1000000"}}}');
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
        find("anime", Some(1)).amount,
        "1000000000000000000",
        "retained target uses exact deployment precision even when no longer bridgeable"
    );
    let pengu = relay::targets::read_snapshot(&config, &[2741, 792703809]).await?;
    assert_eq!(
        pengu.targets.iter().filter(|t| t.asset == "pengu").count(),
        2
    );
    assert!(
        pengu
            .targets
            .iter()
            .filter(|t| t.asset == "pengu")
            .all(|t| t.amount == "1000000000000000000"),
        "non-accumulable target units follow each deployment's decimals"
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
    // Exercise the actual poller against mutable local fixtures. Production is never written.
    client.batch_execute("UPDATE chain_rows SET metadata=jsonb_set(metadata,'{balanceConfiguration,unknown}','{\"targetBalance\":\"123\"}') WHERE id=1").await?;
    config.poll_interval = Duration::from_millis(100);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let poller = tokio::spawn(relay::targets::run(config.clone(), vec![1], tx));
    let mut state = RelayState::default();
    let first = timeout(Duration::from_secs(5), rx.recv()).await?.unwrap();
    for action in first {
        let Action::Relay(action) = action else {
            panic!("unexpected action")
        };
        assert!(matches!(action, RelayAction::RefreshTargets(Some(_))));
        assert!(state.apply(action, Timestamp::now()).is_empty());
    }
    let first_view = state.targets_view(Timestamp::now());
    assert!(first_view.fresh && !first_view.complete);
    assert_eq!(first_view.unresolved[0].asset, "unknown");
    assert_eq!(first_view.unresolved[0].raw_amount, "123");
    client.batch_execute("UPDATE chain_rows SET metadata='{\"balanceConfiguration\":{\"eth\":{\"targetBalance\":\"0\"},\"usdc\":{\"targetBalance\":\"123456789012345678901234\"}}}'").await?;
    timeout(Duration::from_secs(5), async {
        loop {
            for action in rx.recv().await.expect("poller remains running") {
                let Action::Relay(action) = action else {
                    panic!("unexpected action")
                };
                assert!(
                    state.apply(action, Timestamp::now()).is_empty(),
                    "no persistence events"
                );
            }
            let view = state.targets_view(Timestamp::now());
            let targets = &view.snapshot.as_ref().unwrap().targets;
            if targets
                .iter()
                .any(|t| t.asset == "usdc" && t.amount == "123456789012345678901234000000000000")
            {
                assert!(view.fresh);
                assert!(view.complete && view.unresolved.is_empty());
                assert_eq!(targets.len(), 2, "removed USDG targets disappear");
                let eth = targets.iter().find(|t| t.asset == "eth").unwrap();
                assert_eq!(
                    eth.amount, "0",
                    "explicit native zero overrides legacy fallback"
                );
                assert_eq!(eth.source, "chains.metadata.balanceConfiguration");
                break;
            }
        }
    })
    .await?;
    client.batch_execute("UPDATE chain_rows SET metadata=jsonb_set(metadata,'{balanceConfiguration,usdc,targetBalance}','\"1.5\"')").await?;
    assert!(
        relay::targets::read_snapshot(&config, &[1]).await.is_err(),
        "fractional base units are refused"
    );
    timeout(Duration::from_secs(5), async {
        loop {
            for action in rx.recv().await.expect("poller remains running") {
                let Action::Relay(action) = action else {
                    panic!("unexpected action")
                };
                assert!(state.apply(action, Timestamp::now()).is_empty());
            }
            if !state.targets_view(Timestamp::now()).last_poll_succeeded {
                assert!(!state.targets_view(Timestamp::now()).fresh);
                break;
            }
        }
    })
    .await?;
    poller.abort();
    let _ = poller.await;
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
