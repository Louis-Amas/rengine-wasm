//! Deribit WebSocket layer (JSON-RPC v2 over `wss`).
//!
//! Two independent streamers run alongside the REST readers (which stay as a
//! reconnect-resync + slow backstop): [`public`] subscribes to `ticker.*`
//! for live top-of-book + funding; [`private`] authenticates and subscribes
//! to `user.changes.*` / `user.portfolio.*` for fills, orders, positions and
//! balances.

pub mod private;
pub mod public;

use crate::{
    de,
    types::{DeribitOpenOrder, DeribitPosition, DeribitUserTrade},
};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::env;

pub const DERIBIT_DEFAULT_WS: &str = "wss://www.deribit.com/ws/api/v2";

pub(crate) fn ws_base() -> String {
    env::var("DERIBIT_WS_URL").unwrap_or_else(|_| DERIBIT_DEFAULT_WS.to_string())
}

/// Generic envelope every inbound WS frame deserializes into. Subscription
/// pushes carry `method = "subscription"` + `params.{channel,data}`; replies
/// to our requests carry `id` + `result`.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitWsEnvelope {
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub params: Option<DeribitWsParams>,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeribitWsParams {
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub data: Option<serde_json::Value>,
}

/// `ticker.{instrument}.{interval}` push payload.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitTicker {
    pub instrument_name: String,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub best_bid_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub best_bid_amount: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub best_ask_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub best_ask_amount: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub current_funding: Option<Decimal>,
    /// Mark implied volatility, in percent (options only).
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub mark_iv: Option<Decimal>,
    /// Forward / underlying price for the option's expiry (options only).
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub underlying_price: Option<Decimal>,
}

/// `user.changes.{kind}.{currency}.{interval}` push payload.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitChanges {
    #[serde(default)]
    pub trades: Vec<DeribitUserTrade>,
    #[serde(default)]
    pub positions: Vec<DeribitPosition>,
    #[serde(default)]
    pub orders: Vec<DeribitOpenOrder>,
}

/// `user.portfolio.{currency}` push payload.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitPortfolio {
    pub currency: String,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub available_funds: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub balance: Option<Decimal>,
}

/// A `public/subscribe` or `private/subscribe` request for the given channels.
pub(crate) fn subscribe_msg(id: i64, is_public: bool, channels: &[String]) -> String {
    let method = if is_public {
        "public/subscribe"
    } else {
        "private/subscribe"
    };
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": { "channels": channels },
    })
    .to_string()
}

/// A `public/auth` (`client_credentials` grant) request.
pub(crate) fn auth_msg(id: i64, client_id: &str, client_secret: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "public/auth",
        "params": {
            "grant_type": "client_credentials",
            "client_id": client_id,
            "client_secret": client_secret,
        },
    })
    .to_string()
}

/// A `public/test` no-op used to keep an otherwise-idle socket alive.
pub(crate) fn test_msg(id: i64) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "public/test",
        "params": {},
    })
    .to_string()
}
