pub mod evm_logs;
pub mod multicall;
pub mod runtime;
pub mod strategy;
#[cfg(test)]
mod tests;
mod types;

pub use crate::{
    evm_logs::EvmLogs,
    multicall::Multicall,
    runtime::{FuelConfig, Runtime},
};
pub use parking_lot::RwLock;

#[cfg(test)]
mod test {
    use super::Runtime;
    use crate::{multicall::MulticallRuntime, strategy::StrategyRuntime};
    use alloy::hex::FromHex;
    use parking_lot::RwLock;
    use rengine_types::{Action, ExecutionRequest, OrderActions, Side, State};
    use rust_decimal_macros::dec;
    use std::sync::Arc;

    const STRATEGY_BYTES: &[u8] = include_bytes!("../../../strategies-wasm/simple_strategy.cwasm");

    const TEST_STRATEGY_BYTES: &[u8] =
        include_bytes!("../../../strategies-wasm/test_strategy_state.cwasm");

    #[test]
    fn wasm_strategy() {
        let state: Arc<RwLock<State>> = Default::default();
        let mut runtime = Runtime::new(state).unwrap();

        let strategy = runtime.instantiate_strategy(STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&strategy, "").unwrap();
        runtime.execute(&strategy, None).unwrap();
    }

    #[test]
    fn wasm_strategy_state() {
        let state: Arc<RwLock<State>> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();
        let strategy = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&strategy, "").unwrap();

        state.write().indicators.insert("test".into(), dec!(1));
        state
            .write()
            .balances
            .insert("venue|spot|account|eth".parse().unwrap(), dec!(15));

        let ExecutionRequest::Orderbook(OrderActions::BulkPost((venue, orders, _))) = runtime
            .execute(&strategy, None)
            .unwrap()
            .requests
            .into_iter()
            .next()
            .unwrap()
        else {
            panic!("wrong result");
        };

        assert_eq!("venue|spot|test", venue.to_string());

        let (symbol, order) = orders.into_iter().next().unwrap();

        assert_eq!("eth", symbol.to_string());
        assert_eq!(Side::Ask, order.side);
        assert_eq!(dec!(1), order.price);
        assert_eq!(dec!(15), order.size);
    }

    /// Verifies state lives in WASM linear memory across exec calls:
    /// `test_strategy_state` increments a guest-side counter each call and
    /// uses it as the client_order_id. Three sequential exec calls on the
    /// same instance must yield 1, 2, 3.
    #[test]
    fn wasm_state_persists_across_exec_calls() {
        let state: Arc<RwLock<State>> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();
        let strategy = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&strategy, "").unwrap();

        state.write().indicators.insert("test".into(), dec!(1));
        state
            .write()
            .balances
            .insert("venue|spot|account|eth".parse().unwrap(), dec!(15));

        let mut counters = Vec::new();
        for _ in 0..3 {
            let ExecutionRequest::Orderbook(OrderActions::BulkPost((_, orders, _))) = runtime
                .execute(&strategy, None)
                .unwrap()
                .requests
                .into_iter()
                .next()
                .unwrap()
            else {
                panic!("wrong result");
            };
            let (_, order) = orders.into_iter().next().unwrap();
            counters.push(
                order
                    .client_order_id
                    .expect("client_order_id set")
                    .to_string(),
            );
        }

        assert_eq!(counters, vec!["1", "2", "3"]);
    }

    /// Calling `init` again on the *same* instance must reset the guest's
    /// State to default — the counter must restart at 1 even though the
    /// component instance (and its linear memory) is reused. This is what
    /// lets `update_config` hot-swap without re-instantiation.
    #[test]
    fn wasm_init_resets_state_on_same_instance() {
        let state: Arc<RwLock<State>> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();
        let strategy = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&strategy, "").unwrap();

        state.write().indicators.insert("test".into(), dec!(1));
        state
            .write()
            .balances
            .insert("venue|spot|account|eth".parse().unwrap(), dec!(15));

        // Advance to counter = 3.
        for _ in 0..3 {
            runtime.execute(&strategy, None).unwrap();
        }

        // Re-init the same instance (what update_config does).
        runtime.subscriptions(&strategy, "").unwrap();

        // Counter must be back to 1.
        let ExecutionRequest::Orderbook(OrderActions::BulkPost((_, orders, _))) = runtime
            .execute(&strategy, None)
            .unwrap()
            .requests
            .into_iter()
            .next()
            .unwrap()
        else {
            panic!("wrong result");
        };
        let (_, order) = orders.into_iter().next().unwrap();
        assert_eq!("1", order.client_order_id.unwrap().to_string());
    }

    /// Reinstantiating the same wasm resets the linear memory — the counter
    /// must start over from 1. This confirms that re-instantiation is the
    /// way to reset plugin state under the new model.
    #[test]
    fn wasm_reinstantiation_resets_state() {
        let state: Arc<RwLock<State>> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();

        state.write().indicators.insert("test".into(), dec!(1));
        state
            .write()
            .balances
            .insert("venue|spot|account|eth".parse().unwrap(), dec!(15));

        // First instance: advance counter to 3.
        let first = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&first, "").unwrap();
        for _ in 0..3 {
            runtime.execute(&first, None).unwrap();
        }

        // Second instance: counter must restart at 1.
        let second = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&second, "").unwrap();

        let ExecutionRequest::Orderbook(OrderActions::BulkPost((_, orders, _))) = runtime
            .execute(&second, None)
            .unwrap()
            .requests
            .into_iter()
            .next()
            .unwrap()
        else {
            panic!("wrong result");
        };
        let (_, order) = orders.into_iter().next().unwrap();
        assert_eq!("1", order.client_order_id.unwrap().to_string());
    }

    /// Two instances of the same wasm must keep their linear memories
    /// isolated — advancing one's counter does not affect the other.
    #[test]
    fn wasm_multiple_instances_isolated_state() {
        let state: Arc<RwLock<State>> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();

        state.write().indicators.insert("test".into(), dec!(1));
        state
            .write()
            .balances
            .insert("venue|spot|account|eth".parse().unwrap(), dec!(15));

        let a = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&a, "").unwrap();
        let b = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&b, "").unwrap();

        // Advance A three times, B once.
        for _ in 0..3 {
            runtime.execute(&a, None).unwrap();
        }
        let b_order = {
            let ExecutionRequest::Orderbook(OrderActions::BulkPost((_, orders, _))) = runtime
                .execute(&b, None)
                .unwrap()
                .requests
                .into_iter()
                .next()
                .unwrap()
            else {
                panic!("wrong result");
            };
            orders.into_iter().next().unwrap().1
        };

        // B's first call must see counter = 1, not 4.
        assert_eq!("1", b_order.client_order_id.unwrap().to_string());

        // A's next call must see counter = 4 (not 2).
        let a_order = {
            let ExecutionRequest::Orderbook(OrderActions::BulkPost((_, orders, _))) = runtime
                .execute(&a, None)
                .unwrap()
                .requests
                .into_iter()
                .next()
                .unwrap()
            else {
                panic!("wrong result");
            };
            orders.into_iter().next().unwrap().1
        };
        assert_eq!("4", a_order.client_order_id.unwrap().to_string());
    }

    const TEST_MULTICALL_BYTES: &[u8] =
        include_bytes!("../../../evm_multicalls_wasm/test_multicall.cwasm");

    #[test]
    fn wasm_multicall_test() {
        let state: Arc<RwLock<State>> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();

        let multicall = runtime
            .instantiate_multicall_reader(TEST_MULTICALL_BYTES)
            .unwrap();

        let config = runtime.execute_multicall_reader_config(&multicall).unwrap();

        assert_eq!(config.every_x_block, 1);

        let calls = runtime
            .execute_multicall_reader_requests(&multicall)
            .unwrap();

        assert_eq!(calls.len(), 2);

        use evm_types::Result as MulticallResult;

        let results = vec![MulticallResult {
            success: true,
            returnData: alloy::primitives::Bytes::from_hex(
                "00000000000000000000000000000000000000000000003635c9adc5dea00000",
            )
            .unwrap(),
        }];

        let result = runtime
            .execute_multicall_reader_handle(&multicall, &[], &results)
            .unwrap();

        assert_eq!(result.1.len(), 1);

        let Action::SetIndicator(key, value) = result.1.into_iter().next().unwrap() else {
            panic!("not set indicator");
        };

        assert_eq!(key, "test");
        assert_eq!(value, dec!(1000));
    }
}
