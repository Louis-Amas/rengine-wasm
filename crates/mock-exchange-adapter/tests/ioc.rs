use anyhow::Result;
use mock_exchange::{
    client::ExchangeClient,
    types::{
        Market, OrderType as MockOrderType, PlaceOrder, Side as MockSide, TimeInForce as MockTif,
    },
    utils::get_available_port,
    MockExchange,
};
use mock_exchange_adapter::{
    adapter::MockExchangeBoundExecutor, discover_mapping, MockExchangeAdapter,
};
use rengine_interfaces::ExchangeExecution;
use rengine_types::{Decimal, Mapping, OrderInfo, OrderType, Side, TimeInForce};
use std::{sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::sleep};

/// The mock has no IOC; the adapter must not leave the unfilled part resting.
#[tokio::test]
async fn ioc_remainder_never_rests() -> Result<()> {
    let (http_port, ws_port) = (get_available_port(), get_available_port());
    let _mock = MockExchange::new(http_port, ws_port, Some(Default::default())).await?;
    sleep(Duration::from_millis(100)).await;
    let http = format!("http://127.0.0.1:{http_port}");
    let client = ExchangeClient::new(http.clone());
    let market: Market = "eth/usdc-perp".parse()?;
    client
        .set_balance("usdc", "mm", Decimal::from(1_000_000))
        .await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: "mm".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: Decimal::from(3001),
                    tif: MockTif::PostOnly,
                },
                quantity: Decimal::from(4),
                cloid: None,
            },
        )
        .await?;
    client
        .set_balance("usdc", "taker", Decimal::from(100_000))
        .await?;

    let mapping = Mapping::new(discover_mapping(&http, "mock-exchange".into()).await?);
    let (tx, _rx) = mpsc::unbounded_channel();
    let adapter = MockExchangeAdapter::new(
        http,
        format!("ws://127.0.0.1:{ws_port}"),
        mapping,
        tx,
        vec![],
    )
    .await?;
    let executor = MockExchangeBoundExecutor::new(
        Arc::clone(&adapter.executor),
        "mock-exchange|perp|taker".parse().unwrap(),
    );
    executor
        .post_orders(vec![(
            "eth/usdc-perp".into(),
            OrderInfo {
                side: Side::Bid,
                price: Decimal::from(3001),
                size: Decimal::from(10),
                tif: TimeInForce::ImmediateOrCancel,
                order_type: OrderType::Limit,
                client_order_id: None,
            },
        )])
        .await?;

    assert!(client.get_open_orders(&market, "taker").await?.is_empty());
    // The fill against the 4 offered still happened.
    assert!(client.get_open_orders(&market, "mm").await?.is_empty());
    adapter.shutdown();
    Ok(())
}
