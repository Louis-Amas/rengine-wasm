//! Optional, in-process trading agent. No MCP transport or exchange credentials.

#[cfg(feature = "nanocode")]
mod components;
#[cfg(feature = "nanocode")]
mod runtime;
#[cfg(feature = "nanocode")]
mod tools;
#[cfg(feature = "nanocode")]
mod wake;
use anyhow::{ensure, Result};
use rengine_types::{Account, Decimal, Instrument, MarketType};
#[cfg(feature = "nanocode")]
pub use runtime::spawn;
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Operator-owned configuration, separate from the model's tool arguments.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub provider: Provider,
    pub model: String,
    /// Operator-selected Messages API base; defaults to Anthropic.
    pub api_base_url: Option<String>,
    /// Dedicated Codex device-login credential file; writable for token refresh.
    pub codex_auth_file: Option<PathBuf>,
    /// Build-only access. Compiled code is saved, never automatically activated.
    pub component_builder: Option<ComponentBuilderConfig>,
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
    /// Maximum idle time after a decision, even when the model installs conditions.
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    /// Minimum idle time; the model cannot create a rapid self-invocation loop.
    #[serde(default = "default_min_wake_secs")]
    pub min_wake_secs: u64,
    /// Sample conditions outside the crank, without waiting for its state lock.
    #[serde(default = "default_wake_poll_ms")]
    pub wake_poll_ms: u64,
    pub turn_timeout_secs: u64,
    /// Includes retries and compaction requests, not just successful responses.
    pub max_model_requests: u32,
    /// Optional finite experiment budget, persisted before contacting the provider.
    pub max_decisions: Option<u32>,
    pub decision_budget_file: Option<PathBuf>,
    /// Optional short-lived supervisor lease. Missing/expired means no AI/new entries.
    /// Reduce-only exits remain subject to normal fresh-book/order limits.
    pub trading_permit_file: Option<PathBuf>,
    /// Warm up indicators without spending model requests.
    #[serde(default)]
    pub initial_delay_secs: u64,
}

const fn default_interval_secs() -> u64 {
    600
}

const fn default_min_wake_secs() -> u64 {
    30
}

const fn default_wake_poll_ms() -> u64 {
    250
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    Claude,
    Codex,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentBuilderConfig {
    pub url: String,
    pub artifact_dir: PathBuf,
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let config: Self = toml::from_str(&fs::read_to_string(path)?)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_decisions.is_some() == self.decision_budget_file.is_some()
                && self.max_decisions.is_none_or(|limit| limit > 0),
            "max_decisions must be positive and paired with decision_budget_file"
        );
        if self.provider == Provider::Codex {
            ensure!(
                self.codex_auth_file.is_some(),
                "codex requires codex_auth_file"
            );
            ensure!(
                self.api_base_url.is_none(),
                "codex device login uses the trusted ChatGPT endpoint, not api_base_url"
            );
        }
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
        ensure!(
            self.min_wake_secs > 0
                && self.min_wake_secs <= self.interval_secs
                && self.interval_secs <= 86_400,
            "require 0 < min_wake_secs <= interval_secs <= 86400"
        );
        ensure!(
            (50..=60_000).contains(&self.wake_poll_ms),
            "wake_poll_ms must be between 50 and 60000"
        );
        Ok(())
    }
}
