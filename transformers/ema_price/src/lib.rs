use rengine_types::{ExecutionRequest, StateUpdateKey, StrategyConfiguration};
use rust_decimal_macros::dec;
use std::{collections::HashSet, time::Duration};
use strategy_api::{export, get_book, get_indicator, impl_guest_from_plugin, Plugin};

struct EmaPrice;

#[derive(Default)]
pub struct State;

impl Plugin for EmaPrice {
    type Config = ();
    type State = State;

    fn init(_config: &Self::Config) -> StrategyConfiguration {
        let mut keys = HashSet::new();

        keys.insert(StateUpdateKey::UtcTimer {
            interval: Duration::from_secs(60),
        });
        StrategyConfiguration {
            triggers_keys: keys,
            cooldown: None,
        }
    }

    fn execute(
        _config: &Self::Config,
        _state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {

        let book = get_book("hyperliquid|eth/usdc-spot").map_err(|e| e.to_string())?;
        let mid_price = book.mid();


        let prev_ema = get_indicator("eth_ema_price").unwrap_or(mid_price);


        let n = dec!(10);
        let k = dec!(2) / (n + dec!(1));

        let new_ema = mid_price * k + prev_ema * (dec!(1) - k);


        Ok(vec![ExecutionRequest::SetIndicator(
            "eth_ema_price".into(),
            new_ema,
        )])
    }
}

impl_guest_from_plugin!(EmaPrice, "ema_price");

export!(EmaPrice with_types_in strategy_api::bindings);
