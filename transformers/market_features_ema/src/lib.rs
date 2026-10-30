//! **Market Features EMA Transformer** — exponential smoothing of tick-level microstructure.
//!
//! Reads `mf_{market_id}_{field}` indicators produced by `market_features`, computes
//! deltas, and emits EMA-smoothed variants. Driven by a TOML config whose shape is
//! [`Config`]; must agree with the producer's market list.
//!
//! # Example config
//!
//! ```toml
//! markets = ["hyperliquid|eth/usd-perp"]
//! interval_secs = 60
//! alpha = "0.01"
//! ```

use anyhow::Result;
use borsh::{BorshDeserialize, BorshSerialize};
use rengine_macros::{FromIndicators, ToIndicators};
use rengine_types::{ExecutionRequest, StateUpdateKey, StrategyConfiguration};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::{collections::HashSet, time::Duration};
use strategy_api::{export, impl_guest_from_plugin, Plugin};

struct EmaVolume;

/// Runtime configuration — supplied as TOML at init time.
///
/// ```toml
/// markets = ["hyperliquid|eth/usd-perp"]
/// interval_secs = 60
/// alpha = "0.01"
/// ```
#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// Instruments to compute EMAs for. MUST match the producer transformer's
    /// (`market_features`) market list or the `from_indicators_with_market`
    /// reads will return zeros.
    #[serde(default)]
    pub markets: Vec<String>,
    /// Timer interval in seconds between EMA updates.
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    /// EMA smoothing factor in [0, 1]. Higher = reacts faster.
    #[serde(default = "default_alpha")]
    pub alpha: Decimal,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            markets: Vec::new(),
            interval_secs: default_interval_secs(),
            alpha: default_alpha(),
        }
    }
}

const fn default_interval_secs() -> u64 {
    60
}
fn default_alpha() -> Decimal {
    dec!(0.01)
}

/// Duplicated shape of the producer's `MarketState` — we only need the fields
/// the EMA reads back via indicators. Kept identical so `FromIndicators` emits
/// the same key set.
#[derive(Clone, Debug, Default, FromIndicators)]
#[indicator(prefix = "mf_")]
pub struct MarketState {
    pub volume: Decimal,
    pub log_return: Decimal,
    pub last_price: Decimal,
    pub last_event_time: Decimal,
    pub micro_cluster_count: Decimal,
    pub micro_cluster_log: Decimal,
    pub micro_cluster_size: Decimal,
    pub micro_cluster_volume: Decimal,
    pub micro_cluster_geom: Decimal,
    pub micro_cluster_geom_sq: Decimal,
    pub slippage: Decimal,
    pub slippage_sq: Decimal,
    pub antiselek: Decimal,
    pub micro_liquidity: Decimal,
    pub micro_price_hot: Decimal,
    pub micro_price_warm: Decimal,
    pub micro_price_cold: Decimal,
    pub micro_price_hot_variance: Decimal,
    pub micro_price_warm_variance: Decimal,
    pub micro_price_cold_variance: Decimal,
    pub mean_reversion_hot: Decimal,
    pub mean_reversion_warm: Decimal,
    pub mean_reversion_cold: Decimal,
    pub mean_reversion: Decimal,
    pub pnl_hot: Decimal,
    pub pnl_warm: Decimal,
    pub pnl_cold: Decimal,
    pub variation: Decimal,
    pub variance: Decimal,
    pub skew: Decimal,
    pub size_up: Decimal,
    pub size_dw: Decimal,
    pub flow_up: Decimal,
    pub flow_dw: Decimal,
    pub var_up: Decimal,
    pub var_dw: Decimal,
    pub trade_flow: Decimal,
    pub smile: Decimal,
    pub volume_retail: Decimal,
    pub trade_flow_retail: Decimal,
    pub volume_retail_up: Decimal,
    pub volume_retail_down: Decimal,
    pub spread: Decimal,
    pub liquidity_imp: Decimal,
    pub liquidity_imbalance: Decimal,
    pub liquidity_real: Decimal,
    pub liq_up: Decimal,
    pub liq_dw: Decimal,
}

/// Per-market EMA state. Holds `*_last` snapshots to compute deltas,
/// `*_delta` outputs, `*_ema` smoothed values, and derived ratios.
#[derive(Clone, Debug, Default, BorshSerialize, BorshDeserialize, ToIndicators)]
#[indicator(prefix = "mf_")]
pub struct MarketEmaState {
    pub micro_cluster_count_last: Decimal,
    pub log_return_last: Decimal,
    pub variation_last: Decimal,
    pub variance_last: Decimal,
    pub variance_felt_last: Decimal,
    pub skew_last: Decimal,
    pub volume_last: Decimal,
    pub volume_retail_last: Decimal,
    pub volume_retail_up_last: Decimal,
    pub volume_retail_down_last: Decimal,
    pub antiselek_last: Decimal,
    pub slippage_last: Decimal,
    pub slippage_sq_last: Decimal,
    pub micro_price_hot_variance_last: Decimal,
    pub micro_price_warm_variance_last: Decimal,
    pub micro_price_cold_variance_last: Decimal,
    pub mean_reversion_last: Decimal,
    pub mean_reversion_hot_last: Decimal,
    pub mean_reversion_warm_last: Decimal,
    pub mean_reversion_cold_last: Decimal,
    pub pnl_hot_last: Decimal,
    pub pnl_warm_last: Decimal,
    pub pnl_cold_last: Decimal,
    pub size_up_last: Decimal,
    pub size_dw_last: Decimal,
    pub flow_up_last: Decimal,
    pub flow_dw_last: Decimal,
    pub var_up_last: Decimal,
    pub var_dw_last: Decimal,

    pub micro_cluster_count_delta: Decimal,
    pub log_return_delta: Decimal,
    pub volume_delta: Decimal,
    pub variance_delta: Decimal,
    pub variation_delta: Decimal,

    pub micro_cluster_count_ema: Decimal,
    pub log_return_ema: Decimal,
    pub variance_ema: Decimal,
    pub variance_felt_ema: Decimal,
    pub variance2_ema: Decimal,
    pub variation_ema: Decimal,
    pub skew_ema: Decimal,
    pub volume_ema: Decimal,
    pub volume_retail_ema: Decimal,
    pub volume_retail_up_ema: Decimal,
    pub volume_retail_down_ema: Decimal,
    pub trade_flow_ema: Decimal,
    pub trade_flow_retail_ema: Decimal,
    pub slippage_ema: Decimal,
    pub slippage_sq_ema: Decimal,
    pub antiselek_ema: Decimal,
    pub micro_price_hot_variance_ema: Decimal,
    pub micro_price_warm_variance_ema: Decimal,
    pub micro_price_cold_variance_ema: Decimal,
    pub mean_reversion_ema: Decimal,
    pub mean_reversion_hot_ema: Decimal,
    pub mean_reversion_warm_ema: Decimal,
    pub mean_reversion_cold_ema: Decimal,
    pub pnl_hot_ema: Decimal,
    pub pnl_warm_ema: Decimal,
    pub pnl_cold_ema: Decimal,
    pub flow_up_ema: Decimal,
    pub flow_dw_ema: Decimal,
    pub size_up_ema: Decimal,
    pub size_dw_ema: Decimal,
    pub var_up_ema: Decimal,
    pub var_dw_ema: Decimal,
    pub liquidity_imp_ema: Decimal,
    pub liquidity_imbalance_ema: Decimal,
    pub power_ema: Decimal,
    pub power2_ema: Decimal,

    pub liquidity_real_ema: Decimal,
    pub liq_up_ema: Decimal,
    pub liq_dw_ema: Decimal,
    pub momentum_ema: Decimal,
    pub q_pnl_ema: Decimal,
    pub q_pnl2_ema: Decimal,
    pub q_perf_ema: Decimal,
    pub smile_ema: Decimal,

    pub liquidity_real_sq_ema: Decimal,
    pub liq_spread_ema: Decimal,
    pub liq_ratio_ema: Decimal,
    pub liq_total_ema: Decimal,
    pub volume_variance_ratio_ema: Decimal,
}

#[derive(Default, BorshSerialize, BorshDeserialize)]
pub struct State {
    pub markets: Vec<MarketEmaState>,
}

fn market_id(instrument: &str) -> String {
    instrument.replace(|c| "|/-".contains(c), "_")
}

impl Plugin for EmaVolume {
    type Config = Config;
    type State = State;

    fn init(config: &Self::Config) -> StrategyConfiguration {
        let mut keys = HashSet::new();
        keys.insert(StateUpdateKey::Timer {
            interval: Duration::from_secs(config.interval_secs.max(1)),
        });
        // Markets are consumed during execute; no extra trigger keys needed.
        let _ = &config.markets;
        StrategyConfiguration {
            triggers_keys: keys,
            cooldown: None,
        }
    }

    fn execute(
        config: &Self::Config,
        state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {
        if config.alpha < Decimal::ZERO || config.alpha > Decimal::ONE {
            return Err("market_features_ema alpha must be between 0 and 1".into());
        }
        if state.markets.len() != config.markets.len() {
            state
                .markets
                .resize_with(config.markets.len(), Default::default);
        }

        let mut requests = Vec::new();
        for (idx, instrument) in config.markets.iter().enumerate() {
            let market_id = market_id(instrument);
            let mf = MarketState::from_indicators_with_market(&market_id);
            let ema_state = &mut state.markets[idx];
            process_ema(ema_state, &mf, config.alpha);
            requests.extend(ema_state.indicators_with_market(&market_id));
        }

        Ok(requests)
    }
}

/// Updates all EMA fields for a single instrument. See the producer transformer
/// for the physical meaning of each `*_delta` / `*_ema` field.
fn process_ema(state: &mut MarketEmaState, mf: &MarketState, alpha: Decimal) {
    // Keep zero observations zero. Artificial variance seeds decay toward zero
    // during flat-price trading, creating enormous liquidity ratios from volume
    // even though no price variance has ever been observed.
    state.micro_cluster_count_delta = mf.micro_cluster_count - state.micro_cluster_count_last;
    state.log_return_delta = mf.log_return - state.log_return_last;
    state.variation_delta = mf.variation - state.variation_last;
    state.variance_delta = mf.variance - state.variance_last;
    let variance_felt_delta = dec!(0) - state.variance_felt_last;
    let skew_delta = mf.skew - state.skew_last;
    state.volume_delta = mf.volume - state.volume_last;
    let volume_retail_delta = mf.volume_retail - state.volume_retail_last;
    let volume_retail_up_delta = mf.volume_retail_up - state.volume_retail_up_last;
    let volume_retail_down_delta = mf.volume_retail_down - state.volume_retail_down_last;
    let antiselek_delta = mf.antiselek - state.antiselek_last;
    let slippage_delta = mf.slippage - state.slippage_last;
    let slippage_sq_delta = mf.slippage_sq - state.slippage_sq_last;
    let micro_price_hot_variance_delta =
        mf.micro_price_hot_variance - state.micro_price_hot_variance_last;
    let micro_price_warm_variance_delta =
        mf.micro_price_warm_variance - state.micro_price_warm_variance_last;
    let micro_price_cold_variance_delta =
        mf.micro_price_cold_variance - state.micro_price_cold_variance_last;
    let mean_reversion_delta = mf.mean_reversion - state.mean_reversion_last;
    let mean_reversion_hot_delta = mf.mean_reversion_hot - state.mean_reversion_hot_last;
    let mean_reversion_warm_delta = mf.mean_reversion_warm - state.mean_reversion_warm_last;
    let mean_reversion_cold_delta = mf.mean_reversion_cold - state.mean_reversion_cold_last;
    let pnl_hot_delta = mf.pnl_hot - state.pnl_hot_last;
    let pnl_warm_delta = mf.pnl_warm - state.pnl_warm_last;
    let pnl_cold_delta = mf.pnl_cold - state.pnl_cold_last;

    let flow_up_delta = mf.flow_up - state.flow_up_last;
    let flow_dw_delta = mf.flow_dw - state.flow_dw_last;
    let size_up_delta = mf.size_up - state.size_up_last;
    let size_dw_delta = mf.size_dw - state.size_dw_last;
    let var_up_delta = mf.var_up - state.var_up_last;
    let var_dw_delta = mf.var_dw - state.var_dw_last;

    state.micro_cluster_count_ema +=
        alpha * (state.micro_cluster_count_delta - state.micro_cluster_count_ema);
    state.log_return_ema += alpha * (state.log_return_delta - state.log_return_ema);
    state.variance_ema += alpha * (state.variance_delta - state.variance_ema);
    state.variance_felt_ema += alpha * (variance_felt_delta - state.variance_felt_ema);
    state.variance2_ema +=
        alpha * (state.log_return_delta * state.log_return_delta - state.variance2_ema);
    state.variation_ema += alpha * (state.variation_delta - state.variation_ema);
    state.skew_ema += alpha * (skew_delta - state.skew_ema);

    state.volume_ema += alpha * (state.volume_delta - state.volume_ema);
    state.volume_retail_ema += alpha * (volume_retail_delta - state.volume_retail_ema);
    state.volume_retail_up_ema += alpha * (volume_retail_up_delta - state.volume_retail_up_ema);
    state.volume_retail_down_ema +=
        alpha * (volume_retail_down_delta - state.volume_retail_down_ema);

    state.trade_flow_ema += alpha * (mf.trade_flow - state.trade_flow_ema);
    state.trade_flow_retail_ema += alpha * (mf.trade_flow_retail - state.trade_flow_retail_ema);

    state.slippage_ema += alpha * (slippage_delta - state.slippage_ema);
    state.slippage_sq_ema += alpha * (slippage_sq_delta - state.slippage_sq_ema);
    state.antiselek_ema += alpha * (antiselek_delta - state.antiselek_ema);

    state.micro_price_hot_variance_ema +=
        alpha * (micro_price_hot_variance_delta - state.micro_price_hot_variance_ema);
    state.micro_price_warm_variance_ema +=
        alpha * (micro_price_warm_variance_delta - state.micro_price_warm_variance_ema);
    state.micro_price_cold_variance_ema +=
        alpha * (micro_price_cold_variance_delta - state.micro_price_cold_variance_ema);
    state.mean_reversion_ema += alpha * (mean_reversion_delta - state.mean_reversion_ema);
    state.mean_reversion_hot_ema +=
        alpha * (mean_reversion_hot_delta - state.mean_reversion_hot_ema);
    state.mean_reversion_warm_ema +=
        alpha * (mean_reversion_warm_delta - state.mean_reversion_warm_ema);
    state.mean_reversion_cold_ema +=
        alpha * (mean_reversion_cold_delta - state.mean_reversion_cold_ema);
    state.pnl_hot_ema += alpha * (pnl_hot_delta - state.pnl_hot_ema);
    state.pnl_warm_ema += alpha * (pnl_warm_delta - state.pnl_warm_ema);
    state.pnl_cold_ema += alpha * (pnl_cold_delta - state.pnl_cold_ema);

    state.flow_up_ema += alpha * (flow_up_delta - state.flow_up_ema);
    state.flow_dw_ema += alpha * (flow_dw_delta - state.flow_dw_ema);
    state.size_up_ema += alpha * (size_up_delta - state.size_up_ema);
    state.size_dw_ema += alpha * (size_dw_delta - state.size_dw_ema);
    state.var_up_ema += alpha * (var_up_delta - state.var_up_ema);
    state.var_dw_ema += alpha * (var_dw_delta - state.var_dw_ema);

    state.liquidity_real_ema = ratio_or_zero(state.volume_ema, state.variance_ema);
    state.liq_up_ema = ratio_or_zero(state.flow_up_ema, state.var_up_ema);
    state.liq_dw_ema = ratio_or_zero(state.flow_dw_ema, state.var_dw_ema);
    state.momentum_ema = ratio_or_zero(state.variance2_ema, state.variance_ema);

    let slip = ratio_or_zero(state.slippage_ema, state.variation_ema);
    if slip < dec!(1) {
        state.power_ema = slip / (dec!(1) - slip);
    }

    let slip_sq = ratio_or_zero(state.slippage_sq_ema, state.variance_ema);
    if slip_sq < dec!(1) {
        state.power2_ema = dec!(2) * slip_sq / (dec!(1) - slip_sq);
    }

    state.q_pnl_ema = dec!(0.00005) * state.volume_ema
        - state.liquidity_real_ema * state.skew_ema / (state.power_ema + dec!(1));
    state.q_pnl2_ema =
        state.volume_ema * (dec!(0.00005) - state.variation_ema / (state.power_ema + dec!(1)));
    state.q_perf_ema = if state.volume_ema > dec!(0) {
        state.q_pnl_ema / state.volume_ema
    } else {
        dec!(0)
    };

    state.liquidity_imp_ema += alpha * (mf.liquidity_imp - state.liquidity_imp_ema);
    state.liquidity_imbalance_ema +=
        alpha * (mf.liquidity_imbalance - state.liquidity_imbalance_ema);

    state.smile_ema = state.var_up_ema - state.var_dw_ema;

    // Even a representable ratio can have an unrepresentable square. Zero is
    // the existing unavailable-ratio sentinel; do not publish a stale or capped
    // square as if it were a valid observation, or trap the whole component.
    state.liquidity_real_sq_ema = state
        .liquidity_real_ema
        .checked_mul(state.liquidity_real_ema)
        .map(|square| state.liquidity_real_sq_ema + alpha * (square - state.liquidity_real_sq_ema))
        .unwrap_or_default();

    state.liq_spread_ema = state.liq_up_ema - state.liq_dw_ema;

    state.liq_ratio_ema = if state.liq_dw_ema > dec!(0) {
        ratio_or_zero(state.liq_up_ema, state.liq_dw_ema)
    } else if state.liq_up_ema > dec!(0) {
        dec!(100)
    } else {
        dec!(1)
    };

    state.liq_total_ema = state
        .liq_up_ema
        .checked_add(state.liq_dw_ema)
        .unwrap_or_default();

    state.volume_variance_ratio_ema = state
        .volume_ema
        .checked_mul(state.volume_ema)
        .map(|square| ratio_or_zero(square, state.variance_ema))
        .unwrap_or_default();

    state.micro_cluster_count_last = mf.micro_cluster_count;
    state.log_return_last = mf.log_return;
    state.variation_last = mf.variation;
    state.variance_last = mf.variance;
    state.variance_felt_last = dec!(0);
    state.skew_last = mf.skew;
    state.volume_last = mf.volume;
    state.volume_retail_last = mf.volume_retail;
    state.volume_retail_up_last = mf.volume_retail_up;
    state.volume_retail_down_last = mf.volume_retail_down;
    state.antiselek_last = mf.antiselek;
    state.slippage_last = mf.slippage;
    state.slippage_sq_last = mf.slippage_sq;
    state.micro_price_hot_variance_last = mf.micro_price_hot_variance;
    state.micro_price_warm_variance_last = mf.micro_price_warm_variance;
    state.micro_price_cold_variance_last = mf.micro_price_cold_variance;
    state.mean_reversion_last = mf.mean_reversion;
    state.mean_reversion_hot_last = mf.mean_reversion_hot;
    state.mean_reversion_warm_last = mf.mean_reversion_warm;
    state.mean_reversion_cold_last = mf.mean_reversion_cold;
    state.pnl_hot_last = mf.pnl_hot;
    state.pnl_warm_last = mf.pnl_warm;
    state.pnl_cold_last = mf.pnl_cold;
    state.size_up_last = mf.size_up;
    state.size_dw_last = mf.size_dw;
    state.flow_up_last = mf.flow_up;
    state.flow_dw_last = mf.flow_dw;
    state.var_up_last = mf.var_up;
    state.var_dw_last = mf.var_dw;
}

/// Derived ratios use zero when unavailable (nonpositive denominator or a
/// quotient outside Decimal's range), rather than aborting all market updates.
fn ratio_or_zero(numerator: Decimal, denominator: Decimal) -> Decimal {
    if denominator > Decimal::ZERO {
        numerator.checked_div(denominator).unwrap_or_default()
    } else {
        Decimal::ZERO
    }
}

impl_guest_from_plugin!(EmaVolume, "market_features_ema");

export!(EmaVolume with_types_in strategy_api::bindings);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_price_volume_does_not_overflow_liquidity_square() {
        // TSLA's persisted indicators immediately before the 2026-10-29
        // 16:29:24 UTC trap. Variance was zero in the producer; the EMA's
        // artificial 1e-10 seed had decayed for 17 ticks at alpha = 0.2.
        let mut state = MarketEmaState {
            volume_last: dec!(8188.86894),
            volume_ema: dec!(383.4425241894912),
            variance_ema: dec!(0.000000000002251799813685248),
            ..Default::default()
        };
        let mf = MarketState {
            volume: dec!(9239.26934),
            ..Default::default()
        };
        process_ema(&mut state, &mf, dec!(0.2));
        assert_eq!(state.volume_ema, dec!(516.83409935159296));
        assert!(state.liquidity_real_ema > dec!(280000000000000));
        assert_eq!(state.liquidity_real_sq_ema, Decimal::ZERO);
        assert_eq!(state.volume_last, mf.volume);

        let outputs = state.indicators_with_market("mock_exchange_tsla_usdc_perp");
        assert!(outputs.contains(&ExecutionRequest::SetIndicator(
            "mf_mock_exchange_tsla_usdc_perp_volume_ema".into(),
            dec!(516.83409935159296),
        )));
        assert!(outputs.contains(&ExecutionRequest::SetIndicator(
            "mf_mock_exchange_tsla_usdc_perp_liquidity_real_sq_ema".into(),
            Decimal::ZERO,
        )));

        // A later non-flat observation must resume normal calculations.
        let mf = MarketState {
            volume: mf.volume + dec!(100),
            variance: dec!(0.01),
            ..Default::default()
        };
        process_ema(&mut state, &mf, dec!(0.2));
        assert!(state.liquidity_real_sq_ema > Decimal::ZERO);
        assert_eq!(state.variance_last, mf.variance);
    }

    #[test]
    fn flat_price_trading_and_idle_ticks_do_not_invent_variance() {
        for alpha in [Decimal::ZERO, dec!(0.2), Decimal::ONE] {
            let mut state = MarketEmaState::default();
            let mut mf = MarketState::default();
            for tick in 0..1000 {
                if tick % 2 == 0 {
                    mf.volume += dec!(1000);
                    mf.flow_up += dec!(400);
                    mf.flow_dw += dec!(600);
                }
                process_ema(&mut state, &mf, alpha);
                assert_eq!(state.variance_ema, Decimal::ZERO);
                assert_eq!(state.variation_ema, Decimal::ZERO);
                assert_eq!(state.slippage_ema, Decimal::ZERO);
                assert_eq!(state.liquidity_real_ema, Decimal::ZERO);
                assert_eq!(state.liquidity_real_sq_ema, Decimal::ZERO);
                assert_eq!(state.liq_up_ema, Decimal::ZERO);
                assert_eq!(state.liq_dw_ema, Decimal::ZERO);
                assert_eq!(state.volume_last, mf.volume);
            }
        }
    }

    #[test]
    fn real_variance_can_decay_without_trapping() {
        let mut state = MarketEmaState::default();
        let mut mf = MarketState {
            volume: dec!(1000),
            variance: dec!(0.00000001),
            var_up: dec!(0.000000005),
            var_dw: dec!(0.000000005),
            ..Default::default()
        };
        for _ in 0..1000 {
            process_ema(&mut state, &mf, dec!(0.2));
            mf.volume += dec!(1000);
            mf.flow_up += dec!(500);
            mf.flow_dw += dec!(500);
        }
        assert!(state.volume_ema > dec!(999));
    }

    #[test]
    fn ordinary_observations_preserve_ema_and_ratio_formulas() {
        let mut state = MarketEmaState::default();
        let mf = MarketState {
            volume: dec!(100),
            variance: dec!(0.01),
            variation: dec!(0.1),
            log_return: dec!(0.1),
            flow_up: dec!(60),
            flow_dw: dec!(40),
            var_up: dec!(0.006),
            var_dw: dec!(0.004),
            ..Default::default()
        };
        process_ema(&mut state, &mf, dec!(0.2));
        assert_eq!(state.volume_delta, dec!(100));
        assert_eq!(state.volume_ema, dec!(20));
        assert_eq!(state.variance_ema, dec!(0.002));
        assert_eq!(state.liquidity_real_ema, dec!(10000));
        assert_eq!(state.liquidity_real_sq_ema, dec!(20000000));
        assert_eq!(state.liq_ratio_ema, Decimal::ONE);
        assert_eq!(state.volume_variance_ratio_ema, dec!(200000));

        process_ema(&mut state, &mf, dec!(0.2));
        assert_eq!(state.volume_delta, Decimal::ZERO);
        assert_eq!(state.volume_ema, dec!(16));
        assert_eq!(state.liquidity_real_ema, dec!(10000));
        assert_eq!(state.liquidity_real_sq_ema, dec!(36000000));
    }

    #[test]
    fn producer_counter_reset_keeps_ratios_guarded_and_can_recover() {
        let mut state = MarketEmaState::default();
        let mf = MarketState {
            volume: dec!(100),
            variance: dec!(0.01),
            variation: dec!(0.1),
            slippage: dec!(0.05),
            ..Default::default()
        };
        process_ema(&mut state, &mf, dec!(0.2));
        process_ema(&mut state, &MarketState::default(), dec!(0.2));
        assert!(state.variance_ema < Decimal::ZERO);
        assert_eq!(state.liquidity_real_ema, Decimal::ZERO);
        assert_eq!(state.volume_variance_ratio_ema, Decimal::ZERO);
        assert_eq!(state.volume_last, Decimal::ZERO);
        process_ema(&mut state, &mf, dec!(0.2));
        assert!(state.liquidity_real_ema > Decimal::ZERO);
        assert_eq!(state.volume_last, mf.volume);
    }

    #[test]
    fn ratios_use_zero_for_unavailable_values() {
        assert_eq!(ratio_or_zero(dec!(10), Decimal::ZERO), Decimal::ZERO);
        assert_eq!(ratio_or_zero(dec!(10), dec!(-1)), Decimal::ZERO);
        assert_eq!(ratio_or_zero(dec!(10), dec!(1e-28)), Decimal::ZERO);
        assert_eq!(ratio_or_zero(dec!(-10), dec!(2)), dec!(-5));
        assert_eq!(ratio_or_zero(dec!(10), dec!(2)), dec!(5));
    }

    #[test]
    fn invalid_alpha_is_an_error_before_state_or_host_access() {
        for alpha in [dec!(-0.1), dec!(1.1)] {
            let config = Config {
                markets: vec!["mock-exchange|tsla/usdc-perp".into()],
                alpha,
                ..Default::default()
            };
            let mut state = State::default();
            assert_eq!(
                EmaVolume::execute(&config, &mut state).unwrap_err(),
                "market_features_ema alpha must be between 0 and 1"
            );
            assert!(state.markets.is_empty());
        }
    }
}
