use alloy::{primitives::Address, signers::local::PrivateKeySigner};
use anyhow::Result;
use rengine_types::{
    MarketType, PrivateExchangePollingConfig, PublicExchangePollingConfig, Symbol,
};
use rengine_utils::{duration_serde, env_string};
use serde::{de::Error as DeError, Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Debug, Deserialize)]
pub struct HyperLiquidAccountExecutionConfig {
    #[serde(deserialize_with = "parse_signer")]
    pub signer: PrivateKeySigner,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HyperLiquidPrivateConfig {
    #[serde(with = "duration_serde")]
    pub max_response_duration: Duration,
    pub account_address: Address,
    #[serde(skip_serializing)]
    pub trading_account: HyperLiquidAccountExecutionConfig,
    #[serde(default)]
    pub private_exchange_polling_config: PrivateExchangePollingConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MarketConfig {
    pub symbol: Symbol,
    pub market_type: MarketType,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct HyperLiquidPublicConfig {
    #[serde(default)]
    pub markets: Vec<MarketConfig>,


    #[serde(default)]
    pub hip3_dexes: Vec<String>,
    #[serde(default)]
    pub public_exchange_polling_config: PublicExchangePollingConfig,
}

fn parse_signer<'de, D>(deserializer: D) -> Result<PrivateKeySigner, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s: String = Deserialize::deserialize(deserializer)?;
    let resolved = env_string::resolve(&s).map_err(DeError::custom)?;
    resolved.parse().map_err(DeError::custom)
}
