//! Boot the engine against live Hyperliquid + Binance Spot + Binance Perp
//! and verify that the new L2 orderbook pipeline populates
//! `state.orderbooks` for each market under the standard
//! `venue|instrument` key.
//!
//! Always `#[ignore]`d because it hits the live venues. Run with:
//!
//! ```sh
//! cargo test -p integration-tests --test live_l2_orderbook -- --ignored --nocapture
//! ```
//!
//! Markets exercised (matching the user's spec):
//!   * hyperliquid | ueth/usdc-spot   (`@151` UETH/USDC spot)
//!   * hyperliquid | eth/usd-perp     (`ETH` perp)
//!   * binance-spot | eth/usdt-spot   (`ETHUSDT` spot)
//!   * binance-perp | eth/usdt-perp   (`ETHUSDT` perp)

use anyhow::Result;
use integration_tests::init_tracing;
use rengine_config::Config;
use rengine_core::Engine;
use rengine_types::{Instrument, Side, Venue, VenueBookKey};
use rust_decimal::Decimal;
use std::time::{Duration, Instant};
use tokio::{
    sync::{broadcast, oneshot},
    time::sleep,
};
use tracing::info;

const CONFIG_TOML: &str = r#"
[db]
duckDbPath = ":memory:"

[readers.hyperliquid]
type = "hyperliquid"

[readers.hyperliquid.public_exchange_polling_config]
fetch_book_interval = "2s"

[[readers.hyperliquid.markets]]
symbol = "ueth/usdc"
market_type = "spot"

[[readers.hyperliquid.markets]]
symbol = "eth"
market_type = "perp"

[readers.binance-spot]
type = "binance-spot"
markets = ["ETHUSDT"]

[readers.binance-perp]
type = "binance-perp"
markets = ["ETHUSDT"]
"#;

fn key(venue: &str, instrument: &str) -> VenueBookKey {
    VenueBookKey {
        venue: Venue::from(venue),
        instrument: Instrument::from(instrument),
    }
}

/// Poll `state.orderbooks` until `key` has a populated book or we time out.
async fn wait_for_book(
    state: &parking_lot::RwLock<rengine_types::State>,
    key: &VenueBookKey,
    timeout: Duration,
) -> Option<rengine_types::OrderBook> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(book) = state.read().orderbooks.get(key).cloned() {
            if !book.bids.is_empty() && !book.asks.is_empty() {
                return Some(book);
            }
        }
        sleep(Duration::from_millis(250)).await;
    }
    None
}

#[tokio::test]
#[ignore]
async fn live_l2_orderbook_three_venues() -> Result<()> {
    init_tracing();

    let mut config: Config = toml::from_str(CONFIG_TOML)?;
    config.resolve_mappings().await;

    let (events_tx, _) = broadcast::channel(16);
    let (mut engine, _external_requests_tx) = Engine::new(config, events_tx).await?;
    let state = engine.state();

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let crank = tokio::spawn(async move { engine.crank(shutdown_rx).await });

    let markets = [
        key("hyperliquid", "ueth/usdc-spot"),
        key("hyperliquid", "eth/usd-perp"),
        key("binance-spot", "eth/usdt-spot"),
        key("binance-perp", "eth/usdt-perp"),
    ];

    let mut failed: Vec<String> = Vec::new();
    for k in &markets {
        // Binance needs REST snapshot + diff alignment — give it up to 30s.
        match wait_for_book(&state, k, Duration::from_secs(30)).await {
            Some(book) => {
                info!(%k, bids = book.bids.len(), asks = book.asks.len(), seq = book.sequence, "orderbook populated");
                let top_bid = &book.bids[0];
                let top_ask = &book.asks[0];
                assert!(
                    top_bid.price > Decimal::ZERO,
                    "top bid must be positive for {k}: {book:?}"
                );
                assert!(
                    top_ask.price > top_bid.price,
                    "ask ({}) must exceed bid ({}) for {k}",
                    top_ask.price,
                    top_bid.price
                );
                // Induced price for a trivial size should land between top bid and top ask.
                let buy = book
                    .induced_price(Side::Bid, top_ask.size.min(Decimal::from(1)))
                    .expect("induced buy available");
                assert!(buy >= top_ask.price, "induced buy under top ask for {k}");
            }
            None => failed.push(k.to_string()),
        }
    }

    let _ = shutdown_tx.send(());
    let _ = crank.await;

    if !failed.is_empty() {
        anyhow::bail!("no orderbook populated for: {failed:?}");
    }
    Ok(())
}
