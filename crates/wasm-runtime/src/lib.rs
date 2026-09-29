pub mod evm_logs;
pub mod multicall;
#[doc(hidden)]
pub mod relay_imports;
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
    use rengine_types::{Action, ExecutionRequest, OrderActions, Side};
    use rust_decimal_macros::dec;
    use std::sync::Arc;

    const STRATEGY_BYTES: &[u8] = include_bytes!("../../../strategies-wasm/simple_strategy.cwasm");

    const TEST_STRATEGY_BYTES: &[u8] =
        include_bytes!("../../../strategies-wasm/test_strategy_state.cwasm");

    const RELAY_STRATEGY_BYTES: &[u8] =
        include_bytes!("../../../strategies-wasm/test_strategy_relay.cwasm");

    #[test]
    fn wasm_strategy() {
        let state: Arc<rengine_types::SharedState> = Default::default();
        let mut runtime = Runtime::new(state).unwrap();

        let strategy = runtime.instantiate_strategy(STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&strategy, "").unwrap();
        runtime.execute(&strategy, None).unwrap();
    }

    #[test]
    fn wasm_strategy_state() {
        let state: Arc<rengine_types::SharedState> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();
        let strategy = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&strategy, "").unwrap();

        state.edit().indicators.insert("test".into(), dec!(1));
        state
            .edit()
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

    /// Every `strategy_api::relay` view reaches the guest with the exact
    /// data `State.relay` holds: the probe strategy reads each one and
    /// reports it as a trace line.
    #[test]
    fn wasm_strategy_relay_views() {
        use rengine_types::{
            relay::{
                Address, Amount, AssetId, AssetMetaAction, BalanceCheckpoint, ChainBalancePolicy,
                ChainPoint, Cursor, DiscoverySource, Execution, ExecutionFee, ExecutionId,
                ExecutionStatus, Finality, HoldingKey, LegRole, Movement, MovementId, MovementKind,
                MovementSource, ObservationSource, OrderLeg, OrderLink, RawUnits, RelayAction,
                TrackedWallet, TxId,
            },
            Timestamp,
        };
        use std::collections::BTreeSet;

        const WALLET: &str = "0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2";
        const OTHER: &str = "0x1111111111111111111111111111111111111111";
        const TX: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";
        const KEY: &str = "1:native|0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2";

        let amt = |raw: &str| Amount::from_raw(&RawUnits::parse(raw).unwrap(), 18).unwrap();
        let now = Timestamp::now();
        let wallet = Address::evm(WALLET).unwrap();
        let eth = AssetId::native(1);
        let key = HoldingKey {
            wallet: wallet.clone(),
            asset: eth.clone(),
        };
        let exec_id = ExecutionId {
            chain_id: 1,
            tx: TxId::evm(TX).unwrap(),
        };
        let checkpoint = |block: u64, raw: &str| BalanceCheckpoint {
            key: key.clone(),
            balance: amt(raw),
            at: ChainPoint {
                number: block,
                pinned: true,
                hash: None,
            },
            observed_at: now,
            source: ObservationSource::EvmMulticall,
        };

        let state: Arc<rengine_types::SharedState> = Default::default();
        {
            let mut guard = state.edit();
            let relay = &mut guard.relay;
            relay.apply(
                RelayAction::RegisterAssets(vec![AssetMetaAction {
                    id: eth.clone(),
                    decimals: 18,
                    symbol: "ETH".into(),
                    name: "Ether".into(),
                }]),
                now,
            );
            relay.apply(
                RelayAction::RegisterWallets(vec![TrackedWallet {
                    chain_id: 1,
                    wallet: wallet.clone(),
                    label: "solver".into(),
                }]),
                now,
            );
            relay.apply(
                RelayAction::BalanceObserved(checkpoint(10, "2000000000000000000")),
                now,
            );
            relay.apply(
                RelayAction::ExecutionObserved {
                    execution: Execution {
                        id: exec_id.clone(),
                        block: 20,
                        block_hash: None,
                        timestamp: Some(now),
                        status: ExecutionStatus::Success,
                        fee: Some(ExecutionFee {
                            payer: wallet.clone(),
                            asset: eth.clone(),
                            amount: amt("5000"),
                        }),
                        fee_included_in_movements: false,
                        finality: Finality::Final,
                        order_refs: BTreeSet::from(["req-1".into()]),
                        roles: BTreeSet::from([LegRole::Fill]),
                        discovered_via: BTreeSet::from([DiscoverySource::WalletHistory]),
                        gaps: BTreeSet::new(),
                    },
                    movements: vec![Movement {
                        id: MovementId {
                            execution: exec_id.clone(),
                            source: MovementSource::EvmCallValue,
                            wallet: wallet.clone(),
                        },
                        wallet: wallet.clone(),
                        asset: eth.clone(),
                        delta: amt("30000").checked_neg().unwrap(),
                        kind: MovementKind::Transfer,
                        counterparty: Some(Address::evm(OTHER).unwrap()),
                        block: 20,
                        pre_baseline: false,
                    }],
                },
                now,
            );
            relay.apply(
                RelayAction::OrderUpserted(OrderLink {
                    request_id: "req-1".into(),
                    status: "filled".into(),
                    origin_chain_id: Some(8453),
                    destination_chain_id: Some(1),
                    user: Some(Address::evm(OTHER).unwrap()),
                    recipient: None,
                    sponsor: None,
                    legs: vec![OrderLeg {
                        role: LegRole::Fill,
                        chain_id: 1,
                        tx: TxId::evm(TX).unwrap(),
                        block: Some(20),
                        status: ExecutionStatus::Success,
                    }],
                    fail_reason: None,
                    source_updated_at: now,
                }),
                now,
            );
            relay.apply(
                RelayAction::BalanceObserved(checkpoint(30, "1999999999999970000")),
                now,
            );
            relay.apply(
                RelayAction::SetCursor(Cursor {
                    name: "relay:test".into(),
                    value: "hello".into(),
                    updated_at: now,
                }),
                now,
            );
            relay.balance_policies.insert(
                1,
                ChainBalancePolicy {
                    ttl_ms: 60_000,
                    holdings: BTreeSet::from([key.clone()]),
                },
            );
        }

        let mut runtime = Runtime::new(state).unwrap();
        let strategy = runtime.instantiate_strategy(RELAY_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&strategy, "").unwrap();
        let result = runtime.execute(&strategy, None).unwrap();
        assert!(result.requests.is_empty());

        let logs = result.logs.join("\n");
        let expect = |line: &str| {
            assert!(
                result.logs.iter().any(|l| l == line),
                "missing trace `{line}` in:\n{logs}"
            );
        };
        expect(
            "summary executions=1 movements=1 orders=1 wallets=1 assets=1 holdings=1 gaps=0 complete=true",
        );
        expect(&format!(
            "balance {KEY} = 1.999999999999970000 at 30 pinned=true"
        ));
        expect(&format!("opening {KEY} = 2.000000000000000000 at 10"));
        expect("balance 1:native|0x1111111111111111111111111111111111111111 = none");
        assert!(
            result.logs.iter().any(|l| l.starts_with("bad key = err ")),
            "malformed key must be an error:\n{logs}"
        );
        expect(&format!(
            "holding {KEY} = 1.999999999999970000 opening=2.000000000000000000 reconciliation=reconciled"
        ));
        expect("holdings all=1 chain1=1 chain2=0");
        expect(&format!(
            "reconciliation {KEY} = reconciled difference=0.000000000000000000"
        ));
        expect("reconciliations all=1 reconciled=1 discrepancy=0");
        expect(&format!("executions n=1 first=1|{TX} first_movements=1"));
        expect("executions wallet_filtered=1");
        expect(&format!("execution 1|{TX} = Success movements=1"));
        expect("order req-1 = filled executions=1 missing=0");
        expect("coverage n=0");
        assert!(
            result
                .logs
                .iter()
                .any(|l| l.starts_with("exposure complete=true")),
            "trade exposure must be complete on a fresh chain:\n{logs}"
        );
        assert!(
            result
                .logs
                .iter()
                .any(|l| l.starts_with("liquidity complete=")),
            "liquidity view must decode:\n{logs}"
        );
        expect(&format!("internal_balance {KEY} = none"));
        expect(&format!("internal_events {KEY} n=0"));
        expect("claims n=0");
        expect("reservations n=0");
        expect("wallets n=1");
        expect("assets n=1");
        expect("cursor relay:test = hello");
    }

    /// Verifies state lives in WASM linear memory across exec calls:
    /// `test_strategy_state` increments a guest-side counter each call and
    /// uses it as the client_order_id. Three sequential exec calls on the
    /// same instance must yield 1, 2, 3.
    #[test]
    fn wasm_state_persists_across_exec_calls() {
        let state: Arc<rengine_types::SharedState> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();
        let strategy = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&strategy, "").unwrap();

        state.edit().indicators.insert("test".into(), dec!(1));
        state
            .edit()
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
        let state: Arc<rengine_types::SharedState> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();
        let strategy = runtime.instantiate_strategy(TEST_STRATEGY_BYTES).unwrap();
        runtime.subscriptions(&strategy, "").unwrap();

        state.edit().indicators.insert("test".into(), dec!(1));
        state
            .edit()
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
        let state: Arc<rengine_types::SharedState> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();

        state.edit().indicators.insert("test".into(), dec!(1));
        state
            .edit()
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
        let state: Arc<rengine_types::SharedState> = Default::default();
        let mut runtime = Runtime::new(state.clone()).unwrap();

        state.edit().indicators.insert("test".into(), dec!(1));
        state
            .edit()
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
        let state: Arc<rengine_types::SharedState> = Default::default();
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
