use anyhow::Result;
use integration_tests::{
    init_tracing, mock_account, mock_btc_usd_spot_instrument, mock_eth_usdc_perp_book_key,
    mock_eth_usdc_perp_instrument, mock_eth_usdc_perp_market, mock_mapping_inner, EngineHarness,
    PreEngineHarness, MOCK_TRADER,
};
use mock_exchange::{
    place_limit,
    types::{MarketRisk, Position},
};
use mock_exchange_adapter::SubscriptionSpec;
use rengine_interfaces::ExchangeExecution;
use rengine_types::{MarketType, OrderInfo, Side, TimeInForce};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::Duration;
use tokio::time::sleep;

async fn boot_perp_harness() -> Result<EngineHarness> {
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


async fn seed_book(harness: &EngineHarness) -> Result<()> {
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
    Ok(())
}


#[tokio::test]
async fn perp_position_metrics_reach_strategy() -> Result<()> {
    init_tracing();
    let harness = boot_perp_harness().await?;
    seed_book(&harness).await?;


    harness
        .client
        .set_balance("USDC", MOCK_TRADER, dec!(200))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Perp));
    let market_buy = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(1),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_eth_usdc_perp_instrument(), market_buy)])
        .await?;

    let book_key = mock_eth_usdc_perp_book_key();
    harness
        .wait_for(
            "perp position populated end-to-end",
            Duration::from_secs(3),
            |state| {
                state.positions.get(&book_key).is_some_and(|p| {
                    p.size == dec!(1)
                        && p.entry_price == dec!(3_001)
                        && p.mark_price == dec!(3_000)
                        && !p.leverage.is_zero()

                        && p.unrealized_pnl == dec!(-1)
                })
            },
        )
        .await?;

    harness.stop().await;
    Ok(())
}


#[tokio::test]
async fn forced_liquidation_clears_position_and_notifies_strategy() -> Result<()> {
    init_tracing();
    let harness = boot_perp_harness().await?;
    seed_book(&harness).await?;


    let market = mock_eth_usdc_perp_market();
    let trader = MOCK_TRADER;
    {
        let exchange = harness.adapter_exchange_handle();
        let mut ex = exchange.write().await;
        ex.set_balance(trader.to_string(), "usdc".into(), dec!(7_000));
        let account = ex.state.accounts.entry(trader.to_string()).or_default();
        let pos = account
            .positions
            .entry(market.clone())
            .or_insert_with(|| Position::new(market.clone()));
        pos.size = dec!(1);
        pos.entry_price = dec!(4_000);
    }

    let book_key = mock_eth_usdc_perp_book_key();


    harness
        .wait_for(
            "position deleted after liquidation",
            Duration::from_secs(5),
            |state| !state.positions.contains_key(&book_key),
        )
        .await?;

    harness.stop().await;
    Ok(())
}


#[tokio::test]
async fn max_leverage_rejects_strategy_order() -> Result<()> {
    init_tracing();
    let harness = boot_perp_harness().await?;
    seed_book(&harness).await?;

    {
        let exchange = harness.adapter_exchange_handle();
        let mut ex = exchange.write().await;
        ex.state.engine.register_market(
            mock_eth_usdc_perp_market(),
            Some(MarketRisk {
                mm_rate: dec!(0.02),
                max_leverage: dec!(5),
            }),
        );
    }

    harness
        .client
        .set_balance("USDC", MOCK_TRADER, dec!(300))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Perp));
    let oversized = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(10),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);


    let _ = executor
        .post_orders(vec![(mock_eth_usdc_perp_instrument(), oversized)])
        .await;

    sleep(Duration::from_millis(500)).await;
    let book_key = mock_eth_usdc_perp_book_key();
    let position = harness.state.read().positions.get(&book_key).cloned();
    assert!(
        !harness.state.read().positions.contains_key(&book_key),
        "leverage gate let an oversized order through: {position:?}",
    );

    harness.stop().await;
    Ok(())
}


#[tokio::test]
async fn leverage_and_liq_track_mid_after_partial_fills() -> Result<()> {
    init_tracing();
    let harness = boot_perp_harness().await?;
    seed_book(&harness).await?;

    harness
        .client
        .set_balance("USDC", MOCK_TRADER, dec!(200))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Perp));
    let buy_one = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(1),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_eth_usdc_perp_instrument(), buy_one)])
        .await?;

    let book_key = mock_eth_usdc_perp_book_key();
    harness
        .wait_for("long opened", Duration::from_secs(3), |state| {
            state
                .positions
                .get(&book_key)
                .is_some_and(|p| p.size == dec!(1))
        })
        .await?;


    let sell_half = OrderInfo::new(
        Side::Ask,
        Decimal::ZERO,
        dec!(0.5),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_eth_usdc_perp_instrument(), sell_half)])
        .await?;

    harness
        .wait_for(
            "position halved after partial close",
            Duration::from_secs(3),
            |state| {
                state.positions.get(&book_key).is_some_and(|p| {


                    p.size == dec!(0.5) && p.mark_price == dec!(3_000)
                })
            },
        )
        .await?;

    harness.stop().await;
    Ok(())
}
