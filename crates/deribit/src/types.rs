//! Deribit JSON-RPC v2 wire types — only the fields rengine consumes.

use crate::de;
use rust_decimal::Decimal;
use serde::Deserialize;

/// Envelope every JSON-RPC response shares.
#[derive(Debug, Deserialize)]
pub(crate) struct JsonRpcResponse<T> {
    pub result: Option<T>,
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct JsonRpcError {
    pub code: i64,
    pub message: String,
}

/// `public/auth` result.
#[derive(Debug, Deserialize)]
pub(crate) struct AuthResult {
    pub access_token: String,
    /// Token lifetime in seconds.
    pub expires_in: i64,
}

/// One entry of `public/get_instruments`.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitInstrument {
    pub instrument_name: String,
    /// `future`, `option`, `spot`, `future_combo`, `option_combo`.
    pub kind: String,
    pub base_currency: String,
    pub quote_currency: String,
    /// `"call"` / `"put"` — present only for options.
    #[serde(default)]
    pub option_type: Option<String>,
    /// Option strike — present only for options.
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub strike: Option<Decimal>,
    /// Expiry in epoch milliseconds. Perpetuals report a sentinel far future.
    #[serde(default)]
    pub expiration_timestamp: Option<i64>,
    /// `"perpetual"` for perps; absent / dated otherwise.
    #[serde(default)]
    pub settlement_period: Option<String>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub tick_size: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub min_trade_amount: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub contract_size: Option<Decimal>,
    #[serde(default)]
    pub is_active: bool,
}

impl DeribitInstrument {
    pub fn is_perpetual(&self) -> bool {
        self.kind == "future" && self.settlement_period.as_deref() == Some("perpetual")
    }

    pub fn is_option(&self) -> bool {
        self.kind == "option"
    }
}

/// `public/get_order_book` — we only read the best bid/ask.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitOrderBook {
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub best_bid_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub best_bid_amount: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub best_ask_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub best_ask_amount: Option<Decimal>,
}

/// One entry of `public/get_book_summary_by_currency`.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitBookSummary {
    pub instrument_name: String,
    /// 24h volume in base/contract units.
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub volume: Option<Decimal>,
    /// 24h volume in USD (reported for options).
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub volume_usd: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub open_interest: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub mark_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub mid_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub underlying_price: Option<Decimal>,
    /// Current funding (perpetuals only).
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub current_funding: Option<Decimal>,
    /// 8h funding (perpetuals only).
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub funding_8h: Option<Decimal>,
}

/// `private/get_account_summary` (per currency).
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitAccountSummary {
    pub currency: String,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub available_funds: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub balance: Option<Decimal>,
}

/// One open order from `private/get_open_orders_by_currency`.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitOpenOrder {
    pub order_id: String,
    pub instrument_name: String,
    /// `"buy"` / `"sell"`.
    pub direction: String,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub price: Option<Decimal>,
    #[serde(deserialize_with = "de::decimal")]
    pub amount: Decimal,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub filled_amount: Option<Decimal>,
    #[serde(default)]
    pub time_in_force: Option<String>,
    #[serde(default)]
    pub post_only: bool,
    #[serde(default)]
    pub label: Option<String>,
    /// `"open"`, `"filled"`, `"cancelled"`, `"rejected"`, `"untriggered"`.
    /// Absent from REST `get_open_orders` (always open); present on the
    /// `user.orders` / `user.changes` WS stream.
    #[serde(default)]
    pub order_state: Option<String>,
}

/// One position from `private/get_positions`.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitPosition {
    pub instrument_name: String,
    /// Signed position size (positive long, negative short).
    #[serde(deserialize_with = "de::decimal")]
    pub size: Decimal,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub average_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub mark_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub estimated_liquidation_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub leverage: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub floating_profit_loss: Option<Decimal>,
}

/// `private/get_user_trades_by_currency` result.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitUserTrades {
    #[serde(default)]
    pub trades: Vec<DeribitUserTrade>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeribitUserTrade {
    pub trade_id: String,
    pub order_id: String,
    pub instrument_name: String,
    pub direction: String,
    #[serde(deserialize_with = "de::decimal")]
    pub price: Decimal,
    #[serde(deserialize_with = "de::decimal")]
    pub amount: Decimal,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub fee: Option<Decimal>,
    #[serde(default)]
    pub fee_currency: Option<String>,
    /// Per-instrument sequence number — a stable integer trade id.
    #[serde(default)]
    pub trade_seq: Option<i64>,
    /// Trade time in epoch milliseconds.
    pub timestamp: i64,
}

/// `private/buy` | `private/sell` | `private/edit` result.
#[derive(Debug, Clone, Deserialize)]
pub struct DeribitTradeResponse {
    pub order: DeribitOrderResult,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeribitOrderResult {
    pub order_id: String,
    /// `"open"`, `"filled"`, `"rejected"`, `"cancelled"`, …
    #[serde(default)]
    pub order_state: Option<String>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub filled_amount: Option<Decimal>,
    #[serde(default, deserialize_with = "de::option::deserialize")]
    pub average_price: Option<Decimal>,
}
