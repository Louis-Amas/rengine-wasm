use anyhow::Result;
use integration_tests::init_tracing;
use mock_exchange::{
    live_replay::LiveBookSource,
    types::{ExchangeConfig, Market},
    utils::get_available_port,
    MockExchange,
};
use mock_exchange_adapter::HyperliquidLiveSource;
use rengine_non_wasm_types::MarketDataRegistry;
use rengine_types::{Instrument, Mapping, Venue};
use rust_decimal::Decimal;
use std::time::{Duration, Instant};
use tokio::{sync::mpsc, time::sleep};
use tracing::info;

const HL_VENUE: &str = "hyperliquid";
const HL_PERP_ETH_NATIVE: &str = "ETH";
const REPLAY_DEPTH: usize = 20;

#[tokio::test]
#[ignore]
async fn live_hyperliquid_perp_eth_replays_into_mock() -> Result<()> {
    init_tracing();

    let market: Market = "ETH/USDC-perp".parse()?;
    let http_port = get_available_port();
    let ws_port = get_available_port();


    let (changes_tx, _changes_rx) = mpsc::unbounded_channel();
    let (md, _receivers) = MarketDataRegistry::new();

    let source: Box<dyn LiveBookSource> = Box::new(HyperliquidLiveSource::new(
        Venue::from(HL_VENUE),
        vec![(Instrument::from(HL_PERP_ETH_NATIVE), market.clone())],
        changes_tx,
        Mapping::default(),
        md,
    ));

    let mut mock = MockExchange::new_with_sources(
        http_port,
        ws_port,
        Some(ExchangeConfig::default()),
        vec![source],
    )
    .await?;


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
    assert!(advanced, "book never advanced after streaming window");

    mock.stop().await;
    Ok(())
}
