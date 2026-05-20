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

    // HIP-3 builder-deployed perp dexes (e.g. `xyz`) to fold into the
    // hyperliquid mapping at startup. Without this, instruments like
    // `xyz:BRENTOIL` cannot be resolved by the live source.
    let hip3_dexes: Vec<String> = env::var("MOCK_REPLICATE_HIP3_DEXES")
        .ok()
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    info!(
        http_port,
        ws_port,
        seed,
        ?replicate,
        ?replicate_markets,
        ?hip3_dexes,
        "starting mock exchange"
    );
    let sources =
        build_live_sources(replicate.as_deref(), replicate_markets.as_deref(), &hip3_dexes).await?;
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
async fn build_live_sources(
    replicate: Option<&str>,
    market_filter: Option<&[String]>,
    hip3_dexes: &[String],
) -> Result<Vec<Box<dyn LiveBookSource>>> {
    match replicate {
        None => Ok(Vec::new()),
        Some("hyperliquid") => Ok(vec![build_hyperliquid_source(market_filter, hip3_dexes).await?]),
        Some(other) => bail!("unsupported MOCK_REPLICATE_LIVE_EXCHANGE value: {other}"),
    }
}

/// Wire a [`HyperliquidLiveSource`] that mirrors hyperliquid's BTC and ETH
/// perp books onto the same `base/quote-marketType` markets the seed plants
/// locally. Spot pairs are skipped until their "@N" mapping is wired in.
/// `market_filter`, when provided, restricts the mirrored set to only those
/// markets (matched by `Display` form, e.g. `ETH/USDC-perp`).
async fn build_hyperliquid_source(
    market_filter: Option<&[String]>,
    hip3_dexes: &[String],
) -> Result<Box<dyn LiveBookSource>> {
    // `HyperLiquidPublic` still wants a rengine Action channel and a
    // market-data registry even though the live source only cares about
    // full depth — drain both so the underlying tasks stay alive.
    let (changes_tx, _changes_rx) = mpsc::channel(1024);
    let (md, _receivers) = MarketDataRegistry::new();

    // Core hyperliquid perps. HIP-3 builder-deployed markets are added below
    // once their dex meta has been discovered, because their instrument
    // names (`dex:COIN`) only become valid keys after that fold.
    let mut all_markets: Vec<(Instrument, Market)> = vec![
        (Instrument::from("BTC"), "BTC/USDC-perp".parse().unwrap()),
        (Instrument::from("ETH"), "ETH/USDC-perp".parse().unwrap()),
    ];

    let venue = Venue::from("hyperliquid");

    // Build a real mapping when any HIP-3 dex is configured so the live
    // source can resolve `dex:COIN` instruments. Otherwise the existing
    // default mapping is fine for core BTC/ETH.
    let mapping = if hip3_dexes.is_empty() {
        Mapping::default()
    } else {
        let (mapping_inner, _asset_index) =
            hyperliquid::discover_mapping(venue.clone(), hip3_dexes).await?;
        // Surface every discovered HIP-3 instrument so the operator can see
        // what's now mirrorable; pair each one with a `<base>/usdc-perp`
        // market so mock orders/books slot into the standard naming.
        if let Some(venue_instruments) = mapping_inner.instrument_mapping().get(&venue) {
            for (inst, details) in venue_instruments {
                let inst_str = inst.as_str();
                let is_hip3 = inst_str.contains(':');
                if !is_hip3 {
                    continue;
                }
                let market_type_str = match details.market_type {
                    rengine_types::MarketType::Spot => "spot",
                    rengine_types::MarketType::Perp => "perp",
                    // Prediction markets aren't mirrored through this mock path.
                    rengine_types::MarketType::Prediction => continue,
                };
                // The mock's existing markets (BTC, ETH) use uppercase USDC
                // in their Market::to_string form, and operators write
                // `MOCK_REPLICATE_MARKETS=brentoil/USDC-perp` to match. The
                // hyperliquid mapping stores quote lowercase ("usdc"), so
                // we uppercase the quote here to keep the filter match
                // consistent with the rest of the mock-exchange.
                let market_str = format!(
                    "{}/{}-{}",
                    details.base.as_str(),
                    details.quote.as_str().to_uppercase(),
                    market_type_str
                );
                match market_str.parse::<Market>() {
                    Ok(m) => all_markets.push((inst.clone(), m)),
                    Err(err) => warn!(
                        instrument = inst_str,
                        market_str = %market_str,
                        ?err,
                        "skipping HIP-3 instrument with unparsable market"
                    ),
                }
            }
        }
        Mapping::new(mapping_inner)
    };

    let markets = match market_filter {
        None => all_markets,
        Some(filter) => {
            // Compare case-insensitively so operators don't have to remember
            // whether the canonical form is `brentoil/USDC-perp` or
            // `BRENTOIL/usdc-perp`.
            let filter_lc: Vec<String> = filter.iter().map(|f| f.to_lowercase()).collect();
            let filtered: Vec<_> = all_markets
                .iter()
                .filter(|(_, m)| filter_lc.contains(&m.to_string().to_lowercase()))
                .cloned()
                .collect();
            if filtered.is_empty() {
                let known: Vec<String> =
                    all_markets.iter().map(|(_, m)| m.to_string()).collect();
                bail!(
                    "MOCK_REPLICATE_MARKETS={:?} matched no hyperliquid markets (known: {})",
                    filter,
                    known.join(", ")
                );
            }
            filtered
        }
    };

    Ok(Box::new(HyperliquidLiveSource::new(
        venue,
        markets,
        changes_tx,
        mapping,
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
