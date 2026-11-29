use alloy::primitives::Address;
use rengine_types::{PrivateExchangePollingConfig, PublicExchangePollingConfig};
use serde::{Deserialize, Serialize};
use std::time::Duration;


pub const POLYGON_CHAIN_ID: u64 = 137;


pub const DEFAULT_GAMMA_BASE_URL: &str = "https://gamma-api.polymarket.com";


pub const DEFAULT_CLOB_BASE_URL: &str = "https://clob.polymarket.com";


pub const DEFAULT_WS_BASE_URL: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/market";


pub const DEFAULT_WS_IDLE_TIMEOUT: Duration = Duration::from_secs(30);


pub const DEFAULT_MAX_MARKETS: usize = 500;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PolymarketPublicConfig {
    #[serde(default = "default_gamma_base_url")]
    pub gamma_base_url: String,
    #[serde(default = "default_clob_base_url")]
    pub clob_base_url: String,


    #[serde(default = "default_max_markets")]
    pub max_markets: usize,


    #[serde(default)]
    pub markets: Option<Vec<rengine_types::Instrument>>,
    #[serde(default = "default_public_polling_config")]
    pub public_exchange_polling_config: PublicExchangePollingConfig,


    #[serde(default = "default_ws_base_url")]
    pub ws_base_url: String,


    #[serde(default)]
    pub ws_disabled: bool,


    #[serde(default = "default_ws_idle_timeout", with = "duration_serde_inline")]
    pub ws_idle_timeout: Duration,


    #[serde(default)]
    pub pinned_condition_ids: Vec<String>,


    #[serde(default)]
    pub track: Vec<TrackRule>,
}


#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TrackRule {

    pub query: String,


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


    PublicExchangePollingConfig {
        fetch_book_interval: Some(Duration::from_secs(30)),
        fetch_funding_interval: None,
        fetch_market_metadata_interval: Some(Duration::from_secs(60)),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PolymarketPrivateConfig {


    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub signer_private_key: String,


    pub proxy_wallet: Address,


    #[serde(default)]
    pub clob_base_url: Option<String>,


    #[serde(default)]
    pub chain_id: Option<u64>,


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
