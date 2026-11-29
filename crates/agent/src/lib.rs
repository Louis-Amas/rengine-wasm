//! Optional, in-process trading agent. No MCP transport or exchange credentials.

#[cfg(feature = "nanocode")]
mod components;
#[cfg(feature = "nanocode")]
mod history;
#[cfg(feature = "nanocode")]
mod runtime;
#[cfg(feature = "nanocode")]
mod tools;
#[cfg(feature = "nanocode")]
mod wake;
use anyhow::{ensure, Result};
use rengine_types::{Account, Decimal, Instrument, MarketType};
#[cfg(feature = "nanocode")]
pub use runtime::{claude_login, spawn};
use serde::Deserialize;
use std::{
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlmConfig {
    Claude {
        model: String,
        api_base_url: String,
        effort: Option<Effort>,
    },
    ClaudeSubscription {
        model: String,
        effort: Option<Effort>,
    },
    Codex {
        model: String,
        auth_file: PathBuf,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiskMode {
    Standard,
    EquityCapped {
        max_leverage: Decimal,
        max_position_risk_fraction: Decimal,
        ai_led_entries: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionBudget {
    pub max_decisions: NonZeroU32,
    pub file: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryGate<'a> {
    Open,
    PermitFile(&'a Path),
}

/// Operator-owned configuration, separate from the model's tool arguments.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Set only by the host loader; the model cannot select a reload file.
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
    #[serde(default)]
    pub provider: Provider,
    pub model: String,
    /// Operator-selected Messages API base; defaults to Anthropic.
    pub api_base_url: Option<String>,
    /// Dedicated Codex device-login credential file; writable for token refresh.
    pub codex_auth_file: Option<PathBuf>,
    /// Claude adaptive-thinking effort; unset keeps thinking off.
    pub effort: Option<Effort>,
    /// Build-only access. Compiled code is saved, never automatically activated.
    pub component_builder: Option<ComponentBuilderConfig>,
    pub prompt: String,
    pub account: Account,
    pub instruments: Vec<Instrument>,
    #[serde(default)]
    pub allow_trading: bool,
    pub max_order_notional: Decimal,
    /// Paired, opt-in mock-only single-position limits: 0 < leverage <= 2.
    /// Entries require flat USDC equity and fresh directional-v2 indicators.
    pub max_leverage: Option<Decimal>,
    /// 0 < fraction <= 0.01; entry notional * stop_bps / 10000 <= equity * fraction.
    pub max_position_risk_fraction: Option<Decimal>,
    /// Mock-only discretion over entry direction, never sizing or data safety.
    #[serde(default)]
    pub ai_led_entries: bool,
    /// Fixed read-only query templates; never exposed as arbitrary SQL.
    pub history: Option<HistoryConfig>,
    /// Gross submitted notional, including rejected/cancelled orders. Resets on restart.
    /// With equity risk limits enabled, verified reduce-only exits bypass this
    /// budget and max_order_notional, but still increase submitted accounting.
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
    /// Reduce-only exits retain fresh-book/market rules, not equity-mode entry caps.
    pub trading_permit_file: Option<PathBuf>,
    /// Operator-collected public market/news snapshot; never model instructions.
    /// When configured, new entries require fresh, eligible market context and
    /// a live spread <=5bps with >=5000 USDC on each side within 10bps of mid.
    pub public_context_file: Option<PathBuf>,
    /// The directional trial must warm each market independently before entry.
    #[serde(default)]
    pub require_directional_readiness: bool,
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
    /// Claude subscription OAuth: a `trader claude-login` sign-in stored in
    /// `$NANOCODE_HOME/claude.json`, else Claude Code credentials in
    /// `$CLAUDE_CONFIG_DIR/.credentials.json`. Never an API key.
    ClaudeSubscription,
    Codex,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Low,
    Medium,
    High,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ComponentBuilderConfig {
    pub url: String,
    pub artifact_dir: PathBuf,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HistoryConfig {
    pub url: String,
    pub database: String,
    pub user: String,
    pub password: String,
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let mut config: Self = toml::from_str(&fs::read_to_string(path.as_ref())?)?;
        config.source_path = Some(path.as_ref().to_owned());
        config.validate()?;
        Ok(config)
    }

    /// Ordinary hot reload cannot change credentials, execution permissions,
    /// risk limits, timing or persistent experiment budgets.
    #[cfg(feature = "nanocode")]
    pub(crate) fn validate_reload(&self, next: &Self) -> Result<()> {
        next.validate()?;
        let mut allowed = self.clone();
        allowed.prompt.clone_from(&next.prompt);
        allowed.instruments.clone_from(&next.instruments);
        ensure!(
            allowed == *next,
            "only prompt and instrument additions can hot reload"
        );
        ensure!(
            self.instruments
                .iter()
                .all(|market| next.instruments.contains(market)),
            "hot reload cannot remove markets: retain monitoring and exit access"
        );
        ensure!(
            next.instruments.len() <= 16
                && next
                    .instruments
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == next.instruments.len(),
            "hot reload requires at most 16 distinct instruments"
        );
        Ok(())
    }

    pub fn llm(&self) -> Result<LlmConfig> {
        self.validate()?;
        Ok(match self.provider {
            Provider::Claude => LlmConfig::Claude {
                model: self.model.clone(),
                api_base_url: self
                    .api_base_url
                    .clone()
                    .unwrap_or_else(|| "https://api.anthropic.com/v1".to_owned()),
                effort: self.effort,
            },
            Provider::ClaudeSubscription => LlmConfig::ClaudeSubscription {
                model: self.model.clone(),
                effort: self.effort,
            },
            Provider::Codex => LlmConfig::Codex {
                model: self.model.clone(),
                auth_file: self
                    .codex_auth_file
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("codex requires codex_auth_file"))?,
            },
        })
    }

    pub fn risk_mode(&self) -> Result<RiskMode> {
        match (self.max_leverage, self.max_position_risk_fraction) {
            (None, None) => Ok(RiskMode::Standard),
            (Some(max_leverage), Some(max_position_risk_fraction)) => Ok(RiskMode::EquityCapped {
                max_leverage,
                max_position_risk_fraction,
                ai_led_entries: self.ai_led_entries,
            }),
            _ => anyhow::bail!("max_leverage and max_position_risk_fraction must be paired"),
        }
    }

    pub fn decision_budget(&self) -> Result<Option<DecisionBudget>> {
        match (self.max_decisions, &self.decision_budget_file) {
            (None, None) => Ok(None),
            (Some(limit), Some(file)) => {
                let max_decisions = NonZeroU32::new(limit)
                    .ok_or_else(|| anyhow::anyhow!("max_decisions must be positive"))?;
                Ok(Some(DecisionBudget {
                    max_decisions,
                    file: file.clone(),
                }))
            }
            _ => anyhow::bail!("max_decisions must be positive and paired with decision_budget_file"),
        }
    }

    pub fn entry_gate(&self) -> EntryGate<'_> {
        match &self.trading_permit_file {
            None => EntryGate::Open,
            Some(path) => EntryGate::PermitFile(path.as_path()),
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.ai_led_entries
                || (self.max_leverage.is_some()
                    && self.max_position_risk_fraction.is_some()
                    && self.public_context_file.is_some()
                    && self.history.is_some()),
            "AI-led entries require equity risk limits, public context and history"
        );
        if let Some(history) = &self.history {
            let url = reqwest::Url::parse(&history.url)?;
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && !history.database.is_empty()
                    && history.database.len() <= 64
                    && history
                        .database
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "invalid host history endpoint/database"
            );
        }
        ensure!(
            self.max_leverage.is_some() == self.max_position_risk_fraction.is_some(),
            "max_leverage and max_position_risk_fraction must be paired"
        );
        if let (Some(leverage), Some(risk)) = (self.max_leverage, self.max_position_risk_fraction) {
            ensure!(
                self.account.venue.as_str() == "mock-exchange"
                    && leverage > Decimal::ZERO && leverage <= Decimal::from(2)
                    && risk > Decimal::ZERO && risk <= Decimal::new(1, 2),
                "equity risk limits require mock-exchange, 0 < max_leverage <= 2 and 0 < max_position_risk_fraction <= 0.01"
            );
        }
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
            ensure!(self.effort.is_none(), "effort applies only to Claude");
        }
        if self.provider == Provider::ClaudeSubscription {
            ensure!(
                self.api_base_url.is_none() && self.codex_auth_file.is_none(),
                "claude_subscription uses the official subscription endpoint and its own login"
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
