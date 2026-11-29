use anyhow::Result;
use integration_tests::{
    eth_usdc_mapping_inner, hl_eth_usdc_perp_market, hl_perp_account, hl_perp_book_key,
    hl_perp_instrument, hl_perp_venue_book_key, init_tracing, PreEngineHarness, StrategySpec,
    HL_ACCOUNT_ID,
};
use mock_exchange::{live_replay::LiveBookSource, types::ExchangeConfig};
use mock_exchange_adapter::{HyperliquidLiveSource, SubscriptionSpec};
use rengine_non_wasm_types::MarketDataRegistry;
use rengine_types::{Instrument, Mapping, Side, Venue};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_hyperliquid_feed_drives_real_wasm_strategy_on_mock_under_10s() -> Result<()> {
    init_tracing();
    let started = Instant::now();

    let (changes_tx, _changes_rx) = mpsc::unbounded_channel();
    let (md, _receivers) = MarketDataRegistry::new();
    let source: Box<dyn LiveBookSource> = Box::new(HyperliquidLiveSource::new(
        Venue::from("hyperliquid"),
        vec![(Instrument::from("ETH"), hl_eth_usdc_perp_market())],
        changes_tx,
        Mapping::default(),
        md,
    ));

    let pre = PreEngineHarness::boot_with_sources(
        eth_usdc_mapping_inner(),
        ExchangeConfig::default(),
        vec![source],
    )
    .await?;

    pre.client
        .set_balance("usdc", HL_ACCOUNT_ID, dec!(50_000))
        .await?;

    let strategies =
        [
            StrategySpec::new("one_ask_one_bid_with_spread", "one_ask_one_bid_with_spread")
                .with_config(concat!(
                    "account = \"hyperliquid|perp|hotwallet\"\n",
                    "instrument = \"eth/usdc-perp\"\n",
                    "usd_size = \"30\"\n",
                    "spread_in_usd = \"500\"\n",
                )),
        ];

    let harness = pre
        .start_engine(
            vec![SubscriptionSpec {
                account: hl_perp_account(),
                instruments: vec![hl_perp_instrument()],
            }],
            &strategies,
        )
        .await?;

    let venue_key = hl_perp_venue_book_key();
    harness
        .wait_for(
            "live Hyperliquid ETH perp book in engine",
            Duration::from_secs(6),
            |s| {
                s.book
                    .get(&venue_key)
                    .map(|b| b.top_bid.price > Decimal::ZERO && b.top_ask.price > b.top_bid.price)
                    .unwrap_or(false)
            },
        )
        .await?;

    let top = harness.read_top_book(&venue_key).expect("live top book");
    assert!(top.top_bid.price > Decimal::ZERO && top.top_ask.price > top.top_bid.price);

    let book_key = hl_perp_book_key();
    harness
        .wait_for(
            "real WASM strategy placed mock quotes from live Hyperliquid feed",
            Duration::from_secs(4),
            |s| {
                s.open_orders
                    .get(&book_key)
                    .map(|o| {
                        let has_bid = o.values().any(|ord| {
                            ord.side == Side::Bid && ord.price < top.top_bid.price
                        });
                        let has_ask = o.values().any(|ord| {
                            ord.side == Side::Ask && ord.price > top.top_ask.price
                        });
                        has_bid && has_ask
                    })
                    .unwrap_or(false)
            },
        )
        .await?;

    harness.state.read().assert_invariants();
    harness.adapter_exchange_handle().read().await.assert_invariants();

    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "live-feed mock strategy simulation exceeded 10s budget: {elapsed:?}"
    );

    harness.stop().await;
    Ok(())
}
