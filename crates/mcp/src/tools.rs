use crate::McpState;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use polymarket::{
    config::DEFAULT_GAMMA_BASE_URL as POLYMARKET_DEFAULT_GAMMA_BASE_URL, gamma::GammaClient,
};
use rengine_core::{EvmLogInfo, MultiCallInfo, StrategyInfo, TransformerInfo};
use rengine_types::{
    db::MarketSelectionDb, Account, BalanceKey, Decimal, ExecutionRequest, ExecutionType,
    Instrument, MarketType, OrderActions, OrderInfo, OrderReference, OrderType, Side, Symbol,
    TimeInForce, Venue,
};
use rmcp::{handler::server::wrapper::Parameters, schemars, tool, tool_router};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    str::FromStr,
};
use tracing::info;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn json_text(json: serde_json::Value) -> String {
    serde_json::to_string_pretty(&json).unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}"))
}

/// Component source payloads are persisted as serialized JSON strings. Prefer
/// returning them to callers as structured JSON so clients don't have to
/// double-decode, but fall back to the raw string if it was stored as
/// non-JSON (legacy rows, hand-written entries).
fn decode_source(raw: Option<String>) -> serde_json::Value {
    match raw {
        Some(src) => serde_json::from_str::<serde_json::Value>(&src)
            .unwrap_or(serde_json::Value::String(src)),
        None => serde_json::Value::Null,
    }
}

fn parse_market_type(s: &str) -> Result<MarketType, String> {
    MarketType::from_str(s).map_err(|e| format!("invalid market_type: {e}"))
}

/// Case-insensitive token match for instrument filtering. Splits on `/` and
/// `-`, matches if any token equals the needle. So `"eth"` matches
/// `"ETH/USDC-perp"` but not `"WETH/USDC-perp"` (whose tokens are `WETH`,
/// `USDC`, `perp`).
fn instrument_token_match(instrument: &str, needle: &str) -> bool {
    instrument
        .split(['/', '-'])
        .any(|tok| tok.eq_ignore_ascii_case(needle))
}

/// Validate that `account` is registered with the engine by checking the
/// balances snapshot (every registered account has at least one balance
/// entry). Returns an error listing the known accounts when not found, so
/// the caller gets a synchronous, actionable message instead of a silent
/// async failure downstream.
fn ensure_account_registered(
    balances: &HashMap<BalanceKey, Decimal>,
    account: &Account,
) -> Result<(), String> {
    if balances.keys().any(|k| &k.account == account) {
        return Ok(());
    }

    let known: BTreeSet<String> = balances.keys().map(|k| k.account.to_string()).collect();
    let known_list = if known.is_empty() {
        "<none>".to_string()
    } else {
        known.into_iter().collect::<Vec<_>>().join(", ")
    };
    Err(format!(
        "unknown account {account}: no exchange registered for this \
         (venue, market_type, account_id) tuple. Known accounts: {known_list}. \
         Call `get_balances` and use the third pipe-separated segment of a \
         matching key as `account_id`.",
    ))
}

fn decode_wasm(wasm_base64: &str) -> Result<Vec<u8>, String> {
    BASE64
        .decode(wasm_base64)
        .map_err(|e| format!("invalid base64: {e}"))
}

/// Symmetric JSON shape persisted alongside every compiled component. Kept
/// byte-identical to `SourcePayload` in `crates/api/src/components.rs` so the
/// UI editor can round-trip whether the component was deployed via HTTP or
/// MCP.
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
struct SourcePayload {
    files: HashMap<String, String>,
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct BuilderResponse {
    success: bool,
    #[serde(default)]
    wasm_base64: Option<String>,
    #[serde(default)]
    build_log: String,
}

/// Build a component via the wasm-builder sidecar and return the decoded
/// wasm plus the JSON-encoded source for DB persistence. On build failure
/// returns the build log as `Err` so the tool can report it without
/// poisoning MCP's error channel with a stack of context.
async fn build_and_decode(
    state: &McpState,
    component_type: &str,
    name: &str,
    payload: &SourcePayload,
) -> Result<(Vec<u8>, String, String), String> {
    let url = state
        .wasm_builder_url
        .as_deref()
        .ok_or("wasm_builder_url is not configured")?;

    let req = serde_json::json!({
        "component_type": component_type,
        "name": name,
        "files": payload.files,
        "dependencies": payload.dependencies,
    });

    let raw: serde_json::Value = state
        .http_client
        .post(format!("{url}/build"))
        .json(&req)
        .send()
        .await
        .map_err(|e| format!("request to wasm-builder failed: {e}"))?
        .json()
        .await
        .map_err(|e| format!("failed to parse wasm-builder response: {e}"))?;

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
// Parameter structs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct FilterByVenueInstrument {
    /// Filter by venue name (case-insensitive exact match, e.g. "hyperliquid").
    venue: Option<String>,
    /// Filter by instrument token (case-insensitive). Matches if the token
    /// appears as a full `/`- or `-`-delimited segment of the instrument.
    /// So "eth" matches "ETH/USDC-perp" but not "WETH/USDC-perp".
    instrument: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DiscoverAndEnableParams {
    /// Polymarket `condition_ids` (the 0x-prefixed bytes32 from
    /// `search_polymarket_markets` results) to add to the engine and
    /// enable for trading. All markets are added on the same call.
    condition_ids: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PolymarketSearchParams {
    /// Free-text query against Polymarket event/market titles, e.g. "trump
    /// 2028", "fed rate cut march", "champions league winner". English /
    /// natural language is fine.
    q: String,
    /// Max outcomes to return. Defaults to 25; capped server-side at 500.
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct FilterByPrefix {
    /// Filter indicator keys by prefix
    prefix: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PlaceOrdersParams {
    /// Exchange venue (e.g. "hyperliquid")
    venue: String,
    /// Market type: "spot" or "perp"
    market_type: String,
    /// Account identifier
    account_id: String,
    /// JSON array of order objects. Each object: { instrument, side ("Ask"/"Bid"), price (string), size (string), `time_in_force`? ("PostOnly"/"GoodUntilCancelled"/"ImmediateOrCancel"), `order_type`? ("Limit"/"Market"/"Pegged"), `client_order_id`? }
    orders_json: String,
    /// Execution type: "Managed" or "Unmanaged" (default: "Unmanaged")
    execution_type: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct CancelOrdersParams {
    /// Exchange venue
    venue: String,
    /// Market type: "spot" or "perp"
    market_type: String,
    /// Account identifier
    account_id: String,
    /// JSON array of cancellation objects. Each: { instrument, `order_id`, `ref_type`? ("external"/"client") }
    cancellations_json: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AddStrategyParams {
    /// Strategy identifier
    id: String,
    /// Base64-encoded WASM binary
    wasm_base64: String,
    /// Optional TOML config passed to the strategy on init
    #[serde(default)]
    config_toml: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AddTransformerParams {
    /// Transformer identifier
    id: String,
    /// Base64-encoded WASM binary
    wasm_base64: String,
    /// Optional TOML config passed to the transformer on init
    #[serde(default)]
    config_toml: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ToggleStrategyParams {
    /// Strategy identifier
    id: String,
    /// Whether to enable (true) or disable (false)
    enabled: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ToggleTransformerParams {
    /// Transformer identifier
    id: String,
    /// Whether to enable (true) or disable (false)
    enabled: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ExecuteStrategyParams {
    /// Base64-encoded WASM binary
    wasm_base64: String,
    /// Optional TOML config the strategy is `init`-ed with for the run.
    /// Empty / absent falls back to `Config::default()`.
    #[serde(default)]
    config_toml: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ExecuteTransformerParams {
    /// Base64-encoded WASM binary
    wasm_base64: String,
    /// Optional TOML config the transformer is `init`-ed with for the run.
    /// Empty / absent falls back to `Config::default()`.
    #[serde(default)]
    config_toml: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct EvmWasmParams {
    /// EVM venue / chain name (e.g. "arbitrum")
    venue: String,
    /// Reader / processor identifier
    id: String,
    /// Base64-encoded WASM binary
    wasm_base64: String,
    /// Optional TOML configuration consumed by the multicall at init time.
    /// Empty string falls back to the plugin's `Config::default()`.
    #[serde(default)]
    config_toml: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct EvmIdParams {
    /// EVM venue / chain name
    venue: String,
    /// Reader / processor identifier
    id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BuildComponentParams {
    /// Component type: "strategy", "transformer", "multicall", or `evm_logs`
    component_type: String,
    /// Component name (used as the crate name)
    name: String,
    /// Source files as a map of path to content (e.g. `{"src/lib.rs": "use strategy_api::*; ..."}`)
    files: HashMap<String, String>,
    /// Optional whitelisted dependencies to include (e.g. `["serde_json", "alloy"]`)
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct CheckComponentParams {
    /// Component type: "strategy", "transformer", "multicall", or `evm_logs`
    component_type: String,
    /// Component name
    name: String,
    /// Source files as a map of path to content
    files: HashMap<String, String>,
    /// Optional whitelisted dependencies
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TestComponentParams {
    /// Component type: "strategy", "transformer" or "multicall"
    component_type: String,
    /// Component name
    name: String,
    /// Source files as a map of path to content
    files: HashMap<String, String>,
    /// Optional whitelisted dependencies
    #[serde(default)]
    dependencies: Vec<String>,
    /// Optional TOML config the component is `init`-ed with for the test
    /// run. Empty / absent falls back to `Config::default()`.
    #[serde(default)]
    config_toml: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DeployStrategySourceParams {
    /// Strategy identifier
    id: String,
    /// Source files as a map of path to content
    files: HashMap<String, String>,
    /// Optional whitelisted dependencies
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DeployTransformerSourceParams {
    /// Transformer identifier
    id: String,
    /// Source files as a map of path to content
    files: HashMap<String, String>,
    /// Optional whitelisted dependencies
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct UpdateTransformerConfigParams {
    /// Transformer identifier
    id: String,
    /// Raw TOML config to hot-swap into the running transformer
    #[serde(default)]
    config_toml: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DeployEvmComponentSourceParams {
    /// EVM venue / chain name
    venue: String,
    /// Component identifier
    id: String,
    /// Source files as a map of path to content
    files: HashMap<String, String>,
    /// Optional whitelisted dependencies
    #[serde(default)]
    dependencies: Vec<String>,
    /// Optional TOML configuration consumed by the multicall/log at init time.
    #[serde(default)]
    config_toml: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct VenueInstrumentPair {
    /// Venue name (e.g. "hyperliquid")
    venue: String,
    /// Instrument (e.g. "eth/usdc-spot")
    instrument: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct VenueOnly {
    /// Venue name (e.g. "hyperliquid", "binance-spot")
    venue: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SetEnabledMarketsParamsMcp {
    /// Venue name
    venue: String,
    /// JSON array of `{ "instrument": "...", "market_type": "spot"|"perp" }`.
    /// Replaces the full enabled-market set for the venue.
    markets_json: String,
}

#[derive(Deserialize)]
struct MarketInputMcp {
    instrument: String,
    market_type: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct VenueInstrumentMcp {
    /// Venue name.
    venue: String,
    /// Either canonical (`base/quote-market_type`) or venue-native form.
    /// Canonical is translated automatically.
    instrument: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct IdOnlyParams {
    /// Component identifier
    id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct RecentEventsParams {
    /// Maximum number of events to return (most recent first). Defaults to the
    /// full buffer if omitted.
    limit: Option<usize>,
}

// ---------------------------------------------------------------------------
// Internal order deserialization
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct OrderInput {
    instrument: String,
    side: Side,
    price: Decimal,
    size: Decimal,
    #[serde(default = "default_tif")]
    time_in_force: TimeInForce,
    #[serde(default)]
    order_type: OrderType,
    client_order_id: Option<String>,
}

const fn default_tif() -> TimeInForce {
    TimeInForce::GoodUntilCancelled
}

#[derive(Deserialize)]
struct CancelInput {
    instrument: String,
    order_id: String,
    #[serde(default = "default_ref_type")]
    ref_type: String,
}

fn default_ref_type() -> String {
    "external".to_string()
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AccountOnlyParams {
    /// Account in canonical `venue|market_type|account_id` form (e.g.
    /// `binance|spot|hotwallet`).
    account: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ExposureOverrideUpsertParams {
    /// Account in canonical `venue|market_type|account_id` form.
    account: String,
    /// Symbol to override (e.g. `BTC`, `USD`).
    symbol: String,
    /// Decimal string — preserves precision that JSON floats would round.
    amount: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ExposureOverrideDeleteParams {
    account: String,
    symbol: String,
}

fn parse_account_arg(raw: &str) -> Result<Account, String> {
    raw.parse::<Account>()
        .map_err(|err| format!("invalid account `{raw}`: {err}"))
}

// ---------------------------------------------------------------------------
// Tool router
// ---------------------------------------------------------------------------

#[tool_router(server_handler)]
impl McpState {
    // =======================================================================
    // State Reading Tools
    // =======================================================================

    #[tool(
        description = "Get a full snapshot of engine state (balances, positions, book, open orders, indicators, market specs, storage). Equivalent of HTTP GET /state."
    )]
    async fn get_state(&self) -> Result<String, String> {
        let mut snapshot = rengine_types::State::default();
        snapshot.service_health = self.state.read().service_health.clone();
        snapshot.inflight_order_requests = self.state.read().inflight_order_requests.clone();
        snapshot.indicators = self.state.read().indicators.clone();
        snapshot.balances = self.state.read().balances.clone();
        snapshot.book = self.state.read().book.clone();
        snapshot.orderbooks = self.state.read().orderbooks.clone();
        snapshot.open_orders = self.state.read().open_orders.clone();
        snapshot.positions = self.state.read().positions.clone();
        snapshot.spot_exposures = self.state.read().spot_exposures.clone();
        snapshot.market_specs = self.state.read().market_specs.clone();
        snapshot.storage = self.state.read().storage.clone();
        snapshot.pending_transactions = self.state.read().pending_transactions.clone();
        serde_json::to_value(snapshot)
            .map(json_text)
            .map_err(|e| format!("serialization error: {e}"))
    }

    #[tool(description = "Get all account balances (one entry per account+symbol).")]
    async fn get_balances(&self) -> Result<String, String> {
        let state = self.state.read();
        let entries: serde_json::Map<String, serde_json::Value> = state
            .balances
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
            .collect();

        Ok(json_text(serde_json::Value::Object(entries)))
    }

    #[tool(description = "Get all open positions (one entry per account+instrument).")]
    async fn get_positions(&self) -> Result<String, String> {
        let state = self.state.read();
        let entries: serde_json::Map<String, serde_json::Value> = state
            .positions
            .iter()
            .map(|(k, v)| {
                let value = serde_json::to_value(v).unwrap_or(serde_json::Value::Null);
                (k.to_string(), value)
            })
            .collect();

        Ok(json_text(serde_json::Value::Object(entries)))
    }

    #[tool(
        description = "Get top-of-book (best bid/ask) for instruments. Optionally filter by venue (case-insensitive exact) and/or instrument (case-insensitive token match: \"eth\" matches \"ETH/USDC-perp\" but not \"WETH/USDC-perp\")."
    )]
    async fn get_order_book(
        &self,
        Parameters(params): Parameters<FilterByVenueInstrument>,
    ) -> Result<String, String> {
        let state = self.state.read();
        let entries: Vec<serde_json::Value> = state
            .book
            .iter()
            .filter(|(key, _)| {
                params
                    .venue
                    .as_ref()
                    .is_none_or(|v| key.venue.as_str().eq_ignore_ascii_case(v))
                    && params
                        .instrument
                        .as_ref()
                        .is_none_or(|i| instrument_token_match(key.instrument.as_str(), i))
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

        Ok(json_text(serde_json::json!(entries)))
    }

    #[tool(description = "Get all open orders (one entry per account+instrument).")]
    async fn get_open_orders(&self) -> Result<String, String> {
        let state = self.state.read();
        let entries: serde_json::Map<String, serde_json::Value> = state
            .open_orders
            .iter()
            .map(|(k, orders)| {
                let orders_json = serde_json::to_value(orders).unwrap_or_default();
                (k.to_string(), orders_json)
            })
            .collect();

        Ok(json_text(serde_json::Value::Object(entries)))
    }

    #[tool(description = "Get indicator values. Optionally filter by key prefix.")]
    async fn get_indicators(
        &self,
        Parameters(params): Parameters<FilterByPrefix>,
    ) -> Result<String, String> {
        let state = self.state.read();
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

        Ok(json_text(serde_json::Value::Object(filtered)))
    }

    #[tool(
        description = "Get the market spec (size/price decimals, increments, limits) for a single venue+instrument pair. Hash-lookup, cheaper than scanning via `get_market_specs`. Returns null if the market isn't known."
    )]
    async fn get_market_spec(
        &self,
        Parameters(params): Parameters<VenueInstrumentPair>,
    ) -> Result<String, String> {
        let key = rengine_types::VenueBookKey {
            venue: params.venue.as_str().into(),
            instrument: params.instrument.as_str().into(),
        };
        let state = self.state.read();
        let Some(spec) = state.market_specs.get(&key) else {
            return Ok(json_text(serde_json::Value::Null));
        };
        let mut val =
            serde_json::to_value(spec).map_err(|e| format!("serialization error: {e}"))?;
        if let serde_json::Value::Object(ref mut m) = val {
            m.insert(
                "key".to_string(),
                serde_json::Value::String(key.to_string()),
            );
        }
        Ok(json_text(val))
    }

    #[tool(
        description = "Get market specifications (size/price decimals, increments, limits). Optionally filter by venue (case-insensitive exact) and/or instrument (case-insensitive token match: \"eth\" matches \"ETH/USDC-perp\" but not \"WETH/USDC-perp\"). Prefer `get_market_spec` if you already know the exact venue+instrument — this tool scans the full map."
    )]
    async fn get_market_specs(
        &self,
        Parameters(params): Parameters<FilterByVenueInstrument>,
    ) -> Result<String, String> {
        let state = self.state.read();
        let entries: Vec<serde_json::Value> = state
            .market_specs
            .iter()
            .filter(|(key, _)| {
                params
                    .venue
                    .as_ref()
                    .is_none_or(|v| key.venue.as_str().eq_ignore_ascii_case(v))
                    && params
                        .instrument
                        .as_ref()
                        .is_none_or(|i| instrument_token_match(key.instrument.as_str(), i))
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

        Ok(json_text(serde_json::json!(entries)))
    }

    #[tool(
        description = "Poll the tail of the live-event stream (strategy/transformer execution logs). Equivalent of HTTP SSE /events/stream, but polling-based — agents call this repeatedly to get new frames. Returns events oldest-first from a bounded buffer."
    )]
    async fn get_recent_events(
        &self,
        Parameters(params): Parameters<RecentEventsParams>,
    ) -> Result<String, String> {
        let buf = self.recent_events.lock();
        let limit = params.limit.unwrap_or(buf.len()).min(buf.len());
        let start = buf.len() - limit;
        let events: Vec<_> = buf.iter().skip(start).cloned().collect();
        serde_json::to_value(events)
            .map(json_text)
            .map_err(|e| format!("serialization error: {e}"))
    }

    // =======================================================================
    // Order Tools
    // =======================================================================

    #[tool(
        description = "Place one or more orders on an exchange. The orders_json field is a JSON array string of order objects, each with: instrument (str), side (\"Ask\"/\"Bid\"), price (decimal str — required even for Market orders; pass \"0\" since Market ignores price), size (decimal str), time_in_force? (\"PostOnly\"/\"GoodUntilCancelled\"/\"ImmediateOrCancel\" — ignored by Market), order_type? (\"Limit\" default / \"Market\" / \"Pegged\"), client_order_id? (str)."
    )]
    async fn place_orders(
        &self,
        Parameters(params): Parameters<PlaceOrdersParams>,
    ) -> Result<String, String> {
        let mt = parse_market_type(&params.market_type)?;
        let account = Account {
            venue: Venue::from(params.venue.as_str()),
            market_type: mt,
            account_id: params.account_id.into(),
        };

        ensure_account_registered(&self.state.read().balances, &account)?;

        let orders: Vec<OrderInput> = serde_json::from_str(&params.orders_json)
            .map_err(|e| format!("invalid orders_json: {e}"))?;

        let order_pairs: Vec<(Instrument, OrderInfo)> = orders
            .into_iter()
            .map(|o| {
                let mut info = OrderInfo::new(o.side, o.price, o.size, o.time_in_force);
                info = info.with_order_type(o.order_type);
                if let Some(cid) = o.client_order_id {
                    info = info.with_client_order_id(cid.into());
                }
                (Instrument::from(o.instrument.as_str()), info)
            })
            .collect();

        let exec_type = match params.execution_type.as_deref() {
            Some("Managed") => ExecutionType::Managed,
            _ => ExecutionType::Unmanaged,
        };

        let action = OrderActions::BulkPost((account, order_pairs, exec_type));
        let request = ExecutionRequest::Orderbook(action);

        self.external_requests_tx
            .send(request)
            .map_err(|e| format!("failed to send order: {e}"))?;

        Ok(json_text(serde_json::json!({ "status": "submitted" })))
    }

    #[tool(
        description = "Cancel one or more orders. The cancellations_json field is a JSON array string of objects, each with: instrument (str), order_id (str), ref_type? (\"external\"/\"client\", default \"external\")."
    )]
    async fn cancel_orders(
        &self,
        Parameters(params): Parameters<CancelOrdersParams>,
    ) -> Result<String, String> {
        let mt = parse_market_type(&params.market_type)?;
        let account = Account {
            venue: Venue::from(params.venue.as_str()),
            market_type: mt,
            account_id: params.account_id.into(),
        };

        ensure_account_registered(&self.state.read().balances, &account)?;

        let cancels: Vec<CancelInput> = serde_json::from_str(&params.cancellations_json)
            .map_err(|e| format!("invalid cancellations_json: {e}"))?;

        let cancel_pairs: Vec<(Instrument, OrderReference)> = cancels
            .into_iter()
            .map(|c| {
                let reference = if c.ref_type == "client" {
                    OrderReference::ClientOrderId(c.order_id.into())
                } else {
                    OrderReference::ExternalOrderId(c.order_id.into())
                };
                (Instrument::from(c.instrument.as_str()), reference)
            })
            .collect();

        let action = OrderActions::BulkCancel((account, cancel_pairs, ExecutionType::Unmanaged));
        let request = ExecutionRequest::Orderbook(action);

        self.external_requests_tx
            .send(request)
            .map_err(|e| format!("failed to send cancel: {e}"))?;

        Ok(json_text(serde_json::json!({ "status": "submitted" })))
    }

    // =======================================================================
    // Strategy Management Tools
    // =======================================================================

    #[tool(
        description = "Add a pre-compiled WASM strategy to the engine. It will be enabled immediately. Use `deploy_strategy_source` if you want source-driven deploy that persists the Rust source alongside the binary."
    )]
    async fn add_strategy(
        &self,
        Parameters(params): Parameters<AddStrategyParams>,
    ) -> Result<String, String> {
        info!(
            id = %params.id,
            wasm_bytes = params.wasm_base64.len(),
            config_bytes = params.config_toml.len(),
            "mcp: add_strategy",
        );
        let wasm = decode_wasm(&params.wasm_base64)?;

        self.strategies_handler
            .add(params.id.into(), &wasm, true, None, params.config_toml)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    #[tool(description = "Enable or disable an existing strategy.")]
    async fn toggle_strategy(
        &self,
        Parameters(params): Parameters<ToggleStrategyParams>,
    ) -> Result<String, String> {
        self.strategies_handler
            .set_enabled(params.id.into(), params.enabled)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    #[tool(
        description = "Execute a one-off WASM strategy without persisting it. Returns execution result with emitted requests and logs."
    )]
    async fn execute_strategy(
        &self,
        Parameters(params): Parameters<ExecuteStrategyParams>,
    ) -> Result<String, String> {
        let wasm = decode_wasm(&params.wasm_base64)?;

        let res = self
            .strategies_handler
            .instantiate_and_execute(&wasm, &params.config_toml)
            .await
            .map_err(|e| e.to_string())?;

        let json = serde_json::to_value(res).map_err(|e| format!("serialization error: {e}"))?;
        Ok(json_text(json))
    }

    #[tool(
        description = "List every deployed strategy with its enabled flag and last-deployed source JSON (if any)."
    )]
    async fn list_strategies(&self) -> Result<String, String> {
        let items: Vec<StrategyInfo> = self.strategies_handler.list().await;
        serde_json::to_value(items)
            .map(json_text)
            .map_err(|e| format!("serialization error: {e}"))
    }

    #[tool(
        description = "List every deployed strategy by id + enabled flag, without the source payload. Prefer this over `list_strategies` when you only need the catalog — strategy sources can be large."
    )]
    async fn list_strategy_names(&self) -> Result<String, String> {
        let items: Vec<StrategyInfo> = self.strategies_handler.list().await;
        let lightweight: Vec<serde_json::Value> = items
            .into_iter()
            .map(|s| serde_json::json!({ "id": s.id, "enabled": s.enabled }))
            .collect();
        Ok(json_text(serde_json::json!(lightweight)))
    }

    #[tool(
        description = "Get the last-deployed source JSON for a single strategy by id. Returns `{ id, enabled, source }` where `source` is null if none was persisted. Errors if no strategy with that id is registered."
    )]
    async fn get_strategy_source(
        &self,
        Parameters(params): Parameters<IdOnlyParams>,
    ) -> Result<String, String> {
        let items: Vec<StrategyInfo> = self.strategies_handler.list().await;
        let found = items
            .into_iter()
            .find(|s| s.id.as_str() == params.id.as_str())
            .ok_or_else(|| format!("strategy not found: {}", params.id))?;
        Ok(json_text(serde_json::json!({
            "id": found.id,
            "enabled": found.enabled,
            "source": decode_source(found.source),
        })))
    }

    // =======================================================================
    // Transformer Management Tools
    // =======================================================================

    #[tool(description = "Add a pre-compiled WASM transformer. It will be enabled immediately.")]
    async fn add_transformer(
        &self,
        Parameters(params): Parameters<AddTransformerParams>,
    ) -> Result<String, String> {
        info!(
            id = %params.id,
            wasm_bytes = params.wasm_base64.len(),
            config_bytes = params.config_toml.len(),
            "mcp: add_transformer",
        );
        let wasm = decode_wasm(&params.wasm_base64)?;

        self.transformers_handler
            .add(params.id.into(), &wasm, true, None, params.config_toml)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    #[tool(description = "Enable or disable an existing transformer.")]
    async fn toggle_transformer(
        &self,
        Parameters(params): Parameters<ToggleTransformerParams>,
    ) -> Result<String, String> {
        self.transformers_handler
            .set_enabled(params.id.into(), params.enabled)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    #[tool(
        description = "Execute a one-off WASM transformer without persisting it. Returns execution result with emitted requests and logs."
    )]
    async fn execute_transformer(
        &self,
        Parameters(params): Parameters<ExecuteTransformerParams>,
    ) -> Result<String, String> {
        let wasm = decode_wasm(&params.wasm_base64)?;

        let res = self
            .transformers_handler
            .instantiate_and_execute(&wasm, &params.config_toml)
            .await
            .map_err(|e| e.to_string())?;

        let json = serde_json::to_value(res).map_err(|e| format!("serialization error: {e}"))?;
        Ok(json_text(json))
    }

    #[tool(
        description = "List every deployed transformer with its enabled flag, last-deployed source JSON, and current TOML config."
    )]
    async fn list_transformers(&self) -> Result<String, String> {
        let items: Vec<TransformerInfo> = self.transformers_handler.list().await;
        serde_json::to_value(items)
            .map(json_text)
            .map_err(|e| format!("serialization error: {e}"))
    }

    #[tool(
        description = "List every deployed transformer by id, with enabled flag + TOML config, but without the source payload. Prefer this over `list_transformers` when you only need the catalog."
    )]
    async fn list_transformer_names(&self) -> Result<String, String> {
        let items: Vec<TransformerInfo> = self.transformers_handler.list().await;
        let lightweight: Vec<serde_json::Value> = items
            .into_iter()
            .map(|t| {
                serde_json::json!({
                    "id": t.id,
                    "enabled": t.enabled,
                    "config_toml": t.config_toml,
                })
            })
            .collect();
        Ok(json_text(serde_json::json!(lightweight)))
    }

    #[tool(
        description = "Get the last-deployed source JSON for a single transformer by id. Returns `{ id, enabled, config_toml, source }` where `source` is null if none was persisted. Errors if no transformer with that id is registered."
    )]
    async fn get_transformer_source(
        &self,
        Parameters(params): Parameters<IdOnlyParams>,
    ) -> Result<String, String> {
        let items: Vec<TransformerInfo> = self.transformers_handler.list().await;
        let found = items
            .into_iter()
            .find(|t| t.id.as_str() == params.id.as_str())
            .ok_or_else(|| format!("transformer not found: {}", params.id))?;
        Ok(json_text(serde_json::json!({
            "id": found.id,
            "enabled": found.enabled,
            "config_toml": found.config_toml,
            "source": decode_source(found.source),
        })))
    }

    #[tool(
        description = "Hot-swap the TOML config of a running transformer. Re-runs init on the existing wasm instance so trigger keys / interval / cooldown are picked up immediately. Transformer state is reset."
    )]
    async fn update_transformer_config(
        &self,
        Parameters(params): Parameters<UpdateTransformerConfigParams>,
    ) -> Result<String, String> {
        self.transformers_handler
            .update_config(params.id.into(), params.config_toml)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    // =======================================================================
    // EVM Reader Management Tools
    // =======================================================================

    #[tool(description = "Add an EVM multicall reader to a venue.")]
    async fn add_multicall_reader(
        &self,
        Parameters(params): Parameters<EvmWasmParams>,
    ) -> Result<String, String> {
        info!(
            venue = %params.venue,
            id = %params.id,
            wasm_bytes = params.wasm_base64.len(),
            "mcp: add_multicall_reader",
        );
        let venue_key: Venue = params.venue.as_str().into();
        let wasm = decode_wasm(&params.wasm_base64)?;

        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        reader
            .add_multicall_reader(params.id.into(), wasm, None, params.config_toml)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    #[tool(description = "Remove an EVM multicall reader from a venue.")]
    async fn remove_multicall_reader(
        &self,
        Parameters(params): Parameters<EvmIdParams>,
    ) -> Result<String, String> {
        let venue_key: Venue = params.venue.as_str().into();

        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        reader
            .remove_multicall_reader(params.id.into())
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    #[tool(description = "Add an EVM log processor to a venue.")]
    async fn add_log_processor(
        &self,
        Parameters(params): Parameters<EvmWasmParams>,
    ) -> Result<String, String> {
        info!(
            venue = %params.venue,
            id = %params.id,
            wasm_bytes = params.wasm_base64.len(),
            "mcp: add_log_processor",
        );
        let venue_key: Venue = params.venue.as_str().into();
        let wasm = decode_wasm(&params.wasm_base64)?;

        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        reader
            .add_log_reader(params.id.clone(), wasm, None)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    #[tool(description = "Remove an EVM log processor from a venue.")]
    async fn remove_log_processor(
        &self,
        Parameters(params): Parameters<EvmIdParams>,
    ) -> Result<String, String> {
        let venue_key: Venue = params.venue.as_str().into();

        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        reader
            .remove_log_reader(params.id.clone())
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    #[tool(description = "List every venue that currently has an EVM reader handler registered.")]
    async fn list_evm_venues(&self) -> Result<String, String> {
        let venues: Vec<String> = self
            .evm_readers
            .venues()
            .await
            .iter()
            .map(ToString::to_string)
            .collect();
        Ok(json_text(serde_json::json!({ "venues": venues })))
    }

    #[tool(
        description = "List deployed multicall readers for an EVM venue (id, last-deployed source, etc)."
    )]
    async fn list_multicalls(
        &self,
        Parameters(params): Parameters<VenueOnly>,
    ) -> Result<String, String> {
        let venue_key: Venue = params.venue.as_str().into();
        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        let items: Vec<MultiCallInfo> =
            reader.list_multicalls().await.map_err(|e| e.to_string())?;
        serde_json::to_value(items)
            .map(json_text)
            .map_err(|e| format!("serialization error: {e}"))
    }

    #[tool(
        description = "List deployed multicall readers for an EVM venue by id only (no source payload). Prefer this over `list_multicalls` when you only need the catalog."
    )]
    async fn list_multicall_names(
        &self,
        Parameters(params): Parameters<VenueOnly>,
    ) -> Result<String, String> {
        let venue_key: Venue = params.venue.as_str().into();
        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        let items: Vec<MultiCallInfo> =
            reader.list_multicalls().await.map_err(|e| e.to_string())?;
        let lightweight: Vec<serde_json::Value> = items
            .into_iter()
            .map(|m| serde_json::json!({ "venue": m.venue, "id": m.id }))
            .collect();
        Ok(json_text(serde_json::json!(lightweight)))
    }

    #[tool(
        description = "Get the last-deployed source JSON for a single multicall reader by venue + id. Returns `{ venue, id, source }` where `source` is null if none was persisted. Errors if no such reader is registered."
    )]
    async fn get_multicall_source(
        &self,
        Parameters(params): Parameters<EvmIdParams>,
    ) -> Result<String, String> {
        let venue_key: Venue = params.venue.as_str().into();
        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        let items: Vec<MultiCallInfo> =
            reader.list_multicalls().await.map_err(|e| e.to_string())?;
        let found = items
            .into_iter()
            .find(|m| m.id == params.id)
            .ok_or_else(|| format!("multicall not found: {}/{}", params.venue, params.id))?;
        Ok(json_text(serde_json::json!({
            "venue": found.venue,
            "id": found.id,
            "source": decode_source(found.source),
        })))
    }

    #[tool(
        description = "List deployed log processors for an EVM venue (id, last-deployed source, etc)."
    )]
    async fn list_evm_logs(
        &self,
        Parameters(params): Parameters<VenueOnly>,
    ) -> Result<String, String> {
        let venue_key: Venue = params.venue.as_str().into();
        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        let items: Vec<EvmLogInfo> = reader.list_evm_logs().await.map_err(|e| e.to_string())?;
        serde_json::to_value(items)
            .map(json_text)
            .map_err(|e| format!("serialization error: {e}"))
    }

    #[tool(
        description = "List deployed log processors for an EVM venue by id only (no source payload). Prefer this over `list_evm_logs` when you only need the catalog."
    )]
    async fn list_evm_log_names(
        &self,
        Parameters(params): Parameters<VenueOnly>,
    ) -> Result<String, String> {
        let venue_key: Venue = params.venue.as_str().into();
        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        let items: Vec<EvmLogInfo> = reader.list_evm_logs().await.map_err(|e| e.to_string())?;
        let lightweight: Vec<serde_json::Value> = items
            .into_iter()
            .map(|m| serde_json::json!({ "venue": m.venue, "id": m.id }))
            .collect();
        Ok(json_text(serde_json::json!(lightweight)))
    }

    #[tool(
        description = "Get the last-deployed source JSON for a single log processor by venue + id. Returns `{ venue, id, source }` where `source` is null if none was persisted. Errors if no such processor is registered."
    )]
    async fn get_evm_log_source(
        &self,
        Parameters(params): Parameters<EvmIdParams>,
    ) -> Result<String, String> {
        let venue_key: Venue = params.venue.as_str().into();
        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        let items: Vec<EvmLogInfo> = reader.list_evm_logs().await.map_err(|e| e.to_string())?;
        let found = items
            .into_iter()
            .find(|m| m.id == params.id)
            .ok_or_else(|| format!("evm log not found: {}/{}", params.venue, params.id))?;
        Ok(json_text(serde_json::json!({
            "venue": found.venue,
            "id": found.id,
            "source": decode_source(found.source),
        })))
    }

    // =======================================================================
    // WASM Builder Tools
    // =======================================================================

    #[tool(
        description = "Compile a WASM component from Rust source code. Returns base64-encoded WASM binary on success, or build logs on failure. Supported component types: strategy, transformer, multicall, evm_logs. Allowed dependencies: borsh, rust_decimal, rust_decimal_macros, serde, serde_json, anyhow, smol_str, alloy."
    )]
    async fn build_component(
        &self,
        Parameters(params): Parameters<BuildComponentParams>,
    ) -> Result<String, String> {
        let url = self
            .wasm_builder_url
            .as_ref()
            .ok_or("wasm_builder_url is not configured")?;

        let resp = self
            .http_client
            .post(format!("{url}/build"))
            .json(&serde_json::json!({
                "component_type": params.component_type,
                "name": params.name,
                "files": params.files,
                "dependencies": params.dependencies,
            }))
            .send()
            .await
            .map_err(|e| format!("request to wasm-builder failed: {e}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("failed to parse wasm-builder response: {e}"))?;

        Ok(json_text(body))
    }

    #[tool(
        description = "Check (type-check) a WASM component without full compilation. Returns structured diagnostics with file, line, column, severity, and error codes. Useful for fast feedback on code correctness."
    )]
    async fn check_component(
        &self,
        Parameters(params): Parameters<CheckComponentParams>,
    ) -> Result<String, String> {
        let url = self
            .wasm_builder_url
            .as_ref()
            .ok_or("wasm_builder_url is not configured")?;

        let resp = self
            .http_client
            .post(format!("{url}/check"))
            .json(&serde_json::json!({
                "component_type": params.component_type,
                "name": params.name,
                "files": params.files,
                "dependencies": params.dependencies,
            }))
            .send()
            .await
            .map_err(|e| format!("request to wasm-builder failed: {e}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("failed to parse wasm-builder response: {e}"))?;

        Ok(json_text(body))
    }

    #[tool(
        description = "Build a component from source and execute it once without persisting. Returns emitted requests + logs on success, build_log on compile failure. Only supports `strategy` and `transformer` component types."
    )]
    async fn test_component(
        &self,
        Parameters(params): Parameters<TestComponentParams>,
    ) -> Result<String, String> {
        let src = SourcePayload {
            files: params.files,
            dependencies: params.dependencies,
        };
        let wasm = match build_and_decode(self, &params.component_type, &params.name, &src).await {
            Ok((wasm, _, _)) => wasm,
            Err(log) => {
                return Ok(json_text(
                    serde_json::json!({ "success": false, "build_log": log }),
                ))
            }
        };

        let result = match params.component_type.as_str() {
            "strategy" => {
                self.strategies_handler
                    .instantiate_and_execute(&wasm, &params.config_toml)
                    .await
            }
            "transformer" => {
                self.transformers_handler
                    .instantiate_and_execute(&wasm, &params.config_toml)
                    .await
            }
            other => {
                return Err(format!("test not supported for component_type {other}"));
            }
        };

        match result {
            Ok(r) => Ok(json_text(serde_json::json!({
                "success": true,
                "result": r,
            }))),
            Err(e) => Ok(json_text(serde_json::json!({
                "success": false,
                "error": e.to_string(),
            }))),
        }
    }

    // =======================================================================
    // Source-driven deploy (build-then-persist) tools
    // =======================================================================

    #[tool(
        description = "Build a strategy from Rust source and deploy it. Persists both the compiled wasm AND the source JSON (so the UI editor can reopen it). Returns build_log on failure."
    )]
    async fn deploy_strategy_source(
        &self,
        Parameters(params): Parameters<DeployStrategySourceParams>,
    ) -> Result<String, String> {
        info!(
            id = %params.id,
            files = params.files.len(),
            deps = params.dependencies.len(),
            "mcp: deploy_strategy_source",
        );
        let src = SourcePayload {
            files: params.files,
            dependencies: params.dependencies,
        };
        let (wasm, source, build_log) =
            match build_and_decode(self, "strategy", &params.id, &src).await {
                Ok(v) => v,
                Err(log) => {
                    return Ok(json_text(
                        serde_json::json!({ "success": false, "build_log": log }),
                    ))
                }
            };

        self.strategies_handler
            .add(params.id.into(), &wasm, true, Some(source), String::new())
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(
            serde_json::json!({ "success": true, "build_log": build_log }),
        ))
    }

    #[tool(
        description = "Build a transformer from Rust source and deploy it. Persists both the compiled wasm AND the source JSON (so the UI editor can reopen it). Returns build_log on failure."
    )]
    async fn deploy_transformer_source(
        &self,
        Parameters(params): Parameters<DeployTransformerSourceParams>,
    ) -> Result<String, String> {
        info!(
            id = %params.id,
            files = params.files.len(),
            deps = params.dependencies.len(),
            "mcp: deploy_transformer_source",
        );
        let src = SourcePayload {
            files: params.files,
            dependencies: params.dependencies,
        };
        let (wasm, source, build_log) =
            match build_and_decode(self, "transformer", &params.id, &src).await {
                Ok(v) => v,
                Err(log) => {
                    return Ok(json_text(
                        serde_json::json!({ "success": false, "build_log": log }),
                    ))
                }
            };

        self.transformers_handler
            .add(params.id.into(), &wasm, true, Some(source), String::new())
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(
            serde_json::json!({ "success": true, "build_log": build_log }),
        ))
    }

    #[tool(
        description = "Build a multicall reader from Rust source and deploy it to an EVM venue. Persists both the compiled wasm and the source JSON. Returns build_log on failure."
    )]
    async fn deploy_multicall_source(
        &self,
        Parameters(params): Parameters<DeployEvmComponentSourceParams>,
    ) -> Result<String, String> {
        info!(
            venue = %params.venue,
            id = %params.id,
            files = params.files.len(),
            deps = params.dependencies.len(),
            "mcp: deploy_multicall_source",
        );
        let venue_key: Venue = params.venue.as_str().into();
        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        let src = SourcePayload {
            files: params.files,
            dependencies: params.dependencies,
        };
        let (wasm, source, build_log) =
            match build_and_decode(self, "multicall", &params.id, &src).await {
                Ok(v) => v,
                Err(log) => {
                    return Ok(json_text(
                        serde_json::json!({ "success": false, "build_log": log }),
                    ))
                }
            };

        reader
            .add_multicall_reader(params.id.into(), wasm, Some(source), params.config_toml)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(
            serde_json::json!({ "success": true, "build_log": build_log }),
        ))
    }

    #[tool(
        description = "Build a log processor from Rust source and deploy it to an EVM venue. Persists both the compiled wasm and the source JSON. Returns build_log on failure."
    )]
    async fn deploy_evm_logs_source(
        &self,
        Parameters(params): Parameters<DeployEvmComponentSourceParams>,
    ) -> Result<String, String> {
        info!(
            venue = %params.venue,
            id = %params.id,
            files = params.files.len(),
            deps = params.dependencies.len(),
            "mcp: deploy_evm_logs_source",
        );
        let venue_key: Venue = params.venue.as_str().into();
        let reader = self
            .evm_readers
            .get(&venue_key)
            .await
            .ok_or_else(|| format!("evm reader not found for venue: {}", params.venue))?;

        let src = SourcePayload {
            files: params.files,
            dependencies: params.dependencies,
        };
        let (wasm, source, build_log) =
            match build_and_decode(self, "evm_logs", &params.id, &src).await {
                Ok(v) => v,
                Err(log) => {
                    return Ok(json_text(
                        serde_json::json!({ "success": false, "build_log": log }),
                    ))
                }
            };

        reader
            .add_log_reader(params.id, wasm, Some(source))
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(
            serde_json::json!({ "success": true, "build_log": build_log }),
        ))
    }

    // =======================================================================
    // Venue / Market Selection Tools
    // =======================================================================

    #[tool(
        description = "List configured venues and their reader kind (hyperliquid, binance_spot, binance_perp)."
    )]
    async fn list_venues(&self) -> Result<String, String> {
        let entries: Vec<serde_json::Value> = self
            .venue_configurator
            .venues()
            .into_iter()
            .map(|(venue, kind)| {
                serde_json::json!({
                    "venue": venue.to_string(),
                    "kind": serde_json::to_value(kind).unwrap_or(serde_json::Value::Null),
                })
            })
            .collect();
        Ok(json_text(serde_json::json!(entries)))
    }

    #[tool(
        description = "List every instrument known for a venue (i.e. every market the venue exposes, not just the currently enabled subset). Prediction-market entries also include `question` and `outcome_label` pulled from cached metadata so agents don't have to call `list_market_metadata` to match by prose."
    )]
    async fn list_venue_instruments(
        &self,
        Parameters(params): Parameters<VenueOnly>,
    ) -> Result<String, String> {
        let venue: Venue = params.venue.as_str().into();

        // Best-effort metadata join so prediction-market rows carry the
        // human-readable question/outcome_label. CEX venues won't have these
        // keys in extra_json and the fields simply come back null.
        let meta_by_native: HashMap<Instrument, serde_json::Value> = self
            .venue_configurator
            .market_metadata(venue.clone())
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| {
                let v = serde_json::from_str::<serde_json::Value>(&row.extra_json).ok()?;
                Some((row.instrument, v))
            })
            .collect();

        let entries: Vec<serde_json::Value> = self
            .venue_configurator
            .instruments(&venue)
            .into_iter()
            .map(|(native, details)| {
                let extra = meta_by_native.get(&native);
                let question = extra
                    .and_then(|v| v.get("question"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                let outcome_label = extra
                    .and_then(|v| v.get("outcome_label"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                serde_json::json!({
                    "instrument": details.key().to_string(),
                    "base": details.base.to_string(),
                    "quote": details.quote.to_string(),
                    "market_type": details.market_type.to_string(),
                    "question": question,
                    "outcome_label": outcome_label,
                })
            })
            .collect();
        Ok(json_text(serde_json::json!(entries)))
    }

    #[tool(
        description = "Return the persisted enabled-market list for a venue (the subset the engine is actively subscribed to)."
    )]
    async fn get_enabled_markets(
        &self,
        Parameters(params): Parameters<VenueOnly>,
    ) -> Result<String, String> {
        let venue: Venue = params.venue.as_str().into();
        let rows = self
            .venue_configurator
            .enabled_markets(venue.clone())
            .await
            .map_err(|e| e.to_string())?;
        let out: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|r| {
                let instrument = self
                    .venue_configurator
                    .to_canonical(&venue, &r.instrument)
                    .unwrap_or(r.instrument);
                serde_json::json!({
                    "instrument": instrument.to_string(),
                    "market_type": r.market_type.to_string(),
                })
            })
            .collect();
        Ok(json_text(serde_json::json!(out)))
    }

    #[tool(
        description = "Replace the enabled-market set for a venue. markets_json is a JSON array of objects with fields `instrument` and `market_type` (`spot`|`perp`). The engine persists to DuckDB and restarts just the venue's public reader."
    )]
    async fn set_enabled_markets(
        &self,
        Parameters(params): Parameters<SetEnabledMarketsParamsMcp>,
    ) -> Result<String, String> {
        let venue: Venue = params.venue.as_str().into();
        let raw: Vec<MarketInputMcp> = serde_json::from_str(&params.markets_json)
            .map_err(|e| format!("invalid markets_json: {e}"))?;

        let mut markets = Vec::with_capacity(raw.len());
        for input in raw {
            let market_type = parse_market_type(&input.market_type)?;
            let canonical: Instrument = input.instrument.into();
            let native = self
                .venue_configurator
                .to_native(&venue, &canonical)
                .unwrap_or(canonical);
            markets.push(MarketSelectionDb {
                venue: venue.clone(),
                instrument: native,
                market_type,
            });
        }

        self.venue_configurator
            .set_enabled_markets(venue, markets)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_text(serde_json::json!({ "status": "ok" })))
    }

    #[tool(
        description = "List extended market metadata persisted for a venue (24h volume, liquidity, open interest, expiry, resolution source, venue-specific extras). Intended for agents deciding which markets to enable/disable."
    )]
    async fn list_market_metadata(
        &self,
        Parameters(params): Parameters<VenueOnly>,
    ) -> Result<String, String> {
        let venue: Venue = params.venue.as_str().into();
        let rows = self
            .venue_configurator
            .market_metadata(venue)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json_text(serde_json::json!(rows)))
    }

    #[tool(
        description = "Fetch extended market metadata for a single instrument on a venue. `instrument` may be canonical or venue-native; canonical is auto-translated."
    )]
    async fn get_market_metadata(
        &self,
        Parameters(params): Parameters<VenueInstrumentMcp>,
    ) -> Result<String, String> {
        let venue: Venue = params.venue.as_str().into();
        let inst: Instrument = params.instrument.into();
        let native = self
            .venue_configurator
            .to_native(&venue, &inst)
            .unwrap_or(inst);
        let row = self
            .venue_configurator
            .market_metadata_for(venue, native)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json_text(serde_json::json!(row)))
    }

    #[tool(
        description = "Discover Polymarket markets by condition_id and add them to the live engine in one call: extends the in-memory venue mapping (atomic, lock-free), persists their metadata, and appends them to the enabled-market selection so the public reader streams books for them immediately. Use this after `search_polymarket_markets` finds a market that isn't yet in `list_venue_instruments`. Restart-survives — at next engine boot the persisted metadata's condition_ids are pinned back into the polymarket reader config so the markets re-enter the mapping automatically."
    )]
    async fn discover_and_enable_polymarket_markets(
        &self,
        Parameters(params): Parameters<DiscoverAndEnableParams>,
    ) -> Result<String, String> {
        if params.condition_ids.is_empty() {
            return Err("condition_ids must not be empty".to_string());
        }
        let client = GammaClient::new(POLYMARKET_DEFAULT_GAMMA_BASE_URL.to_string());
        let outcomes = client
            .fetch_by_condition_ids(&params.condition_ids)
            .await
            .map_err(|e| format!("gamma: {e}"))?;
        if outcomes.is_empty() {
            return Err("no markets returned for those condition_ids".to_string());
        }
        let venue: Venue = "polymarket".into();
        let (fragment, metadata) =
            prediction_markets::mapping_and_metadata_from_outcomes(venue.clone(), &outcomes);
        let added = outcomes.len();
        let markets_to_enable: Vec<MarketSelectionDb> = outcomes
            .iter()
            .map(|o| MarketSelectionDb {
                venue: venue.clone(),
                instrument: o.instrument.clone(),
                market_type: MarketType::Prediction,
            })
            .collect();
        self.venue_configurator
            .extend_and_enable(venue, fragment, metadata, markets_to_enable)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json_text(
            serde_json::json!({ "status": "ok", "added": added }),
        ))
    }

    #[tool(
        description = "Search Polymarket's full Gamma catalogue by free-text question / event title (English). Use this when the market you want isn't in `list_venue_instruments` because the engine's startup mapping is capped at `max_markets`. Returns matching outcomes (one entry per token id) with question, outcome label, expiry, 24h volume. Read-only; pair with `discover_and_enable_polymarket_markets` to actually trade them."
    )]
    async fn search_polymarket_markets(
        &self,
        Parameters(params): Parameters<PolymarketSearchParams>,
    ) -> Result<String, String> {
        let client = GammaClient::new(POLYMARKET_DEFAULT_GAMMA_BASE_URL.to_string());
        let limit = params.limit.unwrap_or(25);
        let outcomes = client
            .search_outcomes(&params.q, limit)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json_text(serde_json::json!(outcomes)))
    }

    #[tool(
        description = "Force an immediate metadata refresh for a venue (skips the scheduled poll). Returns how many rows were persisted."
    )]
    async fn refresh_market_metadata(
        &self,
        Parameters(params): Parameters<VenueOnly>,
    ) -> Result<String, String> {
        let venue: Venue = params.venue.as_str().into();
        let n = self
            .venue_configurator
            .refresh_market_metadata(venue)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json_text(serde_json::json!({ "refreshed": n })))
    }

    // =======================================================================
    // Trades / exposures / initial-balance overrides (mirrors HTTP API)
    // =======================================================================

    #[tool(
        description = "List historical trades for an account, newest first. `account` must be in `venue|market_type|account_id` form. Equivalent of HTTP GET /trades."
    )]
    async fn list_trades(
        &self,
        Parameters(params): Parameters<AccountOnlyParams>,
    ) -> Result<String, String> {
        let account = parse_account_arg(&params.account)?;
        let trades = self
            .trades_repo
            .list_trades(account)
            .await
            .map_err(|e| e.to_string())?;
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
        Ok(json_text(serde_json::json!(payload)))
    }

    #[tool(
        description = "Aggregated trade-derived exposures per (base, quote) for an account. Same data the engine subtracts manual deposits from at startup. Equivalent of HTTP GET /exposures."
    )]
    async fn list_exposures(
        &self,
        Parameters(params): Parameters<AccountOnlyParams>,
    ) -> Result<String, String> {
        let account = parse_account_arg(&params.account)?;
        let rows = self
            .trades_repo
            .load_exposures(account)
            .await
            .map_err(|e| e.to_string())?;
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
        Ok(json_text(serde_json::json!(payload)))
    }

    #[tool(
        description = "List initial-balance overrides for an account — manual deposits/withdrawals that should NOT count as trade-driven exposure. Equivalent of HTTP GET /exposures/overrides."
    )]
    async fn list_exposure_overrides(
        &self,
        Parameters(params): Parameters<AccountOnlyParams>,
    ) -> Result<String, String> {
        let account = parse_account_arg(&params.account)?;
        let rows = self
            .trades_repo
            .load_initial_cex_balances(account)
            .await
            .map_err(|e| e.to_string())?;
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
        Ok(json_text(serde_json::json!(payload)))
    }

    #[tool(
        description = "Upsert an initial-balance override (manual deposit/withdrawal) that the engine subtracts from trade-derived exposure at startup. Amount is a decimal string. Takes effect on next engine boot. Equivalent of HTTP POST /exposures/overrides."
    )]
    async fn upsert_exposure_override(
        &self,
        Parameters(params): Parameters<ExposureOverrideUpsertParams>,
    ) -> Result<String, String> {
        let account = parse_account_arg(&params.account)?;
        let amount: Decimal = params
            .amount
            .parse()
            .map_err(|e| format!("invalid amount `{}`: {e}", params.amount))?;
        let symbol_str = params.symbol.trim();
        if symbol_str.is_empty() {
            return Err("symbol cannot be empty".to_string());
        }
        let symbol: Symbol = symbol_str.into();
        self.trades_repo
            .upsert_initial_cex_balance(account, symbol, amount)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json_text(serde_json::json!({
            "status": "ok",
            "note": "override takes effect on next engine restart",
        })))
    }

    #[tool(
        description = "Delete an initial-balance override for an account+symbol. Takes effect on next engine boot. Equivalent of HTTP DELETE /exposures/overrides."
    )]
    async fn delete_exposure_override(
        &self,
        Parameters(params): Parameters<ExposureOverrideDeleteParams>,
    ) -> Result<String, String> {
        let account = parse_account_arg(&params.account)?;
        let symbol_str = params.symbol.trim();
        if symbol_str.is_empty() {
            return Err("symbol cannot be empty".to_string());
        }
        let symbol: Symbol = symbol_str.into();
        let deleted = self
            .trades_repo
            .delete_initial_cex_balance(account, symbol)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json_text(serde_json::json!({
            "status": "ok",
            "deleted": deleted,
        })))
    }
}
