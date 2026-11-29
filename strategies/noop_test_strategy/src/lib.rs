use rengine_types::{ExecutionRequest, StrategyConfiguration};
use strategy_api::{bindings::export, impl_guest_from_plugin, Plugin};

struct NoopTestStrategy;

#[derive(Default)]
pub struct State;

impl Plugin for NoopTestStrategy {
    type Config = ();
    type State = State;

    fn init(_config: &Self::Config) -> StrategyConfiguration {
        StrategyConfiguration {
            triggers_keys: <_>::default(),
            cooldown: None,
        }
    }

    fn execute(
        _config: &Self::Config,
        _state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {
        Ok(vec![ExecutionRequest::Nothing])
    }
}

impl_guest_from_plugin!(NoopTestStrategy, "noop_test_strategy");

export!(NoopTestStrategy with_types_in strategy_api::bindings);
