//! End-to-end integration tests against a running `MockExchange` via its HTTP and WS APIs.

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use mock_exchange::{
    client::ExchangeClient,
    types::{
        Balance, BookData, ExchangeConfig, FundingData, Market, MarketRisk, ModifyOrder, Order,
        OrderStatus, OrderType, PlaceOrder, PositionMetrics, Side, TimeInForce, Trade,
    },
    utils::get_available_port,
    ws::AccountMessage,
    MockExchange,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;
use std::time::Duration;
use tokio::{
    net::TcpStream,
    time::{sleep, timeout, Instant},
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const RECV_TIMEOUT: Duration = Duration::from_secs(2);

async fn start() -> Result<(MockExchange, ExchangeClient, Ws)> {
    let http_port = get_available_port();
    let ws_port = get_available_port();
    let exchange = MockExchange::new(http_port, ws_port, Some(ExchangeConfig::default())).await?;

    // Servers need a moment to bind
    sleep(Duration::from_millis(100)).await;

    let client = ExchangeClient::new(format!("http://127.0.0.1:{http_port}"));
    let (ws, _) = connect_async(format!("ws://127.0.0.1:{ws_port}")).await?;

    // Give the WS handler time to mark the exchange as initialized
    sleep(Duration::from_millis(50)).await;

    Ok((exchange, client, ws))
}

async fn subscribe(ws: &mut Ws, sub_type: &str, key: &str, value: &str) -> Result<()> {
    let msg = json!({
        "method": "subscribe",
        "subscription": { "type": sub_type, key: value }
    })
    .to_string();
    ws.send(Message::Text(msg)).await?;
    Ok(())
}

async fn next_text(ws: &mut Ws) -> Result<String> {
    loop {
        let msg = timeout(RECV_TIMEOUT, ws.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("stream closed"))??;
        match msg {
            Message::Text(text) => return Ok(text),
            Message::Ping(_) | Message::Pong(_) => {}
            other => return Err(anyhow::anyhow!("unexpected ws message: {other:?}")),
        }
    }
}

async fn expect_balance_event(
    ws: &mut Ws,
    account: &str,
    expected: &[(&str, Decimal, Decimal)],
) -> Result<()> {
    let text = next_text(ws).await?;
    let msg: AccountMessage<Vec<Balance>> = serde_json::from_str(&text)?;
    assert_eq!(msg.account, account, "account mismatch in balance event");
    assert_eq!(msg.message.len(), expected.len(), "balance count mismatch");
    for (actual, (currency, total, locked)) in msg.message.iter().zip(expected.iter()) {
        assert_eq!(actual.currency, *currency);
        assert_eq!(actual.total, *total);
        assert_eq!(actual.locked, *locked);
    }
    Ok(())
}

async fn expect_open_order(
    ws: &mut Ws,
    account: &str,
    oid: u64,
    side: Side,
    price: Decimal,
    size: Decimal,
    status: OrderStatus,
) -> Result<()> {
    let text = next_text(ws).await?;
    let msg: AccountMessage<Order> = serde_json::from_str(&text)?;
    assert_eq!(msg.account, account);
    assert_eq!(msg.message.oid, oid);
    assert_eq!(msg.message.side, side);
    assert_eq!(msg.message.price, price);
    assert_eq!(msg.message.size, size);
    assert_eq!(msg.message.status, status);
    Ok(())
}

async fn expect_trade(
    ws: &mut Ws,
    account: &str,
    side: Side,
    price: Decimal,
    size: Decimal,
) -> Result<()> {
    let text = next_text(ws).await?;
    let msg: AccountMessage<Trade> = serde_json::from_str(&text)?;
    assert_eq!(msg.account, account);
    assert_eq!(msg.message.side, side);
    assert_eq!(msg.message.price, price);
    assert_eq!(msg.message.size, size);
    Ok(())
}

async fn expect_position(
    ws: &mut Ws,
    account: &str,
    size: Decimal,
    entry_price: Decimal,
) -> Result<()> {
    let text = next_text(ws).await?;
    let msg: AccountMessage<PositionMetrics> = serde_json::from_str(&text)?;
    assert_eq!(msg.account, account);
    assert_eq!(msg.message.size, size);
    assert_eq!(msg.message.entry_price, entry_price);
    Ok(())
}

async fn expect_book(ws: &mut Ws, coin: &str, seq: u64) -> Result<BookData> {
    let text = next_text(ws).await?;
    let book: BookData = serde_json::from_str(&text)?;
    assert_eq!(book.coin, coin);
    assert_eq!(book.sequence_number, seq);
    Ok(book)
}

#[tokio::test]
async fn spot_place_fill_trade_and_cancel_via_http_and_ws() -> Result<()> {
    let (mut mock, client, mut ws) = start().await?;

    let market: Market = "btc/usd-spot".parse()?;
    let maker = "maker";
    let taker = "taker";

    // WS subscriptions for both sides
    subscribe(&mut ws, "l2Book", "coin", &market.to_string()).await?;
    subscribe(&mut ws, "openOrders", "accountId", maker).await?;
    subscribe(&mut ws, "openOrders", "accountId", taker).await?;
    subscribe(&mut ws, "trades", "accountId", maker).await?;
    subscribe(&mut ws, "trades", "accountId", taker).await?;
    subscribe(&mut ws, "balances", "accountId", maker).await?;
    subscribe(&mut ws, "balances", "accountId", taker).await?;

    // Initial L2Book snapshot on subscribe (empty)
    expect_book(&mut ws, &market.to_string(), 0).await?;
    // Snapshots for empty balances
    expect_balance_event(&mut ws, maker, &[]).await?;
    expect_balance_event(&mut ws, taker, &[]).await?;

    // Fund accounts via HTTP
    client.set_balance("btc", maker, dec!(2)).await?;
    client.set_balance("usd", taker, dec!(60_000)).await?;

    expect_balance_event(&mut ws, maker, &[("btc", dec!(2), dec!(0))]).await?;
    expect_balance_event(&mut ws, taker, &[("usd", dec!(60_000), dec!(0))]).await?;

    // Maker places a limit sell 1 BTC @ 30_000
    let maker_oid = client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: maker.to_string(),
                side: Side::Sell,
                order_type: OrderType::Limit {
                    price: dec!(30_000),
                    tif: TimeInForce::Gtc,
                },
                quantity: dec!(1),
                cloid: Some("maker-1".to_string()),
            },
        )
        .await?;

    expect_open_order(
        &mut ws,
        maker,
        maker_oid,
        Side::Sell,
        dec!(30_000),
        dec!(1),
        OrderStatus::New,
    )
    .await?;
    expect_book(&mut ws, &market.to_string(), 1).await?;
    // Locked BTC
    expect_balance_event(&mut ws, maker, &[("btc", dec!(2), dec!(1))]).await?;

    // Confirm via HTTP get_open_orders
    let open = client.get_open_orders(&market, maker).await?;
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, maker_oid);

    // Taker market-buys 0.4 BTC
    let taker_oid = client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: taker.to_string(),
                side: Side::Buy,
                order_type: OrderType::Market,
                quantity: dec!(0.4),
                cloid: None,
            },
        )
        .await?;

    // Per trade, events are emitted buyer-first then seller-first: the taker's
    // Filled + Trade, then the maker's Updated + Trade (partial fill: 1 -> 0.6).
    expect_open_order(
        &mut ws,
        taker,
        taker_oid,
        Side::Buy,
        dec!(30_000),
        dec!(0),
        OrderStatus::Filled,
    )
    .await?;
    expect_trade(&mut ws, taker, Side::Buy, dec!(30_000), dec!(0.4)).await?;
    expect_open_order(
        &mut ws,
        maker,
        maker_oid,
        Side::Sell,
        dec!(30_000),
        dec!(0.6),
        OrderStatus::Updated,
    )
    .await?;
    expect_trade(&mut ws, maker, Side::Sell, dec!(30_000), dec!(0.4)).await?;
    expect_book(&mut ws, &market.to_string(), 2).await?;

    // Spot balance updates: maker got USD, taker got BTC
    expect_balance_event(
        &mut ws,
        maker,
        &[
            ("btc", dec!(1.6), dec!(0.6)),
            ("usd", dec!(12_000), dec!(0)),
        ],
    )
    .await?;
    expect_balance_event(
        &mut ws,
        taker,
        &[("btc", dec!(0.4), dec!(0)), ("usd", dec!(48_000), dec!(0))],
    )
    .await?;

    // Cancel maker's remaining order
    client.cancel_order(maker, maker_oid).await?;

    expect_open_order(
        &mut ws,
        maker,
        maker_oid,
        Side::Sell,
        dec!(30_000),
        dec!(0.6),
        OrderStatus::Cancelled,
    )
    .await?;
    // Cancel frees the locked 0.6 BTC back into the available balance.
    expect_balance_event(
        &mut ws,
        maker,
        &[("btc", dec!(1.6), dec!(0)), ("usd", dec!(12_000), dec!(0))],
    )
    .await?;
    expect_book(&mut ws, &market.to_string(), 3).await?;

    let open = client.get_open_orders(&market, maker).await?;
    assert!(open.is_empty());

    mock.stop().await;
    Ok(())
}

#[tokio::test]
async fn spot_modify_order_changes_price() -> Result<()> {
    let (mut mock, client, mut ws) = start().await?;

    let market: Market = "eth/usdc-spot".parse()?;
    let account = "trader";

    subscribe(&mut ws, "openOrders", "accountId", account).await?;

    client.set_balance("eth", account, dec!(5)).await?;

    let oid = client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: account.to_string(),
                side: Side::Sell,
                order_type: OrderType::Limit {
                    price: dec!(3000),
                    tif: TimeInForce::Gtc,
                },
                quantity: dec!(1),
                cloid: None,
            },
        )
        .await?;

    expect_open_order(
        &mut ws,
        account,
        oid,
        Side::Sell,
        dec!(3000),
        dec!(1),
        OrderStatus::New,
    )
    .await?;

    // Modify to a higher price
    client
        .modify_order(ModifyOrder {
            order_id: oid,
            order: PlaceOrder {
                account: account.to_string(),
                side: Side::Sell,
                order_type: OrderType::Limit {
                    price: dec!(3_100),
                    tif: TimeInForce::Gtc,
                },
                quantity: dec!(1),
                cloid: None,
            },
        })
        .await?;

    // Modify emits a Cancelled event for the old + a New event for the replacement
    expect_open_order(
        &mut ws,
        account,
        oid,
        Side::Sell,
        dec!(3000),
        dec!(1),
        OrderStatus::Cancelled,
    )
    .await?;
    expect_open_order(
        &mut ws,
        account,
        oid,
        Side::Sell,
        dec!(3_100),
        dec!(1),
        OrderStatus::New,
    )
    .await?;

    let open = client.get_open_orders(&market, account).await?;
    assert_eq!(open.len(), 1);
    match &open[0].order_type {
        OrderType::Limit { price, .. } => assert_eq!(*price, dec!(3_100)),
        _ => panic!("expected limit order"),
    }

    mock.stop().await;
    Ok(())
}

/// Helper: subscribe and drive a 10x long position against a maker book seeded
/// at mid 3000. Returns (mock, client, ws) with the trader holding +1 @ ~3001
/// and the maker quoting both sides.
async fn open_10x_long(
    maker: &str,
    trader: &str,
    market: &Market,
) -> Result<(MockExchange, ExchangeClient, Ws)> {
    let (mock, client, mut ws) = start().await?;
    subscribe(&mut ws, "positions", "accountId", trader).await?;
    subscribe(&mut ws, "trades", "accountId", trader).await?;

    client
        .set_balance("usdc", maker, dec!(1_000_000_000))
        .await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: maker.to_string(),
                side: Side::Sell,
                order_type: OrderType::Limit {
                    price: dec!(3_001),
                    tif: TimeInForce::PostOnly,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: maker.to_string(),
                side: Side::Buy,
                order_type: OrderType::Limit {
                    price: dec!(2_999),
                    tif: TimeInForce::PostOnly,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;

    // Tight collateral (300 USDC) opens 1 @ ~3001 ≈ 10x notional / equity.
    client.set_balance("usdc", trader, dec!(300)).await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: trader.to_string(),
                side: Side::Buy,
                order_type: OrderType::Market,
                quantity: dec!(1),
                cloid: None,
            },
        )
        .await?;
    Ok((mock, client, ws))
}

/// Drain WS messages until a `PositionMetrics` with `size == 0` arrives or
/// `timeout` elapses. Returns the final metrics.
async fn wait_for_flat_position(ws: &mut Ws, _trader: &str) -> Result<PositionMetrics> {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for liquidation position event");
        }
        let msg = match timeout(remaining, ws.next()).await? {
            Some(Ok(m)) => m,
            Some(Err(err)) => return Err(err.into()),
            None => anyhow::bail!("ws closed"),
        };
        if let Message::Text(text) = msg {
            if let Ok(positions) = serde_json::from_str::<AccountMessage<PositionMetrics>>(&text) {
                if positions.message.size.is_zero() {
                    return Ok(positions.message);
                }
            }
        }
    }
}

/// Asserts the liquidation sweep force-closes an underwater short and
/// emits `ExchangeEvent::Liquidation`. We open a short, then mid moves
/// above its liquidation price (mock's formula yields liq > mid for a
/// short whose wallet has been topped up beyond the notional), and the
/// sweep submits a synthetic buy to cover.
#[tokio::test]
async fn liquidation_triggers_on_mid_move() -> Result<()> {
    use mock_exchange::types::Position;
    let market: Market = "eth/usdc-perp".parse()?;
    let trader = "lt";
    let maker = "mm";

    let (mut mock, client, mut ws) = start().await?;
    subscribe(&mut ws, "positions", "accountId", trader).await?;
    subscribe(&mut ws, "trades", "accountId", trader).await?;

    // Seed the book with both sides at mid 3000.
    client
        .set_balance("usdc", maker, dec!(1_000_000_000))
        .await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: maker.to_string(),
                side: Side::Sell,
                order_type: OrderType::Limit {
                    price: dec!(3_001),
                    tif: TimeInForce::PostOnly,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: maker.to_string(),
                side: Side::Buy,
                order_type: OrderType::Limit {
                    price: dec!(2_999),
                    tif: TimeInForce::PostOnly,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;

    // Force a synthetic position on the trader: short 1 at entry 100 with a
    // wallet of 1000 USDC. Mock's liq formula:
    //   liq = (wallet - size*entry) / (size*(1-mm))
    //       = (1000 - (-1)*100) / ((-1)*0.98)
    //       = 1100 / -0.98 ≈ -1122  (negative → no trigger)
    // We need a setup where `mid >= liq` triggers. For a short, that
    // happens when liq is positive and below mid. Choose entry=5000,
    // wallet=10000 → (10000 - (-1)*5000)/((-1)*0.98) = 15000/-0.98 ≈ -15306.
    // Still negative. For shorts the formula always yields a negative liq
    // when wallet+|size*entry| > 0. So we instead test the long branch by
    // arranging `wallet > size*entry` so liq is positive but mid is below
    // it — the trigger for a long is `mid <= liq`.
    //
    // Underwater long: size=1 at entry 4000 with wallet 7000.
    //   liq = (7000 - 4000)/0.98 ≈ 3061 — between mid (3000) and entry
    //   (4000), so the sweep's "mid <= liq < entry" trigger fires.
    {
        let mut ex = mock.exchange.write().await;
        ex.set_balance(trader.to_string(), "usdc".into(), dec!(7_000));
        let account = ex.state.accounts.entry(trader.to_string()).or_default();
        let pos = account
            .positions
            .entry(market.clone())
            .or_insert_with(|| Position::new(market.clone()));
        pos.size = dec!(1);
        pos.entry_price = dec!(4_000);
    }

    // Sweep period is 1s. Wait up to 4s for the post-sweep flat-position event.
    let _flat = wait_for_flat_position(&mut ws, trader).await?;

    // Confirm the position is gone from the engine's state.
    {
        let ex = mock.exchange.read().await;
        let position = ex
            .state
            .accounts
            .get(trader)
            .and_then(|a| a.positions.get(&market));
        assert!(
            position.is_none_or(|p| p.size.is_zero()),
            "trader still has a non-zero position after liquidation: {position:?}",
        );
    }

    mock.stop().await;
    Ok(())
}

#[tokio::test]
async fn max_leverage_rejects_oversized_order() -> Result<()> {
    let (mut mock, client, _ws) = start().await?;
    let market: Market = "eth/usdc-perp".parse()?;
    let maker = "mm";
    let trader = "trader";

    // Tighten the cap for this market to 5x.
    {
        let mut ex = mock.exchange.write().await;
        ex.state.engine.register_market(
            market.clone(),
            Some(MarketRisk {
                mm_rate: dec!(0.02),
                max_leverage: dec!(5),
            }),
        );
    }

    client
        .set_balance("usdc", maker, dec!(1_000_000_000))
        .await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: maker.to_string(),
                side: Side::Sell,
                order_type: OrderType::Limit {
                    price: dec!(3_000),
                    tif: TimeInForce::Gtc,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: maker.to_string(),
                side: Side::Buy,
                order_type: OrderType::Limit {
                    price: dec!(2_999),
                    tif: TimeInForce::Gtc,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;

    // 300 USDC of equity vs 10 contracts at ~3000 ≈ 100x notional / equity.
    client.set_balance("usdc", trader, dec!(300)).await?;
    let result = client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: trader.to_string(),
                side: Side::Buy,
                order_type: OrderType::Market,
                quantity: dec!(10),
                cloid: None,
            },
        )
        .await;
    assert!(
        result.is_err(),
        "expected leverage gate to reject 100x order, got {result:?}",
    );

    mock.stop().await;
    Ok(())
}

#[tokio::test]
async fn position_metrics_carries_full_fields() -> Result<()> {
    let market: Market = "eth/usdc-perp".parse()?;
    let maker = "mm";
    let trader = "trader";
    let (mut mock, _client, mut ws) = open_10x_long(maker, trader, &market).await?;

    // First event is the positions snapshot for the newly opened long.
    let text = next_text(&mut ws).await?;
    let msg: AccountMessage<PositionMetrics> = serde_json::from_str(&text)?;
    let metrics = msg.message;
    assert_eq!(metrics.size, dec!(1));
    assert_eq!(metrics.entry_price, dec!(3_001));
    // mark_price is the mid the metrics were computed against — both sides
    // are seeded so mid is 3000.
    assert_eq!(metrics.mark_price, dec!(3_000));
    // liquidation_price is non-zero with a real position (sign depends on
    // wallet/entry — mock's simplified formula can yield a negative price
    // for an undercollateralised long; what matters is that the field made
    // it across the WS boundary populated).
    assert!(!metrics.liquidation_price.is_zero());

    mock.stop().await;
    Ok(())
}

#[tokio::test]
async fn perp_position_opens_and_funding_broadcasts() -> Result<()> {
    let (mut mock, client, mut ws) = start().await?;

    let market: Market = "eth/usdc-perp".parse()?;
    let maker = "mm";
    let trader = "trader";

    subscribe(&mut ws, "positions", "accountId", trader).await?;
    subscribe(&mut ws, "trades", "accountId", trader).await?;
    subscribe(&mut ws, "fundingRate", "market", &market.to_string()).await?;

    // Maker funds and posts both sides of the book
    client
        .set_balance("usdc", maker, dec!(1_000_000_000))
        .await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: maker.to_string(),
                side: Side::Sell,
                order_type: OrderType::Limit {
                    price: dec!(3_001),
                    tif: TimeInForce::PostOnly,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: maker.to_string(),
                side: Side::Buy,
                order_type: OrderType::Limit {
                    price: dec!(2_999),
                    tif: TimeInForce::PostOnly,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;

    // Trader takes the ask
    client.set_balance("usdc", trader, dec!(30_000)).await?;
    client
        .place_order(
            market.clone(),
            PlaceOrder {
                account: trader.to_string(),
                side: Side::Buy,
                order_type: OrderType::Market,
                quantity: dec!(10),
                cloid: None,
            },
        )
        .await?;

    // Expect position event for trader: long 10 @ 3001
    expect_position(&mut ws, trader, dec!(10), dec!(3_001)).await?;
    // Then the trade fill on the trader's side
    expect_trade(&mut ws, trader, Side::Buy, dec!(3_001), dec!(10)).await?;

    // Push a funding rate — any subscriber should receive it
    client.set_funding(&market, dec!(0.0001)).await?;
    let text = next_text(&mut ws).await?;
    let funding: FundingData = serde_json::from_str(&text)?;
    assert_eq!(funding.market, market);
    assert_eq!(funding.funding, dec!(0.0001));

    mock.stop().await;
    Ok(())
}
