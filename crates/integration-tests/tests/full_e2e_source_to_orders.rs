//! Full e2e: Rust source → wasm-builder → rengine HTTP API → `MockExchange`.
//!
//! Every layer the operator's UI exercises runs for real:
//!
//! 1. Spawn a local `wasm-builder` subprocess pointed at a freshly prepared
//!    deps dir (mirrors the Dockerfile's `/deps` setup).
//! 2. Boot `MockExchange` + rengine engine + rengine HTTP API (same wiring
//!    the `bin/trader` binary uses — shared `StrategiesHandler`, adapter
//!    executor registered, HTTP API on its own random port).
//! 3. POST the `one_ask_one_bid_with_spread` Rust source verbatim to
//!    `wasm-builder:/build`, receive raw WASM bytes back.
//! 4. POST those WASM bytes plus a TOML config to
//!    `rengine:/strategies/{id}` — this is the path rengine's UI hits after
//!    the builder hands back a built strategy.
//! 5. Wait for the strategy to execute and assert the bid/ask orders land on
//!    the mock exchange, with the configured account/instrument/spread.
//!
//! The test is `#[ignore]` by default because it requires the release build
//! of the wasm-builder binary and does a real `cargo build --target
//! wasm32-wasip2` inside the builder. Run it explicitly with:
//!
//! ```bash
//! cargo build --release --manifest-path services/wasm-builder/Cargo.toml
//! cargo test -p integration-tests --test full_e2e_source_to_orders -- --ignored --nocapture
//! ```

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use integration_tests::{
    hl_eth_usdc_spot_market, hl_spot_account, hl_spot_book_key, hl_spot_instrument,
    hl_spot_venue_book_key, init_tracing, seed::seed_two_sided_book, PreEngineHarness,
    HL_ACCOUNT_ID,
};
use mock_exchange::utils::get_available_port;
use mock_exchange_adapter::SubscriptionSpec;
use rengine_api::{events as api_events, spawn_http_api, AppState};
use rengine_types::{Action, Level, Side, TopBookUpdate};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tempfile::TempDir;
use tokio::process::{Child, Command};

/// The Rust source shipped to the builder — read from disk at test time so
/// future edits to the strategy keep the test honest instead of baking in a
/// stale copy.
fn strategy_source() -> Result<String> {
    let path = workspace_root().join("strategies/one_ask_one_bid_with_spread/src/lib.rs");
    std::fs::read_to_string(&path)
        .with_context(|| format!("reading strategy source from {}", path.display()))
}

// --------------------------------------------------------------------
// Deps dir + wasm-builder process
// --------------------------------------------------------------------

/// Absolute workspace root — `integration-tests`'s grandparent.
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("workspace root")
}

const STRATEGY_API_TOML: &str = r#"[package]
name = "strategy-api"
version = "0.1.0"
edition = "2021"

[dependencies]
rengine-types = { path = "../rengine-types" }
rengine-macros = { path = "../rengine-macros" }
anyhow = "1"
borsh = { version = "1.5", features = ["derive"] }
parking_lot = "0.12"
rust_decimal = { version = "1.36", features = ["borsh", "serde-str", "maths", "c-repr"] }
rust_decimal_macros = "1.36"
serde = { version = "1", features = ["derive"] }
toml = "0.9"
wit-bindgen = "0.42"
"#;

const RENGINE_TYPES_TOML: &str = r#"[package]
name = "rengine-types"
version = "0.0.1"
edition = "2021"

[dependencies]
anyhow = "1"
chrono = { version = "0.4", features = ["serde"] }
borsh = { version = "1.5", features = ["derive"] }
rust_decimal = { version = "1.36", features = ["borsh", "serde-str", "maths", "c-repr"] }
rust_decimal_macros = "1.36"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
smol_str = { version = "0.3", features = ["borsh", "serde"] }
hex = "0.4"
humantime = "2"
"#;

const RENGINE_MACROS_TOML: &str = r#"[package]
name = "rengine-macros"
version = "0.0.1"
edition = "2021"

[lib]
proc-macro = true

[dependencies]
quote = "1"
syn = { version = "2", features = ["full", "visit"] }
proc-macro2 = "1"
"#;

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("mkdir {}", dst.display()))?;
    for entry in std::fs::read_dir(src).with_context(|| format!("readdir {}", src.display()))? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir(&src_path, &dst_path)?;
        } else if ty.is_file() {
            std::fs::copy(&src_path, &dst_path)
                .with_context(|| format!("copy {} → {}", src_path.display(), dst_path.display()))?;
        }
    }
    Ok(())
}

fn prepare_deps_dir(deps_dir: &Path) -> Result<()> {
    let ws = workspace_root();

    let strategy_api_dst = deps_dir.join("strategy-api");
    copy_dir(&ws.join("crates/strategy_api"), &strategy_api_dst)?;
    std::fs::write(strategy_api_dst.join("Cargo.toml"), STRATEGY_API_TOML)?;

    copy_dir(&ws.join("crates/types"), &deps_dir.join("rengine-types"))?;
    std::fs::write(
        deps_dir.join("rengine-types/Cargo.toml"),
        RENGINE_TYPES_TOML,
    )?;

    copy_dir(&ws.join("crates/macros"), &deps_dir.join("rengine-macros"))?;
    std::fs::write(
        deps_dir.join("rengine-macros/Cargo.toml"),
        RENGINE_MACROS_TOML,
    )?;

    Ok(())
}

struct WasmBuilder {
    base_url: String,
    #[allow(dead_code)] // keep tempdirs alive for the process lifetime
    deps: TempDir,
    #[allow(dead_code)]
    target: TempDir,
    child: Child,
}

impl WasmBuilder {
    async fn spawn() -> Result<Self> {
        let binary = workspace_root().join("services/wasm-builder/target/release/wasm-builder");
        if !binary.exists() {
            bail!(
                "wasm-builder binary missing at {}. Build it with \
                 `cargo build --release --manifest-path services/wasm-builder/Cargo.toml`.",
                binary.display()
            );
        }

        let deps = tempfile::tempdir().context("creating deps tempdir")?;
        let target = tempfile::tempdir().context("creating target tempdir")?;
        prepare_deps_dir(deps.path()).context("populating deps dir")?;

        let port = get_available_port();
        let addr = format!("127.0.0.1:{port}");
        let base_url = format!("http://{addr}");

        let child = Command::new(&binary)
            .env("WASM_BUILDER_DEPS_DIR", deps.path())
            .env("WASM_BUILDER_TARGET_DIR", target.path())
            .env("WASM_BUILDER_ADDR", &addr)
            .env("RUST_LOG", "wasm_builder=info")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning {}", binary.display()))?;

        let http = reqwest::Client::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if tokio::time::Instant::now() >= deadline {
                bail!("wasm-builder did not become healthy within 10s");
            }
            if http
                .get(format!("{base_url}/health"))
                .timeout(Duration::from_millis(500))
                .send()
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        Ok(Self {
            base_url,
            deps,
            target,
            child,
        })
    }

    async fn stop(mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

// --------------------------------------------------------------------
// HTTP helpers
// --------------------------------------------------------------------

#[derive(Serialize)]
struct BuildPayload<'a> {
    component_type: &'a str,
    name: &'a str,
    files: HashMap<&'a str, &'a str>,
    dependencies: Vec<&'a str>,
}

#[derive(Deserialize)]
struct BuildResponse {
    success: bool,
    wasm_base64: Option<String>,
    build_log: String,
}

async fn build_via_builder(base_url: &str, name: &str, lib_rs: &str) -> Result<(Vec<u8>, String)> {
    let mut files = HashMap::new();
    files.insert("src/lib.rs", lib_rs);
    let payload = BuildPayload {
        component_type: "strategy",
        name,
        files,
        dependencies: vec!["serde"],
    };

    let resp = reqwest::Client::new()
        .post(format!("{base_url}/build"))
        .timeout(Duration::from_secs(300))
        .json(&payload)
        .send()
        .await
        .context("posting to wasm-builder /build")?;

    let resp: BuildResponse = resp.json().await.context("parsing /build response")?;

    if !resp.success {
        return Err(anyhow!("wasm-builder build failed:\n{}", resp.build_log));
    }

    let b64 = resp
        .wasm_base64
        .ok_or_else(|| anyhow!("builder reported success but returned no wasm"))?;
    let bytes = BASE64
        .decode(b64.as_bytes())
        .context("decoding wasm_base64")?;
    Ok((bytes, resp.build_log))
}

#[derive(Serialize)]
struct AddStrategyPayload {
    wasm: String,
    config_toml: String,
}

async fn deploy_strategy(
    rengine_base: &str,
    id: &str,
    wasm: &[u8],
    config_toml: &str,
) -> Result<()> {
    let payload = AddStrategyPayload {
        wasm: BASE64.encode(wasm),
        config_toml: config_toml.to_string(),
    };

    let resp = reqwest::Client::new()
        .post(format!("{rengine_base}/strategies/{id}"))
        .timeout(Duration::from_secs(30))
        .json(&payload)
        .send()
        .await
        .context("posting to rengine /strategies/:id")?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("rengine add_strategy returned {status}: {body}");
    }

    Ok(())
}

// --------------------------------------------------------------------
// Test
// --------------------------------------------------------------------

/// Use `--ignored --nocapture` to run this; the cold-build pass through
/// wasm-builder is measured in tens of seconds.
#[tokio::test]
#[ignore = "requires release-built wasm-builder binary + wasm32-wasip2 target; slow (cold cargo build)"]
async fn full_e2e_source_builder_rengine_orders() -> Result<()> {
    init_tracing();

    // --- 1. Spawn wasm-builder.
    let builder = WasmBuilder::spawn()
        .await
        .context("spawning wasm-builder subprocess")?;

    // --- 2. Boot MockExchange + rengine engine (shared adapter + strategies
    // handler) through the existing PreEngineHarness.
    let pre = PreEngineHarness::boot(integration_tests::eth_usdc_mapping_inner()).await?;
    let _ = seed_two_sided_book(
        &pre.client,
        hl_eth_usdc_spot_market(),
        "eth",
        "usdc",
        dec!(2999),
        dec!(3001),
    )
    .await?;
    pre.client
        .set_balance("eth", HL_ACCOUNT_ID, dec!(5))
        .await?;
    pre.client
        .set_balance("usdc", HL_ACCOUNT_ID, dec!(20_000))
        .await?;

    let subscriptions = vec![SubscriptionSpec {
        account: hl_spot_account(),
        instruments: vec![hl_spot_instrument()],
    }];
    // Start the engine with NO strategies — we'll deploy via HTTP below.
    let harness = pre.start_engine(subscriptions, &[]).await?;

    // --- 3. Spin up rengine's HTTP API on a random port, sharing the same
    // StrategiesHandler the engine is cranking.
    let api_port = get_available_port();
    let rengine_base = format!("http://127.0.0.1:{api_port}");
    let events_tx = api_events::channel();
    let app_state = AppState::new(
        harness.strategies_handler.clone(),
        harness.transformers_handler.clone(),
        harness.evm_readers.clone(),
        harness.state.clone(),
        harness.external_requests_tx.clone(),
        harness.venue_configurator.clone(),
        harness.duckdb.clone(),
        Some(builder.base_url.clone()),
        events_tx,
    );
    let _http_handle = spawn_http_api(app_state, format!("127.0.0.1:{api_port}").parse()?).await?;

    // --- 4. Source → builder → wasm bytes.
    let source = strategy_source()?;
    let (wasm, build_log) =
        build_via_builder(&builder.base_url, "one_ask_one_bid_with_spread", &source)
            .await
            .context("building strategy via wasm-builder")?;
    assert!(!wasm.is_empty(), "builder returned empty wasm");
    // `build_log` is surfaced on failure only; stash for debugging when the
    // `--nocapture` flag is on.
    eprintln!(
        "wasm-builder log (trimmed): {}",
        build_log.lines().last().unwrap_or("")
    );

    // --- 5. Deploy wasm + TOML config through rengine's HTTP API.
    let config_toml = concat!(
        "account = \"hyperliquid|spot|hotwallet\"\n",
        "instrument = \"eth/usdc-spot\"\n",
        "usd_size = \"20\"\n",
        "spread_in_usd = \"1000\"\n",
    );
    deploy_strategy(
        &rengine_base,
        "one_ask_one_bid_with_spread",
        &wasm,
        config_toml,
    )
    .await?;

    // --- 6. Book must arrive in state so the strategy's first `get_book`
    // succeeds, then the strategy must post both sides at the configured
    // $1000 spread.
    let venue_key = hl_spot_venue_book_key();
    harness
        .wait_for(
            "seeded top book in state",
            Duration::from_secs(5),
            |state| {
                state
                    .book
                    .get(&venue_key)
                    .map(|b| b.top_bid.price == dec!(2999) && b.top_ask.price == dec!(3001))
                    .unwrap_or(false)
            },
        )
        .await?;

    // The engine processed the initial SetTopBook before the strategy was
    // deployed, so re-fire it to trigger the now-registered strategy.
    harness
        .changes_tx
        .send(vec![Action::SetTopBook(
            venue_key.clone(),
            TopBookUpdate {
                top_bid: Level {
                    price: dec!(2999),
                    size: dec!(1),
                },
                top_ask: Level {
                    price: dec!(3001),
                    size: dec!(1),
                },
            },
        )])
        .await
        .map_err(|e| anyhow!("re-firing SetTopBook: {e:?}"))?;

    let book_key = hl_spot_book_key();
    harness
        .wait_for(
            "strategy posted both sides (via builder-deployed wasm)",
            Duration::from_secs(15),
            |state| {
                state
                    .open_orders
                    .get(&book_key)
                    .map(|o| o.len() == 2)
                    .unwrap_or(false)
            },
        )
        .await?;

    let orders = harness.read_open_orders(&book_key);
    let ask = orders
        .values()
        .find(|o| o.side == Side::Ask)
        .ok_or_else(|| anyhow!("no ask posted"))?;
    let bid = orders
        .values()
        .find(|o| o.side == Side::Bid)
        .ok_or_else(|| anyhow!("no bid posted"))?;
    assert_eq!(
        ask.price,
        dec!(4001),
        "ask = top_ask (3001) + spread (1000)"
    );
    assert_eq!(
        bid.price,
        dec!(1999),
        "bid = top_bid (2999) - spread (1000)"
    );

    // --- 7. Cleanup.
    harness.stop().await;
    builder.stop().await;
    Ok(())
}
