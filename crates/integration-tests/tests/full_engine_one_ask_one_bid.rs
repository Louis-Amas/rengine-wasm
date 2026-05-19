//! Full end-to-end test: the real rengine `Engine` loads the actual
//! `one_ask_one_bid_with_spread.cwasm`, driven against a live `MockExchange`
//! through the rengine adapter. No strategy logic is mirrored in Rust.
//!
//! Scenarios:
//!   1. Initial book is seeded before the engine starts, and the strategy
//!      posts exactly one ask + one bid at its configured $1000 spread.
//!   2. The maker then shifts the book by +100 and the strategy cancels its
//!      old orders and re-posts at the new spread.

use anyhow::Result;
use integration_tests::{
    hl_eth_usdc_spot_market, hl_spot_account, hl_spot_book_key, hl_spot_instrument,
    hl_spot_venue_book_key, init_tracing, seed::seed_two_sided_book, EngineHarness,
    PreEngineHarness, StrategySpec, HL_ACCOUNT_ID,
};
use mock_exchange::{client::ExchangeClient, place_limit};
use mock_exchange_adapter::SubscriptionSpec;
use rengine_types::Side;
use rust_decimal_macros::dec;
use std::time::Duration;
use tokio::time::sleep;

async fn seed_eth_spot_book(
    client: &ExchangeClient,
    bid: rust_decimal::Decimal,
    ask: rust_decimal::Decimal,
) -> Result<(u64, u64)> {
    seed_two_sided_book(client, hl_eth_usdc_spot_market(), "eth", "usdc", bid, ask).await
}

async fn start_with_strategy() -> Result<(EngineHarness, u64, u64)> {
    let pre = PreEngineHarness::boot(integration_tests::eth_usdc_mapping_inner()).await?;
    let ids = seed_eth_spot_book(&pre.client, dec!(2999), dec!(3001)).await?;
    pre.client
        .set_balance("eth", HL_ACCOUNT_ID, dec!(5))
        .await?;
    pre.client
        .set_balance("usdc", HL_ACCOUNT_ID, dec!(20_000))
        .await?;

    let subscriptions = vec![SubscriptionSpec {
        account: hl_spot_account(),
        instruments: vec![hl_spot_instrument()],
    }];
    let strategies =
        [
            StrategySpec::new("one_ask_one_bid_with_spread", "one_ask_one_bid_with_spread")
                .with_config(concat!(
                    "account = \"hyperliquid|spot|hotwallet\"\n",
                    "instrument = \"eth/usdc-spot\"\n",
                    "usd_size = \"20\"\n",
                    "spread_in_usd = \"1000\"\n",
                )),
        ];
    let harness = pre.start_engine(subscriptions, &strategies).await?;
    Ok((harness, ids.0, ids.1))
}

#[tokio::test]
async fn full_engine_one_ask_one_bid_posts_both_sides() -> Result<()> {
    init_tracing();
    let (harness, old_bid_id, old_ask_id) = start_with_strategy().await?;

    let venue_key = hl_spot_venue_book_key();
    harness
        .wait_for(
            "seeded top book in state",
            Duration::from_secs(3),
            |state| {
                state
                    .book
                    .get(&venue_key)
                    .map(|b| b.top_bid.price == dec!(2999) && b.top_ask.price == dec!(3001))
                    .unwrap_or(false)
            },
        )
        .await?;

    let book_key = hl_spot_book_key();
    harness
        .wait_for(
            "strategy posted both sides",
            Duration::from_secs(5),
            |state| {
                state
                    .open_orders
                    .get(&book_key)
                    .map(|o| o.len() == 2)
                    .unwrap_or(false)
            },
        )
        .await?;

    {
        let orders = harness.read_open_orders(&book_key);
        let ask = orders
            .values()
            .find(|o| o.side == Side::Ask)
            .expect("an ask");
        let bid = orders
            .values()
            .find(|o| o.side == Side::Bid)
            .expect("a bid");
        assert_eq!(
            ask.price,
            dec!(4001),
            "ask = top_ask (3001) + spread (1000)"
        );
        assert_eq!(
            bid.price,
            dec!(1999),
            "bid = top_bid (2999) - spread (1000)"
        );
    }

    // --- Move the book to 3099/3101. Every transition has to stay inside the
    // post-only window *and* keep the book two-sided: a fresh bid at 3099
    // would cross the existing ask at 3001, so we shift the ask side first.
    //
    // We space the transitions apart because the engine's `execution_exchanges`
    // has a TTL cache that drops a whole cancel batch when any prior cancel
    // is still fresh — without the pause, the second wave's cancel for the
    // stale bid gets silently filtered and never reaches the mock.
    let settle = Duration::from_millis(300);
    place_limit!(
        harness.client,
        hl_eth_usdc_spot_market(),
        Sell,
        "maker",
        dec!(3101),
        dec!(1)
    )
    .await?;
    harness.client.cancel_order("maker", old_ask_id).await?;
    sleep(settle).await;
    place_limit!(
        harness.client,
        hl_eth_usdc_spot_market(),
        Buy,
        "maker",
        dec!(3099),
        dec!(1)
    )
    .await?;
    harness.client.cancel_order("maker", old_bid_id).await?;

    harness
        .wait_for(
            "book shifted to 3099/3101",
            Duration::from_secs(3),
            |state| {
                state
                    .book
                    .get(&venue_key)
                    .map(|b| b.top_bid.price == dec!(3099) && b.top_ask.price == dec!(3101))
                    .unwrap_or(false)
            },
        )
        .await?;

    // Strategy repost: new ask = 4101, new bid = 2099. Both must land; we don't
    // pin the exact count because cancel acks can briefly lag post acks.
    harness
        .wait_for(
            "strategy repriced after book move",
            Duration::from_secs(8),
            |state| {
                let Some(orders) = state.open_orders.get(&book_key) else {
                    return false;
                };
                let has_new_ask = orders
                    .values()
                    .any(|o| o.side == Side::Ask && o.price == dec!(4101));
                let has_new_bid = orders
                    .values()
                    .any(|o| o.side == Side::Bid && o.price == dec!(2099));
                has_new_ask && has_new_bid
            },
        )
        .await?;

    // The old levels must not resurface on the strategy's account.
    {
        let orders = harness.read_open_orders(&book_key);
        let stale_ask = orders
            .values()
            .any(|o| o.side == Side::Ask && o.price == dec!(4001));
        let stale_bid = orders
            .values()
            .any(|o| o.side == Side::Bid && o.price == dec!(1999));
        assert!(!stale_ask, "old ask@4001 should have been cancelled");
        assert!(!stale_bid, "old bid@1999 should have been cancelled");
    }

    harness.stop().await;
    Ok(())
}
