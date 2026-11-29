use crate::schedule::Schedule;
use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use parking_lot::RwLock as ParkingLotRwLock;
use rengine_interfaces::db::StrategyRepository;
use rengine_types::{
    db::StrategyDb, ExecutionRequestsWithLogs, State, StateUpdateKey, StrategyConfiguration,
    StrategyExecutionResult, StrategyId,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Instant,
};
use tokio::sync::RwLock;
use tracing::warn;
use wasm_runtime::{
    strategy::{LatencyIds, Strategy, StrategyRuntime},
    FuelConfig, Runtime,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StrategyInfo {
    pub id: StrategyId,
    pub enabled: bool,
    pub source: Option<String>,
    #[serde(default)]
    pub config_toml: String,
}

struct StrategyWrapper {
    strategy: Strategy,
    runtime: Runtime,
    schedule: Schedule,
    enabled: bool,
    latency_ids: LatencyIds,
    source: Option<String>,
    config_toml: String,
}

impl StrategyWrapper {
    fn new(
        id: &StrategyId,
        strategy: Strategy,
        runtime: Runtime,
        config: StrategyConfiguration,
        enabled: bool,
        source: Option<String>,
        config_toml: String,
    ) -> Result<Self> {
        let schedule = Schedule::from_config(config)?;
        Ok(Self {
            strategy,
            runtime,
            schedule,
            enabled,
            latency_ids: LatencyIds::new("strategy", id),
            source,
            config_toml,
        })
    }

    fn execute_with_filter(
        &mut self,
        updated_keys: &HashSet<StateUpdateKey>,
        now: Instant,
        utc_now: DateTime<Utc>,
    ) -> Result<Option<ExecutionRequestsWithLogs>> {
        if !self.schedule.due(updated_keys, now, utc_now) {
            return Ok(None);
        }
        let result = self
            .runtime
            .execute(&self.strategy, Some(&self.latency_ids))?;
        self.schedule.record_run(now);
        Ok(Some(result))
    }
}

struct StrategiesHandlerInner {
    strategies: HashMap<StrategyId, StrategyWrapper>,
    runtime: Runtime,
    db: Arc<dyn StrategyRepository>,
}

#[derive(Clone)]
pub struct StrategiesHandler {
    inner: Arc<RwLock<StrategiesHandlerInner>>,
}

impl StrategiesHandler {
    pub(crate) async fn new(
        state: Arc<ParkingLotRwLock<State>>,
        db: Arc<dyn StrategyRepository>,
    ) -> Result<Self> {
        let handler = Self {
            inner: Arc::new(RwLock::new(StrategiesHandlerInner {
                strategies: Default::default(),
                runtime: Runtime::new(state)?,
                db: db.clone(),
            })),
        };
        let strategies = db.list_strategies().await?;

        for strategy in strategies {
            if let Err(err) = handler
                .add(
                    strategy.strategy_name.into(),
                    &strategy.wasm,
                    strategy.enabled,
                    strategy.source,
                    strategy.config_toml,
                )
                .await
            {
                warn!(?err, "couldn't add strategy");
            }
        }

        Ok(handler)
    }

    pub async fn add(
        &self,
        id: StrategyId,
        wasm: &[u8],
        enabled: bool,
        source: Option<String>,
        config_toml: String,
    ) -> Result<()> {
        let (engine, state, db) = {
            let lock = self.inner.read().await;
            (
                lock.runtime.engine(),
                lock.runtime.state(),
                lock.db.clone(),
            )
        };

        let mut runtime = Runtime::new_with_engine(engine, state, FuelConfig::default())?;
        let strategy = runtime.instantiate_strategy(wasm)?;
        let config = runtime.subscriptions(&strategy, &config_toml)?;
        let strategy = StrategyWrapper::new(
            &id,
            strategy,
            runtime,
            config,
            enabled,
            source.clone(),
            config_toml.clone(),
        )?;

        db.add_strategy(StrategyDb {
            enabled,
            wasm: wasm.to_vec(),
            strategy_name: id.to_string(),
            source,
            config_toml,
        })
        .await?;

        self.inner.write().await.strategies.insert(id, strategy);

        Ok(())
    }

    pub async fn list(&self) -> Vec<StrategyInfo> {
        let lock = self.inner.read().await;
        lock.strategies
            .iter()
            .map(|(id, w)| StrategyInfo {
                id: id.clone(),
                enabled: w.enabled,
                source: w.source.clone(),
                config_toml: w.config_toml.clone(),
            })
            .collect()
    }

    pub async fn update_config(&self, id: StrategyId, config_toml: String) -> Result<()> {
        let db = self.inner.read().await.db.clone();
        let mut lock = self.inner.write().await;

        let strategy = lock
            .strategies
            .get_mut(&id)
            .ok_or_else(|| anyhow!("missing strategy with id {id}"))?;

        let config = strategy
            .runtime
            .subscriptions(&strategy.strategy, &config_toml)?;
        let schedule = Schedule::from_config(config)?;
        strategy.schedule = schedule;
        strategy.config_toml = config_toml.clone();

        let interval_secs = strategy.schedule.interval_secs();
        let cooldown_secs = strategy.schedule.cooldown_secs();
        let trigger_count = strategy.schedule.trigger_count();
        drop(lock);

        db.set_strategy_config(&id, &config_toml).await?;

        tracing::info!(
            strategy_id = %id,
            interval_secs,
            cooldown_secs,
            trigger_count,
            "applied new strategy config (plugin state reset)"
        );

        Ok(())
    }

    pub async fn set_enabled(&self, id: StrategyId, enabled: bool) -> Result<()> {
        let db = self.inner.read().await.db.clone();
        db.set_enable(&id, enabled).await?;

        let mut lock = self.inner.write().await;
        let strategy = lock
            .strategies
            .get_mut(&id)
            .ok_or_else(|| anyhow!("missing strategy with id {id}"))?;

        strategy.enabled = enabled;

        Ok(())
    }

    pub(crate) async fn execute_strategies(
        &self,
        keys: HashSet<StateUpdateKey>,
        now: Instant,
    ) -> Vec<StrategyExecutionResult> {
        let mut results = vec![];
        let time = Utc::now();
        let StrategiesHandlerInner {
            strategies,
            runtime: _,
            db: _,
        } = &mut *self.inner.write().await;

        for (strategy_id, strategy) in strategies {
            if !strategy.enabled {
                continue;
            }

            match strategy.execute_with_filter(&keys, now, time) {
                Ok(Some(result)) => {
                    results.push(StrategyExecutionResult {
                        emitted_at: time,
                        strategy_id: strategy_id.clone(),
                        execution_result: result,
                    });
                }
                Ok(None) => {}
                Err(err) => warn!("error in strategy {err}"),
            }
        }

        results
    }

    pub async fn instantiate_and_execute(
        &self,
        wasm: &[u8],
        config_toml: &str,
    ) -> Result<ExecutionRequestsWithLogs> {
        let (engine, state) = {
            let lock = self.inner.read().await;
            (lock.runtime.engine(), lock.runtime.state())
        };
        let mut runtime = Runtime::new_with_engine(engine, state, FuelConfig::default())?;
        runtime.instantiate_and_run(wasm, config_toml)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rengine_interfaces::db::MockStrategyRepository;

    const TEST_STRATEGY_BYTES: &[u8] =
        include_bytes!("../../../strategies-wasm/test_strategy_state.cwasm");

    // Helper to create a default State behind ParkingLot RwLock
    fn mk_state() -> Arc<ParkingLotRwLock<State>> {
        Arc::new(ParkingLotRwLock::new(State::default()))
    }

    #[tokio::test]
    async fn test_add_then_toggle_updates_db_and_memory() {
        // Arrange
        let state = mk_state();

        let id: StrategyId = "dummy-strategy".into();
        let enabled_initial = true;
        let enabled_after = false; // we'll toggle to this

        // Mock repo expectations
        let mut mock = MockStrategyRepository::new();
        mock.expect_list_strategies()
            .returning(|| Box::pin(async { Ok(Vec::new()) }));
        // Expect the add() persistence with exact payload
        mock.expect_add_strategy()
            .withf({
                let id = id.clone();
                move |s: &StrategyDb| {
                    s.enabled == enabled_initial
                        && s.strategy_name == id
                        && s.wasm == TEST_STRATEGY_BYTES.to_vec()
                }
            })
            .times(1)
            .returning(|_s| Box::pin(async { Ok(()) }));

        // Expect a single toggle to `enabled_after`
        mock.expect_set_enable()
            .withf(move |_, toggle| *toggle == enabled_after)
            .times(1)
            .returning(|_, _| Box::pin(async { Ok(()) }));

        // No list calls expected
        mock.expect_list_strategies().times(0);

        let repo: Arc<dyn StrategyRepository> = Arc::new(mock);
        let handler = StrategiesHandler::new(state, repo).await.expect("handler");

        // Act 1: add
        handler
            .add(
                id.clone(),
                TEST_STRATEGY_BYTES,
                enabled_initial,
                None,
                String::new(),
            )
            .await
            .unwrap();

        // Act 2: toggle
        handler
            .set_enabled(id.clone(), enabled_after)
            .await
            .unwrap();

        // Assert: in-memory state reflects toggle and keys are preserved
        let guard = handler.inner.read().await;
        let inner = &*guard;
        let sw = inner.strategies.get(&id).unwrap();

        assert_eq!(
            sw.enabled, enabled_after,
            "enabled flag should update after toggle()"
        );
    }
}

// #[cfg(test)]
// mod test {
//     use crate::strategies::StrategyWrapper;
//     use parking_lot::RwLock;
//     use rengine_types::{BalanceKey, State, StateUpdateKey};
//     use std::{collections::HashSet, sync::Arc};
//     use wasm_runtime::Runtime;
//
//     const STRATEGY_BYTES: &[u8] = include_bytes!("../../../strategies-wasm/simple_strategy.wasm");
//
//     #[test]
//     fn test_filter_strategy() {
//         let state: Arc<RwLock<State>> = Default::default();
//         let mut runtime = Runtime::new(state).unwrap();
//         let strategy = runtime.instantiate_strategy(STRATEGY_BYTES).unwrap();
//
//         let mut set = HashSet::new();
//         set.insert(StateUpdateKey::SetBalance(BalanceKey {
//             venue: "test".into(),
//             symbol: "eth".into(),
//         }));
//
//         let strat = StrategyWrapper {
//             keys: set.clone(),
//             strategy,
//         };
//
//         let result = strat.execute_with_filter(&set, &mut runtime).unwrap();
//         assert!(!result.is_empty());
//
//         let mut set = HashSet::new();
//         set.insert(StateUpdateKey::SetIndicator("test".into()));
//
//         let result = strat.execute_with_filter(&set, &mut runtime).unwrap();
//         assert!(result.is_empty());
//     }
// }
