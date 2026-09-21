use super::*;
use mock_exchange::{
    client::ExchangeClient,
    types::{Balance, LatencyConfig, ModifyOrder},
};
use serde::Deserialize;
use tokio::time::{sleep, timeout};

#[derive(Clone, Copy, Debug)]
pub(super) enum Case {
    Happy,
    PartialCancel,
    Rejected,
    Reconnect,
    Taker,
    ShortReduceOnly,
    LongReduceOnly,
    RaceFillFirst,
    RaceCancelFirst,
    Fees,
    CleanupFailure,
}

fn fixture(spot: bool) -> TestMarket {
    if spot {
        TestMarket {
            market: mock_btc_usd_spot_market(),
            instrument: mock_btc_usd_spot_instrument(),
            key: mock_btc_usd_spot_book_key(),
        }
    } else {
        TestMarket {
            market: mock_eth_usdc_perp_market(),
            instrument: mock_eth_usdc_perp_instrument(),
            key: mock_eth_usdc_perp_book_key(),
        }
    }
}

macro_rules! case {
    ($name:ident, $spot:expr, $case:ident) => {
        #[tokio::test]
        async fn $name() -> Result<()> {
            run_case(fixture($spot), Case::$case).await
        }
    };
}
case!(spot_partial_fill_cancel, true, PartialCancel);
case!(perp_partial_fill_cancel, false, PartialCancel);
case!(spot_rejected_place_and_modify, true, Rejected);
case!(perp_rejected_place_and_modify, false, Rejected);
case!(spot_reconnect_recovers_missed_events, true, Reconnect);
case!(perp_reconnect_recovers_missed_events, false, Reconnect);
case!(spot_taker_sweeps_multiple_levels, true, Taker);
case!(perp_taker_sweeps_multiple_levels, false, Taker);
case!(perp_short_and_reduce_only, false, ShortReduceOnly);
case!(
    perp_long_reduce_only_and_realized_profit,
    false,
    LongReduceOnly
);
case!(spot_fill_wins_cancel_race, true, RaceFillFirst);
case!(perp_fill_wins_cancel_race, false, RaceFillFirst);
case!(spot_cancel_wins_fill_race, true, RaceCancelFirst);
case!(perp_cancel_wins_fill_race, false, RaceCancelFirst);
case!(spot_maker_taker_fees, true, Fees);
case!(perp_fees_and_realized_pnl, false, Fees);
case!(spot_cleanup_after_failure, true, CleanupFailure);
case!(perp_cleanup_after_failure, false, CleanupFailure);

fn wire(order: &OrderInfo) -> PlaceOrder {
    PlaceOrder {
        account: MOCK_TRADER.into(),
        side: mock_side(order.side),
        order_type: mock_exchange_adapter::conversions::order_type_to_mock(order),
        quantity: order.size,
        cloid: order.client_order_id.as_ref().map(ToString::to_string),
    }
}

async fn wallet(
    h: &EngineHarness,
    ws: &mut LifecycleWs,
    m: &TestMarket,
    base: Decimal,
    quote: Decimal,
    position: Decimal,
    entry: Decimal,
) -> Result<()> {
    ws.wait_for("settled wallet and position", |s| {
        s.balances
            .get(&m.market.quote)
            .is_some_and(|b| b.total == quote && b.locked.is_zero())
            && if m.is_spot() {
                s.balances
                    .get(&m.market.base)
                    .is_some_and(|b| b.total == base && b.locked.is_zero())
            } else {
                s.position
                    .as_ref()
                    .is_some_and(|p| p.size == position && p.entry_price == entry)
            }
    })
    .await?;
    #[derive(Deserialize)]
    struct AccountBalances {
        account_id: String,
        balances: Vec<Balance>,
    }
    let accounts: Vec<AccountBalances> = reqwest::Client::new()
        .get(format!("{}/accounts", h.http_base_url))
        .timeout(DEADLINE)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let account = accounts
        .iter()
        .find(|a| a.account_id == MOCK_TRADER)
        .context("HTTP account missing")?;
    ensure!(
        account
            .balances
            .iter()
            .any(|b| b.currency == m.market.quote && b.total == quote && b.locked.is_zero()),
        "HTTP quote balance disagrees with WS"
    );
    if m.is_spot() {
        ensure!(
            account
                .balances
                .iter()
                .any(|b| b.currency == m.market.base && b.total == base && b.locked.is_zero()),
            "HTTP base balance disagrees with WS"
        );
    }
    h.wait_for("settled Engine balances and position", DEADLINE, |s| {
        s.balances.get(&m.balance_key(&m.market.quote)) == Some(&quote)
            && if m.is_spot() {
                s.balances.get(&m.balance_key(&m.market.base)) == Some(&base)
            } else if position.is_zero() {
                !s.positions.contains_key(&m.key)
            } else {
                s.positions
                    .get(&m.key)
                    .is_some_and(|p| p.size == position && p.entry_price == entry)
            }
    })
    .await
}

async fn persisted(h: &EngineHarness, m: &TestMarket, count: usize, fees: Decimal) -> Result<()> {
    timeout(DEADLINE, async {
        loop {
            let trades = h.trades_repo.list_trades(m.key.account.clone()).await?;
            ensure!(
                trades.len() <= count,
                "duplicate persisted fills: {trades:?}"
            );
            if trades.len() == count {
                ensure!(
                    trades.iter().map(|t| t.fee).sum::<Decimal>() == fees,
                    "incorrect persisted fees"
                );
                ensure!(
                    trades
                        .iter()
                        .all(|t| t.fee_symbol.as_str() == m.market.quote),
                    "incorrect fee currency"
                );
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("waiting for persisted fills")?
}

async fn taker(
    h: &EngineHarness,
    ex: &dyn ExchangeExecution,
    ws: &mut LifecycleWs,
    m: &TestMarket,
    side: Side,
    size: Decimal,
    reduce: bool,
    cloid: &str,
) -> Result<u64> {
    let order = OrderInfo::new(
        side,
        dec!(0),
        size,
        if reduce {
            TimeInForce::ReduceOnly
        } else {
            TimeInForce::GoodUntilCancelled
        },
    )
    .with_order_type(rengine_types::OrderType::Market)
    .with_client_order_id(cloid.into());
    ex.post_orders(vec![(m.instrument.clone(), order)]).await?;
    ws.wait_for("all taker fills", |s| {
        s.trades
            .iter()
            .filter(|t| t.cloid.as_deref() == Some(cloid))
            .map(|t| t.size)
            .sum::<Decimal>()
            == size
    })
    .await?;
    let oid = ws
        .state
        .trades
        .iter()
        .find(|t| t.cloid.as_deref() == Some(cloid))
        .unwrap()
        .oid;
    assert_removed(h, ws, m, oid, OrderStatus::Filled).await?;
    Ok(oid)
}

pub(super) async fn scenario(
    h: &EngineHarness,
    ex: &dyn ExchangeExecution,
    m: &TestMarket,
    direct_ws: &str,
    gate: &ws_outage::WsOutage,
    case: Case,
) -> Result<()> {
    let mut ws = LifecycleWs::connect(direct_ws, MOCK_TRADER).await?;
    match case {
        Case::PartialCancel | Case::CleanupFailure => {
            let order = maker_order(Side::Bid, dec!(2999.5), dec!(1), "partial-cancel");
            ex.post_orders(vec![(m.instrument.clone(), order.clone())])
                .await?;
            let oid = assert_resting(h, &mut ws, m, &order, OrderStatus::New).await?;
            fill_maker(h, m, Side::Bid, dec!(0.4)).await?;
            let mut residual = order;
            residual.size = dec!(0.6);
            assert_resting(h, &mut ws, m, &residual, OrderStatus::Updated).await?;
            if matches!(case, Case::CleanupFailure) {
                anyhow::bail!("injected scenario failure");
            }
            // Correlation by client ID must survive a partial fill.
            ex.cancel_orders(vec![(
                m.instrument.clone(),
                OrderReference::ClientOrderId("partial-cancel".into()),
            )])
            .await?;
            assert_removed(h, &mut ws, m, oid, OrderStatus::Cancelled).await?;
            wallet(
                h,
                &mut ws,
                m,
                dec!(10.4),
                if m.is_spot() {
                    dec!(98800.2)
                } else {
                    dec!(100000)
                },
                dec!(0.4),
                dec!(2999.5),
            )
            .await?;
            // Also release base reservations after a partially filled sell.
            let sell = maker_order(Side::Ask, dec!(3000.5), dec!(0.4), "partial-sell");
            ex.post_orders(vec![(m.instrument.clone(), sell.clone())])
                .await?;
            let oid = assert_resting(h, &mut ws, m, &sell, OrderStatus::New).await?;
            fill_maker(h, m, Side::Ask, dec!(0.2)).await?;
            let mut residual = sell;
            residual.size = dec!(0.2);
            assert_resting(h, &mut ws, m, &residual, OrderStatus::Updated).await?;
            ex.cancel_orders(vec![(
                m.instrument.clone(),
                OrderReference::ExternalOrderId(oid.to_string().into()),
            )])
            .await?;
            assert_removed(h, &mut ws, m, oid, OrderStatus::Cancelled).await?;
            wallet(
                h,
                &mut ws,
                m,
                dec!(10.2),
                if m.is_spot() {
                    dec!(99400.3)
                } else {
                    dec!(100000.2)
                },
                dec!(0.2),
                dec!(2999.5),
            )
            .await?;
            persisted(h, m, 2, dec!(0)).await?;
        }
        Case::Rejected => rejected(h, ex, &mut ws, m).await?,
        Case::Taker => {
            for (side, price) in [(MockSide::Sell, dec!(3002)), (MockSide::Buy, dec!(2998))] {
                h.client
                    .place_order(
                        m.market.clone(),
                        PlaceOrder {
                            account: "maker".into(),
                            side,
                            order_type: OrderType::Limit {
                                price,
                                tif: MockTif::Gtc,
                            },
                            quantity: dec!(1),
                            cloid: None,
                        },
                    )
                    .await?;
            }
            taker(h, ex, &mut ws, m, Side::Bid, dec!(2), false, "sweep-buy").await?;
            wallet(
                h,
                &mut ws,
                m,
                dec!(12),
                if m.is_spot() {
                    dec!(93997)
                } else {
                    dec!(100000)
                },
                dec!(2),
                dec!(3001.5),
            )
            .await?;
            let buys: Vec<_> = ws
                .state
                .trades
                .iter()
                .filter(|t| t.cloid.as_deref() == Some("sweep-buy"))
                .map(|t| (t.price, t.size))
                .collect();
            ensure!(
                buys == vec![(dec!(3001), dec!(1)), (dec!(3002), dec!(1))],
                "wrong execution levels: {buys:?}"
            );
            taker(h, ex, &mut ws, m, Side::Ask, dec!(2), false, "sweep-sell").await?;
            let sells: Vec<_> = ws
                .state
                .trades
                .iter()
                .filter(|t| t.cloid.as_deref() == Some("sweep-sell"))
                .map(|t| (t.price, t.size))
                .collect();
            ensure!(
                sells == vec![(dec!(2999), dec!(1)), (dec!(2998), dec!(1))],
                "wrong sell levels: {sells:?}"
            );
            wallet(h, &mut ws, m, dec!(10), dec!(99994), dec!(0), dec!(0)).await?;
            persisted(h, m, 4, dec!(0)).await?;
        }
        Case::ShortReduceOnly => short_reduce(h, ex, &mut ws, m).await?,
        Case::LongReduceOnly => long_reduce(h, ex, &mut ws, m).await?,
        Case::Fees => fees(h, ex, &mut ws, m).await?,
        Case::Reconnect => reconnect(h, ex, &mut ws, m, gate).await?,
        Case::RaceFillFirst | Case::RaceCancelFirst => {
            race(h, ex, &mut ws, m, matches!(case, Case::RaceFillFirst)).await?
        }
        Case::Happy => unreachable!(),
    }
    Ok(())
}

async fn rejected(
    h: &EngineHarness,
    ex: &dyn ExchangeExecution,
    ws: &mut LifecycleWs,
    m: &TestMarket,
) -> Result<()> {
    let original = maker_order(Side::Bid, dec!(2000), dec!(1), "keep-original");
    ex.post_orders(vec![(m.instrument.clone(), original.clone())])
        .await?;
    let oid = assert_resting(h, ws, m, &original, OrderStatus::New).await?;
    for (price, size, reason) in [
        (dec!(2000), dec!(0), "quantity"),
        (dec!(2000), dec!(-1), "quantity"),
        (dec!(0), dec!(1), "price"),
        (dec!(-1), dec!(1), "price"),
        (dec!(2000), dec!(1000000), "balance"),
        (dec!(3001), dec!(1), "PostOnly"),
    ] {
        let reason = if reason == "balance" && !m.is_spot() {
            "pre-trade check"
        } else {
            reason
        };
        let invalid = maker_order(Side::Bid, price, size, "rejected");
        let error = h
            .client
            .place_order(m.market.clone(), wire(&invalid))
            .await
            .expect_err("invalid placement succeeded");
        ensure!(
            error.to_string().contains(reason),
            "wrong rejection: {error}"
        );
        let error = h
            .client
            .modify_order(ModifyOrder {
                order_id: oid,
                order: wire(&invalid),
            })
            .await
            .expect_err("invalid modify succeeded");
        ensure!(
            error.to_string().contains(reason),
            "wrong modify rejection: {error}"
        );
        ws.checkpoint().await?;
        assert_resting(h, ws, m, &original, OrderStatus::New).await?;
        ensure!(
            ws.state.trades.is_empty(),
            "rejected request generated trades"
        );
    }
    if m.is_spot() {
        let error = h
            .client
            .place_order(
                m.market.clone(),
                wire(&maker_order(
                    Side::Bid,
                    dec!(1000),
                    dec!(99),
                    "over-reserve",
                )),
            )
            .await
            .expect_err("overspent reserved balance");
        ensure!(
            error.to_string().contains("available balance"),
            "wrong reserve rejection"
        );
    }
    // Modify a valid order and cancel by client ID, exercising registry replacement.
    let changed = maker_order(Side::Bid, dec!(2100), dec!(0.5), "keep-original");
    ex.modify_orders(vec![(
        m.instrument.clone(),
        OrderReference::ExternalOrderId(oid.to_string().into()),
        changed.clone(),
    )])
    .await?;
    let oid = assert_resting(h, ws, m, &changed, OrderStatus::New).await?;
    ex.cancel_orders(vec![(
        m.instrument.clone(),
        OrderReference::ClientOrderId("keep-original".into()),
    )])
    .await?;
    assert_removed(h, ws, m, oid, OrderStatus::Cancelled).await?;
    assert_holdings(h, ws, m, Holdings::default(), false).await
}

async fn short_reduce(
    h: &EngineHarness,
    ex: &dyn ExchangeExecution,
    ws: &mut LifecycleWs,
    m: &TestMarket,
) -> Result<()> {
    taker(h, ex, ws, m, Side::Ask, dec!(1), false, "short-open").await?;
    wallet(h, ws, m, dec!(10), dec!(100000), dec!(-1), dec!(2999)).await?;
    for (side, quantity) in [(MockSide::Buy, dec!(2)), (MockSide::Sell, dec!(0.1))] {
        let error = h
            .client
            .place_order(
                m.market.clone(),
                PlaceOrder {
                    account: MOCK_TRADER.into(),
                    side,
                    order_type: OrderType::ReduceOnlyMarket,
                    quantity,
                    cloid: None,
                },
            )
            .await
            .expect_err("unsafe reduce-only accepted");
        ensure!(
            error.to_string().contains("reduce-only"),
            "wrong reduce-only rejection"
        );
    }
    // Resting reduce-only limits are explicitly unsupported, never silently GTC.
    let error = h
        .client
        .place_order(
            m.market.clone(),
            PlaceOrder {
                account: MOCK_TRADER.into(),
                side: MockSide::Buy,
                order_type: OrderType::Limit {
                    price: dec!(2900),
                    tif: MockTif::ReduceOnly,
                },
                quantity: dec!(1),
                cloid: None,
            },
        )
        .await
        .expect_err("resting reduce-only silently accepted");
    ensure!(
        error.to_string().contains("resting reduce-only"),
        "wrong resting rejection"
    );
    taker(h, ex, ws, m, Side::Bid, dec!(0.4), true, "short-reduce").await?;
    wallet(h, ws, m, dec!(10), dec!(99999.2), dec!(-0.6), dec!(2999)).await?;
    taker(h, ex, ws, m, Side::Bid, dec!(0.6), true, "short-close").await?;
    wallet(h, ws, m, dec!(10), dec!(99998), dec!(0), dec!(0)).await?;
    let error = h
        .client
        .place_order(
            m.market.clone(),
            PlaceOrder {
                account: MOCK_TRADER.into(),
                side: MockSide::Buy,
                order_type: OrderType::ReduceOnlyMarket,
                quantity: dec!(0.1),
                cloid: None,
            },
        )
        .await
        .expect_err("reduce-only opened from flat");
    ensure!(
        error.to_string().contains("reduce-only"),
        "wrong flat rejection"
    );
    persisted(h, m, 3, dec!(0)).await
}

async fn fees(
    h: &EngineHarness,
    ex: &dyn ExchangeExecution,
    ws: &mut LifecycleWs,
    m: &TestMarket,
) -> Result<()> {
    let order = maker_order(Side::Bid, dec!(2999.5), dec!(1), "fee-maker");
    ex.post_orders(vec![(m.instrument.clone(), order.clone())])
        .await?;
    let oid = assert_resting(h, ws, m, &order, OrderStatus::New).await?;
    fill_maker(h, m, Side::Bid, dec!(1)).await?;
    assert_removed(h, ws, m, oid, OrderStatus::Filled).await?;
    wallet(
        h,
        ws,
        m,
        dec!(11),
        if m.is_spot() {
            dec!(96997.5005)
        } else {
            dec!(99997.0005)
        },
        dec!(1),
        dec!(2999.5),
    )
    .await?;
    taker(h, ex, ws, m, Side::Ask, dec!(0.4), false, "fee-close-part").await?;
    wallet(
        h,
        ws,
        m,
        dec!(10.6),
        if m.is_spot() {
            dec!(98194.7013)
        } else {
            dec!(99994.4013)
        },
        dec!(0.6),
        dec!(2999.5),
    )
    .await?;
    taker(h, ex, ws, m, Side::Ask, dec!(0.6), false, "fee-close-rest").await?;
    wallet(h, ws, m, dec!(10), dec!(99990.5025), dec!(0), dec!(0)).await?;
    ensure!(
        ws.state.trades.iter().map(|t| t.fee).sum::<Decimal>() == dec!(8.9975),
        "incorrect wire fees"
    );
    persisted(h, m, 3, dec!(8.9975)).await
}

async fn long_reduce(
    h: &EngineHarness,
    ex: &dyn ExchangeExecution,
    ws: &mut LifecycleWs,
    m: &TestMarket,
) -> Result<()> {
    taker(h, ex, ws, m, Side::Bid, dec!(1), false, "long-open").await?;
    wallet(h, ws, m, dec!(10), dec!(100000), dec!(1), dec!(3001)).await?;
    for (side, quantity) in [(MockSide::Sell, dec!(2)), (MockSide::Buy, dec!(0.1))] {
        let error = h
            .client
            .place_order(
                m.market.clone(),
                PlaceOrder {
                    account: MOCK_TRADER.into(),
                    side,
                    order_type: OrderType::ReduceOnlyMarket,
                    quantity,
                    cloid: None,
                },
            )
            .await
            .expect_err("unsafe long reduce-only accepted");
        ensure!(
            error.to_string().contains("reduce-only"),
            "wrong reduce-only rejection"
        );
    }
    for (side, price) in [(MockSide::Sell, dec!(3005)), (MockSide::Buy, dec!(3003))] {
        h.client
            .place_order(
                m.market.clone(),
                PlaceOrder {
                    account: "maker".into(),
                    side,
                    order_type: OrderType::Limit {
                        price,
                        tif: MockTif::Gtc,
                    },
                    quantity: dec!(1),
                    cloid: None,
                },
            )
            .await?;
    }
    taker(h, ex, ws, m, Side::Ask, dec!(0.4), true, "long-reduce").await?;
    wallet(h, ws, m, dec!(10), dec!(100000.8), dec!(0.6), dec!(3001)).await?;
    // The supported reduce-only limit path executes fully now, with no residual.
    // Its notional exceeds collateral: reducing risk must still be allowed.
    h.client
        .set_balance(&m.market.quote, MOCK_TRADER, dec!(200))
        .await?;
    let close = OrderInfo::new(Side::Ask, dec!(3003), dec!(0.6), TimeInForce::ReduceOnly)
        .with_client_order_id("long-close-limit".into());
    ex.post_orders(vec![(m.instrument.clone(), close)]).await?;
    ws.wait_for("reduce-only limit fill", |s| {
        s.trades.iter().any(|t| {
            t.cloid.as_deref() == Some("long-close-limit")
                && t.size == dec!(0.6)
                && t.price == dec!(3003)
        })
    })
    .await?;
    let oid = ws
        .state
        .trades
        .iter()
        .find(|t| t.cloid.as_deref() == Some("long-close-limit"))
        .unwrap()
        .oid;
    assert_removed(h, ws, m, oid, OrderStatus::Filled).await?;
    wallet(h, ws, m, dec!(10), dec!(201.2), dec!(0), dec!(0)).await?;
    persisted(h, m, 3, dec!(0)).await
}

async fn reconnect(
    h: &EngineHarness,
    ex: &dyn ExchangeExecution,
    ws: &mut LifecycleWs,
    m: &TestMarket,
    gate: &ws_outage::WsOutage,
) -> Result<()> {
    let order = maker_order(Side::Bid, dec!(2999.5), dec!(1), "gap-fill");
    ex.post_orders(vec![(m.instrument.clone(), order.clone())])
        .await?;
    let fill_id = assert_resting(h, ws, m, &order, OrderStatus::New).await?;
    fill_maker(h, m, Side::Bid, dec!(0.4)).await?;
    let mut residual = order;
    residual.size = dec!(0.6);
    assert_resting(h, ws, m, &residual, OrderStatus::Updated).await?;
    persisted(h, m, 1, dec!(0)).await?;
    let cancel_id = h
        .client
        .place_order(
            m.market.clone(),
            wire(&maker_order(Side::Ask, dec!(4000), dec!(1), "gap-cancel")),
        )
        .await?;
    let survive_id = h
        .client
        .place_order(
            m.market.clone(),
            wire(&maker_order(Side::Ask, dec!(4100), dec!(1), "gap-survive")),
        )
        .await?;
    h.wait_for("three orders before outage", DEADLINE, |s| {
        s.open_orders.get(&m.key).is_some_and(|o| o.len() == 3)
    })
    .await?;
    gate.set_paused(true).await?;
    fill_maker(h, m, Side::Bid, dec!(0.6)).await?;
    h.client.cancel_order(MOCK_TRADER, cancel_id).await?;
    ensure!(
        h.read_open_orders(&m.key)
            .contains_key(&fill_id.to_string()),
        "outage did not isolate Engine"
    );
    gate.set_paused(false).await?;
    h.wait_for("reconnected order snapshot", DEADLINE, |s| {
        s.open_orders
            .get(&m.key)
            .is_some_and(|o| o.len() == 1 && o.contains_key(&survive_id.to_string()))
    })
    .await?;
    persisted(h, m, 2, dec!(0)).await?;
    // Reconnect again with no new fills. A changed collateral snapshot is a
    // positive barrier proving the new connection replayed its history.
    gate.set_paused(true).await?;
    let quote = if m.is_spot() {
        dec!(97001.5)
    } else {
        dec!(100001)
    };
    h.client
        .set_balance(&m.market.quote, MOCK_TRADER, quote)
        .await?;
    gate.set_paused(false).await?;
    h.wait_for("second reconnect snapshot barrier", DEADLINE, |s| {
        s.balances.get(&m.balance_key(&m.market.quote)) == Some(&quote)
    })
    .await?;
    persisted(h, m, 2, dec!(0)).await?;
    h.client.cancel_order(MOCK_TRADER, survive_id).await?;
    // Raw direct observer also saw the fill/cancel events while Engine was offline.
    assert_removed(h, ws, m, survive_id, OrderStatus::Cancelled).await?;
    wallet(h, ws, m, dec!(11), quote, dec!(1), dec!(2999.5)).await?;
    ensure!(ws.state.trades.len() == 2, "unexpected duplicate raw fills");
    Ok(())
}

async fn race(
    h: &EngineHarness,
    ex: &dyn ExchangeExecution,
    ws: &mut LifecycleWs,
    m: &TestMarket,
    fill_first: bool,
) -> Result<()> {
    let order = maker_order(Side::Bid, dec!(2999.5), dec!(1), "race-order");
    ex.post_orders(vec![(m.instrument.clone(), order.clone())])
        .await?;
    let oid = assert_resting(h, ws, m, &order, OrderStatus::New).await?;
    h.client
        .set_latency(&LatencyConfig {
            http_latency: Duration::from_millis(500),
            ws_latency: Duration::ZERO,
        })
        .await?;
    let client = ExchangeClient::new(h.http_base_url.clone());
    let market = m.market.clone();
    let first = tokio::spawn(async move {
        if fill_first {
            client
                .place_order(
                    market,
                    PlaceOrder {
                        account: COUNTERPARTY.into(),
                        side: MockSide::Sell,
                        order_type: OrderType::Market,
                        quantity: dec!(1),
                        cloid: None,
                    },
                )
                .await
                .map(|_| ())
        } else {
            client.cancel_order(MOCK_TRADER, oid).await
        }
    });
    ws.wait_for("first mutation while its HTTP response is delayed", |s| {
        s.last_orders.get(&oid).is_some_and(|o| {
            o.status
                == if fill_first {
                    OrderStatus::Filled
                } else {
                    OrderStatus::Cancelled
                }
        })
    })
    .await?;
    ensure!(!first.is_finished(), "race requests did not overlap");
    if fill_first {
        let error = h
            .client
            .cancel_order(MOCK_TRADER, oid)
            .await
            .expect_err("cancelled an already filled order");
        ensure!(
            error.to_string().contains("404"),
            "unexpected cancel race error: {error}"
        );
    } else {
        fill_maker(h, m, Side::Bid, dec!(1)).await?;
    }
    first.await??;
    h.client.set_latency(&LatencyConfig::default()).await?;
    assert_removed(
        h,
        ws,
        m,
        oid,
        if fill_first {
            OrderStatus::Filled
        } else {
            OrderStatus::Cancelled
        },
    )
    .await?;
    if fill_first {
        wallet(
            h,
            ws,
            m,
            dec!(11),
            if m.is_spot() {
                dec!(97000.5)
            } else {
                dec!(100000)
            },
            dec!(1),
            dec!(2999.5),
        )
        .await?;
        persisted(h, m, 1, dec!(0)).await?;
    } else {
        ws.checkpoint().await?;
        assert_holdings(h, ws, m, Holdings::default(), false).await?;
        ensure!(ws.state.trades.is_empty(), "cancelled order filled");
        persisted(h, m, 0, dec!(0)).await?;
    }
    Ok(())
}

pub(super) async fn cleanup(h: &EngineHarness, m: &TestMarket, direct_ws: &str) -> Result<()> {
    h.client.set_latency(&LatencyConfig::default()).await?;
    for order in h.client.get_open_orders(&m.market, MOCK_TRADER).await? {
        h.client.cancel_order(MOCK_TRADER, order.id).await?;
    }
    let snapshot = LifecycleWs::connect(direct_ws, MOCK_TRADER).await?;
    let exposure = if m.is_spot() {
        snapshot
            .state
            .balances
            .get(&m.market.base)
            .map(|b| b.total)
            .unwrap_or_default()
            - dec!(10)
    } else {
        snapshot
            .state
            .position
            .as_ref()
            .map(|p| p.size)
            .unwrap_or_default()
    };
    if !exposure.is_zero() {
        // Supply cleanup liquidity from a separate disposable account; never
        // cancel the original liquidity provider's orders.
        let liquidity = "lifecycle-cleanup-liquidity";
        h.client
            .set_balance(&m.market.quote, liquidity, dec!(1000000))
            .await?;
        h.client
            .set_balance(&m.market.base, liquidity, dec!(100))
            .await?;
        h.client
            .place_order(
                m.market.clone(),
                PlaceOrder {
                    account: liquidity.into(),
                    side: if exposure > dec!(0) {
                        MockSide::Buy
                    } else {
                        MockSide::Sell
                    },
                    order_type: OrderType::Limit {
                        price: if exposure > dec!(0) {
                            dec!(2999)
                        } else {
                            dec!(3001)
                        },
                        tif: MockTif::Gtc,
                    },
                    quantity: exposure.abs(),
                    cloid: Some("cleanup-liquidity".into()),
                },
            )
            .await?;
        h.client
            .place_order(
                m.market.clone(),
                PlaceOrder {
                    account: MOCK_TRADER.into(),
                    side: if exposure > dec!(0) {
                        MockSide::Sell
                    } else {
                        MockSide::Buy
                    },
                    order_type: if m.is_spot() {
                        OrderType::Market
                    } else {
                        OrderType::ReduceOnlyMarket
                    },
                    quantity: exposure.abs(),
                    cloid: Some("test-cleanup".into()),
                },
            )
            .await?;
        for order in h.client.get_open_orders(&m.market, liquidity).await? {
            h.client.cancel_order(liquidity, order.id).await?;
        }
    }
    let fresh = LifecycleWs::connect(direct_ws, MOCK_TRADER).await?;
    ensure!(fresh.state.open_orders.is_empty(), "cleanup left WS orders");
    ensure!(
        h.client
            .get_open_orders(&m.market, MOCK_TRADER)
            .await?
            .is_empty(),
        "cleanup left HTTP orders"
    );
    if m.is_spot() {
        ensure!(
            fresh.state.balances[&m.market.base].total == dec!(10),
            "cleanup left spot exposure"
        );
    } else {
        ensure!(
            fresh
                .state
                .position
                .as_ref()
                .is_none_or(|p| p.size.is_zero()),
            "cleanup left perp exposure"
        );
    }
    Ok(())
}
