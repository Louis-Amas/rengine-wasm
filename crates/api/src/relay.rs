//! Relay tracking routes. Read views are served straight from
//! `State.relay` under a short read lock; monetary values are exact
//! fixed-scale decimal strings (`Amount`'s serde form). The query logic
//! lives in `rengine_types::relay::views` and is shared with the strategy
//! host imports (`strategy_api::relay`).
//!
//! * `GET/POST /relay/settlement`                 — registered chain transfer state/commands
//! * `GET /relay/exposure`                        — trade ledger totals, excluding stale chains
//! * `GET /relay/targets`                         — in-memory inventory targets and poll freshness
//! * `POST /relay/exposure/reset`                 — persist a new ledger boundary
//! * `GET /relay/summary`                         — `RelayState::summary()`
//! * `GET /relay/holdings?chain_id=&wallet=`       — per-holding opening / latest / reconciliation
//! * `GET /relay/executions?chain_id=&wallet=&limit=` — executions (newest block first) with movements
//! * `GET /relay/orders/{request_id}`              — order link + the executions its legs point at
//! * `GET /relay/coverage`                         — coverage gaps
//! * `GET /relay/reconciliation?status=`           — reconciliations (`reconciled|discrepancy|unverifiable`)

use crate::AppState;
use axum::{
    extract::{Path, Query, State as AxumState},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use rengine_types::{
    relay::{parse_status_filter, parse_wallet_filter, DEFAULT_EXECUTION_LIMIT},
    Timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/relay/settlement",
            get(settlement).post(settlement_command),
        )
        .route("/relay/summary", get(summary))
        .route("/relay/exposure", get(exposure))
        .route("/relay/targets", get(targets))
        .route("/relay/exposure/reset", post(reset_exposure))
        .route("/relay/holdings", get(holdings))
        .route("/relay/executions", get(executions))
        .route("/relay/orders/{request_id}", get(order))
        .route("/relay/coverage", get(coverage))
        .route("/relay/reconciliation", get(reconciliation))
}

fn bad_request(message: String) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message })))
}

fn ok<T: Serialize>(value: &T) -> (StatusCode, Json<Value>) {
    match serde_json::to_value(value) {
        Ok(json) => (StatusCode::OK, Json(json)),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("serialization error: {err}") })),
        ),
    }
}

#[derive(Deserialize)]
struct HoldingsQuery {
    chain_id: Option<u64>,
    wallet: Option<String>,
}

#[derive(Deserialize)]
struct ExecutionsQuery {
    chain_id: Option<u64>,
    wallet: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct ReconciliationQuery {
    status: Option<String>,
}

/// `GET /relay/summary`
async fn summary(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let summary = state.state.read().relay.summary();
    ok(&summary)
}

/// `GET /relay/holdings?chain_id=&wallet=`
async fn holdings(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<HoldingsQuery>,
) -> impl IntoResponse {
    let wallet = match parse_wallet_filter(params.wallet.as_deref()) {
        Ok(wallet) => wallet,
        Err(err) => return bad_request(err),
    };
    let holdings =
        state
            .state
            .read()
            .relay
            .holdings_view(Timestamp::now(), params.chain_id, wallet.as_ref());
    ok(&holdings)
}

/// `GET /relay/executions?chain_id=&wallet=&limit=`
///
/// `wallet` matches executions with a movement of that wallet or whose fee
/// was paid by it. Newest block first.
async fn executions(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<ExecutionsQuery>,
) -> impl IntoResponse {
    let wallet = match parse_wallet_filter(params.wallet.as_deref()) {
        Ok(wallet) => wallet,
        Err(err) => return bad_request(err),
    };
    let limit = params.limit.unwrap_or(DEFAULT_EXECUTION_LIMIT);
    let views = state
        .state
        .read()
        .relay
        .executions_view(params.chain_id, wallet.as_ref(), limit);
    ok(&views)
}

/// `GET /relay/orders/{request_id}`
async fn order(
    AxumState(state): AxumState<AppState>,
    Path(request_id): Path<String>,
) -> impl IntoResponse {
    let found = state.state.read().relay.order_view(&request_id);
    match found {
        Some(view) => ok(&view),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("unknown relay order `{request_id}`") })),
        ),
    }
}

/// `GET /relay/coverage`
async fn coverage(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let gaps = state.state.read().relay.coverage_view();
    ok(&gaps)
}

/// `GET /relay/reconciliation?status=`
async fn reconciliation(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<ReconciliationQuery>,
) -> impl IntoResponse {
    let status = match parse_status_filter(params.status.as_deref()) {
        Ok(status) => status,
        Err(err) => return bad_request(err.to_string()),
    };
    let rows = state
        .state
        .read()
        .relay
        .reconciliations_view(Timestamp::now(), status);
    ok(&rows)
}

/// Last target snapshot plus polling health; values are never written to analytics.
async fn targets(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    ok(&state.state.read().relay.targets_view(Timestamp::now()))
}

/// Trade-only totals; stale chains are explicitly excluded, never replaced with zero.
async fn exposure(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    match state.state.read().relay.trade_exposure(Timestamp::now()) {
        Ok(view) => ok(&view),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error.to_string()})),
        ),
    }
}

/// Acknowledged only after the reset is committed to the recovery store.
async fn reset_exposure(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    match state.venue_configurator.reset_relay_exposure().await {
        Ok(reset) => ok(&reset),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error.to_string()})),
        ),
    }
}

/// Registered chain transfers and reservation-aware observed inventory.
async fn settlement(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    match state.state.read().relay.settlement_view(Timestamp::now()) {
        Ok(view) => ok(&view),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error.to_string()})),
        ),
    }
}

/// Success means the command is in the durable recovery journal, not that a
/// transaction was broadcast. The caller owns broadcast and provider correlation.
async fn settlement_command(
    AxumState(state): AxumState<AppState>,
    Json(command): Json<rengine_types::relay::settlement::Command>,
) -> impl IntoResponse {
    match state.venue_configurator.chain_settlement(command).await {
        Ok(sequence) => ok(&json!({"sequence": sequence, "durable": true})),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error.to_string()})),
        ),
    }
}
