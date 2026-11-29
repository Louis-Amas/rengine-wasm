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


#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {

    #[serde(default)]
    pub markets: Vec<String>,
}


#[derive(Clone, Debug, Default, BorshSerialize, BorshDeserialize, ToIndicators)]
#[indicator(prefix = "pt_")]
pub struct TapeState {

    pub close: Decimal,

    pub high: Decimal,

    pub low: Decimal,

    pub volume: Decimal,

    pub notional: Decimal,

    pub trade_count: Decimal,

    pub log_return: Decimal,


    pub bid: Decimal,

    pub ask: Decimal,

    pub mid: Decimal,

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
