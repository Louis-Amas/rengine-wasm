//! End-to-end test: run a `MockExchange` + rengine adapter, place/cancel
//! orders through the `ExchangeExecution` trait, and verify that rengine's
//! `State` reflects the fills using a minimal replayer that mirrors
//! `Engine::handle_actions` for the actions the adapter emits.

use anyhow::Result;
use mock_exchange::{
    client::ExchangeClient,
    types::{
        ExchangeConfig, Market as MockMarket, MarketType as MockMarketType,
        OrderType as MockOrderType, PlaceOrder as MockPlaceOrder, Side as MockSide,
        TimeInForce as MockTif,
    },
    utils::get_available_port,
    MockExchange,
};
use mock_exchange_adapter::{
    MockExchangeAdapter, MockExchangeBoundExecutor, SubscriptionSpec,
};
use parking_lot::RwLock;
use rengine_interfaces::ExchangeExecution;
use rengine_types::{
    state::Action, Account, AccountId, BalanceKey, BookKey, ExecutionResult, Instrument,
    InstrumentDetails, Mapping, MappingInner, MarketType, OrderInfo, OrderReference,
    OrderbookResults, Side, State, Symbol, TimeInForce, Venue,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout, Instant},
};

const VENUE: &str = "mock";
const ACCOUNT_ID: &str = "trader";

fn build_mapping() -> Mapping {
    let mut instrument_map: HashMap<Instrument, InstrumentDetails> = HashMap::new();
    for (base, quote, mt, key_suffix) in [
        ("BTC", "USD", MarketType::Spot, "spot"),
        ("ETH", "USDC", MarketType::Perp, "perp"),
    ] {
        let instrument: Instrument = format!("{base}-{quote}-{key_suffix}").into();
        instrument_map.insert(
            instrument,
            InstrumentDetails {
                base: Symbol::from(base),
                quote: Symbol::from(quote),
                market_type: mt,
            },
        );
    }
    let mut venue_map = HashMap::new();
    venue_map.insert(Venue::from(VENUE), instrument_map);

    let mut token_map_inner: HashMap<Symbol, Symbol> = HashMap::new();
    for sym in ["BTC", "USD", "ETH", "USDC"] {
        token_map_inner.insert(Symbol::from(sym), Symbol::from(sym));
    }
    let mut token_map = HashMap::new();
    token_map.insert(Venue::from(VENUE), token_map_inner);

    let toml = format!(
        r#"
[instrument_mapping."{v}"."BTC-USD-spot"]
base = "BTC"
quote = "USD"
marketType = "spot"

[instrument_mapping."{v}"."ETH-USDC-perp"]
base = "ETH"
quote = "USDC"
marketType = "perp"

[token_mapping."{v}"]
BTC = "BTC"
USD = "USD"
ETH = "ETH"
USDC = "USDC"
"#,
        v = VENUE
    );
    let inner: MappingInner = toml::from_str(&toml).expect("mapping parses");
    Mapping::new(inner)
}

fn account_for(market_type: MarketType) -> Account {
    Account {
        venue: Venue::from(VENUE),
        market_type,
        account_id: AccountId::from(ACCOUNT_ID),
    }
}

fn spot_instrument() -> Instrument {
    Instrument::from("BTC-USD-spot")
}

fn perp_instrument() -> Instrument {
    Instrument::from("ETH-USDC-perp")
}

/// Minimal replayer — mirrors the action dispatch in `Engine::handle_actions`
/// for exactly the `Action` variants the adapter emits. Anything else panics so
/// the test fails loudly if we add an action type without teaching this helper
/// about it.
fn apply_action(state: &mut State, action: Action) {
    match action {
        Action::SetBalance(key, value) => {
            state.balances.insert(key, value);
        }
        Action::SetTopBook(key, book) => {
            state.book.insert(key, book);
        }
        Action::SetOpenOrder(book_key, id, open_order) => {
            state
                .open_orders
                .entry(book_key)
                .or_default()
                .insert(id, open_order.info);
        }
        Action::RemoveOpenOrder(book_key, id) => {
            if let Some(orders) = state.open_orders.get_mut(&book_key) {
                orders.remove(&id);
            }
        }
        Action::UpdateOpenOrder(book_key, id, size) => {
            if let Some(orders) = state.open_orders.get_mut(&book_key) {
                if let Some(order) = orders.get_mut(&id) {
                    order.size = size;
                }
            }
        }
        Action::SetPerpPosition(book_key, size) => {
            state.positions.insert(book_key, size);
        }
        Action::RecordTrades(_) | Action::HandleExecutionResult(_) => {
            // These don't mutate public State directly — the engine uses them
            // to drive exposures + result logging, neither of which we care
            // about at this layer.
        }
        other => panic!("unexpected action variant: {other:?}"),
    }
}

/// Pump every pending action through `apply_action`, with a timeout so a
/// missing event fails the test fast instead of hanging.
async fn drain_for(
    rx: &mut mpsc::Receiver<Vec<Action>>,
    state: &Arc<RwLock<State>>,
    duration: Duration,
) -> Vec<Action> {
    let mut all = Vec::new();
    let deadline = Instant::now() + duration;
    loop {
        let remaining = match deadline.checked_duration_since(Instant::now()) {
            Some(d) if !d.is_zero() => d,
            _ => break,
        };
        match timeout(remaining, rx.recv()).await {
            Ok(Some(actions)) => {
                let mut state_guard = state.write();
                for action in &actions {
                    apply_action(&mut state_guard, action.clone());
                }
                all.extend(actions);
            }
            _ => break,
        }
    }
    all
}

async fn start_harness() -> Result<(
    MockExchange,
    ExchangeClient,
    Arc<MockExchangeAdapter>,
    Arc<RwLock<State>>,
    mpsc::Receiver<Vec<Action>>,
)> {
    let http_port = get_available_port();
    let ws_port = get_available_port();
    let exchange = MockExchange::new(http_port, ws_port, Some(ExchangeConfig::default())).await?;

    // Let HTTP + WS bind
    sleep(Duration::from_millis(100)).await;

    let client = ExchangeClient::new(format!("http://127.0.0.1:{http_port}"));
    let (changes_tx, changes_rx) = mpsc::channel::<Vec<Action>>(2048);
    let mapping = build_mapping();
    let state: Arc<RwLock<State>> = Default::default();

    let subscriptions = vec![
        SubscriptionSpec {
            account: account_for(MarketType::Spot),
            instruments: vec![spot_instrument()],
        },
        SubscriptionSpec {
            account: account_for(MarketType::Perp),
            instruments: vec![perp_instrument()],
        },
    ];

    let adapter = Arc::new(
        MockExchangeAdapter::new(
            format!("http://127.0.0.1:{http_port}"),
            format!("ws://127.0.0.1:{ws_port}"),
            mapping,
            changes_tx,
            subscriptions,
        )
        .await?,
    );

    // WS subscriptions need a moment to arm before we drive the exchange.
    sleep(Duration::from_millis(200)).await;

    Ok((exchange, client, adapter, state, changes_rx))
}

#[tokio::test]
async fn adapter_mirrors_spot_fill_into_rengine_state() -> Result<()> {
    let (mut exchange, client, adapter, state, mut changes_rx) = start_harness().await?;
    let account = account_for(MarketType::Spot);
    let instrument = spot_instrument();

    // Seed a resting ask on the mock through its native HTTP surface (the
    // adapter isn't subscribed for the other account, so no events leak into
    // our state from this side).
    client.set_balance("BTC", "maker", dec!(5)).await?;
    client
        .place_order(
            MockMarket {
                base: "BTC".into(),
                quote: "USD".into(),
                market_type: MockMarketType::Spot,
            },
            MockPlaceOrder {
                account: "maker".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(30_000),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(1),
                cloid: None,
            },
        )
        .await?;

    // Fund the rengine-side trader
    client.set_balance("USD", ACCOUNT_ID, dec!(60_000)).await?;
    // Let the balance push flow through the adapter
    drain_for(&mut changes_rx, &state, Duration::from_millis(200)).await;

    // Place an order via the adapter's ExchangeExecution impl — a market buy
    // that crosses the seeded ask.
    let executor = MockExchangeBoundExecutor::new(adapter.executor.clone(), account.clone());
    let order = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(0.4),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(instrument.clone(), order)])
        .await?;

    // Drain everything the mock emits for this action
    let actions = drain_for(&mut changes_rx, &state, Duration::from_millis(500)).await;

    // We expect at minimum: BulkPost result + balance delta for the trader
    let saw_bulk_post = actions.iter().any(|a| {
        matches!(
            a,
            Action::HandleExecutionResult(ExecutionResult::Orderbook(r))
                if matches!(&r.data, OrderbookResults::BulkPost(_))
        )
    });
    assert!(saw_bulk_post, "expected a BulkPost execution result");

    // Rengine state should now show: trader holds 0.4 BTC available, 48_000 USD available
    {
        let state_guard = state.read();
        let btc = state_guard.balances.get(&BalanceKey {
            account: account.clone(),
            symbol: Symbol::from("BTC"),
        });
        let usd = state_guard.balances.get(&BalanceKey {
            account: account.clone(),
            symbol: Symbol::from("USD"),
        });
        assert_eq!(btc.copied(), Some(dec!(0.4)), "BTC available post-fill");
        assert_eq!(usd.copied(), Some(dec!(48_000)), "USD available post-fill");

        let book_key = BookKey {
            account: account.clone(),
            instrument: InstrumentDetails {
                base: Symbol::from("BTC"),
                quote: Symbol::from("USD"),
                market_type: MarketType::Spot,
            }
            .key(),
        };
        let open = state_guard
            .open_orders
            .get(&book_key)
            .cloned()
            .unwrap_or_default();
        assert!(
            open.is_empty(),
            "market buy should leave no resting order, got {open:?}"
        );
    }

    exchange.stop().await;
    adapter.ws_handle.abort();
    Ok(())
}

#[tokio::test]
async fn adapter_mirrors_spot_resting_order_into_rengine_state() -> Result<()> {
    let (mut exchange, client, adapter, state, mut changes_rx) = start_harness().await?;
    let account = account_for(MarketType::Spot);
    let instrument = spot_instrument();

    // Fund the trader so their Sell reserves real BTC
    client.set_balance("BTC", ACCOUNT_ID, dec!(2)).await?;
    drain_for(&mut changes_rx, &state, Duration::from_millis(200)).await;

    let executor = MockExchangeBoundExecutor::new(adapter.executor.clone(), account.clone());
    let order = OrderInfo::new(
        Side::Ask,
        dec!(30_000),
        dec!(1),
        TimeInForce::GoodUntilCancelled,
    );
    executor
        .post_orders(vec![(instrument.clone(), order)])
        .await?;

    drain_for(&mut changes_rx, &state, Duration::from_millis(500)).await;

    let book_key = BookKey {
        account: account.clone(),
        instrument: InstrumentDetails {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USD"),
            market_type: MarketType::Spot,
        }
        .key(),
    };

    {
        let st = state.read();
        let orders = st
            .open_orders
            .get(&book_key)
            .cloned()
            .expect("open orders map should be populated");
        assert_eq!(orders.len(), 1, "one resting order after post");
        let (_id, info) = orders.iter().next().unwrap();
        assert_eq!(info.side, Side::Ask);
        assert_eq!(info.price, dec!(30_000));
        assert_eq!(info.size, dec!(1));

        // Available BTC = total 2 - locked 1 = 1
        assert_eq!(
            st.balances
                .get(&BalanceKey {
                    account: account.clone(),
                    symbol: Symbol::from("BTC"),
                })
                .copied(),
            Some(dec!(1))
        );
    }

    // Now cancel via the adapter — uses the registry's oid lookup
    // The order_id we want is whatever the mock assigned; pull it from state.
    let oid_str = {
        let st = state.read();
        st.open_orders
            .get(&book_key)
            .and_then(|m| m.keys().next().cloned())
            .expect("order id in state")
    };
    executor
        .cancel_orders(vec![(
            instrument.clone(),
            OrderReference::ExternalOrderId(oid_str.clone().into()),
        )])
        .await?;

    drain_for(&mut changes_rx, &state, Duration::from_millis(500)).await;

    {
        let st = state.read();
        let orders = st.open_orders.get(&book_key).cloned().unwrap_or_default();
        assert!(
            orders.is_empty(),
            "resting order should be removed after cancel"
        );
        // Locked freed: available BTC back to 2
        assert_eq!(
            st.balances
                .get(&BalanceKey {
                    account: account.clone(),
                    symbol: Symbol::from("BTC"),
                })
                .copied(),
            Some(dec!(2))
        );
    }

    exchange.stop().await;
    adapter.ws_handle.abort();
    Ok(())
}

#[tokio::test]
async fn adapter_tracks_perp_position_in_rengine_state() -> Result<()> {
    let (mut exchange, client, adapter, state, mut changes_rx) = start_harness().await?;
    let account = account_for(MarketType::Perp);
    let instrument = perp_instrument();

    // Seed a two-sided perp book with another account.
    client.set_balance("USDC", "mm", dec!(1_000_000_000)).await?;
    let perp_market = MockMarket {
        base: "ETH".into(),
        quote: "USDC".into(),
        market_type: MockMarketType::Perp,
    };
    client
        .place_order(
            perp_market.clone(),
            MockPlaceOrder {
                account: "mm".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3_001),
                    tif: MockTif::PostOnly,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;
    client
        .place_order(
            perp_market,
            MockPlaceOrder {
                account: "mm".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: dec!(2_999),
                    tif: MockTif::PostOnly,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )
        .await?;

    // Fund our trader on the perp account
    client.set_balance("USDC", ACCOUNT_ID, dec!(30_000)).await?;
    drain_for(&mut changes_rx, &state, Duration::from_millis(200)).await;

    // Take the ask
    let executor = MockExchangeBoundExecutor::new(adapter.executor.clone(), account.clone());
    let order = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(5),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(instrument.clone(), order)])
        .await?;

    drain_for(&mut changes_rx, &state, Duration::from_millis(500)).await;

    let book_key = BookKey {
        account: account.clone(),
        instrument: InstrumentDetails {
            base: Symbol::from("ETH"),
            quote: Symbol::from("USDC"),
            market_type: MarketType::Perp,
        }
        .key(),
    };

    {
        let st = state.read();
        let pos = st
            .positions
            .get(&book_key)
            .copied()
            .expect("perp position tracked in state");
        assert_eq!(pos, dec!(5), "long 5 ETH perp");
    }

    exchange.stop().await;
    adapter.ws_handle.abort();
    Ok(())
}
