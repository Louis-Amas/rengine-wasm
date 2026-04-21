//! **Market Features Transformer** — tick-level microstructure feature extraction.
//!
//! Driven by a TOML config whose shape is [`Config`]. Subscribes to trade-flow
//! updates for each configured market and emits `mf_{market_id}_{field}`
//! indicators.
//!
//! # Example config
//!
//! ```toml
//! # One entry per instrument in canonical "venue|base/quote-market_type" form.
//! markets = [
//!     "hyperliquid|eth/usd-perp",
//!     "hyperliquid|btc/usd-perp",
//! ]
//! ```
//!
//! An empty config (or an empty `markets` list) produces a no-op transformer
//! that subscribes to nothing and emits no indicators.

use anyhow::Result;
use borsh::{BorshDeserialize, BorshSerialize};
use rengine_macros::ToIndicators;
use rengine_types::{ExecutionRequest, Side, StateUpdateKey, StrategyConfiguration, VenueBookKey};
use rust_decimal::{prelude::ToPrimitive, Decimal, MathematicalOps};
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::collections::HashSet;
use strategy_api::{export, get_book, get_trade_flow, impl_guest_from_plugin, Plugin};

struct MarketFeatures;

/// Contract size multiplier. Set to 1 for spot and standard perp markets.
const CONTRACT_SIZE: Decimal = dec!(1);
/// Parabolic market model parameter (α). Controls the decay rate of micro-price estimators.
const ALPHA: Decimal = dec!(2);

/// Runtime configuration. Operators supply this as TOML at init time.
///
/// ```toml
/// markets = [
///     "hyperliquid|eth/usd-perp",
///     "hyperliquid|btc/usd-perp",
/// ]
/// ```
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {
    /// Instruments to compute features on, in canonical "venue|base/quote-market_type" form.
    #[serde(default)]
    pub markets: Vec<String>,
}

/// Per-market tick-level microstructure state. See module-level doc for meaning
/// of each field.
#[derive(Clone, Debug, Default, BorshSerialize, BorshDeserialize, ToIndicators)]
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

/// Top-level state. Size grows with the number of configured markets.
#[derive(Default, BorshSerialize, BorshDeserialize)]
pub struct State {
    pub markets: Vec<MarketState>,
}

/// Flattens a canonical instrument string into something safe for an indicator
/// key (`"hyperliquid|eth/usd-perp"` → `"hyperliquid_eth_usd_perp"`).
fn market_id(instrument: &str) -> String {
    instrument.replace(|c| "|/-".contains(c), "_")
}

impl Plugin for MarketFeatures {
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
        mut state: Self::State,
    ) -> Result<(Self::State, Vec<ExecutionRequest>), String> {
        // Lazy-grow the state vector to match the configured market count.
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
            let market_id = market_id(instrument);
            let market_state = &mut state.markets[idx];

            if let Some(trades) = all_trades.get(&instrument_key) {
                if !trades.is_empty() {
                    process_trade_flow(market_state, trades)?;
                }
            }

            if let Ok(book) = get_book(instrument) {
                process_top_of_book(market_state, &book)?;
            }

            requests.extend(market_state.indicators_with_market(&market_id));
        }

        Ok((state, requests))
    }
}

/// Processes a batch of public trades for a single instrument — see module doc.
fn process_trade_flow(
    state: &mut MarketState,
    trades: &[rengine_types::PublicTrade],
) -> Result<(), String> {
    let mut last_event_time_u64 = state.last_event_time.to_u64().unwrap_or(0);

    for trade in trades {
        let size = trade.size;
        let price = trade.price;
        let event_time = trade.time;
        let vol = size * price * CONTRACT_SIZE;

        state.volume += vol;

        let log = if state.last_price > dec!(0) && price > dec!(0) {
            (price / state.last_price).checked_ln().unwrap_or(dec!(0))
        } else {
            dec!(0)
        };

        state.log_return += log;

        if event_time == last_event_time_u64 && last_event_time_u64 > 0 {
            state.micro_cluster_log += log;
            state.micro_cluster_size += size;
            state.micro_cluster_volume += vol;
            state.micro_cluster_geom += size * state.micro_cluster_log;
            state.micro_cluster_geom_sq +=
                size * state.micro_cluster_log.checked_powi(2).unwrap_or(dec!(0));
        } else {
            if state.micro_cluster_size > dec!(0) {
                state.micro_cluster_count += dec!(1);

                if state.micro_cluster_log != dec!(0) {
                    let log_sq = state.micro_cluster_log.checked_powi(2).unwrap_or(dec!(0));
                    if log_sq > dec!(0) {
                        state.micro_liquidity = state.micro_cluster_volume / log_sq;
                    }
                }

                let geom_ratio = if state.micro_cluster_size > dec!(0) {
                    state.micro_cluster_geom / state.micro_cluster_size
                } else {
                    dec!(0)
                };
                state.slippage += geom_ratio.abs();
                state.slippage_sq += state.micro_cluster_geom_sq / state.micro_cluster_size;
                state.antiselek +=
                    state.micro_cluster_volume * (state.micro_cluster_log.abs() - geom_ratio.abs());

                let beta = ALPHA / (dec!(1) + ALPHA);

                state.mean_reversion_hot += state.micro_price_hot * state.micro_cluster_log;
                state.mean_reversion_warm += state.micro_price_warm * state.micro_cluster_log;
                state.mean_reversion_cold += state.micro_price_cold * state.micro_cluster_log;

                let increment_hot = beta * state.micro_cluster_log;
                let increment_warm = beta * (state.micro_cluster_log - state.micro_price_warm);
                let increment_cold = if state.micro_cluster_log - state.micro_price_cold > dec!(0) {
                    beta * (state.micro_cluster_log - state.micro_price_cold)
                } else {
                    (dec!(1) - beta) * (state.micro_cluster_log - state.micro_price_cold)
                };

                state.micro_price_hot += increment_hot;
                state.micro_price_warm += increment_warm;
                state.micro_price_cold += increment_cold;

                state.micro_price_hot_variance += increment_hot.checked_powi(2).unwrap_or(dec!(0));
                state.micro_price_warm_variance +=
                    increment_warm.checked_powi(2).unwrap_or(dec!(0));
                state.micro_price_cold_variance +=
                    increment_cold.checked_powi(2).unwrap_or(dec!(0));

                state.pnl_hot -=
                    state.micro_cluster_log * (state.micro_cluster_log - state.micro_price_hot);
                state.pnl_warm -=
                    state.micro_cluster_log * (state.micro_cluster_log - state.micro_price_warm);
                state.pnl_cold -=
                    state.micro_cluster_log * (state.micro_cluster_log - state.micro_price_cold);

                state.variation += state.micro_cluster_log.abs();
                state.variance += state.micro_cluster_log.checked_powi(2).unwrap_or(dec!(0));
                state.skew += state
                    .micro_cluster_log
                    .checked_powi(3)
                    .unwrap_or(dec!(0))
                    .abs();

                let w = (ALPHA + dec!(2)) / ALPHA;
                let inc_warm_sq = increment_warm.checked_powi(2).unwrap_or(dec!(0));
                let mcl_sq = state.micro_cluster_log.checked_powi(2).unwrap_or(dec!(0));
                state.mean_reversion +=
                    dec!(0.5) * (ALPHA / (ALPHA + dec!(1))) * (w * inc_warm_sq - mcl_sq);

                let is_buyer_taker = trade.side == Side::Ask;

                if is_buyer_taker {
                    state.size_up += state.micro_cluster_size;
                    state.flow_up += state.micro_cluster_volume;
                    state.var_up += mcl_sq;
                    state.trade_flow += state.micro_cluster_volume;
                    state.smile += mcl_sq;
                } else {
                    state.size_dw += state.micro_cluster_size;
                    state.flow_dw += state.micro_cluster_volume;
                    state.var_dw += mcl_sq;
                    state.trade_flow -= state.micro_cluster_volume;
                    state.smile -= mcl_sq;
                }
            }

            state.micro_cluster_log = log;
            state.micro_cluster_size = size;
            state.micro_cluster_volume = vol;
            state.micro_cluster_geom = size * log;
            state.micro_cluster_geom_sq = size * log * log;
        }

        if log == dec!(0) {
            state.volume_retail += vol;
            let is_buyer_taker = trade.side == Side::Ask;
            if is_buyer_taker {
                state.trade_flow_retail += vol;
                state.volume_retail_down += vol;
            } else {
                state.trade_flow_retail -= vol;
                state.volume_retail_up += vol;
            }
        }

        state.last_price = price;
        last_event_time_u64 = event_time;
    }

    state.last_event_time = Decimal::from(last_event_time_u64);

    Ok(())
}

fn process_top_of_book(
    state: &mut MarketState,
    book: &rengine_types::TopBookUpdate,
) -> Result<(), String> {
    let best_bid_price = book.top_bid.price;
    let best_ask_price = book.top_ask.price;
    let best_bid_size = book.top_bid.size;
    let best_ask_size = book.top_ask.size;

    state.spread = if best_bid_price > dec!(0) && best_ask_price > dec!(0) {
        (best_ask_price / best_bid_price)
            .checked_ln()
            .unwrap_or(dec!(0))
    } else {
        dec!(0)
    };

    state.liquidity_imp = if state.spread > dec!(0) {
        let spread_sq = state.spread.checked_powi(2).unwrap_or(dec!(0));
        if spread_sq > dec!(0) {
            (best_bid_size * best_bid_price + best_ask_size * best_ask_price)
                / (dec!(2) * spread_sq)
        } else {
            dec!(0)
        }
    } else {
        dec!(0)
    };

    state.liquidity_imbalance = best_bid_size * best_bid_price - best_ask_size * best_ask_price;

    state.liquidity_real = if state.variance > dec!(0) {
        state.volume / state.variance
    } else {
        dec!(0)
    };

    state.liq_up = if state.var_up > dec!(0) {
        state.flow_up / state.var_up
    } else {
        dec!(0)
    };

    state.liq_dw = if state.var_dw > dec!(0) {
        state.flow_dw / state.var_dw
    } else {
        dec!(0)
    };

    Ok(())
}

impl_guest_from_plugin!(MarketFeatures, "market_features");

export!(MarketFeatures with_types_in strategy_api::bindings);
