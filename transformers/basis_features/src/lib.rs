use rengine_macros::ToIndicators;
use rengine_types::{ExecutionRequest, StateUpdateKey, StrategyConfiguration};
use rust_decimal::{Decimal, MathematicalOps};
use rust_decimal_macros::dec;
use std::{collections::HashSet, time::Duration};
use strategy_api::{export, get_book, get_indicator, impl_guest_from_plugin, Plugin};

struct BasisFeatures;


const ALL_INSTRUMENTS: &[&str] = &[
    "hyperliquid|eth/usd-perp",
    "hyperliquid|eth/usdc-spot",
    "hyperliquid|btc/usd-perp",
    "hyperliquid|btc/usdc-spot",
    "fbinance|btc/usdt-perp",
    "fbinance|eth/usdt-perp",
    "binance|btc/usdc-spot",
    "binance|eth/usdc-spot",
];


const NUM_PAIRS: usize = 4;

const NUM_CROSS_VENUE: usize = 4;


const PAIRS: [(usize, usize, &str, &str); NUM_PAIRS] = [
    (0, 1, "eth_hl", "hyperliquid-funding-eth"),
    (2, 3, "btc_hl", "hyperliquid-funding-btc"),
    (5, 7, "eth_bn", "fbinance-funding-eth"),
    (4, 6, "btc_bn", "fbinance-funding-btc"),
];


const CROSS_VENUE: [(usize, usize, &str); NUM_CROSS_VENUE] = [
    (0, 5, "eth_cross_perp"),
    (2, 4, "btc_cross_perp"),
    (1, 7, "eth_cross_spot"),
    (3, 6, "btc_cross_spot"),
];


const ALPHA_EMA: Decimal = dec!(0.01);

const ALPHA_VELOCITY: Decimal = dec!(0.05);

const ALPHA_CORR: Decimal = dec!(0.01);


const ANNUALIZE: Decimal = dec!(1096.875);


#[repr(C)]
#[derive(Clone, Copy, Default, ToIndicators)]
#[indicator(prefix = "bf_")]
pub struct PairState {


    pub basis: Decimal,


    pub basis_annualized: Decimal,


    pub basis_ema: Decimal,

    pub basis_var_ema: Decimal,


    pub basis_zscore: Decimal,


    pub basis_velocity: Decimal,

    pub prev_basis: Decimal,


    pub funding_rate: Decimal,
}


#[repr(C)]
#[derive(Clone, Copy, Default, ToIndicators)]
#[indicator(prefix = "bf_")]
pub struct CrossVenueState {


    pub spread: Decimal,

    pub spread_ema: Decimal,

    pub spread_var_ema: Decimal,


    pub spread_zscore: Decimal,
}


#[repr(C)]
#[derive(Clone, Copy, Default, ToIndicators)]
#[indicator(prefix = "bf_")]
pub struct CrossAssetState {


    pub eth_btc_corr: Decimal,

    pub eth_return_var: Decimal,

    pub btc_return_var: Decimal,

    pub cross_return_ema: Decimal,


    pub eth_funding_delta: Decimal,

    pub btc_funding_delta: Decimal,


    pub prev_eth_mid: Decimal,

    pub prev_btc_mid: Decimal,
}


#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct State {

    pub pairs: [PairState; NUM_PAIRS],

    pub cross_venue: [CrossVenueState; NUM_CROSS_VENUE],

    pub cross_asset: CrossAssetState,
}


impl Plugin for BasisFeatures {
    type Config = ();
    type State = State;

    fn init(_config: &Self::Config) -> StrategyConfiguration {
        let mut keys = HashSet::new();
        for instrument in ALL_INSTRUMENTS {

            if let Ok(key) = instrument.parse() {
                keys.insert(StateUpdateKey::SetTopBook(key));
            }
        }
        StrategyConfiguration {
            triggers_keys: keys,
            cooldown: Some(Duration::from_secs(1)),
        }
    }

    fn execute(
        _config: &Self::Config,
        state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {

        let mids: Vec<Option<Decimal>> = ALL_INSTRUMENTS
            .iter()
            .map(|inst| get_book(inst).ok().map(|b| b.mid()))
            .collect();

        let mut requests = Vec::new();


        for (i, &(perp_idx, spot_idx, name, funding_key)) in PAIRS.iter().enumerate() {
            if let (Some(perp_mid), Some(spot_mid)) = (mids[perp_idx], mids[spot_idx]) {
                process_pair(&mut state.pairs[i], perp_mid, spot_mid, funding_key);
            }
            requests.extend(state.pairs[i].indicators_with_market(name));
        }


        for (i, &(idx_a, idx_b, name)) in CROSS_VENUE.iter().enumerate() {
            if let (Some(mid_a), Some(mid_b)) = (mids[idx_a], mids[idx_b]) {
                process_cross_venue(&mut state.cross_venue[i], mid_a, mid_b);
            }
            requests.extend(state.cross_venue[i].indicators_with_market(name));
        }


        process_cross_asset(&mut state.cross_asset, mids[0], mids[2]);
        requests.extend(state.cross_asset.indicators_with_market("cross"));

        Ok(requests)
    }
}


fn process_pair(state: &mut PairState, perp_mid: Decimal, spot_mid: Decimal, funding_key: &str) {
    if perp_mid <= dec!(0) || spot_mid <= dec!(0) {
        return;
    }


    state.basis = (perp_mid / spot_mid).checked_ln().unwrap_or(dec!(0));
    state.basis_annualized = state.basis * ANNUALIZE;


    state.basis_ema += ALPHA_EMA * (state.basis - state.basis_ema);
    let deviation = state.basis - state.basis_ema;
    state.basis_var_ema += ALPHA_EMA * (deviation * deviation - state.basis_var_ema);
    state.basis_zscore = if state.basis_var_ema > dec!(0) {
        if let Some(std) = state.basis_var_ema.sqrt() {
            if std > dec!(0) {
                deviation / std
            } else {
                dec!(0)
            }
        } else {
            dec!(0)
        }
    } else {
        dec!(0)
    };


    let basis_change = state.basis - state.prev_basis;
    state.basis_velocity += ALPHA_VELOCITY * (basis_change - state.basis_velocity);
    state.prev_basis = state.basis;


    state.funding_rate = get_indicator(funding_key).unwrap_or(dec!(0));
}


fn process_cross_venue(state: &mut CrossVenueState, mid_a: Decimal, mid_b: Decimal) {
    if mid_a <= dec!(0) || mid_b <= dec!(0) {
        return;
    }

    state.spread = (mid_a / mid_b).checked_ln().unwrap_or(dec!(0));

    state.spread_ema += ALPHA_EMA * (state.spread - state.spread_ema);
    let deviation = state.spread - state.spread_ema;
    state.spread_var_ema += ALPHA_EMA * (deviation * deviation - state.spread_var_ema);
    state.spread_zscore = if state.spread_var_ema > dec!(0) {
        if let Some(std) = state.spread_var_ema.sqrt() {
            if std > dec!(0) {
                deviation / std
            } else {
                dec!(0)
            }
        } else {
            dec!(0)
        }
    } else {
        dec!(0)
    };
}


fn process_cross_asset(
    state: &mut CrossAssetState,
    eth_mid: Option<Decimal>,
    btc_mid: Option<Decimal>,
) {

    if let (Some(eth_mid), Some(btc_mid)) = (eth_mid, btc_mid) {
        if state.prev_eth_mid > dec!(0)
            && state.prev_btc_mid > dec!(0)
            && eth_mid > dec!(0)
            && btc_mid > dec!(0)
        {
            let eth_ret = (eth_mid / state.prev_eth_mid)
                .checked_ln()
                .unwrap_or(dec!(0));
            let btc_ret = (btc_mid / state.prev_btc_mid)
                .checked_ln()
                .unwrap_or(dec!(0));


            state.eth_return_var += ALPHA_CORR * (eth_ret * eth_ret - state.eth_return_var);
            state.btc_return_var += ALPHA_CORR * (btc_ret * btc_ret - state.btc_return_var);
            state.cross_return_ema += ALPHA_CORR * (eth_ret * btc_ret - state.cross_return_ema);


            let denom_sq = state.eth_return_var * state.btc_return_var;
            state.eth_btc_corr = if denom_sq > dec!(0) {
                if let Some(denom) = denom_sq.sqrt() {
                    if denom > dec!(0) {
                        state.cross_return_ema / denom
                    } else {
                        dec!(0)
                    }
                } else {
                    dec!(0)
                }
            } else {
                dec!(0)
            };
        }

        state.prev_eth_mid = eth_mid;
        state.prev_btc_mid = btc_mid;
    }


    let eth_hl_funding = get_indicator("hyperliquid-funding-eth").unwrap_or(dec!(0));
    let eth_bn_funding = get_indicator("fbinance-funding-eth").unwrap_or(dec!(0));
    state.eth_funding_delta = eth_hl_funding - eth_bn_funding;

    let btc_hl_funding = get_indicator("hyperliquid-funding-btc").unwrap_or(dec!(0));
    let btc_bn_funding = get_indicator("fbinance-funding-btc").unwrap_or(dec!(0));
    state.btc_funding_delta = btc_hl_funding - btc_bn_funding;
}

impl_guest_from_plugin!(BasisFeatures, "basis_features");

export!(BasisFeatures with_types_in strategy_api::bindings);
