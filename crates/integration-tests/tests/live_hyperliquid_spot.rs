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


    let mut config: Config = toml::from_str(CONFIG_TOML)?;
    assert!(
        config.mappings.instrument_mapping().is_empty(),
        "sanity: no mapping before resolve"
    );
    config.resolve_mappings().await;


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


    let (events_tx, _) = broadcast::channel(16);
    let (mut engine, _external_requests_tx) = Engine::new(config, events_tx).await?;
    let state = engine.state();

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let crank = tokio::spawn(async move { engine.crank(shutdown_rx).await });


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


    let second_deadline = Instant::now() + Duration::from_secs(10);
    let mut second = None;
    while Instant::now() < second_deadline {
        let cur = state.read().book.get(&rengine_key).cloned();
        if let Some(cur) = cur {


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


    let _ = shutdown_tx.send(());
    let _ = crank.await;
    Ok(())
}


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
