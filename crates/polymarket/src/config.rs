use alloy::primitives::Address;
use rengine_types::{PrivateExchangePollingConfig, PublicExchangePollingConfig};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Polygon mainnet chain id. Polymarket runs on Polygon so we hardcode it;
/// an override lives on the private config for the rare case someone wants
/// to point at an L2 fork for testing.
pub const POLYGON_CHAIN_ID: u64 = 137;

/// Default Gamma catalogue endpoint. Serves the public market list (no auth).
pub const DEFAULT_GAMMA_BASE_URL: &str = "https://gamma-api.polymarket.com";

/// Default CLOB endpoint. Serves orderbook + accepts signed orders.
pub const DEFAULT_CLOB_BASE_URL: &str = "https://clob.polymarket.com";

/// Default public market-data websocket endpoint. Serves book snapshots
/// and price-change deltas for every outcome token.
pub const DEFAULT_WS_BASE_URL: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/market";

/// How long the WS streamer will wait without any inbound frame before
/// giving up and reconnecting.
pub const DEFAULT_WS_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How many outcomes we pull from Gamma at discovery-time. Polymarket has
/// tens of thousands of resolved markets; capping here keeps startup fast
/// and spares downstream structures from a cardinality explosion.
pub const DEFAULT_MAX_MARKETS: usize = 500;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PolymarketPublicConfig {
    #[serde(default = "default_gamma_base_url")]
    pub gamma_base_url: String,
    #[serde(default = "default_clob_base_url")]
    pub clob_base_url: String,
    /// Maximum number of outcomes to materialise in the rengine mapping.
    /// Defaults to [`DEFAULT_MAX_MARKETS`].
    #[serde(default = "default_max_markets")]
    pub max_markets: usize,
    /// Subscription allow-list: only these instrument keys (canonical
    /// form, e.g. `trump-wins-2028-yes-f3a24b91/usdc-prediction`) are
    /// polled for books. Missing or empty means "no subscriptions" —
    /// matching how the other venues behave. The engine's
    /// `set_enabled_markets` flow mutates this list at runtime; Gamma
    /// discovery still populates the full mapping so the UI can offer the
    /// superset to pick from.
    #[serde(default)]
    pub markets: Option<Vec<rengine_types::Instrument>>,
    #[serde(default = "default_public_polling_config")]
    pub public_exchange_polling_config: PublicExchangePollingConfig,
    /// Public websocket endpoint for CLOB market-data streaming. Defaults
    /// to [`DEFAULT_WS_BASE_URL`]. Set via toml to point at a staging
    /// environment without touching HTTP config.
    #[serde(default = "default_ws_base_url")]
    pub ws_base_url: String,
    /// Set to `true` to fall back to HTTP-only polling. Defaults to false
    /// (streaming enabled) — when enabled the streamer publishes books via
    /// the same `MarketDataRegistry` / `ChangesTx` path as the poller and
    /// the HTTP poller remains as a slower safety-net.
    #[serde(default)]
    pub ws_disabled: bool,
    /// Idle timeout: if no message has arrived within this window the
    /// socket is reconnected. Defaults to [`DEFAULT_WS_IDLE_TIMEOUT`].
    #[serde(default = "default_ws_idle_timeout", with = "duration_serde_inline")]
    pub ws_idle_timeout: Duration,
    /// Condition ids that must be included in the mapping / `token_index`
    /// regardless of where they fall in Gamma's volume ranking. Populated
    /// at engine startup from persisted `market_metadata` rows so a market
    /// the user added at runtime survives restart even if it's outside the
    /// `max_markets` top-N. Not normally set in the TOML — the engine
    /// reconciles it from `DuckDB` before spawning the reader.
    #[serde(default)]
    pub pinned_condition_ids: Vec<String>,
    /// Auto-tracked series. Each rule does a Gamma title search and subscribes
    /// to the matches, keeping them current as the underlying markets roll over
    /// (each window is a fresh `condition_id`/instrument). Works for markets
    /// outside the `max_markets` volume top-N, and is independent of the manual
    /// `markets` allow-list (both are subscribed).
    #[serde(default)]
    pub track: Vec<TrackRule>,
}

/// One auto-track rule. `query` finds candidate markets via Gamma title
/// search; the optional `slug_contains` narrows them by event slug, which is
/// where the series/cadence actually lives.
///
/// Example — follow only the 5-minute BTC up/down series (the 5m / 15m / 4h /
/// daily variants all share the title "Bitcoin Up or Down …", but their slugs
/// are `btc-updown-5m-…` / `btc-updown-15m-…` / …):
///
/// ```toml
/// [[readers.polymarket.track]]
/// query = "bitcoin up or down"
/// slug_contains = "btc-updown-5m"
/// ```
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TrackRule {
    /// Gamma title search term used to find candidate markets.
    pub query: String,
    /// Optional case-insensitive substring the Gamma event slug must contain
    /// for a candidate to be kept. Omit to keep every search hit.
    #[serde(default)]
    pub slug_contains: Option<String>,
}

impl Default for PolymarketPublicConfig {
    fn default() -> Self {
        Self {
            gamma_base_url: default_gamma_base_url(),
            clob_base_url: default_clob_base_url(),
            max_markets: DEFAULT_MAX_MARKETS,
            markets: None,
            public_exchange_polling_config: default_public_polling_config(),
            ws_base_url: default_ws_base_url(),
            ws_disabled: false,
            ws_idle_timeout: default_ws_idle_timeout(),
            pinned_condition_ids: Vec::new(),
            track: Vec::new(),
        }
    }
}

impl PolymarketPublicConfig {
    /// Polling config the engine should actually use. When the WS streamer
    /// is enabled the CLOB book arrives in real-time — plus a fresh
    /// snapshot on every subscribe/reconnect — so periodic HTTP book
    /// polling is dropped to avoid duplicate work and stale overwrites.
    /// Metadata / spec polls are left alone so the catalogue still
    /// refreshes on its own cadence.
    #[must_use]
    pub fn effective_public_polling_config(&self) -> PublicExchangePollingConfig {
        let mut cfg = self.public_exchange_polling_config.clone();
        if !self.ws_disabled {
            cfg.fetch_book_interval = None;
        }
        cfg
    }
}

fn default_gamma_base_url() -> String {
    DEFAULT_GAMMA_BASE_URL.into()
}

fn default_clob_base_url() -> String {
    DEFAULT_CLOB_BASE_URL.into()
}

fn default_ws_base_url() -> String {
    DEFAULT_WS_BASE_URL.into()
}

const fn default_ws_idle_timeout() -> Duration {
    DEFAULT_WS_IDLE_TIMEOUT
}

const fn default_max_markets() -> usize {
    DEFAULT_MAX_MARKETS
}

const fn default_public_polling_config() -> PublicExchangePollingConfig {
    // Book + metadata polls twice a minute by default — prediction market
    // flow is slower than CEX so this is plenty.
    PublicExchangePollingConfig {
        fetch_book_interval: Some(Duration::from_secs(30)),
        fetch_funding_interval: None,
        fetch_market_metadata_interval: Some(Duration::from_secs(60)),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PolymarketPrivateConfig {
    /// Hex-encoded Polygon private key for the EOA that holds the proxy
    /// wallet approvals. We keep it a plain string (not an `alloy::Signer`)
    /// so secrets stay in one place — the private adapter will parse it
    /// when it constructs the signer. Resolves `$ENV_VAR` references at
    /// load time so the key can live in the environment instead of TOML.
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub signer_private_key: String,
    /// The Polymarket proxy wallet address that actually holds the USDC
    /// collateral and outcome tokens. For the "email" signup flow this is
    /// the gnosis-safe Polymarket creates on sign-up; the EOA above is
    /// only allowed to sign orders on its behalf.
    pub proxy_wallet: Address,
    /// Optional override for the CLOB base URL — normally inherited from
    /// the public side but kept here so trading can point at a different
    /// env (staging, fork) without disturbing the market-data venue.
    #[serde(default)]
    pub clob_base_url: Option<String>,
    /// Override chain id for order signing. Defaults to
    /// [`POLYGON_CHAIN_ID`].
    #[serde(default)]
    pub chain_id: Option<u64>,
    /// Max time the executor waits for the CLOB `/order` POST before giving
    /// up — used by the engine to decide whether a post is still in-flight
    /// or can be retried.
    #[serde(
        default = "default_max_response_duration",
        with = "duration_serde_inline"
    )]
    pub max_response_duration: Duration,
    #[serde(default)]
    pub private_exchange_polling_config: PrivateExchangePollingConfig,
}

const fn default_max_response_duration() -> Duration {
    Duration::from_secs(5)
}

use rengine_utils::duration_serde as duration_serde_inline;
