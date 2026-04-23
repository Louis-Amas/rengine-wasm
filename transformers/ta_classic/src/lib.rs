//! **TA Classic Transformer** — the familiar textbook indicators.
//!
//! Reads `pt_{market_id}_{field}` from the `price_tape` transformer on a timer
//! and emits classic technical-analysis signals with the `tc_` prefix:
//!
//! - `ema_fast` (12-period), `ema_slow` (26-period) — exponential moving averages of `close`
//! - `macd` = `ema_fast - ema_slow`, `macd_signal` = EMA(9) of `macd`, `macd_histogram` = `macd - macd_signal`
//! - `rsi` (14, Wilder's smoothing) — bounded [0, 100]
//! - `bb_mid` / `bb_upper` / `bb_lower` — Bollinger bands (20-period SMA-analog ± 2σ)
//! - `atr` (14) — Wilder ATR over `(high, low, prev close)` deltas sampled at the timer
//! - `stddev` — smoothed rolling stddev of close (used for Bollinger)
//!
//! All EMAs use `alpha = 2 / (period + 1)`, which is the textbook definition.
//!
//! # Example config
//!
//! ```toml
//! markets = ["hyperliquid|eth/usd-perp"]
//! interval_secs = 60
//! ```

use anyhow::Result;
use borsh::{BorshDeserialize, BorshSerialize};
use rengine_macros::{FromIndicators, ToIndicators};
use rengine_types::{ExecutionRequest, StateUpdateKey, StrategyConfiguration};
use rust_decimal::{Decimal, MathematicalOps};
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::{collections::HashSet, time::Duration};
use strategy_api::{export, impl_guest_from_plugin, Plugin};

struct TaClassic;

/// Runtime configuration — supplied as TOML at init time.
#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// Instruments to compute TA signals for. Must agree with the `price_tape`
    /// producer's market list or indicator reads return zero.
    #[serde(default)]
    pub markets: Vec<String>,
    /// Timer interval in seconds. One "bar" per tick; periods are in bars.
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            markets: Vec::new(),
            interval_secs: default_interval_secs(),
        }
    }
}

const fn default_interval_secs() -> u64 {
    60
}

/// Subset of the producer's `TapeState` we read back via indicators.
#[derive(Clone, Debug, Default, FromIndicators)]
#[indicator(prefix = "pt_")]
pub struct TapeState {
    pub close: Decimal,
    pub high: Decimal,
    pub low: Decimal,
}

/// EMA smoothing factor for an `N`-period EMA: `alpha = 2 / (N + 1)`.
fn ema_alpha(period: u32) -> Decimal {
    dec!(2) / Decimal::from(period + 1)
}

/// Fast EMA period (MACD convention).
const FAST_PERIOD: u32 = 12;
/// Slow EMA period (MACD convention).
const SLOW_PERIOD: u32 = 26;
/// MACD signal line period.
const SIGNAL_PERIOD: u32 = 9;
/// RSI period (Wilder standard).
const RSI_PERIOD: u32 = 14;
/// Bollinger Bands period.
const BB_PERIOD: u32 = 20;
/// Number of stddevs for Bollinger Bands.
const BB_K: Decimal = dec!(2);
/// ATR period (Wilder standard).
const ATR_PERIOD: u32 = 14;

/// Per-market classic TA state. All fields emit as `tc_*` indicators.
#[derive(Clone, Debug, Default, BorshSerialize, BorshDeserialize, ToIndicators)]
#[indicator(prefix = "tc_")]
pub struct TaState {
    // --- Moving averages ---
    /// 12-period EMA of close.
    pub ema_fast: Decimal,
    /// 26-period EMA of close.
    pub ema_slow: Decimal,

    // --- MACD ---
    /// MACD line: `ema_fast - ema_slow`.
    pub macd: Decimal,
    /// Signal line: 9-period EMA of MACD.
    pub macd_signal: Decimal,
    /// MACD - signal. Sign flips mark crossovers.
    pub macd_histogram: Decimal,

    // --- RSI (Wilder) ---
    /// 14-period RSI in `[0, 100]`. >70 overbought, <30 oversold.
    pub rsi: Decimal,
    /// (Internal) Wilder-smoothed average gain.
    pub avg_gain: Decimal,
    /// (Internal) Wilder-smoothed average loss.
    pub avg_loss: Decimal,

    // --- Bollinger Bands ---
    /// EMA-approx of SMA(20) — used as Bollinger mid.
    pub bb_mid: Decimal,
    /// Smoothed stddev of close (EWMA of squared deviations).
    pub stddev: Decimal,
    /// `bb_mid + 2 * stddev`.
    pub bb_upper: Decimal,
    /// `bb_mid - 2 * stddev`.
    pub bb_lower: Decimal,

    // --- ATR (Wilder) ---
    /// 14-period Wilder-smoothed Average True Range.
    pub atr: Decimal,

    // --- Deltas used for RSI/ATR ---
    /// (Internal) Previous close, for return + true-range computation.
    pub prev_close: Decimal,
    /// (Internal) Previous cumulative `high`, for windowed-high delta.
    pub prev_high: Decimal,
    /// (Internal) Previous cumulative `low`, for windowed-low delta.
    pub prev_low: Decimal,
    /// (Internal) Ticks seen — used to prime EMAs on the first tick.
    pub ticks: Decimal,
}

#[derive(Default, BorshSerialize, BorshDeserialize)]
pub struct State {
    pub markets: Vec<TaState>,
}

fn market_id(instrument: &str) -> String {
    instrument.replace(|c| "|/-".contains(c), "_")
}

impl Plugin for TaClassic {
    type Config = Config;
    type State = State;

    fn init(config: &Self::Config) -> StrategyConfiguration {
        let mut keys = HashSet::new();
        keys.insert(StateUpdateKey::Timer {
            interval: Duration::from_secs(config.interval_secs.max(1)),
        });
        StrategyConfiguration {
            triggers_keys: keys,
            cooldown: None,
        }
    }

    fn execute(
        config: &Self::Config,
        state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {
        if state.markets.len() != config.markets.len() {
            state
                .markets
                .resize_with(config.markets.len(), Default::default);
        }

        let mut requests = Vec::new();
        for (idx, instrument) in config.markets.iter().enumerate() {
            let mid = market_id(instrument);
            let tape = TapeState::from_indicators_with_market(&mid);
            let ta = &mut state.markets[idx];
            process(ta, &tape);
            requests.extend(ta.indicators_with_market(&mid));
        }

        Ok(requests)
    }
}

/// Updates every TA signal for one market from the current `TapeState` snapshot.
fn process(ta: &mut TaState, tape: &TapeState) {
    // No price yet → nothing to compute.
    if tape.close <= dec!(0) {
        return;
    }

    let close = tape.close;
    let is_first = ta.ticks == dec!(0);
    ta.ticks += dec!(1);

    // --- EMAs (seed with first close, then standard update) ---
    let alpha_fast = ema_alpha(FAST_PERIOD);
    let alpha_slow = ema_alpha(SLOW_PERIOD);
    let alpha_signal = ema_alpha(SIGNAL_PERIOD);
    let alpha_bb = ema_alpha(BB_PERIOD);

    if is_first {
        ta.ema_fast = close;
        ta.ema_slow = close;
        ta.bb_mid = close;
        ta.prev_close = close;
        ta.prev_high = tape.high;
        ta.prev_low = tape.low;
    } else {
        ta.ema_fast += alpha_fast * (close - ta.ema_fast);
        ta.ema_slow += alpha_slow * (close - ta.ema_slow);
        ta.bb_mid += alpha_bb * (close - ta.bb_mid);
    }

    // --- MACD ---
    ta.macd = ta.ema_fast - ta.ema_slow;
    if is_first {
        ta.macd_signal = ta.macd;
    } else {
        ta.macd_signal += alpha_signal * (ta.macd - ta.macd_signal);
    }
    ta.macd_histogram = ta.macd - ta.macd_signal;

    // --- RSI (Wilder: alpha = 1/N) ---
    let rsi_alpha = dec!(1) / Decimal::from(RSI_PERIOD);
    let delta = close - ta.prev_close;
    let (gain, loss) = if delta > dec!(0) {
        (delta, dec!(0))
    } else {
        (dec!(0), -delta)
    };
    ta.avg_gain += rsi_alpha * (gain - ta.avg_gain);
    ta.avg_loss += rsi_alpha * (loss - ta.avg_loss);
    ta.rsi = if ta.avg_loss > dec!(0) {
        dec!(100) - dec!(100) / (dec!(1) + ta.avg_gain / ta.avg_loss)
    } else if ta.avg_gain > dec!(0) {
        dec!(100)
    } else {
        dec!(50)
    };

    // --- Bollinger Bands (EWMA variance around bb_mid) ---
    let dev = close - ta.bb_mid;
    let var_update = dev * dev;
    let prev_var = ta.stddev * ta.stddev;
    let new_var = prev_var + alpha_bb * (var_update - prev_var);
    ta.stddev = new_var.sqrt().unwrap_or(dec!(0));
    ta.bb_upper = ta.bb_mid + BB_K * ta.stddev;
    ta.bb_lower = ta.bb_mid - BB_K * ta.stddev;

    // --- ATR (Wilder, alpha = 1/N) ---
    // `price_tape` reports running highs/lows since start, so we use their
    // delta against the previous snapshot to approximate per-bar high/low.
    let bar_high = if tape.high > ta.prev_high {
        tape.high
    } else {
        close.max(ta.prev_close)
    };
    let bar_low = if tape.low > dec!(0) && (ta.prev_low == dec!(0) || tape.low < ta.prev_low) {
        tape.low
    } else {
        close.min(ta.prev_close)
    };
    let tr_a = bar_high - bar_low;
    let tr_b = (bar_high - ta.prev_close).abs();
    let tr_c = (bar_low - ta.prev_close).abs();
    let true_range = tr_a.max(tr_b).max(tr_c);
    let atr_alpha = dec!(1) / Decimal::from(ATR_PERIOD);
    if is_first {
        ta.atr = true_range;
    } else {
        ta.atr += atr_alpha * (true_range - ta.atr);
    }

    // --- Roll deltas ---
    ta.prev_close = close;
    ta.prev_high = tape.high;
    ta.prev_low = tape.low;
}

impl_guest_from_plugin!(TaClassic, "ta_classic");

export!(TaClassic with_types_in strategy_api::bindings);
