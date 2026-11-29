//! Standalone launcher for the mock exchange.
//!
//! Reads `MOCK_HTTP_PORT` / `MOCK_WS_PORT` / `MOCK_PERSIST_PATH` from the
//! environment and boots a long-lived mock exchange that speaks the same HTTP
//! and WebSocket protocol the integration tests hit in-process.
//!
//! When `MOCK_SEED` is unset or `true`, the default account is pre-funded and
//! a handful of resting limit orders are planted on both sides of
//! `btc/usdc-perp`, `eth/usdc-perp`, and `btc/usdc-spot` so the UI and any
//! connected rengine shows meaningful state without any manual bootstrap.
//!
//! Run with:
//!
//! ```sh
//! cargo run -p mock-exchange-bin
//! ```

use anyhow::{bail, ensure, Context, Result};
use mock_exchange::{
    exchange::Exchange,
    live_replay::LiveBookSource,
    parse_replicated_markets,
    synthetic::{build_synthetic_feeds, SyntheticMarketConfig},
    types::{
        ExchangeConfig, FeeSchedule, Market, MarketType, OrderType, PlaceOrder, Side, TimeInForce,
    },
    MockExchange, DEFAULT_ACCOUNT,
};
use mock_exchange_adapter::HyperliquidLiveSource;
use rengine_non_wasm_types::MarketDataRegistry;
use rengine_types::{Instrument, Mapping, Venue};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::{collections::HashSet, env, time::Duration};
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
    let persist_path = env::var("MOCK_PERSIST_PATH").ok();
    let synthetic_seed: Option<u64> = env::var("MOCK_SYNTHETIC_SEED")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().parse::<u64>())
        .transpose()
        .context("invalid MOCK_SYNTHETIC_SEED")?;
    let synthetic_tick_ms: u64 = env::var("MOCK_SYNTHETIC_TICK_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(250);

    let fee = |name: &str| -> Result<Decimal> {
        let value = env::var(name)
            .unwrap_or_else(|_| "0".into())
            .parse::<Decimal>()?;
        ensure!(
            value >= Decimal::ZERO && value <= Decimal::new(1, 2),
            "{name} must be a fraction between zero and 0.01"
        );
        Ok(value)
    };
    let config = Some(ExchangeConfig {
        persistence_path: persist_path.clone(),
        fees: FeeSchedule {
            maker: fee("MOCK_MAKER_FEE")?,
            taker: fee("MOCK_TAKER_FEE")?,
        },
        ..Default::default()
    });

    let replicate = env::var("MOCK_REPLICATE_LIVE_EXCHANGE")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty());

    let default_seed = replicate.is_none()
        && synthetic_seed.is_none()
        && !persist_path
            .as_deref()
            .is_some_and(|p| std::path::Path::new(p).exists());
    let seed = env::var("MOCK_SEED")
        .map(|v| !matches!(v.as_str(), "0" | "false" | "FALSE"))
        .unwrap_or(default_seed);

    // The file, when configured, is the authoritative complete desired set
    // (overrides MOCK_REPLICATE_MARKETS). It must exist and validate at boot.
    // Replace it atomically with a JSON array of lowercase canonical names,
    // e.g. ["eth/usdc-perp", "sol/usdc-perp"]. Updates may only add markets.
    let replicate_markets_file = env::var("MOCK_REPLICATE_MARKETS_FILE").ok();
    if replicate_markets_file.is_some() {
        ensure!(
            replicate.as_deref() == Some("hyperliquid"),
            "MOCK_REPLICATE_MARKETS_FILE requires MOCK_REPLICATE_LIVE_EXCHANGE=hyperliquid"
        );
    }
    // Without a file, retain the startup-only comma-separated filter and the
    // default BTC/ETH/SOL + configured HIP-3 set when no filter is supplied.
    let mut replicate_markets = env::var("MOCK_REPLICATE_MARKETS")
        .ok()
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());
    if let Some(path) = &replicate_markets_file {
        replicate_markets = Some(read_market_file(path).await?);
    }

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
        ?synthetic_seed,
        ?replicate,
        ?replicate_markets,
        ?replicate_markets_file,
        ?hip3_dexes,
        "starting mock exchange"
    );
    let mut synthetic_driver = None;
    let mut mock = if let Some(syn_seed) = synthetic_seed {
        let (feeds, driver) = build_synthetic_feeds(
            syn_seed,
            SyntheticMarketConfig::default_perps(),
            Duration::from_millis(synthetic_tick_ms.max(10)),
        );
        synthetic_driver = Some(driver);
        MockExchange::new_with_live_feeds(http_port, ws_port, config, feeds).await?
    } else {
        let sources = build_live_sources(
            replicate.as_deref(),
            replicate_markets.as_deref(),
            &hip3_dexes,
        )
        .await?;
        if sources.is_empty() {
            MockExchange::new(http_port, ws_port, config).await?
        } else {
            MockExchange::new_with_sources(http_port, ws_port, config, sources).await?
        }
    };

    if seed {
        seed_default_state(&mock.exchange).await;
    }

    let persist_handle = persist_path.map(|path| {
        let exchange = mock.exchange.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(30));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let guard = exchange.read().await;
                if let Err(err) = guard.save_to_file(&path) {
                    warn!(?err, path, "periodic mock exchange save failed");
                }
            }
        })
    });

    let shutdown = if let Some(path) = &replicate_markets_file {
        tokio::select! {
            result = wait_shutdown_signal() => result,
            () = watch_market_file(&mut mock, path, &hip3_dexes) => unreachable!(),
        }
    } else {
        wait_shutdown_signal().await
    };
    info!("shutdown signal received, stopping mock exchange");
    if let Some(handle) = persist_handle {
        handle.abort();
    }
    if let Some(handle) = synthetic_driver {
        handle.abort();
    }
    mock.stop().await;
    shutdown?;
    Ok(())
}

async fn wait_shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            res = signal::ctrl_c() => res,
            _ = sigterm.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        signal::ctrl_c().await
    }
}

async fn read_market_file(path: &str) -> Result<Vec<String>> {
    let owned_path = path.to_owned();
    let json = tokio::task::spawn_blocking(move || std::fs::read_to_string(owned_path))
        .await?
        .with_context(|| format!("reading MOCK_REPLICATE_MARKETS_FILE={path}"))?;
    parse_replicated_markets(&json)
        .with_context(|| format!("invalid MOCK_REPLICATE_MARKETS_FILE={path}"))
}

fn market_additions(current: &HashSet<Market>, requested: &[String]) -> Result<Vec<String>> {
    for market in current {
        ensure!(
            requested.contains(&market.to_string()),
            "cannot remove replicated market {market}: existing exposure must remain priced"
        );
    }
    Ok(requested
        .iter()
        .filter(|name| !current.iter().any(|market| market.to_string() == **name))
        .cloned()
        .collect())
}

async fn reload_market_file(
    mock: &mut MockExchange,
    path: &str,
    hip3_dexes: &[String],
) -> Result<()> {
    let requested = read_market_file(path).await?;
    let additions = market_additions(mock.live_markets(), &requested)?;
    if additions.is_empty() {
        return Ok(());
    }
    // Discovery validates the ENTIRE addition set before any source connects.
    // Existing feeds keep their original tasks and are never reconnected.
    let sources = build_live_sources(Some("hyperliquid"), Some(&additions), hip3_dexes).await?;
    mock.add_sources(sources).await?;
    info!(
        ?additions,
        "added replicated markets without restarting existing feeds"
    );
    Ok(())
}

async fn watch_market_file(mock: &mut MockExchange, path: &str, hip3_dexes: &[String]) {
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        match tokio::time::timeout(
            Duration::from_secs(30),
            reload_market_file(mock, path, hip3_dexes),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!(
                path,
                ?err,
                "replication update rejected; existing feeds unchanged"
            ),
            Err(_) => warn!(
                path,
                "replication update timed out; existing feeds unchanged"
            ),
        }
    }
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
        Some("hyperliquid") => Ok(vec![
            build_hyperliquid_source(market_filter, hip3_dexes).await?,
        ]),
        Some(other) => bail!("unsupported MOCK_REPLICATE_LIVE_EXCHANGE value: {other}"),
    }
}

/// Discover supported perps before constructing any source. Explicit filters
/// may select any discovered perp; without one preserve BTC/ETH/SOL + HIP-3.
/// Spot is intentionally not supported by this launcher path.
async fn build_hyperliquid_source(
    market_filter: Option<&[String]>,
    hip3_dexes: &[String],
) -> Result<Box<dyn LiveBookSource>> {
    // `HyperLiquidPublic` still wants a rengine Action channel and a
    // market-data registry even though the live source only cares about
    // full depth — drain both so the underlying tasks stay alive.
    let (changes_tx, _changes_rx) = mpsc::unbounded_channel();
    let (md, _receivers) = MarketDataRegistry::new();

    let venue = Venue::from("hyperliquid");
    let (mapping_inner, _asset_index) =
        hyperliquid::discover_mapping(venue.clone(), hip3_dexes).await?;
    let mut all_markets: Vec<(Instrument, Market)> = Vec::new();
    if let Some(instruments) = mapping_inner.instrument_mapping().get(&venue) {
        for (instrument, details) in instruments {
            if details.market_type != rengine_types::MarketType::Perp {
                continue;
            }
            let market =
                format!("{}/{}-perp", details.base.as_str(), details.quote.as_str()).parse()?;
            all_markets.push((instrument.clone(), market));
        }
    }
    let defaults: Vec<String> = all_markets
        .iter()
        .filter(|(inst, _)| {
            matches!(inst.as_str(), "BTC" | "ETH" | "SOL") || inst.as_str().contains(':')
        })
        .map(|(_, market)| market.to_string())
        .collect();
    let markets = select_markets(&all_markets, market_filter.unwrap_or(&defaults))?;
    let mapping = Mapping::new(mapping_inner);

    Ok(Box::new(HyperliquidLiveSource::new(
        venue, markets, changes_tx, mapping, md,
    )))
}

fn select_markets(
    all: &[(Instrument, Market)],
    filter: &[String],
) -> Result<Vec<(Instrument, Market)>> {
    ensure!(
        !filter.is_empty(),
        "replicated market set must not be empty"
    );
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    for name in filter {
        // Retain legacy env-filter case insensitivity; JSON files are stricter.
        let name = name.to_lowercase();
        ensure!(
            seen.insert(name.clone()),
            "duplicate replicated market: {name}"
        );
        let matches: Vec<_> = all
            .iter()
            .filter(|(_, market)| market.to_string() == name)
            .collect();
        ensure!(
            matches.len() == 1,
            "replicated market {name} must match exactly one discovered perp (matched {})",
            matches.len()
        );
        selected.push(matches[0].clone());
    }
    Ok(selected)
}

/// Trader account pre-funded with spot-side assets (quote + bases). Used by
/// `config/mock.toml`'s `mock-exchange|spot|demo_spot` subscription.
const DEMO_SPOT_ACCOUNT: &str = "demo_spot";
/// Trader account pre-funded with quote only — perps collateralize in usdc,
/// holding base is not meaningful. Used by `mock-exchange|perp|demo_perp`.
const DEMO_PERP_ACCOUNT: &str = "demo_perp";

async fn seed_default_state(exchange: &RwLock<Exchange>) {
    info!("seeding liquidity + demo accounts with balances and resting orders");

    let markets: &[(MarketType, &str, &str, Decimal, Decimal)] = &[
        (MarketType::Perp, "btc", "usdc", dec!(65_000), dec!(0.01)),
        (MarketType::Perp, "eth", "usdc", dec!(3_500), dec!(0.1)),
        (MarketType::Spot, "btc", "usdc", dec!(65_000), dec!(0.01)),
    ];

    let mut ex = exchange.write().await;

    // Liquidity maker. Balance events for this account are filtered server-
    // side so rengine subscribers don't see its fills pollute their balance
    // stream — it exists only to back the resting book depth below.
    for (currency, amount) in &[
        ("usdc", dec!(1_000_000)),
        ("btc", dec!(50)),
        ("eth", dec!(500)),
    ] {
        ex.set_balance(
            DEFAULT_ACCOUNT.to_string(),
            (*currency).to_string(),
            *amount,
        );
    }

    // Spot trader: usdc only. Intentionally NO btc / eth balance so the
    // trader can't accidentally short-sell from a pre-seeded inventory —
    // any base it wants to hold has to be bought through the mock.
    ex.set_balance(
        DEMO_SPOT_ACCOUNT.to_string(),
        "usdc".to_string(),
        dec!(1_000),
    );

    // Perp trader: small usdc collateral so position-sizing math stays
    // realistic and a runaway prompt can't accidentally crank a 6-figure
    // notional. 1k cap matches the spot account.
    ex.set_balance(
        DEMO_PERP_ACCOUNT.to_string(),
        "usdc".to_string(),
        dec!(1_000),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn discovered() -> Vec<(Instrument, Market)> {
        vec![
            (Instrument::from("BTC"), "btc/usdc-perp".parse().unwrap()),
            (Instrument::from("SOL"), "sol/usdc-perp".parse().unwrap()),
        ]
    }

    #[test]
    fn discovery_requires_every_requested_symbol_not_a_partial_match() {
        let all = discovered();
        assert_eq!(
            select_markets(&all, &["sol/usdc-perp".into()]).unwrap(),
            vec![all[1].clone()]
        );
        assert!(
            select_markets(&all, &["sol/usdc-perp".into(), "unknown/usdc-perp".into()]).is_err()
        );
        assert!(select_markets(&all, &["btc/usdc-spot".into()]).is_err());
        assert!(select_markets(&all, &[]).is_err());
        assert!(select_markets(&all, &["sol/usdc-perp".into(), "SOL/USDC-PERP".into()]).is_err());
        let mut ambiguous = all.clone();
        ambiguous.push((Instrument::from("xyz:SOL"), all[1].1.clone()));
        assert!(select_markets(&ambiguous, &["sol/usdc-perp".into()]).is_err());
    }

    #[test]
    fn manifest_updates_are_additive_and_order_independent() {
        let current = HashSet::from(["btc/usdc-perp".parse().unwrap()]);
        let desired = parse_replicated_markets(r#"["sol/usdc-perp", "btc/usdc-perp"]"#).unwrap();
        assert_eq!(
            market_additions(&current, &desired).unwrap(),
            vec!["sol/usdc-perp"]
        );
        assert!(market_additions(&current, &["sol/usdc-perp".into()]).is_err());
        assert!(market_additions(&current, &["btc/usdc-perp".into()])
            .unwrap()
            .is_empty());
        let both = discovered().into_iter().map(|(_, market)| market).collect();
        assert!(market_additions(&both, &desired).unwrap().is_empty());
    }

    #[tokio::test]
    async fn file_reload_rejects_removal_malformed_and_missing_without_touching_feeds() -> Result<()>
    {
        let path = env::temp_dir().join(format!("mock-market-file-{}.json", std::process::id()));
        let path = path.to_str().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let market = "btc/usdc-perp".parse()?;
        let mut mock = MockExchange::new_with_live_feeds(
            0,
            0,
            None,
            vec![mock_exchange::live_replay::LiveBookFeed::new(market, rx)],
        )
        .await?;
        for json in [
            r#"["sol/usdc-perp"]"#,
            "[",
            "[]",
            r#"["btc/usdc-perp","btc/usdc-perp"]"#,
        ] {
            std::fs::write(path, json)?;
            assert!(reload_market_file(&mut mock, path, &[]).await.is_err());
            assert_eq!(mock.live_markets().len(), 1);
            assert!(!tx.is_closed());
        }
        // An unchanged set must be a no-op, including no discovery/network call.
        std::fs::write(path, r#"["btc/usdc-perp"]"#)?;
        reload_market_file(&mut mock, path, &[]).await?;
        std::fs::remove_file(path)?;
        assert!(reload_market_file(&mut mock, path, &[]).await.is_err());
        assert!(!tx.is_closed());
        mock.stop().await;
        Ok(())
    }
}
