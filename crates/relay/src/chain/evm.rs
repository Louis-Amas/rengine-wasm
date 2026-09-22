//! EVM implementation of [`RelayChainReader`] plus the pinned balance
//! multicall reader.
//!
//! * [`EvmRelayReader`] reuses the venue's `RootProvider` for heads,
//!   pinned balance reads, transaction evidence (`eth_getTransactionByHash`,
//!   `eth_getTransactionReceipt`, block header, optional traces) and
//!   order-independent activity discovery (`eth_getLogs` transfer scans plus
//!   `trace_filter` where the node offers it).
//! * [`RelayBalanceMulticall`] rides the venue's per-block `aggregate3`
//!   batch and emits balance checkpoints at the trigger block.
//! * `derive` holds the pure transaction → evidence derivation, `discovery`
//!   the pure discovery helpers; both are unit-tested from fixtures without a
//!   node.
//!
//! What this reader knowingly cannot see (reported as gaps, never guessed):
//!
//! * tokens that change balances without a standard `Transfer` log
//!   (rebasing tokens, fee-on-transfer side effects, non-standard events);
//! * internal native transfers when tracing is off or the RPC does not offer
//!   `debug_traceTransaction` / `trace_transaction` at all (`TraceUnavailable`
//!   on every execution plus one wallet gap per chain), and those of a
//!   single execution whose trace call failed or was declined — geth's
//!   "historical state not available in path scheme yet", a timeout
//!   (`TraceUnavailable` on that execution only; the next one asks again).
//!   Only a method-level refusal (JSON-RPC `-32601`, "method not found",
//!   "the method … does not exist/is not available") is remembered;
//! * native inflows/outflows and gas spend during activity discovery when
//!   `trace_filter` is unavailable — transfer-log scans only find ERC-20
//!   activity;
//! * activity in the most recent `finality_confirmations` blocks: discovery
//!   pages stop at `head - finality_confirmations`, so a reorg cannot slip a
//!   transaction into a block the cursor has already passed. Discovery lags
//!   the head by the finality distance; order-linked executions are fetched
//!   directly and do not wait;
//! * ERC-721 / ERC-1155 movements (non-fungible; flagged when they touch a
//!   tracked wallet);
//! * chain-specific transaction envelopes the Ethereum RPC types cannot
//!   decode (OP-stack deposit transactions, type `0x7e`): `fetch_execution`
//!   fails with an error the tracker records as an RPC gap and retries.

mod derive;
mod discovery;
mod multicall;
#[cfg(test)]
mod tests;

pub use multicall::RelayBalanceMulticall;

use crate::{
    chain::{
        ActivityPage, ChainHead, DiscoveryWindow, ExecutionEvidence, RelayChainReader, TrackedSet,
    },
    config::ResolvedChain,
};
use alloy::{
    eips::{BlockId, BlockNumberOrTag},
    primitives::{Address as EvmAddress, B256, U256},
    providers::{
        ext::{DebugApi, TraceApi},
        Provider, RootProvider,
    },
    rpc::types::{
        trace::{
            filter::{TraceFilter, TraceFilterMode},
            geth::{CallConfig, CallFrame, GethDebugTracingOptions},
            parity::LocalizedTransactionTrace,
        },
        Filter, Log, TransactionReceipt, TransactionRequest,
    },
    sol_types::{SolCall, SolEvent, SolValue},
    transports::TransportError,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use derive::{
    derive_execution, l1_fee_from_receipt_json, to_evm, tx_id, u256_to_raw, unix_to_timestamp,
    ExecutionInputs, TraceEvidence,
};
use discovery::{
    apply_limit, classify_refusal, is_method_refused, is_result_cap_error, native_activity_hashes,
    page_bounds, parse_cursor, Discovered, Refusal,
};
use evm_types::erc20::ERC20Mock::{balanceOfCall, Transfer};
use futures::future::{join_all, try_join_all};
use multicall::{batch_plan, BatchEntry};
use rengine_config::TraceMode;
use rengine_types::{
    relay::{
        AssetRegistry, BalanceCheckpoint, ChainId, ChainPoint, CoverageGap, CoverageScope, GapKind,
        ObservationSource, RawUnits, TxId, VmKind, WalletAddress, WalletKey,
    },
    Timestamp,
};
use serde_json::Value;
use std::{
    result::Result as StdResult,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tracing::{debug, warn};

/// Blocks per `eth_getLogs` / `trace_filter` page during activity
/// discovery. Pages shrink automatically when the node caps the result set.
pub const ACTIVITY_CHUNK_BLOCKS: u64 = 2_000;

/// Which methods the RPC endpoint does not have. Learned once per process so
/// a node without tracing is not asked again on every transaction. Set only
/// on a method-level refusal ([`Refusal::Method`]); a call the node declined
/// or failed for its own reasons is retried on the next execution.
#[derive(Debug, Default)]
struct RpcSupport {
    debug_trace_missing: AtomicBool,
    trace_transaction_missing: AtomicBool,
    trace_filter_missing: AtomicBool,
    /// `TraceUnavailable` wallet gaps are emitted once per chain; later
    /// executions carry only the evidence gap.
    trace_gap_reported: AtomicBool,
}

/// One failed trace call and whether the endpoint refused the method itself
/// (as opposed to this call).
#[derive(Debug)]
struct TraceFailure {
    detail: String,
    method_missing: bool,
}

/// Reads transactions, receipts, transfer logs and (when available) call
/// traces from the venue's existing RPC provider.
pub struct EvmRelayReader {
    provider: RootProvider,
    chain: ResolvedChain,
    registry: Arc<AssetRegistry>,
    rpc_support: RpcSupport,
}

enum LogsError {
    /// The node capped the result set: retry with a smaller range.
    Capped(String),
    Rpc(anyhow::Error),
}

enum NativeDiscovery {
    Found(Discovered),
    /// No block-range native transfer index on this endpoint (trace mode or
    /// a method-level refusal): every page carries the gap.
    Unavailable(String),
    /// This range could not be scanned — the node capped the result set or
    /// declined the call; the next page asks again.
    RangeSkipped(String),
}

impl EvmRelayReader {
    pub fn new(provider: RootProvider, chain: ResolvedChain, registry: Arc<AssetRegistry>) -> Self {
        Self {
            provider,
            chain,
            registry,
            rpc_support: RpcSupport::default(),
        }
    }

    /// Header timestamp of `number`; `None` (logged) when the node does not
    /// have the block.
    async fn block_timestamp(&self, number: u64) -> Option<u64> {
        match self
            .provider
            .get_block_by_number(BlockNumberOrTag::Number(number))
            .await
        {
            Ok(Some(block)) => Some(block.header.timestamp),
            Ok(None) => {
                warn!(
                    chain_id = self.chain.chain_id,
                    number, "block not found; execution timestamp unknown"
                );
                None
            }
            Err(err) => {
                warn!(
                    chain_id = self.chain.chain_id,
                    number, %err, "block header fetch failed; execution timestamp unknown"
                );
                None
            }
        }
    }

    /// Internal-call evidence according to `trace_internal_transfers`.
    /// `Auto` tries the `callTracer` first, then flat traces. The result is
    /// `Unsupported` only when every method the mode allows is missing on
    /// the endpoint; Off returns Disabled without RPC. Any other failure concerns this
    /// execution alone and the next one asks again.
    async fn fetch_trace(&self, hash: B256) -> TraceEvidence {
        let mode = self.chain.trace_mode;
        if mode == TraceMode::Off {
            return TraceEvidence::Disabled;
        }
        let mut failures = Vec::new();
        if matches!(mode, TraceMode::Auto | TraceMode::DebugTrace) {
            match self.call_tracer(hash).await {
                Ok(root) => return TraceEvidence::CallTracer(Box::new(root)),
                Err(failure) => failures.push(failure),
            }
        }
        if matches!(mode, TraceMode::Auto | TraceMode::TraceFilter) {
            match self.flat_traces(hash).await {
                Ok(traces) => return TraceEvidence::Flat(traces),
                Err(failure) => failures.push(failure),
            }
        }
        let detail = failures
            .iter()
            .map(|failure| failure.detail.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        if !failures.is_empty() && failures.iter().all(|failure| failure.method_missing) {
            TraceEvidence::Unsupported { detail }
        } else {
            TraceEvidence::Unavailable { detail }
        }
    }

    async fn call_tracer(&self, hash: B256) -> StdResult<CallFrame, TraceFailure> {
        const METHOD: &str = "debug_traceTransaction";
        let missing = &self.rpc_support.debug_trace_missing;
        if missing.load(Ordering::Relaxed) {
            return Err(TraceFailure {
                detail: format!("{METHOD} is not offered by this rpc"),
                method_missing: true,
            });
        }
        self.provider
            .debug_trace_transaction_call(
                hash,
                GethDebugTracingOptions::call_tracer(CallConfig::default()),
            )
            .await
            .map_err(|err| self.trace_failure(METHOD, missing, &err))
    }

    async fn flat_traces(
        &self,
        hash: B256,
    ) -> StdResult<Vec<LocalizedTransactionTrace>, TraceFailure> {
        const METHOD: &str = "trace_transaction";
        let missing = &self.rpc_support.trace_transaction_missing;
        if missing.load(Ordering::Relaxed) {
            return Err(TraceFailure {
                detail: format!("{METHOD} is not offered by this rpc"),
                method_missing: true,
            });
        }
        self.provider
            .trace_transaction(hash)
            .await
            .map_err(|err| self.trace_failure(METHOD, missing, &err))
    }

    /// Record one failed trace call. Only a method-level refusal sets the
    /// sticky `missing` flag; a declined or failed call is logged and the
    /// next execution tries the method again.
    fn trace_failure(
        &self,
        method: &str,
        missing: &AtomicBool,
        err: &TransportError,
    ) -> TraceFailure {
        let method_missing = is_method_refused(err);
        if method_missing {
            missing.store(true, Ordering::Relaxed);
            warn!(
                chain_id = self.chain.chain_id,
                method, %err, "rpc does not offer the method; not asking again"
            );
        } else {
            debug!(
                chain_id = self.chain.chain_id,
                method, %err, "trace call failed for this transaction; the next one tries again"
            );
        }
        TraceFailure {
            detail: format!("{method}: {err}"),
            method_missing,
        }
    }

    /// Keep the per-wallet `TraceUnavailable` coverage gaps (raised when no
    /// execution on the chain can be traced) only the first time they show
    /// up on this chain. Execution-scoped trace gaps and the evidence gap on
    /// the execution are kept either way.
    fn dedupe_trace_gaps(&self, evidence: &mut ExecutionEvidence) {
        let is_wallet_trace_gap = |gap: &CoverageGap| {
            gap.kind == GapKind::TraceUnavailable && matches!(gap.scope, CoverageScope::Wallet(_))
        };
        if evidence.gaps.iter().any(is_wallet_trace_gap)
            && self
                .rpc_support
                .trace_gap_reported
                .swap(true, Ordering::Relaxed)
        {
            evidence.gaps.retain(|gap| !is_wallet_trace_gap(gap));
        }
    }

    /// Raw base units of every entry at `block`, one read per entry so one
    /// failing holding does not spoil the others.
    async fn read_balances(
        &self,
        entries: &[&BatchEntry],
        block: BlockId,
    ) -> Vec<Result<RawUnits>> {
        join_all(entries.iter().map(|entry| self.read_balance(entry, block))).await
    }

    async fn read_balance(&self, entry: &BatchEntry, block: BlockId) -> Result<RawUnits> {
        let value = match entry.token {
            None => self
                .provider
                .get_balance(entry.wallet)
                .block_id(block)
                .await
                .with_context(|| format!("eth_getBalance({}) at {block:?}", entry.wallet))?,
            Some(token) => {
                let call = TransactionRequest::default().to(token).input(
                    balanceOfCall {
                        account: entry.wallet,
                    }
                    .abi_encode()
                    .into(),
                );
                let bytes = self
                    .provider
                    .call(call)
                    .block(block)
                    .await
                    .with_context(|| {
                        format!("balanceOf({}) on {token} at {block:?}", entry.wallet)
                    })?;
                U256::abi_decode(&bytes).with_context(|| {
                    format!(
                        "balanceOf({}) on {token} returned {} bytes, not a uint256",
                        entry.wallet,
                        bytes.len()
                    )
                })?
            }
        };
        Ok(u256_to_raw(value))
    }

    /// Both `Transfer` topic positions (`topics[1]` = from, `topics[2]` =
    /// to) for `wallet` over `[from, to]`.
    async fn transfer_logs(
        &self,
        wallet: EvmAddress,
        from: u64,
        to: u64,
    ) -> StdResult<Vec<Log>, LogsError> {
        let topic = wallet.into_word();
        let base = Filter::new()
            .event_signature(Transfer::SIGNATURE_HASH)
            .from_block(from)
            .to_block(to);
        let mut logs = Vec::new();
        for filter in [base.clone().topic1(topic), base.topic2(topic)] {
            match self.provider.get_logs(&filter).await {
                Ok(page) => logs.extend(page),
                Err(err) if is_result_cap_error(&err) => {
                    return Err(LogsError::Capped(err.to_string()));
                }
                Err(err) => return Err(LogsError::Rpc(err.into())),
            }
        }
        Ok(logs)
    }

    /// Native activity of `wallet` over `[from, to]` via `trace_filter`.
    /// `Err` only for transient failures (the page is retried later).
    async fn native_activity(
        &self,
        wallet: EvmAddress,
        from: u64,
        to: u64,
    ) -> Result<NativeDiscovery> {
        if !matches!(
            self.chain.trace_mode,
            TraceMode::Auto | TraceMode::TraceFilter
        ) {
            return Ok(NativeDiscovery::Unavailable(format!(
                "trace mode {:?} has no block-range native transfer index",
                self.chain.trace_mode
            )));
        }
        let missing = &self.rpc_support.trace_filter_missing;
        if missing.load(Ordering::Relaxed) {
            return Ok(NativeDiscovery::Unavailable(
                "trace_filter is not offered by this rpc".to_string(),
            ));
        }
        let filter = TraceFilter {
            from_block: Some(from),
            to_block: Some(to),
            from_address: vec![wallet],
            to_address: vec![wallet],
            mode: TraceFilterMode::Union,
            after: None,
            count: None,
        };
        let err = match self.provider.trace_filter(&filter).await {
            Ok(traces) => {
                return Ok(NativeDiscovery::Found(native_activity_hashes(
                    &traces, wallet,
                )))
            }
            Err(err) => err,
        };
        // Most specific first: a missing method is remembered, a capped or
        // declined range is skipped for this page only, anything else is a
        // transient failure and the page is retried as is.
        match classify_refusal(&err) {
            Some(Refusal::Method) => {
                missing.store(true, Ordering::Relaxed);
                warn!(
                    chain_id = self.chain.chain_id,
                    %err, "rpc does not offer trace_filter; native activity discovery disabled"
                );
                Ok(NativeDiscovery::Unavailable(format!("trace_filter: {err}")))
            }
            _ if is_result_cap_error(&err) => Ok(NativeDiscovery::RangeSkipped(format!(
                "trace_filter capped: {err}"
            ))),
            Some(Refusal::Call) => {
                debug!(
                    chain_id = self.chain.chain_id,
                    from, to, %err, "trace_filter declined for this range; the next page tries again"
                );
                Ok(NativeDiscovery::RangeSkipped(format!(
                    "trace_filter declined: {err}"
                )))
            }
            None => Err(anyhow::Error::from(err).context("trace_filter")),
        }
    }
}

/// Successful and failed reads of one round, each unit aligned with its
/// entry.
#[derive(Default)]
pub(crate) struct ReadRound<'a> {
    pub(crate) entries: Vec<&'a BatchEntry>,
    pub(crate) units: Vec<RawUnits>,
    pub(crate) failed: Vec<(&'a BatchEntry, anyhow::Error)>,
}

/// Pair every read with its entry and separate the failures.
pub(crate) fn split_reads<'a>(
    entries: &[&'a BatchEntry],
    reads: Vec<Result<RawUnits>>,
) -> ReadRound<'a> {
    let mut round = ReadRound::default();
    for (entry, read) in entries.iter().zip(reads) {
        match read {
            Ok(units) => {
                round.entries.push(entry);
                round.units.push(units);
            }
            Err(err) => round.failed.push((entry, err)),
        }
    }
    round
}

/// Convert pinned raw reads into `EvmRpc` checkpoints. Values the registry
/// cannot represent are logged and skipped — the multicall reader reports
/// the same holdings as gaps on every trigger.
pub(crate) fn checkpoints_from_raw(
    entries: &[&BatchEntry],
    units: &[RawUnits],
    registry: &AssetRegistry,
    at: &ChainPoint,
    now: Timestamp,
) -> Vec<BalanceCheckpoint> {
    entries
        .iter()
        .zip(units)
        .filter_map(
            |(entry, raw)| match registry.convert(&entry.key.asset, raw) {
                Ok(balance) => Some(BalanceCheckpoint {
                    key: entry.key.clone(),
                    balance,
                    at: at.clone(),
                    observed_at: now,
                    source: ObservationSource::EvmRpc,
                }),
                Err(err) => {
                    warn!(key = %entry.key, %err, "balance not representable; checkpoint skipped");
                    None
                }
            },
        )
        .collect()
}

#[async_trait]
impl RelayChainReader for EvmRelayReader {
    fn chain_id(&self) -> ChainId {
        self.chain.chain_id
    }

    fn vm(&self) -> VmKind {
        VmKind::Evm
    }

    async fn head(&self) -> Result<ChainHead> {
        let latest = self
            .provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .context("rpc returned no latest block")?;
        let finalized = match self
            .provider
            .get_block_by_number(BlockNumberOrTag::Finalized)
            .await
        {
            Ok(block) => block.map(|block| block.header.number),
            Err(err) => {
                debug!(
                    chain_id = self.chain.chain_id,
                    %err, "finalized block tag not available"
                );
                None
            }
        };
        Ok(ChainHead {
            number: latest.header.number,
            finalized,
            hash: Some(latest.header.hash.to_string()),
            timestamp: unix_to_timestamp(latest.header.timestamp),
        })
    }

    async fn observe_balances(
        &self,
        tracked: &TrackedSet,
        at: Option<u64>,
    ) -> Result<Vec<BalanceCheckpoint>> {
        let target = match at {
            Some(block) => block,
            None => self.provider.get_block_number().await?,
        };
        let (plan, skipped) = batch_plan(tracked);
        for key in &skipped {
            warn!(
                chain_id = self.chain.chain_id,
                %key, "holding skipped: wallet or token is not an evm address"
            );
        }
        let queried: Vec<&BatchEntry> = plan
            .iter()
            .filter(|entry| {
                let supported = self.registry.is_supported(&entry.key.asset);
                if !supported {
                    warn!(
                        chain_id = self.chain.chain_id,
                        key = %entry.key,
                        "asset has no usable metadata; balance not queried (the multicall reader reports the gap)"
                    );
                }
                supported
            })
            .collect();
        // One pinned read per holding: the ones that succeed stay pinned;
        // only the holdings whose pinned read failed are re-read at `latest`
        // and marked unpinned. A holding that fails there too fails the
        // round (the tracker records an rpc gap and retries).
        let now = Timestamp::now();
        let round = split_reads(
            &queried,
            self.read_balances(&queried, BlockId::number(target)).await,
        );
        let mut checkpoints = checkpoints_from_raw(
            &round.entries,
            &round.units,
            &self.registry,
            &ChainPoint {
                number: target,
                pinned: true,
                hash: None,
            },
            now,
        );
        rengine_metrics::counters::add_counter(
            format!("relay|{}|balances|pinned_ok", self.chain.chain_id),
            round.entries.len() as u64,
        );
        rengine_metrics::counters::add_counter(
            format!("relay|{}|balances|pinned_failed", self.chain.chain_id),
            round.failed.len() as u64,
        );
        if !round.failed.is_empty() {
            rengine_metrics::counters::add_counter(
                format!("relay|{}|balances|retry", self.chain.chain_id),
                round.failed.len() as u64,
            );
            for (entry, err) in &round.failed {
                warn!(
                    chain_id = self.chain.chain_id,
                    block = target,
                    key = %entry.key,
                    %err, "pinned balance read failed; re-reading at latest (unpinned)"
                );
            }
            let retry: Vec<&BatchEntry> = round.failed.iter().map(|(entry, _)| *entry).collect();
            let units = try_join_all(
                retry
                    .iter()
                    .map(|entry| self.read_balance(entry, BlockId::latest())),
            )
            .await?;
            rengine_metrics::counters::add_counter(
                format!("relay|{}|balances|unpinned_ok", self.chain.chain_id),
                units.len() as u64,
            );
            checkpoints.extend(checkpoints_from_raw(
                &retry,
                &units,
                &self.registry,
                &ChainPoint {
                    number: target,
                    pinned: false,
                    hash: None,
                },
                now,
            ));
        }
        Ok(checkpoints)
    }

    async fn fetch_execution(
        &self,
        tx: &TxId,
        tracked: &TrackedSet,
    ) -> Result<Option<ExecutionEvidence>> {
        let network_timer = rengine_metrics::operational::Timer::new(format!(
            "relay|{}|execution_network",
            self.chain.chain_id
        ));
        let hash: B256 = tx
            .as_str()
            .parse()
            .with_context(|| format!("{tx} is not a 32-byte evm transaction hash"))?;
        let Some(transaction) = self.provider.get_transaction_by_hash(hash).await? else {
            return Ok(None);
        };
        // One raw receipt read serves both the typed receipt and the
        // chain-specific `l1Fee` the typed receipt does not carry.
        let receipt_json: Value = self
            .provider
            .raw_request("eth_getTransactionReceipt".into(), (hash,))
            .await?;
        if receipt_json.is_null() {
            // Known to the node (mempool) but not mined yet.
            return Ok(None);
        }
        let l1_fee = l1_fee_from_receipt_json(&receipt_json)?;
        let receipt: TransactionReceipt = serde_json::from_value(receipt_json)
            .with_context(|| format!("undecodable receipt for {tx}"))?;
        let Some(block) = receipt.block_number else {
            return Ok(None);
        };
        let head = self.provider.get_block_number().await?;
        let block_timestamp = self.block_timestamp(block).await;
        let trace = if receipt.status() {
            self.fetch_trace(hash).await
        } else {
            TraceEvidence::NotAttempted
        };
        drop(network_timer);
        let _decode = rengine_metrics::operational::Timer::new(format!(
            "relay|{}|execution_decode",
            self.chain.chain_id
        ));
        let mut evidence = derive_execution(
            ExecutionInputs {
                chain_id: self.chain.chain_id,
                tx: &transaction,
                receipt: &receipt,
                l1_fee,
                block_timestamp,
                head,
                finality_confirmations: self.chain.finality_confirmations,
                trace,
                now: Timestamp::now(),
            },
            tracked,
        )?;
        self.dedupe_trace_gaps(&mut evidence);
        Ok(Some(evidence))
    }

    async fn discover_activity(
        &self,
        wallet: &WalletAddress,
        cursor: Option<&str>,
        window: &DiscoveryWindow,
    ) -> Result<ActivityPage> {
        let wallet_evm =
            to_evm(wallet).with_context(|| format!("wallet {wallet} is not an evm address"))?;
        let parsed_cursor = parse_cursor(cursor)?;
        let head = self.provider.get_block_number().await?;
        // Pages stop `finality_confirmations` short of the head so a reorg
        // cannot insert a transaction behind the cursor.
        let Some((start, page_end)) = page_bounds(
            parsed_cursor,
            window,
            head,
            self.chain.finality_confirmations,
            ACTIVITY_CHUNK_BLOCKS,
        ) else {
            return Ok(ActivityPage {
                txs: Vec::new(),
                next_cursor: parsed_cursor.map(|block| block.to_string()),
                complete: true,
                gaps: Vec::new(),
            });
        };
        let now = Timestamp::now();
        let scope = CoverageScope::Wallet(WalletKey {
            chain_id: self.chain.chain_id,
            wallet: wallet.clone(),
        });
        let mut gaps = Vec::new();
        // Without a cursor or lower bound the page starts at head - chunk;
        // what lies before it was never read and must be said.
        let implicit_start = parsed_cursor.is_none() && window.from.is_none() && start > 0;
        if implicit_start {
            gaps.push(CoverageGap::new(
                scope.clone(),
                GapKind::MissingHistory {
                    from: 0,
                    to: start - 1,
                },
                format!(
                    "no cursor or lower bound: log scan starts at block {start}; earlier history \
                     was not read"
                ),
                now,
            ));
        }
        let mut complete = !implicit_start;

        // ERC-20 transfer logs; halve the range while the node caps results.
        let mut end = page_end;
        let mut found = Discovered::new();
        loop {
            match self.transfer_logs(wallet_evm, start, end).await {
                Ok(logs) => {
                    for log in logs {
                        if log.removed {
                            continue;
                        }
                        if let (Some(hash), Some(block)) = (log.transaction_hash, log.block_number)
                        {
                            found
                                .entry(hash)
                                .or_insert_with(|| (block, log.log_index.unwrap_or_default()));
                        }
                    }
                    break;
                }
                Err(LogsError::Capped(detail)) if end > start => {
                    let shrunk = start + (end - start) / 2;
                    debug!(
                        chain_id = self.chain.chain_id,
                        start, end, shrunk, %detail, "eth_getLogs capped; halving the range"
                    );
                    end = shrunk;
                }
                Err(LogsError::Capped(detail)) => {
                    gaps.push(CoverageGap::new(
                        scope.clone(),
                        GapKind::MissingHistory {
                            from: start,
                            to: end,
                        },
                        format!("eth_getLogs capped even for a single block: {detail}"),
                        now,
                    ));
                    complete = false;
                    break;
                }
                Err(LogsError::Rpc(err)) => return Err(err.context("eth_getLogs")),
            }
        }

        match self.native_activity(wallet_evm, start, end).await? {
            NativeDiscovery::Found(hashes) => {
                for (hash, position) in hashes {
                    found.entry(hash).or_insert(position);
                }
            }
            NativeDiscovery::Unavailable(detail) => {
                gaps.push(CoverageGap::new(
                    scope,
                    GapKind::TraceUnavailable,
                    format!(
                        "native transfers without traces: {detail}; native inflows, outflows and \
                         gas spend in blocks {start}-{end} are not discoverable from transfer logs"
                    ),
                    now,
                ));
                complete = false;
            }
            NativeDiscovery::RangeSkipped(detail) => {
                gaps.push(CoverageGap::new(
                    scope,
                    GapKind::MissingHistory {
                        from: start,
                        to: end,
                    },
                    format!("{detail}; native activity in blocks {start}-{end} not scanned"),
                    now,
                ));
                complete = false;
            }
        }

        let entries: Vec<(u64, u64, B256)> = found
            .into_iter()
            .map(|(hash, (block, position))| (block, position, hash))
            .collect();
        let (entries, end) = apply_limit(entries, window.limit, start, end);
        let txs = entries
            .iter()
            .map(|(_, _, hash)| tx_id(*hash))
            .collect::<Result<Vec<_>>>()?;
        Ok(ActivityPage {
            txs,
            next_cursor: Some(end.to_string()),
            complete,
            gaps,
        })
    }
}
