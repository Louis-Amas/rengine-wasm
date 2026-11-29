use borsh::{BorshDeserialize, BorshSerialize};
use rengine_macros::{FromIndicators, ToIndicators};
use rengine_types::{ExecutionRequest, StateUpdateKey, StrategyConfiguration};
use rust_decimal::{Decimal, MathematicalOps};
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::{collections::HashSet, time::Duration};
use strategy_api::{export, impl_guest_from_plugin, Plugin};

struct MomentumRegime;


#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {


    #[serde(default)]
    pub markets: Vec<String>,
}

fn market_id(instrument: &str) -> String {
    instrument.replace(|c| "|/-".contains(c), "_")
}


#[derive(Clone, Debug, Default, FromIndicators)]
#[indicator(prefix = "mf_")]
pub struct MarketState {
    pub log_return: Decimal,
    pub volume: Decimal,
}


const ALPHA_FAST: Decimal = dec!(0.1);

const ALPHA_MEDIUM: Decimal = dec!(0.01);

const ALPHA_SLOW: Decimal = dec!(0.001);


#[derive(Clone, Debug, Default, BorshSerialize, BorshDeserialize, ToIndicators)]
#[indicator(prefix = "mr_")]
pub struct MomentumState {


    pub return_fast: Decimal,

    pub return_medium: Decimal,

    pub return_slow: Decimal,


    pub volume_fast: Decimal,

    pub volume_medium: Decimal,

    pub volume_slow: Decimal,


    pub rsi_fast: Decimal,

    pub rsi_medium: Decimal,

    pub rsi_slow: Decimal,


    pub avg_gain_fast: Decimal,

    pub avg_loss_fast: Decimal,

    pub avg_gain_medium: Decimal,

    pub avg_loss_medium: Decimal,

    pub avg_gain_slow: Decimal,

    pub avg_loss_slow: Decimal,


    pub macd: Decimal,

    pub macd_signal: Decimal,


    pub macd_histogram: Decimal,


    pub vol_fast: Decimal,

    pub vol_medium: Decimal,

    pub vol_slow: Decimal,


    pub vol_of_vol: Decimal,

    pub prev_vol_fast: Decimal,


    pub vol_term_structure: Decimal,


    pub trend_strength: Decimal,


    pub prev_log_return: Decimal,

    pub prev_volume: Decimal,
}


#[derive(Default, BorshSerialize, BorshDeserialize)]
pub struct State {
    pub markets: Vec<MomentumState>,
}


const RSI_ALPHA_FAST: Decimal = dec!(0.1);
const RSI_ALPHA_MEDIUM: Decimal = dec!(0.04);
const RSI_ALPHA_SLOW: Decimal = dec!(0.01);

impl Plugin for MomentumRegime {
    type Config = Config;
    type State = State;

    fn init(_config: &Self::Config) -> StrategyConfiguration {
        let mut keys = HashSet::new();
        keys.insert(StateUpdateKey::Timer {
            interval: Duration::from_secs(60),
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
            let mf = MarketState::from_indicators_with_market(&mid);
            let momentum = &mut state.markets[idx];
            process_momentum(momentum, &mf);
            requests.extend(momentum.indicators_with_market(&mid));
        }

        Ok(requests)
    }
}


fn process_momentum(state: &mut MomentumState, mf: &MarketState) {

    let log_return_delta = mf.log_return - state.prev_log_return;
    let volume_delta = mf.volume - state.prev_volume;


    state.return_fast += ALPHA_FAST * (log_return_delta - state.return_fast);
    state.return_medium += ALPHA_MEDIUM * (log_return_delta - state.return_medium);
    state.return_slow += ALPHA_SLOW * (log_return_delta - state.return_slow);


    state.volume_fast += ALPHA_FAST * (volume_delta - state.volume_fast);
    state.volume_medium += ALPHA_MEDIUM * (volume_delta - state.volume_medium);
    state.volume_slow += ALPHA_SLOW * (volume_delta - state.volume_slow);


    let gain = if log_return_delta > dec!(0) {
        log_return_delta
    } else {
        dec!(0)
    };
    let loss = if log_return_delta < dec!(0) {
        -log_return_delta
    } else {
        dec!(0)
    };


    state.avg_gain_fast += RSI_ALPHA_FAST * (gain - state.avg_gain_fast);
    state.avg_loss_fast += RSI_ALPHA_FAST * (loss - state.avg_loss_fast);
    state.rsi_fast = compute_rsi(state.avg_gain_fast, state.avg_loss_fast);


    state.avg_gain_medium += RSI_ALPHA_MEDIUM * (gain - state.avg_gain_medium);
    state.avg_loss_medium += RSI_ALPHA_MEDIUM * (loss - state.avg_loss_medium);
    state.rsi_medium = compute_rsi(state.avg_gain_medium, state.avg_loss_medium);


    state.avg_gain_slow += RSI_ALPHA_SLOW * (gain - state.avg_gain_slow);
    state.avg_loss_slow += RSI_ALPHA_SLOW * (loss - state.avg_loss_slow);
    state.rsi_slow = compute_rsi(state.avg_gain_slow, state.avg_loss_slow);


    state.macd = state.return_fast - state.return_slow;
    state.macd_signal += ALPHA_FAST * (state.macd - state.macd_signal);
    state.macd_histogram = state.macd - state.macd_signal;


    let return_sq = log_return_delta * log_return_delta;
    state.vol_fast += ALPHA_FAST * (return_sq - state.vol_fast);
    state.vol_medium += ALPHA_MEDIUM * (return_sq - state.vol_medium);
    state.vol_slow += ALPHA_SLOW * (return_sq - state.vol_slow);


    let vol_change = (state.vol_fast - state.prev_vol_fast).abs();
    state.vol_of_vol += ALPHA_MEDIUM * (vol_change - state.vol_of_vol);
    state.prev_vol_fast = state.vol_fast;


    let short_vol = state.vol_fast.sqrt().unwrap_or(dec!(0));
    let long_vol = state.vol_slow.sqrt().unwrap_or(dec!(0));
    state.vol_term_structure = if long_vol > dec!(0) {
        short_vol / long_vol
    } else {
        dec!(1)
    };


    state.trend_strength = if let Some(vol_med_sqrt) = state.vol_medium.sqrt() {
        if vol_med_sqrt > dec!(0) {
            state.return_medium.abs() / vol_med_sqrt
        } else {
            dec!(0)
        }
    } else {
        dec!(0)
    };


    state.prev_log_return = mf.log_return;
    state.prev_volume = mf.volume;
}


fn compute_rsi(avg_gain: Decimal, avg_loss: Decimal) -> Decimal {
    if avg_loss > dec!(0) {
        dec!(100) - dec!(100) / (dec!(1) + avg_gain / avg_loss)
    } else if avg_gain > dec!(0) {
        dec!(100)
    } else {
        dec!(50)
    }
}

impl_guest_from_plugin!(MomentumRegime, "momentum_regime");

export!(MomentumRegime with_types_in strategy_api::bindings);
