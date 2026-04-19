//! Adapter-level end-to-end: boots the real rengine `Engine` with no
//! strategies loaded, drives orders/cancels/fills on a `MockExchange` through
//! the adapter's `ExchangeExecution` impl, and asserts the *engine's own*
//! `State` reflects balances, resting orders, fills, exposure, and perp
//! positions. No hand-rolled replayer — the real engine owns state mutation.

use anyhow::Result;
use integration_tests::{
    init_tracing, mock_account, mock_btc_usd_spot_book_key, mock_btc_usd_spot_instrument,
    mock_btc_usd_spot_market, mock_eth_usdc_perp_book_key, mock_eth_usdc_perp_instrument,
    mock_eth_usdc_perp_market, mock_mapping_inner, EngineHarness, PreEngineHarness, MOCK_TRADER,
};
use mock_exchange::place_limit;
use mock_exchange_adapter::SubscriptionSpec;
use rengine_interfaces::ExchangeExecution;
use rengine_types::{BalanceKey, MarketType, OrderInfo, OrderReference, Side, Symbol, TimeInForce};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::Duration;

async fn start_harness() -> Result<EngineHarness> {
    let pre = PreEngineHarness::boot(mock_mapping_inner()).await?;
    let subscriptions = vec![
        SubscriptionSpec {
            account: mock_account(MarketType::Spot),
            instruments: vec![mock_btc_usd_spot_instrument()],
        },
        SubscriptionSpec {
            account: mock_account(MarketType::Perp),
            instruments: vec![mock_eth_usdc_perp_instrument()],
        },
    ];
    pre.start_engine(subscriptions, &[]).await
}

#[tokio::test]
async fn engine_state_reflects_spot_fill_from_adapter() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    harness.client.set_balance("BTC", "maker", dec!(5)).await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Sell,
        "maker",
        dec!(30_000),
        dec!(1);
        tif = Gtc
    )
    .await?;
    harness
        .client
        .set_balance("USD", MOCK_TRADER, dec!(60_000))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));
    let market_buy = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(0.4),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), market_buy)])
        .await?;

    let spot_account = mock_account(MarketType::Spot);
    let btc_key = BalanceKey {
        account: spot_account.clone(),
        symbol: Symbol::from("BTC"),
    };
    let usd_key = BalanceKey {
        account: spot_account,
        symbol: Symbol::from("USD"),
    };
    harness
        .wait_for("fill reflected in state", Duration::from_secs(2), |state| {
            state.balances.get(&btc_key).copied() == Some(dec!(0.4))
                && state.balances.get(&usd_key).copied() == Some(dec!(48_000))
        })
        .await?;

    let open = harness.read_open_orders(&mock_btc_usd_spot_book_key());
    assert!(
        open.is_empty(),
        "no resting order after market fill: {open:?}"
    );

    // Trades drive `Action::RecordTrades`, which feeds `TradesExposure` and
    // publishes deltas into `spot_exposures`.
    harness
        .wait_for(
            "spot_exposures reflect the fill",
            Duration::from_secs(2),
            |state| {
                state.spot_exposures.get(&btc_key).copied() == Some(dec!(0.4))
                    && state.spot_exposures.get(&usd_key).copied() == Some(dec!(-12_000))
            },
        )
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn engine_state_reflects_spot_exposure_across_buy_then_sell() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    harness.client.set_balance("BTC", "maker", dec!(10)).await?;
    harness
        .client
        .set_balance("USD", "maker", dec!(1_000_000))
        .await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Sell,
        "maker",
        dec!(30_000),
        dec!(1);
        tif = Gtc
    )
    .await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Buy,
        "maker",
        dec!(28_000),
        dec!(1);
        tif = Gtc
    )
    .await?;

    harness
        .client
        .set_balance("USD", MOCK_TRADER, dec!(100_000))
        .await?;
    harness
        .client
        .set_balance("BTC", MOCK_TRADER, dec!(1))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));
    let buy = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(0.5),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), buy)])
        .await?;

    let btc_key = BalanceKey {
        account: mock_account(MarketType::Spot),
        symbol: Symbol::from("BTC"),
    };
    let usd_key = BalanceKey {
        account: mock_account(MarketType::Spot),
        symbol: Symbol::from("USD"),
    };
    harness
        .wait_for("buy exposures booked", Duration::from_secs(2), |state| {
            state.spot_exposures.get(&btc_key).copied() == Some(dec!(0.5))
                && state.spot_exposures.get(&usd_key).copied() == Some(dec!(-15_000))
        })
        .await?;

    let sell = OrderInfo::new(
        Side::Ask,
        Decimal::ZERO,
        dec!(0.3),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), sell)])
        .await?;

    // Net exposure: +0.2 BTC, -15_000 + 8_400 = -6_600 USD
    harness
        .wait_for(
            "sell exposures accumulated",
            Duration::from_secs(2),
            |state| {
                state.spot_exposures.get(&btc_key).copied() == Some(dec!(0.2))
                    && state.spot_exposures.get(&usd_key).copied() == Some(dec!(-6_600))
            },
        )
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn engine_state_reflects_spot_resting_order_then_cancel() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    harness
        .client
        .set_balance("BTC", MOCK_TRADER, dec!(2))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));
    let order = OrderInfo::new(
        Side::Ask,
        dec!(30_000),
        dec!(1),
        TimeInForce::GoodUntilCancelled,
    );
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), order)])
        .await?;

    let book_key = mock_btc_usd_spot_book_key();
    harness
        .wait_for("resting order in state", Duration::from_secs(2), |state| {
            state
                .open_orders
                .get(&book_key)
                .map(|m| m.len() == 1)
                .unwrap_or(false)
        })
        .await?;

    let orders = harness.read_open_orders(&book_key);
    let (order_id, info) = orders.iter().next().unwrap();
    assert_eq!(info.side, Side::Ask);
    assert_eq!(info.price, dec!(30_000));
    assert_eq!(info.size, dec!(1));

    let btc_key = BalanceKey {
        account: mock_account(MarketType::Spot),
        symbol: Symbol::from("BTC"),
    };
    harness
        .wait_for("balance locked", Duration::from_secs(2), |state| {
            state.balances.get(&btc_key).copied() == Some(dec!(1))
        })
        .await?;

    let order_id = order_id.clone();
    executor
        .cancel_orders(vec![(
            mock_btc_usd_spot_instrument(),
            OrderReference::ExternalOrderId(order_id.into()),
        )])
        .await?;

    harness
        .wait_for(
            "order removed from state",
            Duration::from_secs(2),
            |state| {
                state
                    .open_orders
                    .get(&book_key)
                    .map(|m| m.is_empty())
                    .unwrap_or(true)
            },
        )
        .await?;

    harness
        .wait_for("balance unlocked", Duration::from_secs(2), |state| {
            state.balances.get(&btc_key).copied() == Some(dec!(2))
        })
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn engine_state_reflects_perp_position_from_adapter() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    harness
        .client
        .set_balance("USDC", "mm", dec!(1_000_000_000))
        .await?;
    place_limit!(
        harness.client,
        mock_eth_usdc_perp_market(),
        Sell,
        "mm",
        dec!(3_001),
        dec!(100)
    )
    .await?;
    place_limit!(
        harness.client,
        mock_eth_usdc_perp_market(),
        Buy,
        "mm",
        dec!(2_999),
        dec!(100)
    )
    .await?;

    harness
        .client
        .set_balance("USDC", MOCK_TRADER, dec!(30_000))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Perp));
    let order = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(5),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_eth_usdc_perp_instrument(), order)])
        .await?;

    let book_key = mock_eth_usdc_perp_book_key();
    harness
        .wait_for("perp position tracked", Duration::from_secs(2), |state| {
            state.positions.get(&book_key).copied() == Some(dec!(5))
        })
        .await?;

    harness.stop().await;
    Ok(())
}
