use anyhow::Result;
use rengine_api::{events as api_events, spawn_http_api, AppState};
use rengine_config::Config;
use rengine_core::{Engine, StrategiesHandler, TransformersHandler};
use rengine_mcp::{spawn_mcp_server, McpState};
use std::{collections::HashSet, env, panic, process};
use tokio::{signal, sync::oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Abort the whole process on any thread's panic — a panicking tokio worker
/// must take the trader down with it instead of silently leaving the rest of
/// the app to run in a half-broken state.
fn install_panic_abort_hook() {
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        default_hook(info);
        process::abort();
    }));
}

#[tokio::main]
async fn main() -> Result<()> {
    install_panic_abort_hook();

    #[cfg(feature = "nanocode")]
    if env::args().nth(1).as_deref() == Some("claude-login") {
        return rengine_agent::claude_login().await;
    }

    let filter_layer = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,wasmtime=warn,cranelift=warn,cranelift_codegen=warn")
    });

    // Enable file, line number, and include the instrumented "function" field
    let fmt_layer = fmt::Layer::default()
        .with_file(true) // show source file
        .with_line_number(true) // show source line
        .with_target(false); // disable module path if you like

    tracing_subscriber::registry()
        .with(filter_layer)
        .with(fmt_layer)
        .init();

    info!("starting up Rengine :) !");

    let config_path =
        env::var("RENGINE_CONFIG").unwrap_or_else(|_| "config/config.toml".to_string());
    let config = Config::load(&config_path).await?;
    let http_addr = format!("0.0.0.0:{}", config.http_api_port);

    #[cfg(not(feature = "nanocode"))]
    anyhow::ensure!(
        env::var_os("RENGINE_AGENT_CONFIG").is_none(),
        "RENGINE_AGENT_CONFIG requires building trader with --features nanocode"
    );
    #[cfg(feature = "nanocode")]
    let agent_config = env::var_os("RENGINE_AGENT_CONFIG")
        .map(rengine_agent::Config::load)
        .transpose()?;
    #[cfg(feature = "nanocode")]
    if let Some(agent) = &agent_config {
        anyhow::ensure!(
            config.exchanges.contains_key(&agent.account),
            "embedded agent account {} is not configured in exchanges",
            agent.account
        );
    }

    let mcp_port = config.mcp_port;
    let wasm_builder_url = config.wasm_builder_url.clone();
    let events_tx = api_events::channel();
    let (mut engine, external_requests_tx) = Engine::new(config, events_tx.clone()).await?;

    seed_builtin_transformers(&engine.transformers_handler).await;
    seed_builtin_strategies(&engine.strategies_handler).await;

    let agent_ct = CancellationToken::new();
    #[cfg(feature = "nanocode")]
    let agent_handle = agent_config
        .map(|config| {
            rengine_agent::spawn(
                config,
                engine.snapshot_client(),
                external_requests_tx.clone(),
                agent_ct.clone(),
            )
        })
        .transpose()?;

    let mcp_requests_tx = external_requests_tx.clone();
    let venue_configurator = engine.venue_configurator();
    let mcp_events_tx = events_tx.clone();
    let trades_repo = engine.trades_repo();
    let http_api_state = AppState::new(
        engine.strategies_handler.clone(),
        engine.transformers_handler.clone(),
        engine.evm_readers.clone(),
        engine.state(),
        external_requests_tx,
        venue_configurator.clone(),
        trades_repo.clone(),
        wasm_builder_url.clone(),
        events_tx,
    );

    let http_handle = spawn_http_api(http_api_state, http_addr.parse()?).await?;

    let mcp_ct = CancellationToken::new();
    let mcp_handle = if let Some(mcp_port) = mcp_port {
        let mcp_state = McpState::new(
            engine.strategies_handler.clone(),
            engine.transformers_handler.clone(),
            engine.evm_readers.clone(),
            engine.state(),
            mcp_requests_tx,
            venue_configurator.clone(),
            trades_repo.clone(),
            wasm_builder_url.clone(),
            mcp_events_tx,
        );
        let mcp_addr = format!("0.0.0.0:{mcp_port}");
        Some(spawn_mcp_server(mcp_state, mcp_addr.parse()?, mcp_ct.clone()).await?)
    } else {
        None
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    // Spawn signal handling task
    let signal_agent_ct = agent_ct.clone();
    tokio::spawn(async move {
        let mut sigint = signal::unix::signal(signal::unix::SignalKind::interrupt())
            .expect("Failed to register SIGINT handler");
        let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("Failed to register SIGTERM handler");
        let mut sighup = signal::unix::signal(signal::unix::SignalKind::hangup())
            .expect("Failed to register SIGHUP handler");

        // Note: SIGSTOP cannot be caught or handled, so we don't include it

        tokio::select! {
            _ = sigint.recv() => {
                info!("Received SIGINT (Ctrl+C), initiating shutdown...");
                shutdown_tx.send(()).unwrap();
            }
            _ = sigterm.recv() => {
                info!("Received SIGTERM, initiating shutdown...");
                shutdown_tx.send(()).unwrap();
            }
            _ = sighup.recv() => {
                info!("Received SIGHUP, initiating shutdown...");
                shutdown_tx.send(()).unwrap();
            }
        }
        signal_agent_ct.cancel();
    });

    // Run the engine with shutdown flag
    if let Err(err) = engine.crank(shutdown_rx).await {
        error!(?err);
    }

    agent_ct.cancel();
    #[cfg(feature = "nanocode")]
    if let Some(completion) = agent_handle {
        if tokio::time::timeout(std::time::Duration::from_secs(5), completion)
            .await
            .is_err()
        {
            tracing::warn!("agent worker did not stop within shutdown grace period");
        }
    }
    http_handle.abort();
    mcp_ct.cancel();
    if let Some(h) = mcp_handle {
        h.abort();
    }

    info!("Application shutdown complete");
    Ok(())
}

/// Seed the built-in `market_features` / `market_features_ema` /
/// `momentum_regime` / `price_tape` / `ta_classic` transformers on first boot. Both the compiled `.cwasm` and the on-disk Rust source are
/// embedded at compile time so the UI editor can open the real code for
/// inspection (instead of falling back to the generic transformer template).
///
/// Each row is also seeded with a commented-out TOML config the operator can
/// uncomment to pick markets. A comment-only TOML parses to defaults (every
/// `Config` field uses `#[serde(default)]`), so seeded transformers stay
/// inert until edited.
///
/// Rows that already exist are left alone — operator-tuned `enabled` and
/// `config_toml` state must survive process restarts.
async fn seed_builtin_transformers(handler: &TransformersHandler) {
    const MARKET_FEATURES_WASM: &[u8] =
        include_bytes!("../../../transformers-wasm/market_features.cwasm");
    const MARKET_FEATURES_EMA_WASM: &[u8] =
        include_bytes!("../../../transformers-wasm/market_features_ema.cwasm");
    const MOMENTUM_REGIME_WASM: &[u8] =
        include_bytes!("../../../transformers-wasm/momentum_regime.cwasm");
    const PRICE_TAPE_WASM: &[u8] = include_bytes!("../../../transformers-wasm/price_tape.cwasm");
    const TA_CLASSIC_WASM: &[u8] = include_bytes!("../../../transformers-wasm/ta_classic.cwasm");
    const MARKET_FEATURES_SRC: &str =
        include_str!("../../../transformers/market_features/src/lib.rs");
    const MARKET_FEATURES_EMA_SRC: &str =
        include_str!("../../../transformers/market_features_ema/src/lib.rs");
    const MOMENTUM_REGIME_SRC: &str =
        include_str!("../../../transformers/momentum_regime/src/lib.rs");
    const PRICE_TAPE_SRC: &str = include_str!("../../../transformers/price_tape/src/lib.rs");
    const TA_CLASSIC_SRC: &str = include_str!("../../../transformers/ta_classic/src/lib.rs");

    const MARKET_FEATURES_CONFIG: &str = "\
# Markets to compute microstructure features on. Uncomment and edit, then
# restart the trader (or push a config update from the UI) to activate.
#
# markets = [
#     \"hyperliquid|eth/usd-perp\",
#     \"hyperliquid|btc/usd-perp\",
# ]
";

    const MARKET_FEATURES_EMA_CONFIG: &str = "\
# Must mirror the producer `market_features` market list or the indicator
# reads fall back to zero. Uncomment and edit to activate.
#
# markets = [
#     \"hyperliquid|eth/usd-perp\",
# ]
# interval_secs = 60
# alpha = \"0.01\"
";

    const MOMENTUM_REGIME_CONFIG: &str = "\
# Downstream of `market_features` — the market list must match the producer
# or the indicator reads fall back to zero. Uncomment and edit to activate.
#
# markets = [
#     \"hyperliquid|eth/usd-perp\",
# ]
";

    const PRICE_TAPE_CONFIG: &str = "\
# Minimal tick-level price/volume tape. Uncomment and edit, then restart the
# trader (or push a config update from the UI) to activate. Pair with the
# `ta_classic` transformer to compute RSI/MACD/Bollinger/ATR.
#
# markets = [
#     \"hyperliquid|eth/usd-perp\",
# ]
";

    const TA_CLASSIC_CONFIG: &str = "\
# Downstream of `price_tape` — the market list must match the producer or the
# indicator reads fall back to zero. Uncomment and edit to activate.
#
# markets = [
#     \"hyperliquid|eth/usd-perp\",
# ]
# interval_secs = 60
";

    let builtins = [
        (
            "market_features",
            MARKET_FEATURES_WASM,
            MARKET_FEATURES_SRC,
            MARKET_FEATURES_CONFIG,
        ),
        (
            "market_features_ema",
            MARKET_FEATURES_EMA_WASM,
            MARKET_FEATURES_EMA_SRC,
            MARKET_FEATURES_EMA_CONFIG,
        ),
        (
            "momentum_regime",
            MOMENTUM_REGIME_WASM,
            MOMENTUM_REGIME_SRC,
            MOMENTUM_REGIME_CONFIG,
        ),
        (
            "price_tape",
            PRICE_TAPE_WASM,
            PRICE_TAPE_SRC,
            PRICE_TAPE_CONFIG,
        ),
        (
            "ta_classic",
            TA_CLASSIC_WASM,
            TA_CLASSIC_SRC,
            TA_CLASSIC_CONFIG,
        ),
    ];

    let existing: HashSet<_> = handler.list().await.into_iter().map(|t| t.id).collect();

    for (name, wasm, src, config) in builtins {
        let id = name.into();
        if existing.contains(&id) {
            continue;
        }
        // Shape must match `SourcePayload` in `crates/api/src/components.rs`
        // so the UI editor's `decodeSource` sees a populated `files` map.
        let source = serde_json::json!({
            "files": { "src/lib.rs": src },
            "dependencies": ["serde"],
        })
        .to_string();
        if let Err(err) = handler
            .add(id, wasm, false, Some(source), config.to_string())
            .await
        {
            error!(?err, "failed to seed {name} transformer");
        }
    }
}

/// Seed the built-in strategies on first boot, mirroring
/// [`seed_builtin_transformers`]. Every strategy is inserted **disabled** with a
/// commented-out TOML template so operators can review and enable it from the
/// UI without a rebuild. Existing rows are left alone so operator-tuned state
/// survives restarts.
async fn seed_builtin_strategies(handler: &StrategiesHandler) {
    const FARB_WASM: &[u8] = include_bytes!("../../../strategies-wasm/farb.cwasm");
    const ONE_ASK_ONE_BID_WASM: &[u8] =
        include_bytes!("../../../strategies-wasm/one_ask_one_bid_with_spread.cwasm");
    const TWAP_WASM: &[u8] = include_bytes!("../../../strategies-wasm/twap.cwasm");
    const EXPOSURE_BAND_WASM: &[u8] =
        include_bytes!("../../../strategies-wasm/exposure_band.cwasm");

    const FARB_SRC: &str = include_str!("../../../strategies/farb/src/lib.rs");
    const ONE_ASK_ONE_BID_SRC: &str =
        include_str!("../../../strategies/one_ask_one_bid_with_spread/src/lib.rs");
    const TWAP_SRC: &str = include_str!("../../../strategies/twap/src/lib.rs");
    const EXPOSURE_BAND_SRC: &str = include_str!("../../../strategies/exposure_band/src/lib.rs");

    // Seed configs are intentionally empty — see the plugin source in the UI
    // editor for the field list. A non-empty comment-only TOML is rejected by
    // older `strategy_api::parse_config` (serde sees "missing field"), and an
    // empty string always short-circuits to `Config::default()`.
    const EMPTY_CONFIG: &str = "";

    let builtins = [
        ("farb", FARB_WASM, FARB_SRC, EMPTY_CONFIG),
        (
            "one_ask_one_bid_with_spread",
            ONE_ASK_ONE_BID_WASM,
            ONE_ASK_ONE_BID_SRC,
            EMPTY_CONFIG,
        ),
        ("twap", TWAP_WASM, TWAP_SRC, EMPTY_CONFIG),
        (
            "exposure_band",
            EXPOSURE_BAND_WASM,
            EXPOSURE_BAND_SRC,
            EMPTY_CONFIG,
        ),
    ];

    let existing: HashSet<_> = handler.list().await.into_iter().map(|t| t.id).collect();

    for (name, wasm, src, config) in builtins {
        let id = name.into();
        if existing.contains(&id) {
            continue;
        }
        let source = serde_json::json!({
            "files": { "src/lib.rs": src },
            "dependencies": ["serde"],
        })
        .to_string();
        if let Err(err) = handler
            .add(id, wasm, false, Some(source), config.to_string())
            .await
        {
            error!(?err, "failed to seed {name} strategy");
        }
    }
}
