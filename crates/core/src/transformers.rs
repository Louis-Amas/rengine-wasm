use anyhow::{anyhow, Result};
use chrono::{DateTime, TimeZone, Utc};
use parking_lot::RwLock as ParkingLotRwLock;
use rengine_interfaces::db::TransformerRepository;
use rengine_metrics::latencies::record_latency;
use rengine_types::{
    db::TransformerDb, ExecutionRequestsWithLogs, PublicTrade, State, StateUpdateKey,
    StrategyConfiguration, TransformerExecutionResult, TransformerId, VenueBookKey,
};
use serde::{Deserialize, Serialize};

/// Runtime view of a transformer for the control UI.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransformerInfo {
    pub id: TransformerId,
    pub enabled: bool,
    pub source: Option<String>,
    /// Current TOML config the plugin was initialised with. Shipped to the
    /// UI so operators can read/edit without rebuilding the component.
    #[serde(default)]
    pub config_toml: String,
}
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::RwLock;
use tracing::warn;
use wasm_runtime::{
    strategy::{LatencyIds, Strategy, StrategyRuntime},
    FuelConfig, Runtime,
};

struct TransformerWrapper {
    strategy: Strategy,
    /// Per-instance runtime (own `Store`, shared `Engine`); dropping the
    /// wrapper on redeploy frees the instance's wasm linear memory.
    runtime: Runtime,
    keys: HashSet<StateUpdateKey>,
    enabled: bool,
    interval: Option<Duration>,
    next_execution: Option<Instant>,
    utc_interval: Option<Duration>,
    next_utc_execution: Option<DateTime<Utc>>,
    cooldown: Option<Duration>,
    last_execution: Option<Instant>,
    latency_ids: LatencyIds,
    source: Option<String>,
    #[allow(dead_code)] // kept so re-instantiation (e.g. after restart) can reuse it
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
    ) -> Self {
        let mut interval = None;
        let mut utc_interval = None;
        for key in &config.triggers_keys {
            match key {
                StateUpdateKey::Timer { interval: i } => {
                    interval = Some(*i);
                }
                StateUpdateKey::UtcTimer { interval: i } => {
                    utc_interval = Some(*i);
                }
                _ => {}
            }
        }

        Self {
            strategy,
            runtime,
            keys: config.triggers_keys,
            enabled,
            interval,
            next_execution: None,
            utc_interval,
            next_utc_execution: None,
            cooldown: config.cooldown,
            last_execution: None,
            latency_ids: LatencyIds::new("transformer", id),
            source,
            config_toml,
        }
    }

    fn execute_with_filter(
        &mut self,
        updated_keys: &HashSet<StateUpdateKey>,
        now: Instant,
        utc_now: DateTime<Utc>,
    ) -> Result<ExecutionRequestsWithLogs> {
        if let Some(cooldown) = self.cooldown {
            if let Some(last_exec) = self.last_execution {
                if now < last_exec + cooldown {
                    return Ok(Default::default());
                }
            }
        }

        let mut should_run = !self.keys.is_disjoint(updated_keys);

        if let (Some(interval), Some(next_exec)) = (self.interval, self.next_execution) {
            if now >= next_exec {
                should_run = true;
                self.next_execution = Some(now + interval);
            }
        } else if let Some(interval) = self.interval {
            // First run or reset
            if self.next_execution.is_none() {
                self.next_execution = Some(now + interval);
            }
        }

        if let Some(interval) = self.utc_interval {
            let interval_chrono = chrono::Duration::from_std(interval)?;
            if let Some(next_exec) = self.next_utc_execution {
                if utc_now >= next_exec {
                    should_run = true;
                    let mut next = next_exec + interval_chrono;
                    // Skip missed intervals
                    while next <= utc_now {
                        next += interval_chrono;
                    }
                    self.next_utc_execution = Some(next);
                }
            } else {
                let now_ts =
                    utc_now.timestamp() * 1_000_000_000 + utc_now.timestamp_subsec_nanos() as i64;
                let interval_nanos = interval_chrono
                    .num_nanoseconds()
                    .ok_or_else(|| anyhow!("Interval too large"))?;

                if interval_nanos > 0 {
                    let remainder = now_ts % interval_nanos;
                    let next_ts = now_ts - remainder + interval_nanos;
                    let next_ts_secs = next_ts / 1_000_000_000;
                    let next_ts_nanos = (next_ts % 1_000_000_000) as u32;
                    self.next_utc_execution =
                        Utc.timestamp_opt(next_ts_secs, next_ts_nanos).single();
                }
            }
        }

        if should_run {
            self.runtime
                .execute(&self.strategy, Some(&self.latency_ids))
                .inspect(|_| {
                    self.last_execution = Some(now);
                })
        } else {
            Ok(Default::default())
        }
    }
}

struct TransformersHandlerInner {
    transformers: HashMap<TransformerId, TransformerWrapper>,
    runtime: Runtime,
    db: Arc<dyn TransformerRepository>,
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
        let mut lock = self.inner.write().await;

        // Sibling runtime (own Store, shared Engine) so the instance's memory is
        // freed when this wrapper is dropped on the next redeploy.
        let mut runtime =
            Runtime::new_with_engine(lock.runtime.engine(), lock.runtime.state(), FuelConfig::default())?;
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
        );

        lock.db
            .add_transformer(TransformerDb {
                enabled,
                wasm: wasm.to_vec(),
                transformer_name: id.to_string(),
                source,
                config_toml,
            })
            .await?;

        lock.transformers.insert(id, transformer);

        Ok(())
    }

    /// List every registered transformer along with its last-deployed source (if any).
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
        let mut lock = self.inner.write().await;

        lock.db.set_transformer_enable(&id, enabled).await?;

        let transformer = lock
            .transformers
            .get_mut(&id)
            .ok_or_else(|| anyhow!("missing transformer with id {id}"))?;

        transformer.enabled = enabled;

        Ok(())
    }

    /// Hot-swap the config of a running transformer. Re-runs `init` on
    /// the existing wasm instance with the new TOML; trigger keys /
    /// interval / cooldown are picked up immediately, and the plugin's
    /// state (which lives inside the component's linear memory) is
    /// reset — `init` in the guest macro writes a fresh
    /// `State::default()` on every call.
    pub async fn update_config(&self, id: TransformerId, config_toml: String) -> Result<()> {
        let mut lock = self.inner.write().await;
        let TransformersHandlerInner {
            transformers,
            runtime: _,
            db,
        } = &mut *lock;

        let transformer = transformers
            .get_mut(&id)
            .ok_or_else(|| anyhow!("missing transformer with id {id}"))?;

        let config = transformer
            .runtime
            .subscriptions(&transformer.strategy, &config_toml)?;

        db.set_transformer_config(&id, &config_toml).await?;

        transformer.keys = config.triggers_keys.clone();
        transformer.cooldown = config.cooldown;
        transformer.interval = None;
        transformer.utc_interval = None;
        for key in &config.triggers_keys {
            match key {
                StateUpdateKey::Timer { interval } => transformer.interval = Some(*interval),
                StateUpdateKey::UtcTimer { interval } => transformer.utc_interval = Some(*interval),
                _ => {}
            }
        }
        transformer.next_execution = None;
        transformer.next_utc_execution = None;
        transformer.last_execution = None;
        transformer.config_toml = config_toml;

        Ok(())
    }

    pub(crate) async fn execute_transformers(
        &self,
        keys: &HashSet<StateUpdateKey>,
        now: Instant,
        aggregated_trades: HashMap<VenueBookKey, Vec<PublicTrade>>,
    ) -> Vec<TransformerExecutionResult> {
        let mut results = vec![];
        let time = Utc::now();
        let TransformersHandlerInner {
            transformers,
            runtime: _,
            db: _,
        } = &mut *self.inner.write().await;

        // Each transformer now has its own store; share this tick's trade map
        // behind an `Arc` (one allocation) and hand a cheap clone to each
        // instance rather than deep-cloning the whole tape per transformer.
        let aggregated_trades = Arc::new(aggregated_trades);

        for (transformer_id, transformer) in transformers {
            if !transformer.enabled {
                continue;
            }

            // Set the current tick's flows (possibly empty) on this instance's
            // store; setting every tick prevents a non-trade tick from reading
            // last tick's tape.
            transformer
                .runtime
                .set_aggregated_trade_flows(aggregated_trades.clone());

            let transformer_start = Instant::now();
            match transformer.execute_with_filter(keys, now, time) {
                Ok(result) => {
                    record_latency(transformer.latency_ids.wasm_exec.clone(), transformer_start);

                    let result = TransformerExecutionResult {
                        emitted_at: time,
                        transformer_id: transformer_id.clone(),
                        execution_result: result,
                    };

                    results.push(result);
                }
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
        self.inner
            .write()
            .await
            .runtime
            .instantiate_and_run(wasm, config_toml)
    }
}
