use anyhow::{anyhow, Result};
use axum::{
    extract::{DefaultBodyLimit, Path, Query, State as AxumState},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post, put},
    Json, Router,
};
use parking_lot::RwLock;
use polymarket::{config::DEFAULT_GAMMA_BASE_URL, gamma::GammaClient};
use rengine_core::{EvmReaders, StrategiesHandler, TransformersHandler, VenueConfigurator};
use rengine_interfaces::db::TradesRepository;
use rengine_types::{
    db::MarketSelectionDb, Account, Decimal, ExecutionRequest, Instrument, MarketType,
    OrderActions, ServiceHealth, State, StrategyId, Symbol, TransformerId, Venue,
};
use rengine_utils::as_base64;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, net::SocketAddr, sync::Arc};
use tokio::{
    net::TcpListener,
    sync::{broadcast, mpsc::UnboundedSender},
    task::JoinHandle,
};
use tower_http::cors::CorsLayer;
use tracing::info;

mod components;
pub mod events;

#[derive(Clone)]
pub struct AppState {
    pub strategies_handler: StrategiesHandler,
    pub transformers_handler: TransformersHandler,
    pub evm_readers: EvmReaders,
    pub state: Arc<RwLock<State>>,
    pub external_requests_tx: UnboundedSender<ExecutionRequest>,
    pub venue_configurator: VenueConfigurator,


    pub trades_repo: Arc<dyn TradesRepository>,


    pub wasm_builder_url: Option<String>,


    pub http_client: reqwest::Client,


    pub events_tx: broadcast::Sender<events::LiveEvent>,
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        strategies_handler: StrategiesHandler,
        transformers_handler: TransformersHandler,
        evm_readers: EvmReaders,
        state: Arc<RwLock<State>>,
        external_requests_tx: UnboundedSender<ExecutionRequest>,
        venue_configurator: VenueConfigurator,
        trades_repo: Arc<dyn TradesRepository>,
        wasm_builder_url: Option<String>,
        events_tx: broadcast::Sender<events::LiveEvent>,
    ) -> Self {
        Self {
            strategies_handler,
            transformers_handler,
            evm_readers,
            state,
            external_requests_tx,
            venue_configurator,
            trades_repo,
            wasm_builder_url,
            http_client: reqwest::Client::new(),
            events_tx,
        }
    }
}

#[derive(Deserialize)]
struct TogglePayload {
    enabled: bool,
}


#[derive(Deserialize)]
struct SourceBundle {
    files: HashMap<String, String>,
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Deserialize)]
struct WasmPayload {
    #[serde(with = "as_base64")]
    wasm: Vec<u8>,
    #[serde(default)]
    config_toml: String,

    #[serde(default)]
    source: Option<SourceBundle>,
}


async fn add_strategy(
    AxumState(state): AxumState<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<WasmPayload>,
) -> impl IntoResponse {
    let id: StrategyId = id.into();
    info!("add strategy {id}");

    let result = state
        .strategies_handler
        .add(id, &payload.wasm, true, None, payload.config_toml)
        .await;

    match result {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}


async fn add_transformer(
    AxumState(state): AxumState<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<WasmPayload>,
) -> impl IntoResponse {
    let id: TransformerId = id.into();
    info!("add transformer {id}");

    let source_json = payload.source.as_ref().map(|s| {
        serde_json::json!({
            "files": s.files,
            "dependencies": s.dependencies,
        })
        .to_string()
    });
    let result = state
        .transformers_handler
        .add(id, &payload.wasm, true, source_json, payload.config_toml)
        .await;

    match result {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}


async fn add_multicall(
    AxumState(state): AxumState<AppState>,
    Path((venue, id)): Path<(String, String)>,
    Json(payload): Json<WasmPayload>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    info!(%venue, %id, "add multicall");

    let Some(reader) = state.evm_readers.get(&venue).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "evm reader not found" })),
        );
    };

    let result = reader
        .add_multicall_reader(id.into(), payload.wasm, None, payload.config_toml)
        .await;

    match result {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}


async fn remove_multicall(
    AxumState(state): AxumState<AppState>,
    Path((venue, id)): Path<(String, String)>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    info!(%venue, %id, "add multicall");

    let Some(reader) = state.evm_readers.get(&venue).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "evm reader not found" })),
        );
    };

    let result = reader.remove_multicall_reader(id.into()).await;

    match result {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}


async fn execute_strategy(
    AxumState(state): AxumState<AppState>,
    Json(payload): Json<WasmPayload>,
) -> impl IntoResponse {
    info!("received execute strategy");
    match state
        .strategies_handler
        .instantiate_and_execute(&payload.wasm, &payload.config_toml)
        .await
    {
        Ok(res) => {
            let json = serde_json::to_value(res).unwrap();
            (StatusCode::OK, Json(json))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("{}", e) })),
        ),
    }
}


async fn execute_transformer(
    AxumState(state): AxumState<AppState>,
    Json(payload): Json<WasmPayload>,
) -> impl IntoResponse {
    info!("received execute transformer");
    match state
        .transformers_handler
        .instantiate_and_execute(&payload.wasm, &payload.config_toml)
        .await
    {
        Ok(res) => {
            let json = serde_json::to_value(res).unwrap();
            (StatusCode::OK, Json(json))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("{}", e) })),
        ),
    }
}


async fn toggle_strategy_enabled(
    AxumState(state): AxumState<AppState>,
    Path(id): Path<String>,
    Json(body): Json<TogglePayload>,
) -> StatusCode {
    let id: StrategyId = id.into();
    info!("toggle strategy {id} {}", body.enabled);
    match state.strategies_handler.set_enabled(id, body.enabled).await {
        Ok(_) => StatusCode::OK,
        Err(_) => StatusCode::NOT_FOUND,
    }
}


async fn toggle_transformer_enabled(
    AxumState(state): AxumState<AppState>,
    Path(id): Path<String>,
    Json(body): Json<TogglePayload>,
) -> StatusCode {
    let id: TransformerId = id.into();
    info!("toggle transformer {id} {}", body.enabled);
    match state
        .transformers_handler
        .set_enabled(id, body.enabled)
        .await
    {
        Ok(_) => StatusCode::OK,
        Err(_) => StatusCode::NOT_FOUND,
    }
}


async fn add_evm_logs(
    AxumState(state): AxumState<AppState>,
    Path((venue, id)): Path<(String, String)>,
    Json(payload): Json<WasmPayload>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    info!(%venue, %id, "add evm logs");

    let Some(reader) = state.evm_readers.get(&venue).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "evm reader not found" })),
        );
    };

    let result = reader.add_log_reader(id, payload.wasm, None).await;

    match result {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}


async fn remove_evm_logs(
    AxumState(state): AxumState<AppState>,
    Path((venue, id)): Path<(String, String)>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    info!(%venue, %id, "remove evm logs");

    let Some(reader) = state.evm_readers.get(&venue).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "evm reader not found" })),
        );
    };

    let result = reader.remove_log_reader(id).await;

    match result {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}


async fn add_evm_reader(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
    Json(config): Json<rengine_config::EvmReaderConfig>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    info!(%venue, chain_id = config.chain_id, "add/update evm reader");
    match state
        .venue_configurator
        .add_or_update_evm_reader(venue, config)
        .await
    {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}


async fn remove_evm_reader(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    info!(%venue, "remove evm reader");
    match state.venue_configurator.remove_evm_reader(venue).await {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}

fn clone_state_chunked(lock: &parking_lot::RwLock<State>) -> State {
    let mut out = State::default();
    out.service_health = lock.read().service_health.clone();
    out.inflight_order_requests = lock.read().inflight_order_requests.clone();
    out.indicators = lock.read().indicators.clone();
    out.balances = lock.read().balances.clone();
    out.book = lock.read().book.clone();
    out.orderbooks = lock.read().orderbooks.clone();
    out.open_orders = lock.read().open_orders.clone();
    out.positions = lock.read().positions.clone();
    out.spot_exposures = lock.read().spot_exposures.clone();
    out.market_specs = lock.read().market_specs.clone();
    out.storage = lock.read().storage.clone();
    out.pending_transactions = lock.read().pending_transactions.clone();
    out
}

async fn get_state(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    Json(clone_state_chunked(&state.state))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HealthPayload {
    status: String,
    message: String,
    account: Option<Account>,
    trading_enabled: bool,
    ttl_secs: u64,
}

impl HealthPayload {
    fn into_health(self, service: &str, now_ms: u64) -> Result<ServiceHealth, &'static str> {
        if service.is_empty()
            || service.len() > 64
            || !service
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("service must be 1..64 ASCII letters, digits, '.', '_' or '-'");
        }
        let status = match self.status.as_str() {
            "healthy" => rengine_types::ReportedStatus::Healthy,
            "degraded" => rengine_types::ReportedStatus::Degraded,
            "paused" => rengine_types::ReportedStatus::Paused,
            _ => return Err("status must be healthy, degraded or paused"),
        };
        if self.message.len() > 2048 {
            return Err("message must be at most 2048 bytes");
        }
        if !(1..=30).contains(&self.ttl_secs) {
            return Err("ttl_secs must be 1..30");
        }
        Ok(ServiceHealth {
            status,
            message: self.message,
            observed_at_ms: now_ms,
            valid_until_ms: now_ms.saturating_add(self.ttl_secs * 1000),
            account: self.account,
            trading_enabled: self.trading_enabled,
        })
    }
}

#[derive(Serialize)]
struct HealthView {
    #[serde(flatten)]
    report: ServiceHealth,
    effective_status: rengine_types::EffectiveStatus,
    effective_trading_enabled: bool,
}

impl HealthView {
    fn new(report: ServiceHealth, now_ms: u64) -> Self {
        Self {
            effective_status: report.effective_status(now_ms),
            effective_trading_enabled: report.permits_trading(now_ms),
            report,
        }
    }
}


async fn get_state_health(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let state = state.state.read();
    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let services: HashMap<_, _> = state
        .service_health
        .iter()
        .map(|(name, report)| (name.clone(), HealthView::new(report.clone(), now_ms)))
        .collect();
    Json(serde_json::json!({
        "services": services,
        "inflight_order_requests": state.inflight_order_requests,
    }))
}


async fn put_state_health(
    AxumState(state): AxumState<AppState>,
    Path(service): Path<String>,
    Json(payload): Json<HealthPayload>,
) -> impl IntoResponse {
    let mut state = state.state.write();
    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    match payload.into_health(&service, now_ms) {
        Ok(report) => {
            state.set_service_health(service, report.clone(), now_ms);
            (
                StatusCode::OK,
                Json(serde_json::json!(HealthView::new(report, now_ms))),
            )
        }
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": error})),
        ),
    }
}


#[derive(Deserialize)]
struct FilterByVenueSymbol {
    venue: Option<String>,
    symbol: Option<String>,
}

#[derive(Deserialize)]
struct FilterByVenueInstrument {
    venue: Option<String>,
    instrument: Option<String>,
}

#[derive(Deserialize)]
struct FilterByPrefix {
    prefix: Option<String>,
}


async fn get_state_balances(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<FilterByVenueSymbol>,
) -> impl IntoResponse {
    let state = state.state.read();
    let filtered: serde_json::Map<String, serde_json::Value> = state
        .balances
        .iter()
        .filter(|(key, _)| {
            params
                .venue
                .as_ref()
                .is_none_or(|v| key.account.venue.as_str() == v)
                && params
                    .symbol
                    .as_ref()
                    .is_none_or(|s| key.symbol.as_str() == s)
        })
        .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
        .collect();
    (StatusCode::OK, Json(serde_json::Value::Object(filtered)))
}


async fn get_state_positions(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<FilterByVenueInstrument>,
) -> impl IntoResponse {
    let state = state.state.read();
    let filtered: serde_json::Map<String, serde_json::Value> = state
        .positions
        .iter()
        .filter(|(key, _)| {
            params
                .venue
                .as_ref()
                .is_none_or(|v| key.account.venue.as_str() == v)
                && params
                    .instrument
                    .as_ref()
                    .is_none_or(|i| key.instrument.as_str() == i)
        })
        .map(|(k, v)| {
            let value = serde_json::to_value(v).unwrap_or(serde_json::Value::Null);
            (k.to_string(), value)
        })
        .collect();
    (StatusCode::OK, Json(serde_json::Value::Object(filtered)))
}


async fn get_state_book(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<FilterByVenueInstrument>,
) -> impl IntoResponse {
    let state = state.state.read();
    let entries: Vec<serde_json::Value> = state
        .book
        .iter()
        .filter(|(key, _)| {
            params.venue.as_ref().is_none_or(|v| key.venue.as_str() == v)
                && params
                    .instrument
                    .as_ref()
                    .is_none_or(|i| key.instrument.as_str() == i)
        })
        .map(|(key, book)| {
            serde_json::json!({
                "key": key.to_string(),
                "top_bid": { "price": book.top_bid.price.to_string(), "size": book.top_bid.size.to_string() },
                "top_ask": { "price": book.top_ask.price.to_string(), "size": book.top_ask.size.to_string() },
                "mid": book.mid().to_string(),
            })
        })
        .collect();
    (StatusCode::OK, Json(serde_json::json!(entries)))
}


async fn get_state_open_orders(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<FilterByVenueInstrument>,
) -> impl IntoResponse {
    let state = state.state.read();
    let filtered: serde_json::Map<String, serde_json::Value> = state
        .open_orders
        .iter()
        .filter(|(key, _)| {
            params
                .venue
                .as_ref()
                .is_none_or(|v| key.account.venue.as_str() == v)
                && params
                    .instrument
                    .as_ref()
                    .is_none_or(|i| key.instrument.as_str() == i)
        })
        .map(|(k, orders)| {
            let orders_json = serde_json::to_value(orders).unwrap_or_default();
            (k.to_string(), orders_json)
        })
        .collect();
    (StatusCode::OK, Json(serde_json::Value::Object(filtered)))
}


async fn get_state_indicators(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<FilterByPrefix>,
) -> impl IntoResponse {
    let state = state.state.read();
    let filtered: serde_json::Map<String, serde_json::Value> = state
        .indicators
        .iter()
        .filter(|(key, _)| {
            params
                .prefix
                .as_ref()
                .is_none_or(|p| key.as_str().starts_with(p.as_str()))
        })
        .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
        .collect();
    (StatusCode::OK, Json(serde_json::Value::Object(filtered)))
}


async fn get_state_market_spec_one(
    AxumState(state): AxumState<AppState>,
    Path((venue, instrument)): Path<(String, String)>,
) -> impl IntoResponse {
    let key = rengine_types::VenueBookKey {
        venue: venue.into(),
        instrument: instrument.into(),
    };
    let state = state.state.read();
    match state.market_specs.get(&key) {
        Some(spec) => {
            let mut val = serde_json::to_value(spec).unwrap_or_default();
            if let serde_json::Value::Object(ref mut m) = val {
                m.insert(
                    "key".to_string(),
                    serde_json::Value::String(key.to_string()),
                );
            }
            (StatusCode::OK, Json(val))
        }
        None => (StatusCode::OK, Json(serde_json::Value::Null)),
    }
}


async fn get_state_market_specs(
    AxumState(state): AxumState<AppState>,
    Query(params): Query<FilterByVenueInstrument>,
) -> impl IntoResponse {
    let state = state.state.read();
    let entries: Vec<serde_json::Value> = state
        .market_specs
        .iter()
        .filter(|(key, _)| {
            params
                .venue
                .as_ref()
                .is_none_or(|v| key.venue.as_str() == v)
                && params
                    .instrument
                    .as_ref()
                    .is_none_or(|i| key.instrument.as_str() == i)
        })
        .map(|(key, spec)| {
            let mut val = serde_json::to_value(spec).unwrap_or_default();
            if let serde_json::Value::Object(ref mut m) = val {
                m.insert(
                    "key".to_string(),
                    serde_json::Value::String(key.to_string()),
                );
            }
            val
        })
        .collect();
    (StatusCode::OK, Json(serde_json::json!(entries)))
}


async fn post_orders(
    AxumState(state): AxumState<AppState>,
    Json(action): Json<OrderActions>,
) -> impl IntoResponse {
    let request = ExecutionRequest::Orderbook(action);
    match state.external_requests_tx.send(request) {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}


async fn delete_orders(
    AxumState(state): AxumState<AppState>,
    Json(action): Json<OrderActions>,
) -> impl IntoResponse {
    let request = ExecutionRequest::Orderbook(action);
    match state.external_requests_tx.send(request) {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}

#[derive(Serialize)]
struct VenueEntry {
    venue: Venue,
    kind: rengine_config::ReaderKind,
}


async fn list_venues(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let venues: Vec<VenueEntry> = state
        .venue_configurator
        .venues()
        .into_iter()
        .map(|(venue, kind)| VenueEntry { venue, kind })
        .collect();
    (StatusCode::OK, Json(venues))
}

#[derive(Serialize)]
struct InstrumentEntry {
    instrument: Instrument,
    base: rengine_types::Symbol,
    quote: rengine_types::Symbol,
    market_type: MarketType,
}


async fn list_venue_instruments(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    let entries: Vec<InstrumentEntry> = state
        .venue_configurator
        .instruments(&venue)
        .into_iter()
        .map(|(_native, details)| InstrumentEntry {
            instrument: details.key(),
            base: details.base,
            quote: details.quote,
            market_type: details.market_type,
        })
        .collect();
    (StatusCode::OK, Json(entries))
}

#[derive(Serialize)]
struct EnabledMarketEntry {
    instrument: Instrument,
    market_type: MarketType,
}


async fn list_enabled_markets(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    match state
        .venue_configurator
        .enabled_markets(venue.clone())
        .await
    {
        Ok(rows) => {
            let out: Vec<EnabledMarketEntry> = rows
                .into_iter()
                .map(|r| EnabledMarketEntry {
                    instrument: state
                        .venue_configurator
                        .to_canonical(&venue, &r.instrument)
                        .unwrap_or(r.instrument),
                    market_type: r.market_type,
                })
                .collect();
            (StatusCode::OK, Json(serde_json::to_value(out).unwrap()))
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        ),
    }
}

#[derive(Deserialize)]
struct SetEnabledMarketsPayload {
    markets: Vec<EnabledMarketInput>,
}

#[derive(Deserialize)]
struct EnabledMarketInput {
    instrument: Instrument,
    market_type: MarketType,
}


async fn list_market_metadata(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    match state
        .venue_configurator
        .market_metadata(venue.clone())
        .await
    {
        Ok(rows) => {
            let out: Vec<serde_json::Value> = rows
                .into_iter()
                .map(|mut r| {
                    if let Some(canonical) =
                        state.venue_configurator.to_canonical(&venue, &r.instrument)
                    {
                        r.instrument = canonical;
                    }
                    serde_json::to_value(r).unwrap()
                })
                .collect();
            (StatusCode::OK, Json(serde_json::Value::Array(out)))
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        ),
    }
}


async fn get_market_metadata(
    AxumState(state): AxumState<AppState>,
    Path((venue, instrument)): Path<(String, String)>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    let inst: Instrument = instrument.into();
    let native = state
        .venue_configurator
        .to_native(&venue, &inst)
        .unwrap_or_else(|| inst.clone());
    match state
        .venue_configurator
        .market_metadata_for(venue.clone(), native)
        .await
    {
        Ok(Some(mut row)) => {
            if let Some(canonical) = state
                .venue_configurator
                .to_canonical(&venue, &row.instrument)
            {
                row.instrument = canonical;
            }
            (StatusCode::OK, Json(serde_json::to_value(row).unwrap()))
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "no metadata for instrument" })),
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        ),
    }
}


async fn refresh_market_metadata(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    match state
        .venue_configurator
        .refresh_market_metadata(venue)
        .await
    {
        Ok(n) => (StatusCode::OK, Json(serde_json::json!({ "refreshed": n }))),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        ),
    }
}


async fn set_enabled_markets(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
    Json(payload): Json<SetEnabledMarketsPayload>,
) -> impl IntoResponse {
    let venue: Venue = venue.into();
    let markets: Vec<MarketSelectionDb> = payload
        .markets
        .into_iter()
        .map(|m| {
            let native = state
                .venue_configurator
                .to_native(&venue, &m.instrument)
                .unwrap_or_else(|| m.instrument.clone());
            MarketSelectionDb {
                venue: venue.clone(),
                instrument: native,
                market_type: m.market_type,
            }
        })
        .collect();
    info!(%venue, count = markets.len(), "set enabled markets");
    match state
        .venue_configurator
        .set_enabled_markets(venue, markets)
        .await
    {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        ),
    }
}


#[derive(Deserialize)]
struct AccountQuery {


    account: String,
}

fn parse_account_query(raw: &str) -> Result<Account, (StatusCode, Json<serde_json::Value>)> {
    raw.parse::<Account>().map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("invalid account `{raw}`: {err}") })),
        )
    })
}


async fn list_trades_handler(
    AxumState(state): AxumState<AppState>,
    Query(q): Query<AccountQuery>,
) -> impl IntoResponse {
    let account = match parse_account_query(&q.account) {
        Ok(a) => a,
        Err(resp) => return resp.into_response(),
    };
    match state.trades_repo.list_trades(account).await {
        Ok(trades) => {
            let payload: Vec<serde_json::Value> = trades
                .into_iter()
                .map(|t| {
                    serde_json::json!({
                        "received_at": t.received_at.to_rfc3339(),
                        "emitted_at": t.emitted_at.to_rfc3339(),
                        "order_id": t.order_id,
                        "trade_id": t.trade_id,
                        "account": t.account,
                        "base": t.base.to_string(),
                        "quote": t.quote.to_string(),
                        "side": t.side,
                        "market_type": t.market_type,
                        "price": t.price.to_string(),
                        "size": t.size.to_string(),
                        "fee": t.fee.to_string(),
                        "fee_symbol": t.fee_symbol.to_string(),
                    })
                })
                .collect();
            (StatusCode::OK, Json(serde_json::json!(payload))).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}


async fn list_exposures_handler(
    AxumState(state): AxumState<AppState>,
    Query(q): Query<AccountQuery>,
) -> impl IntoResponse {
    let account = match parse_account_query(&q.account) {
        Ok(a) => a,
        Err(resp) => return resp.into_response(),
    };
    match state.trades_repo.load_exposures(account).await {
        Ok(rows) => {
            let payload: Vec<serde_json::Value> = rows
                .into_iter()
                .map(|e| {
                    serde_json::json!({
                        "account": e.account.to_string(),
                        "base": e.base.to_string(),
                        "quote": e.quote.to_string(),
                        "base_exposure": e.base_exposure.to_string(),
                        "quote_exposure": e.quote_exposure.to_string(),
                        "at": chrono::DateTime::<chrono::Utc>::from(e.at).to_rfc3339(),
                        "latest_emitted_at": chrono::DateTime::<chrono::Utc>::from(e.latest_emitted_at).to_rfc3339(),
                    })
                })
                .collect();
            (StatusCode::OK, Json(serde_json::json!(payload))).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}


async fn list_exposure_overrides_handler(
    AxumState(state): AxumState<AppState>,
    Query(q): Query<AccountQuery>,
) -> impl IntoResponse {
    let account = match parse_account_query(&q.account) {
        Ok(a) => a,
        Err(resp) => return resp.into_response(),
    };
    match state.trades_repo.load_initial_cex_balances(account).await {
        Ok(rows) => {
            let payload: Vec<serde_json::Value> = rows
                .into_iter()
                .map(|r| {
                    serde_json::json!({
                        "account": r.account.to_string(),
                        "symbol": r.symbol.to_string(),
                        "amount": r.amount.to_string(),
                    })
                })
                .collect();
            (StatusCode::OK, Json(serde_json::json!(payload))).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct ExposureOverridePayload {
    account: String,
    symbol: String,

    amount: String,
}


async fn upsert_exposure_override_handler(
    AxumState(state): AxumState<AppState>,
    Json(payload): Json<ExposureOverridePayload>,
) -> impl IntoResponse {
    let account: Account = match payload.account.parse() {
        Ok(a) => a,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("invalid account `{}`: {err}", payload.account)
                })),
            )
                .into_response();
        }
    };
    let amount: Decimal = match payload.amount.parse() {
        Ok(a) => a,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("invalid amount `{}`: {err}", payload.amount)
                })),
            )
                .into_response();
        }
    };
    let symbol: Symbol = payload.symbol.trim().into();
    if symbol.as_str().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "symbol cannot be empty" })),
        )
            .into_response();
    }
    match state
        .trades_repo
        .upsert_initial_cex_balance(account, symbol, amount)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "ok",
                "note": "override takes effect on next engine restart"
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct ExposureOverrideDeleteQuery {
    account: String,
    symbol: String,
}


async fn delete_exposure_override_handler(
    AxumState(state): AxumState<AppState>,
    Query(q): Query<ExposureOverrideDeleteQuery>,
) -> impl IntoResponse {
    let account = match parse_account_query(&q.account) {
        Ok(a) => a,
        Err(resp) => return resp.into_response(),
    };
    let symbol: Symbol = q.symbol.trim().into();
    if symbol.as_str().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "symbol cannot be empty" })),
        )
            .into_response();
    }
    match state
        .trades_repo
        .delete_initial_cex_balance(account, symbol)
        .await
    {
        Ok(deleted) => (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "ok", "deleted": deleted })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}


#[derive(Debug, Deserialize)]
struct PolymarketSearchParams {
    q: String,
    #[serde(default = "default_search_limit")]
    limit: usize,
}

const fn default_search_limit() -> usize {
    25
}

async fn polymarket_search(
    AxumState(_state): AxumState<AppState>,
    Path(venue): Path<String>,
    Query(params): Query<PolymarketSearchParams>,
) -> impl IntoResponse {
    if !venue.eq_ignore_ascii_case("polymarket") {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "search only supported on polymarket" })),
        );
    }
    let client = GammaClient::new(DEFAULT_GAMMA_BASE_URL.to_string());
    match client.search_outcomes(&params.q, params.limit).await {
        Ok(outcomes) => (StatusCode::OK, Json(serde_json::json!(outcomes))),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        ),
    }
}


#[derive(Debug, Deserialize)]
struct DiscoverAndEnableBody {
    condition_ids: Vec<String>,
}

async fn polymarket_discover_and_enable(
    AxumState(state): AxumState<AppState>,
    Path(venue): Path<String>,
    Json(body): Json<DiscoverAndEnableBody>,
) -> impl IntoResponse {
    if !venue.eq_ignore_ascii_case("polymarket") {
        return (
            StatusCode::NOT_FOUND,
            Json(
                serde_json::json!({ "error": "discover_and_enable only supported on polymarket" }),
            ),
        );
    }
    if body.condition_ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "condition_ids must not be empty" })),
        );
    }
    let venue_obj: Venue = venue.into();
    let client = GammaClient::new(DEFAULT_GAMMA_BASE_URL.to_string());
    let outcomes = match client.fetch_by_condition_ids(&body.condition_ids).await {
        Ok(o) => o,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": format!("gamma: {err}") })),
            );
        }
    };
    if outcomes.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "no markets returned for those condition_ids" })),
        );
    }

    let (fragment, metadata) =
        prediction_markets::mapping_and_metadata_from_outcomes(venue_obj.clone(), &outcomes);
    let markets_to_enable: Vec<MarketSelectionDb> = outcomes
        .iter()
        .map(|o| MarketSelectionDb {
            venue: venue_obj.clone(),
            instrument: o.instrument.clone(),
            market_type: rengine_types::MarketType::Prediction,
        })
        .collect();
    let added = markets_to_enable.len();

    match state
        .venue_configurator
        .extend_and_enable(venue_obj, fragment, metadata, markets_to_enable)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "ok", "added": added })),
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        ),
    }
}


pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/strategies/execute", post(execute_strategy))
        .route("/strategies/{id}", post(add_strategy))
        .route("/strategies/{id}/toggle", put(toggle_strategy_enabled))
        .route("/transformers/execute", post(execute_transformer))
        .route("/transformers/{id}", post(add_transformer))
        .route("/transformers/{id}/toggle", put(toggle_transformer_enabled))
        .route("/evm/{venue}/multicall/{id}", post(add_multicall))
        .route("/evm/{venue}/multicall/{id}", delete(remove_multicall))
        .route("/evm/{venue}/logs/{id}", post(add_evm_logs))
        .route("/evm/{venue}/logs/{id}", delete(remove_evm_logs))
        .route("/state", get(get_state))
        .route("/state/health", get(get_state_health))
        .route("/state/health/{service}", put(put_state_health))
        .route("/state/balances", get(get_state_balances))
        .route("/state/positions", get(get_state_positions))
        .route("/state/book", get(get_state_book))
        .route("/state/open_orders", get(get_state_open_orders))
        .route("/state/indicators", get(get_state_indicators))
        .route("/state/market_specs", get(get_state_market_specs))
        .route(
            "/state/market_specs/{venue}/{instrument}",
            get(get_state_market_spec_one),
        )
        .route("/orders", post(post_orders).delete(delete_orders))
        .route("/trades", get(list_trades_handler))
        .route("/exposures", get(list_exposures_handler))
        .route(
            "/exposures/overrides",
            get(list_exposure_overrides_handler)
                .post(upsert_exposure_override_handler)
                .delete(delete_exposure_override_handler),
        )
        .route("/venues", get(list_venues))
        .route("/venues/{venue}/instruments", get(list_venue_instruments))
        .route(
            "/venues/{venue}/enabled_markets",
            get(list_enabled_markets).put(set_enabled_markets),
        )
        .route("/venues/{venue}/market_metadata", get(list_market_metadata))
        .route(
            "/venues/{venue}/market_metadata/{instrument}",
            get(get_market_metadata),
        )
        .route(
            "/venues/{venue}/market_metadata/refresh",
            post(refresh_market_metadata),
        )
        .route("/venues/{venue}/search", get(polymarket_search))
        .route(
            "/venues/{venue}/discover_and_enable",
            post(polymarket_discover_and_enable),
        )


        .route("/components/strategies", get(components::list_strategies))
        .route(
            "/components/strategies/{id}/source",
            post(components::deploy_strategy_source),
        )
        .route(
            "/components/transformers",
            get(components::list_transformers),
        )
        .route(
            "/components/transformers/{id}/source",
            post(components::deploy_transformer_source),
        )
        .route(
            "/components/transformers/{id}/config",
            post(components::update_transformer_config),
        )
        .route(
            "/components/strategies/{id}/config",
            post(components::update_strategy_config),
        )
        .route("/components/evm/venues", get(components::list_evm_venues))
        .route(
            "/components/evm/venues/{venue}",
            post(add_evm_reader).delete(remove_evm_reader),
        )
        .route(
            "/components/evm/{venue}/multicalls",
            get(components::list_multicalls),
        )
        .route(
            "/components/evm/{venue}/multicalls/{id}/source",
            post(components::deploy_multicall_source),
        )
        .route(
            "/components/evm/{venue}/multicalls/{id}/config",
            post(components::update_multicall_config),
        )
        .route(
            "/components/evm/{venue}/logs",
            get(components::list_evm_logs),
        )
        .route(
            "/components/evm/{venue}/logs/{id}/source",
            post(components::deploy_evm_logs_source),
        )
        .route("/components/build", post(components::proxy_build))
        .route("/components/check", post(components::proxy_check))
        .route("/components/test", post(components::test_component))
        .route("/events/stream", get(events::stream))
        .layer(CorsLayer::permissive())
        .layer(DefaultBodyLimit::max(20 * 1024 * 1024))
        .with_state(state)
}

pub async fn spawn_http_api(state: AppState, addr: SocketAddr) -> Result<JoinHandle<Result<()>>> {
    info!("starting http api {addr:?}");
    let listener = TcpListener::bind(addr).await?;
    let app = build_router(state);

    let handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .map_err(|e| anyhow!("server error: {e}"))
    });

    Ok(handle)
}
