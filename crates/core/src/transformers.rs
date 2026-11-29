use crate::schedule::{Schedule, SubscriptionIndex};
use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use parking_lot::RwLock as ParkingLotRwLock;
use rengine_interfaces::db::TransformerRepository;
use rengine_types::{
    db::TransformerDb, ExecutionRequestsWithLogs, PublicTrade, State, StateUpdateKey,
    StrategyConfiguration, TransformerExecutionResult, TransformerId, VenueBookKey,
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
pub struct TransformerInfo {
    pub id: TransformerId,
    pub enabled: bool,
    pub source: Option<String>,
    #[serde(default)]
    pub config_toml: String,
}

struct TransformerWrapper {
    strategy: Strategy,
    runtime: Runtime,
    schedule: Schedule,
    enabled: bool,
    latency_ids: LatencyIds,
    source: Option<String>,
    config_toml: String,
}

impl TransformerWrapper {
    fn new(
        id: &TransformerId,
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
            latency_ids: LatencyIds::new("transformer", id),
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

struct TransformersHandlerInner {
    transformers: HashMap<TransformerId, TransformerWrapper>,
    index: SubscriptionIndex<TransformerId>,
    candidate_scratch: Vec<TransformerId>,
    runtime: Runtime,
    db: Arc<dyn TransformerRepository>,
}

impl TransformersHandlerInner {
    fn rebuild_index(&mut self) {
        self.index.rebuild(
            self.transformers
                .iter()
                .map(|(id, w)| (id, &w.schedule, w.enabled)),
        );
    }
}

#[derive(Clone)]
pub struct TransformersHandler {
    inner: Arc<RwLock<TransformersHandlerInner>>,
}

impl TransformersHandler {
    pub(crate) async fn new(
        state: Arc<ParkingLotRwLock<State>>,
        db: Arc<dyn TransformerRepository>,
    ) -> Result<Self> {
        let handler = Self {
            inner: Arc::new(RwLock::new(TransformersHandlerInner {
                transformers: Default::default(),
                index: SubscriptionIndex::default(),
                candidate_scratch: Vec::new(),
                runtime: Runtime::new(state)?,
                db: db.clone(),
            })),
        };
        let transformers = db.list_transformers().await?;

        for transformer in transformers {
            if let Err(err) = handler
                .add(
                    transformer.transformer_name.into(),
                    &transformer.wasm,
                    transformer.enabled,
                    transformer.source,
                    transformer.config_toml,
                )
                .await
            {
                warn!(?err, "couldn't add transformer");
            }
        }

        Ok(handler)
    }

    pub async fn add(
        &self,
        id: TransformerId,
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
        let transformer = TransformerWrapper::new(
            &id,
            strategy,
            runtime,
            config,
            enabled,
            source.clone(),
            config_toml.clone(),
        )?;

        db.add_transformer(TransformerDb {
            enabled,
            wasm: wasm.to_vec(),
            transformer_name: id.to_string(),
            source,
            config_toml,
        })
        .await?;

        let mut lock = self.inner.write().await;
        lock.transformers.insert(id, transformer);
        lock.rebuild_index();

        Ok(())
    }

    pub async fn list(&self) -> Vec<TransformerInfo> {
        let lock = self.inner.read().await;
        lock.transformers
            .iter()
            .map(|(id, w)| TransformerInfo {
                id: id.clone(),
                enabled: w.enabled,
                source: w.source.clone(),
                config_toml: w.config_toml.clone(),
            })
            .collect()
    }

    pub async fn set_enabled(&self, id: TransformerId, enabled: bool) -> Result<()> {
        let db = self.inner.read().await.db.clone();
        db.set_transformer_enable(&id, enabled).await?;

        let mut lock = self.inner.write().await;
        let transformer = lock
            .transformers
            .get_mut(&id)
            .ok_or_else(|| anyhow!("missing transformer with id {id}"))?;

        transformer.enabled = enabled;
        lock.rebuild_index();

        Ok(())
    }

    pub async fn update_config(&self, id: TransformerId, config_toml: String) -> Result<()> {
        let db = self.inner.read().await.db.clone();
        let mut lock = self.inner.write().await;

        let transformer = lock
            .transformers
            .get_mut(&id)
            .ok_or_else(|| anyhow!("missing transformer with id {id}"))?;

        let config = transformer
            .runtime
            .subscriptions(&transformer.strategy, &config_toml)?;
        transformer.schedule = Schedule::from_config(config)?;
        transformer.config_toml = config_toml.clone();
        lock.rebuild_index();
        drop(lock);

        db.set_transformer_config(&id, &config_toml).await?;

        Ok(())
    }

    pub(crate) async fn execute_transformers(
        &self,
        keys: &HashSet<StateUpdateKey>,
        now: Instant,
        time: DateTime<Utc>,
        aggregated_trades: HashMap<VenueBookKey, Vec<PublicTrade>>,
    ) -> Vec<TransformerExecutionResult> {
        let TransformersHandlerInner {
            transformers,
            index,
            candidate_scratch,
            runtime: _,
            db: _,
        } = &mut *self.inner.write().await;

        if !index.has_any_for(keys) {
            return Vec::new();
        }

        index.collect_candidates(keys, candidate_scratch);
        let mut results = Vec::with_capacity(candidate_scratch.len());
        let aggregated_trades = Arc::new(aggregated_trades);

        for transformer_id in candidate_scratch.iter() {
            let Some(transformer) = transformers.get_mut(transformer_id) else {
                continue;
            };
            if !transformer.enabled {
                continue;
            }

            transformer
                .runtime
                .set_aggregated_trade_flows(aggregated_trades.clone());

            match transformer.execute_with_filter(keys, now, time) {
                Ok(Some(result)) => {
                    results.push(TransformerExecutionResult {
                        emitted_at: time,
                        transformer_id: transformer_id.clone(),
                        execution_result: result,
                    });
                }
                Ok(None) => {}
                Err(err) => warn!("error in transformer {err}"),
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
