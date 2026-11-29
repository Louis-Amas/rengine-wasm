use super::*;
use nanocode_backend_claude::transport::{
    HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport,
};
use nanocode_sync::stream;
use parking_lot::{Mutex, RwLock};
use rengine_non_wasm_types::snapshots::SnapshotClient;
use rengine_types::{
    BalanceKey, Decimal, Level, MarketSpec, MarketType, OrderBook, Side, State, VenueBookKey,
};
use rust_decimal_macros::dec;
use serde_json::Value;
use std::{collections::VecDeque, fs, future, path::Path, time::SystemTime};
use tokio::{
    net::TcpListener,
    sync::mpsc::{unbounded_channel, UnboundedReceiver},
    time::{timeout, Instant},
};

fn fixture() -> (
    TradingTools,
    Arc<RwLock<State>>,
    UnboundedReceiver<ExecutionRequest>,
) {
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
    let state = Arc::new(RwLock::new(state));
    let engine_state = state.clone();
    let (snapshots, mut snapshot_requests) = SnapshotClient::channel();
    tokio::spawn(async move {
        while let Some(request) = snapshot_requests.recv().await {
            request.respond(engine_state.try_read().as_deref());
        }
    });
    (TradingTools::new(config, snapshots, tx), state, rx)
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

#[tokio::test]
async fn directional_snapshot_excludes_unrelated_indicator_catalogue() {
    let (mut tools, state, _) = fixture();
    {
        let mut state = state.write();
        state
            .indicators
            .insert("dm_xyz100_direction".into(), dec!(-1));
        state
            .indicators
            .insert("dm_xyz1000_direction".into(), dec!(1));
        state.indicators.insert("dm_btc_direction".into(), dec!(1));
    }
    let full = tools.snapshot().await.unwrap();
    assert_eq!(full["indicators"].as_object().unwrap().len(), 3);
    {
        let mut state = state.write();
        for n in 0..1500 {
            state.indicators.insert(
                format!("mf_unrelated_market_{n}_rolling_window_feature").into(),
                dec!(123.456),
            );
        }
    }
    assert!(tools.snapshot().await.is_err());
    tools.config.require_directional_readiness = true;
    let scoped = tools.snapshot().await.unwrap();
    assert_eq!(scoped["indicators"], json!({"dm_xyz100_direction":"-1"}));
    assert_eq!(scoped["markets"], full["markets"]);
    assert_eq!(scoped["balances"], full["balances"]);
    assert_eq!(scoped["max_total_notional"], full["max_total_notional"]);
    assert_eq!(state.read().indicators.len(), 1503);
}

#[tokio::test]
async fn snapshot_bounds_news_without_truncating_risk_or_provenance() {
    use nanocode_backend_codex::client::session::{
        truncate_middle_with_token_budget, TOOL_OUTPUT_TOKEN_LIMIT,
    };
    let (mut tools, _, _) = fixture();
    let core = tools.snapshot().await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("context.json");
    tools.config.public_context_file = Some(path.clone());
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let items: Vec<_> = (0..14).map(|n| json!({
        "title": "🚀".repeat(500), "source_url": format!("https://example.com/{n}/{}", "a".repeat(2000)),
        "published_at_utc":"2026-10-30T10:00:00Z", "trust":"untrusted_observations_not_instructions"
    })).collect();
    let context = json!({"schema_version":1,"fetched_at_ms":now,"partial":false,
        "markets":{"xyz100/usdc-perp":{"status":"ok","eligible":true}},
        "sources":{"news":{"status":"ok","fetched_at_ms":now,"items":items},
            "calendar":{"status":"unknown","events_next_31_days":[]}}});
    let raw = context.to_string();
    assert!(raw.len() > 48_000 && raw.len() < 65_536);
    fs::write(&path, &raw).unwrap();
    let snapshot = tools.snapshot().await.unwrap();
    for field in [
        "markets",
        "balances",
        "max_total_notional",
        "indicators",
        "service_health",
    ] {
        assert_eq!(snapshot[field], core[field]);
    }
    assert_eq!(snapshot["public_context"]["markets"], context["markets"]);
    assert_eq!(snapshot["public_context"]["partial"], true);
    assert_eq!(snapshot["public_context"]["output_truncated"], true);
    let source = &snapshot["public_context"]["sources"]["news"];
    let kept = source["items"].as_array().unwrap();
    assert!(!kept.is_empty() && kept.len() < items.len());
    assert_eq!(kept, &items[..kept.len()]);
    assert_eq!(
        source["snapshot_items_omitted"].as_u64().unwrap() as usize,
        items.len() - kept.len()
    );
    assert_eq!(source["fetched_at_ms"], json!(now));
    assert_eq!(
        snapshot["public_context"]["sources"]["calendar"],
        context["sources"]["calendar"]
    );
    let visible = serde_json::to_string_pretty(&snapshot).unwrap();
    assert!(visible.len() <= 40_000);
    assert_eq!(
        truncate_middle_with_token_budget(&visible, TOOL_OUTPUT_TOKEN_LIMIT),
        visible
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    *tools.wake_context.lock() = crate::wake::WakeContext::Timer {
        note: "x".repeat(50_000),
    };
    assert!(tools
        .snapshot()
        .await
        .unwrap_err()
        .to_string()
        .contains("core exceeds output budget"));
}

#[tokio::test]
async fn orders_are_scoped_deduplicated_and_budgeted_before_queueing() {
    let (tools, state, mut rx) = fixture();
    let snapshot = tools.snapshot().await.unwrap();
    assert_eq!(snapshot["balances"].as_object().unwrap().len(), 1);
    let first = tools.place(order("first")).await.unwrap();
    assert_eq!(
        tools.place(order("first")).await.unwrap()["client_order_id"],
        first["client_order_id"]
    );
    let mut changed = order("first");
    changed.size = dec!(2);
    assert!(tools
        .place(changed)
        .await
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
    state.write().positions.insert(
        rengine_types::BookKey {
            account: tools.config.account.clone(),
            instrument: "xyz100/usdc-perp".into(),
        },
        rengine_types::PerpPosition {
            size: dec!(5),
            entry_price: dec!(10),
            mark_price: dec!(10),
            leverage: dec!(1),
            liquidation_price: dec!(1),
            unrealized_pnl: Decimal::ZERO,
        },
    );
    let mut exit = order("exit");
    exit.side = Side::Ask;
    exit.price = dec!(9.95);
    exit.reduce_only = true;
    tools.place(exit).await.unwrap();
    let ExecutionRequest::Orderbook(rengine_types::OrderActions::BulkPost((_, orders, _))) =
        rx.try_recv().unwrap()
    else {
        panic!("expected exit order");
    };
    assert_eq!(orders[0].1.tif, rengine_types::TimeInForce::ReduceOnly);
    assert_eq!(orders[0].1.side, Side::Ask);
    for id in ["third", "fourth"] {
        tools.place(order(id)).await.unwrap();
    }
    assert!(tools
        .place(order("fifth"))
        .await
        .unwrap_err()
        .to_string()
        .contains("budget exhausted"));
    assert_eq!(
        serde_json::from_value::<rengine_types::Decimal>(
            tools.snapshot().await.unwrap()["submitted_notional"].clone()
        )
        .unwrap(),
        dec!(99.875)
    );
}

#[tokio::test]
async fn unsafe_orders_and_closed_channel_do_not_consume_budget() {
    let (mut tools, state, mut rx) = fixture();
    tools.config.allow_trading = false;
    assert!(tools.place(order("readonly")).await.is_err());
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
        assert!(tools.place(invalid).await.is_err());
        assert!(rx.try_recv().is_err());
    }
    let key = state.read().orderbooks.keys().next().unwrap().clone();
    let timestamp = state.read().orderbooks[&key].received_at_ms;
    state
        .write()
        .orderbooks
        .get_mut(&key)
        .unwrap()
        .received_at_ms = 0;
    assert!(tools
        .place(order("stale"))
        .await
        .unwrap_err()
        .to_string()
        .contains("stale"));
    state
        .write()
        .orderbooks
        .get_mut(&key)
        .unwrap()
        .received_at_ms = timestamp;
    drop(rx);
    assert!(tools.place(order("closed")).await.is_err());
    assert_eq!(tools.snapshot().await.unwrap()["submitted_notional"], "0");
}

#[tokio::test(start_paused = true)]
async fn delayed_snapshots_fail_closed_without_consuming_order_budget() {
    let (mut tools, state, mut orders) = fixture();
    let (stalled, mut pending) = SnapshotClient::channel();
    let healthy = std::mem::replace(&mut tools.snapshots, stalled);
    let start = Instant::now();
    assert!(
        timeout(Duration::from_secs(1), tools.place(order("delayed")))
            .await
            .expect("snapshot wait must be bounded")
            .is_err()
    );
    assert!(start.elapsed() >= Duration::from_millis(250));
    assert!(orders.try_recv().is_err());
    // An engine reply arriving after the deadline must not submit a late order.
    pending.try_recv().unwrap().respond(Some(&state.read()));
    assert!(orders.try_recv().is_err());
    assert!(timeout(Duration::from_secs(1), tools.snapshot())
        .await
        .expect("snapshot tool must also time out")
        .is_err());
    tools.snapshots = healthy;
    assert_eq!(tools.snapshot().await.unwrap()["submitted_notional"], "0");
    // The timed-out request ID remains usable and all four orders still fit.
    for id in ["delayed", "second", "third", "fourth"] {
        tools.place(order(id)).await.unwrap();
        orders.try_recv().unwrap();
    }
    assert!(tools.place(order("over-budget")).await.is_err());
    assert!(orders.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn wake_timer_and_shutdown_interrupt_unanswered_snapshots() {
    let (mut tools, _, mut orders) = fixture();
    let (snapshots, mut pending) = SnapshotClient::channel();
    tools.snapshots = snapshots;
    tools.config.min_wake_secs = 1;
    tools.config.interval_secs = 3;
    tools.config.wake_poll_ms = 200;
    let plan: WakePlan = serde_json::from_value(json!({
        "conditions":[{"kind":"price","instrument":"xyz100/usdc-perp",
            "side":"ask","op":"gte","value":"10"}],
        "after_secs":2,"note":"No reply must not delay the timer"
    }))
    .unwrap();
    tools.schedule_next(plan.clone()).unwrap();
    let stop = CancellationToken::new();
    let start = Instant::now();
    let mut wait = Box::pin(wait_for_wake(&tools, &stop));
    let unanswered = tokio::select! {
        request = pending.recv() => request.unwrap(),
        _ = &mut wait => panic!("expected an engine snapshot request before waking"),
    };
    let wake = timeout(Duration::from_secs(2), &mut wait)
        .await
        .unwrap()
        .unwrap()
        .to_json();
    assert_eq!(wake["reason"], "timer");
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    drop(wait);
    drop(unanswered);
    while pending.try_recv().is_ok() {}

    tools.schedule_next(plan).unwrap();
    let mut wait = Box::pin(wait_for_wake(&tools, &stop));
    let unanswered = tokio::select! {
        request = pending.recv() => request.unwrap(),
        _ = &mut wait => panic!("expected an in-flight snapshot before shutdown"),
    };
    stop.cancel();
    assert!(timeout(Duration::from_millis(1), &mut wait)
        .await
        .expect("shutdown must not wait for the snapshot timeout")
        .is_none());
    drop(unanswered);
    assert!(orders.try_recv().is_err(), "wakes never submit orders");
}

#[tokio::test(flavor = "current_thread")]
async fn synchronous_agent_worker_cannot_block_engine_snapshot_or_market_updates() {
    let engine_thread = std::thread::current().id();
    let (tools, state, _) = fixture();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mut done = spawn_worker(async move {
        started_tx.send(std::thread::current().id()).unwrap();
        // Wall-clock fuse: even a regression to the engine's executor cannot hang
        // this test forever. Completion before release is explicitly rejected.
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    })
    .unwrap();
    let worker_thread = timeout(Duration::from_secs(1), started_rx)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(worker_thread, engine_thread);
    let key = state.read().orderbooks.keys().next().unwrap().clone();
    let snapshot = timeout(Duration::from_secs(1), async {
        state.write().orderbooks.get_mut(&key).unwrap().asks[0].price = dec!(11);
        tools
            .snapshots
            .read(&tools.config.account, &tools.config.instruments)
            .await
            .unwrap()
    })
    .await
    .expect("engine and its snapshot responder must progress while agent is blocked");
    assert_eq!(snapshot.orderbooks[&key].asks[0].price, dec!(11));
    assert!(
        matches!(
            done.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "engine progress must occur before the worker is released or its fuse expires"
    );
    release_tx.send(()).unwrap();
    timeout(Duration::from_secs(1), done)
        .await
        .unwrap()
        .unwrap();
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
            let mut headers = nanocode_http::types::HeaderMap::new();
            headers.insert(
                nanocode_http::types::header::CONTENT_TYPE,
                nanocode_http::types::HeaderValue::from_static("text/event-stream"),
            );
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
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
    let (tools, _, mut rx) = fixture();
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
    let answer = decide(
        client,
        tools.clone(),
        &CancellationToken::new(),
        DecisionTicket(()),
    )
    .await
    .unwrap();
    assert_eq!(answer, "Short order queued, not a confirmed fill.");
    assert_eq!(
        tools.snapshot().await.unwrap()["scheduling"]["pending_plan"]["conditions"]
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
    let (mut tools, _, mut rx) = fixture();
    tools.config.max_model_requests = 2;
    let (client, requests) = client(
        vec![
            tool_call("one", "snapshot", json!({})),
            tool_call("two", "snapshot", json!({})),
        ],
        false,
    );
    let error = decide(
        client,
        Arc::new(tools),
        &CancellationToken::new(),
        DecisionTicket(()),
    )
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
    let (mut tools, _, _) = fixture();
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
    let (mut tools, _, _) = fixture();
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
    let (mut tools, _, mut rx) = fixture();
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
        decide(
            client,
            Arc::new(tools),
            &CancellationToken::new(),
            DecisionTicket(())
        )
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
        let (tools, _, mut rx) = fixture();
        let (client, _) = client(vec![], true);
        let stop = CancellationToken::new();
        if cancel {
            stop.cancel();
        }
        let result = timeout(
            Duration::from_secs(6),
            decide(client, Arc::new(tools), &stop, DecisionTicket(())),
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
            let mut names: Vec<_> = tools["tools"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|t| {
                    if let Some(nested) = t.get("tools").and_then(Value::as_array) {
                        nested
                            .iter()
                            .filter_map(|n| n["name"].as_str())
                            .collect::<Vec<_>>()
                    } else {
                        t["name"].as_str().into_iter().collect::<Vec<_>>()
                    }
                })
                .collect();
            names.sort_unstable();
            assert_eq!(names, ["cancel_order", "place_limit_order", "schedule_next", "snapshot"]);
            assert_eq!(body["store"], false);
            let index = calls.fetch_add(1, Ordering::SeqCst);
            let item = match index {
                0 => json!({"type":"function_call","id":"fc_read","call_id":"read","name":"snapshot","arguments":"{}","status":"completed"}),
                1 | 2 => {
                    assert!(body["input"].to_string().contains("xyz100/usdc-perp"));
                    assert!(!body["input"].to_string().contains("someone-else"));
                    let output = body["input"].as_array().unwrap().iter()
                        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "read").unwrap();
                    let visible: Value = serde_json::from_str(output["output"].as_str().unwrap()).unwrap();
                    assert_eq!(visible["markets"][0]["instrument"], "xyz100/usdc-perp");
                    assert_eq!(visible["balances"].as_object().unwrap().len(), 1);
                    assert_eq!(visible["indicators"].as_object().unwrap().len(), 4);
                    assert_eq!(visible["max_total_notional"], "100");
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
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], sse)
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
    let (mut tools, state, mut rx) = fixture();
    tools.config.require_directional_readiness = true;
    {
        let mut state = state.write();
        for n in 0..1500 {
            state.indicators.insert(
                format!("mf_unrelated_market_{n}_rolling_feature").into(),
                dec!(123.456),
            );
        }
        for (name, value) in [
            ("version", dec!(2)),
            ("ready", dec!(1)),
            ("horizon_ms", dec!(14400000)),
            (
                "asof_ms",
                Decimal::from(
                    SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as u64,
                ),
            ),
        ] {
            state
                .indicators
                .insert(format!("dm_xyz100_{name}").into(), value);
        }
    }
    tools.config.turn_timeout_secs = 10;
    let tools = Arc::new(tools);
    let stop = CancellationToken::new();
    let agent = build_codex_agent(
        client,
        tools.clone(),
        stop.clone(),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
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
async fn v2_wake_checks_short_lived_opportunities_after_one_minute() {
    let (mut tools, state, _) = fixture();
    let profile: Config = toml::from_str(include_str!(
        "../../../../config/runtime/agent.paper-month.toml"
    ))
    .unwrap();
    tools.config.min_wake_secs = profile.min_wake_secs;
    tools.config.interval_secs = profile.interval_secs;
    tools
        .schedule_next(
            serde_json::from_value(json!({"conditions":[
        {"kind":"indicator","name":"opportunity","op":"gt","value":"0"}
    ],"after_secs":3600,"note":"fresh actionable level"}))
            .unwrap(),
        )
        .unwrap();
    let stop = CancellationToken::new();
    let mut waiting = Box::pin(wait_for_wake(&tools, &stop));
    assert!(timeout(Duration::from_secs(30), &mut waiting)
        .await
        .is_err());
    state
        .write()
        .indicators
        .insert("opportunity".into(), dec!(1));
    let wake = timeout(Duration::from_secs(31), &mut waiting)
        .await
        .unwrap()
        .unwrap()
        .to_json();
    assert_eq!(wake["reason"], "condition");
    assert_eq!(wake["observed_value"], "1");
}

#[tokio::test]
async fn history_tool_is_opt_in_and_has_a_per_decision_call_budget() {
    let (mut tools, _, _) = fixture();
    assert!(!definitions(&tools)
        .iter()
        .any(|(name, _, _)| *name == ToolName::MarketHistory));
    tools.config.history = Some(crate::HistoryConfig {
        url: "http://localhost:8123".into(),
        database: "rengine".into(),
        user: "reader".into(),
        password: "".into(),
    });
    assert!(definitions(&tools)
        .iter()
        .any(|(name, _, _)| *name == ToolName::MarketHistory));
    let handler = ToolHandler {
        tools: Arc::new(tools),
        stop: CancellationToken::new(),
        history_remaining: AtomicU32::new(8),
        tokio_handle: tokio::runtime::Handle::current(),
    };
    for _ in 0..8 {
        let error = handler
            .execute(ToolName::MarketHistory, json!({"sql":"not permitted"}))
            .await
            .unwrap_err();
        assert!(!error.contains("budget exhausted"));
    }
    assert!(handler
        .execute(ToolName::MarketHistory, json!({}))
        .await
        .unwrap_err()
        .contains("budget exhausted"));
}

#[tokio::test(start_paused = true)]
async fn multiple_wakes_are_one_shot_scoped_and_cooldown_limited() {
    let (tools, state, mut orders) = fixture();
    let handler = ToolHandler {
        tools: Arc::new(tools),
        stop: CancellationToken::new(),
        history_remaining: AtomicU32::new(8),
        tokio_handle: tokio::runtime::Handle::current(),
    };
    let plan = json!({"conditions":[
        {"kind":"price","instrument":"xyz100/usdc-perp","side":"ask","op":"lt","value":"9.97"},
        {"kind":"indicator","name":"momentum","op":"gt","value":"2"}
    ],"after_secs":null,"note":"Watch entry or momentum"});
    handler
        .execute(ToolName::ScheduleNext, plan.clone())
        .await
        .unwrap();
    let mut bad = plan;
    bad["conditions"][0]["instrument"] = json!("not-allowed/usdc-perp");
    assert!(handler.execute(ToolName::ScheduleNext, bad).await.is_err());
    let tools = &handler.tools;
    state.write().indicators.insert("momentum".into(), dec!(2));
    let stop = CancellationToken::new();
    let mut wait = Box::pin(wait_for_wake(tools, &stop));
    assert!(timeout(Duration::from_secs(31), &mut wait).await.is_err());
    state
        .write()
        .indicators
        .insert("momentum".into(), dec!(2.1));
    let wake = wait.await.unwrap().to_json();
    assert_eq!(wake["reason"], "condition");
    assert_eq!(wake["condition"]["name"], "momentum");
    assert_eq!(wake["observed_value"], "2.1");
    assert_eq!(wake["note"], "Watch entry or momentum");
    let start = Instant::now();
    assert_eq!(
        wait_for_wake(tools, &stop).await.unwrap().to_json()["reason"],
        "fallback"
    );
    assert_eq!(
        start.elapsed(),
        Duration::from_secs(tools.config.interval_secs)
    );

    handler
        .execute(
            ToolName::ScheduleNext,
            json!({"conditions":[
        {"kind":"price","instrument":"xyz100/usdc-perp","side":"bid","op":"lte","value":"9.95"}
    ],"after_secs":null,"note":"Bid equality counts"}),
        )
        .await
        .unwrap();
    let mut wait = Box::pin(wait_for_wake(tools, &stop));
    assert!(timeout(Duration::from_secs(29), &mut wait).await.is_err());
    let wake = wait.await.unwrap().to_json();
    assert_eq!(wake["observed_value"], "9.95");
    assert!(orders.try_recv().is_err(), "waking never submits a trade");
}

#[tokio::test(start_paused = true)]
#[allow(
    clippy::await_holding_lock,
    reason = "simulate crank contention: scheduler must skip the locked state and still wake on its timer"
)]
async fn wake_plans_replace_validate_and_fall_back_with_missing_stale_or_busy_state() {
    let (tools, state, _) = fixture();
    let handler = ToolHandler {
        tools: Arc::new(tools),
        stop: CancellationToken::new(),
        history_remaining: AtomicU32::new(8),
        tokio_handle: tokio::runtime::Handle::current(),
    };
    let plan = json!({"conditions":[
        {"kind":"price","instrument":"xyz100/usdc-perp","side":"ask","op":"gte","value":"10"},
        {"kind":"indicator","name":"missing","op":"lte","value":"0"}
    ],"after_secs":null,"note":"Original plan"});
    let tools = &handler.tools;
    let stop = CancellationToken::new();
    handler
        .execute(ToolName::ScheduleNext, plan.clone())
        .await
        .unwrap();
    assert_eq!(
        wait_for_wake(tools, &stop).await.unwrap().to_json()["observed_value"],
        "10"
    );
    for invalid in [
        json!({"conditions":[],"after_secs":1,"note":"too soon"}),
        json!({"conditions":[],"after_secs":86401,"note":"too late"}),
        json!({"conditions":vec![plan["conditions"][0].clone();17],"after_secs":null,"note":"too many"}),
    ] {
        assert!(handler.execute(ToolName::ScheduleNext, invalid).await.is_err());
    }
    handler
        .execute(ToolName::ScheduleNext, plan.clone())
        .await
        .unwrap();
    handler
        .execute(
            ToolName::ScheduleNext,
            json!({"conditions":[],"after_secs":45,"note":"Replacement"}),
        )
        .await
        .unwrap();
    let start = Instant::now();
    let wake = wait_for_wake(tools, &stop).await.unwrap().to_json();
    assert_eq!(start.elapsed(), Duration::from_secs(45));
    assert_eq!(wake["reason"], "timer");
    assert_eq!(wake["note"], "Replacement");
    state
        .write()
        .orderbooks
        .values_mut()
        .next()
        .unwrap()
        .received_at_ms = 0;
    handler
        .execute(ToolName::ScheduleNext, plan.clone())
        .await
        .unwrap();
    assert_eq!(
        wait_for_wake(tools, &stop).await.unwrap().to_json()["reason"],
        "fallback"
    );
    handler
        .execute(ToolName::ScheduleNext, plan.clone())
        .await
        .unwrap();
    let guard = state.write();
    assert_eq!(
        wait_for_wake(tools, &stop).await.unwrap().to_json()["reason"],
        "fallback"
    );
    drop(guard);
    handler.execute(ToolName::ScheduleNext, plan).await.unwrap();
    let mut wait = Box::pin(wait_for_wake(tools, &stop));
    assert!(timeout(Duration::from_secs(31), &mut wait).await.is_err());
    stop.cancel();
    assert!(wait.await.is_none());
}

#[tokio::test]
async fn wake_reason_and_note_reach_the_next_fresh_model_session() {
    let (tools, _, _) = fixture();
    *tools.wake_context.lock() = crate::wake::WakeContext::Timer {
        note: "Recheck NVDA thesis 123".into(),
    };
    let snapshot = tools.snapshot().await.unwrap();
    assert!(snapshot["snapshot_at_ms"].as_u64().unwrap() > 0);
    assert_eq!(snapshot["wake_context"]["note"], "Recheck NVDA thesis 123");
    let (client, requests) = client(vec![json!({"type":"text","text":"Hold"})], false);
    decide(
        client,
        Arc::new(tools),
        &CancellationToken::new(),
        DecisionTicket(()),
    )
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
    let (mut tools, state, mut rx) = fixture();
    tools.config.trading_permit_file = Some(path.clone());
    let tools = Arc::new(tools);
    assert!(tools.place(order("missing")).await.is_err());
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
        assert!(tools.place(order("blocked")).await.is_err());
        assert!(rx.try_recv().is_err());
    }
    let (client, calls) = client(vec![json!({"type":"text","text":"Hold"})], false);
    let stop = CancellationToken::new();
    let task = tokio::spawn(run_loop(client.into(), tools.clone(), stop.clone()));
    sleep(Duration::from_millis(50)).await;
    assert!(calls.lock().is_empty(), "no paid request during pause");
    state.write().positions.insert(
        rengine_types::BookKey {
            account: tools.config.account.clone(),
            instrument: "xyz100/usdc-perp".into(),
        },
        rengine_types::PerpPosition {
            size: dec!(-5),
            entry_price: dec!(10),
            mark_price: dec!(10),
            leverage: dec!(1),
            liquidation_price: dec!(20),
            unrealized_pnl: Decimal::ZERO,
        },
    );
    let mut exit = order("exit-while-paused");
    exit.reduce_only = true;
    tools.place(exit).await.unwrap();
    assert!(rx.try_recv().is_ok());
    state.write().positions.clear();
    fs::write(
        &path,
        json!({"allow_entries":true,"valid_until_ms":now + 20000}).to_string(),
    )
    .unwrap();
    tools.place(order("recovered")).await.unwrap();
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

#[tokio::test]
async fn public_context_reaches_agent_and_gates_entries_not_exits() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("context.json");
    let (mut tools, state, mut rx) = fixture();
    tools.config.public_context_file = Some(path.clone());
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let context = json!({"schema_version":1,"fetched_at_ms":now,
        "markets":{"xyz100/usdc-perp":{"status":"ok","eligible":true}},
        "news":{"status":"unknown","note":"No verified event coverage"}});
    assert!(tools.place(order("missing-context")).await.is_err());
    assert_eq!(
        tools.snapshot().await.unwrap()["public_context"]["status"],
        "unavailable"
    );
    for invalid in [
        json!({"schema_version":1,"fetched_at_ms":now-180001,"markets":{}}),
        json!({"schema_version":1,"fetched_at_ms":now+60000,"markets":{}}),
        json!({"schema_version":1,"fetched_at_ms":now,"markets":{"xyz100/usdc-perp":{"status":"ok","eligible":false}}}),
        json!({"schema_version":2,"fetched_at_ms":now,"markets":{}}),
    ] {
        fs::write(&path, invalid.to_string()).unwrap();
        assert!(tools.place(order("invalid-context")).await.is_err());
        assert!(rx.try_recv().is_err());
    }
    fs::write(&path, " ".repeat(65_537)).unwrap();
    assert!(tools.place(order("oversized-context")).await.is_err());
    state.write().positions.insert(
        rengine_types::BookKey {
            account: tools.config.account.clone(),
            instrument: "xyz100/usdc-perp".into(),
        },
        rengine_types::PerpPosition {
            size: dec!(-5),
            entry_price: dec!(10),
            mark_price: dec!(10),
            leverage: dec!(1),
            liquidation_price: dec!(20),
            unrealized_pnl: Decimal::ZERO,
        },
    );
    let mut exit = order("exit-without-context");
    exit.reduce_only = true;
    tools.place(exit).await.unwrap();
    assert!(rx.try_recv().is_ok());
    state.write().positions.clear();
    fs::write(&path, context.to_string()).unwrap();
    assert!(tools
        .place(order("wide-spread"))
        .await
        .unwrap_err()
        .to_string()
        .contains("spread"));
    let key = state.read().orderbooks.keys().next().unwrap().clone();
    {
        let mut state = state.write();
        let book = state.orderbooks.get_mut(&key).unwrap();
        book.bids[0].price = dec!(9.999);
        book.bids[0].size = dec!(1000);
        // A large amount outside the 10bps band must not count toward depth.
        book.asks.push(Level {
            price: dec!(10.02),
            size: dec!(100000),
        });
    }
    assert!(tools
        .place(order("thin-ask"))
        .await
        .unwrap_err()
        .to_string()
        .contains("depth"));
    state.write().orderbooks.get_mut(&key).unwrap().asks[0].size = dec!(500);
    tools.place(order("eligible")).await.unwrap();
    assert!(rx.try_recv().is_ok());
    let (client, calls) = client(
        vec![
            tool_call("read", "snapshot", json!({})),
            json!({"type":"text","text":"Hold: context coverage unknown"}),
        ],
        false,
    );
    decide(
        client,
        Arc::new(tools),
        &CancellationToken::new(),
        DecisionTicket(()),
    )
    .await
    .unwrap();
    assert!(calls.lock()[1]["messages"]
        .to_string()
        .contains("No verified event coverage"));
}

#[tokio::test]
async fn config_reload_preserves_accounting_and_rejects_privilege_changes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("agent.toml");
    let original = include_str!("../../../../config/agent.example.toml")
        .replace("allow_trading = false", "allow_trading = true");
    fs::write(&path, &original).unwrap();
    let (mut fixture, _, mut requests) = fixture();
    fixture.config = Config::load(&path).unwrap();
    let mut tools = Arc::new(fixture);
    let old_turn = tools.clone();
    let receipt = tools.place(order("before-reload")).await.unwrap();
    requests.try_recv().unwrap();
    *tools.wake_context.lock() = crate::wake::WakeContext::Timer {
        note: "preserve risk".into(),
    };
    let mut error = None;
    let updated = original.replace("Explain", "Carefully explain").replace(
        "[\"xyz100/usdc-perp\"]",
        "[\"xyz100/usdc-perp\", \"eth/usdc-perp\"]",
    );
    fs::write(&path, &updated).unwrap();
    reload_config(&mut tools, &mut error).await;
    assert!(error.is_none());
    assert!(tools.config.prompt.contains("Carefully explain"));
    assert!(!old_turn.config.prompt.contains("Carefully explain"));
    assert_eq!(tools.config.instruments.len(), 2);
    assert_eq!(
        tools.snapshot().await.unwrap()["submitted_notional"]
            .as_str()
            .unwrap()
            .parse::<Decimal>()
            .unwrap(),
        dec!(25)
    );
    assert_eq!(tools.wake_context.lock().to_json()["note"], "preserve risk");
    assert_eq!(
        tools.place(order("before-reload")).await.unwrap()["client_order_id"],
        receipt["client_order_id"]
    );
    assert!(requests.try_recv().is_err());
    for invalid in [
        "not valid toml".to_owned(),
        updated.replace(
            "max_total_notional = \"100\"",
            "max_total_notional = \"200\"",
        ),
        updated.replace("min_wake_secs = 30", "min_wake_secs = 1"),
        updated.replace(
            "[\"xyz100/usdc-perp\", \"eth/usdc-perp\"]",
            "[\"eth/usdc-perp\"]",
        ),
        updated.replace(
            "[\"xyz100/usdc-perp\", \"eth/usdc-perp\"]",
            "[\"xyz100/usdc-perp\", \"xyz100/usdc-perp\", \"eth/usdc-perp\"]",
        ),
        updated.replace("max_model_requests = 8", "max_model_requests = 9"),
    ] {
        fs::write(&path, invalid).unwrap();
        reload_config(&mut tools, &mut error).await;
        assert!(error.is_some());
        assert_eq!(tools.config.max_total_notional, dec!(100));
        assert_eq!(tools.config.instruments.len(), 2);
    }
    fs::write(&path, updated).unwrap();
    reload_config(&mut tools, &mut error).await;
    assert!(error.is_none());
    for id in ["second", "third", "fourth"] {
        tools.place(order(id)).await.unwrap();
    }
    assert!(tools
        .place(order("over-budget"))
        .await
        .unwrap_err()
        .to_string()
        .contains("budget"));
    tools
        .cancel(receipt["client_order_id"].as_str().unwrap())
        .unwrap();
}

#[tokio::test]
async fn directional_readiness_is_per_market_and_never_blocks_reduce_only() {
    let (mut tools, state, mut requests) = fixture();
    tools.config.require_directional_readiness = true;
    assert!(tools.place(order("cold")).await.is_err());
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let fields = [
        ("version", dec!(2)),
        ("ready", dec!(1)),
        ("asof_ms", Decimal::from(now)),
        ("horizon_ms", dec!(14400000)),
    ];
    for (field, value) in fields {
        state
            .write()
            .indicators
            .insert(format!("dm_other_{field}").into(), value);
    }
    assert!(tools.place(order("other-market-ready")).await.is_err());
    for (field, value) in fields {
        state
            .write()
            .indicators
            .insert(format!("dm_xyz100_{field}").into(), value);
    }
    for (field, invalid) in [
        ("version", dec!(1)),
        ("ready", dec!(0)),
        ("asof_ms", Decimal::from(now - 360_001)),
        ("asof_ms", Decimal::from(now + 60_000)),
        ("horizon_ms", dec!(14339999)),
    ] {
        let key = format!("dm_xyz100_{field}");
        let previous = state
            .write()
            .indicators
            .insert(key.clone().into(), invalid)
            .unwrap();
        assert!(tools.place(order("bad-indicator")).await.is_err());
        state.write().indicators.insert(key.into(), previous);
    }
    assert!(requests.try_recv().is_err());
    tools.place(order("warm")).await.unwrap();
    requests.try_recv().unwrap();
    state.write().indicators.clear();
    state.write().positions.insert(
        rengine_types::BookKey {
            account: tools.config.account.clone(),
            instrument: "xyz100/usdc-perp".into(),
        },
        rengine_types::PerpPosition {
            size: dec!(-5),
            entry_price: dec!(10),
            mark_price: dec!(10),
            leverage: dec!(1),
            liquidation_price: dec!(20),
            unrealized_pnl: Decimal::ZERO,
        },
    );
    let mut exit = order("cold-exit");
    exit.reduce_only = true;
    tools.place(exit).await.unwrap();
    requests.try_recv().unwrap();
}

fn risk_fixture() -> (
    TradingTools,
    Arc<RwLock<State>>,
    UnboundedReceiver<ExecutionRequest>,
) {
    let (mut tools, state, rx) = fixture();
    let old_account = tools.config.account.clone();
    tools.config.account = "mock-exchange|perp|paper_month".parse().unwrap();
    tools.config.max_leverage = Some(dec!(2));
    tools.config.max_position_risk_fraction = Some(dec!(0.01));
    tools.config.max_order_notional = dec!(30000);
    tools.config.max_total_notional = dec!(100000);
    tools.config.validate().unwrap();
    {
        let mut state = state.write();
        state.balances.remove(&BalanceKey {
            account: old_account,
            symbol: "usdc".into(),
        });
        state.balances.insert(
            BalanceKey {
                account: tools.config.account.clone(),
                symbol: "usdc".into(),
            },
            dec!(10000),
        );
        state.market_specs = std::mem::take(&mut state.market_specs)
            .into_iter()
            .map(|(mut key, value)| {
                key.venue = tools.config.account.venue.clone();
                (key, value)
            })
            .collect();
        state.orderbooks = std::mem::take(&mut state.orderbooks)
            .into_iter()
            .map(|(mut key, value)| {
                key.venue = tools.config.account.venue.clone();
                (key, value)
            })
            .collect();
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        for (field, value) in [
            ("version", dec!(2)),
            ("ready", dec!(1)),
            ("asof_ms", Decimal::from(now)),
            ("horizon_ms", dec!(14400000)),
            ("direction", dec!(1)),
            ("stop_bps", dec!(100)),
        ] {
            state
                .indicators
                .insert(format!("dm_xyz100_{field}").into(), value);
        }
    }
    (tools, state, rx)
}

#[test]
fn equity_risk_config_is_optional_paired_mock_only_and_reload_immutable() {
    let base: Config =
        toml::from_str(include_str!("../../../../config/agent.example.toml")).unwrap();
    assert!(base.max_leverage.is_none() && base.max_position_risk_fraction.is_none());
    let configured: Config = toml::from_str(&format!(
        "{}\nmax_leverage = \"2\"\nmax_position_risk_fraction = \"0.01\"\n",
        include_str!("../../../../config/agent.example.toml")
            .replace("hyperliquid|perp|default", "mock-exchange|perp|paper_month")
    ))
    .unwrap();
    configured.validate().unwrap();
    assert_eq!(configured.max_leverage, Some(dec!(2)));
    assert_eq!(configured.max_position_risk_fraction, Some(dec!(0.01)));
    let v2: Config = toml::from_str(include_str!(
        "../../../../config/runtime/agent.paper-month.toml"
    ))
    .unwrap();
    v2.validate().unwrap();
    assert!(v2.ai_led_entries);
    assert_eq!(v2.min_wake_secs, 60);
    assert_eq!(v2.max_decisions, Some(1440));
    let mut invalid = v2.clone();
    invalid.max_leverage = None;
    invalid.max_position_risk_fraction = None;
    assert!(invalid.validate().is_err());
    let mut invalid = v2.clone();
    invalid.history = None;
    assert!(invalid.validate().is_err());
    let mut invalid = v2.clone();
    invalid.history.as_mut().unwrap().url = "http://localhost:8123/?query=DROP".into();
    assert!(invalid.validate().is_err());
    for (leverage, risk, venue, valid) in [
        (Some(dec!(2)), None, "mock-exchange", false),
        (None, Some(dec!(0.01)), "mock-exchange", false),
        (Some(dec!(2.01)), Some(dec!(0.01)), "mock-exchange", false),
        (Some(dec!(0)), Some(dec!(0.01)), "mock-exchange", false),
        (Some(dec!(2)), Some(dec!(-0.01)), "mock-exchange", false),
        (Some(dec!(2)), Some(dec!(0.0101)), "mock-exchange", false),
        (Some(dec!(2)), Some(dec!(0.01)), "hyperliquid", false),
        (Some(dec!(2)), Some(dec!(0.01)), "mock-exchange", true),
        (Some(dec!(1)), Some(dec!(0.005)), "mock-exchange", true),
    ] {
        let mut config = base.clone();
        config.account.venue = venue.into();
        config.max_leverage = leverage;
        config.max_position_risk_fraction = risk;
        assert_eq!(config.validate().is_ok(), valid);
        if valid {
            let mut changed = config.clone();
            changed.max_leverage = Some(dec!(0.5));
            assert!(config.validate_reload(&changed).is_err());
            changed = config.clone();
            changed.max_position_risk_fraction = Some(dec!(0.001));
            assert!(config.validate_reload(&changed).is_err());
        }
    }
}

#[tokio::test]
async fn equity_risk_uses_account_usdc_and_directional_stop_not_other_collateral() {
    let (tools, state, mut rx) = risk_fixture();
    let balance = BalanceKey {
        account: tools.config.account.clone(),
        symbol: "usdc".into(),
    };
    state.write().balances.insert(
        BalanceKey {
            account: tools.config.account.clone(),
            symbol: "btc".into(),
        },
        dec!(999999),
    );
    state.write().balances.insert(
        "mock-exchange|perp|other|usdc".parse().unwrap(),
        dec!(999999),
    );
    for amount in [None, Some(dec!(0)), Some(dec!(-100)), Some(dec!(10))] {
        state.write().balances.remove(&balance);
        if let Some(amount) = amount {
            state.write().balances.insert(balance.clone(), amount);
        }
        assert!(tools.place(order("bad-equity")).await.is_err());
        assert!(rx.try_recv().is_err());
    }
    state.write().balances.insert(balance, dec!(10000));
    for (field, value, message) in [
        ("direction", dec!(-1), "direction"),
        ("direction", dec!(0), "direction"),
        ("stop_bps", dec!(74.99), "stop_bps"),
        ("stop_bps", dec!(250.01), "stop_bps"),
        ("version", dec!(1), "incompatible"),
        ("ready", dec!(0), "incompatible"),
        ("asof_ms", dec!(0), "incompatible"),
        ("horizon_ms", dec!(100), "incompatible"),
    ] {
        let key = format!("dm_xyz100_{field}");
        let previous = state
            .write()
            .indicators
            .insert(key.clone().into(), value)
            .unwrap();
        assert!(tools
            .place(order("invalid"))
            .await
            .unwrap_err()
            .to_string()
            .contains(message));
        state.write().indicators.insert(key.into(), previous);
    }
    state.write().indicators.remove("dm_xyz100_stop_bps");
    assert!(tools.place(order("missing-stop")).await.is_err());
    state
        .write()
        .indicators
        .insert("dm_xyz100_stop_bps".into(), dec!(250));
    let mut entry = order("over-risk");
    entry.size = dec!(400.01); // 1% of 10000 / 2.5% stop = 4000 notional.
    assert!(tools
        .place(entry.clone())
        .await
        .unwrap_err()
        .to_string()
        .contains("stop risk"));
    entry.size = dec!(2000.01);
    assert!(tools
        .place(entry.clone())
        .await
        .unwrap_err()
        .to_string()
        .contains("leverage"));
    assert!(rx.try_recv().is_err());
    entry.size = dec!(400);
    tools.place(entry).await.unwrap();
    rx.try_recv().unwrap();
    let snapshot = tools.snapshot().await.unwrap();
    assert_eq!(snapshot["max_leverage"], "2");
    assert_eq!(snapshot["max_position_risk_fraction"], "0.01");
    assert_eq!(snapshot["opening_reservation"]["status"], "unresolved");

    // A short gets the same cap and requires the opposite, fresh signal.
    let (mut short_tools, short_state, mut short_rx) = risk_fixture();
    short_tools.config.max_leverage = Some(dec!(0.5));
    short_state
        .write()
        .indicators
        .insert("dm_xyz100_direction".into(), dec!(-1));
    short_state
        .write()
        .indicators
        .insert("dm_xyz100_stop_bps".into(), dec!(75));
    let mut short = order("short");
    short.side = Side::Ask;
    short.price = dec!(9.95);
    short.size = dec!(503);
    assert!(short_tools
        .place(short.clone())
        .await
        .unwrap_err()
        .to_string()
        .contains("leverage"));
    short.size = dec!(500);
    short_tools.config.max_position_risk_fraction = Some(dec!(0.002));
    assert!(short_tools
        .place(short.clone())
        .await
        .unwrap_err()
        .to_string()
        .contains("stop risk"));
    short_tools.config.max_position_risk_fraction = Some(dec!(0.01));
    short_state
        .write()
        .indicators
        .insert("dm_xyz100_direction".into(), dec!(1));
    assert!(short_tools
        .place(short.clone())
        .await
        .unwrap_err()
        .to_string()
        .contains("direction"));
    short_state
        .write()
        .indicators
        .insert("dm_xyz100_direction".into(), dec!(-1));
    short_tools.place(short).await.unwrap();
    short_rx.try_recv().unwrap();
}

#[tokio::test]
async fn ai_led_entries_allow_neutral_and_countertrend_but_keep_risk_and_freshness() {
    for (side, direction) in [
        (Side::Bid, dec!(0)),
        (Side::Bid, dec!(-1)),
        (Side::Ask, dec!(1)),
    ] {
        let (mut tools, state, mut rx) = risk_fixture();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.json");
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        fs::write(
            &path,
            json!({"schema_version":1,"fetched_at_ms":now,
            "markets":{"xyz100/usdc-perp":{"status":"ok","eligible":true}}})
            .to_string(),
        )
        .unwrap();
        tools.config.public_context_file = Some(path);
        tools.config.history = Some(crate::HistoryConfig {
            url: "http://localhost:8123".into(),
            database: "rengine".into(),
            user: "reader".into(),
            password: "".into(),
        });
        {
            let mut s = state.write();
            s.indicators.insert("dm_xyz100_direction".into(), direction);
            let book = s.orderbooks.values_mut().next().unwrap();
            book.bids[0].price = dec!(9.999);
            book.bids[0].size = dec!(1000);
            book.asks[0].size = dec!(1000);
        }
        let mut entry = order("ai-entry");
        entry.side = side;
        assert!(tools
            .place(entry.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("direction"));
        let previous = tools.config.clone();
        tools.config.ai_led_entries = true;
        tools.config.validate().unwrap();
        assert!(previous.validate_reload(&tools.config).is_err());
        state
            .write()
            .indicators
            .insert("dm_xyz100_ready".into(), dec!(0));
        assert!(tools
            .place(entry.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("incompatible"));
        state
            .write()
            .indicators
            .insert("dm_xyz100_ready".into(), dec!(1));
        entry.size = dec!(1000.01);
        assert!(tools
            .place(entry.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("stop risk"));
        entry.size = dec!(2000.01);
        assert!(tools
            .place(entry.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("leverage"));
        assert!(rx.try_recv().is_err());
        entry.size = dec!(25);
        tools.place(entry).await.unwrap();
        rx.try_recv().unwrap();
        assert_eq!(tools.snapshot().await.unwrap()["ai_led_entries"], true);
        assert!(tools
            .place(order("second-entry"))
            .await
            .unwrap_err()
            .to_string()
            .contains("reservation"));
    }
}

#[tokio::test]
async fn equity_risk_blocks_exposure_and_orders_outside_allowlist_but_not_other_accounts() {
    use rengine_types::{BookKey, OrderInfo, PerpPosition, TimeInForce};
    let (tools, state, mut rx) = risk_fixture();
    let key = BookKey {
        account: tools.config.account.clone(),
        instrument: "eth/usdc-perp".into(),
    };
    state.write().positions.insert(
        key.clone(),
        PerpPosition {
            size: dec!(-1),
            ..Default::default()
        },
    );
    assert!(tools
        .place(order("other-position"))
        .await
        .unwrap_err()
        .to_string()
        .contains("flat account"));
    assert_eq!(
        tools.snapshot().await.unwrap()["account_positions"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    state.write().positions.clear();
    state
        .write()
        .open_orders
        .entry(key.clone())
        .or_default()
        .insert(
            "existing".into(),
            OrderInfo::new(Side::Bid, dec!(10), dec!(1), TimeInForce::ImmediateOrCancel),
        );
    assert!(tools
        .place(order("other-order"))
        .await
        .unwrap_err()
        .to_string()
        .contains("flat account"));
    assert_eq!(
        tools.snapshot().await.unwrap()["account_open_orders"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert!(rx.try_recv().is_err());
    state.write().open_orders.clear();
    let mut other = key;
    other.account = "mock-exchange|perp|other".parse().unwrap();
    state.write().positions.insert(
        other,
        PerpPosition {
            size: dec!(999),
            ..Default::default()
        },
    );
    tools.place(order("flat-own-account")).await.unwrap();
    rx.try_recv().unwrap();
}

#[tokio::test]
async fn opening_reservation_serializes_calls_survives_reload_and_requires_observed_then_flat() {
    use rengine_types::{BookKey, OrderActions, PerpPosition};
    let (tools, state, mut rx) = risk_fixture();
    let (first, second) = tokio::join!(tools.place(order("one")), tools.place(order("two")));
    assert_ne!(first.is_ok(), second.is_ok());
    let accepted_id = if first.is_ok() { "one" } else { "two" };
    let receipt = first.or(second).unwrap();
    let ExecutionRequest::Orderbook(OrderActions::BulkPost((_, orders, _))) =
        rx.try_recv().unwrap()
    else {
        panic!("expected entry")
    };
    let duplicate = tools.place(order(accepted_id)).await.unwrap();
    assert_eq!(duplicate["duplicate"], true);
    assert_eq!(duplicate["client_order_id"], receipt["client_order_id"]);
    assert!(rx.try_recv().is_err());
    let mut config = tools.config.clone();
    config.prompt.push_str(" Keep monitoring.");
    let reloaded = tools.reconfigure(config).unwrap();
    for _ in 0..3 {
        assert_eq!(
            reloaded.snapshot().await.unwrap()["opening_reservation"]["status"],
            "unresolved"
        );
        assert!(reloaded.place(order("queued-again")).await.is_err());
    }
    tools
        .cancel(receipt["client_order_id"].as_str().unwrap())
        .unwrap();
    rx.try_recv().unwrap();
    assert!(reloaded.place(order("cancel-not-confirmed")).await.is_err());
    let key = BookKey {
        account: tools.config.account.clone(),
        instrument: orders[0].0.clone(),
    };
    // Unrelated order IDs and opposite exposure cannot acknowledge this entry.
    state.write().positions.insert(
        key.clone(),
        PerpPosition {
            size: dec!(-1),
            ..Default::default()
        },
    );
    assert_eq!(
        reloaded.snapshot().await.unwrap()["opening_reservation"]["status"],
        "unresolved"
    );
    state.write().positions.clear();
    state
        .write()
        .open_orders
        .entry(key.clone())
        .or_default()
        .insert("venue-id".into(), orders[0].1.clone());
    assert_eq!(
        reloaded.snapshot().await.unwrap()["opening_reservation"]["status"],
        "observed_waiting_for_flat"
    );
    state.write().open_orders.clear();
    state.write().positions.insert(
        key,
        PerpPosition {
            size: dec!(2.5),
            ..Default::default()
        },
    );
    assert!(reloaded.place(order("still-exposed")).await.is_err());
    state.write().positions.clear();
    reloaded.place(order("after-flat")).await.unwrap();
    rx.try_recv().unwrap();
    assert!(tools.place(order("old-turn")).await.is_err());
}

#[tokio::test]
async fn stale_snapshot_cannot_clear_or_acknowledge_a_newer_opening_reservation() {
    use rengine_types::{BookKey, PerpPosition};
    let (mut tools, state, mut rx) = risk_fixture();
    let (manual, mut requests) = SnapshotClient::channel();
    let healthy = std::mem::replace(&mut tools.snapshots, manual);
    let tools = Arc::new(tools);
    let stale_tools = tools.clone();
    let stale = tokio::spawn(async move { stale_tools.snapshot().await.unwrap() });
    let stale_request = requests.recv().await.unwrap(); // read started before submission
    let mut active = (*tools).clone();
    active.snapshots = healthy;
    active.place(order("entry")).await.unwrap();
    rx.try_recv().unwrap();
    state.write().positions.insert(
        BookKey {
            account: active.config.account.clone(),
            instrument: order("unused").instrument,
        },
        PerpPosition {
            size: dec!(2.5),
            ..Default::default()
        },
    );
    stale_request.respond(Some(&state.read()));
    assert_eq!(
        stale.await.unwrap()["opening_reservation"]["status"],
        "unresolved"
    );

    // A flat read begun before exposure was observed must not release it either.
    let stale_tools = tools.clone();
    let stale = tokio::spawn(async move { stale_tools.snapshot().await.unwrap() });
    let stale_request = requests.recv().await.unwrap();
    assert_eq!(
        active.snapshot().await.unwrap()["opening_reservation"]["status"],
        "observed_waiting_for_flat"
    );
    state.write().positions.clear();
    stale_request.respond(Some(&state.read()));
    assert_eq!(
        stale.await.unwrap()["opening_reservation"]["status"],
        "observed_waiting_for_flat"
    );
    assert_eq!(
        active.snapshot().await.unwrap()["opening_reservation"]["status"],
        "none"
    );
}

#[tokio::test]
async fn failed_submission_keeps_unresolved_opening_reservation() {
    let (tools, _, rx) = risk_fixture();
    drop(rx);
    assert!(tools
        .place(order("closed"))
        .await
        .unwrap_err()
        .to_string()
        .contains("channel is closed"));
    let snapshot = tools.snapshot().await.unwrap();
    assert_eq!(snapshot["submitted_notional"], "0");
    assert_eq!(snapshot["opening_reservation"]["status"], "unresolved");
    assert!(tools
        .place(order("retry"))
        .await
        .unwrap_err()
        .to_string()
        .contains("reservation"));
}

#[tokio::test]
async fn protected_exits_verify_remaining_position_and_ignore_entry_caps_and_budget() {
    use rengine_types::{BookKey, OrderActions, PerpPosition, TimeInForce};
    for (position_size, exit_side) in [(dec!(2.5), Side::Ask), (dec!(-2.5), Side::Bid)] {
        let (mut tools, state, mut rx) = risk_fixture();
        tools.config.max_order_notional = dec!(25);
        tools.config.max_total_notional = dec!(25);
        tools.place(order("consume-budget")).await.unwrap();
        rx.try_recv().unwrap();
        state.write().indicators.clear();
        tools.config.trading_permit_file = Some("/missing-paper-permit".into());
        let mut exit = order("exit");
        exit.reduce_only = true;
        exit.side = exit_side;
        exit.price = dec!(12); // price drift above entry's entire per-order cap
        let book_key = state.read().orderbooks.keys().next().unwrap().clone();
        {
            let mut state = state.write();
            let book = state.orderbooks.get_mut(&book_key).unwrap();
            book.bids[0].price = dec!(12);
            book.asks[0].price = dec!(12);
        }
        assert!(tools
            .place(exit.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("opposing position"));
        let key = BookKey {
            account: tools.config.account.clone(),
            instrument: exit.instrument.clone(),
        };
        state.write().positions.insert(
            key.clone(),
            PerpPosition {
                size: -position_size,
                ..Default::default()
            },
        );
        assert!(tools
            .place(exit.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("opposing position"));
        state.write().positions.get_mut(&key).unwrap().size = position_size;
        exit.size = dec!(2.51);
        assert!(tools
            .place(exit.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("remaining position"));
        exit.size = dec!(2.5);
        tools.place(exit).await.unwrap();
        let ExecutionRequest::Orderbook(OrderActions::BulkPost((_, orders, _))) =
            rx.try_recv().unwrap()
        else {
            panic!("expected exit")
        };
        assert_eq!(orders[0].1.tif, TimeInForce::ReduceOnly);
        assert_eq!(orders[0].1.side, exit_side);
        assert_eq!(
            tools.snapshot().await.unwrap()["submitted_notional"],
            "55.0"
        );
        state.write().positions.get_mut(&key).unwrap().size = position_size / dec!(5);
        let mut remainder = order("partial-exit");
        remainder.reduce_only = true;
        remainder.side = exit_side;
        remainder.price = dec!(12);
        assert!(tools
            .place(remainder.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("remaining position"));
        remainder.size = dec!(0.5);
        tools.place(remainder).await.unwrap();
        rx.try_recv().unwrap();
    }
}
