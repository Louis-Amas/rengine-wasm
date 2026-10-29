use super::*;
use futures_util::stream;
use http::header;
use nanocode_backend_claude::transport::{
    HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport,
};
use parking_lot::Mutex;
use rengine_types::{BalanceKey, Level, MarketSpec, MarketType, OrderBook, Side, VenueBookKey};
use rust_decimal_macros::dec;
use serde_json::Value;
use std::{collections::VecDeque, future, time::SystemTime};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

fn fixture() -> (TradingTools, UnboundedReceiver<ExecutionRequest>) {
    let mut config: Config =
        toml::from_str(include_str!("../../../../config/agent.example.toml")).unwrap();
    config.allow_trading = true;
    config.max_model_requests = 8;
    config.turn_timeout_secs = 1;
    config.validate().unwrap();
    let mut state = State::default();
    state.balances.insert(
        BalanceKey {
            account: config.account.clone(),
            symbol: "usdc".into(),
        },
        dec!(100),
    );
    state.balances.insert(
        "hyperliquid|perp|someone-else|usdc".parse().unwrap(),
        dec!(999),
    );
    let key = VenueBookKey {
        venue: config.account.venue.clone(),
        instrument: config.instruments[0].clone(),
    };
    state.market_specs.insert(
        key.clone(),
        MarketSpec::new("xyz:XYZ100".into(), 2, 2, MarketType::Perp),
    );
    state.orderbooks.insert(
        key,
        OrderBook {
            bids: vec![Level {
                price: dec!(9.95),
                size: dec!(100),
            }],
            asks: vec![Level {
                price: dec!(10),
                size: dec!(100),
            }],
            sequence: 1,
            received_at_ms: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        },
    );
    let (tx, rx) = unbounded_channel();
    (
        TradingTools::new(config, Arc::new(RwLock::new(state)), tx),
        rx,
    )
}

fn order(id: &str) -> PlaceOrder {
    PlaceOrder {
        request_id: id.into(),
        instrument: "xyz100/usdc-perp".into(),
        side: Side::Bid,
        price: dec!(10),
        size: dec!(2.5),
        reduce_only: false,
    }
}

#[test]
fn orders_are_scoped_deduplicated_and_budgeted_before_queueing() {
    let (tools, mut rx) = fixture();
    let snapshot = tools.snapshot();
    assert_eq!(snapshot["balances"].as_object().unwrap().len(), 1);
    let first = tools.place(order("first")).unwrap();
    assert_eq!(
        tools.place(order("first")).unwrap()["client_order_id"],
        first["client_order_id"]
    );
    let mut changed = order("first");
    changed.size = dec!(2);
    assert!(tools
        .place(changed)
        .unwrap_err()
        .to_string()
        .contains("different order"));
    let ExecutionRequest::Orderbook(rengine_types::OrderActions::BulkPost((account, orders, _))) =
        rx.try_recv().unwrap()
    else {
        panic!("expected order");
    };
    assert_eq!(account, tools.config.account);
    assert_eq!(orders[0].0.as_str(), "xyz100/usdc-perp");
    assert_eq!(orders[0].1.side, Side::Bid);
    assert_eq!(orders[0].1.size, dec!(2.5));
    assert_eq!(
        orders[0].1.tif,
        rengine_types::TimeInForce::ImmediateOrCancel
    );
    assert!(rx.try_recv().is_err(), "retry must not queue another order");
    tools
        .cancel(first["client_order_id"].as_str().unwrap())
        .unwrap();
    let ExecutionRequest::Orderbook(rengine_types::OrderActions::BulkCancel((
        account,
        cancellations,
        _,
    ))) = rx.try_recv().unwrap()
    else {
        panic!("expected cancellation");
    };
    assert_eq!(account, tools.config.account);
    assert_eq!(
        cancellations,
        vec![(
            "xyz100/usdc-perp".into(),
            rengine_types::OrderReference::ClientOrderId(
                first["client_order_id"].as_str().unwrap().into()
            )
        )]
    );
    assert!(tools.cancel("someone-elses-order").is_err());
    let mut exit = order("exit");
    exit.side = Side::Ask;
    exit.price = dec!(9.95);
    exit.reduce_only = true;
    tools.place(exit).unwrap();
    let ExecutionRequest::Orderbook(rengine_types::OrderActions::BulkPost((_, orders, _))) =
        rx.try_recv().unwrap()
    else {
        panic!("expected exit order");
    };
    assert_eq!(orders[0].1.tif, rengine_types::TimeInForce::ReduceOnly);
    assert_eq!(orders[0].1.side, Side::Ask);
    for id in ["third", "fourth"] {
        tools.place(order(id)).unwrap();
    }
    assert!(tools
        .place(order("fifth"))
        .unwrap_err()
        .to_string()
        .contains("budget exhausted"));
    assert_eq!(
        serde_json::from_value::<rengine_types::Decimal>(
            tools.snapshot()["submitted_notional"].clone()
        )
        .unwrap(),
        dec!(99.875)
    );
}

#[test]
fn unsafe_orders_and_closed_channel_do_not_consume_budget() {
    let (mut tools, mut rx) = fixture();
    tools.config.allow_trading = false;
    assert!(tools.place(order("readonly")).is_err());
    tools.config.allow_trading = true;
    let mut wrong_market = order("market");
    wrong_market.instrument = "btc/usdc-perp".into();
    let mut oversized = order("size");
    oversized.size = dec!(2.51);
    let mut zero = order("zero");
    zero.size = dec!(0);
    let mut precision = order("precision");
    precision.size = dec!(0.001);
    let mut off_market = order("price");
    off_market.price = dec!(9.8);
    let mut overflow = order("overflow");
    overflow.price = rengine_types::Decimal::MAX;
    for invalid in [
        wrong_market,
        oversized,
        zero,
        precision,
        off_market,
        overflow,
    ] {
        assert!(tools.place(invalid).is_err());
        assert!(rx.try_recv().is_err());
    }
    let key = tools.state.read().orderbooks.keys().next().unwrap().clone();
    let timestamp = tools.state.read().orderbooks[&key].received_at_ms;
    tools
        .state
        .write()
        .orderbooks
        .get_mut(&key)
        .unwrap()
        .received_at_ms = 0;
    assert!(tools
        .place(order("stale"))
        .unwrap_err()
        .to_string()
        .contains("stale"));
    tools
        .state
        .write()
        .orderbooks
        .get_mut(&key)
        .unwrap()
        .received_at_ms = timestamp;
    drop(rx);
    assert!(tools.place(order("closed")).is_err());
    assert_eq!(tools.snapshot()["submitted_notional"], "0");
}

struct Scripted {
    responses: Mutex<VecDeque<Value>>,
    requests: Arc<Mutex<Vec<Value>>>,
    hang: bool,
}

impl HttpTransport for Scripted {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            self.requests
                .lock()
                .push(serde_json::from_str(&request.body)?);
            if self.hang {
                return future::pending().await;
            }
            let block = self
                .responses
                .lock()
                .pop_front()
                .expect("unexpected provider request");
            let reason = if block["type"] == "tool_use" {
                "tool_use"
            } else {
                "end_turn"
            };
            let bytes = [
                json!({"type":"message_start","message":{"id":"msg_test","role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":block}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":1}}),
                json!({"type":"message_stop"}),
            ].iter().map(|event| format!("data: {event}\n\n")).collect::<String>().into_bytes();
            let mut headers = http::HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                http::HeaderValue::from_static("text/event-stream"),
            );
            Ok(HttpResponse::new(
                http::StatusCode::OK,
                headers,
                Box::pin(stream::once(async move { Ok::<_, HttpError>(bytes) })),
            ))
        })
    }
}

fn client(responses: Vec<Value>, hang: bool) -> (ClaudeClient, Arc<Mutex<Vec<Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    (
        ClaudeClient::with_api_key("https://mock.invalid/v1/messages", "test-key").with_transport(
            Scripted {
                responses: Mutex::new(responses.into()),
                requests: requests.clone(),
                hang,
            },
        ),
        requests,
    )
}

fn tool_call(id: &str, name: &str, input: Value) -> Value {
    json!({"type":"tool_use","id":id,"name":name,"input":input})
}

#[tokio::test]
async fn native_agent_reads_state_and_queues_a_short_without_mcp() {
    let (tools, mut rx) = fixture();
    let (client, requests) = client(
        vec![
            tool_call("read", "snapshot", json!({})),
            tool_call(
                "sell",
                "place_limit_order",
                json!({"request_id":"short-1","instrument":"xyz100/usdc-perp","side":"Ask","price":"9.95","size":"2","reduce_only":false}),
            ),
            json!({"type":"text","text":"Short order queued, not a confirmed fill."}),
        ],
        false,
    );
    let answer = decide(client, Arc::new(tools), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(answer, "Short order queued, not a confirmed fill.");
    let requests = requests.lock();
    assert_eq!(requests.len(), 3);
    let names: Vec<_> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["snapshot", "place_limit_order", "cancel_order"]);
    assert!(requests[1]["messages"]
        .to_string()
        .contains("xyz100/usdc-perp"));
    assert!(!requests[1]["messages"].to_string().contains("someone-else"));
    assert!(requests[2]["messages"].to_string().contains("queued"));
    let ExecutionRequest::Orderbook(rengine_types::OrderActions::BulkPost((_, orders, _))) =
        rx.try_recv().unwrap()
    else {
        panic!("expected order");
    };
    assert_eq!(orders[0].1.side, Side::Ask);
    assert_eq!(orders[0].1.price, dec!(9.95));
    assert_eq!(orders[0].1.size, dec!(2));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn model_request_budget_stops_an_endless_tool_loop() {
    let (mut tools, mut rx) = fixture();
    tools.config.max_model_requests = 2;
    let (client, requests) = client(
        vec![
            tool_call("one", "snapshot", json!({})),
            tool_call("two", "snapshot", json!({})),
        ],
        false,
    );
    let error = decide(client, Arc::new(tools), &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("model-request budget exhausted"),
        "{error:#}"
    );
    assert_eq!(requests.lock().len(), 2);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn timeout_and_shutdown_stop_a_stalled_provider() {
    for cancel in [false, true] {
        let (tools, mut rx) = fixture();
        let (client, _) = client(vec![], true);
        let stop = CancellationToken::new();
        if cancel {
            stop.cancel();
        }
        let result = timeout(
            Duration::from_secs(6),
            decide(client, Arc::new(tools), &stop),
        )
        .await;
        assert!(result.unwrap().is_err());
        assert!(rx.try_recv().is_err());
    }
}
