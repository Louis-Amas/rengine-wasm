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
use std::{collections::VecDeque, fs, future, path::Path, time::SystemTime};
use tokio::{
    net::TcpListener,
    sync::mpsc::{unbounded_channel, UnboundedReceiver},
    time::Instant,
};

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
    let snapshot = tools.snapshot().unwrap();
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
            tools.snapshot().unwrap()["submitted_notional"].clone()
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
    assert_eq!(tools.snapshot().unwrap()["submitted_notional"], "0");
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
            tool_call(
                "wake",
                "schedule_next",
                json!({"conditions":[
                {"kind":"price","instrument":"xyz100/usdc-perp","side":"ask","op":"gte","value":"11"},
                {"kind":"indicator","name":"momentum","op":"lt","value":"-2"}
            ],"after_secs":90,"note":"Recheck short invalidation and fills"}),
            ),
            json!({"type":"text","text":"Short order queued, not a confirmed fill."}),
        ],
        false,
    );
    let tools = Arc::new(tools);
    let answer = decide(client, tools.clone(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(answer, "Short order queued, not a confirmed fill.");
    assert_eq!(
        tools.snapshot().unwrap()["scheduling"]["pending_plan"]["conditions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let requests = requests.lock();
    assert_eq!(requests.len(), 4);
    let names: Vec<_> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "snapshot",
            "place_limit_order",
            "cancel_order",
            "schedule_next"
        ]
    );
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
async fn finite_decisions_survive_restart_and_invalid_storage_fails_closed() {
    let directory = tempfile::tempdir().unwrap();
    let (mut tools, _) = fixture();
    tools.config.max_decisions = Some(2);
    tools.config.decision_budget_file = Some(directory.path().join("budget.json"));
    tools.config.interval_secs = 1;
    tools.config.min_wake_secs = 1;
    tools.config.max_model_requests = 1;
    tools.config.validate().unwrap();
    let (client, requests) = client(
        vec![
            tool_call(
                "first-decision-exhausts-request-budget",
                "snapshot",
                json!({}),
            ),
            json!({"type":"text","text":"Hold"}),
        ],
        false,
    );
    let tools = Arc::new(tools);
    let stop = CancellationToken::new();
    for _ in 0..2 {
        timeout(
            Duration::from_secs(6),
            run_loop(client.clone().into(), tools.clone(), stop.clone()),
        )
        .await
        .unwrap();
        assert_eq!(requests.lock().len(), 2);
    }
    let path = tools.config.decision_budget_file.as_ref().unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "2");
    fs::write(path, "broken").unwrap();
    run_loop(client.into(), tools, stop).await;
    assert_eq!(requests.lock().len(), 2);
}

#[tokio::test]
async fn warmup_can_be_cancelled_without_spending_a_decision() {
    let directory = tempfile::tempdir().unwrap();
    let (mut tools, _) = fixture();
    let path = directory.path().join("budget.json");
    tools.config.max_decisions = Some(1);
    tools.config.decision_budget_file = Some(path.clone());
    tools.config.initial_delay_secs = 3600;
    let (client, requests) = client(vec![], false);
    let stop = CancellationToken::new();
    let task = tokio::spawn(run_loop(client.into(), Arc::new(tools), stop.clone()));
    sleep(Duration::from_millis(20)).await;
    stop.cancel();
    timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(requests.lock().is_empty());
    assert!(!path.exists());
}

#[tokio::test]
async fn native_build_tool_saves_artifacts_without_trading_or_accepting_paths() {
    use axum::{routing::post, Json, Router};
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let builds = Arc::new(AtomicU32::new(0));
    let recorded_builds = builds.clone();
    let app = Router::new().route("/build", post(move |Json(payload): Json<Value>| {
        let builds = recorded_builds.clone();
        async move {
            builds.fetch_add(1, Ordering::SeqCst);
            assert_eq!(payload["name"], "nvda_ema");
            assert_eq!(payload["files"], json!({"src/lib.rs": "reviewed source"}));
            Json(json!({"success": true, "wasm_base64": STANDARD.encode(b"\0asmtest"), "build_log": "built"}))
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let directory = tempfile::tempdir().unwrap();
    let (mut tools, mut rx) = fixture();
    tools.config.component_builder = Some(crate::ComponentBuilderConfig {
        url: format!("http://{address}"),
        artifact_dir: directory.path().to_owned(),
    });
    let (client, requests) = client(
        vec![
            tool_call(
                "bad",
                "build_component",
                json!({"name":"../escape", "component_type":"transformer", "source":"bad"}),
            ),
            tool_call(
                "good",
                "build_component",
                json!({"name":"nvda_ema", "component_type":"transformer", "source":"reviewed source"}),
            ),
            json!({"type":"text","text":"Built only."}),
        ],
        false,
    );
    assert_eq!(
        decide(client, Arc::new(tools), &CancellationToken::new())
            .await
            .unwrap(),
        "Built only."
    );
    let requests = requests.lock();
    let results: Vec<_> = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "tool_result")
        .collect();
    assert!(results
        .iter()
        .any(|r| r["tool_use_id"] == "bad" && r["is_error"] == true));
    let result = results.iter().find(|r| r["tool_use_id"] == "good").unwrap();
    let value: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(value["activated"], false);
    let artifact = Path::new(value["artifact"].as_str().unwrap());
    assert!(artifact.starts_with(directory.path()));
    assert_eq!(fs::read(artifact).unwrap(), b"\0asmtest");
    assert_eq!(
        fs::read_to_string(artifact.with_extension("rs")).unwrap(),
        "reviewed source"
    );
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    assert!(rx.try_recv().is_err());
    server.abort();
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

#[tokio::test]
async fn codex_uses_only_scoped_native_tools_and_enforces_order_limits() {
    use axum::{routing::post, Json, Router};

    let calls = Arc::new(AtomicU32::new(0));
    let received = calls.clone();
    let app = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
        let calls = received.clone();
        async move {
            let tools = body["input"].as_array().unwrap().iter()
                .find(|item| item["type"] == "additional_tools").unwrap();
            let mut names: Vec<_> = tools["tools"].as_array().unwrap().iter()
                .map(|t| t["name"].as_str().unwrap()).collect();
            names.sort_unstable();
            assert_eq!(names, ["cancel_order", "exec", "place_limit_order", "schedule_next", "snapshot", "wait"]);
            assert_eq!(body["store"], false);
            let index = calls.fetch_add(1, Ordering::SeqCst);
            let item = match index {
                0 => json!({"type":"function_call","id":"fc_read","call_id":"read","name":"snapshot","arguments":"{}","status":"completed"}),
                1 | 2 => {
                    assert!(body["input"].to_string().contains("xyz100/usdc-perp"));
                    assert!(!body["input"].to_string().contains("someone-else"));
                    if index == 2 {
                        assert!(body["input"].to_string().contains("per-order notional limit exceeded"));
                    }
                    let id = if index == 1 { "oversized" } else { "bounded" };
                    let args = json!({"request_id":id,"instrument":"xyz100/usdc-perp","side":"Ask","price":"9.95","size":if index == 1 {"200"} else {"2"},"reduce_only":false});
                    json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":"place_limit_order","arguments":args.to_string(),"status":"completed"})
                }
                3 => {
                    assert!(body["input"].to_string().contains("queued"));
                    json!({"type":"message","id":"msg_final","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Bounded order queued, not filled.","annotations":[]}]})
                }
                _ => panic!("unexpected request"),
            };
            let response_id = format!("resp_{index}");
            let events = [
                json!({"type":"response.created","response":{"id":response_id,"status":"in_progress","output":[]}}),
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
                json!({"type":"response.completed","response":{"id":response_id,"status":"completed","output":[item],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}),
            ];
            let sse = events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect::<String>();
            ([(header::CONTENT_TYPE, "text/event-stream")], sse)
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = OpenAi::builder("offline-test-key")
        .api_base_url(format!("http://{address}/v1"))
        .http_layer(RequestBudget(AtomicU32::new(4)))
        .store(false)
        .build()
        .unwrap();
    let (mut tools, mut rx) = fixture();
    tools.config.turn_timeout_secs = 10;
    let tools = Arc::new(tools);
    let stop = CancellationToken::new();
    let agent = build_codex_agent(client, tools.clone(), stop.clone()).unwrap();
    let answer = run_decision(agent, tools, stop).await.unwrap();
    assert_eq!(answer, "Bounded order queued, not filled.");
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let ExecutionRequest::Orderbook(rengine_types::OrderActions::BulkPost((_, orders, _))) =
        rx.try_recv().unwrap()
    else {
        panic!("expected bounded order");
    };
    assert_eq!(orders[0].1.side, Side::Ask);
    assert_eq!(orders[0].1.price, dec!(9.95));
    assert_eq!(orders[0].1.size, dec!(2));
    assert!(rx.try_recv().is_err());
    server.abort();
}

#[tokio::test(start_paused = true)]
async fn multiple_wakes_are_one_shot_scoped_and_cooldown_limited() {
    let (tools, mut orders) = fixture();
    let handler = ToolHandler {
        tools: Arc::new(tools),
        stop: CancellationToken::new(),
    };
    let plan = json!({"conditions":[
        {"kind":"price","instrument":"xyz100/usdc-perp","side":"ask","op":"lt","value":"9.97"},
        {"kind":"indicator","name":"momentum","op":"gt","value":"2"}
    ],"after_secs":null,"note":"Watch entry or momentum"});
    handler
        .execute("schedule_next", plan.clone())
        .await
        .unwrap();
    let mut bad = plan;
    bad["conditions"][0]["instrument"] = json!("not-allowed/usdc-perp");
    assert!(handler.execute("schedule_next", bad).await.is_err());
    let tools = &handler.tools;
    tools
        .state
        .write()
        .indicators
        .insert("momentum".into(), dec!(2));
    let stop = CancellationToken::new();
    let mut wait = Box::pin(wait_for_wake(tools, &stop));
    // Ask=10 does not pass <9.97 even though bid=9.95 would. gt excludes equality.
    assert!(timeout(Duration::from_secs(31), &mut wait).await.is_err());
    tools
        .state
        .write()
        .indicators
        .insert("momentum".into(), dec!(2.1));
    let wake = wait.await.unwrap();
    assert_eq!(wake["reason"], "condition");
    assert_eq!(wake["condition"]["name"], "momentum");
    assert_eq!(wake["observed_value"], "2.1");
    assert_eq!(wake["note"], "Watch entry or momentum");
    // It does not repeat merely because the indicator stays true.
    let start = Instant::now();
    assert_eq!(
        wait_for_wake(tools, &stop).await.unwrap()["reason"],
        "fallback"
    );
    assert_eq!(
        start.elapsed(),
        Duration::from_secs(tools.config.interval_secs)
    );

    handler
        .execute(
            "schedule_next",
            json!({"conditions":[
        {"kind":"price","instrument":"xyz100/usdc-perp","side":"bid","op":"lte","value":"9.95"}
    ],"after_secs":null,"note":"Bid equality counts"}),
        )
        .await
        .unwrap();
    let mut wait = Box::pin(wait_for_wake(tools, &stop));
    assert!(timeout(Duration::from_secs(29), &mut wait).await.is_err());
    let wake = wait.await.unwrap();
    assert_eq!(wake["observed_value"], "9.95");
    assert!(orders.try_recv().is_err(), "waking never submits a trade");
}

#[tokio::test(start_paused = true)]
#[allow(
    clippy::await_holding_lock,
    reason = "simulate crank contention: scheduler must skip the locked state and still wake on its timer"
)]
async fn wake_plans_replace_validate_and_fall_back_with_missing_stale_or_busy_state() {
    let (tools, _) = fixture();
    let handler = ToolHandler {
        tools: Arc::new(tools),
        stop: CancellationToken::new(),
    };
    let plan = json!({"conditions":[
        {"kind":"price","instrument":"xyz100/usdc-perp","side":"ask","op":"gte","value":"10"},
        {"kind":"indicator","name":"missing","op":"lte","value":"0"}
    ],"after_secs":null,"note":"Original plan"});
    let tools = &handler.tools;
    let stop = CancellationToken::new();
    handler
        .execute("schedule_next", plan.clone())
        .await
        .unwrap();
    assert_eq!(
        wait_for_wake(tools, &stop).await.unwrap()["observed_value"],
        "10"
    );
    for invalid in [
        json!({"conditions":[],"after_secs":1,"note":"too soon"}),
        json!({"conditions":[],"after_secs":86401,"note":"too late"}),
        json!({"conditions":vec![plan["conditions"][0].clone();17],"after_secs":null,"note":"too many"}),
    ] {
        assert!(handler.execute("schedule_next", invalid).await.is_err());
    }
    handler
        .execute("schedule_next", plan.clone())
        .await
        .unwrap();
    handler
        .execute(
            "schedule_next",
            json!({"conditions":[],"after_secs":45,"note":"Replacement"}),
        )
        .await
        .unwrap();
    let start = Instant::now();
    let wake = wait_for_wake(tools, &stop).await.unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(45));
    assert_eq!(wake["reason"], "timer");
    assert_eq!(wake["note"], "Replacement");
    // No fresh prices and no such indicator: fallback still wakes the agent.
    tools
        .state
        .write()
        .orderbooks
        .values_mut()
        .next()
        .unwrap()
        .received_at_ms = 0;
    handler
        .execute("schedule_next", plan.clone())
        .await
        .unwrap();
    assert_eq!(
        wait_for_wake(tools, &stop).await.unwrap()["reason"],
        "fallback"
    );
    handler
        .execute("schedule_next", plan.clone())
        .await
        .unwrap();
    let guard = tools.state.write();
    assert_eq!(
        wait_for_wake(tools, &stop).await.unwrap()["reason"],
        "fallback"
    );
    drop(guard);
    handler.execute("schedule_next", plan).await.unwrap();
    let mut wait = Box::pin(wait_for_wake(tools, &stop));
    assert!(timeout(Duration::from_secs(31), &mut wait).await.is_err());
    stop.cancel();
    assert!(wait.await.is_none());
}

#[tokio::test]
async fn wake_reason_and_note_reach_the_next_fresh_model_session() {
    let (tools, _) = fixture();
    *tools.wake_context.lock() = json!({"reason":"condition","note":"Recheck NVDA thesis 123"});
    let snapshot = tools.snapshot().unwrap();
    assert!(snapshot["snapshot_at_ms"].as_u64().unwrap() > 0);
    assert_eq!(snapshot["wake_context"]["note"], "Recheck NVDA thesis 123");
    let (client, requests) = client(vec![json!({"type":"text","text":"Hold"})], false);
    decide(client, Arc::new(tools), &CancellationToken::new())
        .await
        .unwrap();
    assert!(requests.lock()[0]["messages"]
        .to_string()
        .contains("Recheck NVDA thesis 123"));
}

#[tokio::test]
async fn supervisor_lease_pauses_entries_and_ai_but_keeps_exits_available() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("permit.json");
    let (mut tools, mut rx) = fixture();
    tools.config.trading_permit_file = Some(path.clone());
    let tools = Arc::new(tools);
    assert!(tools.place(order("missing")).is_err());
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    for permit in [
        json!({"allow_entries":true,"valid_until_ms":now - 1}),
        json!({"allow_entries":false,"valid_until_ms":now + 20000}),
        json!({"allow_entries":true,"valid_until_ms":now + 60000}),
        json!({"broken":true}),
    ] {
        fs::write(&path, permit.to_string()).unwrap();
        assert!(tools.place(order("blocked")).is_err());
        assert!(rx.try_recv().is_err());
    }
    let (client, calls) = client(vec![json!({"type":"text","text":"Hold"})], false);
    let stop = CancellationToken::new();
    let task = tokio::spawn(run_loop(client.into(), tools.clone(), stop.clone()));
    sleep(Duration::from_millis(50)).await;
    assert!(calls.lock().is_empty(), "no paid request during pause");
    let mut exit = order("exit-while-paused");
    exit.reduce_only = true;
    tools.place(exit).unwrap();
    assert!(rx.try_recv().is_ok());
    fs::write(
        &path,
        json!({"allow_entries":true,"valid_until_ms":now + 20000}).to_string(),
    )
    .unwrap();
    tools.place(order("recovered")).unwrap();
    assert!(rx.try_recv().is_ok());
    timeout(Duration::from_secs(4), async {
        while calls.lock().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    task.await.unwrap();
    assert_eq!(calls.lock().len(), 1);
}
