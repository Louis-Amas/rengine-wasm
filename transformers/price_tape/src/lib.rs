//! **Price Tape Transformer** — minimal tick-level price/volume accumulator.
//!
//! A deliberately small alternative to `market_features`: no micro-clusters, no
//! toxicity, no micro-price estimators. Just the fields classical TA needs.
//!
//! For each configured market, on every trade-flow tick:
//! - tracks the latest `close` (last traded price), running `high` / `low`,
//! - accumulates `volume` (base) and `notional` (quote), and `trade_count`,
//! - sums tick-level `log_return` (so a downstream transformer can delta it),
//! - snapshots the top of book (`bid`, `ask`, `mid`, `spread`).
//!
//! Cumulative-style outputs (`volume`, `notional`, `log_return`, `trade_count`)
//! are meant to be **differenced downstream** (see `ta_classic`). Spot fields
//! (`close`, `bid`, `ask`, `mid`, `spread`, `high`, `low`) are ready to use.
//!
//! Indicators emit with the `pt_` prefix, e.g. `pt_hyperliquid_eth_usd_perp_close`.
//!
//! # Example config
//!
//! ```toml
//! markets = [
//!     "hyperliquid|eth/usd-perp",
//!     "hyperliquid|btc/usd-perp",
//! ]
//! ```

use anyhow::Result;
use borsh::{BorshDeserialize, BorshSerialize};
use rengine_macros::ToIndicators;
use rengine_types::{ExecutionRequest, StateUpdateKey, StrategyConfiguration, VenueBookKey};
use rust_decimal::{Decimal, MathematicalOps};
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::collections::HashSet;
use strategy_api::{export, get_book, get_trade_flow, impl_guest_from_plugin, Plugin};

struct PriceTape;

/// Runtime configuration — supplied as TOML at init time.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {
    /// Instruments to tape, in canonical `venue|base/quote-market_type` form.
    #[serde(default)]
    pub markets: Vec<String>,
}

/// Per-market tape state. Every field is emitted as an indicator (`pt_` prefix).
#[derive(Clone, Debug, Default, BorshSerialize, BorshDeserialize, ToIndicators)]
#[indicator(prefix = "pt_")]
pub struct TapeState {
    /// Last traded price seen on the tape.
    pub close: Decimal,
    /// Running high since the transformer started. Downstream can window it by differencing.
    pub high: Decimal,
    /// Running low since the transformer started.
    pub low: Decimal,
    /// Cumulative traded base-asset volume.
    pub volume: Decimal,
    /// Cumulative traded quote-asset notional (`size * price`).
    pub notional: Decimal,
    /// Cumulative count of trades processed.
    pub trade_count: Decimal,
    /// Cumulative sum of tick-level log-returns (`ln(p_t / p_{t-1})`).
    pub log_return: Decimal,

    /// Best bid price from the latest top-of-book snapshot.
    pub bid: Decimal,
    /// Best ask price from the latest top-of-book snapshot.
    pub ask: Decimal,
    /// Mid price: `(bid + ask) / 2`.
    pub mid: Decimal,
    /// Quoted spread: `ask - bid`. Zero if either side is missing.
    pub spread: Decimal,
}

#[derive(Default, BorshSerialize, BorshDeserialize)]
pub struct State {
    pub markets: Vec<TapeState>,
}

fn market_id(instrument: &str) -> String {
    instrument.replace(|c| "|/-".contains(c), "_")
}

impl Plugin for PriceTape {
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
            let tape = &mut state.markets[idx];

            if let Some(trades) = all_trades.get(&instrument_key) {
                for trade in trades {
                    ingest_trade(tape, trade.price, trade.size);
                }
            }

            if let Ok(book) = get_book(instrument) {
                let bid = book.top_bid.price;
                let ask = book.top_ask.price;
                tape.bid = bid;
                tape.ask = ask;
                tape.mid = if bid > dec!(0) && ask > dec!(0) {
                    (bid + ask) / dec!(2)
                } else {
                    dec!(0)
                };
                tape.spread = if bid > dec!(0) && ask > dec!(0) {
                    ask - bid
                } else {
                    dec!(0)
                };
            }

            requests.extend(tape.indicators_with_market(&mid));
        }

        Ok(requests)
    }
}

fn ingest_trade(tape: &mut TapeState, price: Decimal, size: Decimal) {
    if price <= dec!(0) || size <= dec!(0) {
        return;
    }

    if tape.close > dec!(0) {
        if let Some(lr) = (price / tape.close).checked_ln() {
            tape.log_return += lr;
        }
    }

    tape.close = price;
    tape.volume += size;
    tape.notional += size * price;
    tape.trade_count += dec!(1);

    if tape.high == dec!(0) || price > tape.high {
        tape.high = price;
    }
    if tape.low == dec!(0) || price < tape.low {
        tape.low = price;
    }
}

impl_guest_from_plugin!(PriceTape, "price_tape");

export!(PriceTape with_types_in strategy_api::bindings);
