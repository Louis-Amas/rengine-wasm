use rengine_types::{ExecutionRequest, StrategyConfiguration};
use strategy_api::{bindings::export, impl_guest_from_plugin, Plugin};

struct NoopTestTransformer;

#[derive(Default)]
pub struct State;

impl Plugin for NoopTestTransformer {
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

impl_guest_from_plugin!(NoopTestTransformer, "noop_test_transformer");

export!(NoopTestTransformer with_types_in strategy_api::bindings);
