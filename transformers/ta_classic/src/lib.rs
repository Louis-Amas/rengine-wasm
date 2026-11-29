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


#[derive(Clone, Debug, Deserialize)]
pub struct Config {


    #[serde(default)]
    pub markets: Vec<String>,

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


#[derive(Clone, Debug, Default, FromIndicators)]
#[indicator(prefix = "pt_")]
pub struct TapeState {
    pub close: Decimal,
    pub high: Decimal,
    pub low: Decimal,
}


fn ema_alpha(period: u32) -> Decimal {
    dec!(2) / Decimal::from(period + 1)
}


const FAST_PERIOD: u32 = 12;

const SLOW_PERIOD: u32 = 26;

const SIGNAL_PERIOD: u32 = 9;

const RSI_PERIOD: u32 = 14;

const BB_PERIOD: u32 = 20;

const BB_K: Decimal = dec!(2);

const ATR_PERIOD: u32 = 14;


#[derive(Clone, Debug, Default, BorshSerialize, BorshDeserialize, ToIndicators)]
#[indicator(prefix = "tc_")]
pub struct TaState {


    pub ema_fast: Decimal,

    pub ema_slow: Decimal,


    pub macd: Decimal,

    pub macd_signal: Decimal,

    pub macd_histogram: Decimal,


    pub rsi: Decimal,

    pub avg_gain: Decimal,

    pub avg_loss: Decimal,


    pub bb_mid: Decimal,

    pub stddev: Decimal,

    pub bb_upper: Decimal,

    pub bb_lower: Decimal,


    pub atr: Decimal,


    pub prev_close: Decimal,

    pub prev_high: Decimal,

    pub prev_low: Decimal,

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


fn process(ta: &mut TaState, tape: &TapeState) {

    if tape.close <= dec!(0) {
        return;
    }

    let close = tape.close;
    let is_first = ta.ticks == dec!(0);
    ta.ticks += dec!(1);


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


    ta.macd = ta.ema_fast - ta.ema_slow;
    if is_first {
        ta.macd_signal = ta.macd;
    } else {
        ta.macd_signal += alpha_signal * (ta.macd - ta.macd_signal);
    }
    ta.macd_histogram = ta.macd - ta.macd_signal;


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


    let dev = close - ta.bb_mid;
    let var_update = dev * dev;
    let prev_var = ta.stddev * ta.stddev;
    let new_var = prev_var + alpha_bb * (var_update - prev_var);
    ta.stddev = new_var.sqrt().unwrap_or(dec!(0));
    ta.bb_upper = ta.bb_mid + BB_K * ta.stddev;
    ta.bb_lower = ta.bb_mid - BB_K * ta.stddev;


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


    ta.prev_close = close;
    ta.prev_high = tape.high;
    ta.prev_low = tape.low;
}

impl_guest_from_plugin!(TaClassic, "ta_classic");

export!(TaClassic with_types_in strategy_api::bindings);
