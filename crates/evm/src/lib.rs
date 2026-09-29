pub mod executor;
pub mod multicalls;
pub mod native_multicall;
pub mod revert;
pub mod safe_executor;
use crate::{types::NewHead, ws::EvmWebsocketClient};
use alloy::{
    dyn_abi::SolType,
    eips::BlockId,
    hex,
    primitives::{Address, Bytes},
    providers::{
        bindings::IMulticall3::{aggregate3Call, Result as MultiCallResult},
        Provider, RootProvider,
    },
    rpc::types::TransactionRequest,
    sol_types::{sol_data::Array, SolCall, SolEvent},
};
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use evm_types::{erc20::ERC20Mock::Transfer, Call3};
use executor::{EvmExecutor, PendingTx};
use native_multicall::NativeMulticallReader;
use rengine_config::{EvmReaderConfig, TokenConfig};
use rengine_interfaces::db::{AnalyticRepository, EvmLogsRepository, MultiCallRepository};
use rengine_metrics::counters::increment_counter;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    db::{EvmLogsDb, EvmTxDb, MultiCallDb, Record},
    evm::MulticallPluginConfig,
    Action, Decimal, ExecutionLabel, MultiCallId, Venue,
};
use safe_executor::SafeExecutor;
use serde_json::json;
use std::{
    collections::HashMap,
    future::IntoFuture,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{
        broadcast,
        mpsc::{channel, Receiver, Sender},
        watch, RwLock as TokioRwLock,
    },
    task::JoinHandle,
    time::interval,
};
use tracing::info;
use wasm_runtime::{
    evm_logs::EvmLogsRuntime, multicall::MulticallRuntime, FuelConfig, Multicall, Runtime,
};

pub mod logs;

/// Uniform handle over the two EVM execution backends so the engine can route
/// `ExecutionRequest::EvmTx` without caring whether the account signs directly
/// (`Eoa`) or relays through a Gnosis Safe.
pub enum AnyEvmExecutor {
    Eoa(EvmExecutor),
    Safe(SafeExecutor),
}

impl AnyEvmExecutor {
    pub async fn execute(&self, label: ExecutionLabel, tx: Vec<u8>) -> Result<Option<Record>> {
        match self {
            Self::Eoa(executor) => executor.execute_evm_tx(label, tx).await,
            Self::Safe(executor) => {
                executor.execute_evm_tx(label, tx).await?;
                Ok(None)
            }
        }
    }

    /// On-chain address whose balance should be monitored for this account.
    /// For an EOA executor that's the signer address; for a Safe executor
    /// that's the Safe contract itself (the EOA only forwards signatures).
    pub const fn monitored_address(&self) -> Address {
        match self {
            Self::Eoa(executor) => executor.from,
            Self::Safe(executor) => executor.safe_address,
        }
    }

    pub const fn chain_id(&self) -> u64 {
        match self {
            Self::Eoa(executor) => executor.chain_id,
            Self::Safe(executor) => executor.chain_id,
        }
    }
}
pub mod test_utils;
mod types;
mod ws;

struct MulticallReaderWrapper {
    config: MulticallPluginConfig,
    calls: Vec<Call3>,
    reader: Multicall,
    last_triggerd_block: Option<u64>,
    state: Vec<u8>,
    /// Per-instance runtime (own `Store`, shared `Engine`). Holding the store
    /// here means a redeploy / `update_multicall_config` drops the old wrapper
    /// and reclaims its wasm memory, instead of stranding it in the handler's
    /// shared store.
    runtime: Runtime,
}

type Readers = Arc<TokioRwLock<HashMap<MultiCallId, MulticallReaderWrapper>>>;

struct NativeReaderWrapper {
    reader: Box<dyn NativeMulticallReader>,
    last_triggerd_block: Option<u64>,
}

type NativeReaders = Arc<TokioRwLock<HashMap<String, NativeReaderWrapper>>>;

#[derive(Clone)]
pub struct EvmReader {
    pub provider: RootProvider,
    pub ws_url: String,
    pub http_url: String,
    pub chain_id: u64,
    pub venue: String,
    multicall_readers: Readers,
    native_multicall_readers: NativeReaders,
    log_readers: Arc<TokioRwLock<HashMap<String, JoinHandle<()>>>>,
    wasm_runtime: Arc<TokioRwLock<Runtime>>,

    pub multicall_address: Address,
    changes_tx: ChangesTx,

    tx_timeout: Duration,
    tx_poll_interval: Duration,
    pub analytic_repo: Option<Arc<dyn AnalyticRepository>>,

    /// Tokens the built-in generic balance + allowance readers monitor.
    /// Surfaced so the engine can build per-venue generic readers after the
    /// executor wiring is finalized.
    pub tokens: Vec<TokenConfig>,
    /// Extra holder addresses to monitor on top of any configured executor.
    pub monitored_accounts: Vec<Address>,
    /// Spenders for the generic allowance reader.
    pub monitored_spenders: Vec<Address>,
    pub generic_balance_every_x_block: u64,
    pub generic_allowance_every_x_block: u64,
    /// Pin the per-block `aggregate3` call to the trigger block so native
    /// readers get results with an exact block reference.
    pub pin_multicall_to_trigger_block: bool,
}

pub struct EvmReaderHandler {
    pub reader: EvmReader,
    venue: Venue,
    multicall_repo: Arc<dyn MultiCallRepository>,
    evm_logs_repo: Arc<dyn EvmLogsRepository>,
    handles: Vec<JoinHandle<()>>,
    pub pending_tx_tx: Sender<PendingTx>,
}

/// Control-plane descriptor for a persisted EVM multicall reader.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MultiCallInfo {
    pub venue: String,
    pub id: String,
    pub source: Option<String>,
    pub config_toml: String,
}

/// Control-plane descriptor for a persisted EVM log reader.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct EvmLogInfo {
    pub venue: String,
    pub id: String,
    pub source: Option<String>,
}

// --- tiny plan entry to remember which results belong to which reader ---
#[derive(Debug, Clone)]
enum PlanTarget {
    Wasm(MultiCallId),
    Native(String),
}

#[derive(Debug, Clone)]
struct PlanEntry {
    target: PlanTarget,
    start: usize,
    len: usize,
}

type DispatchPlan = Vec<PlanEntry>;

impl EvmReaderHandler {
    pub async fn try_new(
        venue: Venue,
        config: EvmReaderConfig,
        state: Arc<rengine_types::SharedState>,
        multicall_repo: Arc<dyn MultiCallRepository>,
        evm_logs_repo: Arc<dyn EvmLogsRepository>,
        analytic_repo: Option<Arc<dyn AnalyticRepository>>,
        changes_tx: ChangesTx,
    ) -> Result<Self> {
        const MAX_CAPACITY_BROADCAST: usize = 10;

        let (reconnect_tx, reconnect_rx) = broadcast::channel(MAX_CAPACITY_BROADCAST);

        let http_url = config.http_url.clone();
        let provider: RootProvider = RootProvider::new_http(http_url.parse()?);

        // Public providers can briefly advertise a head their backend has not
        // indexed yet. Retry startup reads, retaining a bounded failure path.
        let mut latest_block = None;
        for attempt in 0..3 {
            match tokio::time::timeout(
                Duration::from_secs(10),
                provider.get_block(BlockId::latest()).into_future(),
            )
            .await
            {
                Ok(Ok(Some(block))) => {
                    latest_block = Some(block);
                    break;
                }
                result => {
                    tracing::warn!(
                        chain_id = config.chain_id,
                        attempt,
                        ?result,
                        "initial HTTP head read failed"
                    );
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
        let latest_block = latest_block.with_context(|| {
            format!(
                "could not read initial head for chain {} after three attempts",
                config.chain_id
            )
        })?;

        let (latest_block_tx, latest_block_rx) =
            watch::channel::<NewHead>(latest_block.header.into());

        let ws_handle = if config.ws_url.is_empty() {
            anyhow::ensure!(
                !config.block_poll_interval.is_zero(),
                "block_poll_interval must be positive"
            );
            let poll_provider = provider.clone();
            let cadence = config.block_poll_interval;
            tokio::spawn(async move {
                // Keep the broadcast sender alive: closing it stops the reader.
                let _reconnect_tx = reconnect_tx;
                let mut ticks = interval(cadence);
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticks.tick().await;
                    match tokio::time::timeout(
                        Duration::from_secs(10),
                        rengine_metrics::observe(
                            format!("relay|{}|head_poll", config.chain_id),
                            poll_provider.get_block(BlockId::latest()).into_future(),
                        ),
                    )
                    .await
                    {
                        Ok(Ok(Some(block))) => {
                            let head: NewHead = block.header.into();
                            rengine_metrics::operational::progress(
                                &format!("relay|{}|head_poll", config.chain_id),
                                "progress",
                            );
                            latest_block_tx.send_if_modified(|previous| {
                                if previous.hash == head.hash {
                                    false
                                } else {
                                    *previous = head;
                                    true
                                }
                            });
                        }
                        // Do not advance checkpoints on failure. Their freshness
                        // expires naturally until a real new head arrives.
                        _ => tracing::warn!(
                            chain_id = config.chain_id,
                            "HTTP block poll failed; retrying"
                        ),
                    }
                    if latest_block_tx.is_closed() {
                        break;
                    }
                }
            })
        } else {
            let ws_client =
                EvmWebsocketClient::new(reconnect_tx, latest_block_tx, config.idle_timeout);
            let ws_url = config.ws_url.clone();
            tokio::spawn(async move {
                ws_client.run(ws_url).await;
            })
        };

        let (pending_tx_tx, pending_tx_rx) = channel(100);

        let reader = EvmReader {
            provider,
            ws_url: config.ws_url,
            http_url,
            chain_id: config.chain_id,
            venue: venue.to_string(),
            multicall_readers: Default::default(),
            native_multicall_readers: Default::default(),
            log_readers: Default::default(),
            wasm_runtime: Arc::new(TokioRwLock::new(Runtime::new(state)?)),
            multicall_address: config.multicall_address,
            changes_tx,
            tx_timeout: config.tx_timeout,
            tx_poll_interval: config.tx_poll_interval,
            analytic_repo,
            tokens: config.tokens,
            monitored_accounts: config.monitored_accounts,
            monitored_spenders: config.monitored_spenders,
            generic_balance_every_x_block: config.generic_balance_every_x_block,
            generic_allowance_every_x_block: config.generic_allowance_every_x_block,
            pin_multicall_to_trigger_block: config.pin_multicall_to_trigger_block,
        };

        let reader_clone = reader.clone();
        let handle = tokio::spawn(async move {
            reader_clone
                .run(latest_block_rx, reconnect_rx, pending_tx_rx)
                .await;
        });

        let handler = Self {
            reader,
            venue,
            multicall_repo,
            evm_logs_repo,
            handles: vec![handle, ws_handle],
            pending_tx_tx,
        };

        handler.load_multicall().await?;
        handler.load_evm_logs().await?;

        Ok(handler)
    }

    /// Abort every background task this handler owns (the block-processing
    /// loop and the `newHeads` WS pump). Called when a chain is replaced
    /// (RPC-url update / override) or removed so the old reader's tasks don't
    /// leak for the process lifetime. The spawned `log_readers` JoinHandles
    /// are aborted via [`EvmReaderHandler::remove_log_reader`]'s drop path on
    /// the next teardown; the block loop and WS pump are the long-lived ones
    /// that must be killed explicitly here.
    pub fn abort(&self) {
        for handle in &self.handles {
            handle.abort();
        }
    }

    async fn load_multicall(&self) -> Result<()> {
        let multicalls = self
            .multicall_repo
            .list_multicall(self.venue.clone())
            .await?;

        for call in multicalls {
            self.add_multicall_reader(call.name.into(), call.wasm, call.source, call.config_toml)
                .await?;
        }

        Ok(())
    }

    async fn load_evm_logs(&self) -> Result<()> {
        let logs = self.evm_logs_repo.list_evm_logs(self.venue.clone()).await?;

        for log in logs {
            self.add_log_reader(log.name, log.wasm, log.source).await?;
        }

        Ok(())
    }

    pub async fn add_multicall_reader(
        &self,
        id: MultiCallId,
        wasm: Vec<u8>,
        source: Option<String>,
        config_toml: String,
    ) -> Result<()> {
        info!("adding multicall reader with id {id}");
        // Build a sibling runtime (own Store, shared Engine) so this reader's
        // wasm memory is reclaimed when the wrapper is dropped on the next
        // redeploy / config update.
        let (engine, wasm_state) = {
            let g = self.reader.wasm_runtime.read().await;
            (g.engine(), g.state())
        };
        let mut runtime = Runtime::new_with_engine(engine, wasm_state, FuelConfig::default())?;
        let multicall = runtime.instantiate_multicall_reader(&wasm)?;
        let state = runtime.execute_multicall_reader_init(&multicall, &config_toml)?;

        let config = runtime.execute_multicall_reader_config(&multicall)?;
        let calls = runtime.execute_multicall_reader_requests(&multicall)?;

        info!(?config, ?calls, "decoded multicall config");

        let wrapper = MulticallReaderWrapper {
            config,
            calls,
            reader: multicall,
            last_triggerd_block: None,
            state,
            runtime,
        };

        if self
            .reader
            .multicall_readers
            .write()
            .await
            .insert(id.clone(), wrapper)
            .is_some()
        {
            tracing::info!("replace existing multicall reader {id:?}");

            // FIXME: This could cause race condition
            self.multicall_repo
                .remove_multicall_reader(self.venue.clone(), id.clone())
                .await?;
        }

        self.multicall_repo
            .add_multicall_reader(MultiCallDb {
                venue: self.venue.to_string(),
                name: id.to_string(),
                wasm,
                source,
                config_toml,
            })
            .await?;

        Ok(())
    }

    /// Hot-reload the per-instance TOML config of an existing multicall
    /// without rebuilding its wasm. The persisted row keeps its wasm/source;
    /// only the `config_toml` column is rewritten and the wasm is
    /// re-instantiated so the new config takes effect on the next block tick.
    pub async fn update_multicall_config(
        &self,
        id: MultiCallId,
        config_toml: String,
    ) -> Result<()> {
        info!(%id, "updating multicall config");

        // Pull the persisted row so we can re-instantiate from the existing
        // wasm + new config. Going through the repo (instead of cloning out
        // of the in-memory wrapper) keeps the DB as the source of truth.
        let rows = self
            .multicall_repo
            .list_multicall(self.venue.clone())
            .await?;
        let row = rows
            .into_iter()
            .find(|m| id == m.name)
            .ok_or_else(|| anyhow!("multicall {id} not found for venue {}", self.venue))?;

        let (engine, wasm_state) = {
            let g = self.reader.wasm_runtime.read().await;
            (g.engine(), g.state())
        };
        let mut runtime = Runtime::new_with_engine(engine, wasm_state, FuelConfig::default())?;
        let multicall = runtime.instantiate_multicall_reader(&row.wasm)?;
        let state = runtime.execute_multicall_reader_init(&multicall, &config_toml)?;
        let config = runtime.execute_multicall_reader_config(&multicall)?;
        let calls = runtime.execute_multicall_reader_requests(&multicall)?;

        let wrapper = MulticallReaderWrapper {
            config,
            calls,
            reader: multicall,
            last_triggerd_block: None,
            state,
            runtime,
        };

        self.reader
            .multicall_readers
            .write()
            .await
            .insert(id.clone(), wrapper);

        self.multicall_repo
            .set_multicall_config(self.venue.clone(), id, &config_toml)
            .await?;

        Ok(())
    }

    pub async fn add_log_reader(
        &self,
        id: String,
        wasm: Vec<u8>,
        source: Option<String>,
    ) -> Result<()> {
        info!("adding log reader with id {id}");

        let (state, engine) = {
            let guard = self.reader.wasm_runtime.read().await;
            (
                guard.store.data().inner.state.clone(),
                // Reuse the handler's existing Engine (cheap Arc clone) instead
                // of standing up a brand-new Engine — with its own Cranelift
                // init and code cache — for every log reader.
                guard.engine.clone(),
            )
        };

        let mut runtime = Runtime::new_with_engine(engine, state, FuelConfig::default())?;
        let evm_logs = runtime.instantiate_evm_logs(&wasm)?;

        let log_reader = logs::LogReader::new(evm_logs, runtime)?;
        let ws_url = self.reader.ws_url.clone();
        let (tx, mut rx) = channel(100);

        let changes_tx = self.reader.changes_tx.clone();
        let venue = self.reader.venue.clone();
        let chain_id = self.reader.chain_id;

        let handle = tokio::spawn(async move {
            let reader_task = logs::run_log_reader(ws_url, log_reader, tx);
            let forwarder_task = async {
                while let Some(actions) = rx.recv().await {
                    send_changes(&changes_tx, actions);
                }
                Ok::<(), anyhow::Error>(())
            };

            tokio::select! {
                res = reader_task => {
                    if let Err(e) = res {
                        tracing::error!(%venue, chain_id, "log reader error: {e:?}");
                    }
                }
                _ = forwarder_task => {}
            }
        });

        self.reader
            .log_readers
            .write()
            .await
            .insert(id.clone(), handle);

        self.evm_logs_repo
            .add_evm_logs(EvmLogsDb {
                venue: self.venue.to_string(),
                name: id,
                wasm,
                source,
            })
            .await?;

        Ok(())
    }

    /// Persisted multicall readers for this venue, surfaced for the control UI.
    pub async fn list_multicalls(&self) -> Result<Vec<MultiCallInfo>> {
        let rows = self
            .multicall_repo
            .list_multicall(self.venue.clone())
            .await?;
        Ok(rows
            .into_iter()
            .map(|m| MultiCallInfo {
                venue: m.venue,
                id: m.name,
                source: m.source,
                config_toml: m.config_toml,
            })
            .collect())
    }

    /// Persisted EVM log readers for this venue, surfaced for the control UI.
    pub async fn list_evm_logs(&self) -> Result<Vec<EvmLogInfo>> {
        let rows = self.evm_logs_repo.list_evm_logs(self.venue.clone()).await?;
        Ok(rows
            .into_iter()
            .map(|m| EvmLogInfo {
                venue: m.venue,
                id: m.name,
                source: m.source,
            })
            .collect())
    }

    pub async fn remove_multicall_reader(&self, id: MultiCallId) -> Result<()> {
        info!("removing multicall reader with id {id}");
        let mut readers = self.reader.multicall_readers.write().await;
        let existed = readers.remove(&id).is_some();
        drop(readers);

        if existed {
            // Remove from persistent storage as well
            self.multicall_repo
                .remove_multicall_reader(self.venue.clone(), id.clone())
                .await?;
            info!("removed multicall reader {id}");
        } else {
            tracing::warn!(reader_id = ?id, "attempted to remove non-existent multicall reader");
        }

        Ok(())
    }

    pub async fn remove_log_reader(&self, id: String) -> Result<()> {
        info!("removing log reader with id {id}");
        let mut readers = self.reader.log_readers.write().await;
        if let Some(handle) = readers.remove(&id) {
            handle.abort();

            self.evm_logs_repo
                .remove_evm_logs(self.venue.clone(), id.clone())
                .await?;
            info!("removed log reader {id}");
        } else {
            tracing::warn!(reader_id = ?id, "attempted to remove non-existent log reader");
        }
        Ok(())
    }

    /// Register an in-process multicall reader. Native readers are not
    /// persisted in `MultiCallRepository` — they're rebuilt every time the
    /// engine boots from configuration / the executor wiring.
    pub async fn add_native_multicall_reader(
        &self,
        id: impl Into<String>,
        reader: Box<dyn NativeMulticallReader>,
    ) {
        let id = id.into();
        info!("adding native multicall reader with id {id}");
        self.reader.native_multicall_readers.write().await.insert(
            id,
            NativeReaderWrapper {
                reader,
                last_triggerd_block: None,
            },
        );
    }

    pub fn stop(&self) {
        for h in &self.handles {
            h.abort();
        }
    }
}

/// Should a reader with the given `every_x_block` cadence fire at this block?
///
/// `every_x_block <= 1` means "fire on every new head". Otherwise we require
/// at least that many blocks to have passed since the last trigger.
fn should_trigger_reader(every_x_block: u64, last_block: Option<u64>, now: u64) -> bool {
    match last_block {
        None => true,
        Some(last) => {
            if every_x_block <= 1 {
                true
            } else {
                now.saturating_sub(last) >= every_x_block
            }
        }
    }
}

impl EvmReader {
    async fn handle_reconnect(recv: Result<(), broadcast::error::RecvError>) -> bool {
        match recv {
            Ok(_) => {
                // Handle reconnect signal (placeholder).
                // If you need to act on reconnect, do it here.
                true
            }
            Err(_) => {
                tracing::warn!("reconnect rx channel is closed");
                false
            }
        }
    }

    // Build the on-chain call AND a plan that says where each reader's results live in the flat array.
    async fn aggregate_multicalls_with_plan(
        &self,
        trigger_block_number: u64,
    ) -> (aggregate3Call, DispatchPlan) {
        let mut calls: Vec<Call3> = Vec::new();
        let mut plan: DispatchPlan = Vec::new();

        // WASM-backed readers
        {
            let mut readers = self.multicall_readers.write().await;
            for (id, wrapper) in readers.iter_mut() {
                if wrapper.calls.is_empty() {
                    continue;
                }
                if !should_trigger_reader(
                    wrapper.config.every_x_block,
                    wrapper.last_triggerd_block,
                    trigger_block_number,
                ) {
                    continue;
                }

                let start = calls.len();
                calls.extend(wrapper.calls.iter().cloned());
                let len = calls.len() - start;
                wrapper.last_triggerd_block = Some(trigger_block_number);

                plan.push(PlanEntry {
                    target: PlanTarget::Wasm(id.clone()),
                    start,
                    len,
                });
            }
        }

        // Native (in-process) readers
        {
            let mut readers = self.native_multicall_readers.write().await;
            for (id, wrapper) in readers.iter_mut() {
                let config = wrapper.reader.config();
                if !should_trigger_reader(
                    config.every_x_block,
                    wrapper.last_triggerd_block,
                    trigger_block_number,
                ) {
                    continue;
                }

                let reader_calls = wrapper.reader.requests();
                if reader_calls.is_empty() {
                    continue;
                }

                let start = calls.len();
                calls.extend(reader_calls);
                let len = calls.len() - start;
                wrapper.last_triggerd_block = Some(trigger_block_number);

                plan.push(PlanEntry {
                    target: PlanTarget::Native(id.clone()),
                    start,
                    len,
                });
            }
        }

        (aggregate3Call { calls }, plan)
    }

    /// Issue the aggregate call. When `pin_multicall_to_trigger_block` is
    /// set the `eth_call` is executed against `trigger_block`; if the node
    /// rejects that (e.g. a load-balanced RPC that has not seen the head
    /// yet) we fall back to `latest` and report `pinned = false` so readers
    /// that need an exact observation boundary can flag the result.
    ///
    /// Returns the results and whether they are pinned to `trigger_block`.
    async fn do_call(
        &self,
        call: aggregate3Call,
        trigger_block: u64,
    ) -> Result<(Vec<MultiCallResult>, bool)> {
        let bytes = Bytes::from(call.abi_encode());
        let tx_request = TransactionRequest::default()
            .to(self.multicall_address)
            .input(bytes.into());

        if self.pin_multicall_to_trigger_block {
            match rengine_metrics::observe(
                format!("relay|{}|rpc_multicall_pinned", self.chain_id),
                async {
                    self.provider
                        .call(tx_request.clone())
                        .block(BlockId::number(trigger_block))
                        .await
                },
            )
            .await
            {
                Ok(res) => {
                    increment_counter(format!("relay|{}|multicall|pinned_ok", self.chain_id));
                    let decoded = <Array<MultiCallResult> as SolType>::abi_decode(&res)?;
                    return Ok((decoded, true));
                }
                Err(err) => {
                    increment_counter(format!("relay|{}|multicall|pinned_failed", self.chain_id));
                    increment_counter(format!("relay|{}|multicall|retry", self.chain_id));
                    tracing::warn!(
                        venue = %self.venue,
                        chain_id = self.chain_id,
                        trigger_block,
                        ?err,
                        "pinned multicall failed; retrying unpinned"
                    );
                }
            }
        }

        let res = rengine_metrics::observe(
            format!("relay|{}|rpc_multicall_unpinned", self.chain_id),
            async { self.provider.call(tx_request).await },
        )
        .await?;
        increment_counter(format!("relay|{}|multicall|unpinned_ok", self.chain_id));
        let decoded = <Array<MultiCallResult> as SolType>::abi_decode(&res)?;
        Ok((decoded, false))
    }

    // Map results back to each reader using the plan, routing to either the
    // WASM runtime or the in-process `NativeMulticallReader` impl as needed.
    async fn dispatch_results(
        &self,
        results: Vec<MultiCallResult>,
        plan: &DispatchPlan,
        trigger_block: u64,
        pinned: bool,
    ) -> Result<()> {
        let _timer = rengine_metrics::operational::Timer::new(format!(
            "relay|{}|multicall_decode_dispatch",
            self.chain_id
        ));
        let expected: usize = plan.iter().map(|e| e.len).sum();
        if expected != results.len() {
            bail!(
                "multicall results mismatch: got {}, expected {}",
                results.len(),
                expected
            );
        }

        let mut wasm_readers = self.multicall_readers.write().await;
        let native_readers = self.native_multicall_readers.read().await;

        let mut changes = vec![];
        for entry in plan {
            let slice = &results[entry.start..entry.start + entry.len];
            match &entry.target {
                PlanTarget::Wasm(id) => {
                    if let Some(wrapper) = wasm_readers.get_mut(id) {
                        // Run on the reader's own runtime/store.
                        let (new_state, result) = wrapper.runtime.execute_multicall_reader_handle(
                            &wrapper.reader,
                            &wrapper.state,
                            slice,
                        )?;
                        wrapper.state = new_state;
                        changes.extend(result);
                    } else {
                        tracing::warn!(venue = %self.venue, chain_id = self.chain_id, reader_id = ?id, "wasm multicall reader missing during dispatch");
                    }
                }
                PlanTarget::Native(id) => {
                    if let Some(wrapper) = native_readers.get(id) {
                        match wrapper.reader.handle_at_block(trigger_block, pinned, slice) {
                            Ok(actions) => changes.extend(actions),
                            Err(err) => {
                                tracing::error!(venue = %self.venue, chain_id = self.chain_id, reader_id = ?id, ?err, "native multicall reader failed");
                            }
                        }
                    } else {
                        tracing::warn!(venue = %self.venue, chain_id = self.chain_id, reader_id = ?id, "native multicall reader missing during dispatch");
                    }
                }
            }
        }

        send_changes(&self.changes_tx, changes);

        Ok(())
    }

    async fn handle_latest_block_change(
        &self,
        latest_block_number: u64,
        changed: Result<(), watch::error::RecvError>,
    ) -> bool {
        match changed {
            Ok(()) => {
                rengine_metrics::operational::progress(
                    &format!("relay|{}|block_reader", self.chain_id),
                    "progress",
                );
                increment_counter(format!("{}|evm", self.venue));

                // Publish the new head as an indicator before dispatching
                // this block's multicalls, so any component reading
                // `evm:{venue}:block_number` during `handle` sees the block
                // its results were computed against.
                send_changes(
                    &self.changes_tx,
                    vec![Action::SetIndicator(
                        format!("evm:{}:block_number", self.venue).into(),
                        Decimal::from(latest_block_number),
                    )],
                );

                let (call, plan) = self
                    .aggregate_multicalls_with_plan(latest_block_number)
                    .await;

                if call.calls.is_empty() {
                    return true;
                }

                match rengine_metrics::observe(
                    format!("relay|{}|multicall", self.chain_id),
                    self.do_call(call, latest_block_number),
                )
                .await
                {
                    Ok((results, pinned)) => {
                        increment_counter(format!("{}|evm", self.venue));
                        if let Err(err) = self
                            .dispatch_results(results, &plan, latest_block_number, pinned)
                            .await
                        {
                            tracing::error!(venue = %self.venue, chain_id = self.chain_id, ?err, "error dispatching multicall results");
                        }
                    }
                    Err(err) => {
                        increment_counter(format!("{}|evm", self.venue));
                        tracing::error!(venue = %self.venue, chain_id = self.chain_id, ?err, "error when doing rpc calls");
                    }
                }

                true
            }
            Err(_) => {
                tracing::error!(venue = %self.venue, chain_id = self.chain_id, "latest block watch channel failed");
                false
            }
        }
    }

    pub async fn run(
        self,
        mut latest_block_rx: watch::Receiver<NewHead>,
        mut reconnect_rx: broadcast::Receiver<()>,
        mut pending_tx_rx: Receiver<PendingTx>,
    ) {
        let task =
            rengine_metrics::operational::Task::new(format!("block_reader|{}", self.chain_id));
        let mut previous_processed = None;
        loop {
            tokio::select! {
                // Reconnect signal received
                recv = reconnect_rx.recv() => {
                    if !Self::handle_reconnect(recv).await {
                        break;
                    }
                }

                // New head available
                changed = latest_block_rx.changed() => {
                    let latest_block_number = {
                        let latest_block = latest_block_rx.borrow_and_update();
                        if changed.is_ok() {
                            let received: chrono::DateTime<Utc> = latest_block.received_at.into();
                            let produced: chrono::DateTime<Utc> = latest_block.timestamp.into();
                            if let Some(ns) = (received - produced).num_nanoseconds().filter(|n| *n >= 0) {
                                rengine_metrics::latencies::record_latency_nanos(format!("relay|{}|block_detection", self.chain_id), ns as u64);
                            }
                            rengine_metrics::operational::age_since(format!("relay|{}|head_delivery_to_processing", self.chain_id), received);
                            if let Some(previous) = previous_processed {
                                let skipped = latest_block.number.saturating_sub(previous).saturating_sub(1);
                                rengine_metrics::counters::add_counter(format!("relay|{}|blocks_coalesced_or_missed", self.chain_id), skipped);
                            }
                            previous_processed = Some(latest_block.number);
                            rengine_metrics::counters::set_gauge(format!("relay|{}|processed_block", self.chain_id), latest_block.number);
                            task.progress();
                        }
                        latest_block.number
                    };

                    if !self.handle_latest_block_change(latest_block_number, changed).await {
                        break;
                    }
                }

                Some(tx) = pending_tx_rx.recv() => {
                    let provider = self.provider.clone();
                    let timeout = self.tx_timeout;
                    let poll_interval = self.tx_poll_interval;
                    let analytic_repo = self.analytic_repo.clone();
                    let changes_tx = self.changes_tx.clone();
                    tokio::spawn(async move {
                        let start = Instant::now();
                        let mut interval = interval(poll_interval);
                        let label = tx.label.clone();
                        let chain_id = tx.chain_id;
                        let mut last_block: u64 = 0;

                        loop {
                            interval.tick().await;
                            if start.elapsed() > timeout {
                                let _ = tx.result_sender.send(Err(anyhow::anyhow!("tx timeout")));
                                break;
                            }

                            match provider.get_transaction_receipt(tx.hash).await {
                                Ok(Some(receipt)) => {
                                    let error = if receipt.status() { None } else { Some("tx reverted".to_string()) };

                                    let mut transfers = vec![];
                                    for log in receipt.inner.logs() {
                                        if let Ok(transfer) = Transfer::decode_raw_log(log.topics(), &log.data().data) {
                                            transfers.push(json!({
                                                "from": transfer.from.to_string(),
                                                "to": transfer.to.to_string(),
                                                "value": transfer.value.to_string(),
                                                "token": log.address().to_string()
                                            }));
                                        }
                                    }

                                    let transfers_json = if transfers.is_empty() {
                                        None
                                    } else {
                                        Some(serde_json::json!({ "data": transfers }).to_string())
                                    };

                                    last_block = receipt.block_number.unwrap_or_default();

                                    let record = EvmTxDb {
                                        created_at: Utc::now(),
                                        tx_hash: tx.hash.to_string(),
                                        block_number: last_block,
                                        nonce: tx.nonce,
                                        from: tx.from.to_string(),
                                        to: tx.to.map(|t| t.to_string()).unwrap_or_default(),
                                        value: tx.value.to_string(),
                                        gas_limit: tx.gas_limit,
                                        gas_price: Some(receipt.effective_gas_price.to_string()),
                                        max_fee_per_gas: tx.max_fee_per_gas.map(|v| v.to_string()),
                                        max_priority_fee_per_gas: tx.max_priority_fee_per_gas.map(|v| v.to_string()),
                                        data: hex::encode(&tx.data),
                                        error,
                                        transfers: transfers_json,
                                    };

                                    if let Some(repo) = &analytic_repo {
                                        let _ = repo.batch_insert(vec![Record::EvmTx(record)]).await;
                                    }

                                    if receipt.status() {
                                         let _ = tx.result_sender.send(Ok(()));
                                    } else {
                                         let _ = tx.result_sender.send(Err(anyhow::anyhow!("tx reverted")));
                                    }
                                    break;
                                }
                                Ok(None) => continue,
                                Err(_) => {
                                    continue;
                                }
                            }
                        }

                        // Notify the engine that this labeled execution is done
                        // (regardless of success / revert / timeout) so it can
                        // clear `State.pending_transactions`.
                        send_changes(
                            &changes_tx,
                            vec![Action::EndExecution(label, chain_id, last_block)],
                        );
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{deploy_erc20_mock, deploy_multicall3};
    use alloy::{
        node_bindings::Anvil,
        primitives::B256,
        providers::{ext::AnvilApi, ProviderBuilder},
        signers::local::PrivateKeySigner,
    };
    use rengine_interfaces::db::{
        MockAnalyticRepository, MockEvmLogsRepository, MockMultiCallRepository,
    };
    use rengine_types::Timestamp;
    use rengine_utils::init_logging;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::{broadcast, mpsc::unbounded_channel, watch};

    /// Sanity test for the WebSocket client: it should stream `newHeads` from Anvil.
    #[tokio::test]
    async fn evm_ws_streams_new_heads_from_anvil() {
        // 1) Launch a local Anvil
        let anvil = Anvil::new().spawn();
        let ws_url = anvil.ws_endpoint();
        let http_url = anvil.endpoint();

        // 2) Wire up broadcast (reconnect) + watch (latest block)
        let (reconnect_tx, _reconnect_rx) = broadcast::channel::<()>(8);

        let init_head = NewHead {
            received_at: rengine_types::Timestamp::now(),
            number: 0,
            timestamp: Timestamp::now(),
            hash: B256::ZERO,
        };
        let (latest_block_tx, mut latest_block_rx) = watch::channel(init_head);

        // 3) Start WS client
        let client = EvmWebsocketClient::new(
            reconnect_tx.clone(),
            latest_block_tx,
            Duration::from_secs(10),
        );
        let ws_task = tokio::spawn(async move {
            let _ = client.run(ws_url).await;
        });

        // 4) Give it a moment to subscribe
        tokio::time::sleep(Duration::from_millis(250)).await;

        // 5) Mine a few blocks to trigger newHeads
        let http = ProviderBuilder::new().connect_http(http_url.parse().unwrap());
        http.anvil_mine(Some(3), None).await.unwrap();

        // 6) Observe a head > 0
        let observed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                latest_block_rx.changed().await.unwrap();
                let head = latest_block_rx.borrow().clone();
                if head.number > 0 {
                    break head;
                }
            }
        })
        .await
        .expect("timed out waiting for newHeads");

        assert!(observed.number >= 1, "expected mined block number >= 1");
        assert_ne!(observed.hash, B256::ZERO, "expected non-zero block hash");

        // 7) Cleanup
        ws_task.abort();
    }

    const TEST_WASM_READER_BYTES: &[u8] =
        include_bytes!("../../../evm_multicalls_wasm/test_multicall.cwasm");

    #[tokio::test]
    async fn evm_reader_handler_reacts_to_new_heads() {
        init_logging();
        // Anvil node
        let anvil = Anvil::new().spawn();
        let ws_url = anvil.ws_endpoint();
        let http_url = anvil.endpoint();

        let signer: PrivateKeySigner = anvil.keys()[0].clone().into();

        let http = ProviderBuilder::new()
            .wallet(signer)
            .connect_http(anvil.endpoint().parse().unwrap());

        let multicall_address = deploy_multicall3(&http).await.unwrap();
        let _erc20_mock_address = deploy_erc20_mock(&http).await.unwrap();

        // Minimal config; using Address::ZERO as the multicall address is fine —
        // eth_call to a non-contract returns empty bytes on Anvil.
        let cfg = EvmReaderConfig {
            ws_url,
            http_url,
            block_poll_interval: std::time::Duration::from_secs(1),
            idle_timeout: Duration::from_secs(10),
            multicall_address,
            chain_id: 31337,
            tx_timeout: Duration::from_secs(60),
            tx_poll_interval: Duration::from_secs(1),
            use_default_tokens: false,
            tokens: vec![],
            monitored_accounts: vec![],
            monitored_spenders: vec![],
            generic_balance_every_x_block: 1,
            generic_allowance_every_x_block: 1,
            pin_multicall_to_trigger_block: false,
        };

        // State for WASM runtime (assumes Default)
        let state = Arc::new(rengine_types::SharedState::default());

        let (tx, mut rx) = unbounded_channel();

        let mut mock_repo = MockMultiCallRepository::default();
        mock_repo
            .expect_list_multicall()
            .withf(|venue| venue == "test")
            .returning(|_| Box::pin(async { Ok(vec![]) }));
        mock_repo
            .expect_add_multicall_reader()
            .withf(|_| true)
            .times(2)
            .returning(|_| Box::pin(async { Ok(()) }));
        let repo = Arc::new(mock_repo);
        let analytic_repo = Arc::new(MockAnalyticRepository::default());
        let mut mock_evm_logs_repo = MockEvmLogsRepository::default();
        mock_evm_logs_repo
            .expect_list_evm_logs()
            .returning(|_| Box::pin(async { Ok(vec![]) }));
        let evm_logs_repo = Arc::new(mock_evm_logs_repo);

        // Start the handler (spawns WS + reader loops)
        let handler = EvmReaderHandler::try_new(
            "test".into(),
            cfg,
            state,
            repo,
            evm_logs_repo,
            Some(analytic_repo),
            tx,
        )
        .await
        .expect("failed to init EvmReaderHandler");

        tokio::time::sleep(Duration::from_millis(20)).await;

        // Initial aggregate call set should be empty (no readers added)
        let (agg, _plan) = handler.reader.aggregate_multicalls_with_plan(0).await;

        assert!(agg.calls.is_empty(), "no multicall readers registered yet");

        handler
            .add_multicall_reader(
                "test-reader".into(),
                TEST_WASM_READER_BYTES.to_vec(),
                None,
                String::new(),
            )
            .await
            .unwrap();

        handler
            .add_multicall_reader(
                "test-reader2".into(),
                TEST_WASM_READER_BYTES.to_vec(),
                None,
                String::new(),
            )
            .await
            .unwrap();

        http.anvil_mine(None, None).await.unwrap();

        let result = rx.recv().await.unwrap();

        assert_eq!(result.len(), 2);

        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
