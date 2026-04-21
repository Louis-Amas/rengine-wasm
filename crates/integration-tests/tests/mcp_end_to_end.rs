//! End-to-end test of the MCP HTTP server against a live rengine engine +
//! in-process `mock_exchange`. Exercises every MCP tool that can run without
//! an external `wasm-builder` sidecar or an on-chain EVM node.
//!
//! The test drives the server over the real streamable-HTTP JSON-RPC
//! transport rather than calling tool methods directly, so it covers:
//! - the JSON-RPC + SSE transport layer,
//! - session-id plumbing through `LocalSessionManager`,
//! - end-to-end argument serialization / response shape of every tool,
//! - the tool's interaction with the engine state and the DuckDB-backed
//!   trades / exposures store.

use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use integration_tests::{
    init_tracing, mock_account, mock_btc_usd_spot_book_key, mock_btc_usd_spot_instrument,
    mock_btc_usd_spot_market, mock_mapping_inner, seed::seed_two_sided_book, EngineHarness,
    PreEngineHarness, MOCK_TRADER,
};
use mock_exchange::utils::get_available_port;
use mock_exchange_adapter::SubscriptionSpec;
use rengine_mcp::{spawn_mcp_server, McpState};
use rengine_types::{BalanceKey, MarketType, Symbol};
use reqwest::Client;
use rust_decimal_macros::dec;
use serde_json::{json, Value};
use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::{task::JoinHandle, time::sleep, time::timeout};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// MCP client: minimal streamable-HTTP JSON-RPC client with SSE parsing.
// ---------------------------------------------------------------------------

struct McpClient {
    http: Client,
    url: String,
    session_id: String,
    id_seq: AtomicU64,
}

impl McpClient {
    async fn initialize(url: String) -> Result<Self> {
        let http = Client::new();
        let body = json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "mcp-e2e-test", "version": "0.1" }
            }
        });

        let resp = http
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(body.to_string())
            .send()
            .await
            .context("initialize POST failed")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!("initialize returned {status}: {text}"));
        }

        let session_id = resp
            .headers()
            .get("mcp-session-id")
            .ok_or_else(|| anyhow!("server did not return an mcp-session-id header"))?
            .to_str()?
            .to_string();

        let body_text = resp.text().await?;
        let init = extract_jsonrpc_message(&body_text)
            .ok_or_else(|| anyhow!("no jsonrpc message in initialize response: {body_text}"))?;
        if init.get("result").is_none() {
            return Err(anyhow!("initialize did not return a result: {init}"));
        }

        let client = Self {
            http,
            url,
            session_id,
            id_seq: AtomicU64::new(1),
        };

        // Send `notifications/initialized` — required by the protocol before
        // regular method calls are accepted. Notifications have no id and no
        // response body (204).
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        });
        let _ = client
            .http
            .post(&client.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &client.session_id)
            .body(notif.to_string())
            .send()
            .await?;

        Ok(client)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.id_seq.fetch_add(1, Ordering::Relaxed);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let resp = self
            .http
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &self.session_id)
            .body(body.to_string())
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!("{method} returned {status}: {text}"));
        }

        let text = resp.text().await?;
        let message = extract_jsonrpc_message(&text)
            .ok_or_else(|| anyhow!("no jsonrpc message in {method} response: {text}"))?;

        if let Some(err) = message.get("error") {
            return Err(anyhow!("{method} JSON-RPC error: {err}"));
        }
        message
            .get("result")
            .cloned()
            .ok_or_else(|| anyhow!("{method} response missing result: {message}"))
    }

    /// Call a tool and return the `result` object. On JSON-RPC transport
    /// error, propagate. On tool-level error (`isError: true`), still return
    /// the `result` so the caller can assert on the structured error.
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    /// Call a tool and extract the first text-content payload parsed as JSON.
    /// This matches every tool in `rengine-mcp` which always returns exactly
    /// one text block (wrapped pretty-printed JSON).
    async fn call_tool_json(&self, name: &str, arguments: Value) -> Result<Value> {
        let res = self.call_tool(name, arguments).await?;
        if res.get("isError").and_then(|v| v.as_bool()) == Some(true) {
            return Err(anyhow!("{name} returned tool error: {res}"));
        }
        let text = res
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.iter().find(|item| item.get("type").and_then(|t| t.as_str()) == Some("text")))
            .and_then(|item| item.get("text"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| anyhow!("{name} result has no text content: {res}"))?;
        serde_json::from_str(text)
            .with_context(|| format!("{name} text content is not JSON: {text}"))
    }
}

/// Pull the first JSON object with a `jsonrpc` field out of a response body.
/// Handles both plain `application/json` bodies and `text/event-stream`
/// frames (including the priming frame the streamable-HTTP server sends at
/// stream start, which we just skip).
fn extract_jsonrpc_message(body: &str) -> Option<Value> {
    // Plain JSON body.
    if let Ok(v) = serde_json::from_str::<Value>(body.trim()) {
        if v.get("jsonrpc").is_some() {
            return Some(v);
        }
    }
    // SSE framing: events are separated by blank lines; each event has one or
    // more `data: ...` lines. Concatenate `data:` lines of each event and try
    // to parse as JSON; first one that carries a `jsonrpc` field wins.
    for event in body.split("\n\n") {
        let mut data = String::new();
        for line in event.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.trim_start());
            }
        }
        if data.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&data) {
            if v.get("jsonrpc").is_some() {
                return Some(v);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Harness wiring.
// ---------------------------------------------------------------------------

struct McpHarness {
    engine: EngineHarness,
    client: McpClient,
    mcp_ct: CancellationToken,
    mcp_handle: JoinHandle<Result<()>>,
}

impl McpHarness {
    async fn boot() -> Result<Self> {
        let pre = PreEngineHarness::boot(mock_mapping_inner()).await?;
        // Seed a two-sided maker book so `get_order_book` has something to
        // return and any subsequent market buy can fill.
        let _ = seed_two_sided_book(
            &pre.client,
            mock_btc_usd_spot_market(),
            "BTC",
            "USD",
            dec!(29_999),
            dec!(30_001),
        )
        .await?;
        pre.client
            .set_balance("USD", MOCK_TRADER, dec!(100_000))
            .await?;
        pre.client.set_balance("BTC", MOCK_TRADER, dec!(1)).await?;

        let subs = vec![SubscriptionSpec {
            account: mock_account(MarketType::Spot),
            instruments: vec![mock_btc_usd_spot_instrument()],
        }];
        let engine = pre.start_engine(subs, &[]).await?;

        // Boot the MCP server against the engine's handlers + events channel.
        let mcp_port = get_available_port();
        let addr: SocketAddr = format!("127.0.0.1:{mcp_port}").parse()?;
        let mcp_state = McpState::new(
            engine.strategies_handler.clone(),
            engine.transformers_handler.clone(),
            engine.evm_readers.clone(),
            engine.state.clone(),
            engine.external_requests_tx.clone(),
            engine.venue_configurator.clone(),
            engine.trades_repo.clone(),
            None, // no wasm-builder sidecar in tests
            engine.events_tx.clone(),
        );
        let mcp_ct = CancellationToken::new();
        let mcp_handle = spawn_mcp_server(mcp_state, addr, mcp_ct.clone()).await?;

        // Give axum a moment to start accepting connections.
        sleep(Duration::from_millis(100)).await;

        let url = format!("http://{addr}/mcp");
        let client = McpClient::initialize(url).await?;

        Ok(Self {
            engine,
            client,
            mcp_ct,
            mcp_handle,
        })
    }

    async fn shutdown(self) {
        self.mcp_ct.cancel();
        let _ = timeout(Duration::from_secs(2), self.mcp_handle).await;
        self.engine.stop().await;
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn strategy_wasm_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("strategies-wasm")
        .join(format!("{name}.cwasm"))
}

fn load_strategy_wasm_b64(name: &str) -> Result<String> {
    let path = strategy_wasm_path(name);
    let bytes = fs::read(&path).with_context(|| {
        format!(
            "couldn't read {}. Build strategies first: \
             `make build-strategies compile-strategies` from the workspace root.",
            path.display()
        )
    })?;
    Ok(BASE64.encode(bytes))
}

fn assert_array(v: &Value, label: &str) -> Result<()> {
    if !v.is_array() {
        return Err(anyhow!("{label} expected array, got: {v}"));
    }
    Ok(())
}

fn assert_object(v: &Value, label: &str) -> Result<()> {
    if !v.is_object() {
        return Err(anyhow!("{label} expected object, got: {v}"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The test.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mcp_full_behavior_against_mock_exchange() -> Result<()> {
    init_tracing();
    let h = McpHarness::boot().await?;

    // ----- tools/list returns every registered tool. ----------------------
    let tools = h.client.request("tools/list", json!({})).await?;
    let tool_names: Vec<String> = tools
        .get("tools")
        .and_then(|t| t.as_array())
        .ok_or_else(|| anyhow!("tools/list result has no tools array: {tools}"))?
        .iter()
        .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .collect();
    for expected in [
        "get_state",
        "get_balances",
        "get_positions",
        "get_order_book",
        "get_open_orders",
        "get_indicators",
        "get_market_spec",
        "get_market_specs",
        "get_recent_events",
        "place_orders",
        "cancel_orders",
        "add_strategy",
        "toggle_strategy",
        "list_strategies",
        "list_strategy_names",
        "get_strategy_source",
        "list_transformers",
        "list_transformer_names",
        "get_transformer_source",
        "list_multicalls",
        "list_multicall_names",
        "get_multicall_source",
        "list_evm_logs",
        "list_evm_log_names",
        "get_evm_log_source",
        "list_evm_venues",
        "list_venues",
        "list_venue_instruments",
        "get_enabled_markets",
        "set_enabled_markets",
        "list_trades",
        "list_exposures",
        "list_exposure_overrides",
        "upsert_exposure_override",
        "delete_exposure_override",
    ] {
        assert!(
            tool_names.iter().any(|n| n == expected),
            "expected tool {expected} missing from tools/list; got {tool_names:?}"
        );
    }

    // ----- state-reading tools reflect the seeded mock book. --------------
    // wait until the engine has ingested the initial book snapshot.
    h.engine
        .wait_for("seeded book ingested", Duration::from_secs(3), |s| {
            s.book
                .iter()
                .any(|(k, b)| k.instrument.as_str() == "BTC/USD-spot" && b.top_bid.price == dec!(29_999))
        })
        .await?;

    let state = h.client.call_tool_json("get_state", json!({})).await?;
    assert_object(&state, "get_state")?;
    assert!(state.get("book").is_some(), "get_state missing `book`");

    let book = h
        .client
        .call_tool_json("get_order_book", json!({ "venue": "mock" }))
        .await?;
    let entries = book.as_array().ok_or_else(|| anyhow!("get_order_book not array"))?;
    assert!(
        entries.iter().any(|e| e
            .get("top_bid")
            .and_then(|b| b.get("price"))
            .and_then(|p| p.as_str())
            == Some("29999")),
        "expected seeded top_bid 29999 in get_order_book: {entries:?}"
    );

    let balances = h
        .client
        .call_tool_json(
            "get_balances",
            json!({ "venue": "mock", "symbol": "USD" }),
        )
        .await?;
    assert_object(&balances, "get_balances")?;
    // The trader's USD balance is snapshotted from the mock on subscribe.
    let usd_key = BalanceKey {
        account: mock_account(MarketType::Spot),
        symbol: Symbol::from("USD"),
    };
    // Wait for balance snapshot to land in state.
    h.engine
        .wait_for("USD balance snapshot", Duration::from_secs(3), move |s| {
            s.balances.get(&usd_key).copied() == Some(dec!(100_000))
        })
        .await?;
    let balances = h
        .client
        .call_tool_json(
            "get_balances",
            json!({ "venue": "mock", "symbol": "USD" }),
        )
        .await?;
    let balances_obj = balances.as_object().unwrap();
    assert!(
        balances_obj.values().any(|v| v.as_str() == Some("100000")),
        "get_balances USD should show 100000, got {balances_obj:?}"
    );

    let positions = h
        .client
        .call_tool_json("get_positions", json!({}))
        .await?;
    assert_object(&positions, "get_positions")?;

    let indicators = h
        .client
        .call_tool_json("get_indicators", json!({}))
        .await?;
    assert_object(&indicators, "get_indicators")?;

    let open_orders = h
        .client
        .call_tool_json("get_open_orders", json!({}))
        .await?;
    assert_object(&open_orders, "get_open_orders")?;

    let specs = h
        .client
        .call_tool_json("get_market_specs", json!({}))
        .await?;
    assert_array(&specs, "get_market_specs")?;
    // get_market_spec of a non-existent pair → null.
    let no_spec = h
        .client
        .call_tool_json(
            "get_market_spec",
            json!({ "venue": "nope", "instrument": "nope" }),
        )
        .await?;
    assert!(no_spec.is_null(), "get_market_spec of unknown pair should be null, got {no_spec}");

    // ----- venue / market-selection tools. --------------------------------
    let venues = h.client.call_tool_json("list_venues", json!({})).await?;
    assert_array(&venues, "list_venues")?;

    let instruments = h
        .client
        .call_tool_json("list_venue_instruments", json!({ "venue": "mock" }))
        .await?;
    let arr = instruments
        .as_array()
        .ok_or_else(|| anyhow!("list_venue_instruments not array"))?;
    assert!(
        arr.iter()
            .any(|e| e.get("instrument").and_then(|i| i.as_str()) == Some("BTC/USD-spot")),
        "expected BTC/USD-spot in list_venue_instruments: {arr:?}"
    );

    // `get_enabled_markets` returns the persisted subset for the venue.
    // With no public reader wired for `mock`, the selection is empty.
    let enabled = h
        .client
        .call_tool_json("get_enabled_markets", json!({ "venue": "mock" }))
        .await?;
    assert_array(&enabled, "get_enabled_markets")?;
    // `set_enabled_markets` routes through the engine's venue-command channel
    // and restarts the venue's public reader. This harness does not register
    // a public reader for `mock`, so we expect a clean tool error here — we
    // verify that the error path surfaces rather than panicking.
    let set_err = h
        .client
        .call_tool_json(
            "set_enabled_markets",
            json!({
                "venue": "mock",
                "markets_json": r#"[{"instrument": "BTC/USD-spot", "market_type": "spot"}]"#,
            }),
        )
        .await;
    assert!(
        set_err.is_err(),
        "set_enabled_markets should error with no reader wired for `mock`, got {set_err:?}"
    );

    // ----- place_orders → wait for state to reflect the resting order. ----
    h.client
        .call_tool_json(
            "place_orders",
            json!({
                "venue": "mock",
                "market_type": "spot",
                "account_id": MOCK_TRADER,
                "orders_json": r#"[{"instrument": "BTC/USD-spot", "side": "Ask", "price": "30500", "size": "0.1", "time_in_force": "GoodUntilCancelled"}]"#,
            }),
        )
        .await?;

    let book_key = mock_btc_usd_spot_book_key();
    h.engine
        .wait_for("mcp place_orders resting", Duration::from_secs(3), |s| {
            s.open_orders
                .get(&book_key)
                .map(|m| m.values().any(|o| o.price == dec!(30_500) && o.size == dec!(0.1)))
                .unwrap_or(false)
        })
        .await?;

    // Snapshot the order id so we can cancel via MCP.
    let (order_id, _) = h
        .engine
        .read_open_orders(&book_key)
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("expected resting order after place_orders"))?;

    let open_after_post = h
        .client
        .call_tool_json(
            "get_open_orders",
            json!({ "venue": "mock", "instrument": "BTC/USD-spot" }),
        )
        .await?;
    let open_after_post_obj = open_after_post
        .as_object()
        .ok_or_else(|| anyhow!("get_open_orders not object"))?;
    assert!(
        !open_after_post_obj.is_empty(),
        "get_open_orders should not be empty after place_orders: {open_after_post_obj:?}"
    );

    // ----- cancel_orders → order disappears from state. -------------------
    h.client
        .call_tool_json(
            "cancel_orders",
            json!({
                "venue": "mock",
                "market_type": "spot",
                "account_id": MOCK_TRADER,
                "cancellations_json": format!(
                    r#"[{{"instrument": "BTC/USD-spot", "order_id": "{order_id}"}}]"#
                ),
            }),
        )
        .await?;
    h.engine
        .wait_for("mcp cancel_orders cleared", Duration::from_secs(3), |s| {
            s.open_orders
                .get(&book_key)
                .map(|m| m.values().all(|o| o.price != dec!(30_500)))
                .unwrap_or(true)
        })
        .await?;

    // ----- Run a market buy via the bound executor so a trade lands, then
    //       verify list_trades / list_exposures via MCP. -------------------
    use rengine_interfaces::ExchangeExecution;
    use rengine_types::{OrderInfo, OrderType, Side, TimeInForce};
    let executor = h.engine.bound_executor(mock_account(MarketType::Spot));
    let market_buy = OrderInfo::new(
        Side::Bid,
        rust_decimal::Decimal::ZERO,
        dec!(0.05),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(OrderType::Market);
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), market_buy)])
        .await?;

    let btc_key = BalanceKey {
        account: mock_account(MarketType::Spot),
        symbol: Symbol::from("BTC"),
    };
    h.engine
        .wait_for("market buy trade landed", Duration::from_secs(3), |s| {
            // +0.05 BTC over the initial 1 BTC snapshot = 1.05.
            s.balances.get(&btc_key).copied().unwrap_or_default() >= dec!(1.05)
        })
        .await?;

    let account_arg = format!("mock|spot|{MOCK_TRADER}");
    let trades = h
        .client
        .call_tool_json("list_trades", json!({ "account": account_arg }))
        .await?;
    let trades_arr = trades.as_array().ok_or_else(|| anyhow!("list_trades not array"))?;
    assert!(
        !trades_arr.is_empty(),
        "expected at least one trade after market buy, got {trades_arr:?}"
    );

    let exposures = h
        .client
        .call_tool_json("list_exposures", json!({ "account": account_arg }))
        .await?;
    assert_array(&exposures, "list_exposures")?;

    // ----- exposure overrides: upsert → list → delete. --------------------
    h.client
        .call_tool_json(
            "upsert_exposure_override",
            json!({ "account": account_arg, "symbol": "BTC", "amount": "0.01" }),
        )
        .await?;
    let overrides = h
        .client
        .call_tool_json(
            "list_exposure_overrides",
            json!({ "account": account_arg }),
        )
        .await?;
    let overrides_arr = overrides
        .as_array()
        .ok_or_else(|| anyhow!("list_exposure_overrides not array"))?;
    assert!(
        overrides_arr.iter().any(|e| {
            e.get("symbol").and_then(|s| s.as_str()) == Some("BTC")
                && e.get("amount")
                    .and_then(|s| s.as_str())
                    .and_then(|s| s.parse::<rust_decimal::Decimal>().ok())
                    == Some(dec!(0.01))
        }),
        "expected BTC=0.01 in overrides, got {overrides_arr:?}"
    );
    let deleted = h
        .client
        .call_tool_json(
            "delete_exposure_override",
            json!({ "account": account_arg, "symbol": "BTC" }),
        )
        .await?;
    assert_eq!(deleted.get("deleted").and_then(|d| d.as_bool()), Some(true));

    // ----- WASM lifecycle: add_strategy + lightweight list + get_source.  -
    // Uses the pre-built `simple_strategy.cwasm` artifact. If it isn't
    // checked in, the test is skipped with a clear message.
    let wasm_b64 = match load_strategy_wasm_b64("simple_strategy") {
        Ok(b) => b,
        Err(e) => {
            eprintln!("skipping strategy add/list section: {e}");
            h.shutdown().await;
            return Ok(());
        }
    };

    // Pre-check: the lightweight list tools return the same ids as the
    // heavy ones but without the source payload.
    let strat_names_before = h
        .client
        .call_tool_json("list_strategy_names", json!({}))
        .await?;
    assert_array(&strat_names_before, "list_strategy_names")?;
    assert_eq!(strat_names_before.as_array().unwrap().len(), 0);

    h.client
        .call_tool_json(
            "add_strategy",
            json!({
                "id": "e2e_dummy",
                "wasm_base64": wasm_b64,
                "config_toml": "",
            }),
        )
        .await?;

    let strats = h
        .client
        .call_tool_json("list_strategies", json!({}))
        .await?;
    let strats_arr = strats.as_array().ok_or_else(|| anyhow!("list_strategies not array"))?;
    assert!(strats_arr
        .iter()
        .any(|s| s.get("id").and_then(|i| i.as_str()) == Some("e2e_dummy")));

    let strat_names = h
        .client
        .call_tool_json("list_strategy_names", json!({}))
        .await?;
    let names_arr = strat_names
        .as_array()
        .ok_or_else(|| anyhow!("list_strategy_names not array"))?;
    let dummy = names_arr
        .iter()
        .find(|s| s.get("id").and_then(|i| i.as_str()) == Some("e2e_dummy"))
        .ok_or_else(|| anyhow!("e2e_dummy missing from list_strategy_names: {names_arr:?}"))?;
    assert!(dummy.get("source").is_none(),
        "list_strategy_names must not leak source payload: {dummy}");

    let src = h
        .client
        .call_tool_json(
            "get_strategy_source",
            json!({ "id": "e2e_dummy" }),
        )
        .await?;
    assert_eq!(src.get("id").and_then(|i| i.as_str()), Some("e2e_dummy"));
    assert!(
        src.get("source").map(|s| s.is_null()).unwrap_or(false),
        "e2e_dummy was added via add_strategy without source, so source should be null, got {src}"
    );

    // get_strategy_source on a missing id → tool error propagated as a JSON
    // result with isError: true. `call_tool_json` converts that into an
    // `Err`, which is what we want to assert on here.
    let miss = h
        .client
        .call_tool_json(
            "get_strategy_source",
            json!({ "id": "not_a_real_strategy" }),
        )
        .await;
    assert!(
        miss.is_err(),
        "get_strategy_source on missing id should error, got {miss:?}"
    );

    // toggle_strategy flips the enabled flag.
    h.client
        .call_tool_json(
            "toggle_strategy",
            json!({ "id": "e2e_dummy", "enabled": false }),
        )
        .await?;
    let post_toggle = h
        .client
        .call_tool_json("list_strategy_names", json!({}))
        .await?;
    let flipped = post_toggle
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s.get("id").and_then(|i| i.as_str()) == Some("e2e_dummy"))
        .unwrap();
    assert_eq!(flipped.get("enabled").and_then(|b| b.as_bool()), Some(false));

    // ----- Transformer listing (empty in this test) + error paths. --------
    let trans = h
        .client
        .call_tool_json("list_transformer_names", json!({}))
        .await?;
    assert_array(&trans, "list_transformer_names")?;
    let miss_trans = h
        .client
        .call_tool_json(
            "get_transformer_source",
            json!({ "id": "never" }),
        )
        .await;
    assert!(miss_trans.is_err());

    // ----- EVM tools: no EVM venues configured, so the list is empty and
    //       venue-scoped lookups error. -----------------------------------
    let evm_venues = h
        .client
        .call_tool_json("list_evm_venues", json!({}))
        .await?;
    assert_eq!(
        evm_venues
            .get("venues")
            .and_then(|v| v.as_array())
            .map(Vec::len),
        Some(0)
    );
    let miss_mc = h
        .client
        .call_tool_json(
            "list_multicall_names",
            json!({ "venue": "arbitrum" }),
        )
        .await;
    assert!(miss_mc.is_err());
    let miss_logs = h
        .client
        .call_tool_json(
            "list_evm_log_names",
            json!({ "venue": "arbitrum" }),
        )
        .await;
    assert!(miss_logs.is_err());

    // ----- wasm-builder tools error cleanly when no sidecar is configured.
    let build_err = h
        .client
        .call_tool_json(
            "build_component",
            json!({
                "component_type": "strategy",
                "name": "x",
                "files": {},
            }),
        )
        .await;
    assert!(
        build_err.is_err(),
        "build_component should error when wasm_builder_url is None, got {build_err:?}"
    );

    // ----- get_recent_events smoke-test (buffer is best-effort). ---------
    let events = h
        .client
        .call_tool_json("get_recent_events", json!({}))
        .await?;
    assert_array(&events, "get_recent_events")?;

    h.shutdown().await;
    Ok(())
}
