//! Offline public-boundary coverage: real HTTP/WS servers, synthetic sources.
use anyhow::{bail, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use mock_exchange::{
    client::ExchangeClient,
    live_replay::{LiveBookEvent, LiveBookFeed, LiveBookSource, LiveSourceConnection},
    parse_replicated_markets,
    types::{BookLevel, ExchangeConfig, Market, OrderType, PlaceOrder, Side},
    utils::get_available_port,
    MockExchange,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const WAIT: Duration = Duration::from_secs(3);

struct SyntheticSource {
    feeds: Vec<LiveBookFeed>,
    lifetime: oneshot::Sender<()>,
}

#[async_trait]
impl LiveBookSource for SyntheticSource {
    async fn connect(self: Box<Self>) -> Result<LiveSourceConnection> {
        let Self { feeds, lifetime } = *self;
        let handle = tokio::spawn(async move {
            let _lifetime = lifetime;
            std::future::pending::<()>().await;
            Ok(())
        });
        Ok(LiveSourceConnection::new(feeds, vec![handle]))
    }
}

struct FailingSource;
#[async_trait]
impl LiveBookSource for FailingSource {
    async fn connect(self: Box<Self>) -> Result<LiveSourceConnection> {
        bail!("synthetic connection failure")
    }
}

struct PendingSource;
#[async_trait]
impl LiveBookSource for PendingSource {
    async fn connect(self: Box<Self>) -> Result<LiveSourceConnection> {
        std::future::pending().await
    }
}

fn feed(name: &str) -> (mpsc::UnboundedSender<LiveBookEvent>, LiveBookFeed) {
    let (tx, rx) = mpsc::unbounded_channel();
    (tx, LiveBookFeed::new(name.parse().unwrap(), rx))
}

fn source(feeds: Vec<LiveBookFeed>) -> (Box<dyn LiveBookSource>, oneshot::Receiver<()>) {
    let (lifetime, closed) = oneshot::channel();
    (Box::new(SyntheticSource { feeds, lifetime }), closed)
}

fn snapshot(tx: &mpsc::UnboundedSender<LiveBookEvent>, bid: Decimal) {
    tx.send(LiveBookEvent::Snapshot {
        bids: vec![BookLevel {
            price: bid,
            size: dec!(10),
        }],
        asks: vec![BookLevel {
            price: bid + dec!(2),
            size: dec!(10),
        }],
    })
    .unwrap();
}

async fn wait_book(client: &ExchangeClient, market: &Market, price: Decimal) -> Result<()> {
    timeout(WAIT, async {
        loop {
            if let Ok(book) = client.get_orderbook(market).await {
                if book.levels[0]
                    .first()
                    .is_some_and(|level| level.price == price)
                {
                    break;
                }
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn hot_add_preserves_feed_account_private_ws_http_and_persistence() -> Result<()> {
    let http = get_available_port();
    let ws_port = get_available_port();
    let path =
        std::env::temp_dir().join(format!("mock-hot-add-{}-{http}.json", std::process::id()));
    let btc: Market = "btc/usdc-perp".parse()?;
    let sol: Market = "sol/usdc-perp".parse()?;
    let (btc_tx, btc_feed) = feed(&btc.to_string());
    let (btc_source, mut btc_closed) = source(vec![btc_feed]);
    let mut mock = MockExchange::new_with_sources(
        http,
        ws_port,
        Some(ExchangeConfig {
            persistence_path: Some(path.to_string_lossy().into_owned()),
            ..Default::default()
        }),
        vec![btc_source],
    )
    .await?;
    let client = ExchangeClient::new(format!("http://127.0.0.1:{http}"));
    snapshot(&btc_tx, dec!(100));
    wait_book(&client, &btc, dec!(100)).await?;
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{ws_port}")).await?;
    client.set_balance("usdc", "trader", dec!(10000)).await?;
    client
        .place_order(
            btc.clone(),
            PlaceOrder {
                account: "trader".into(),
                side: Side::Buy,
                order_type: OrderType::Market,
                quantity: dec!(1),
                cloid: None,
            },
        )
        .await?;
    let before = {
        let ex = mock.exchange.read().await;
        let account = &ex.state.accounts["trader"];
        assert_eq!(account.positions[&btc].size, dec!(1));
        serde_json::to_value(account)?
    };
    ws.send(Message::Text(
        serde_json::json!({
            "method": "subscribe", "subscription": {"type": "balances", "accountId": "trader"}
        })
        .to_string(),
    ))
    .await?;
    let initial = timeout(WAIT, ws.next()).await?.unwrap()?;
    assert!(initial.is_text());

    let (sol_tx, sol_feed) = feed(&sol.to_string());
    let (sol_source, mut sol_closed) = source(vec![sol_feed]);
    mock.add_sources(vec![sol_source]).await?;
    // Registration is observable even before the new feed's first snapshot.
    assert!(client.list_markets().await?.contains(&sol));
    snapshot(&sol_tx, dec!(50));
    snapshot(&btc_tx, dec!(101));
    wait_book(&client, &sol, dec!(50)).await?;
    wait_book(&client, &btc, dec!(101)).await?;
    assert_eq!(
        serde_json::to_value(&mock.exchange.read().await.state.accounts["trader"])?,
        before
    );
    assert!(matches!(
        btc_closed.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        sol_closed.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    // A pre-existing private subscription still delivers without reconnecting.
    client.set_balance("usdc", "trader", dec!(12345)).await?;
    timeout(WAIT, async {
        loop {
            // Earlier fills can still be queued in the exchange's latency
            // channel when we subscribe. Require the new balance, not merely
            // the next queued event, on the same uninterrupted connection.
            let event = ws.next().await.unwrap()?.into_text()?;
            let update: mock_exchange::ws::AccountMessage<Vec<mock_exchange::types::Balance>> =
                serde_json::from_str(&event)?;
            assert_eq!(update.account, "trader");
            if update
                .message
                .iter()
                .any(|balance| balance.currency == "usdc" && balance.total == dec!(12345))
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    mock.stop().await;
    assert!(timeout(WAIT, btc_closed).await?.is_err());
    assert!(timeout(WAIT, sol_closed).await?.is_err());
    assert!(btc_tx.is_closed() && sol_tx.is_closed());
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    std::fs::remove_file(&path)?;
    assert_eq!(
        saved["accounts"]["trader"]["positions"],
        before["positions"]
    );
    assert_eq!(saved["accounts"]["trader"]["balances"]["usdc"], "12345");
    Ok(())
}

#[tokio::test]
async fn rejected_batches_never_register_partial_feeds_and_clean_source_tasks() -> Result<()> {
    let http = get_available_port();
    let (btc_tx, btc_feed) = feed("btc/usdc-perp");
    let mut mock =
        MockExchange::new_with_live_feeds(http, get_available_port(), None, vec![btc_feed]).await?;
    let client = ExchangeClient::new(format!("http://127.0.0.1:{http}"));
    snapshot(&btc_tx, dec!(100));
    let btc = "btc/usdc-perp".parse()?;
    wait_book(&client, &btc, dec!(100)).await?;
    let original = client.list_markets().await?;

    // New feed followed by an existing market: reject everything, not just BTC.
    let (new_tx, new_feed) = feed("sol/usdc-perp");
    let (_, duplicate) = feed("btc/usdc-perp");
    let (batch, closed) = source(vec![new_feed, duplicate]);
    assert!(mock.add_sources(vec![batch]).await.is_err());
    assert!(timeout(WAIT, closed).await?.is_err());
    assert!(new_tx.is_closed());
    assert_eq!(client.list_markets().await?, original);

    // A later connection failure cleans an earlier successfully connected source.
    let (_, new_feed) = feed("sol/usdc-perp");
    let (batch, closed) = source(vec![new_feed]);
    assert!(mock
        .add_sources(vec![batch, Box::new(FailingSource)])
        .await
        .is_err());
    assert!(timeout(WAIT, closed).await?.is_err());
    assert_eq!(client.list_markets().await?, original);

    // Cancellation while a subsequent source connects has identical cleanup.
    let (_, new_feed) = feed("sol/usdc-perp");
    let (batch, closed) = source(vec![new_feed]);
    assert!(timeout(
        Duration::from_millis(20),
        mock.add_sources(vec![batch, Box::new(PendingSource)])
    )
    .await
    .is_err());
    assert!(timeout(WAIT, closed).await?.is_err());
    assert_eq!(client.list_markets().await?, original);

    let (_, a) = feed("sol/usdc-perp");
    let (_, b) = feed("sol/usdc-perp");
    assert!(mock.add_live_feeds(vec![a, b]).await.is_err());
    assert!(mock.add_live_feeds(vec![]).await.is_err());
    assert!(mock.add_sources(vec![]).await.is_err());
    assert_eq!(mock.live_markets().len(), 1);
    assert_eq!(client.list_markets().await?, original);
    snapshot(&btc_tx, dec!(103));
    wait_book(&client, &btc, dec!(103)).await?;
    mock.stop().await;
    let (_, a) = feed("sol/usdc-perp");
    assert!(mock.add_live_feeds(vec![a]).await.is_err());
    Ok(())
}

#[tokio::test]
async fn failed_boot_cleans_connected_source_tasks() -> Result<()> {
    let (_, new_feed) = feed("sol/usdc-perp");
    let (batch, closed) = source(vec![new_feed]);
    assert!(
        MockExchange::new_with_sources(0, 0, None, vec![batch, Box::new(FailingSource)])
            .await
            .is_err()
    );
    assert!(timeout(WAIT, closed).await?.is_err());

    let (_, new_feed) = feed("sol/usdc-perp");
    let (batch, closed) = source(vec![new_feed]);
    let mut config = ExchangeConfig::default();
    config.fees.maker = dec!(-1);
    assert!(
        MockExchange::new_with_sources(0, 0, Some(config), vec![batch])
            .await
            .is_err()
    );
    assert!(timeout(WAIT, closed).await?.is_err());
    Ok(())
}

#[test]
fn manifest_requires_nonempty_unique_canonical_strings() {
    assert_eq!(
        parse_replicated_markets(r#"["btc/usdc-perp","sol/usdc-perp"]"#).unwrap(),
        vec!["btc/usdc-perp", "sol/usdc-perp"]
    );
    for invalid in [
        "",
        "[",
        "{}",
        "null",
        "[]",
        "[1]",
        r#"["btc"]"#,
        r#"["BTC/USDC-perp"]"#,
        r#"[" btc/usdc-perp"]"#,
        r#"["/usdc-perp"]"#,
        r#"["btc/-perp"]"#,
        r#"["btc/usdc/extra-perp"]"#,
        r#"["btc/usdc-perp","btc/usdc-perp"]"#,
    ] {
        assert!(
            parse_replicated_markets(invalid).is_err(),
            "accepted {invalid}"
        );
    }
}
