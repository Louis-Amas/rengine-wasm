//! UI-facing component management: source storage, build-and-deploy, test runs.
//!
//! Companion to the low-level `wasm` POST endpoints in `lib.rs` — those accept
//! a pre-compiled `.cwasm` blob; the routes here accept Rust source, forward
//! it to the `wasm-builder` service, persist the returned binary _and_ the
//! source, and return build diagnostics to the caller.

use crate::AppState;
use alloy::hex;
use anyhow::Result;
use axum::{
    extract::{Path, State as AxumState},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use evm::{EvmLogInfo, MultiCallInfo};
use parking_lot::RwLock;
use rengine_core::{StrategyInfo, TransformerInfo};
use rengine_types::{State, StrategyId, TransformerId, Venue};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};
use tracing::info;
use wasm_runtime::{multicall::MulticallRuntime, Runtime};

/// JSON payload persisted in the `source` column for every component.
///
/// Shape is symmetric across all component types so the UI can use a single
/// Monaco-editor pane regardless of which component is being edited.
/// `config_toml` is required so a deploy always carries source + cfg + wasm
/// (wasm is produced by the builder); it's ignored by `multicall`/`evm_logs`
/// which have no init-config.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SourcePayload {
    pub files: HashMap<String, String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    pub config_toml: String,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct BuildOnlyPayload {
    pub component_type: String,
    pub name: String,
    pub files: HashMap<String, String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Inline TOML the component is `init`-ed with for the test run.
    /// Empty string falls back to `Config::default()`.
    #[serde(default)]
    pub config_toml: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BuilderResponse {
    pub success: bool,
    #[serde(default)]
    pub wasm_base64: Option<String>,
    #[serde(default)]
    pub build_log: String,
}

fn not_configured() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "error": "wasm_builder_url is not configured" })),
    )
}

async fn call_builder(
    state: &AppState,
    path: &str,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let url = state
        .wasm_builder_url
        .as_deref()
        .ok_or("wasm_builder_url is not configured")?;

    let resp = state
        .http_client
        .post(format!("{url}{path}"))
        .json(payload)
        .send()
        .await
        .map_err(|e| format!("request to wasm-builder failed: {e}"))?;

    resp.json::<serde_json::Value>()
        .await
        .map_err(|e| format!("failed to parse wasm-builder response: {e}"))
}

async fn build_and_decode(
    state: &AppState,
    component_type: &str,
    name: &str,
    payload: &SourcePayload,
) -> Result<(Vec<u8>, String, String), String> {
    let req = serde_json::json!({
        "component_type": component_type,
        "name": name,
        "files": payload.files,
        "dependencies": payload.dependencies,
    });
    let raw = call_builder(state, "/build", &req).await?;
    let parsed: BuilderResponse =
        serde_json::from_value(raw).map_err(|e| format!("builder response: {e}"))?;

    if !parsed.success {
        return Err(parsed.build_log);
    }
    let wasm_b64 = parsed
        .wasm_base64
        .ok_or_else(|| "builder reported success but no wasm returned".to_string())?;
    let wasm = BASE64
        .decode(wasm_b64.as_bytes())
        .map_err(|e| format!("invalid base64 from builder: {e}"))?;

    let source_json = serde_json::to_string(payload)
        .map_err(|e| format!("couldn't serialize source payload: {e}"))?;
    Ok((wasm, source_json, parsed.build_log))
}

// ---------------------------------------------------------------------------
// List endpoints
// ---------------------------------------------------------------------------

pub(crate) async fn list_strategies(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let items: Vec<StrategyInfo> = state.strategies_handler.list().await;
    (StatusCode::OK, Json(serde_json::to_value(items).unwrap()))
}

pub(crate) async fn list_transformers(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let items: Vec<TransformerInfo> = state.transformers_handler.list().await;
    (StatusCode::OK, Json(serde_json::to_value(items).unwrap()))
}

pub(crate) async fn list_multicalls(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
) -> impl IntoResponse {
    let venue_key: Venue = venue.into();
    let Some(reader) = state.evm_readers.get(&venue_key).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "evm reader not found" })),
        );
    };
    match reader.list_multicalls().await {
        Ok(items) => (
            StatusCode::OK,
            Json(serde_json::to_value::<Vec<MultiCallInfo>>(items).unwrap()),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}

pub(crate) async fn list_evm_logs(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
) -> impl IntoResponse {
    let venue_key: Venue = venue.into();
    let Some(reader) = state.evm_readers.get(&venue_key).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "evm reader not found" })),
        );
    };
    match reader.list_evm_logs().await {
        Ok(items) => (
            StatusCode::OK,
            Json(serde_json::to_value::<Vec<EvmLogInfo>>(items).unwrap()),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}

/// List the venues that currently have an `EvmReaderHandler` registered,
/// with their chain metadata so the UI can render the chain list and
/// pre-fill the edit form (chain id, current RPC + WS urls). The shape stays
/// backwards-compatible: `venues` is still a `[string]`, with the richer
/// per-chain objects under `chains`.
pub(crate) async fn list_evm_venues(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let venues = state.evm_readers.venues().await;
    let mut names: Vec<String> = Vec::with_capacity(venues.len());
    let mut chains: Vec<serde_json::Value> = Vec::with_capacity(venues.len());
    for venue in venues {
        names.push(venue.to_string());
        if let Some(handler) = state.evm_readers.get(&venue).await {
            chains.push(serde_json::json!({
                "venue": venue.to_string(),
                "chain_id": handler.reader.chain_id,
                "http_url": handler.reader.http_url,
                "ws_url": handler.reader.ws_url,
            }));
        }
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({ "venues": names, "chains": chains })),
    )
}

// ---------------------------------------------------------------------------
// Build / check / test proxies
// ---------------------------------------------------------------------------

pub(crate) async fn proxy_build(
    AxumState(state): AxumState<AppState>,
    Json(payload): Json<BuildOnlyPayload>,
) -> impl IntoResponse {
    if state.wasm_builder_url.is_none() {
        return not_configured();
    }
    let body = serde_json::json!({
        "component_type": payload.component_type,
        "name": payload.name,
        "files": payload.files,
        "dependencies": payload.dependencies,
    });
    match call_builder(&state, "/build", &body).await {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e })),
        ),
    }
}

pub(crate) async fn proxy_check(
    AxumState(state): AxumState<AppState>,
    Json(payload): Json<BuildOnlyPayload>,
) -> impl IntoResponse {
    if state.wasm_builder_url.is_none() {
        return not_configured();
    }
    let body = serde_json::json!({
        "component_type": payload.component_type,
        "name": payload.name,
        "files": payload.files,
        "dependencies": payload.dependencies,
    });
    match call_builder(&state, "/check", &body).await {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e })),
        ),
    }
}

/// Build from source and execute once without persisting. Useful for the UI
/// debug tab — the result includes logs the strategy/transformer emitted so
/// the author can iterate before deploying.
/// Synthetic test run for a multicall: instantiate the wasm, init it with
/// the operator's TOML, and surface the on-chain `Call3` set it would
/// dispatch on the next block tick. We don't actually hit any RPC — the
/// goal is just to let the operator iterate on `requests()` + `config()`
/// in the editor before deploying.
fn multicall_test_run(wasm: &[u8], config_toml: &str) -> Result<serde_json::Value> {
    let state: Arc<RwLock<State>> = Default::default();
    let mut runtime = Runtime::new(state)?;
    let reader = runtime.instantiate_multicall_reader(wasm)?;
    let _state_bytes = runtime.execute_multicall_reader_init(&reader, config_toml)?;
    let cfg = runtime.execute_multicall_reader_config(&reader)?;
    let calls = runtime.execute_multicall_reader_requests(&reader)?;

    let requests: Vec<serde_json::Value> = calls
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "target": c.target.to_string(),
                "allowFailure": c.allowFailure,
                "callData": format!("0x{}", hex::encode(&c.callData)),
            })
        })
        .collect();

    Ok(serde_json::json!({
        "logs": [format!("every_x_block = {}", cfg.every_x_block)],
        "requests": requests,
    }))
}

pub(crate) async fn test_component(
    AxumState(state): AxumState<AppState>,
    Json(payload): Json<BuildOnlyPayload>,
) -> impl IntoResponse {
    if state.wasm_builder_url.is_none() {
        return not_configured();
    }
    let src = SourcePayload {
        files: payload.files,
        dependencies: payload.dependencies,
        config_toml: String::new(),
    };
    let wasm = match build_and_decode(&state, &payload.component_type, &payload.name, &src).await {
        Ok((wasm, _, log)) => {
            info!(component = %payload.name, "test build succeeded");
            let _ = log;
            wasm
        }
        Err(log) => {
            return (
                StatusCode::OK,
                Json(serde_json::json!({ "success": false, "build_log": log })),
            );
        }
    };

    let result = match payload.component_type.as_str() {
        "strategy" => {
            state
                .strategies_handler
                .instantiate_and_execute(&wasm, &payload.config_toml)
                .await
        }
        "transformer" => {
            state
                .transformers_handler
                .instantiate_and_execute(&wasm, &payload.config_toml)
                .await
        }
        "multicall" => match multicall_test_run(&wasm, &payload.config_toml) {
            Ok(value) => {
                return (
                    StatusCode::OK,
                    Json(serde_json::json!({ "success": true, "result": value })),
                );
            }
            Err(e) => Err(e),
        },
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(
                    serde_json::json!({ "error": format!("test not supported for component_type {other}") }),
                ),
            );
        }
    };

    match result {
        Ok(r) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "success": true,
                "result": r,
            })),
        ),
        Err(e) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "success": false,
                "error": e.to_string(),
            })),
        ),
    }
}

// ---------------------------------------------------------------------------
// Deploy from source
// ---------------------------------------------------------------------------

pub(crate) async fn deploy_strategy_source(
    AxumState(state): AxumState<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<SourcePayload>,
) -> impl IntoResponse {
    if state.wasm_builder_url.is_none() {
        return not_configured();
    }
    let sid: StrategyId = id.clone().into();
    let (wasm, source, build_log) = match build_and_decode(&state, "strategy", &id, &payload).await
    {
        Ok(v) => v,
        Err(log) => {
            return (
                StatusCode::OK,
                Json(serde_json::json!({ "success": false, "build_log": log })),
            );
        }
    };

    match state
        .strategies_handler
        .add(sid, &wasm, true, Some(source), payload.config_toml.clone())
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({ "success": true, "build_log": build_log })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "success": false,
                "build_log": build_log,
                "error": e.to_string(),
            })),
        ),
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ConfigPayload {
    #[serde(default)]
    pub config_toml: String,
}

/// Hot-swap just the TOML config of a running strategy. Mirrors the
/// transformer endpoint — re-`init`s the existing wasm instance with the
/// new TOML and rewrites only the `config_toml` column.
pub(crate) async fn update_strategy_config(
    AxumState(state): AxumState<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<ConfigPayload>,
) -> impl IntoResponse {
    let sid: StrategyId = id.into();
    match state
        .strategies_handler
        .update_config(sid, payload.config_toml)
        .await
    {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "success": true }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "success": false,
                "error": e.to_string(),
            })),
        ),
    }
}

/// Hot-swap just the TOML config of a running transformer. Separate from
/// `deploy_*_source` so operators can retune behaviour without a rebuild.
pub(crate) async fn update_transformer_config(
    AxumState(state): AxumState<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<ConfigPayload>,
) -> impl IntoResponse {
    let tid: TransformerId = id.into();
    match state
        .transformers_handler
        .update_config(tid, payload.config_toml)
        .await
    {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "success": true }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "success": false,
                "error": e.to_string(),
            })),
        ),
    }
}

pub(crate) async fn deploy_transformer_source(
    AxumState(state): AxumState<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<SourcePayload>,
) -> impl IntoResponse {
    if state.wasm_builder_url.is_none() {
        return not_configured();
    }
    let tid: TransformerId = id.clone().into();
    let (wasm, source, build_log) =
        match build_and_decode(&state, "transformer", &id, &payload).await {
            Ok(v) => v,
            Err(log) => {
                return (
                    StatusCode::OK,
                    Json(serde_json::json!({ "success": false, "build_log": log })),
                );
            }
        };

    match state
        .transformers_handler
        .add(tid, &wasm, true, Some(source), payload.config_toml.clone())
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({ "success": true, "build_log": build_log })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "success": false,
                "build_log": build_log,
                "error": e.to_string(),
            })),
        ),
    }
}

/// Hot-swap just the TOML config of a running multicall. Mirrors the
/// transformer endpoint — the persisted wasm stays untouched and the
/// existing instance is re-`init`ed with the new TOML.
pub(crate) async fn update_multicall_config(
    AxumState(state): AxumState<AppState>,
    Path((venue, id)): Path<(String, String)>,
    Json(payload): Json<ConfigPayload>,
) -> impl IntoResponse {
    let venue_key: Venue = venue.into();
    let Some(reader) = state.evm_readers.get(&venue_key).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "evm reader not found" })),
        );
    };
    match reader
        .update_multicall_config(id.into(), payload.config_toml)
        .await
    {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "success": true }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "success": false,
                "error": e.to_string(),
            })),
        ),
    }
}

pub(crate) async fn deploy_multicall_source(
    AxumState(state): AxumState<AppState>,
    Path((venue, id)): Path<(String, String)>,
    Json(payload): Json<SourcePayload>,
) -> impl IntoResponse {
    if state.wasm_builder_url.is_none() {
        return not_configured();
    }
    let venue_key: Venue = venue.clone().into();
    let Some(reader) = state.evm_readers.get(&venue_key).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "evm reader not found" })),
        );
    };

    let (wasm, source, build_log) = match build_and_decode(&state, "multicall", &id, &payload).await
    {
        Ok(v) => v,
        Err(log) => {
            return (
                StatusCode::OK,
                Json(serde_json::json!({ "success": false, "build_log": log })),
            );
        }
    };

    match reader
        .add_multicall_reader(id.into(), wasm, Some(source), payload.config_toml.clone())
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({ "success": true, "build_log": build_log })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "success": false,
                "build_log": build_log,
                "error": e.to_string(),
            })),
        ),
    }
}

pub(crate) async fn deploy_evm_logs_source(
    AxumState(state): AxumState<AppState>,
    Path((venue, id)): Path<(String, String)>,
    Json(payload): Json<SourcePayload>,
) -> impl IntoResponse {
    if state.wasm_builder_url.is_none() {
        return not_configured();
    }
    let venue_key: Venue = venue.clone().into();
    let Some(reader) = state.evm_readers.get(&venue_key).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "evm reader not found" })),
        );
    };

    let (wasm, source, build_log) = match build_and_decode(&state, "evm_logs", &id, &payload).await
    {
        Ok(v) => v,
        Err(log) => {
            return (
                StatusCode::OK,
                Json(serde_json::json!({ "success": false, "build_log": log })),
            );
        }
    };

    match reader.add_log_reader(id, wasm, Some(source)).await {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({ "success": true, "build_log": build_log })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "success": false,
                "build_log": build_log,
                "error": e.to_string(),
            })),
        ),
    }
}
