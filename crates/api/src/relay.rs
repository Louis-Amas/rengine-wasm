//! Relay tracking routes. Read views are served straight from
//! `State.relay` under a short read lock; monetary values are exact
//! fixed-scale decimal strings (`Amount`'s serde form).
//!
//! * `GET /relay/exposure`                        — trade ledger totals, excluding stale chains
//! * `POST /relay/exposure/reset`                 — persist a new ledger boundary
//! * `GET /relay/summary`                         — `RelayState::summary()`
//! * `GET /relay/holdings?chain_id=&wallet=`       — per-holding opening / latest / reconciliation
//! * `GET /relay/executions?chain_id=&wallet=&limit=` — executions (newest block first) with movements
//! * `GET /relay/orders/{request_id}`              — order link + the executions its legs point at
//! * `GET /relay/internal?wallet=`                 — internal ledger: events, baselines, claims, reservations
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
use rengine_types::relay::{
    Address, Execution, ExecutionId, HoldingKey, Movement, ReconciliationStatus, WalletAddress,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const DEFAULT_EXECUTION_LIMIT: usize = 100;
const MAX_EXECUTION_LIMIT: usize = 1_000;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/relay/summary", get(summary))
        .route("/relay/exposure", get(exposure))
        .route("/relay/liquidity", get(liquidity))
        .route("/relay/exposure/reset", post(reset_exposure))
        .route("/relay/holdings", get(holdings))
        .route("/relay/executions", get(executions))
        .route("/relay/orders/{request_id}", get(order))
        .route("/relay/internal", get(internal))
        .route("/relay/coverage", get(coverage))
        .route("/relay/reconciliation", get(reconciliation))
}

fn bad_request(message: String) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message })))
}

async fn liquidity(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    match state
        .state
        .read()
        .relay
        .liquidity_exposure(rengine_types::Timestamp::now())
    {
        Ok(view) => ok(&view),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":error.to_string()})),
        ),
    }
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

/// Canonical wallet from a query parameter (`0x…` EVM or base58 SVM).
fn parse_wallet(text: Option<&str>) -> Result<Option<WalletAddress>, String> {
    match text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => Address::infer(text)
            .map(Some)
            .map_err(|err| format!("invalid wallet `{text}`: {err}")),
        None => Ok(None),
    }
}

fn holding_matches(
    key: &HoldingKey,
    chain_id: Option<u64>,
    wallet: Option<&WalletAddress>,
) -> bool {
    chain_id.is_none_or(|c| key.chain_id() == c) && wallet.is_none_or(|w| &key.wallet == w)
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
struct WalletQuery {
    wallet: Option<String>,
}

#[derive(Deserialize)]
struct ReconciliationQuery {
    status: Option<String>,
}

#[derive(Serialize)]
struct ExecutionView {
    execution: Execution,
    movements: Vec<Movement>,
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
    let wallet = match parse_wallet(params.wallet.as_deref()) {
        Ok(wallet) => wallet,
        Err(err) => return bad_request(err),
    };
    let holdings: Vec<_> = state
        .state
        .read()
        .relay
        .summary()
        .holdings
        .into_iter()
        .filter(|holding| holding_matches(&holding.key, params.chain_id, wallet.as_ref()))
        .collect();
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
    let wallet = match parse_wallet(params.wallet.as_deref()) {
        Ok(wallet) => wallet,
        Err(err) => return bad_request(err),
    };
    let limit = params
        .limit
        .unwrap_or(DEFAULT_EXECUTION_LIMIT)
        .clamp(1, MAX_EXECUTION_LIMIT);

    let views: Vec<ExecutionView> = {
        let guard = state.state.read();
        let relay = &guard.relay;
        let mut movements_by_execution: BTreeMap<&ExecutionId, Vec<&Movement>> = BTreeMap::new();
        for movement in relay.movements.values() {
            movements_by_execution
                .entry(&movement.id.execution)
                .or_default()
                .push(movement);
        }
        let mut selected: Vec<&Execution> = relay
            .executions
            .values()
            .filter(|execution| params.chain_id.is_none_or(|c| execution.id.chain_id == c))
            .filter(|execution| {
                wallet.as_ref().is_none_or(|w| {
                    execution.fee.as_ref().is_some_and(|fee| &fee.payer == w)
                        || movements_by_execution
                            .get(&execution.id)
                            .is_some_and(|ms| ms.iter().any(|m| &m.wallet == w))
                })
            })
            .collect();
        selected.sort_by(|a, b| b.block.cmp(&a.block).then_with(|| a.id.cmp(&b.id)));
        selected
            .into_iter()
            .take(limit)
            .map(|execution| ExecutionView {
                execution: execution.clone(),
                movements: movements_by_execution
                    .get(&execution.id)
                    .map(|ms| ms.iter().map(|m| (*m).clone()).collect())
                    .unwrap_or_default(),
            })
            .collect()
    };
    ok(&views)
}

/// `GET /relay/orders/{request_id}`
async fn order(
    AxumState(state): AxumState<AppState>,
    Path(request_id): Path<String>,
) -> impl IntoResponse {
    let found = {
        let guard = state.state.read();
        let relay = &guard.relay;
        relay.orders.get(request_id.as_str()).map(|order| {
            let executions: Vec<Execution> = order
                .legs
                .iter()
                .filter_map(|leg| relay.executions.get(&leg.execution_id()).cloned())
                .collect();
            let missing: Vec<String> = order
                .legs
                .iter()
                .filter(|leg| !relay.executions.contains_key(&leg.execution_id()))
                .map(|leg| leg.execution_id().to_string())
                .collect();
            json!({
                "order": order,
                "executions": executions,
                "legs_without_chain_evidence": missing,
            })
        })
    };
    match found {
        Some(body) => (StatusCode::OK, Json(body)),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("unknown relay order `{request_id}`") })),
        ),
    }
}

/// `GET /relay/internal?wallet=`
async fn internal(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<WalletQuery>,
) -> impl IntoResponse {
    let wallet = match parse_wallet(params.wallet.as_deref()) {
        Ok(wallet) => wallet,
        Err(err) => return bad_request(err),
    };
    let body = {
        let guard = state.state.read();
        let ledger = &guard.relay.internal;
        let events: Vec<_> = ledger
            .events
            .values()
            .filter(|event| holding_matches(&event.key, None, wallet.as_ref()))
            .collect();
        let baselines: Vec<_> = ledger
            .baselines
            .values()
            .filter(|baseline| holding_matches(&baseline.key, None, wallet.as_ref()))
            .collect();
        let claims: Vec<_> = ledger
            .claims
            .values()
            .filter(|claim| wallet.as_ref().is_none_or(|w| &claim.wallet == w))
            .collect();
        let reservations: Vec<_> = ledger
            .reservations
            .values()
            .filter(|reservation| {
                wallet.as_ref().is_none_or(|w| {
                    reservation
                        .debits
                        .keys()
                        .chain(reservation.releases.keys())
                        .any(|key| &key.wallet == w)
                })
            })
            .collect();
        json!({
            "events": events,
            "baselines": baselines,
            "claims": claims,
            "reservations": reservations,
        })
    };
    (StatusCode::OK, Json(body))
}

/// `GET /relay/coverage`
async fn coverage(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let gaps: Vec<_> = state
        .state
        .read()
        .relay
        .coverage
        .values()
        .cloned()
        .collect();
    ok(&gaps)
}

/// `GET /relay/reconciliation?status=`
async fn reconciliation(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<ReconciliationQuery>,
) -> impl IntoResponse {
    let wanted = match params.status.as_deref().map(str::trim) {
        None | Some("") => None,
        Some("reconciled") => Some(0u8),
        Some("discrepancy") => Some(1),
        Some("unverifiable") => Some(2),
        Some(other) => {
            return bad_request(format!(
                "invalid status `{other}`; expected reconciled|discrepancy|unverifiable"
            ))
        }
    };
    let guard = state.state.read();
    let now = rengine_types::Timestamp::now();
    let rows: Vec<_> = guard
        .relay
        .reconciliations
        .values()
        .filter(|r| guard.relay.chain_is_fresh(r.key.chain_id(), now))
        .filter(|reconciliation| {
            wanted.is_none_or(|w| {
                w == match reconciliation.status {
                    ReconciliationStatus::Reconciled => 0,
                    ReconciliationStatus::Discrepancy => 1,
                    ReconciliationStatus::Unverifiable(_) => 2,
                }
            })
        })
        .cloned()
        .collect();
    ok(&rows)
}

/// Trade-only totals; stale chains are explicitly excluded, never replaced with zero.
async fn exposure(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    match state
        .state
        .read()
        .relay
        .trade_exposure(rengine_types::Timestamp::now())
    {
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
