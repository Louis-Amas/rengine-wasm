use anyhow::Result;
use rengine_types::{Instrument, PrivateExchangePollingConfig, PublicExchangePollingConfig};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Settlement currencies discovered by default when a public reader config
/// leaves `currencies` empty. Deribit's instrument/summary endpoints are
/// keyed by currency, so we need at least one.
pub const DEFAULT_CURRENCIES: &[&str] = &["btc", "eth"];

/// Execution-side config for a Deribit account.
///
/// Deribit authenticates with an `OAuth2` `client_credentials` pair minted in
/// the account's API console. `$ENV_VAR` references are resolved at
/// deserialize time by [`rengine_utils::env_string`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DeribitConfig {
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub client_id: String,
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub client_secret: String,
    /// REST poll cadence for account state. Deribit has no user-data stream
    /// wired here, so these default to short, non-`None` intervals (unlike
    /// the shared `Default`, which polls nothing).
    #[serde(default = "default_private_polling")]
    pub private_exchange_polling_config: PrivateExchangePollingConfig,
}

/// Sensible REST polling cadence for a Deribit account.
const fn default_private_polling() -> PrivateExchangePollingConfig {
    PrivateExchangePollingConfig {
        fetch_open_orders_interval: Some(Duration::from_secs(5)),
        fetch_positions_interval: Some(Duration::from_secs(5)),
        fetch_balances_interval: Some(Duration::from_secs(10)),
        fetch_trades_interval: Some(Duration::from_secs(5)),
    }
}

impl DeribitConfig {
    pub fn get_credentials(&self) -> Result<(String, String)> {
        Ok((self.client_id.clone(), self.client_secret.clone()))
    }
}

/// Reader-side config for Deribit.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeribitPublicConfig {
    /// Settlement currencies to discover instruments for (e.g. `btc`, `eth`).
    /// Empty falls back to [`DEFAULT_CURRENCIES`].
    #[serde(default)]
    pub currencies: Vec<String>,
    /// Restrict polling to this subset of *canonical* instrument keys
    /// (`btc/usd-perp`, `btc-20250627-100000-c/usd-option`). `None` polls
    /// every instrument in the mapping for this venue.
    #[serde(default)]
    pub markets: Option<Vec<Instrument>>,
    #[serde(default)]
    pub public_exchange_polling_config: PublicExchangePollingConfig,
}

impl DeribitPublicConfig {
    /// Configured currencies, lower-cased, or the built-in default set.
    pub fn effective_currencies(&self) -> Vec<String> {
        if self.currencies.is_empty() {
            DEFAULT_CURRENCIES
                .iter()
                .map(|c| (*c).to_string())
                .collect()
        } else {
            self.currencies.iter().map(|c| c.to_lowercase()).collect()
        }
    }
}
