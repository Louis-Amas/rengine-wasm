//! End-to-end integration test for the `DuckDB` -> `ClickHouse` offload pipeline.
//!
//! Runs against the real `ClickHouse` service from the repo's `docker-compose.yml`
//! (host `localhost:8123`, db `rengine`, user `user`, password `password`).
//!
//! Bring it up with:
//!
//!     docker compose up -d clickhouse
//!
//! Then run:
//!
//!     cargo test -p rengine-db --test offload_integration -- --ignored --nocapture
//!
//! The test spins up an in-process `mock-exchange`, drives two matching orders
//! through its HTTP API, converts the resulting trades into `Record::Trade`, pushes
//! them into the `Db`'s `DuckDB` analytic queue, then asserts that the queue drains
//! and the rows appear in `ClickHouse`'s `trade` table.
//!
//! Gated behind `#[ignore]` so it never runs in a plain `cargo test` without Docker.

use chrono::Utc;
use mock_exchange::{
    client::ExchangeClient,
    types::{Market, MarketType, OrderType, PlaceOrder, Side, TimeInForce},
    MockExchange, DEFAULT_ACCOUNT,
};
use rengine_config::{ClickHouseConfig, DbConfig};
use rengine_db::Db;
use rengine_types::db::{Record, TradeDb};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::{
    future::Future,
    time::{Duration, Instant},
};
use tokio::time::sleep;

const CH_URL: &str = "http://localhost:8123";
const CH_USER: &str = "user";
const CH_PASSWORD: &str = "password";
const CH_DB: &str = "rengine";

fn ch_config(offload_interval: Duration) -> ClickHouseConfig {
    ClickHouseConfig {
        url: CH_URL.to_string(),
        db_name: CH_DB.to_string(),
        user: CH_USER.to_string(),
        password: CH_PASSWORD.to_string(),
        offload_interval,
        offload_batch_size: 1000,
        // Pick a long interval so the metrics drainer doesn't inject rows during the test.
        metrics_interval: Duration::from_secs(3600),
        save_public_trade: false,
        analytics_retention: Duration::from_secs(24 * 60 * 60),
        analytics_cleanup_interval: Duration::from_secs(60 * 60),
    }
}

fn ch_client() -> clickhouse::Client {
    clickhouse::Client::default()
        .with_url(CH_URL)
        .with_user(CH_USER)
        .with_password(CH_PASSWORD)
        .with_database(CH_DB)
}

async fn ch_available() -> bool {
    // Cheap liveness probe — saves us from hanging when Docker isn't running.
    reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .expect("reqwest client")
        .get(format!("{CH_URL}/ping"))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

fn unique_test_account(label: &str) -> String {
    format!(
        "offload_test_{label}_{}",
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    )
}

async fn truncate_trades_for_account(account: &str) {
    let q = format!("ALTER TABLE trade DELETE WHERE account = '{account}'");
    if let Err(err) = ch_client().query(&q).execute().await {
        panic!("couldn't clean ClickHouse test rows: {err:?}");
    }
}

async fn count_ch_trades(account: &str) -> u64 {
    #[derive(clickhouse::Row, serde::Deserialize)]
    struct CountRow {
        c: u64,
    }
    let rows: Vec<CountRow> = ch_client()
        .query("SELECT count() AS c FROM trade WHERE account = ? SETTINGS select_sequential_consistency = 1")
        .bind(account)
        .fetch_all()
        .await
        .expect("count ClickHouse trades");
    rows.first().map(|r| r.c).unwrap_or(0)
}

async fn wait_until<F, Fut>(timeout: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let start = Instant::now();
    while start.elapsed() < timeout {
        if check().await {
            return true;
        }
        sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires ClickHouse on localhost:8123 (run: docker compose up -d clickhouse)"]
async fn offload_pipeline_end_to_end_with_mock_exchange() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,rengine_db=debug,mock_exchange=warn")
        .try_init();

    assert!(
        ch_available().await,
        "ClickHouse must be reachable at {CH_URL} (bring it up with `docker compose up -d clickhouse`)"
    );

    let test_account = unique_test_account("trades");

    // 1. Mock exchange.
    let http_port = 17171;
    let ws_port = 17172;
    let mut mock = MockExchange::new(http_port, ws_port, None)
        .await
        .expect("mock exchange up");

    // HTTP server binds a moment later; give it a brief moment to start accepting.
    sleep(Duration::from_millis(200)).await;

    let client = ExchangeClient::new(format!("http://127.0.0.1:{http_port}"));

    // 2. Drive mock-exchange with a matching pair.
    let market = Market {
        base: "BTC".into(),
        quote: "USDC".into(),
        market_type: MarketType::Spot,
    };

    let taker = "mock_taker";
    let maker = DEFAULT_ACCOUNT;

    client
        .set_balance("USDC", taker, dec!(100_000))
        .await
        .expect("set taker balance");
    client
        .set_balance("BTC", maker, dec!(10))
        .await
        .expect("set maker balance");

    let maker_order = PlaceOrder {
        account: maker.to_string(),
        side: Side::Sell,
        order_type: OrderType::Limit {
            price: dec!(50_000),
            tif: TimeInForce::Gtc,
        },
        quantity: dec!(1),
        cloid: None,
    };
    client
        .place_order(market.clone(), maker_order)
        .await
        .expect("place maker");

    let taker_order = PlaceOrder {
        account: taker.to_string(),
        side: Side::Buy,
        order_type: OrderType::Limit {
            price: dec!(50_000),
            tif: TimeInForce::Gtc,
        },
        quantity: dec!(1),
        cloid: None,
    };
    client
        .place_order(market.clone(), taker_order)
        .await
        .expect("place taker");

    // Read the mock-exchange-produced trades directly from its state.
    let engine_trades = {
        let ex = mock.exchange.read().await;
        ex.state
            .accounts
            .get(taker)
            .expect("taker account exists after trading")
            .trades
            .clone()
    };
    assert!(
        !engine_trades.is_empty(),
        "mock exchange did not produce any trades"
    );

    // 3. Db with a short offload interval; DuckDB in-memory.
    let db_config = DbConfig {
        duck_db_path: ":memory:".into(),
        clickhouse: Some(ch_config(Duration::from_millis(500))),
    };
    let mut db = Db::new(db_config).await.expect("Db::new");

    // Start clean for this account (previous failed runs may have left rows).
    truncate_trades_for_account(&test_account).await;

    // 4. Convert to Record::Trade and push through the AnalyticRepository.
    let now = Utc::now();
    let records: Vec<Record> = engine_trades
        .iter()
        .map(|t| {
            Record::Trade(TradeDb {
                received_at: now,
                emitted_at: now,
                order_id: i64::try_from(t.buy_id).unwrap_or_default(),
                trade_id: i64::try_from(t.trade_id).unwrap_or_default(),
                account: test_account.clone(),
                base: market.base.as_str().into(),
                quote: market.quote.as_str().into(),
                side: "bid".into(),
                market_type: "spot".into(),
                price: t.price,
                size: t.quantity,
                fee: Decimal::ZERO,
                fee_symbol: market.quote.as_str().into(),
            })
        })
        .collect();

    let expected = records.len();

    let repo = db
        .analytic_repo()
        .expect("clickhouse is configured, analytic_repo must exist");
    repo.batch_insert(records).await.expect("batch_insert");

    // 5. Queue should have accepted the rows.
    let queued = db.duckdb.analytics_queue_size().await.unwrap();
    assert_eq!(
        queued as usize, expected,
        "DuckDB queue should hold {expected} rows pre-offload, got {queued}"
    );

    // 6. Wait for the background offloader to drain DuckDB.
    let drained = wait_until(Duration::from_secs(5), || async {
        db.duckdb
            .analytics_queue_size()
            .await
            .map(|n| n == 0)
            .unwrap_or(false)
    })
    .await;
    assert!(drained, "DuckDB analytic queue did not drain within 5s");

    // 7. Verify the rows landed in ClickHouse.
    let landed = wait_until(Duration::from_secs(5), || async {
        count_ch_trades(&test_account).await as usize == expected
    })
    .await;
    assert!(
        landed,
        "expected {expected} rows in ClickHouse for account {test_account}, got {}",
        count_ch_trades(&test_account).await
    );

    // Cleanup — leaves the schema but removes our rows.
    truncate_trades_for_account(&test_account).await;
    mock.stop().await;
    db.stop().await;
}

/// Smaller sanity test: the offload drains even without any mock-exchange involvement.
/// Useful when debugging just the DB pipeline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires ClickHouse on localhost:8123"]
async fn offload_drains_queue_without_exchange() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,rengine_db=debug")
        .try_init();

    assert!(
        ch_available().await,
        "ClickHouse must be reachable at {CH_URL}"
    );

    let test_account = unique_test_account("plain");

    let mut db = Db::new(DbConfig {
        duck_db_path: ":memory:".into(),
        clickhouse: Some(ch_config(Duration::from_millis(300))),
    })
    .await
    .expect("Db::new");

    // Migrations have run — safe to issue DELETEs now.
    truncate_trades_for_account(&test_account).await;

    let now = Utc::now();
    let records: Vec<Record> = (0..5)
        .map(|i| {
            Record::Trade(TradeDb {
                received_at: now,
                emitted_at: now,
                order_id: 1_000 + i,
                trade_id: 2_000 + i,
                account: test_account.clone(),
                base: "ETH".into(),
                quote: "USDC".into(),
                side: "ask".into(),
                market_type: "spot".into(),
                price: dec!(3000),
                size: dec!(0.5),
                fee: dec!(0.01),
                fee_symbol: "USDC".into(),
            })
        })
        .collect();

    db.analytic_repo()
        .expect("clickhouse configured")
        .batch_insert(records)
        .await
        .expect("batch_insert");

    let drained = wait_until(Duration::from_secs(5), || async {
        db.duckdb
            .analytics_queue_size()
            .await
            .map(|n| n == 0)
            .unwrap_or(false)
    })
    .await;
    assert!(drained, "queue did not drain");

    let landed = wait_until(Duration::from_secs(5), || async {
        count_ch_trades(&test_account).await == 5
    })
    .await;
    assert!(landed, "rows did not land in ClickHouse");

    truncate_trades_for_account(&test_account).await;
    db.stop().await;
}
