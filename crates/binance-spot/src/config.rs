use anyhow::Result;
use rengine_types::{Instrument, PublicExchangePollingConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinanceSpotConfig {
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub api_key: String,
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub secret_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BinanceSpotPublicConfig {
    /// Restrict WS subscriptions to this subset of native instrument keys
    /// (e.g. `BTCUSDT`). When `None`, the reader subscribes to every
    /// instrument in the mapping — matches the legacy behaviour.
    #[serde(default)]
    pub markets: Option<Vec<Instrument>>,
    #[serde(default)]
    pub public_exchange_polling_config: PublicExchangePollingConfig,
}

impl BinanceSpotConfig {
    /// `$ENV_VAR` references in `api_key` / `secret_key` are resolved at
    /// deserialize time, so this just clones the already-resolved values.
    pub fn get_credentials(&self) -> Result<(String, String)> {
        Ok((self.api_key.clone(), self.secret_key.clone()))
    }
}
