//! **BTC up/down skew transformer** — compares Polymarket's market-implied
//! P(BTC up) against the risk-neutral P(BTC up) backed out of Deribit options.
//!
//! Polymarket's "BTC up or down" outcome trades in `[0, 1]` and *is* the
//! market's probability. Deribit options give the risk-neutral probability
//! that BTC finishes above a strike `K` by expiry `T` via Black-Scholes:
//!
//! ```text
//! P(S_T > K) = N(d2),  d2 = (ln(F/K) - 0.5 sigma^2 T) / (sigma sqrt(T))
//! ```
//!
//! where `F` is the option's forward, `sigma` the mark IV and `T` the
//! time-to-expiry in years. The Deribit connector publishes `F`, `sigma` and
//! the expiry instant as indicators; the host `now` clock supplies the current
//! time so `T` is computed here. The emitted `buds_edge` is
//! `P_polymarket_up - P_options_up` — positive means Polymarket prices "up"
//! richer than options do.
//!
//! # Example config
//!
//! ```toml
//! polymarket_up_key = "polymarket|btc-up-2026-05-27-prediction"
//! option_key        = "btc-20260527-110000-c/btc-option"
//! venue             = "deribit"
//! # Threshold for P(S_T > K). For a daily up/down market this is the period's
//! # open price. Omit (or 0) to use the option's forward (at-the-money).
//! strike            = 109500
//! ```

use rengine_macros::ToIndicators;
use rengine_types::{ExecutionRequest, StateUpdateKey, StrategyConfiguration, VenueBookKey};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::collections::HashSet;
use std::time::Duration;
use strategy_api::{export, get_book, get_indicator, impl_guest_from_plugin, now_ms, Plugin};

struct BtcUpdownSkew;

/// Milliseconds in a (Julian) year, used to annualize time-to-expiry.
const MS_PER_YEAR: Decimal = dec!(31_557_600_000);

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// Polymarket "BTC up" outcome book key (`venue|instrument`); mid is the
    /// market-implied P(up) in `[0, 1]`.
    pub polymarket_up_key: String,
    /// Canonical Deribit option key the connector publishes analytics under,
    /// e.g. `btc-20260527-110000-c/btc-option`.
    pub option_key: String,
    /// Venue prefix the connector publishes analytics indicators under.
    #[serde(default = "default_venue")]
    pub venue: String,
    /// Threshold strike `K` for `P(S_T > K)`. `0`/unset uses the forward (ATM).
    #[serde(default)]
    pub strike: Decimal,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            polymarket_up_key: String::new(),
            option_key: String::new(),
            venue: default_venue(),
            strike: Decimal::ZERO,
        }
    }
}

fn default_venue() -> String {
    "deribit".to_string()
}

impl Config {
    /// `{venue}-{field}-{option_key}` analytics indicator key.
    fn indicator_key(&self, field: &str) -> String {
        format!("{}-{}-{}", self.venue, field, self.option_key)
    }
}

#[derive(Clone, Copy, Debug, Default, ToIndicators)]
#[indicator(prefix = "buds_")]
pub struct State {
    /// Risk-neutral P(BTC up) from options, `N(d2)`.
    pub options_up_prob: Decimal,
    /// Polymarket market-implied P(BTC up).
    pub polymarket_up_prob: Decimal,
    /// `polymarket_up_prob - options_up_prob`.
    pub edge: Decimal,
    /// Time-to-expiry used, in years.
    pub tte_years: Decimal,
    /// Black-Scholes `d2`.
    pub d2: Decimal,
}

impl Plugin for BtcUpdownSkew {
    type Config = Config;
    type State = State;

    fn init(config: &Self::Config) -> StrategyConfiguration {
        let mut keys = HashSet::new();
        // Recompute when the option's IV updates...
        keys.insert(StateUpdateKey::SetIndicator(
            config.indicator_key("iv").as_str().into(),
        ));
        // ...when the Polymarket outcome reprices...
        if let Ok(key) = config.polymarket_up_key.parse::<VenueBookKey>() {
            keys.insert(StateUpdateKey::SetTopBook(key));
        }
        // ...and on a wall-clock tick so time-decay is reflected even when
        // neither market moves (uses the `now` host clock).
        keys.insert(StateUpdateKey::UtcTimer {
            interval: Duration::from_secs(1),
        });
        StrategyConfiguration {
            triggers_keys: keys,
            cooldown: Some(Duration::from_millis(500)),
        }
    }

    fn execute(
        config: &Self::Config,
        state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {
        let iv = get_indicator(&config.indicator_key("iv")).unwrap_or(Decimal::ZERO);
        let forward = get_indicator(&config.indicator_key("fwd")).unwrap_or(Decimal::ZERO);
        let expiry_ms = get_indicator(&config.indicator_key("expiry-ms")).unwrap_or(Decimal::ZERO);

        state.polymarket_up_prob = get_book(&config.polymarket_up_key)
            .map(|b| b.mid())
            .unwrap_or(Decimal::ZERO);

        let now = Decimal::from(now_ms());
        let tte = ((expiry_ms - now).max(Decimal::ZERO)) / MS_PER_YEAR;
        state.tte_years = tte;

        let strike = if config.strike > Decimal::ZERO {
            config.strike
        } else {
            forward
        };

        if let Some(prob) = options_up_prob(forward, strike, iv, tte) {
            state.d2 = Decimal::from_f64_retain(prob.1).unwrap_or_default();
            state.options_up_prob = Decimal::from_f64_retain(prob.0).unwrap_or_default();
        }

        state.edge = state.polymarket_up_prob - state.options_up_prob;
        Ok(state.indicators())
    }
}

/// Returns `(N(d2), d2)` — the Black-Scholes risk-neutral P(S_T > K) and the
/// `d2` term — or `None` when inputs are degenerate. The transcendental math
/// is done in `f64` (these are dimensionless statistics, not money values);
/// only the resulting probability is stored back as `Decimal`.
fn options_up_prob(
    forward: Decimal,
    strike: Decimal,
    iv: Decimal,
    tte: Decimal,
) -> Option<(f64, f64)> {
    let f = forward.to_f64()?;
    let k = strike.to_f64()?;
    let sigma = iv.to_f64()?;
    let t = tte.to_f64()?;
    if !(f > 0.0 && k > 0.0 && sigma > 0.0 && t > 0.0) {
        return None;
    }
    let d2 = ((f / k).ln() - 0.5 * sigma * sigma * t) / (sigma * t.sqrt());
    Some((normal_cdf(d2), d2))
}

/// Standard-normal CDF via the Abramowitz & Stegun 7.1.26 `erf` approximation.
fn normal_cdf(x: f64) -> f64 {
    0.5 * (1.0 + erf(x / std::f64::consts::SQRT_2))
}

fn erf(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.327_591_1 * x.abs());
    let y = 1.0
        - (((((1.061_405_429 * t - 1.453_152_027) * t) + 1.421_413_741) * t - 0.284_496_736) * t
            + 0.254_829_592)
            * t
            * (-x * x).exp();
    if x < 0.0 {
        -y
    } else {
        y
    }
}

impl_guest_from_plugin!(BtcUpdownSkew, "btc_updown_skew");
export!(BtcUpdownSkew with_types_in strategy_api::bindings);
