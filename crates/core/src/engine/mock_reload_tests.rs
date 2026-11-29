use super::*;
use rengine_interfaces::db::MockMarketSelectionRepository;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
};

fn market() -> MarketSelectionDb {
    MarketSelectionDb {
        venue: "MOCK".into(),
        instrument: "BTC/USDC-perp".into(),
        market_type: MarketType::Perp,
    }
}

async fn reply_catalogue(listener: TcpListener) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = [0; 4096];
    socket.read(&mut request).await.unwrap();
    let body = r#"["BTC/USDC-perp"]"#;
    socket.write_all(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(), body,
    ).as_bytes()).await.unwrap();
}

/// Drive the real crank on this task alongside the client, not in an unsafe
/// Send wrapper or a spawned/shared Engine. Both HTTP discovery and the WS
/// handshake are genuinely blocked by a local TCP peer.
#[tokio::test]
async fn mock_reload_blocked_network_does_not_block_crank() {
    for block_discovery in [true, false] {
        let (mut engine, _requests) = Engine::new_test().await.unwrap();
        let venue = market().venue;
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = rengine_config::MockExchangePublicConfig {
            http_url: format!("http://{}", http.local_addr().unwrap()),
            ws_url: format!("ws://{}", ws.local_addr().unwrap()),
            ..Default::default()
        };
        engine
            .readers_config
            .insert(venue.clone(), ReaderExchangeConfig::Mock(config));
        let commands = engine.venue_cmd_tx.clone();
        let snapshots = engine.snapshot_client();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let client = async move {
            let (resp, mut response) = oneshot::channel();
            commands
                .send(VenueCommand::SetEnabledMarkets {
                    venue: venue.clone(),
                    markets: vec![market()],
                    resp,
                })
                .unwrap();
            // The peer accepts but never answers the chosen I/O operation.
            let blocked_socket = if block_discovery {
                http.accept().await.unwrap().0
            } else {
                reply_catalogue(http).await;
                ws.accept().await.unwrap().0
            };
            assert!(matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            let (resp, busy) = oneshot::channel();
            commands
                .send(VenueCommand::SetEnabledMarkets {
                    venue: venue.clone(),
                    markets: vec![],
                    resp,
                })
                .unwrap();
            let err = time::timeout(Duration::from_millis(200), busy)
                .await
                .expect("crank stalled behind mock I/O")
                .unwrap()
                .unwrap_err();
            assert!(err.to_string().contains("already in progress"));
            let account = Account {
                venue,
                market_type: MarketType::Perp,
                account_id: "test".into(),
            };
            assert!(
                snapshots.read(&account, &[]).await.is_some(),
                "snapshot starved behind mock I/O"
            );
            // Dropping the caller alone must not allow a concurrent edit to
            // overtake an operation whose persistence outcome may be unknown.
            drop(response);
            shutdown_tx.send(()).unwrap();
            drop(blocked_socket);
        };
        let (result, ()) = time::timeout(Duration::from_secs(2), async {
            tokio::join!(engine.crank(shutdown_rx), client)
        })
        .await
        .expect("crank or shutdown waited for network");
        result.unwrap();
        assert!(engine.mock_reload_jobs.is_empty());
        assert!(engine.mock_reload_busy.is_empty());
        assert!(engine.mock_changes.is_empty());
    }
}

#[tokio::test]
async fn mock_reload_blocked_database_does_not_block_crank_and_failure_keeps_reader() {
    let (mut engine, _requests) = Engine::new_test().await.unwrap();
    let venue = market().venue;
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = rengine_config::MockExchangePublicConfig {
        http_url: format!("http://{}", http.local_addr().unwrap()),
        ws_url: "ws://127.0.0.1:1".into(),
        ..Default::default()
    };
    engine
        .readers_config
        .insert(venue.clone(), ReaderExchangeConfig::Mock(config.clone()));
    let old = build_mock_candidate(&venue, &config, &[], Mapping::default())
        .await
        .unwrap();
    let old_reader = old.adapter.public_reader.clone();
    engine.install_mock_reader(venue.clone(), &config, old);

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut repository = MockMarketSelectionRepository::new();
    repository.expect_set_markets().times(1).returning({
        let entered = entered.clone();
        let release = release.clone();
        move |_, _| {
            let entered = entered.clone();
            let release = release.clone();
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                bail!("injected persistence failure")
            })
        }
    });
    // Same production preparation and completion path, with only the
    // repository substituted. Empty selection requires no WS feed readiness.
    let (resp, response) = oneshot::channel();
    engine.mock_reload_busy.insert(venue.clone());
    let worker_venue = venue.clone();
    engine.mock_reload_jobs.spawn(async move {
        let result = prepare_mock_reload(
            worker_venue.clone(),
            config,
            vec![],
            vec![],
            Arc::new(repository),
        )
        .await;
        (worker_venue, resp, result)
    });
    let snapshots = engine.snapshot_client();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let client = async {
        reply_catalogue(http).await;
        entered.notified().await;
        let account = Account {
            venue: venue.clone(),
            market_type: MarketType::Perp,
            account_id: "test".into(),
        };
        assert!(
            snapshots.read(&account, &[]).await.is_some(),
            "snapshot starved behind DB"
        );
        release.notify_one();
        assert!(response
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("injected persistence failure"));
        shutdown_tx.send(()).unwrap();
    };
    let (result, ()) = time::timeout(Duration::from_secs(2), async {
        tokio::join!(engine.crank(shutdown_rx), client)
    })
    .await
    .unwrap();
    result.unwrap();
    let current = engine.reader_exchanges.public_reader(&venue).unwrap();
    let old_reader: Arc<dyn rengine_interfaces::PublicExchangeReader + Send + Sync> = old_reader;
    assert!(Arc::ptr_eq(&current, &old_reader));
    assert!(engine.mock_reload_busy.is_empty());
}

#[tokio::test]
async fn mock_reload_candidate_drop_aborts_pump_and_swap_rejects_old_feed() {
    let (mut engine, _requests) = Engine::new_test().await.unwrap();
    let venue = market().venue;
    let config = rengine_config::MockExchangePublicConfig {
        ws_url: "ws://127.0.0.1:1".into(),
        ..Default::default()
    };
    let candidate = build_mock_candidate(&venue, &config, &[], Mapping::default())
        .await
        .unwrap();
    let adapter = candidate.adapter.clone();
    drop(candidate);
    tokio::task::yield_now().await;
    assert!(
        adapter.ws_handle.is_finished(),
        "cancelled candidate leaked its WS pump"
    );

    let (old_tx, old_rx) = unbounded_channel();
    engine.mock_changes.insert(
        venue.clone(),
        MockChangesStream {
            first: None,
            rx: old_rx,
        },
    );
    let key = VenueBookKey {
        venue: venue.clone(),
        instrument: market().instrument,
    };
    old_tx
        .send(vec![Action::SetOrderbook(
            key.clone(),
            OrderBook::default(),
        )])
        .unwrap();
    let candidate = build_mock_candidate(&venue, &config, &[], Mapping::default())
        .await
        .unwrap();
    engine.install_mock_reader(venue.clone(), &config, candidate);
    old_tx
        .send(vec![Action::SetOrderbook(key, OrderBook::default())])
        .unwrap();
    let result =
        Action::HandleExecutionResult(ExecutionResult::Orderbook(rengine_types::TimestampedData {
            data: OrderbookResults::BulkCancel(vec![]),
            emited_at: rengine_types::Timestamp::now(),
            received_at: rengine_types::Timestamp::now(),
        }));
    old_tx
        .send(vec![result, Action::RecordTrades(vec![])])
        .unwrap();
    drop(old_tx);
    engine.mock_retired_jobs.join_next().await.unwrap().unwrap();
    assert!(
        matches!(
            engine.changes_rx.try_recv().unwrap().as_slice(),
            [Action::HandleExecutionResult(_), Action::RecordTrades(_)]
        ),
        "in-flight execution acknowledgement or historical fill was lost"
    );
    assert!(
        engine.changes_rx.try_recv().is_err(),
        "retired feed leaked into main changes"
    );
    engine.stop().await;
}

#[tokio::test]
async fn mock_reload_success_persists_and_installs_empty_selection() {
    let (mut engine, _requests) = Engine::new_test().await.unwrap();
    let venue = market().venue;
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = rengine_config::MockExchangePublicConfig {
        http_url: format!("http://{}", http.local_addr().unwrap()),
        ws_url: "ws://127.0.0.1:1".into(),
        markets: vec![market().instrument],
        ..Default::default()
    };
    let old = build_mock_candidate(&venue, &config, &[], Mapping::default())
        .await
        .unwrap();
    let old_adapter = old.adapter.clone();
    engine.install_mock_reader(venue.clone(), &config, old);
    engine
        .readers_config
        .insert(venue.clone(), ReaderExchangeConfig::Mock(config));
    engine.state.write().orderbooks.insert(
        VenueBookKey {
            venue: venue.clone(),
            instrument: market().instrument,
        },
        OrderBook::default(),
    );
    let commands = engine.venue_cmd_tx.clone();
    let repository = engine.db.duckdb.clone();
    repository
        .set_markets(venue.clone(), vec![market()])
        .await
        .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let client = async {
        let (resp, response) = oneshot::channel();
        commands
            .send(VenueCommand::SetEnabledMarkets {
                venue: venue.clone(),
                markets: vec![],
                resp,
            })
            .unwrap();
        reply_catalogue(http).await;
        response.await.unwrap().unwrap();
        assert!(repository
            .list_markets(venue.clone())
            .await
            .unwrap()
            .is_empty());
        shutdown_tx.send(()).unwrap();
    };
    let (result, ()) = time::timeout(Duration::from_secs(2), async {
        tokio::join!(engine.crank(shutdown_rx), client)
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(
        matches!(engine.readers_config.get(&venue), Some(ReaderExchangeConfig::Mock(c)) if c.markets.is_empty())
    );
    assert!(engine.state.read().orderbooks.is_empty());
    assert!(engine
        .mappings
        .map_instrument(&venue, &market().instrument)
        .is_ok());
    assert!(old_adapter.ws_handle.is_finished());
    assert!(engine.mock_reload_busy.is_empty());
}
