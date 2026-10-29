//! Optional, in-process trading agent. No MCP transport or exchange credentials.

#[cfg(feature = "nanocode")]
mod runtime;
#[cfg(feature = "nanocode")]
mod tools;
use anyhow::{ensure, Result};
use rengine_types::{Account, Decimal, Instrument, MarketType};
#[cfg(feature = "nanocode")]
pub use runtime::spawn;
use serde::Deserialize;
use std::{fs, path::Path};

/// Operator-owned configuration, separate from the model's tool arguments.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub model: String,
    pub prompt: String,
    pub account: Account,
    pub instruments: Vec<Instrument>,
    #[serde(default)]
    pub allow_trading: bool,
    pub max_order_notional: Decimal,
    /// Gross submitted notional, including rejected/cancelled orders. Resets on restart.
    pub max_total_notional: Decimal,
    pub max_price_deviation_bps: Decimal,
    pub max_book_age_secs: u64,
    pub interval_secs: u64,
    pub turn_timeout_secs: u64,
    /// Includes retries and compaction requests, not just successful responses.
    pub max_model_requests: u32,
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let config: Self = toml::from_str(&fs::read_to_string(path)?)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.model.trim().is_empty() && !self.prompt.trim().is_empty(),
            "agent model and prompt must not be empty"
        );
        ensure!(
            self.account.market_type == MarketType::Perp,
            "embedded agent requires a perpetuals account"
        );
        ensure!(
            !self.instruments.is_empty(),
            "agent instrument allowlist must not be empty"
        );
        ensure!(
            self.max_order_notional > Decimal::ZERO
                && self.max_total_notional >= self.max_order_notional,
            "require 0 < max_order_notional <= max_total_notional"
        );
        ensure!(
            self.max_price_deviation_bps > Decimal::ZERO
                && self.max_price_deviation_bps <= Decimal::from(10_000),
            "max_price_deviation_bps must be in (0, 10000]"
        );
        ensure!(
            self.max_book_age_secs > 0
                && self.interval_secs > 0
                && self.turn_timeout_secs > 0
                && self.max_model_requests > 0,
            "agent intervals, timeout and max_model_requests must be positive"
        );
        Ok(())
    }
}
