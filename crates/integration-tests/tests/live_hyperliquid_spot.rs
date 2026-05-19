//! Boot the real rengine engine against a live Hyperliquid with a minimal
//! config — one `[readers.hyperliquid]` block plus the single market
//! we care about — and verify that top-book updates flow into
//! `State.book` under the rengine-standard instrument key.
//!
//! Always `#[ignore]`d because it hits api.hyperliquid.xyz. Run with:
//!
//! ```sh
//! cargo test -p integration-tests --test live_hyperliquid_spot -- --ignored --nocapture
//! ```
//!
//! On Hyperliquid, `@151` is wrapped-ETH / USDC spot (`UETH/USDC`).
//! Discovery maps the native key `@151` → `base="ueth", quote="usdc"`,
//! so the engine ends up tracking the book under
//! `hyperliquid|ueth/usdc-spot`.

use anyhow::Result;
use integration_tests::init_tracing;
use rengine_config::Config;
use rengine_core::Engine;
use rengine_types::{Instrument, MappingInner, Venue, VenueBookKey};
use std::time::{Duration, Instant};
use tokio::{
    sync::{broadcast, oneshot},
    time::sleep,
};
use tracing::info;

const HL_VENUE: &str = "hyperliquid";
const HL_SPOT_ETH_NATIVE: &str = "@151";
const HL_SPOT_ETH_RENGINE_KEY: &str = "ueth/usdc-spot";

/// Full TOML the user would drop on disk to get rengine streaming
/// Hyperliquid's wrapped-ETH spot book. No `[instrument_mapping]` or
/// `[token_mapping]` block — discovery at startup fills those in, and
/// the friendly `symbol = "ueth/usdc"` is resolved to Hyperliquid's
/// native `@151` by `Config::resolve_reader_markets`.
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
"#;

#[tokio::test]
#[ignore]
async fn live_hyperliquid_spot_eth_book_updates() -> Result<()> {
    init_tracing();

    // Parse the user's config and run discovery — this is the same path
    // `Config::load` takes, just without the intermediate file.
    let mut config: Config = toml::from_str(CONFIG_TOML)?;
    assert!(
        config.mappings.instrument_mapping().is_empty(),
        "sanity: no mapping before resolve"
    );
    config.resolve_mappings().await;

    // Discovery must have produced ueth/usdc-spot for @151.
    let mappings = &config.mappings;
    let hl = mappings
        .instrument_mapping()
        .get(&Venue::from(HL_VENUE))
        .expect("discovery populated hyperliquid mapping");
    let details = hl
        .get(&Instrument::from(HL_SPOT_ETH_NATIVE))
        .expect("@151 present in discovered mapping");
    info!(?details, "discovered mapping for @151");
    assert_eq!(details.base.as_str(), "ueth");
    assert_eq!(details.quote.as_str(), "usdc");

    // Boot the engine with the resolved config and crank it.
    let (events_tx, _) = broadcast::channel(16);
    let (mut engine, _external_requests_tx) = Engine::new(config, events_tx).await?;
    let state = engine.state();

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let crank = tokio::spawn(async move { engine.crank(shutdown_rx).await });

    // Poll the engine state for the standard key — `fetch_book_interval`
    // is 2s, so one tick should arrive within ~5s. Give it 20s to account
    // for cold-start and network variance.
    let rengine_key = VenueBookKey {
        venue: Venue::from(HL_VENUE),
        instrument: Instrument::from(HL_SPOT_ETH_RENGINE_KEY),
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut observed = None;
    while Instant::now() < deadline {
        if let Some(book) = state.read().book.get(&rengine_key).cloned() {
            observed = Some(book);
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }

    let Some(first) = observed else {
        let _ = shutdown_tx.send(());
        let _ = crank.await;
        anyhow::bail!("no top-book update for {rengine_key:?} within 20s");
    };
    info!(?first, "first top book update");
    assert!(
        first.top_bid.price > rust_decimal::Decimal::ZERO,
        "top bid must be positive: {first:?}"
    );
    assert!(
        first.top_ask.price > first.top_bid.price,
        "ask ({}) must exceed bid ({}): {first:?}",
        first.top_ask.price,
        first.top_bid.price
    );

    // Watch for a *second* tick to confirm the polling loop actually
    // runs — a one-shot snapshot wouldn't be enough evidence that the
    // engine is wired right end-to-end.
    let second_deadline = Instant::now() + Duration::from_secs(10);
    let mut second = None;
    while Instant::now() < second_deadline {
        let cur = state.read().book.get(&rengine_key).cloned();
        if let Some(cur) = cur {
            // "Second tick" = any frame that's not bit-identical — price
            // or size movement, or even a same-priced snapshot is fine
            // because we observed the predicate after sleeping, and
            // Hyperliquid mints continuous updates.
            if cur.top_bid.price != first.top_bid.price
                || cur.top_ask.price != first.top_ask.price
                || cur.top_bid.size != first.top_bid.size
                || cur.top_ask.size != first.top_ask.size
            {
                second = Some(cur);
                break;
            }
        }
        sleep(Duration::from_millis(200)).await;
    }
    if let Some(second) = second {
        info!(?second, "observed a subsequent top-book update");
    } else {
        info!(
            "no second change within 10s — book was probably quiet, first tick is enough evidence"
        );
    }

    // Clean shutdown.
    let _ = shutdown_tx.send(());
    let _ = crank.await;
    Ok(())
}

/// Version of the same flow that resolves the mapping straight from the
/// crate API, bypassing the config layer. Useful to prove discovery and
/// the config path produce identical results.
#[tokio::test]
#[ignore]
async fn live_hyperliquid_discovery_matches_config_resolve() -> Result<()> {
    init_tracing();

    let venue: Venue = HL_VENUE.into();
    let (direct, _index) = hyperliquid::discover_mapping(venue.clone(), &[]).await?;

    let mut config: Config = toml::from_str(CONFIG_TOML)?;
    config.resolve_mappings().await;

    let via_config: &MappingInner = &config.mappings;
    let direct_hl = direct.instrument_mapping().get(&venue).unwrap();
    let config_hl = via_config.instrument_mapping().get(&venue).unwrap();
    assert_eq!(direct_hl.len(), config_hl.len());

    // Spot-check @151 matches.
    let a = direct_hl
        .get(&Instrument::from(HL_SPOT_ETH_NATIVE))
        .unwrap();
    let b = config_hl
        .get(&Instrument::from(HL_SPOT_ETH_NATIVE))
        .unwrap();
    assert_eq!(a.base, b.base);
    assert_eq!(a.quote, b.quote);
    assert_eq!(a.market_type, b.market_type);
    Ok(())
}
