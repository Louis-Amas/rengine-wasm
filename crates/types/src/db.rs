use crate::{
    Account, AccountId, IndicatorKey, Instrument, MarketType, OrderId, SharedStr, StorageKey,
    StrategyExecutionResult, StrategyId, Symbol, Timestamp, Trade, TradeId,
    TransformerExecutionResult, TransformerId, Venue,
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub mod decimal_as_i128 {
    use anyhow::Result;
    use rust_decimal::Decimal;
    use serde::{self, ser::Error as SerdeError, Deserialize, Deserializer, Serializer};

    /// Convert a Decimal to an i128 scaled by 1e18.
    ///
    /// Example:
    ///   1.234567891011121314 → 1234567891011121314
    ///   -2.5 → -2500000000000000000
    pub const fn decimal_to_i128_scaled(dec: &Decimal) -> Result<i128> {
        // Get the internal integer representation and scale
        let scale = dec.scale();
        let mut mantissa = dec.mantissa();

        // Scale difference (Decimal stores up to 28 places)
        if scale > 18 {
            // too precise — rounding down to 18 decimals
            let diff = scale - 18;
            mantissa /= 10i128.pow(diff);
        } else if scale < 18 {
            // need to scale up
            let diff = 18 - scale;
            mantissa *= 10i128.pow(diff);
        }

        Ok(mantissa)
    }

    /// Convert back from i128 → Decimal with 18-decimals scale.
    pub fn i128_to_decimal_scaled(val: i128) -> Decimal {
        Decimal::from_i128_with_scale(val, 18)
    }

    pub fn serialize<S>(d: &Decimal, s: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let scaled = decimal_to_i128_scaled(d).map_err(|e| SerdeError::custom(e.to_string()))?;
        s.serialize_i128(scaled)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
    where
        D: Deserializer<'de>,
    {
        let val = i128::deserialize(deserializer)?;
        Ok(i128_to_decimal_scaled(val))
    }
}

/// JSON-encoded source payload `{"files": {...}, "dependencies": [...]}` that
/// originated a compiled WASM component. Persisted alongside the `.cwasm` so
/// the UI can reopen, edit, and rebuild a component without re-uploading.
pub type ComponentSource = Option<String>;

#[derive(Clone, Debug)]
pub struct StrategyDb {
    pub strategy_name: String,
    pub wasm: Vec<u8>,
    pub enabled: bool,
    pub source: ComponentSource,
    /// TOML blob interpreted by the strategy at init time. Empty string =
    /// the plugin's `Config::default()`.
    pub config_toml: String,
}

#[derive(Clone, Debug)]
pub struct TransformerDb {
    pub transformer_name: String,
    pub wasm: Vec<u8>,
    pub enabled: bool,
    pub source: ComponentSource,
    /// TOML blob interpreted by the transformer at init time. Empty string =
    /// the plugin's `Config::default()`.
    pub config_toml: String,
}

#[derive(Clone, Debug)]
pub struct MultiCallDb {
    pub name: String,
    pub venue: String,
    pub wasm: Vec<u8>,
    pub source: ComponentSource,
    /// TOML blob interpreted by the multicall at init time. Empty string =
    /// the plugin's `Config::default()`.
    pub config_toml: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketSelectionDb {
    pub venue: Venue,
    pub instrument: Instrument,
    pub market_type: MarketType,
}

/// Extended, mostly venue-reported metadata about a single market. Persisted
/// in `DuckDB`'s `market_metadata` table and refreshed by venue readers
/// (CEX adapters for volume/OI, prediction-market adapters for liquidity/
/// expiry/resolution source). Meant as the data an external policy (e.g.
/// an MCP agent) can use to auto-enable/disable markets without having to
/// reach into each venue's native API.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarketMetadataDb {
    pub venue: Venue,
    /// Venue-native instrument key (same shape as in `market_selection`).
    pub instrument: Instrument,
    pub market_type: MarketType,
    /// 24h base-volume in the instrument's base unit. `None` if not reported.
    pub base_volume_24h: Option<Decimal>,
    /// 24h quote-volume (usually USD-ish). `None` if not reported.
    pub quote_volume_24h: Option<Decimal>,
    /// Open interest in base units (perp / prediction markets).
    pub open_interest: Option<Decimal>,
    /// Market expiry / resolution time, if any (prediction markets, dated
    /// futures). `None` for open-ended markets.
    pub expiry: Option<DateTime<Utc>>,
    /// Free-form tag describing the source the market resolves against
    /// (e.g. `"uma"`, `"chainlink-price-feed"`, `"manual"`). `None` for
    /// CEX markets.
    pub resolution_source: Option<String>,
    /// Escape-hatch JSON blob: anything venue-specific that doesn't fit the
    /// columns above. Agents can inspect it when the typed columns aren't
    /// enough. Empty string when nothing to store.
    pub extra_json: String,
    /// Last time this row was refreshed.
    pub updated_at: DateTime<Utc>,
}

// `Eq` is safe to derive here because all `Option<Decimal>` variants use
// `rust_decimal`'s bitwise equality, and `DateTime<Utc>` / `String` are
// structural. We don't rely on approximate equality anywhere.
impl Eq for MarketMetadataDb {}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct TopBookDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub received_at: DateTime<Utc>,
    pub venue: Venue,
    pub base: Symbol,
    pub quote: Symbol,
    pub market_type: String,
    #[serde(with = "decimal_as_i128")]
    pub bid_price: Decimal,
    #[serde(with = "decimal_as_i128")]
    pub bid_size: Decimal,
    #[serde(with = "decimal_as_i128")]
    pub ask_price: Decimal,
    #[serde(with = "decimal_as_i128")]
    pub ask_size: Decimal,
}

/// Full L2 orderbook snapshot persisted to `ClickHouse`. The book itself is
/// stored as a JSON-encoded `OrderBook` in `book_json` — keeps the schema
/// simple at the cost of in-DB queryability per level (intended for replay).
#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct L2BookDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub received_at: DateTime<Utc>,
    pub venue: Venue,
    pub base: Symbol,
    pub quote: Symbol,
    pub market_type: String,
    pub sequence: u64,
    pub book_json: String,
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct BalanceDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub received_at: DateTime<Utc>,
    pub account: String,
    pub symbol: Symbol,
    #[serde(with = "decimal_as_i128")]
    pub balance: Decimal,
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExposureDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub set_at: DateTime<Utc>,
    pub account: String,
    pub symbol: Symbol,
    #[serde(with = "decimal_as_i128")]
    pub balance: Decimal,
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct TradeDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub received_at: DateTime<Utc>,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub emitted_at: DateTime<Utc>,
    pub order_id: OrderId,
    pub trade_id: TradeId,
    pub account: String,
    pub base: Symbol,
    pub quote: Symbol,
    pub side: String,
    pub market_type: String,
    #[serde(with = "decimal_as_i128")]
    pub price: Decimal,
    #[serde(with = "decimal_as_i128")]
    pub size: Decimal,
    #[serde(with = "decimal_as_i128")]
    pub fee: Decimal,
    pub fee_symbol: Symbol,
}

impl TradeDb {
    pub fn from_trade(trade: Trade) -> Self {
        Self {
            received_at: trade.received_at.into(),
            emitted_at: trade.emitted_at.into(),
            order_id: trade.order_id,
            trade_id: trade.trade_id,
            account: trade.account.to_string(),
            base: trade.base,
            quote: trade.quote,
            side: trade.side.to_string(),
            market_type: trade.market_type.to_string(),
            price: trade.price,
            size: trade.size,
            fee: trade.fee,
            fee_symbol: trade.fee_symbol,
        }
    }
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenOrderDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub received_at: DateTime<Utc>,
    pub order_id: String,
    pub venue: Venue,
    pub base: Symbol,
    pub quote: Symbol,
    pub market_type: String,
    pub side: String,
    pub account_id: AccountId,
    pub time_in_force: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub sent_at: DateTime<Utc>,
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct PositionDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub received_at: DateTime<Utc>,
    pub venue: Venue,
    pub symbol: Symbol,
    pub side: String,
    pub account_id: AccountId,
    pub position_type: String,
    #[serde(with = "decimal_as_i128")]
    pub size: Decimal,
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndicatorDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub set_at: DateTime<Utc>,
    pub key: IndicatorKey,
    #[serde(with = "decimal_as_i128")]
    pub value: Decimal,
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct StrategyLogsDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub emitted_at: DateTime<Utc>,
    pub strategy_id: StrategyId,
    pub logs: String,
    pub requests: String,
}

impl TryFrom<&StrategyExecutionResult> for StrategyLogsDb {
    type Error = anyhow::Error;

    fn try_from(value: &StrategyExecutionResult) -> Result<Self, Self::Error> {
        Ok(Self {
            emitted_at: value.emitted_at,
            strategy_id: value.strategy_id.clone(),
            logs: value.execution_result.logs.join("\n"),
            requests: serde_json::to_string(&json!({
                "result": value.execution_result.requests
            }))?,
        })
    }
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransformerLogsDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub emitted_at: DateTime<Utc>,
    pub transformer_id: TransformerId,
    pub logs: String,
    pub requests: String,
}

impl TryFrom<&TransformerExecutionResult> for TransformerLogsDb {
    type Error = anyhow::Error;

    fn try_from(value: &TransformerExecutionResult) -> Result<Self, Self::Error> {
        Ok(Self {
            emitted_at: value.emitted_at,
            transformer_id: value.transformer_id.clone(),
            logs: value.execution_result.logs.join("\n"),
            requests: serde_json::to_string(&json!({
                "result": value.execution_result.requests
            }))?,
        })
    }
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicTradeDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub received_at: DateTime<Utc>,
    pub venue: Venue,
    pub instrument: Instrument,
    #[serde(with = "decimal_as_i128")]
    pub price: Decimal,
    #[serde(with = "decimal_as_i128")]
    pub size: Decimal,
    pub side: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub time: DateTime<Utc>,
    pub trade_id: String,
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvmTxDb {
    pub tx_hash: String,
    pub block_number: u64,
    pub nonce: u64,
    pub from: String,
    pub to: String,
    pub value: String,
    pub gas_limit: u64,
    pub gas_price: Option<String>,
    pub max_fee_per_gas: Option<String>,
    pub max_priority_fee_per_gas: Option<String>,
    pub data: String,
    pub transfers: Option<String>,
    pub error: Option<String>,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct EvmLogsDb {
    pub name: String,
    pub venue: String,
    pub wasm: Vec<u8>,
    pub source: ComponentSource,
}

/// Persisted row for a dynamically-added EVM reader chain. The reader's
/// `EvmReaderConfig` is serialized whole into `config_json` so the schema
/// stays stable as new reader knobs are added; the engine deserializes it
/// back at boot and overlays it on top of whatever the TOML declared (same
/// `venue` ⇒ override).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvmReaderDb {
    pub venue: String,
    pub config_json: String,
}


#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct CounterRow {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub name: String,
    pub count: u64,
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageDb {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub set_at: DateTime<Utc>,
    pub key: StorageKey,
    pub value: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum Record {
    TopBook(TopBookDb),
    Balance(BalanceDb),
    Trade(TradeDb),
    OpenOrder(OpenOrderDb),
    Position(PositionDb),
    Exposure(ExposureDb),
    Indicator(IndicatorDb),
    StrategyLog(StrategyLogsDb),
    TransformerLog(TransformerLogsDb),
    Latency(LatencySnapshotRow),
    Counter(CounterRow),
    Storage(StorageDb),
    PublicTrade(PublicTradeDb),
    EvmTx(EvmTxDb),
    L2Book(L2BookDb),
}

impl Record {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::TopBook(_) => "top_book",
            Self::L2Book(_) => "l2_book",
            Self::Balance(_) => "balance",
            Self::Trade(_) => "trade",
            Self::OpenOrder(_) => "open_order",
            Self::Position(_) => "position",
            Self::Exposure(_) => "exposure",
            Self::Indicator(_) => "indicator",
            Self::StrategyLog(_) => "strategy_log",
            Self::TransformerLog(_) => "transformer_log",
            Self::Latency(_) => "latency",
            Self::Counter(_) => "counter",
            Self::Storage(_) => "storage",
            Self::PublicTrade(_) => "public_trade",
            Self::EvmTx(_) => "evm_tx",
        }
    }
}

#[derive(Debug)]
pub struct Exposure {
    pub account: Account,
    pub base: SharedStr,
    pub quote: SharedStr,
    pub base_exposure: Decimal,
    pub quote_exposure: Decimal,
    pub at: Timestamp,
    pub latest_emitted_at: Timestamp,
}

/// One event in a cross-chain bridge's life, persisted in `DuckDB`'s
/// `bridge_event` table. A bridge produces a `deposit` row when its source
/// tx mines and a `receive` (or `failed`) row when the destination leg
/// settles; "pending" is *derived* — deposits without a matching
/// receive/failed row — so in-flight bridges survive restarts and are
/// completed by the restore tasks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeEventDb {
    /// Execution label the operation is keyed by in
    /// `State::pending_operations`.
    pub label: String,
    /// `cctp` | `stargate` | `oft`.
    pub protocol: String,
    /// `deposit` | `receive` | `failed`.
    pub event_type: String,
    pub src_venue: String,
    pub dst_venue: String,
    pub src_chain_id: u64,
    pub dst_chain_id: u64,
    /// Lowercase token key, e.g. `usdc`.
    pub symbol: String,
    /// Human units. For `deposit`: amount sent; for `receive`: amount that
    /// arrived.
    pub amount: Decimal,
    /// Quoted destination amount recorded on the deposit row (used to rebuild
    /// the indicator reservation on restore).
    pub expected_out: Option<Decimal>,
    /// The event's own transaction hash (`0x…`). Empty for `failed` rows
    /// that never produced a destination tx.
    pub tx_hash: String,
    /// For `receive`/`failed` rows: the deposit tx they settle. This is the
    /// join key that derives "pending".
    pub deposit_tx_hash: Option<String>,
    /// Durable cross-chain correlation id: CCTP nonce / `LayerZero` guid.
    /// Backfilled on the deposit row once known.
    pub transfer_id: Option<String>,
    /// Serialized [`crate::bridge::BridgeRequest`] (JSON) on deposit rows so
    /// restore can rebuild the full pending operation.
    pub request_json: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Manual deposit / withdrawal that should NOT count as trade-driven exposure.
///
/// Loaded at engine startup and subtracted from the seed produced by
/// `load_exposures`, so strategies see exposure relative to whatever balance
/// was in the account before the engine took over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitialCexBalance {
    pub account: Account,
    pub symbol: Symbol,
    pub amount: Decimal,
}

#[derive(Debug)]
pub struct LatencySnapshotDb {
    pub min: u64,
    pub max: u64,
    pub total: u64,
    pub count: u64,
}

#[derive(Clone, Debug, clickhouse::Row, Serialize, Deserialize, PartialEq, Eq)]
pub struct LatencySnapshotRow {
    #[serde(with = "clickhouse::serde::chrono::datetime64::nanos")]
    pub recorded_at: DateTime<Utc>,
    pub latency_id: String,
    pub min_us: u64,
    pub max_us: u64,
    pub total_us: u64,
    pub count: u64,
}
