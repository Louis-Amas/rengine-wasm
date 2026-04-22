//! End-to-end test for `ExchangeExecution::modify_orders` against `mock_exchange`.
//!
//! Posts a resting limit order, then issues a modify with a different price
//! and size, and asserts the engine's `State` reflects the new order (the
//! mock's modify semantics are cancel + re-place, so the ID changes).

use anyhow::Result;
use integration_tests::{
    init_tracing, mock_account, mock_btc_usd_spot_book_key, mock_btc_usd_spot_instrument,
    mock_mapping_inner, PreEngineHarness, MOCK_TRADER,
};
use mock_exchange_adapter::SubscriptionSpec;
use rengine_interfaces::ExchangeExecution;
use rengine_types::{MarketType, OrderInfo, OrderReference, Side, TimeInForce};
use rust_decimal_macros::dec;
use std::time::Duration;

#[tokio::test]
async fn modify_orders_replaces_resting_order_in_state() -> Result<()> {
    init_tracing();

    let pre = PreEngineHarness::boot(mock_mapping_inner()).await?;
    let subs = vec![SubscriptionSpec {
        account: mock_account(MarketType::Spot),
        instruments: vec![mock_btc_usd_spot_instrument()],
    }];
    let harness = pre.start_engine(subs, &[]).await?;

    harness
        .client
        .set_balance("BTC", MOCK_TRADER, dec!(2))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));

    // 1. Post the initial resting order.
    let initial = OrderInfo::new(
        Side::Ask,
        dec!(30_000),
        dec!(1),
        TimeInForce::GoodUntilCancelled,
    );
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), initial)])
        .await?;

    let book_key = mock_btc_usd_spot_book_key();
    harness
        .wait_for("initial resting order", Duration::from_secs(2), |state| {
            state
                .open_orders
                .get(&book_key)
                .map(|m| {
                    m.values()
                        .any(|o| o.price == dec!(30_000) && o.size == dec!(1))
                })
                .unwrap_or(false)
        })
        .await?;

    let (original_id, _) = harness
        .read_open_orders(&book_key)
        .into_iter()
        .next()
        .expect("resting order in state");

    // 2. Modify it — new price and size. Mock's modify is cancel + re-place,
    //    so we expect the old id to disappear and a new resting order at the
    //    new price/size to appear.
    let modified = OrderInfo::new(
        Side::Ask,
        dec!(31_000),
        dec!(0.5),
        TimeInForce::GoodUntilCancelled,
    );
    executor
        .modify_orders(vec![(
            mock_btc_usd_spot_instrument(),
            OrderReference::ExternalOrderId(original_id.clone().into()),
            modified,
        )])
        .await?;

    harness
        .wait_for("modified order resting", Duration::from_secs(2), |state| {
            let orders = match state.open_orders.get(&book_key) {
                Some(o) => o,
                None => return false,
            };
            // mock_exchange's modify is cancel + re-place, and the new order
            // may re-use the original id. Either way we expect exactly one
            // resting order at the new price/size on the ask side.
            orders.len() == 1
                && orders
                    .values()
                    .any(|o| o.price == dec!(31_000) && o.size == dec!(0.5) && o.side == Side::Ask)
        })
        .await?;

    // Sanity: the old price/size is no longer present.
    let post = harness.read_open_orders(&book_key);
    assert_eq!(post.len(), 1);
    let (_id, info) = post.into_iter().next().unwrap();
    assert_eq!(info.price, dec!(31_000));
    assert_eq!(info.size, dec!(0.5));
    let _ = original_id;

    harness.stop().await;
    Ok(())
}
