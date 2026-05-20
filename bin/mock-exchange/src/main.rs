//! Standalone launcher for the mock exchange.
//!
//! Reads `MOCK_HTTP_PORT` / `MOCK_WS_PORT` / `MOCK_PERSIST_PATH` from the
//! environment and boots a long-lived mock exchange that speaks the same HTTP
//! and WebSocket protocol the integration tests hit in-process.
//!
//! When `MOCK_SEED` is unset or `true`, the default account is pre-funded and
//! a handful of resting limit orders are planted on both sides of
//! `BTC/USDC-perp`, `ETH/USDC-perp`, and `BTC/USDC-spot` so the UI and any
//! connected rengine shows meaningful state without any manual bootstrap.
//!
//! Run with:
//!
//! ```sh
//! cargo run -p mock-exchange-bin
//! ```

use anyhow::{bail, Result};
use mock_exchange::{
    exchange::Exchange,
    live_replay::LiveBookSource,
    types::{ExchangeConfig, Market, MarketType, OrderType, PlaceOrder, Side, TimeInForce},
    MockExchange, DEFAULT_ACCOUNT,
};
use mock_exchange_adapter::HyperliquidLiveSource;
use rengine_non_wasm_types::MarketDataRegistry;
use rengine_types::{Instrument, Mapping, Venue};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::env;
use tokio::{
    signal,
    sync::{mpsc, RwLock},
};
use tracing::{info, warn};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,mock_exchange=debug".into()),
        )
        .init();

    let http_port: u16 = env::var("MOCK_HTTP_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(9000);
    let ws_port: u16 = env::var("MOCK_WS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(9001);
    let seed = env::var("MOCK_SEED")
        .map(|v| !matches!(v.as_str(), "0" | "false" | "FALSE"))
        .unwrap_or(true);

    let config = env::var("MOCK_PERSIST_PATH")
        .ok()
        .map(|path| ExchangeConfig {
            persistence_path: Some(path),
            ..Default::default()
        });

    let replicate = env::var("MOCK_REPLICATE_LIVE_EXCHANGE")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty());

    // Optional comma-separated filter of markets to mirror, e.g.
    // `MOCK_REPLICATE_MARKETS=ETH/USDC-perp`. When unset, every market the
    // adapter knows how to map is mirrored.
    let replicate_markets = env::var("MOCK_REPLICATE_MARKETS")
        .ok()
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());

    info!(
        http_port,
        ws_port,
        seed,
        ?replicate,
        ?replicate_markets,
        "starting mock exchange"
    );
    let sources = build_live_sources(replicate.as_deref(), replicate_markets.as_deref())?;
    let mut mock = if sources.is_empty() {
        MockExchange::new(http_port, ws_port, config).await?
    } else {
        MockExchange::new_with_sources(http_port, ws_port, config, sources).await?
    };

    if seed {
        seed_default_state(&mock.exchange).await;
    }

    signal::ctrl_c().await?;
    info!("ctrl-c received, shutting down");
    mock.stop().await;
    Ok(())
}

/// Construct the live-book sources implied by `MOCK_REPLICATE_LIVE_EXCHANGE`.
/// Returns an empty vec when nothing is requested so the caller can take the
/// plain `MockExchange::new` path. Unknown venues are a hard error — silently
/// ignoring them would leave an operator with a mock that doesn't mirror what
/// they asked for.
fn build_live_sources(
    replicate: Option<&str>,
    market_filter: Option<&[String]>,
) -> Result<Vec<Box<dyn LiveBookSource>>> {
    match replicate {
        None => Ok(Vec::new()),
        Some("hyperliquid") => Ok(vec![build_hyperliquid_source(market_filter)?]),
        Some(other) => bail!("unsupported MOCK_REPLICATE_LIVE_EXCHANGE value: {other}"),
    }
}

/// Wire a [`HyperliquidLiveSource`] that mirrors hyperliquid's BTC and ETH
/// perp books onto the same `base/quote-marketType` markets the seed plants
/// locally. Spot pairs are skipped until their "@N" mapping is wired in.
/// `market_filter`, when provided, restricts the mirrored set to only those
/// markets (matched by `Display` form, e.g. `ETH/USDC-perp`).
fn build_hyperliquid_source(market_filter: Option<&[String]>) -> Result<Box<dyn LiveBookSource>> {
    // `HyperLiquidPublic` still wants a rengine Action channel and a
    // market-data registry even though the live source only cares about
    // full depth — drain both so the underlying tasks stay alive.
    let (changes_tx, _changes_rx) = mpsc::channel(1024);
    let (md, _receivers) = MarketDataRegistry::new();

    let all_markets: Vec<(Instrument, Market)> = vec![
        (Instrument::from("BTC"), "BTC/USDC-perp".parse().unwrap()),
        (Instrument::from("ETH"), "ETH/USDC-perp".parse().unwrap()),
        (
            Instrument::from("brentoil"),
            "brentoil/USDC-perp".parse().unwrap(),
        ),
    ];

    let markets = match market_filter {
        None => all_markets,
        Some(filter) => {
            let filtered: Vec<_> = all_markets
                .into_iter()
                .filter(|(_, m)| filter.iter().any(|f| f == &m.to_string()))
                .collect();
            if filtered.is_empty() {
                bail!(
                    "MOCK_REPLICATE_MARKETS={:?} matched no hyperliquid markets (known: BTC/USDC-perp, ETH/USDC-perp, brentoil/USDC-perp)",
                    filter
                );
            }
            filtered
        }
    };

    Ok(Box::new(HyperliquidLiveSource::new(
        Venue::from("hyperliquid"),
        markets,
        changes_tx,
        Mapping::default(),
        md,
    )))
}

/// Trader account pre-funded with spot-side assets (quote + bases). Used by
/// `config/mock.toml`'s `mock-exchange|spot|demo_spot` subscription.
const DEMO_SPOT_ACCOUNT: &str = "demo_spot";
/// Trader account pre-funded with quote only — perps collateralize in USDC,
/// holding base is not meaningful. Used by `mock-exchange|perp|demo_perp`.
const DEMO_PERP_ACCOUNT: &str = "demo_perp";

async fn seed_default_state(exchange: &RwLock<Exchange>) {
    info!("seeding liquidity + demo accounts with balances and resting orders");

    let markets: &[(MarketType, &str, &str, Decimal, Decimal)] = &[
        (MarketType::Perp, "BTC", "USDC", dec!(65_000), dec!(0.01)),
        (MarketType::Perp, "ETH", "USDC", dec!(3_500), dec!(0.1)),
        (MarketType::Spot, "BTC", "USDC", dec!(65_000), dec!(0.01)),
    ];

    let mut ex = exchange.write().await;

    // Liquidity maker. Balance events for this account are filtered server-
    // side so rengine subscribers don't see its fills pollute their balance
    // stream — it exists only to back the resting book depth below.
    for (currency, amount) in &[
        ("USDC", dec!(1_000_000)),
        ("BTC", dec!(50)),
        ("ETH", dec!(500)),
    ] {
        ex.set_balance(
            DEFAULT_ACCOUNT.to_string(),
            (*currency).to_string(),
            *amount,
        );
    }

    // Spot trader: quote + bases of the seeded spot markets.
    for (currency, amount) in &[
        ("USDC", dec!(1_000_000)),
        ("BTC", dec!(10)),
        ("ETH", dec!(100)),
    ] {
        ex.set_balance(
            DEMO_SPOT_ACCOUNT.to_string(),
            (*currency).to_string(),
            *amount,
        );
    }

    // Perp trader: USDC collateral only.
    ex.set_balance(
        DEMO_PERP_ACCOUNT.to_string(),
        "USDC".to_string(),
        dec!(1_000_000),
    );

    for (market_type, base, quote, mid, size) in markets {
        let market = Market {
            base: (*base).to_string(),
            quote: (*quote).to_string(),
            market_type: *market_type,
        };
        // Plant two levels each side so the book has visible depth.
        let levels: &[(Side, Decimal, Decimal)] = &[
            (Side::Buy, mid - dec!(5), *size),
            (Side::Buy, mid - dec!(15), *size * dec!(2)),
            (Side::Sell, mid + dec!(5), *size),
            (Side::Sell, mid + dec!(15), *size * dec!(2)),
        ];
        for (side, price, qty) in levels {
            let order = PlaceOrder {
                account: DEFAULT_ACCOUNT.to_string(),
                side: *side,
                order_type: OrderType::Limit {
                    price: *price,
                    tif: TimeInForce::Gtc,
                },
                quantity: *qty,
                cloid: None,
            };
            if let Err(err) = ex.execute_order(&market, order) {
                warn!(?err, ?market, ?side, ?price, "seed order failed");
            }
        }
    }
}
