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
}

impl Default for PolymarketPublicConfig {
    fn default() -> Self {
        Self {
            gamma_base_url: default_gamma_base_url(),
            clob_base_url: default_clob_base_url(),
            max_markets: DEFAULT_MAX_MARKETS,
            markets: None,
            public_exchange_polling_config: default_public_polling_config(),
        }
    }
}

fn default_gamma_base_url() -> String {
    DEFAULT_GAMMA_BASE_URL.into()
}

fn default_clob_base_url() -> String {
    DEFAULT_CLOB_BASE_URL.into()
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
    /// when it constructs the signer.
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

mod duration_serde_inline {
    use humantime;
    use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
    use std::time::Duration;

    pub(super) fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        humantime::format_duration(*d).to_string().serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let s = String::deserialize(d)?;
        humantime::parse_duration(&s).map_err(DeError::custom)
    }
}
