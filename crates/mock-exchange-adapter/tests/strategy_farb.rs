//! End-to-end test: drives the `farb` funding-rate arbitrage strategy's
//! logic against a live `MockExchange` through the rengine adapter and
//! asserts that its posted orders end up as resting orders in rengine
//! `State` on both the spot and perp books.
//!
//! The strategy lives at `strategies/farb/src/lib.rs` as a WASM component
//! (cdylib). Rather than load the WASM and stub its host imports, the test
//! mirrors `Farb::execute` 1:1 below. If the strategy changes, update the
//! mirror in lockstep.

mod common;

use anyhow::Result;
use common::{
    count_resting_posts, perp_account, perp_book_key, perp_instrument, perp_venue_book_key,
    spot_account, spot_book_key, spot_instrument, spot_venue_book_key, Harness,
};
use mock_exchange::types::{
    Market as MockMarket, MarketType as MockMarketType, OrderType as MockOrderType,
    PlaceOrder as MockPlaceOrder, Side as MockSide, TimeInForce as MockTif,
};
use mock_exchange_adapter::MockExchangeBoundExecutor;
use rengine_interfaces::ExchangeExecution;
use rengine_types::{
    state::Action, ExecutionRequest, Instrument, Order, OrderActions, OrderInfo, OrderReference,
    Side, TimeInForce, TopBookUpdate,
};
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use std::time::Duration;

/// Mirror of `strategies/farb/src/lib.rs::Farb::execute`. Takes the precise
/// inputs the WASM strategy reads through its host imports.
#[allow(clippy::too_many_arguments)]
fn farb_execute(
    spot_book: &TopBookUpdate,
    perp_book: &TopBookUpdate,
    funding_rate: Decimal,
    spot_exposure_raw: Decimal,
    perp_position: Decimal,
    spot_open_orders: &std::collections::HashMap<String, OrderInfo>,
    perp_open_orders: &std::collections::HashMap<String, OrderInfo>,
) -> Vec<ExecutionRequest> {
    let funding_rate_threshold = dec!(0.0000115);

    let mut spot_exposure = spot_exposure_raw;
    if spot_exposure > dec!(0) && spot_exposure < (dec!(5) * dec!(1) / spot_book.top_ask.price) {
        spot_exposure = dec!(0);
    }
    if spot_exposure < dec!(0) && spot_exposure > -(dec!(5) * dec!(1) / spot_book.top_ask.price) {
        spot_exposure = dec!(0);
    }

    let almost_zero_quote = dec!(5);
    let almost_zero = almost_zero_quote / perp_book.mid();
    let clip_size_base = dec!(0.0044);
    let max_exposure = clip_size_base;

    let (mut spot_bids, mut spot_asks) = (vec![], vec![]);
    let (mut perp_bids, mut perp_asks) = (vec![], vec![]);

    let target_exposure = if funding_rate.abs() >= funding_rate_threshold {
        if funding_rate > dec!(0) {
            clip_size_base
        } else {
            Decimal::ZERO
        }
    } else if funding_rate < dec!(0) {
        Decimal::ZERO
    } else {
        return vec![];
    };

    if spot_exposure.abs() <= max_exposure || target_exposure == Decimal::ZERO {
        let exposure_diff =
            (target_exposure - spot_exposure).round_dp_with_strategy(4, RoundingStrategy::ToZero);

        if exposure_diff <= clip_size_base {
            if target_exposure == spot_exposure {
                // noop
            } else if exposure_diff > almost_zero {
                spot_bids.push(Order {
                    size: clip_size_base,
                    price: spot_book.top_bid.price,
                    tif: TimeInForce::PostOnly,
                });
            } else if exposure_diff < -almost_zero {
                spot_asks.push(Order {
                    size: clip_size_base,
                    price: spot_book.top_ask.price,
                    tif: TimeInForce::PostOnly,
                });
            }
        }
    }

    let target_exposure = -target_exposure;
    if perp_position.abs() <= max_exposure {
        let exposure_diff =
            (target_exposure - perp_position).round_dp_with_strategy(4, RoundingStrategy::ToZero);

        if target_exposure == perp_position {
            // noop
        } else if exposure_diff > almost_zero {
            perp_bids.push(Order {
                size: clip_size_base,
                price: perp_book.top_bid.price,
                tif: TimeInForce::PostOnly,
            });
        } else if exposure_diff < -almost_zero {
            perp_asks.push(Order {
                size: clip_size_base,
                price: perp_book.top_ask.price,
                tif: TimeInForce::PostOnly,
            });
        }
    }

    let mut posts = <_>::default();
    let mut cancels = <_>::default();

    strategy_api::orderbook::reconcile_orders(
        &perp_book_key(),
        perp_asks,
        perp_bids,
        perp_open_orders,
        &mut posts,
        &mut cancels,
    );
    strategy_api::orderbook::reconcile_orders(
        &spot_book_key(),
        spot_asks,
        spot_bids,
        spot_open_orders,
        &mut posts,
        &mut cancels,
    );
    strategy_api::orderbook::orders(posts, cancels)
}

async fn dispatch_against(
    spot_exec: &MockExchangeBoundExecutor,
    perp_exec: &MockExchangeBoundExecutor,
    requests: Vec<ExecutionRequest>,
) -> Result<()> {
    for request in requests {
        match request {
            ExecutionRequest::Orderbook(OrderActions::BulkPost((acct, orders, _))) => {
                // Route to the executor whose account matches.
                let target = if acct.market_type == rengine_types::MarketType::Spot {
                    spot_exec
                } else {
                    perp_exec
                };
                target.post_orders(orders).await?;
            }
            ExecutionRequest::Orderbook(OrderActions::BulkCancel((acct, cancels, _))) => {
                let target = if acct.market_type == rengine_types::MarketType::Spot {
                    spot_exec
                } else {
                    perp_exec
                };
                target
                    .cancel_orders(
                        cancels
                            .into_iter()
                            .map(|(i, r)| (i, r))
                            .collect::<Vec<(Instrument, OrderReference)>>(),
                    )
                    .await?;
            }
            other => panic!("farb should never emit {other:?}"),
        }
    }
    Ok(())
}

async fn seed_two_sided_book(
    client: &mock_exchange::client::ExchangeClient,
    market: MockMarket,
    top_bid: Decimal,
    top_ask: Decimal,
    maker: &str,
) -> Result<()> {
    client
        .set_balance("usdc", maker, dec!(10_000_000))
        .await?;
    client.set_balance("eth", maker, dec!(10_000)).await?;
    client
        .place_order(
            market.clone(),
            MockPlaceOrder {
                account: maker.into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: top_bid,
                    tif: MockTif::PostOnly,
                },
                quantity: dec!(5),
                cloid: None,
            },
        )
        .await?;
    client
        .place_order(
            market,
            MockPlaceOrder {
                account: maker.into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: top_ask,
                    tif: MockTif::PostOnly,
                },
                quantity: dec!(5),
                cloid: None,
            },
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn farb_positive_funding_posts_spot_long_and_perp_short() -> Result<()> {
    let mut harness = Harness::start().await?;

    // Seed spot and perp books around the same mid so the strategy has top-of-book on both.
    let spot_market = MockMarket {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MockMarketType::Spot,
    };
    let perp_market = MockMarket {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MockMarketType::Perp,
    };
    seed_two_sided_book(&harness.client, spot_market.clone(), dec!(2999), dec!(3001), "spot_maker")
        .await?;
    seed_two_sided_book(&harness.client, perp_market, dec!(2999), dec!(3001), "perp_maker").await?;

    // Fund the strategy account on both market types. Farb's logic only cares
    // about exposure vs target; it will buy spot and sell perp.
    harness
        .client
        .set_balance("usdc", common::ACCOUNT_ID, dec!(100_000))
        .await?;
    harness
        .client
        .set_balance("eth", common::ACCOUNT_ID, dec!(10))
        .await?;

    harness.drain(Duration::from_millis(300)).await;

    // Seed the funding rate indicator. Farb reads it via `get_indicator("hyperliquid-funding-eth")`.
    {
        let mut state = harness.state.write();
        state
            .indicators
            .insert("hyperliquid-funding-eth".into(), dec!(0.0002));
    }

    let spot_top = harness
        .read_top_book(&spot_venue_book_key())
        .expect("spot top book in state");
    let perp_top = harness
        .read_top_book(&perp_venue_book_key())
        .expect("perp top book in state");
    assert_eq!(spot_top.top_bid.price, dec!(2999));
    assert_eq!(spot_top.top_ask.price, dec!(3001));

    // No orders, no exposure, no position yet.
    let spot_open = harness.read_open_orders(&spot_book_key());
    let perp_open = harness.read_open_orders(&perp_book_key());
    assert!(spot_open.is_empty());
    assert!(perp_open.is_empty());

    // Drive the (mirrored) strategy.
    let requests = farb_execute(
        &spot_top,
        &perp_top,
        dec!(0.0002), // well above the 0.0000115 threshold and positive
        Decimal::ZERO,
        Decimal::ZERO,
        &spot_open,
        &perp_open,
    );

    // Expected: one BulkPost for spot (buy), one BulkPost for perp (sell).
    let (spot_posts, perp_posts) = requests.iter().fold((0_usize, 0_usize), |(s, p), r| match r {
        ExecutionRequest::Orderbook(OrderActions::BulkPost((acct, orders, _))) => {
            if acct.market_type == rengine_types::MarketType::Spot {
                (s + orders.len(), p)
            } else {
                (s, p + orders.len())
            }
        }
        _ => (s, p),
    });
    assert_eq!(spot_posts, 1, "one spot bid expected");
    assert_eq!(perp_posts, 1, "one perp ask expected");

    let spot_exec = MockExchangeBoundExecutor::new(harness.adapter.executor.clone(), spot_account());
    let perp_exec = MockExchangeBoundExecutor::new(harness.adapter.executor.clone(), perp_account());
    dispatch_against(&spot_exec, &perp_exec, requests).await?;
    let actions = harness.drain(Duration::from_millis(500)).await;
    assert_eq!(count_resting_posts(&actions), 2, "both orders should rest");

    // --- rengine state reflects both resting orders ---
    let spot_orders = harness.read_open_orders(&spot_book_key());
    let perp_orders = harness.read_open_orders(&perp_book_key());

    assert_eq!(spot_orders.len(), 1, "one resting spot order");
    assert_eq!(perp_orders.len(), 1, "one resting perp order");

    let spot_info = spot_orders.values().next().unwrap();
    assert_eq!(spot_info.side, Side::Bid, "farb buys spot");
    assert_eq!(spot_info.price, dec!(2999));
    assert_eq!(spot_info.size, dec!(0.0044));
    assert_eq!(spot_info.tif, TimeInForce::PostOnly);

    let perp_info = perp_orders.values().next().unwrap();
    assert_eq!(perp_info.side, Side::Ask, "farb shorts perp");
    assert_eq!(perp_info.price, dec!(3001));
    assert_eq!(perp_info.size, dec!(0.0044));
    assert_eq!(perp_info.tif, TimeInForce::PostOnly);

    // --- Second execute with the same state should be a no-op (orders already match target) ---
    let spot_open = harness.read_open_orders(&spot_book_key());
    let perp_open = harness.read_open_orders(&perp_book_key());
    let requests_noop = farb_execute(
        &spot_top,
        &perp_top,
        dec!(0.0002),
        Decimal::ZERO,
        Decimal::ZERO,
        &spot_open,
        &perp_open,
    );
    // reconcile_orders emits an empty `orders()` — no posts, no cancels.
    assert!(
        requests_noop.is_empty(),
        "farb should be stable on next run, got {requests_noop:?}"
    );

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn farb_zero_funding_emits_no_requests() -> Result<()> {
    let mut harness = Harness::start().await?;

    let spot_market = MockMarket {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MockMarketType::Spot,
    };
    let perp_market = MockMarket {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MockMarketType::Perp,
    };
    seed_two_sided_book(&harness.client, spot_market, dec!(2999), dec!(3001), "sm").await?;
    seed_two_sided_book(&harness.client, perp_market, dec!(2999), dec!(3001), "pm").await?;
    harness.drain(Duration::from_millis(300)).await;

    let spot_top = harness.read_top_book(&spot_venue_book_key()).unwrap();
    let perp_top = harness.read_top_book(&perp_venue_book_key()).unwrap();

    // funding == 0 triggers the early `return Ok((state, vec![]))` arm.
    let requests = farb_execute(
        &spot_top,
        &perp_top,
        Decimal::ZERO,
        Decimal::ZERO,
        Decimal::ZERO,
        &harness.read_open_orders(&spot_book_key()),
        &harness.read_open_orders(&perp_book_key()),
    );
    assert!(
        requests.is_empty(),
        "zero funding -> no requests, got {requests:?}"
    );

    // Sanity: no orders ever posted, no open orders in state.
    assert!(harness.read_open_orders(&spot_book_key()).is_empty());
    assert!(harness.read_open_orders(&perp_book_key()).is_empty());

    harness.stop().await;
    Ok(())
}

// Silence unused-import warnings for items referenced only conditionally.
#[allow(dead_code)]
fn _unused(_: Action) {}
