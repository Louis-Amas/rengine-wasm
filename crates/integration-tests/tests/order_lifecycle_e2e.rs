//! Order lifecycle contract through the real executor, HTTP, WS, and Engine.
//!
//! Run: cargo test -p integration-tests --test order_lifecycle_e2e
//! No WASM artifacts, credentials, or external exchange are needed. Both market
//! types run the same scenario. Order submission uses ExchangeExecution (also
//! implemented by real venues); funding and deterministic counterparty fills
//! are isolated mock fixtures. A live venue will need its own observation and
//! fill driver, account/instrument sizing, and explicit opt-in.

#[path = "support/lifecycle_edges.rs"]
mod lifecycle_edges;
#[path = "support/lifecycle_ws.rs"]
mod lifecycle_ws;
#[path = "support/ws_outage.rs"]
mod ws_outage;

use anyhow::{ensure, Context, Result};
use integration_tests::{
    init_tracing, mock_btc_usd_spot_book_key, mock_btc_usd_spot_instrument,
    mock_btc_usd_spot_market, mock_eth_usdc_perp_book_key, mock_eth_usdc_perp_instrument,
    mock_eth_usdc_perp_market, mock_mapping_inner, seed::seed_two_sided_book, EngineHarness,
    PreEngineHarness, MOCK_TRADER,
};
use lifecycle_ws::LifecycleWs;
use mock_exchange::types::{
    Market, MarketType, OrderStatus, OrderType, PlaceOrder, Side as MockSide,
    TimeInForce as MockTif,
};
use mock_exchange_adapter::SubscriptionSpec;
use rengine_interfaces::ExchangeExecution;
use rengine_types::{
    BalanceKey, BookKey, Instrument, OrderInfo, OrderReference, Side, TimeInForce,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::Duration;

const DEADLINE: Duration = Duration::from_secs(5);
const COUNTERPARTY: &str = "lifecycle-counterparty";

struct TestMarket {
    market: Market,
    instrument: Instrument,
    key: BookKey,
}

impl TestMarket {
    fn is_spot(&self) -> bool {
        self.market.market_type == MarketType::Spot
    }

    fn balance_key(&self, symbol: &str) -> BalanceKey {
        BalanceKey {
            account: self.key.account.clone(),
            symbol: symbol.into(),
        }
    }
}

fn maker_order(side: Side, price: Decimal, size: Decimal, cloid: &str) -> OrderInfo {
    OrderInfo::new(side, price, size, TimeInForce::PostOnly).with_client_order_id(cloid.into())
}

fn mock_side(side: Side) -> MockSide {
    match side {
        Side::Bid => MockSide::Buy,
        Side::Ask => MockSide::Sell,
    }
}

/// Require agreement between raw WS, HTTP, and the state strategies read.
/// Do not HTTP-sync Engine state first: that would hide broken WS handling.
async fn assert_resting(
    harness: &EngineHarness,
    ws: &mut LifecycleWs,
    market: &TestMarket,
    expected: &OrderInfo,
    status: OrderStatus,
) -> Result<u64> {
    let orders = harness
        .client
        .get_open_orders(&market.market, MOCK_TRADER)
        .await?;
    ensure!(orders.len() == 1, "expected one HTTP order, got {orders:?}");
    let order = &orders[0];
    ensure!(order.side == mock_side(expected.side), "wrong HTTP side");
    ensure!(
        order.size == expected.size,
        "wrong HTTP remaining size: {order:?}"
    );
    ensure!(
        order.order_type
            == OrderType::Limit {
                price: expected.price,
                tif: MockTif::PostOnly
            },
        "wrong HTTP price or time-in-force: {order:?}"
    );
    ensure!(
        order.cloid.as_deref() == expected.client_order_id.as_ref().map(|id| id.as_str()),
        "wrong HTTP client order ID"
    );
    let oid = order.id;
    ws.wait_for("resting order with correct fields", |s| {
        s.open_orders.len() == 1
            && s.open_orders.get(&oid).is_some_and(|o| {
                o.status == status
                    && o.coin == market.market.to_string()
                    && o.side == mock_side(expected.side)
                    && o.price == expected.price
                    && o.size == expected.size
                    && o.tif == MockTif::PostOnly
                    && o.cloid == order.cloid
            })
    })
    .await?;
    harness
        .wait_for("resting order in Engine state", DEADLINE, |s| {
            s.open_orders.get(&market.key).is_some_and(|orders| {
                orders.len() == 1 && orders.get(&oid.to_string()) == Some(expected)
            })
        })
        .await?;
    Ok(oid)
}

async fn assert_removed(
    harness: &EngineHarness,
    ws: &mut LifecycleWs,
    market: &TestMarket,
    oid: u64,
    status: OrderStatus,
) -> Result<()> {
    ws.wait_for("terminal order event and removal from WS view", |s| {
        s.open_orders.is_empty()
            && s.last_orders.get(&oid).is_some_and(|o| {
                o.status == status && (status != OrderStatus::Filled || o.size.is_zero())
            })
    })
    .await?;
    let orders = harness
        .client
        .get_open_orders(&market.market, MOCK_TRADER)
        .await?;
    ensure!(
        orders.is_empty(),
        "terminal order remains in HTTP: {orders:?}"
    );
    harness
        .wait_for("terminal order removed from Engine state", DEADLINE, |s| {
            s.open_orders
                .get(&market.key)
                .is_none_or(|orders| orders.is_empty())
        })
        .await
}

#[derive(Clone, Copy)]
struct Holdings {
    base: Decimal,
    quote: Decimal,
    base_locked: Decimal,
    quote_locked: Decimal,
    position: Decimal,
}

impl Default for Holdings {
    fn default() -> Self {
        Self {
            base: dec!(10),
            quote: dec!(100_000),
            base_locked: dec!(0),
            quote_locked: dec!(0),
            position: dec!(0),
        }
    }
}

async fn assert_holdings(
    harness: &EngineHarness,
    ws: &mut LifecycleWs,
    market: &TestMarket,
    expected: Holdings,
    require_position_event: bool,
) -> Result<()> {
    if market.is_spot() {
        ws.wait_for("spot totals and locked balances", |s| {
            s.balances
                .get(&market.market.base)
                .is_some_and(|b| b.total == expected.base && b.locked == expected.base_locked)
                && s.balances
                    .get(&market.market.quote)
                    .is_some_and(|b| b.total == expected.quote && b.locked == expected.quote_locked)
        })
        .await?;
        let base = market.balance_key(&market.market.base);
        let quote = market.balance_key(&market.market.quote);
        harness
            .wait_for("spot available balances in Engine state", DEADLINE, |s| {
                s.balances.get(&base) == Some(&(expected.base - expected.base_locked))
                    && s.balances.get(&quote) == Some(&(expected.quote - expected.quote_locked))
                    && !s.positions.contains_key(&market.key)
            })
            .await?;
    } else {
        let entry = if expected.position.is_zero() {
            dec!(0)
        } else {
            dec!(2999.5)
        };
        ws.wait_for("perp position size and entry price", |s| {
            s.position.as_ref().map_or(
                !require_position_event && expected.position.is_zero(),
                |p| {
                    p.market == market.market
                        && p.size == expected.position
                        && p.entry_price == entry
                },
            )
        })
        .await?;
        harness
            .wait_for(
                "perp position in Engine state (deleted when flat)",
                DEADLINE,
                |s| {
                    if expected.position.is_zero() {
                        !s.positions.contains_key(&market.key)
                    } else {
                        s.positions
                            .get(&market.key)
                            .is_some_and(|p| p.size == expected.position && p.entry_price == entry)
                    }
                },
            )
            .await?;
    }
    Ok(())
}

/// The counterparty is deliberately a separate, funded mock account. The
/// trader's post-only order is observed resting before any fill is induced.
async fn fill_maker(
    harness: &EngineHarness,
    market: &TestMarket,
    maker_side: Side,
    quantity: Decimal,
) -> Result<()> {
    harness
        .client
        .place_order(
            market.market.clone(),
            PlaceOrder {
                account: COUNTERPARTY.into(),
                side: mock_side(maker_side).reverse(),
                order_type: OrderType::Market,
                quantity,
                cloid: None,
            },
        )
        .await?;
    ensure!(
        harness
            .client
            .get_open_orders(&market.market, COUNTERPARTY)
            .await?
            .is_empty(),
        "filled counterparty order remains in HTTP"
    );
    Ok(())
}

async fn scenario(
    harness: &EngineHarness,
    executor: &dyn ExchangeExecution,
    market: &TestMarket,
) -> Result<()> {
    let mut ws = LifecycleWs::connect(&harness.ws_url, MOCK_TRADER).await?;
    let mut holdings = Holdings::default();
    assert_holdings(harness, &mut ws, market, holdings, false).await?;
    let book = harness.client.get_orderbook(&market.market).await?;
    ensure!(
        book.levels[0][0].price == dec!(2999) && book.levels[1][0].price == dec!(3001),
        "expected seeded mid of 3000"
    );

    // Exercise both sides far from mid, change both price AND quantity, then
    // cancel. Every stage must agree across HTTP, raw WS, and Engine state.
    for (side, initial_price, modified_price, cloid) in [
        (Side::Bid, dec!(2000), dec!(2100), "lifecycle-far-bid"),
        (Side::Ask, dec!(4000), dec!(3900), "lifecycle-far-ask"),
    ] {
        let initial = maker_order(side, initial_price, dec!(1), cloid);
        executor
            .post_orders(vec![(market.instrument.clone(), initial.clone())])
            .await?;
        let oid = assert_resting(harness, &mut ws, market, &initial, OrderStatus::New).await?;
        if side == Side::Bid {
            holdings.quote_locked = initial_price;
        } else {
            holdings.base_locked = dec!(1);
        }
        assert_holdings(harness, &mut ws, market, holdings, false).await?;

        let modified = maker_order(side, modified_price, dec!(0.5), cloid);
        executor
            .modify_orders(vec![(
                market.instrument.clone(),
                OrderReference::ExternalOrderId(oid.to_string().into()),
                modified.clone(),
            )])
            .await?;
        // Do not assume modification preserves IDs on every venue.
        let modified_oid =
            assert_resting(harness, &mut ws, market, &modified, OrderStatus::New).await?;
        if side == Side::Bid {
            holdings.quote_locked = modified_price * dec!(0.5);
        } else {
            holdings.base_locked = dec!(0.5);
        }
        assert_holdings(harness, &mut ws, market, holdings, false).await?;
        executor
            .cancel_orders(vec![(
                market.instrument.clone(),
                OrderReference::ExternalOrderId(modified_oid.to_string().into()),
            )])
            .await?;
        assert_removed(
            harness,
            &mut ws,
            market,
            modified_oid,
            OrderStatus::Cancelled,
        )
        .await?;
        holdings.base_locked = dec!(0);
        holdings.quote_locked = dec!(0);
        assert_holdings(harness, &mut ws, market, holdings, false).await?;
        ensure!(
            ws.state.trades.is_empty(),
            "far-away orders unexpectedly filled"
        );
    }

    // Buy as maker, then sell as maker to close. Partial fills must keep the
    // residual order; full fills must remove it. Perps must return to flat.
    for (side, price, cloid) in [
        (Side::Bid, dec!(2999.5), "lifecycle-maker-buy"),
        (Side::Ask, dec!(3000.5), "lifecycle-maker-sell"),
    ] {
        let order = maker_order(side, price, dec!(1), cloid);
        executor
            .post_orders(vec![(market.instrument.clone(), order.clone())])
            .await?;
        let oid = assert_resting(harness, &mut ws, market, &order, OrderStatus::New).await?;
        if side == Side::Bid {
            holdings.quote_locked = price;
        } else {
            holdings.base_locked = dec!(1);
        }
        assert_holdings(harness, &mut ws, market, holdings, side == Side::Ask).await?;
        let mut remaining = dec!(1);
        for quantity in [dec!(0.4), dec!(0.6)] {
            fill_maker(harness, market, side, quantity).await?;
            remaining -= quantity;
            if side == Side::Bid {
                holdings.base += quantity;
                holdings.quote -= price * quantity;
                holdings.quote_locked = price * remaining;
                holdings.position += quantity;
            } else {
                holdings.base -= quantity;
                holdings.quote += price * quantity;
                holdings.base_locked = remaining;
                holdings.position -= quantity;
            }
            ws.wait_for("maker trade with cumulative filled quantity", |s| {
                s.trades
                    .iter()
                    .filter(|t| {
                        t.oid == oid
                            && t.coin == market.market.to_string()
                            && t.side == mock_side(side)
                            && t.price == price
                            && t.cloid.as_deref() == Some(cloid)
                    })
                    .map(|t| t.size)
                    .sum::<Decimal>()
                    == dec!(1) - remaining
            })
            .await?;
            if remaining.is_zero() {
                assert_removed(harness, &mut ws, market, oid, OrderStatus::Filled).await?;
            } else {
                let mut residual = order.clone();
                residual.size = remaining;
                let residual_oid =
                    assert_resting(harness, &mut ws, market, &residual, OrderStatus::Updated)
                        .await?;
                ensure!(residual_oid == oid, "partial fill changed order ID");
                ensure!(
                    ws.state.open_orders[&oid].original_size == dec!(1),
                    "original size lost"
                );
            }
            assert_holdings(harness, &mut ws, market, holdings, true).await?;
        }
    }

    ensure!(
        ws.state.trades.len() == 4,
        "missing or duplicate fills: {:?}",
        ws.state.trades
    );
    // A fresh subscriber must not resurrect cancelled or filled orders.
    let mut fresh = LifecycleWs::connect(&harness.ws_url, MOCK_TRADER).await?;
    ensure!(
        fresh.state.open_orders.is_empty(),
        "ghost orders in fresh WS snapshot"
    );
    assert_holdings(harness, &mut fresh, market, holdings, false).await?;
    ensure!(
        harness
            .client
            .get_open_orders(&market.market, MOCK_TRADER)
            .await?
            .is_empty(),
        "ghost orders in final HTTP snapshot"
    );
    ensure!(
        harness
            .client
            .get_open_orders(&market.market, "maker")
            .await?
            .len()
            == 2,
        "lifecycle affected unrelated liquidity provider orders"
    );
    Ok(())
}

async fn run(market: TestMarket) -> Result<()> {
    run_case(market, lifecycle_edges::Case::Happy).await
}

async fn run_case(market: TestMarket, case: lifecycle_edges::Case) -> Result<()> {
    use futures_util::FutureExt;
    init_tracing();
    let mut config = mock_exchange::types::ExchangeConfig::default();
    if matches!(case, lifecycle_edges::Case::Fees) {
        config.fees = mock_exchange::types::FeeSchedule {
            maker: dec!(0.001),
            taker: dec!(0.002),
        };
    }
    let mut pre = PreEngineHarness::boot_with_config(mock_mapping_inner(), config).await?;
    let direct_ws = pre.ws_url.clone();
    let gate = ws_outage::WsOutage::new(&direct_ws).await?;
    pre.ws_url = gate.url.clone();
    seed_two_sided_book(
        &pre.client,
        market.market.clone(),
        &market.market.base,
        &market.market.quote,
        dec!(2999),
        dec!(3001),
    )
    .await?;
    for account in [MOCK_TRADER, COUNTERPARTY] {
        pre.client
            .set_balance(&market.market.quote, account, dec!(100_000))
            .await?;
        if market.is_spot() {
            pre.client
                .set_balance(&market.market.base, account, dec!(10))
                .await?;
        }
    }
    let harness = pre
        .start_engine(
            vec![SubscriptionSpec {
                account: market.key.account.clone(),
                instruments: vec![market.instrument.clone()],
            }],
            &[],
        )
        .await?;
    let executor = harness.bound_executor(market.key.account.clone());
    let result = std::panic::AssertUnwindSafe(async {
        if matches!(case, lifecycle_edges::Case::Happy) {
            scenario(&harness, &executor, &market).await
        } else {
            lifecycle_edges::scenario(&harness, &executor, &market, &direct_ws, &gate, case).await
        }
    })
    .catch_unwind()
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("scenario panicked")));
    // Dedicated local accounts: cancel their remaining test orders and flatten
    // exposure even after a failed assertion or panic. Never cancel other accounts.
    gate.set_paused(false).await?;
    let cleanup = lifecycle_edges::cleanup(&harness, &market, &direct_ws).await;
    harness.adapter.ws_handle.abort();
    harness.stop().await;
    cleanup.context("test account cleanup")?;
    if matches!(case, lifecycle_edges::Case::CleanupFailure) {
        ensure!(
            result
                .as_ref()
                .err()
                .is_some_and(|e| e.to_string() == "injected scenario failure"),
            "expected injected failure, got {result:?}"
        );
        Ok(())
    } else {
        result.with_context(|| format!("{} {case:?}", market.market))
    }
}

#[tokio::test]
async fn spot_order_lifecycle_http_ws_and_engine() -> Result<()> {
    run(TestMarket {
        market: mock_btc_usd_spot_market(),
        instrument: mock_btc_usd_spot_instrument(),
        key: mock_btc_usd_spot_book_key(),
    })
    .await
}

#[tokio::test]
async fn perp_order_lifecycle_http_ws_and_engine() -> Result<()> {
    run(TestMarket {
        market: mock_eth_usdc_perp_market(),
        instrument: mock_eth_usdc_perp_instrument(),
        key: mock_eth_usdc_perp_book_key(),
    })
    .await
}
