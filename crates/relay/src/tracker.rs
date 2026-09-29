//! Kafka CDC ingestion and independent on-chain evidence/reconciliation.

mod cdc;
#[cfg(test)]
mod ledger;
mod orders;
mod postgres;
#[cfg(test)]
mod tests;

use crate::{
    chain::{DiscoveryWindow, ExecutionEvidence, RelayChainReader, TrackedSet},
    config::{ResolvedChain, ResolvedRelayConfig},
    recovery::{self, StartReason, ACTIVITY_OVERLAP_BLOCKS},
};
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    relay::{
        AssetMetaAction, AssetRegistry, AssetStatus, ChainId, CoverageGap, CoverageScope, Cursor,
        DiscoverySource, Execution, ExecutionId, Finality, GapKind, LegRole, RelayAction,
        RelayState, RequestId, TrackedWallet, VmKind, WalletAddress, WalletKey,
    },
    Action, Timestamp,
};
use smol_str::SmolStr;
use std::{
    collections::{BTreeMap, BTreeSet},
    iter,
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
    time::Duration,
};
use tokio::{
    task::JoinHandle,
    time::{interval, Interval, MissedTickBehavior},
};
use tracing::{debug, info, warn};

/// Activity pages (log chunks / signature pages) per wallet per tick.
pub(crate) const MAX_ACTIVITY_PAGES_PER_TICK: usize = 50;
/// Chain `fetch_execution` calls per task per tick; the rest waits.
pub(crate) const MAX_FETCHES_PER_TICK: usize = 200;
/// A referenced transaction the chain keeps not knowing is dropped from the
/// retry set after this many attempts (with a final gap).
pub(crate) const MAX_FETCH_ATTEMPTS: u32 = 120;
/// A `Reorged` execution the chain keeps not knowing is refreshed at most
/// this many times; then a final `ReorgDetected` gap is recorded and the
/// finality task leaves it alone (a fresh observation from any other path
/// still updates it through the state).
pub(crate) const MAX_REORG_REFRESH_ATTEMPTS: u32 = 60;
/// Lower bound for every poll interval (`tokio::time::interval` panics on
/// zero).
const MIN_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) const CDC_SOURCE: &str = "relay_kafka";

pub struct RelayTrackerDeps {
    pub config: ResolvedRelayConfig,
    pub registry: Arc<AssetRegistry>,
    pub chains: BTreeMap<ChainId, Arc<dyn RelayChainReader>>,
    pub changes_tx: ChangesTx,
    /// Read-only access to the engine state (cursors, known executions) for
    /// planning; all mutations go through `changes_tx`.
    pub state: Arc<rengine_types::SharedState>,
}

pub struct RelayTracker {
    handles: Vec<JoinHandle<()>>,
}

impl RelayTracker {
    /// Spawn the polling tasks. Never fails: setup problems become coverage
    /// gaps emitted through `changes_tx`.
    pub fn start(
        deps: RelayTrackerDeps,
        source: crate::OrderSource,
        receipts: tokio::sync::watch::Receiver<u64>,
    ) -> Self {
        let ctx = Arc::new(TrackerCtx::new(deps));
        ctx.emit(bootstrap_actions(&ctx));

        let mut handles = Vec::new();
        if let Some(targets) = &ctx.config.targets {
            ctx.emit(vec![RelayAction::RefreshTargets(None)]);
            handles.push(tokio::spawn(crate::targets::run(
                targets.clone(),
                ctx.config.chain_ids(),
                ctx.changes_tx.clone(),
            )));
        }
        handles.push(match source {
            crate::OrderSource::Kafka(source) => {
                tokio::spawn(cdc::run(ctx.clone(), source, receipts))
            }
            crate::OrderSource::Postgres(source) => {
                tokio::spawn(postgres::run(ctx.clone(), source, receipts))
            }
        });
        for (chain_id, reader) in &ctx.chains {
            if reader.vm() == VmKind::Svm || ctx.config.chains[chain_id].rpc_balance_poll {
                handles.push(tokio::spawn(run_solana_balances(ctx.clone(), *chain_id)));
            }
            if !ctx.config.tracking_only {
                handles.push(tokio::spawn(run_activity(ctx.clone(), *chain_id)));
            }
        }
        handles.push(tokio::spawn(run_finality(ctx)));
        info!(tasks = handles.len(), "relay tracker started");
        Self { handles }
    }

    pub fn abort(&self) {
        for handle in &self.handles {
            handle.abort();
        }
    }

    pub const fn task_count(&self) -> usize {
        self.handles.len()
    }
}

/// Shared, immutable dependencies of every tracker task.
pub(crate) struct TrackerCtx {
    pub(crate) config: ResolvedRelayConfig,
    pub(crate) registry: Arc<AssetRegistry>,
    pub(crate) chains: BTreeMap<ChainId, Arc<dyn RelayChainReader>>,
    pub(crate) tracked: BTreeMap<ChainId, TrackedSet>,
    pub(crate) changes_tx: ChangesTx,
    pub(crate) state: Arc<rengine_types::SharedState>,
}

impl TrackerCtx {
    pub(crate) fn new(deps: RelayTrackerDeps) -> Self {
        let tracked = deps
            .config
            .chains
            .values()
            .map(|chain| (chain.chain_id, tracked_set(chain, deps.registry.clone())))
            .collect();
        Self {
            config: deps.config,
            registry: deps.registry,
            chains: deps
                .chains
                .into_iter()
                .map(|(id, reader)| {
                    (
                        id,
                        Arc::new(crate::chain::monitored::MonitoredReader(reader))
                            as Arc<dyn RelayChainReader>,
                    )
                })
                .collect(),
            tracked,
            changes_tx: deps.changes_tx,
            state: deps.state,
        }
    }

    /// Hand actions to the engine crank (in order, never blocking).
    pub(crate) fn emit(&self, actions: Vec<RelayAction>) {
        if actions.is_empty() {
            return;
        }
        // Bound each message by individual actions, and large registration
        // actions by their payload length. All splitting is producer-side.
        let mut output = Vec::with_capacity(128);
        for action in actions {
            let split = match action {
                RelayAction::RegisterAssets(values) => values
                    .chunks(128)
                    .map(|part| RelayAction::RegisterAssets(part.to_vec()))
                    .collect(),
                RelayAction::RegisterWallets(values) => values
                    .chunks(128)
                    .map(|part| RelayAction::RegisterWallets(part.to_vec()))
                    .collect(),
                RelayAction::InternalEvents(values) => values
                    .chunks(128)
                    .map(|part| RelayAction::InternalEvents(part.to_vec()))
                    .collect(),
                RelayAction::InternalBaselines(values) => values
                    .chunks(128)
                    .map(|part| RelayAction::InternalBaselines(part.to_vec()))
                    .collect(),
                RelayAction::ClaimsUpserted(values) => values
                    .chunks(128)
                    .map(|part| RelayAction::ClaimsUpserted(part.to_vec()))
                    .collect(),
                action => vec![action],
            };
            for action in split {
                output.push(Action::Relay(action));
                if output.len() == 128 {
                    send_changes(&self.changes_tx, std::mem::take(&mut output));
                }
            }
        }
        if !output.is_empty() {
            send_changes(&self.changes_tx, output);
        }
    }

    pub(crate) fn gap(&self, scope: CoverageScope, kind: GapKind, detail: impl Into<SmolStr>) {
        self.emit(vec![gap_action(scope, kind, detail)]);
    }

    pub(crate) fn page_size(&self) -> usize {
        self.config.activity_page_size
    }

    pub(crate) fn chain(&self, chain_id: ChainId) -> Option<&ResolvedChain> {
        self.config.chains.get(&chain_id)
    }

    /// Numeric scope is understood by reconciliation's chain filter. Venue
    /// labels such as `evm:base` are otherwise treated as global source gaps.
    pub(crate) fn chain_scope(&self, chain_id: ChainId) -> CoverageScope {
        CoverageScope::Source(format!("chain:{chain_id}").into())
    }

    pub(crate) fn cursor(&self, name: &str) -> Option<Cursor> {
        self.state.read().relay.cursors.get(name).cloned()
    }

    pub(crate) fn execution_finality(&self, id: &ExecutionId) -> Option<Finality> {
        self.state
            .read()
            .relay
            .executions
            .get(id)
            .map(|e| e.finality.clone())
    }

    pub(crate) fn is_final(&self, id: &ExecutionId) -> bool {
        self.execution_finality(id) == Some(Finality::Final)
    }

    /// Lowest opening-checkpoint block of `wallet` on `chain_id`, if any
    /// holding has been checkpointed.
    pub(crate) fn opening_block(&self, chain_id: ChainId, wallet: &WalletAddress) -> Option<u64> {
        self.state
            .read()
            .relay
            .openings
            .iter()
            .filter(|(key, _)| key.chain_id() == chain_id && &key.wallet == wallet)
            .map(|(_, checkpoint)| checkpoint.at.number)
            .min()
    }
}

pub(crate) fn tracked_set(chain: &ResolvedChain, registry: Arc<AssetRegistry>) -> TrackedSet {
    TrackedSet {
        chain_id: chain.chain_id,
        vm: chain.vm,
        wallets: chain.wallets.clone(),
        assets: chain.checkpoint_assets(),
        registry,
    }
}

pub(crate) fn gap_action(
    scope: CoverageScope,
    kind: GapKind,
    detail: impl Into<SmolStr>,
) -> RelayAction {
    RelayAction::CoverageGap(CoverageGap::new(scope, kind, detail, Timestamp::now()))
}

pub(crate) fn cursor_action(name: impl Into<SmolStr>, value: impl Into<SmolStr>) -> RelayAction {
    RelayAction::SetCursor(Cursor {
        name: name.into(),
        value: value.into(),
        updated_at: Timestamp::now(),
    })
}

fn poll_interval(period: Duration) -> Interval {
    let mut ticker = interval(period.max(MIN_INTERVAL));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker
}

/// Report how a poller starts; an unparseable persisted cursor is a gap.
pub(crate) fn report_start(ctx: &TrackerCtx, poller: &str, reason: &StartReason) {
    match reason {
        StartReason::FirstBoot => {
            info!(poller, "relay poller starting fresh (no persisted cursor)")
        }
        StartReason::Resumed { persisted } => {
            info!(poller, persisted = %persisted, "relay poller resuming behind persisted cursor")
        }
        StartReason::Unparseable { persisted } => {
            warn!(poller, persisted = %persisted, "persisted relay cursor unparseable; starting fresh");
            ctx.gap(
                CoverageScope::Source(CDC_SOURCE.into()),
                GapKind::Other,
                format!(
                    "{poller}: persisted cursor `{persisted}` unparseable; restarted from scratch"
                ),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Bootstrap
// ---------------------------------------------------------------------------

/// Actions emitted once at start: registry contents, tracked wallets and the
/// coverage limits that are already known from configuration/metadata.
pub(crate) fn bootstrap_actions(ctx: &TrackerCtx) -> Vec<RelayAction> {
    let mut actions = Vec::new();

    let tracked_assets: std::collections::BTreeSet<_> = ctx
        .config
        .chains
        .values()
        .flat_map(|chain| chain.checkpoint_assets())
        .collect();
    let mut assets: Vec<AssetMetaAction> = ctx
        .registry
        .supported()
        .filter(|meta| !ctx.config.tracking_only || tracked_assets.contains(&meta.id))
        .map(Into::into)
        .collect();
    assets.sort_by(|a, b| a.id.cmp(&b.id));
    if !assets.is_empty() {
        actions.push(RelayAction::RegisterAssets(assets));
    }

    let wallets: Vec<TrackedWallet> = ctx
        .config
        .chains
        .values()
        .flat_map(|chain| {
            chain.wallets.iter().map(move |wallet| TrackedWallet {
                chain_id: chain.chain_id,
                wallet: wallet.clone(),
                label: chain.venue.as_str().into(),
            })
        })
        .collect();
    if !wallets.is_empty() {
        actions.push(RelayAction::RegisterWallets(wallets));
    }

    for conflict in ctx.registry.conflicts() {
        actions.push(gap_action(
            CoverageScope::Asset(conflict.id.clone()),
            GapKind::MetadataConflict,
            format!(
                "conflicting decimals across metadata sources: {:?}; asset unsupported",
                conflict.candidates
            ),
        ));
    }
    for (id, decimals) in ctx.registry.out_of_range() {
        actions.push(gap_action(
            CoverageScope::Asset(id.clone()),
            GapKind::UnsupportedAsset,
            format!("decimals {decimals} exceed the supported maximum of 28; asset unsupported"),
        ));
    }

    for chain in ctx.config.chains.values() {
        if !ctx.chains.contains_key(&chain.chain_id) {
            actions.push(gap_action(
                ctx.chain_scope(chain.chain_id),
                GapKind::Other,
                format!(
                    "no chain reader for chain {}; executions and balances there cannot be verified",
                    chain.chain_id
                ),
            ));
        }
        for asset in chain.checkpoint_assets() {
            if let AssetStatus::Unsupported(reason) = ctx.registry.lookup(&asset) {
                actions.push(gap_action(
                    CoverageScope::Asset(asset.clone()),
                    GapKind::UnsupportedAsset,
                    format!("tracked asset {asset} has no usable metadata ({reason}); no checkpoints, no movements"),
                ));
            }
        }
    }
    actions
}

// ---------------------------------------------------------------------------
// Execution fetching (shared by orders and activity)
// ---------------------------------------------------------------------------

/// One transaction the tracker wants chain evidence for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FetchRequest {
    pub(crate) id: ExecutionId,
    pub(crate) discovery: DiscoverySource,
    pub(crate) roles: BTreeSet<LegRole>,
    pub(crate) order_refs: BTreeSet<RequestId>,
    pub(crate) attempts: u32,
    pub(crate) queued_at: std::time::Instant,
}

impl FetchRequest {
    fn referenced_by(&self) -> String {
        if self.order_refs.is_empty() {
            format!("{:?}", self.discovery)
        } else {
            let refs: Vec<&str> = self.order_refs.iter().map(SmolStr::as_str).collect();
            format!("{:?} {}", self.discovery, refs.join(","))
        }
    }
}

/// Deduplicated retry set of executions to fetch, keyed by execution id.
/// `take` rotates through the keys (continuing after the last one handed
/// out, wrapping around) so entries the chain keeps not knowing cannot
/// starve the rest of the backlog.
#[derive(Default)]
pub(crate) struct FetchQueue {
    items: BTreeMap<ExecutionId, FetchRequest>,
    /// Last key handed out by `take`; the next call continues after it.
    last: Option<ExecutionId>,
}

impl FetchQueue {
    pub(crate) fn push(
        &mut self,
        id: ExecutionId,
        discovery: DiscoverySource,
        role: Option<LegRole>,
        order_ref: Option<RequestId>,
    ) {
        let entry = self
            .items
            .entry(id.clone())
            .or_insert_with(|| FetchRequest {
                id,
                discovery,
                roles: BTreeSet::new(),
                order_refs: BTreeSet::new(),
                attempts: 0,
                queued_at: std::time::Instant::now(),
            });
        entry.roles.extend(role);
        entry.order_refs.extend(order_ref);
    }

    fn requeue(&mut self, request: FetchRequest) {
        match self.items.get_mut(&request.id) {
            Some(existing) => {
                existing.roles.extend(request.roles);
                existing.order_refs.extend(request.order_refs);
                existing.attempts = existing.attempts.max(request.attempts);
                existing.queued_at = existing.queued_at.min(request.queued_at);
            }
            None => {
                self.items.insert(request.id.clone(), request);
            }
        }
    }

    /// Remove and return up to `max` requests, continuing after the key the
    /// previous call stopped at and wrapping around to the front.
    fn take(&mut self, max: usize) -> Vec<FetchRequest> {
        let keys = rotate_keys(&self.items, self.last.as_ref(), max);
        if let Some(last) = keys.last() {
            self.last = Some(last.clone());
        }
        keys.into_iter()
            .filter_map(|key| self.items.remove(&key))
            .collect()
    }

    /// True when at least one of `ids` still waits to be fetched.
    pub(crate) fn holds_any<'a>(&self, ids: impl IntoIterator<Item = &'a ExecutionId>) -> bool {
        ids.into_iter().any(|id| self.items.contains_key(id))
    }

    /// Re-queue the legs of restored orders whose execution the state does
    /// not hold as `Final`. The order cursor is persisted per page before
    /// the legs are fetched, so after a restart these are exactly the legs
    /// whose chain evidence may never have arrived. Returns how many legs
    /// were queued (`is_tracked` filters to chains this tracker verifies).
    pub(crate) fn seed_from_orders(
        &mut self,
        relay: &RelayState,
        is_tracked: impl Fn(ChainId) -> bool,
    ) -> usize {
        let mut seeded = 0;
        for order in relay.orders.values() {
            for leg in &order.legs {
                if !is_tracked(leg.chain_id) {
                    continue;
                }
                let id = leg.execution_id();
                if relay
                    .executions
                    .get(&id)
                    .is_some_and(|execution| execution.finality == Finality::Final)
                {
                    continue;
                }
                self.push(
                    id,
                    DiscoverySource::RelayOrder,
                    Some(leg.role),
                    Some(order.request_id.clone()),
                );
                seeded += 1;
            }
        }
        seeded
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Up to `max` keys of `map`, starting after `after` (exclusive) and
/// wrapping around to the front when the tail is shorter than `max`. `after`
/// need not be present in the map any more. The rotation point for the next
/// call is the last key returned.
fn rotate_keys<K: Ord + Clone, V>(map: &BTreeMap<K, V>, after: Option<&K>, max: usize) -> Vec<K> {
    let mut keys: Vec<K> = match after {
        Some(after) => map
            .range((Excluded(after), Unbounded))
            .map(|(key, _)| key.clone())
            .take(max)
            .collect(),
        None => Vec::new(),
    };
    if keys.len() < max {
        let missing = max - keys.len();
        let front = map
            .keys()
            .take_while(|key| after.is_none_or(|after| *key <= after));
        keys.extend(front.take(missing).cloned());
    }
    keys
}

/// Turn reader evidence into the actions that record it: the reader's
/// coverage gaps first, then the execution with the tracker's discovery
/// source, roles and order references merged in.
pub(crate) fn evidence_actions(
    mut evidence: ExecutionEvidence,
    discovery: Option<DiscoverySource>,
    roles: impl IntoIterator<Item = LegRole>,
    order_refs: impl IntoIterator<Item = RequestId>,
) -> Vec<RelayAction> {
    evidence.execution.discovered_via.extend(discovery);
    evidence.execution.roles.extend(roles);
    evidence.execution.order_refs.extend(order_refs);
    let mut actions: Vec<RelayAction> = evidence
        .gaps
        .into_iter()
        .map(RelayAction::CoverageGap)
        .collect();
    actions.push(RelayAction::ExecutionObserved {
        execution: evidence.execution,
        movements: evidence.movements,
    });
    actions
}

/// Fetch up to [`MAX_FETCHES_PER_TICK`] queued executions. Executions the
/// state already holds as `Final` are dropped without a fetch and without
/// spending budget (their order links are made by `RelayState::apply_order`);
/// unknown or failed ones go back into the queue with a `LateCommit` /
/// `RpcError` gap until [`MAX_FETCH_ATTEMPTS`]. Every queued entry is taken
/// at most once per call: retries are re-inserted only at the end.
pub(crate) async fn run_fetch_queue(ctx: &TrackerCtx, queue: &mut FetchQueue) {
    let mut per_chain = std::collections::BTreeMap::<u64, (u64, u64)>::new();
    for request in queue.items.values() {
        let entry = per_chain.entry(request.id.chain_id).or_default();
        entry.0 += 1;
        entry.1 = entry.1.max(request.queued_at.elapsed().as_millis() as u64);
    }
    for chain in ctx.chains.keys() {
        let (count, age) = per_chain.get(chain).copied().unwrap_or_default();
        rengine_metrics::counters::set_gauge(format!("relay|{chain}|fetch_pending"), count);
        rengine_metrics::counters::set_gauge(format!("relay|{chain}|fetch_oldest_age_ms"), age);
    }
    rengine_metrics::counters::set_gauge("relay|fetch|pending", queue.items.len() as u64);
    rengine_metrics::counters::set_gauge(
        "relay|fetch|oldest_age_ms",
        per_chain.values().map(|(_, age)| *age).max().unwrap_or(0),
    );
    if queue.is_empty() {
        return;
    }
    let mut fetches = 0;
    let mut retries: Vec<FetchRequest> = Vec::new();
    while fetches < MAX_FETCHES_PER_TICK {
        let batch = queue.take(MAX_FETCHES_PER_TICK - fetches);
        if batch.is_empty() {
            break;
        }
        use futures::{stream, StreamExt};
        let pending: Vec<_> = batch
            .into_iter()
            .filter(|request| {
                !ctx.is_final(&request.id)
                    && ctx.chains.contains_key(&request.id.chain_id)
                    && ctx.tracked.contains_key(&request.id.chain_id)
            })
            .collect();
        fetches += pending.len();
        let mut results = stream::iter(pending.into_iter().map(|request| async move {
            rengine_metrics::latencies::record_latency(
                format!("relay|{}|fetch_queue_age_at_attempt", request.id.chain_id),
                request.queued_at,
            );
            let reader = &ctx.chains[&request.id.chain_id];
            let tracked = &ctx.tracked[&request.id.chain_id];
            let result = tokio::time::timeout(
                Duration::from_secs(10),
                reader.fetch_execution(&request.id.tx, tracked),
            )
            .await
            .unwrap_or_else(|_| {
                rengine_metrics::counters::increment_counter(format!(
                    "relay|{}|execution|timeout",
                    request.id.chain_id
                ));
                Err(anyhow::anyhow!("execution RPC timed out"))
            });
            (request, result)
        }))
        .buffer_unordered(16);
        while let Some((mut request, result)) = results.next().await {
            match result {
                Ok(Some(evidence)) => ctx.emit(evidence_actions(
                    evidence,
                    Some(request.discovery),
                    request.roles.iter().copied(),
                    request.order_refs.iter().cloned(),
                )),
                Ok(None) => {
                    request.attempts += 1;
                    let detail = format!(
                        "referenced by {} but unknown to the chain (attempt {})",
                        request.referenced_by(),
                        request.attempts
                    );
                    retry_or_drop(ctx, &mut retries, request, GapKind::LateCommit, detail);
                }
                Err(err) => {
                    request.attempts += 1;
                    let detail = format!(
                        "fetch failed for {} (attempt {}): {err:#}",
                        request.referenced_by(),
                        request.attempts
                    );
                    retry_or_drop(ctx, &mut retries, request, GapKind::RpcError, detail);
                }
            }
        }
    }
    for request in retries {
        queue.requeue(request);
    }
}

fn retry_or_drop(
    ctx: &TrackerCtx,
    retries: &mut Vec<FetchRequest>,
    request: FetchRequest,
    kind: GapKind,
    detail: String,
) {
    let scope = CoverageScope::Execution(request.id.clone());
    rengine_metrics::counters::increment_counter(format!(
        "relay|{}|fetch|{}",
        request.id.chain_id,
        if request.attempts < MAX_FETCH_ATTEMPTS {
            "retry"
        } else {
            "terminal_failure"
        }
    ));
    if request.attempts < MAX_FETCH_ATTEMPTS {
        ctx.gap(scope, kind, detail);
        retries.push(request);
    } else {
        ctx.gap(
            scope,
            GapKind::Other,
            format!("gave up after {} attempts: {detail}", request.attempts),
        );
    }
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

async fn run_solana_balances(ctx: Arc<TrackerCtx>, chain_id: ChainId) {
    let task = rengine_metrics::operational::Task::new(format!("balance|{chain_id}"));
    let chain = &ctx.config.chains[&chain_id];
    let mut ticker = if chain.vm == VmKind::Evm {
        let mut ticks = interval(chain.block_time.max(Duration::from_millis(50)));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticks
    } else {
        let mut ticks = interval(
            ctx.config
                .balance_poll_interval
                .max(Duration::from_millis(50)),
        );
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticks
    };
    loop {
        ticker.tick().await;
        solana_balance_tick(&ctx, chain_id).await;
        task.progress();
    }
}

async fn run_activity(ctx: Arc<TrackerCtx>, chain_id: ChainId) {
    let mut poller = ActivityPoller::new(ctx.clone(), chain_id);
    let mut ticker = poll_interval(ctx.config.activity_poll_interval);
    loop {
        ticker.tick().await;
        poller.tick().await;
    }
}

async fn run_finality(ctx: Arc<TrackerCtx>) {
    let mut ticker = poll_interval(ctx.config.activity_poll_interval);
    let mut poller = FinalityPoller::new(ctx);
    loop {
        ticker.tick().await;
        poller.tick().await;
    }
}

/// One direct RPC `observe_balances` round: every checkpoint the
/// reader returns is emitted as-is (the reader owns the pinning semantics).
pub(crate) async fn solana_balance_tick(ctx: &TrackerCtx, chain_id: ChainId) {
    let (Some(reader), Some(tracked)) = (ctx.chains.get(&chain_id), ctx.tracked.get(&chain_id))
    else {
        return;
    };
    match reader.observe_balances(tracked, None).await {
        Ok(checkpoints) => {
            debug!(
                chain_id,
                count = checkpoints.len(),
                "direct RPC balance checkpoints"
            );
            ctx.emit(
                checkpoints
                    .into_iter()
                    .map(RelayAction::BalanceObserved)
                    .collect(),
            );
        }
        Err(err) => ctx.gap(
            ctx.chain_scope(chain_id),
            GapKind::RpcError,
            format!("observe_balances failed: {err:#}"),
        ),
    }
}

/// A discovered page whose cursor is not persisted yet: it becomes the
/// wallet's committed cursor only once none of `txs` waits in the fetch
/// queue any more (fetched, already final, or given up with a gap).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingPage {
    /// Reader cursor closing the page (`None` when the reader returned no
    /// position; nothing is persisted then).
    pub(crate) cursor: Option<String>,
    pub(crate) txs: BTreeSet<ExecutionId>,
}

/// Discovery position of one wallet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WalletCursor {
    /// Cursor discovery resumes from: the persisted one (rewound by the
    /// recovery overlap) or the last one this poller persisted itself.
    /// `None` until the first page of a wallet without history.
    pub(crate) committed: Option<String>,
    /// Newest page whose transactions are still being fetched. Kept in
    /// memory only; a restart re-discovers it from `committed`.
    pub(crate) pending: Option<PendingPage>,
}

/// Order-independent discovery of a chain's tracked wallets.
///
/// Persisting a cursor promises that everything discovered before it is in
/// the state (or reported as a gap). Pages therefore go through
/// [`WalletCursor::pending`] first and are committed by [`Self::settle`]
/// after the fetch queue has let go of their transactions; while a wallet
/// has a pending page the poller does not page further for it.
pub(crate) struct ActivityPoller {
    ctx: Arc<TrackerCtx>,
    chain_id: ChainId,
    cursors: BTreeMap<WalletAddress, WalletCursor>,
    queue: FetchQueue,
}

impl ActivityPoller {
    pub(crate) fn new(ctx: Arc<TrackerCtx>, chain_id: ChainId) -> Self {
        let vm = ctx.chain(chain_id).map_or(VmKind::Evm, |chain| chain.vm);
        let wallets: Vec<WalletAddress> = ctx
            .tracked
            .get(&chain_id)
            .map(|tracked| tracked.wallets.iter().cloned().collect())
            .unwrap_or_default();
        let mut cursors = BTreeMap::new();
        for wallet in wallets {
            let name = recovery::activity_cursor_name(chain_id, &wallet);
            let persisted = ctx.cursor(&name);
            let (start, reason) =
                recovery::activity_start(persisted.as_ref(), vm, ACTIVITY_OVERLAP_BLOCKS);
            report_start(&ctx, &name, &reason);
            cursors.insert(
                wallet,
                WalletCursor {
                    committed: start,
                    pending: None,
                },
            );
        }
        Self {
            ctx,
            chain_id,
            cursors,
            queue: FetchQueue::default(),
        }
    }

    pub(crate) async fn tick(&mut self) {
        let ctx = self.ctx.clone();
        let Some(reader) = ctx.chains.get(&self.chain_id).cloned() else {
            return;
        };
        let discovery = match reader.vm() {
            VmKind::Evm => DiscoverySource::LogScan,
            VmKind::Svm => DiscoverySource::WalletHistory,
        };
        let head = match reader.head().await {
            Ok(head) => head,
            Err(err) => {
                ctx.gap(
                    ctx.chain_scope(self.chain_id),
                    GapKind::RpcError,
                    format!("head failed: {err:#}"),
                );
                return;
            }
        };

        let wallets: Vec<WalletAddress> = self.cursors.keys().cloned().collect();
        for wallet in wallets {
            self.poll_wallet(&ctx, reader.as_ref(), &wallet, head.number, discovery)
                .await;
        }
    }

    /// Page through `wallet`'s new activity. Each page is settled (its
    /// transactions fetched, its cursor persisted) before the next one is
    /// requested; a page whose transactions do not all fit into this tick's
    /// fetch budget stays pending and paging stops for this wallet.
    async fn poll_wallet(
        &mut self,
        ctx: &TrackerCtx,
        reader: &dyn RelayChainReader,
        wallet: &WalletAddress,
        head: u64,
        discovery: DiscoverySource,
    ) {
        let cursor_name = recovery::activity_cursor_name(self.chain_id, wallet);
        for _ in 0..MAX_ACTIVITY_PAGES_PER_TICK {
            if !self.settle(ctx, wallet, &cursor_name).await {
                // Backlog from the previous page: do not discover more until
                // it is fetched, otherwise the cursor could never be
                // persisted truthfully.
                return;
            }
            let committed = self
                .cursors
                .get(wallet)
                .and_then(|cursor| cursor.committed.clone());
            let window = self.window(ctx, wallet, committed.is_none(), head);
            let page = match reader
                .discover_activity(wallet, committed.as_deref(), &window)
                .await
            {
                Ok(page) => page,
                Err(err) => {
                    ctx.gap(
                        ctx.chain_scope(self.chain_id),
                        GapKind::RpcError,
                        format!("discover_activity({wallet}) failed: {err:#}"),
                    );
                    return;
                }
            };
            let mut txs = BTreeSet::new();
            for tx in &page.txs {
                let id = ExecutionId {
                    chain_id: self.chain_id,
                    tx: tx.clone(),
                };
                self.queue.push(id.clone(), discovery, None, None);
                txs.insert(id);
            }
            ctx.emit(
                page.gaps
                    .into_iter()
                    .map(RelayAction::CoverageGap)
                    .collect(),
            );
            // Readers return a cursor even when nothing new was found;
            // "nothing more" is an unchanged cursor with no transactions,
            // never `None` (which only means "no position to resume from").
            let advanced = page
                .next_cursor
                .as_deref()
                .is_some_and(|next| committed.as_deref() != Some(next));
            let cursor = if advanced {
                page.next_cursor
            } else {
                committed
            };
            if let Some(entry) = self.cursors.get_mut(wallet) {
                entry.pending = Some(PendingPage { cursor, txs });
            }
            if !advanced || (page.txs.is_empty() && page.complete) {
                // Nothing new and the reader saw the whole window: stop
                // paging until the next tick.
                break;
            }
        }
        // Give the last page of this tick its chance to be committed now
        // rather than at the start of the next tick.
        self.settle(ctx, wallet, &cursor_name).await;
    }

    /// Discovery bounds for a page. A wallet seen for the first time starts
    /// at its opening checkpoint (earlier activity is pre-baseline evidence
    /// anyway) or at the head, and says explicitly what was not scanned.
    fn window(
        &self,
        ctx: &TrackerCtx,
        wallet: &WalletAddress,
        first_look: bool,
        head: u64,
    ) -> DiscoveryWindow {
        if !first_look {
            return DiscoveryWindow {
                from: None,
                to: None,
                limit: ctx.page_size(),
            };
        }
        let from = ctx.opening_block(self.chain_id, wallet).unwrap_or(head);
        ctx.gap(
            CoverageScope::Wallet(WalletKey {
                chain_id: self.chain_id,
                wallet: wallet.clone(),
            }),
            GapKind::MissingHistory { from: 0, to: from },
            format!("activity discovery starts at block/slot {from}; earlier history not scanned"),
        );
        DiscoveryWindow {
            from: Some(from),
            to: None,
            limit: ctx.page_size(),
        }
    }

    /// Run the fetch queue and, when the wallet's pending page has no
    /// transaction left in it, persist that page's cursor. Returns `false`
    /// while the pending page still has unfetched transactions.
    async fn settle(
        &mut self,
        ctx: &TrackerCtx,
        wallet: &WalletAddress,
        cursor_name: &str,
    ) -> bool {
        let Some(pending) = self
            .cursors
            .get(wallet)
            .and_then(|cursor| cursor.pending.clone())
        else {
            return true;
        };
        run_fetch_queue(ctx, &mut self.queue).await;
        if self.queue.holds_any(&pending.txs) {
            debug!(
                chain_id = self.chain_id,
                %wallet,
                waiting = pending
                    .txs
                    .iter()
                    .filter(|id| self.queue.holds_any(iter::once(*id)))
                    .count(),
                "activity page not fully fetched; cursor kept in memory"
            );
            return false;
        }
        let Some(entry) = self.cursors.get_mut(wallet) else {
            return true;
        };
        if let Some(next) = pending
            .cursor
            .filter(|next| Some(next) != entry.committed.as_ref())
        {
            ctx.emit(vec![cursor_action(cursor_name, next.as_str())]);
            entry.committed = Some(next);
        }
        entry.pending = None;
        true
    }

    #[cfg(test)]
    pub(crate) const fn queue(&self) -> &FetchQueue {
        &self.queue
    }

    #[cfg(test)]
    pub(crate) fn wallet_cursor(&self, wallet: &WalletAddress) -> Option<&WalletCursor> {
        self.cursors.get(wallet)
    }
}

/// One non-final execution the finality task re-fetches.
struct FinalityCandidate {
    id: ExecutionId,
    block: u64,
    block_hash: Option<SmolStr>,
    finality: Finality,
}

/// Re-fetches executions that are not final yet. A block change or a
/// vanished receipt is a reorg signal for the chain.
///
/// Candidates rotate through the state's non-final executions (`last`
/// remembers where the previous tick stopped and the next one continues
/// after it, wrapping around) so a backlog larger than one tick's budget
/// cannot starve its tail. A `Reorged` execution the chain does not know is
/// refreshed at most [`MAX_REORG_REFRESH_ATTEMPTS`] times; then a final
/// `ReorgDetected` gap is recorded and it leaves the refresh set.
pub(crate) struct FinalityPoller {
    ctx: Arc<TrackerCtx>,
    batch: usize,
    last: Option<ExecutionId>,
    /// Consecutive `Ok(None)` refreshes per `Reorged` execution.
    vanished: BTreeMap<ExecutionId, u32>,
}

impl FinalityPoller {
    pub(crate) const fn new(ctx: Arc<TrackerCtx>) -> Self {
        Self::with_batch(ctx, MAX_FETCHES_PER_TICK)
    }

    /// `batch` executions are refreshed per tick.
    pub(crate) const fn with_batch(ctx: Arc<TrackerCtx>, batch: usize) -> Self {
        Self {
            ctx,
            batch,
            last: None,
            vanished: BTreeMap::new(),
        }
    }

    fn gave_up(&self, id: &ExecutionId) -> bool {
        self.vanished
            .get(id)
            .is_some_and(|attempts| *attempts >= MAX_REORG_REFRESH_ATTEMPTS)
    }

    /// Up to `batch` non-final executions, continuing after `last` and
    /// wrapping around; one short read of the state.
    fn candidates(&self) -> Vec<FinalityCandidate> {
        let state = self.ctx.state.read();
        let executions = &state.relay.executions;
        let eligible = |(id, execution): (&ExecutionId, &Execution)| {
            (execution.finality != Finality::Final && !self.gave_up(id)).then(|| {
                FinalityCandidate {
                    id: id.clone(),
                    block: execution.block,
                    block_hash: execution.block_hash.clone(),
                    finality: execution.finality.clone(),
                }
            })
        };
        let mut candidates: Vec<FinalityCandidate> = match &self.last {
            Some(last) => executions
                .range((Excluded(last), Unbounded))
                .filter_map(eligible)
                .take(self.batch)
                .collect(),
            None => Vec::new(),
        };
        if candidates.len() < self.batch {
            let missing = self.batch - candidates.len();
            let front = match &self.last {
                Some(last) => executions.range(..=last),
                None => executions.range(..),
            };
            candidates.extend(front.filter_map(eligible).take(missing));
        }
        candidates
    }

    pub(crate) async fn tick(&mut self) {
        let ctx = self.ctx.clone();
        for candidate in self.candidates() {
            let FinalityCandidate {
                id,
                block,
                block_hash,
                finality,
            } = candidate;
            self.last = Some(id.clone());
            let (Some(reader), Some(tracked)) =
                (ctx.chains.get(&id.chain_id), ctx.tracked.get(&id.chain_id))
            else {
                continue;
            };
            match reader.fetch_execution(&id.tx, tracked).await {
                Ok(Some(evidence)) => {
                    self.vanished.remove(&id);
                    let mut actions = Vec::new();
                    let hash_changed = matches!((&block_hash, &evidence.execution.block_hash), (Some(a), Some(b)) if a != b);
                    if (evidence.execution.block != block || hash_changed)
                        && finality != Finality::Reorged
                    {
                        actions.push(RelayAction::ReorgDetected {
                            chain_id: id.chain_id,
                            from_block: block.min(evidence.execution.block),
                        });
                    }
                    actions.extend(evidence_actions(
                        evidence,
                        None,
                        iter::empty(),
                        iter::empty(),
                    ));
                    ctx.emit(actions);
                }
                Ok(None) if finality == Finality::Reorged => {
                    let attempts = self.vanished.entry(id.clone()).or_insert(0);
                    *attempts += 1;
                    if *attempts >= MAX_REORG_REFRESH_ATTEMPTS {
                        ctx.gap(
                            CoverageScope::Execution(id),
                            GapKind::ReorgDetected { from_block: block },
                            format!(
                                "reorged execution still unknown to the chain after {attempts} refreshes; no longer refreshed"
                            ),
                        );
                    }
                }
                Ok(None) => ctx.emit(vec![
                    RelayAction::ReorgDetected {
                        chain_id: id.chain_id,
                        from_block: block,
                    },
                    gap_action(
                        CoverageScope::Execution(id),
                        GapKind::ReorgDetected { from_block: block },
                        "previously observed execution is no longer known to the chain",
                    ),
                ]),
                Err(err) => ctx.gap(
                    CoverageScope::Execution(id),
                    GapKind::RpcError,
                    format!("finality refresh failed: {err:#}"),
                ),
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn refresh_attempts(&self, id: &ExecutionId) -> u32 {
        self.vanished.get(id).copied().unwrap_or(0)
    }
}
