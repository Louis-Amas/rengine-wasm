//! Mirror a real Hyperliquid perp ETH book into the in-process mock
//! exchange via [`mock_exchange::live_replay`]. Opens a raw WebSocket
//! against `wss://api.hyperliquid.xyz/ws`, subscribes to
//! `l2Book(ETH)`, converts each frame into a [`LiveBookEvent::Snapshot`]
//! and shoves it through a [`LiveBookFeed`]. The mock book should then
//! track the exchange.
//!
//! `#[ignore]`d because it hits the live Hyperliquid API. Run with:
//!
//! ```sh
//! cargo test -p integration-tests --test live_hyperliquid_perp_replay \
//!     -- --ignored --nocapture
//! ```

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use integration_tests::init_tracing;
use mock_exchange::{
    live_replay::{LiveBookEvent, LiveBookFeed},
    types::{BookLevel, ExchangeConfig, Market},
    utils::get_available_port,
    MockExchange,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::{sync::mpsc, time::sleep};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{info, warn};

const HL_WS_URL: &str = "wss://api.hyperliquid.xyz/ws";
const HL_PERP_ETH: &str = "ETH";
const REPLAY_DEPTH: usize = 20;

#[derive(Deserialize, Debug)]
#[serde(tag = "channel", rename_all = "camelCase")]
enum HlPublicMessage {
    L2Book { data: HlL2BookData },
    #[serde(other)]
    Other,
}

#[derive(Deserialize, Debug)]
struct HlL2BookData {
    #[allow(dead_code)]
    coin: String,
    levels: Vec<Vec<HlBookLevel>>,
}

#[derive(Deserialize, Debug)]
struct HlBookLevel {
    px: Decimal,
    sz: Decimal,
}

impl From<&HlBookLevel> for BookLevel {
    fn from(l: &HlBookLevel) -> Self {
        Self {
            price: l.px,
            size: l.sz,
        }
    }
}

#[tokio::test]
#[ignore]
async fn live_hyperliquid_perp_eth_replays_into_mock() -> Result<()> {
    init_tracing();

    let market: Market = "ETH/USDC-perp".parse()?;
    let http_port = get_available_port();
    let ws_port = get_available_port();

    let (tx, rx) = mpsc::unbounded_channel::<LiveBookEvent>();
    let feed = LiveBookFeed::new(market.clone(), rx).with_max_depth(REPLAY_DEPTH);

    let mut mock = MockExchange::new_with_live_feeds(
        http_port,
        ws_port,
        Some(ExchangeConfig::default()),
        vec![feed],
    )
    .await?;

    let feeder = tokio::spawn(async move {
        if let Err(err) = stream_hyperliquid_l2(tx).await {
            warn!(?err, "hyperliquid feeder terminated");
        }
    });

    // Wait up to 20s for the first snapshot to land and populate the mock.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut top_bid = Decimal::ZERO;
    let mut top_ask = Decimal::ZERO;
    let mut sequence_number = 0;
    while Instant::now() < deadline {
        let exchange = mock.exchange.read().await;
        if let Some(book) =
            exchange
                .state
                .engine
                .get_book_data(&market, chrono::Utc::now(), REPLAY_DEPTH)
        {
            if !book.levels[0].is_empty() && !book.levels[1].is_empty() {
                top_bid = book.levels[0][0].price;
                top_ask = book.levels[1][0].price;
                sequence_number = book.sequence_number;
                break;
            }
        }
        drop(exchange);
        sleep(Duration::from_millis(200)).await;
    }

    assert!(
        top_bid > Decimal::ZERO,
        "never saw a populated top bid: bid={top_bid} ask={top_ask}"
    );
    assert!(
        top_ask > top_bid,
        "top ask {top_ask} must exceed top bid {top_bid}",
    );
    assert!(
        top_ask - top_bid < (top_ask * Decimal::new(5, 2)),
        "spread looks wrong: bid={top_bid} ask={top_ask}",
    );
    info!(%top_bid, %top_ask, sequence_number, "mock mirrored live Hyperliquid ETH perp book");

    // Watch for the book to advance — confirms we're not just seeing one
    // lucky snapshot.
    let advance_deadline = Instant::now() + Duration::from_secs(20);
    let mut advanced = false;
    while Instant::now() < advance_deadline {
        let exchange = mock.exchange.read().await;
        if let Some(book) =
            exchange
                .state
                .engine
                .get_book_data(&market, chrono::Utc::now(), REPLAY_DEPTH)
        {
            if book.sequence_number > sequence_number + 4 {
                advanced = true;
                info!(
                    new_seq = book.sequence_number,
                    "book sequence advanced past baseline"
                );
                break;
            }
        }
        drop(exchange);
        sleep(Duration::from_millis(250)).await;
    }
    assert!(
        advanced,
        "book never advanced after {}s of streaming",
        20
    );

    feeder.abort();
    mock.stop().await;
    Ok(())
}

/// Tiny self-contained Hyperliquid L2 book subscriber. Each frame becomes a
/// `LiveBookEvent::Snapshot`.
async fn stream_hyperliquid_l2(tx: mpsc::UnboundedSender<LiveBookEvent>) -> Result<()> {
    let (mut ws, _) = connect_async(HL_WS_URL)
        .await
        .with_context(|| format!("connect {HL_WS_URL}"))?;

    let subscribe = serde_json::json!({
        "method": "subscribe",
        "subscription": { "type": "l2Book", "coin": HL_PERP_ETH }
    })
    .to_string();
    ws.send(Message::Text(subscribe)).await?;

    while let Some(msg) = ws.next().await {
        let msg = msg.context("hyperliquid ws recv")?;
        let text = match msg {
            Message::Text(t) => t,
            Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
            Message::Close(_) => return Err(anyhow!("hyperliquid ws closed")),
        };

        let parsed: HlPublicMessage = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(err) => {
                warn!(?err, raw = %text, "failed to parse hyperliquid frame");
                continue;
            }
        };

        let HlPublicMessage::L2Book { data } = parsed else {
            continue;
        };

        if data.levels.len() < 2 {
            continue;
        }
        let bids = data.levels[0]
            .iter()
            .take(REPLAY_DEPTH)
            .map(BookLevel::from)
            .collect();
        let asks = data.levels[1]
            .iter()
            .take(REPLAY_DEPTH)
            .map(BookLevel::from)
            .collect();

        if tx
            .send(LiveBookEvent::Snapshot { bids, asks })
            .is_err()
        {
            return Ok(());
        }
    }

    Ok(())
}
