//! Real PostgreSQL regression: late commits, independent entries, paging and restart.
use anyhow::Result;
use relay::{postgres::PostgresSource, ResolvedRelayConfig};
use rengine_config::RelayConfig;
use rengine_types::relay::RelayAction;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use testcontainers::{
    core::{ContainerPort, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};

#[tokio::test]
#[ignore = "requires Docker"]
async fn polling_recovers_late_commits_entries_and_persisted_window() -> Result<()> {
    let container = GenericImage::new("postgres", "16-alpine")
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "orders-test")
        .start()
        .await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url =
        format!("postgresql://postgres:orders-test@127.0.0.1:{port}/postgres?sslmode=disable");
    let deadline = Instant::now() + Duration::from_secs(30);
    let (mut client, connection) = loop {
        match tokio_postgres::connect(&url, tokio_postgres::NoTls).await {
            Ok(c) => break c,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => return Err(e.into()),
        }
    };
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    client
        .batch_execute(include_str!(
            "../../relay-fleet/src/solver_orders_fixture.sql"
        ))
        .await?;
    client.batch_execute(r#"
        INSERT INTO processed_requests(request_id,status,origin_chain_id,destination_chain_id,request_data,fill_data,created_at)
        SELECT id,'pending',8453,42161,'{}','{}',now()-interval '1 minute' FROM unnest(ARRAY['a','b','c']) id;
        INSERT INTO processed_requests(request_id,status,origin_chain_id,request_data,fill_data,created_at) VALUES
        ('other-chain','pending',999,'{}','{}',now()),
        ('old','pending',8453,'{}','{}',now()-interval '1 day');
        ALTER TABLE processed_requests RENAME TO order_rows;
        CREATE VIEW processed_requests AS SELECT request_id,
            CASE WHEN current_setting('transaction_read_only')='on'
                   AND current_setting('transaction_isolation')='repeatable read'
                 THEN status ELSE NULL END AS status,
            origin_chain_id,destination_chain_id,request_data,fill_data,created_at,updated_at FROM order_rows;
    "#).await?;
    let raw: RelayConfig = toml::from_str(&format!(
        r#"
        metadata = {{ database_url = '{url}' }}
        postgres = {{ poll_interval = '1s', initial_lookback = '10m', page_size = 1 }}
        [chains.base]
        chain_id = 8453
        vm = 'evm'
        block_time = '1s'
        wallets = ['0x1111111111111111111111111111111111111111']
    "#
    ))?;
    let mut config = ResolvedRelayConfig::resolve(&raw)?;
    let mut source = PostgresSource::connect(&config, &BTreeMap::new()).await?;
    // Each call is bounded, including startup; the sweep eventually covers history.
    let initial = collect(&mut source, 12).await?;
    assert_eq!(
        initial.keys().map(String::as_str).collect::<Vec<_>>(),
        ["a", "b", "c"]
    );
    let mut cursors = BTreeMap::new();
    if let RelayAction::SetCursor(cursor) = source.window_action()? {
        cursors.insert(cursor.name.clone(), cursor);
    } else {
        panic!("expected persisted window");
    }

    // Commit after a completed poll, with timestamps older than already seen rows.
    let transaction = client.transaction().await?;
    transaction.batch_execute(r#"
        INSERT INTO order_rows(request_id,status,origin_chain_id,request_data,fill_data,created_at,updated_at)
        VALUES ('late','pending',8453,'{}','{}',now()-interval '2 minutes',now()-interval '2 minutes');
    "#).await?;
    assert!(!source.snapshot().await?.contains_key("late"));
    transaction.commit().await?;
    assert!(collect(&mut source, 12).await?.contains_key("late"));

    // Parent timestamp stays unchanged while its entry arrives and then changes.
    let parent_before = initial["b"].order.updated_at;
    client
        .batch_execute(
            r#"
        INSERT INTO processed_request_entries(request_id,kind,chain_id,transaction_id,block,wallet)
        VALUES ('b','fill',8453,'0xabc',42,'0x1111111111111111111111111111111111111111');
        UPDATE order_rows SET status='success',updated_at=now() WHERE request_id='a';
    "#,
        )
        .await?;
    let snapshot = collect(&mut source, 12).await?;
    assert_eq!(snapshot["b"].order.updated_at, parent_before);
    assert_eq!(snapshot["b"].entries[0].block, 42);
    assert_eq!(snapshot["a"].order.status, "success");
    client
        .batch_execute("UPDATE processed_request_entries SET block=43 WHERE request_id='b'")
        .await?;
    assert_eq!(collect(&mut source, 12).await?["b"].entries[0].block, 43);

    // A changed lookback cannot reset a persisted boundary or lose offline work.
    config.postgres.as_mut().unwrap().initial_lookback = Duration::from_nanos(1);
    let mut restarted = PostgresSource::connect(&config, &cursors).await?;
    assert_eq!(collect(&mut restarted, 12).await?.len(), 4);
    assert!(PostgresSource::connect(&config, &BTreeMap::new())
        .await?
        .initial
        .is_empty());
    config.postgres.as_mut().unwrap().max_orders = 2;
    let mut limited = PostgresSource::connect(&config, &cursors).await?;
    assert!(limited.initial.len() <= 2);
    assert_eq!(collect(&mut limited, 12).await?.len(), 4);
    config.postgres.as_mut().unwrap().max_orders = 10_000;
    client
        .batch_execute("ALTER TABLE processed_request_entries RENAME TO unavailable_entries")
        .await?;
    let before_failure = cursor_value(&source)?;
    assert!(source.snapshot().await.is_err());
    assert_eq!(before_failure, cursor_value(&source)?);
    client
        .batch_execute("ALTER TABLE unavailable_entries RENAME TO processed_request_entries")
        .await?;
    assert_eq!(collect(&mut source, 12).await?.len(), 4);
    config.metadata.database_url = config
        .metadata
        .database_url
        .replace("/postgres?", "/different?");
    assert!(PostgresSource::connect(&config, &cursors).await.is_err());
    // The SQL projection must preserve the Kafka decoder's exact result,
    // including malformed refs, while omitting large unused transaction data.
    for text in [
        include_str!("fixtures/fill_data_success.json"),
        include_str!("fixtures/fill_data_failure_refund.json"),
        include_str!("fixtures/fill_data_edge_cases.json"),
    ] {
        let mut fill: serde_json::Value = serde_json::from_str(text)?;
        if let Some(encoded) = fill.as_str() {
            fill = serde_json::from_str(encoded)?;
        }
        client
            .execute(
                "UPDATE order_rows SET fill_data=$1 WHERE request_id='b'",
                &[&fill],
            )
            .await?;
        let raw: serde_json::Value = client
            .query_one(
                "SELECT row_to_json(r)::jsonb FROM order_rows r WHERE request_id='b'",
                &[],
            )
            .await?
            .get(0);
        let relay::kafka::decode::Row::Order(expected) =
            relay::kafka::decode::decode("processed_requests", &raw)?
        else {
            panic!("order")
        };
        assert_eq!(collect(&mut source, 12).await?["b"].order, expected);
    }
    // A large old history must not expand one poll or delay an entry-only
    // update until the historical sweep reaches its parent.
    client.batch_execute(r#"
        INSERT INTO order_rows(request_id,status,origin_chain_id,request_data,fill_data,created_at,updated_at)
        SELECT 'bulk-'||n,'pending',8453,'{}','{}',now()-interval '5 minutes',now()-interval '5 minutes'
        FROM generate_series(1,100) n;
        UPDATE processed_request_entries SET block=99,updated_at=now() WHERE request_id='b';
    "#).await?;
    let mut found_update = false;
    for _ in 0..8 {
        let batch = source.snapshot().await?;
        assert!(
            batch.len() <= 2,
            "history must not grow the per-poll transfer"
        );
        found_update |= batch
            .get("b")
            .is_some_and(|b| b.entries.first().is_some_and(|e| e.block == 99));
    }
    assert!(
        found_update,
        "child changes must be selected independently of the sweep"
    );
    // Restart at the exact saved positions, including a partially traversed page.
    let RelayAction::SetCursor(cursor) = source.window_action()? else {
        panic!("cursor")
    };
    cursors.insert(cursor.name.clone(), cursor);
    config.metadata.database_url = url;
    let resumed = PostgresSource::connect(&config, &cursors).await?;
    assert!(resumed.initial.len() <= 2);
    driver.abort();
    Ok(())
}

fn cursor_value(source: &PostgresSource) -> Result<String> {
    let RelayAction::SetCursor(cursor) = source.window_action()? else {
        panic!("cursor")
    };
    Ok(cursor.value.to_string())
}

async fn collect(
    source: &mut PostgresSource,
    polls: usize,
) -> Result<BTreeMap<String, relay::postgres::ObservedOrder>> {
    let mut rows = source.initial.clone();
    for _ in 0..polls {
        let page = source.snapshot().await?;
        assert!(page.len() <= source.config.page_size * 2);
        rows.extend(page);
    }
    Ok(rows)
}
