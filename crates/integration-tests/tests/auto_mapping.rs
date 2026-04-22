//! End-to-end coverage for the new mapping auto-discovery path.
//!
//! The live-exchange tests are `#[ignore]`d so regular CI stays offline;
//! run them with `cargo test --test auto_mapping -- --ignored`.

use anyhow::Result;
use binance_perp::public::http::HttpClient as BinancePerpHttpClient;
use binance_spot::public::http::HttpClient as BinanceSpotHttpClient;
use integration_tests::init_tracing;
use mock_exchange::{
    client::ExchangeClient,
    place_limit,
    types::{
        ExchangeConfig as MockExchangeConfig, Market as MockMarket, MarketType as MockMarketType,
    },
    utils::get_available_port,
    MockExchange,
};
use rengine_types::{Instrument, MarketType, Symbol, Venue};
use rust_decimal_macros::dec;
use std::time::Duration;
use tokio::time::sleep;

/// Spin up a mock exchange, seed two markets, and check the adapter's
/// `discover_mapping` picks them up without any TOML fixture. This is the
/// core of the "no more hand-written mapping config" promise for tests.
#[tokio::test]
async fn mock_exchange_adapter_discovers_markets_without_toml() -> Result<()> {
    init_tracing();

    let http_port = get_available_port();
    let ws_port = get_available_port();
    let _exchange =
        MockExchange::new(http_port, ws_port, Some(MockExchangeConfig::default())).await?;
    sleep(Duration::from_millis(100)).await;

    let http_base_url = format!("http://127.0.0.1:{http_port}");
    let client = ExchangeClient::new(http_base_url.clone());

    // Touch two markets by seeding orders — mock-exchange only materialises
    // a market once it has been referenced.
    let eth_usdc_spot = MockMarket {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MockMarketType::Spot,
    };
    let btc_usd_perp = MockMarket {
        base: "btc".into(),
        quote: "usd".into(),
        market_type: MockMarketType::Perp,
    };
    client.set_balance("eth", "maker", dec!(5)).await?;
    client.set_balance("usdc", "maker", dec!(20_000)).await?;
    client.set_balance("usd", "maker", dec!(100_000)).await?;
    place_limit!(
        client,
        eth_usdc_spot.clone(),
        Sell,
        "maker",
        dec!(3000),
        dec!(1)
    )
    .await?;
    place_limit!(
        client,
        btc_usd_perp.clone(),
        Buy,
        "maker",
        dec!(50_000),
        dec!(1)
    )
    .await?;

    let venue: Venue = "mock".into();
    let mapping = mock_exchange_adapter::discover_mapping(&http_base_url, venue.clone()).await?;

    let instruments = mapping
        .instrument_mapping()
        .get(&venue)
        .expect("venue populated");
    assert_eq!(instruments.len(), 2);

    let spot_key = Instrument::from("eth/usdc-spot");
    let spot_details = instruments
        .get(&spot_key)
        .expect("eth/usdc-spot instrument");
    assert_eq!(spot_details.base.as_str(), "eth");
    assert_eq!(spot_details.quote.as_str(), "usdc");
    assert_eq!(spot_details.market_type, MarketType::Spot);

    let perp_key = Instrument::from("btc/usd-perp");
    let perp_details = instruments.get(&perp_key).expect("btc/usd-perp instrument");
    assert_eq!(perp_details.market_type, MarketType::Perp);

    let tokens = mapping.token_mapping().get(&venue).unwrap();
    for token in ["eth", "usdc", "btc", "usd"] {
        assert_eq!(
            tokens.get(&Symbol::from(token)).map(|s| s.as_str()),
            Some(token),
            "token alias for {token}"
        );
    }

    Ok(())
}

/// Hit the real Binance Spot endpoint and assert the defaults look sane.
#[tokio::test]
#[ignore]
async fn binance_spot_discover_mapping_live() -> Result<()> {
    init_tracing();
    let venue: Venue = "binance-spot".into();
    let mapping = BinanceSpotHttpClient::default()
        .discover_mapping(venue.clone())
        .await?;
    let instruments = mapping.instrument_mapping().get(&venue).unwrap();
    assert!(instruments.len() > 100);
    let eth = instruments.get(&Instrument::from("ETHUSDT")).unwrap();
    assert_eq!(eth.base.as_str(), "eth");
    Ok(())
}

/// Hit the real Binance Perp endpoint.
#[tokio::test]
#[ignore]
async fn binance_perp_discover_mapping_live() -> Result<()> {
    init_tracing();
    let venue: Venue = "binance-perp".into();
    let mapping = BinancePerpHttpClient::default()
        .discover_mapping(venue.clone())
        .await?;
    let instruments = mapping.instrument_mapping().get(&venue).unwrap();
    assert!(instruments.len() > 100);
    let btc = instruments.get(&Instrument::from("BTCUSDT")).unwrap();
    assert_eq!(btc.base.as_str(), "btc");
    assert_eq!(btc.market_type, MarketType::Perp);
    Ok(())
}

/// Hit Hyperliquid's `meta` + `spotMeta` via the top-level helper.
#[tokio::test]
#[ignore]
async fn hyperliquid_discover_mapping_live() -> Result<()> {
    init_tracing();
    let venue: Venue = "hyperliquid".into();
    let (mapping, index) = hyperliquid::discover_mapping(venue.clone(), &[]).await?;
    let instruments = mapping.instrument_mapping().get(&venue).unwrap();
    assert!(instruments.get(&Instrument::from("BTC")).is_some());
    assert!(instruments.get(&Instrument::from("PURR/USDC")).is_some());
    // Every instrument name is resolvable to an asset id.
    for name in instruments.keys() {
        index
            .resolve(name)
            .unwrap_or_else(|_| panic!("asset id for {name}"));
    }
    Ok(())
}
