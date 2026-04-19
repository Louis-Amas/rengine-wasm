//! End-to-end test: drives the `one_ask_one_bid_with_spread` strategy's logic
//! against a live `MockExchange` through the rengine adapter and asserts
//! rengine `State` ends up with exactly one resting ask and one resting bid at
//! the spreads the real strategy computes.
//!
//! The strategy lives at `strategies/one_ask_one_bid_with_spread/src/lib.rs`
//! and is a WASM component — we can't link it directly from a Rust test, so
//! the logic is mirrored below. If the strategy changes, this mirror must be
//! updated in lockstep.

mod common;

use anyhow::Result;
use common::{
    count_resting_posts, spot_account, spot_book_key, spot_instrument, spot_venue_book_key, Harness,
};
use mock_exchange::types::{
    Market as MockMarket, MarketType as MockMarketType, OrderType as MockOrderType,
    PlaceOrder as MockPlaceOrder, Side as MockSide, TimeInForce as MockTif,
};
use rengine_types::{
    ExecutionRequest, ExecutionType, Instrument, Order, OrderActions, OrderInfo, OrderReference,
    Side, State, TimeInForce, TopBookUpdate,
};
use rengine_interfaces::ExchangeExecution;
use mock_exchange_adapter::MockExchangeBoundExecutor;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use std::time::Duration;

/// Mirrors `strategies/one_ask_one_bid_with_spread/src/lib.rs::execute`. Takes
/// the two inputs the real strategy reads through its WASM host
/// (`get_book`, `get_open_orders`) and returns the same
/// `Vec<ExecutionRequest>` it would produce.
fn one_ask_one_bid_execute(
    top_book: &TopBookUpdate,
    open_orders: &std::collections::HashMap<String, OrderInfo>,
) -> Vec<ExecutionRequest> {
    let usd_size = dec!(20);
    let spread_in_usd = dec!(1000);

    let ask_price = top_book.top_ask.price + spread_in_usd;
    let ask = Order {
        size: (usd_size / ask_price).round_dp_with_strategy(4, RoundingStrategy::ToZero),
        price: ask_price,
        tif: TimeInForce::PostOnly,
    };

    let bid_price = top_book.top_bid.price - spread_in_usd;
    let bid = Order {
        size: (usd_size / bid_price).round_dp_with_strategy(4, RoundingStrategy::ToZero),
        price: bid_price,
        tif: TimeInForce::PostOnly,
    };

    let book_key = spot_book_key();

    let mut posts = <_>::default();
    let mut cancels = <_>::default();
    strategy_api::orderbook::reconcile_orders(
        &book_key,
        vec![ask],
        vec![bid],
        open_orders,
        &mut posts,
        &mut cancels,
    );
    strategy_api::orderbook::orders(posts, cancels)
}

async fn dispatch(
    executor: &MockExchangeBoundExecutor,
    requests: Vec<ExecutionRequest>,
) -> Result<()> {
    for request in requests {
        match request {
            ExecutionRequest::Orderbook(OrderActions::BulkPost((_acct, orders, _))) => {
                executor.post_orders(orders).await?;
            }
            ExecutionRequest::Orderbook(OrderActions::BulkCancel((_acct, cancels, _))) => {
                executor
                    .cancel_orders(
                        cancels
                            .into_iter()
                            .map(|(i, r)| (i, r))
                            .collect::<Vec<(Instrument, OrderReference)>>(),
                    )
                    .await?;
            }
            other => panic!("one-ask-one-bid should never emit {other:?}"),
        }
    }
    Ok(())
}

async fn seed_two_sided_spot_book(
    client: &mock_exchange::client::ExchangeClient,
    top_bid_price: Decimal,
    top_ask_price: Decimal,
) -> Result<()> {
    let spot_market = MockMarket {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MockMarketType::Spot,
    };
    // Maker needs both sides funded
    client.set_balance("usdc", "maker", dec!(1_000_000)).await?;
    client.set_balance("eth", "maker", dec!(1_000)).await?;
    client
        .place_order(
            spot_market.clone(),
            MockPlaceOrder {
                account: "maker".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: top_bid_price,
                    tif: MockTif::PostOnly,
                },
                quantity: dec!(1),
                cloid: None,
            },
        )
        .await?;
    client
        .place_order(
            spot_market,
            MockPlaceOrder {
                account: "maker".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: top_ask_price,
                    tif: MockTif::PostOnly,
                },
                quantity: dec!(1),
                cloid: None,
            },
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn one_ask_one_bid_posts_both_sides_and_reposts_on_book_move() -> Result<()> {
    let mut harness = Harness::start().await?;

    // Seed a mid-3000 two-sided book: top_bid 2999, top_ask 3001.
    seed_two_sided_spot_book(&harness.client, dec!(2999), dec!(3001)).await?;
    // Fund the strategy account with generous balances for both sides.
    harness
        .client
        .set_balance("eth", common::ACCOUNT_ID, dec!(5))
        .await?;
    harness
        .client
        .set_balance("usdc", common::ACCOUNT_ID, dec!(20_000))
        .await?;
    // Let book + balance events flow through the adapter into state.
    harness.drain(Duration::from_millis(300)).await;

    // Confirm the top book made it into state — the strategy reads this.
    let top_book = harness
        .read_top_book(&spot_venue_book_key())
        .expect("top book in state");
    assert_eq!(top_book.top_bid.price, dec!(2999));
    assert_eq!(top_book.top_ask.price, dec!(3001));

    // Initially no open orders for our account in this market.
    let open_orders = harness.read_open_orders(&spot_book_key());
    assert!(open_orders.is_empty());

    // Run the (mirrored) strategy.
    let requests = one_ask_one_bid_execute(&top_book, &open_orders);
    // It should emit exactly one BulkPost with 2 orders (ask + bid).
    assert_eq!(requests.len(), 1, "expected a single BulkPost request");
    match &requests[0] {
        ExecutionRequest::Orderbook(OrderActions::BulkPost((_, orders, ExecutionType::Managed))) => {
            assert_eq!(orders.len(), 2, "strategy should post 2 orders");
        }
        other => panic!("unexpected request shape: {other:?}"),
    }

    // Dispatch through the rengine adapter.
    let executor = MockExchangeBoundExecutor::new(harness.adapter.executor.clone(), spot_account());
    dispatch(&executor, requests).await?;
    let actions = harness.drain(Duration::from_millis(400)).await;
    assert_eq!(count_resting_posts(&actions), 2, "both orders should rest");

    // --- Verify rengine state now carries both orders. ---
    {
        let orders = harness.read_open_orders(&spot_book_key());
        assert_eq!(orders.len(), 2, "two resting orders in rengine state");

        // Strategy math: ask at 3001 + 1000 = 4001, size = 20/4001 rounded down 4dp
        // bid at 2999 - 1000 = 1999, size = 20/1999 rounded down 4dp
        let ask = orders
            .values()
            .find(|o| o.side == Side::Ask)
            .expect("an ask");
        let bid = orders
            .values()
            .find(|o| o.side == Side::Bid)
            .expect("a bid");

        assert_eq!(ask.price, dec!(4001));
        assert_eq!(
            ask.size,
            (dec!(20) / dec!(4001)).round_dp_with_strategy(4, RoundingStrategy::ToZero)
        );
        assert_eq!(bid.price, dec!(1999));
        assert_eq!(
            bid.size,
            (dec!(20) / dec!(1999)).round_dp_with_strategy(4, RoundingStrategy::ToZero)
        );
    }

    // --- Move the book: strategy should cancel old orders and post new ones. ---
    // Replace the original maker's levels with a shifted book at 3099/3101.
    harness.client.cancel_all_orders("maker", None).await?;
    harness.drain(Duration::from_millis(200)).await;

    let spot_market = MockMarket {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MockMarketType::Spot,
    };
    harness
        .client
        .place_order(
            spot_market.clone(),
            MockPlaceOrder {
                account: "maker".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: dec!(3099),
                    tif: MockTif::PostOnly,
                },
                quantity: dec!(1),
                cloid: None,
            },
        )
        .await?;
    harness
        .client
        .place_order(
            spot_market,
            MockPlaceOrder {
                account: "maker".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3101),
                    tif: MockTif::PostOnly,
                },
                quantity: dec!(1),
                cloid: None,
            },
        )
        .await?;
    harness.drain(Duration::from_millis(300)).await;

    let new_top = harness
        .read_top_book(&spot_venue_book_key())
        .expect("top book");
    assert_eq!(new_top.top_bid.price, dec!(3099));
    assert_eq!(new_top.top_ask.price, dec!(3101));

    // Re-run strategy with the latest state.
    let open_before = harness.read_open_orders(&spot_book_key());
    let requests = one_ask_one_bid_execute(&new_top, &open_before);

    // The strategy should emit both a BulkCancel (old orders) and a BulkPost
    // (new prices).
    let (post_count, cancel_count) = requests.iter().fold((0, 0), |(p, c), req| match req {
        ExecutionRequest::Orderbook(OrderActions::BulkPost((_, orders, _))) => {
            (p + orders.len(), c)
        }
        ExecutionRequest::Orderbook(OrderActions::BulkCancel((_, cancels, _))) => {
            (p, c + cancels.len())
        }
        _ => (p, c),
    });
    assert_eq!(cancel_count, 2, "both previous orders should be cancelled");
    assert_eq!(post_count, 2, "two new orders should be posted");

    dispatch(&executor, requests).await?;
    harness.drain(Duration::from_millis(500)).await;

    // Final state: exactly two resting orders again, now at the new spreads.
    {
        let orders = harness.read_open_orders(&spot_book_key());
        assert_eq!(orders.len(), 2, "still two resting orders after reprice");
        let ask = orders
            .values()
            .find(|o| o.side == Side::Ask)
            .expect("an ask");
        let bid = orders
            .values()
            .find(|o| o.side == Side::Bid)
            .expect("a bid");
        assert_eq!(ask.price, dec!(4101)); // 3101 + 1000
        assert_eq!(bid.price, dec!(2099)); // 3099 - 1000
    }

    harness.stop().await;
    Ok(())
}

// Keep Cargo from warning about unused `State` import in common when this
// binary happens not to need it.
#[allow(dead_code)]
fn _unused(_: State) {}
