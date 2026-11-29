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
    Action, Decimal, ExecutionLock, MultiCallId, State, Venue,
};
use safe_executor::SafeExecutor;
use serde_json::json;
use std::{
    collections::HashMap,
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
    evm_logs::EvmLogsRuntime, multicall::MulticallRuntime, FuelConfig, Multicall, Runtime, RwLock,
};

pub mod logs;


pub enum AnyEvmExecutor {
    Eoa(EvmExecutor),
    Safe(SafeExecutor),
}

impl AnyEvmExecutor {
    pub async fn execute(&self, lock: ExecutionLock, tx: Vec<u8>) -> Result<Option<Record>> {
        match self {
            Self::Eoa(executor) => executor.execute_evm_tx(lock, tx).await,
            Self::Safe(executor) => {
                executor.execute_evm_tx(lock, tx).await?;
                Ok(None)
            }
        }
    }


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


    pub tokens: Vec<TokenConfig>,

    pub monitored_accounts: Vec<Address>,

    pub monitored_spenders: Vec<Address>,
    pub generic_balance_every_x_block: u64,
    pub generic_allowance_every_x_block: u64,
}

pub struct EvmReaderHandler {
    pub reader: EvmReader,
    venue: Venue,
    multicall_repo: Arc<dyn MultiCallRepository>,
    evm_logs_repo: Arc<dyn EvmLogsRepository>,
    handles: Vec<JoinHandle<()>>,
    pub pending_tx_tx: Sender<PendingTx>,
}


#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MultiCallInfo {
    pub venue: String,
    pub id: String,
    pub source: Option<String>,
    pub config_toml: String,
}


#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct EvmLogInfo {
    pub venue: String,
    pub id: String,
    pub source: Option<String>,
}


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
        state: Arc<RwLock<State>>,
        multicall_repo: Arc<dyn MultiCallRepository>,
        evm_logs_repo: Arc<dyn EvmLogsRepository>,
        analytic_repo: Option<Arc<dyn AnalyticRepository>>,
        changes_tx: ChangesTx,
    ) -> Result<Self> {
        const MAX_CAPACITY_BROADCAST: usize = 10;

        let (reconnect_tx, reconnect_rx) = broadcast::channel(MAX_CAPACITY_BROADCAST);

        let http_url = config.http_url.clone();
        let provider = RootProvider::new_http(http_url.parse()?);

        let latest_block: alloy::rpc::types::Block =
            provider
                .get_block(BlockId::latest())
                .await?
                .with_context(|| anyhow!("missing latest block {config:?}"))?;

        let (latest_block_tx, latest_block_rx) = watch::channel(latest_block.header.into());

        let ws_client = EvmWebsocketClient::new(reconnect_tx, latest_block_tx, config.idle_timeout);
        let ws_url = config.ws_url.clone();
        let ws_handle = tokio::spawn(async move {
            ws_client.run(ws_url).await;
        });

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


    pub async fn update_multicall_config(
        &self,
        id: MultiCallId,
        config_toml: String,
    ) -> Result<()> {
        info!(%id, "updating multicall config");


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


                true
            }
            Err(_) => {
                tracing::warn!("reconnect rx channel is closed");
                false
            }
        }
    }


    async fn aggregate_multicalls_with_plan(
        &self,
        trigger_block_number: u64,
    ) -> (aggregate3Call, DispatchPlan) {
        let mut calls: Vec<Call3> = Vec::new();
        let mut plan: DispatchPlan = Vec::new();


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

    async fn do_call(&self, call: aggregate3Call) -> Result<Vec<MultiCallResult>> {
        let bytes = Bytes::from(call.abi_encode());
        let tx_request = TransactionRequest::default()
            .to(self.multicall_address)
            .input(bytes.into());

        let res = self.provider.call(tx_request).await?;
        <Array<MultiCallResult> as SolType>::abi_decode(&res).map_err(Into::into)
    }


    async fn dispatch_results(
        &self,
        results: Vec<MultiCallResult>,
        plan: &DispatchPlan,
    ) -> Result<()> {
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
                        match wrapper.reader.handle(slice) {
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
                increment_counter(format!("{}|evm", self.venue));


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

                match self.do_call(call).await {
                    Ok(results) => {
                        increment_counter(format!("{}|evm", self.venue));
                        if let Err(err) = self.dispatch_results(results, &plan).await {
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
        loop {
            tokio::select! {

                recv = reconnect_rx.recv() => {
                    if !Self::handle_reconnect(recv).await {
                        break;
                    }
                }


                changed = latest_block_rx.changed() => {
                    let latest_block_number = {
                        let latest_block = latest_block_rx.borrow_and_update();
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
                        let lock = tx.lock.clone();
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


                        send_changes(
                            &changes_tx,
                            vec![Action::EndExecution(lock, chain_id, last_block)],
                        );
                    });
                }
            }
        }
    }
}
