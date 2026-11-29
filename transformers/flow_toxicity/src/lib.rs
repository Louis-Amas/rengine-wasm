use borsh::{BorshDeserialize, BorshSerialize};
use rengine_macros::ToIndicators;
use rengine_types::{
    ExecutionRequest, PublicTrade, Side, StateUpdateKey, StrategyConfiguration, VenueBookKey,
};
use rust_decimal::{Decimal, MathematicalOps};
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::collections::HashSet;
use strategy_api::{export, get_trade_flow, impl_guest_from_plugin, Plugin};

struct FlowToxicity;


#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {

    #[serde(default)]
    pub markets: Vec<String>,
}

fn market_id(instrument: &str) -> String {
    instrument.replace(|c| "|/-".contains(c), "_")
}


const ALPHA: Decimal = dec!(0.05);

const ALPHA_FAST: Decimal = dec!(0.1);

const ALPHA_SLOW: Decimal = dec!(0.01);


#[derive(Clone, Debug, Default, BorshSerialize, BorshDeserialize, ToIndicators)]
#[indicator(prefix = "ft_")]
pub struct FlowState {


    pub vpin: Decimal,


    pub kyle_lambda: Decimal,


    pub flow_autocorr: Decimal,

    pub flow_cross_ema: Decimal,

    pub flow_sq_ema: Decimal,


    pub large_trade_ratio: Decimal,

    pub avg_trade_size_ema: Decimal,


    pub trade_intensity: Decimal,


    pub signed_flow_fast: Decimal,


    pub signed_flow_slow: Decimal,


    pub flow_vol_corr: Decimal,

    pub abs_flow_ret_ema: Decimal,

    pub ret_sq_ema: Decimal,


    pub prev_flow: Decimal,

    pub prev_price: Decimal,
}


#[derive(Default, BorshSerialize, BorshDeserialize)]
pub struct State {
    pub markets: Vec<FlowState>,
}

impl Plugin for FlowToxicity {
    type Config = Config;
    type State = State;

    fn init(config: &Self::Config) -> StrategyConfiguration {
        let mut keys = HashSet::new();
        for instrument in &config.markets {
            if let Ok(key) = instrument.parse::<VenueBookKey>() {
                keys.insert(StateUpdateKey::SetTradeFlow(key));
            }
        }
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

        let all_trades = get_trade_flow().unwrap_or_default();
        let mut requests = Vec::new();

        for (idx, instrument) in config.markets.iter().enumerate() {
            let Ok(instrument_key) = instrument.parse::<VenueBookKey>() else {
                continue;
            };
            let mid = market_id(instrument);
            let flow_state = &mut state.markets[idx];

            if let Some(trades) = all_trades.get(&instrument_key) {
                if !trades.is_empty() {
                    process_flow(flow_state, trades);
                }
            }

            requests.extend(flow_state.indicators_with_market(&mid));
        }

        Ok(requests)
    }
}


fn process_flow(state: &mut FlowState, trades: &[PublicTrade]) {
    if trades.is_empty() {
        return;
    }


    let mut buy_vol = dec!(0);
    let mut sell_vol = dec!(0);
    let mut total_vol = dec!(0);
    let mut large_trade_vol = dec!(0);
    let mut last_price = dec!(0);
    let trade_count = Decimal::from(trades.len() as u64);

    for trade in trades {
        let vol = trade.size * trade.price;
        total_vol += vol;

        match trade.side {
            Side::Ask => buy_vol += vol,
            Side::Bid => sell_vol += vol,
        }


        if state.avg_trade_size_ema > dec!(0) && vol > dec!(2) * state.avg_trade_size_ema {
            large_trade_vol += vol;
        }

        last_price = trade.price;
    }

    if total_vol == dec!(0) {
        return;
    }

    let signed_flow = buy_vol - sell_vol;
    let avg_trade_size = total_vol / trade_count;


    state.avg_trade_size_ema += ALPHA * (avg_trade_size - state.avg_trade_size_ema);


    let imbalance = (buy_vol - sell_vol).abs() / total_vol;
    state.vpin += ALPHA * (imbalance - state.vpin);


    let price_return = if state.prev_price > dec!(0) && last_price > dec!(0) {
        (last_price / state.prev_price)
            .checked_ln()
            .unwrap_or(dec!(0))
    } else {
        dec!(0)
    };

    let signed_flow_abs = signed_flow.abs();
    if signed_flow_abs > dec!(0) {
        let lambda_sample = price_return.abs() / signed_flow_abs;
        state.kyle_lambda += ALPHA * (lambda_sample - state.kyle_lambda);
    }


    let cross = signed_flow * state.prev_flow;
    state.flow_cross_ema += ALPHA * (cross - state.flow_cross_ema);
    state.flow_sq_ema += ALPHA * (signed_flow * signed_flow - state.flow_sq_ema);
    state.flow_autocorr = if state.flow_sq_ema > dec!(0) {
        state.flow_cross_ema / state.flow_sq_ema
    } else {
        dec!(0)
    };


    let large_ratio = large_trade_vol / total_vol;
    state.large_trade_ratio += ALPHA * (large_ratio - state.large_trade_ratio);


    state.trade_intensity += ALPHA * (trade_count - state.trade_intensity);


    state.signed_flow_fast += ALPHA_FAST * (signed_flow - state.signed_flow_fast);
    state.signed_flow_slow += ALPHA_SLOW * (signed_flow - state.signed_flow_slow);


    let abs_flow_ret = signed_flow_abs * price_return.abs();
    state.abs_flow_ret_ema += ALPHA * (abs_flow_ret - state.abs_flow_ret_ema);
    state.ret_sq_ema += ALPHA * (price_return * price_return - state.ret_sq_ema);

    let denom_sq = state.flow_sq_ema * state.ret_sq_ema;
    state.flow_vol_corr = if denom_sq > dec!(0) {
        if let Some(denom) = denom_sq.sqrt() {
            state.abs_flow_ret_ema / denom
        } else {
            dec!(0)
        }
    } else {
        dec!(0)
    };


    state.prev_flow = signed_flow;
    state.prev_price = last_price;
}

impl_guest_from_plugin!(FlowToxicity, "flow_toxicity");

export!(FlowToxicity with_types_in strategy_api::bindings);
