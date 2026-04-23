//! Full end-to-end test for the TWAP strategy. The real `Engine` loads
//! `twap.cwasm` and drives it against a live `MockExchange`.
//!
//! The strategy is maker-only: each tick it posts a single `PostOnly` clip at
//! top-of-book (bid side for a buy, ask side for a sell), sized to the lesser
//! of `clip_size` and the remaining distance to `total_size`. It uses the same
//! `reconcile_orders` pattern as `one_ask_one_bid_with_spread`, so a book move
//! cancels-and-reprices in one step and a completed schedule reconciles
//! against empty targets → pure cancel wave.

use anyhow::Result;
use integration_tests::{
    hl_eth_usdc_spot_market, hl_spot_account, hl_spot_book_key, hl_spot_instrument,
    hl_spot_venue_book_key, init_tracing, seed::seed_two_sided_book, EngineHarness,
    PreEngineHarness, StrategySpec, HL_ACCOUNT_ID,
};
use mock_exchange::{client::ExchangeClient, place_limit};
use mock_exchange_adapter::SubscriptionSpec;
use rengine_types::{
    Action, BookKey, MarketType, Side, Symbol, TimeInForce, Timestamp, Trade,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::Duration;

const TOTAL_SIZE: Decimal = dec!(0.3);
const CLIP_SIZE: Decimal = dec!(0.1);

fn strategy_config() -> String {
    concat!(
        "account    = \"hyperliquid|spot|hotwallet\"\n",
        "instrument = \"eth/usdc-spot\"\n",
        "base       = \"eth\"\n",
        "side       = \"buy\"\n",
        "total_size = \"0.3\"\n",
        "clip_size  = \"0.1\"\n",
    )
    .to_string()
}

async fn boot_with_twap(
    seed_bid: Decimal,
    seed_ask: Decimal,
) -> Result<(EngineHarness, u64, u64)> {
    let pre = PreEngineHarness::boot(integration_tests::eth_usdc_mapping_inner()).await?;
    let (bid_id, ask_id) = seed_two_sided_book(
        &pre.client,
        hl_eth_usdc_spot_market(),
        "eth",
        "usdc",
        seed_bid,
        seed_ask,
    )
    .await?;
    // Start with zero exposure — TWAP's baseline will latch to zero on first
    // exec so `filled` reads straight off the exposure counter.
    pre.client
        .set_balance("usdc", HL_ACCOUNT_ID, dec!(1_000_000))
        .await?;

    let subscriptions = vec![SubscriptionSpec {
        account: hl_spot_account(),
        instruments: vec![hl_spot_instrument()],
    }];
    let strategies = [StrategySpec::new("twap", "twap").with_config(strategy_config())];
    let harness = pre.start_engine(subscriptions, &strategies).await?;
    Ok((harness, bid_id, ask_id))
}

/// Re-seat the maker's bid at a new level while keeping the book two-sided —
/// mirror of the helper in `full_engine_farb.rs`, but moving only one side.
async fn move_maker_bid(
    client: &ExchangeClient,
    old_bid_id: u64,
    new_bid: Decimal,
) -> Result<u64> {
    let new_id = place_limit!(
        client,
        hl_eth_usdc_spot_market(),
        Buy,
        "maker",
        new_bid,
        dec!(1)
    )
    .await?;
    client.cancel_order("maker", old_bid_id).await?;
    Ok(new_id)
}

#[tokio::test]
async fn twap_posts_maker_clip_at_top_bid() -> Result<()> {
    init_tracing();
    let (harness, _bid, _ask) = boot_with_twap(dec!(2999), dec!(3001)).await?;

    harness
        .wait_for("top book seeded", Duration::from_secs(3), |state| {
            state.book.contains_key(&hl_spot_venue_book_key())
        })
        .await?;

    let book_key = hl_spot_book_key();
    harness
        .wait_for("twap posted first clip", Duration::from_secs(5), |state| {
            state
                .open_orders
                .get(&book_key)
                .map(|orders| {
                    orders.len() == 1
                        && orders.values().any(|o| {
                            o.side == Side::Bid
                                && o.price == dec!(2999)
                                && o.size == CLIP_SIZE
                                && o.tif == TimeInForce::PostOnly
                        })
                })
                .unwrap_or(false)
        })
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn twap_reprices_clip_on_book_move() -> Result<()> {
    init_tracing();
    let (harness, bid_id, _ask) = boot_with_twap(dec!(2999), dec!(3001)).await?;

    let book_key = hl_spot_book_key();
    harness
        .wait_for("twap posted at 2999", Duration::from_secs(5), |state| {
            state
                .open_orders
                .get(&book_key)
                .map(|o| {
                    o.values()
                        .any(|oi| oi.side == Side::Bid && oi.price == dec!(2999))
                })
                .unwrap_or(false)
        })
        .await?;

    // Shift the maker's bid UP to 3000 — moving it down would leave the
    // strategy's own 2999 bid as top_bid and nothing would need to reprice.
    // At 3000 the strategy's 2999 clip is now below top_bid, so reconcile
    // cancels it and re-posts at 3000.
    let _new_bid = move_maker_bid(&harness.client, bid_id, dec!(3000)).await?;

    harness
        .wait_for(
            "twap repriced to new top",
            Duration::from_secs(5),
            |state| {
                let Some(orders) = state.open_orders.get(&book_key) else {
                    return false;
                };
                orders.len() == 1
                    && orders
                        .values()
                        .next()
                        .map(|o| {
                            o.side == Side::Bid
                                && o.price == dec!(3000)
                                && o.size == CLIP_SIZE
                                && o.tif == TimeInForce::PostOnly
                        })
                        .unwrap_or(false)
            },
        )
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn twap_cancels_all_when_filled() -> Result<()> {
    init_tracing();
    let (harness, _bid, _ask) = boot_with_twap(dec!(2999), dec!(3001)).await?;

    let book_key = hl_spot_book_key();

    // Let the strategy latch its baseline (0) and post the first clip. From
    // the plugin's perspective, `baseline` == current exposure on first exec;
    // priming it here is what makes the injected trade below read as pure
    // "progress".
    harness
        .wait_for("twap posted first clip", Duration::from_secs(5), |state| {
            state
                .open_orders
                .get(&book_key)
                .map(|o| !o.is_empty())
                .unwrap_or(false)
        })
        .await?;

    // Inject a synthetic fill for the full `total_size`. The engine's
    // `handle_actions` path routes `RecordTrades` through
    // `spot_trades_exposures`, so `state.spot_exposures[eth]` bumps to
    // `TOTAL_SIZE` and the next strategy run sees `filled == total_size`.
    let trade = Trade {
        emitted_at: Timestamp::now(),
        received_at: Timestamp::now(),
        order_id: 999_999,
        trade_id: 999_999,
        account: hl_spot_account(),
        base: Symbol::from("eth"),
        quote: Symbol::from("usdc"),
        side: Side::Bid,
        market_type: MarketType::Spot,
        price: dec!(2999),
        size: TOTAL_SIZE,
        fee: Decimal::ZERO,
        fee_symbol: Symbol::from("USD"),
    };
    let synthetic_book_key = BookKey {
        account: hl_spot_account(),
        instrument: hl_spot_instrument(),
    };
    harness
        .changes_tx
        .send(vec![Action::RecordTrades(vec![(
            synthetic_book_key,
            trade,
        )])])
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;

    // Nudge the book so the SetTopBook trigger re-fires the strategy — the
    // RecordTrades path alone doesn't trip the TWAP's trigger set.
    harness
        .changes_tx
        .send(vec![Action::SetTopBook(
            hl_spot_venue_book_key(),
            rengine_types::TopBookUpdate {
                top_bid: rengine_types::Level {
                    price: dec!(2999),
                    size: dec!(1),
                },
                top_ask: rengine_types::Level {
                    price: dec!(3001),
                    size: dec!(1),
                },
            },
        )])
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;

    let eth_key = rengine_types::BalanceKey {
        account: hl_spot_account(),
        symbol: Symbol::from("eth"),
    };
    harness
        .wait_for(
            "exposure reflects synthetic fill",
            Duration::from_secs(3),
            |state| state.spot_exposures.get(&eth_key).copied() == Some(TOTAL_SIZE),
        )
        .await?;

    harness
        .wait_for(
            "twap cancelled all orders once filled",
            Duration::from_secs(5),
            |state| {
                state
                    .open_orders
                    .get(&book_key)
                    .map(|o| o.is_empty())
                    .unwrap_or(true)
            },
        )
        .await?;

    // And stays quiet afterwards even if the book ticks again.
    harness
        .changes_tx
        .send(vec![Action::SetTopBook(
            hl_spot_venue_book_key(),
            rengine_types::TopBookUpdate {
                top_bid: rengine_types::Level {
                    price: dec!(2999),
                    size: dec!(1),
                },
                top_ask: rengine_types::Level {
                    price: dec!(3001),
                    size: dec!(1),
                },
            },
        )])
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        harness.read_open_orders(&book_key).is_empty(),
        "twap must stay quiet once it's done"
    );

    harness.stop().await;
    Ok(())
}
