use crate::{
    execution_exchanges::ExecutionExchanges,
    reader_exchanges::Exchanges,
    strategies::StrategiesHandler,
    trades_exposures::TradesExposure,
    transformers::TransformersHandler,
    venue_config::{VenueCommand, VenueConfigurator},
};
use alloy::primitives::Address as EvmAddress;
use anyhow::{anyhow, bail, Context, Result};
use binance_perp::{BinancePerpPrivate, BinancePerpPublic};
use binance_spot::{BinanceSpotPrivate, BinanceSpotPublic};
use chrono::{DateTime, TimeZone, Utc};
use evm::{
    executor::EvmExecutor,
    multicalls::{
        GenericAllowanceConfig, GenericAllowanceMulticall, GenericBalanceConfig,
        GenericBalanceMulticall,
    },
    safe_executor::{SafeExecutor, SafeNonceCache},
    AnyEvmExecutor, EvmReaderHandler,
};
use futures::{future::join_all, FutureExt};
use hyperliquid::{
    private::HyperLiquidPrivate, public::HyperLiquidPublic, HyperliquidAssetIndex, HyperliquidWsHub,
};
use mock_exchange_adapter::{MockExchangeAdapter, MockExchangeBoundExecutor, SubscriptionSpec};
use parking_lot::RwLock;
use polymarket::gamma::GammaClient;
use rengine_config::{
    Config, DefaultTokens, EvmExecutionConfig, EvmReaderConfig, ExchangeConfig,
    ReaderExchangeConfig, ReaderKind,
};
use rengine_db::{self, Db};
use rengine_interfaces::db::{
    AnalyticRepository, EvmLogsRepository, EvmReaderRepository, MarketMetadataRepository,
    MarketSelectionRepository, MultiCallRepository, TradesRepository,
};
use rengine_metrics::latencies::{record_latency, LatencyId};
use rengine_non_wasm_types::snapshots::{SnapshotClient, SnapshotRequest};
use rengine_non_wasm_types::{send_changes, ChangesRx, ChangesTx, MarketDataRegistry};
use rengine_types::{
    db::{
        BalanceDb, EvmReaderDb, ExposureDb, IndicatorDb, L2BookDb, MarketMetadataDb,
        MarketSelectionDb, PositionDb, PublicTradeDb, Record, StorageDb, StrategyLogsDb, TopBookDb,
        TransformerLogsDb,
    },
    Account, Action, BalanceKey, BookKey, BulkCancelStatus, BulkPostStatus, EvmAccount,
    ExecutionLock, ExecutionRequest, ExecutionResult, Instrument, InstrumentDetails, Mapping,
    MappingInner, MarketType, OpenOrder, OrderActions, OrderBook, OrderInfo, OrderReference,
    OrderbookResults, PerpPosition, PublicTrade, PublicTrades, State, StateUpdateKey,
    TopBookUpdate, Venue, VenueBookKey,
};
use rust_decimal::Decimal;
use std::{
    collections::{HashMap, HashSet},
    iter, mem,
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(test)]
use tokio::sync::broadcast;
use tokio::sync::RwLock as TokioRwLock;
use tokio::{
    sync::{
        mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
        oneshot, watch,
    },
    task::{JoinHandle, JoinSet},
    time,
};
use tokio_stream::{
    wrappers::{UnboundedReceiverStream, WatchStream},
    StreamExt, StreamMap,
};
use tracing::{error, info, warn};

struct MockChangesStream {
    first: Option<Vec<Action>>,
    rx: ChangesRx,
}

impl futures::Stream for MockChangesStream {
    type Item = Vec<Action>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if let Some(batch) = self.first.take() {
            return std::task::Poll::Ready(Some(batch));
        }
        self.rx.poll_recv(cx)
    }
}

struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct MockReaderCandidate {
    adapter: Arc<MockExchangeAdapter>,
    changes: ChangesRx,
    first_changes: Option<Vec<Action>>,
    abort_guard: AbortOnDrop,
}

impl MockReaderCandidate {
    fn into_installed(mut self) -> (Arc<MockExchangeAdapter>, MockChangesStream) {
        self.abort_guard.disarm();
        let stream = MockChangesStream {
            first: self.first_changes.take(),
            rx: self.changes,
        };
        (self.adapter, stream)
    }
}

struct PreparedMockReload {
    config: rengine_config::MockExchangePublicConfig,
    mapping: MappingInner,
    markets: Vec<MarketSelectionDb>,
    candidate: MockReaderCandidate,
}

type MockReloadCompletion = (
    Venue,
    oneshot::Sender<Result<()>>,
    Result<PreparedMockReload>,
);

async fn build_mock_candidate(
    venue: &Venue,
    config: &rengine_config::MockExchangePublicConfig,
    accounts: &[Account],
    mapping: Mapping,
) -> Result<MockReaderCandidate> {
    let accounts = if accounts.is_empty() {
        vec![Account {
            venue: venue.clone(),
            market_type: config
                .markets
                .first()
                .and_then(|k| parse_market_type_from_instrument(k.as_str()))
                .unwrap_or(MarketType::Spot),
            account_id: "__readonly__".into(),
        }]
    } else {
        accounts.to_vec()
    };
    let subs = accounts
        .into_iter()
        .map(|account| SubscriptionSpec {
            account,
            instruments: config.markets.clone(),
        })
        .collect();
    // A private channel per generation is essential: neither a preparing
    // candidate nor queued messages from a retired reader reach changes_rx.
    let (changes_tx, changes_rx) = unbounded_channel();
    let adapter = MockExchangeAdapter::new(
        config.http_url.clone(),
        config.ws_url.clone(),
        mapping,
        changes_tx,
        subs,
    )
    .await?;
    let adapter = Arc::new(adapter);
    let abort_guard = AbortOnDrop(Some(adapter.ws_handle.abort_handle()));
    Ok(MockReaderCandidate {
        adapter,
        changes: changes_rx,
        first_changes: None,
        abort_guard,
    })
}

/// Only owned configuration and repository handles enter this worker, never Engine.
async fn prepare_mock_reload(
    venue: Venue,
    mut config: rengine_config::MockExchangePublicConfig,
    accounts: Vec<Account>,
    markets: Vec<MarketSelectionDb>,
    repository: Arc<dyn MarketSelectionRepository>,
) -> Result<PreparedMockReload> {
    let mapping = time::timeout(
        Duration::from_secs(3),
        mock_exchange_adapter::discover_mapping(&config.http_url, venue.clone()),
    )
    .await
    .context("mock market discovery timed out")??;
    let discovered = mapping
        .instrument_mapping()
        .get(&venue)
        .context("mock returned no market catalogue")?;
    for market in &markets {
        anyhow::ensure!(market.venue == venue, "mock market venue mismatch");
        let details = discovered
            .get(&market.instrument)
            .context("requested mock market is not available")?;
        anyhow::ensure!(
            details.market_type == market.market_type,
            "mock market type mismatch"
        );
    }
    // Unlike apply_market_selection, this also handles an empty selection.
    config.markets = markets.iter().map(|m| m.instrument.clone()).collect();
    let mut candidate =
        build_mock_candidate(&venue, &config, &accounts, Mapping::new(mapping.clone())).await?;
    // new() only spawns the WS pump. A received action proves it actually
    // connected and subscribed, rather than replacing a healthy reader with
    // an endlessly reconnecting candidate. Empty selections need no feed.
    if !config.markets.is_empty() {
        candidate.first_changes = Some(
            time::timeout(Duration::from_secs(5), candidate.changes.recv())
                .await
                .context("mock reader connection timed out")?
                .context("mock reader closed before becoming ready")?,
        );
    }
    // Persist last: discovery/connection failures leave both the running
    // generation and the stored selection intact. No DB future reaches crank.
    repository.set_markets(venue, markets.clone()).await?;
    Ok(PreparedMockReload {
        config,
        mapping,
        markets,
        candidate,
    })
}

/// Best-effort extract of the `MarketType` encoded in an instrument key like
/// `BTC/USDC-spot` or `ETH/USDC-perp`. Returns `None` if the key has no
/// recognizable suffix.
fn parse_market_type_from_instrument(instrument: &str) -> Option<MarketType> {
    let suffix = instrument.rsplit('-').next()?;
    suffix.parse::<MarketType>().ok()
}

/// Build the persisted top-of-book record. Each column is sourced from its
/// matching leg — bid fields from `top_bid`, ask fields from `top_ask`.
fn top_book_record(
    venue: Venue,
    instrument: &InstrumentDetails,
    book: &TopBookUpdate,
    received_at: DateTime<Utc>,
) -> TopBookDb {
    TopBookDb {
        received_at,
        venue,
        base: instrument.base.clone(),
        quote: instrument.quote.clone(),
        market_type: instrument.market_type.to_string(),
        ask_price: book.top_ask.price,
        ask_size: book.top_ask.size,
        bid_price: book.top_bid.price,
        bid_size: book.top_bid.size,
    }
}

/// Build a persisted perp-position record, or `None` for a flat
/// (`size == 0`) position. Flat positions are removed from state and must not
/// be persisted as a misleading `side = "long"`, `size = 0` row.
fn perp_position_record(
    account: &Account,
    symbol: Instrument,
    position: &PerpPosition,
    received_at: DateTime<Utc>,
) -> Option<PositionDb> {
    if position.size.is_zero() {
        return None;
    }
    Some(PositionDb {
        received_at,
        venue: account.venue.clone(),
        account_id: account.account_id.clone(),
        symbol,
        position_type: "margin".to_string(),
        side: if position.size.is_sign_positive() {
            "long".to_string()
        } else {
            "short".to_string()
        },
        size: position.size,
    })
}

/// Convert an exchange-supplied millisecond timestamp to a UTC datetime,
/// returning `None` (rather than panicking) for values that overflow `i64`
/// or fall outside chrono's representable range.
fn millis_to_datetime(ms: u64) -> Option<DateTime<Utc>> {
    i64::try_from(ms)
        .ok()
        .and_then(|ms| Utc.timestamp_millis_opt(ms).single())
}

/// Remove an order from the per-book open-order maps by its exchange
/// reference. `open_orders` is keyed by the external order id, so a
/// `ClientOrderId` reference is resolved by scanning each book's
/// `OrderInfo.client_order_id`. Returns whether an entry was removed.
///
/// Exchange order ids (and, in principle, client ids) are only unique within a
/// single venue/account book. The cancel result that drives this carries no
/// account/venue, so if the same id string is present in more than one book we
/// cannot tell which one the cancel targeted. Rather than delete the first
/// match in `HashMap` iteration order — which can purge an unrelated *live*
/// order and make a strategy re-quote and double its real exposure — we refuse
/// to guess: an ambiguous id is left in place (a ghost open order is the lesser
/// evil) and logged. The unambiguous single-book case is unchanged.
fn remove_open_order_by_reference(
    open_orders: &mut HashMap<BookKey, HashMap<String, OrderInfo>>,
    order_ref: &OrderReference,
) -> bool {
    // First pass (immutable): collect every (book, stored-id) that matches.
    let mut hits: Vec<(BookKey, String)> = Vec::new();
    for (book_key, orders) in open_orders.iter() {
        match order_ref {
            OrderReference::ExternalOrderId(oid) => {
                if orders.contains_key(oid.as_str()) {
                    hits.push((book_key.clone(), oid.to_string()));
                }
            }
            OrderReference::ClientOrderId(cloid) => {
                if let Some(oid) = orders.iter().find_map(|(oid, info)| {
                    (info.client_order_id.as_deref() == Some(cloid.as_str())).then(|| oid.clone())
                }) {
                    hits.push((book_key.clone(), oid));
                }
            }
        }
    }

    match hits.as_slice() {
        [] => false,
        [(book_key, oid)] => open_orders
            .get_mut(book_key)
            .is_some_and(|orders| orders.remove(oid).is_some()),
        _ => {
            warn!(
                ?order_ref,
                books = hits.len(),
                "order reference present in multiple books; refusing to guess which to remove"
            );
            false
        }
    }
}

fn order_admission_account(request: &ExecutionRequest) -> Option<&Account> {
    match request {
        ExecutionRequest::Orderbook(OrderActions::BulkPost((account, orders, _))) => {
            let all_reduce_only = !orders.is_empty()
                && orders
                    .iter()
                    .all(|(_, info)| info.tif == rengine_types::TimeInForce::ReduceOnly);
            if all_reduce_only {
                None
            } else {
                Some(account)
            }
        }
        ExecutionRequest::Orderbook(OrderActions::BulkModify((account, ..))) => Some(account),
        _ => None,
    }
}

/// Tracks active executor calls, not asynchronous venue settlement. Admission
/// and increment share the health writer's lock, so a supervisor cannot observe
/// zero between a successful health check and an admitted dispatch.
struct PendingOrderGuard {
    state: Arc<RwLock<State>>,
    account: Account,
}

impl PendingOrderGuard {
    fn begin(
        state: &Arc<RwLock<State>>,
        request: &ExecutionRequest,
        revision: u64,
    ) -> Result<Option<Self>> {
        let Some(account) = order_admission_account(request) else {
            return Ok(None);
        };
        let mut locked = state.write();
        if locked
            .order_health_revisions
            .get(account)
            .copied()
            .unwrap_or(0)
            != revision
        {
            bail!("order dispatch invalidated by health transition for {account}");
        }
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        if let Some(service) = locked.blocking_order_service(account, now_ms) {
            bail!("order dispatch blocked by service health: {service} (account {account})");
        }
        let count = locked
            .inflight_order_requests
            .entry(account.clone())
            .or_default();
        *count = count
            .checked_add(1)
            .ok_or_else(|| anyhow!("order dispatch count overflow"))?;
        Ok(Some(Self {
            state: state.clone(),
            account: account.clone(),
        }))
    }
}

impl Drop for PendingOrderGuard {
    fn drop(&mut self) {
        let mut state = self.state.write();
        if let Some(count) = state.inflight_order_requests.get_mut(&self.account) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.inflight_order_requests.remove(&self.account);
            }
        }
    }
}

/// RAII guard that guarantees an `EndExecution` is emitted for a pending EVM
/// dispatch even if the dispatch task panics (or is dropped at shutdown) before
/// it can settle. `pending_transactions[label]` is incremented before the task
/// is spawned and is only ever decremented by an `EndExecution`; the success
/// path defers that to the receipt poller and the failure path emits it
/// inline. If the task instead unwinds, neither fires and the strategy's
/// double-fire gate (`pending_transactions.contains_key`) stays stuck forever.
/// The task `defuse()`s this once settlement responsibility has been handed off
/// (inline emit on failure, or the poller on success); only an abnormal exit
/// leaves it armed, in which case `Drop` emits the clearing `EndExecution`.
struct PendingTxGuard {
    changes_tx: ChangesTx,
    lock: ExecutionLock,
    chain_id: u64,
    armed: bool,
}

impl PendingTxGuard {
    const fn defuse(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingTxGuard {
    fn drop(&mut self) {
        if self.armed {
            warn!(
                lock = ?self.lock,
                "evm dispatch task exited without settling; emitting EndExecution to clear pending"
            );
            send_changes(
                &self.changes_tx,
                vec![Action::EndExecution(self.lock.clone(), self.chain_id, 0)],
            );
        }
    }
}

/// Live registry of EVM reader chains. A concurrent map (rather than the
/// former immutable `Arc<HashMap>`) so chains can be added / updated / removed
/// at runtime from the UI while the HTTP and MCP layers — which hold a clone —
/// observe the change immediately. Every write happens on the single-threaded
/// engine crank, so the lock is effectively uncontended; readers clone the
/// `Arc<EvmReaderHandler>` out under a brief read lock and never hold the
/// guard across an `.await`.
#[derive(Clone, Default)]
pub struct EvmReaders(Arc<TokioRwLock<HashMap<Venue, Arc<EvmReaderHandler>>>>);

impl EvmReaders {
    fn from_map(map: HashMap<Venue, Arc<EvmReaderHandler>>) -> Self {
        Self(Arc::new(TokioRwLock::new(map)))
    }

    /// Clone out the handler for `venue`, releasing the read lock immediately.
    pub async fn get(&self, venue: &Venue) -> Option<Arc<EvmReaderHandler>> {
        self.0.read().await.get(venue).cloned()
    }

    /// Sorted list of currently-registered venues.
    pub async fn venues(&self) -> Vec<Venue> {
        let mut v: Vec<Venue> = self.0.read().await.keys().cloned().collect();
        v.sort();
        v
    }

    /// Snapshot of `(venue, handler)` pairs so callers can iterate (and
    /// `.await` per item) without holding the lock.
    pub async fn snapshot(&self) -> Vec<(Venue, Arc<EvmReaderHandler>)> {
        self.0
            .read()
            .await
            .iter()
            .map(|(v, h)| (v.clone(), h.clone()))
            .collect()
    }

    /// Insert or replace `venue`'s handler, returning the previous one so the
    /// caller can `abort()` its background tasks.
    pub async fn insert(
        &self,
        venue: Venue,
        handler: Arc<EvmReaderHandler>,
    ) -> Option<Arc<EvmReaderHandler>> {
        self.0.write().await.insert(venue, handler)
    }

    /// Remove `venue`'s handler, returning it for teardown.
    pub async fn remove(&self, venue: &Venue) -> Option<Arc<EvmReaderHandler>> {
        self.0.write().await.remove(venue)
    }
}
type ActionResult = (
    Vec<Record>,
    HashSet<StateUpdateKey>,
    HashMap<VenueBookKey, Vec<PublicTrade>>,
);

use crate::events::{LiveEvent, LiveEventTx};

pub struct Engine {
    state: Arc<RwLock<State>>,
    pub strategies_handler: StrategiesHandler,
    pub transformers_handler: TransformersHandler,
    changes_tx: ChangesTx,
    changes_rx: ChangesRx,
    external_requests_rx: UnboundedReceiver<ExecutionRequest>,
    snapshot_client: SnapshotClient,
    snapshot_requests_rx: tokio::sync::mpsc::Receiver<SnapshotRequest>,
    order_health_revisions_seen: HashMap<Account, u64>,
    reader_exchanges: Exchanges,
    execution_exchanges: ExecutionExchanges,
    mappings: Mapping,
    spot_trades_exposures: TradesExposure,
    db: Db,
    handles: Vec<JoinHandle<Result<()>>>,
    /// Public-reader WS/streamer `JoinHandle`s, keyed by venue so a respawn
    /// (`set_enabled_markets` / `extend_mapping_and_enable`) can drop the old
    /// venue's handles instead of leaking them into `handles` for the
    /// process lifetime. Abort on teardown is driven by the per-venue
    /// `AbortHandle`s the reader already tracks via `track_public_handle`.
    public_reader_handles: HashMap<Venue, Vec<JoinHandle<Result<()>>>>,
    save_public_trades: bool,
    save_l2_book: bool,
    top_book_streams: StreamMap<VenueBookKey, WatchStream<TopBookUpdate>>,
    register_rx: UnboundedReceiver<(VenueBookKey, watch::Receiver<TopBookUpdate>)>,
    l2_depth_streams: StreamMap<VenueBookKey, WatchStream<OrderBook>>,
    l2_register_rx: UnboundedReceiver<(VenueBookKey, watch::Receiver<OrderBook>)>,
    /// Shared top-of-book + L2 depth fan-out bus. Handed to every public
    /// connector; connectors publish, engine consumes via `register_rx` /
    /// `l2_register_rx`.
    md_registry: MarketDataRegistry,
    pub evm_readers: EvmReaders,
    pub evm_executors: HashMap<EvmAccount, Arc<AnyEvmExecutor>>,
    /// The single shared signer key (`[evm_executor]`) used to auto-build an
    /// EOA executor for every EVM chain — including chains added at runtime.
    /// `None` means no signing key is configured (read-only EVM deployment).
    evm_shared_signer: Option<String>,
    /// Current reader configuration per venue. Kept in sync with whatever
    /// the live WS/polling tasks were spawned against so that
    /// `set_enabled_markets` can rebuild a venue off its latest config.
    readers_config: HashMap<Venue, ReaderExchangeConfig>,
    /// Mock-exchange accounts declared via `[exchanges."…|…|…"]` with
    /// `type = "mock"`, grouped by venue. The reader loop picks these up
    /// when it builds the `MockExchangeAdapter` so public + private sides
    /// share a single WS pump. Non-mock venues don't appear here.
    mock_accounts: HashMap<Venue, Vec<Account>>,
    mock_reload_jobs: JoinSet<MockReloadCompletion>,
    mock_reload_busy: HashSet<Venue>,
    mock_retired_jobs: JoinSet<()>,
    /// Receivers are swapped on crank, so retired generations cannot inject
    /// queued book/private updates after a reload installs.
    mock_changes: StreamMap<Venue, MockChangesStream>,
    /// Channel for out-of-band commands (market selection edits coming
    /// from HTTP/MCP). Processed in the crank loop so we keep the engine
    /// single-threaded for config mutations.
    venue_cmd_tx: UnboundedSender<VenueCommand>,
    venue_cmd_rx: UnboundedReceiver<VenueCommand>,
    /// Broadcast of `LiveEvent`s to control-plane subscribers (HTTP SSE).
    /// Sends are non-blocking and drop if no receiver is listening — the
    /// engine treats this channel as pure fan-out telemetry.
    events_tx: LiveEventTx,
    // why: one shared ws connection per trading address; multiple HyperLiquidPrivate
    // instances on the same wallet (spot + perp) reuse it instead of double-connecting.
    hyperliquid_ws_hub: HyperliquidWsHub,
}

impl Engine {
    const BUFFER_SIZE: usize = 2048;
    #[cfg(test)]
    pub async fn new_test() -> Result<(Self, UnboundedSender<ExecutionRequest>)> {
        let config = Config::default();
        let (events_tx, _) = broadcast::channel(16);
        Self::new(config, events_tx).await
    }
    /// Build (but do not register) a single EVM executor for `account`. The
    /// venue's reader must already be live — the executor reuses its provider,
    /// chain id and pending-tx channel. Shared by boot wiring and runtime
    /// chain-add.
    async fn build_evm_executor(
        &self,
        account: &EvmAccount,
        config: EvmExecutionConfig,
    ) -> Result<Arc<AnyEvmExecutor>> {
        let handler = self
            .evm_readers
            .get(&account.venue)
            .await
            .ok_or_else(|| anyhow!("no evm reader for venue {}", account.venue))?;

        let executor = match config {
            EvmExecutionConfig::Eoa { private_key } => AnyEvmExecutor::Eoa(
                EvmExecutor::new_with_provider(
                    handler.reader.provider.clone(),
                    private_key,
                    handler.pending_tx_tx.clone(),
                    handler.reader.chain_id,
                    account.venue.clone(),
                )
                .await?,
            ),
            EvmExecutionConfig::Safe {
                private_key,
                safe_address,
            } => {
                let safe_nonce = Arc::new(SafeNonceCache::new());
                AnyEvmExecutor::Safe(
                    SafeExecutor::new(
                        handler.reader.http_url.clone(),
                        private_key,
                        safe_address,
                        handler.reader.chain_id,
                        safe_nonce,
                        handler.pending_tx_tx.clone(),
                    )
                    .await?,
                )
            }
        };

        Ok(Arc::new(executor))
    }

    async fn setup_evm_executors(
        &mut self,
        evm_executors_config: HashMap<EvmAccount, EvmExecutionConfig>,
    ) -> Result<()> {
        // Explicit per-account executors first. These can be Safe or use a
        // distinct key, and win over the shared-signer auto-EOA below.
        for (account, config) in evm_executors_config {
            info!("setup evm executor {account}");
            match self.build_evm_executor(&account, config).await {
                Ok(executor) => {
                    self.evm_executors.insert(account, executor);
                }
                Err(err) => error!(%account, ?err, "failed to set up evm executor"),
            }
        }

        // Auto-EOA: every EVM chain gets an executor built from the single
        // shared signer unless an explicit one already covers its account.
        self.ensure_shared_executors().await;
        Ok(())
    }

    /// The auto-executor account for a chain: `{venue}|default`. The venue is
    /// the per-chain "prefix" so one shared key drives every chain.
    fn shared_executor_account(venue: &Venue) -> EvmAccount {
        EvmAccount {
            venue: venue.clone(),
            account_id: "default".into(),
        }
    }

    /// Ensure every live EVM reader venue has an executor built from the
    /// shared signer. No-op when no shared signer is configured or an executor
    /// for `{venue}|default` already exists.
    async fn ensure_shared_executors(&mut self) {
        let Some(private_key) = self.evm_shared_signer.clone() else {
            return;
        };
        for (venue, _handler) in self.evm_readers.snapshot().await {
            self.ensure_shared_executor(&venue, &private_key).await;
        }
    }

    /// Single-venue variant of [`Self::ensure_shared_executors`], used when a
    /// chain is added at runtime.
    async fn ensure_shared_executor(&mut self, venue: &Venue, private_key: &str) {
        let account = Self::shared_executor_account(venue);
        if self.evm_executors.contains_key(&account) {
            return;
        }
        let config = EvmExecutionConfig::Eoa {
            private_key: private_key.to_string(),
        };
        match self.build_evm_executor(&account, config).await {
            Ok(executor) => {
                info!(%venue, "auto-registered shared EOA executor");
                self.evm_executors.insert(account, executor);
            }
            Err(err) => error!(%venue, ?err, "failed to auto-register shared executor"),
        }
    }

    /// Register the built-in `generic_balance` / `generic_allowance`
    /// multicall readers on every EVM venue.
    ///
    /// The monitored account set is the union of:
    /// - addresses listed under `monitored_accounts` in the venue's
    ///   `EvmReaderConfig`, and
    /// - every configured `EvmExecutor`'s monitored address (signer EOA or
    ///   Safe address) — so just configuring an executor is enough to start
    ///   tracking its on-chain balances and approvals.
    ///
    /// The allowance reader is skipped on venues with no configured
    /// `monitored_spenders` to avoid issuing empty multicalls.
    async fn register_generic_evm_multicalls(&self) {
        for (venue, handler) in self.evm_readers.snapshot().await {
            self.register_generic_evm_multicall_for(&venue, &handler)
                .await;
        }
    }

    /// Register the generic balance / allowance multicalls for a single venue.
    /// Re-run when a chain (and its executor) is added at runtime so the new
    /// chain immediately tracks the executor's on-chain balances.
    async fn register_generic_evm_multicall_for(&self, venue: &Venue, handler: &EvmReaderHandler) {
        let mut accounts: Vec<EvmAddress> = handler.reader.monitored_accounts.clone();
        for (account, executor) in &self.evm_executors {
            if &account.venue == venue {
                accounts.push(executor.monitored_address());
            }
        }
        accounts.sort();
        accounts.dedup();

        if accounts.is_empty() {
            info!(%venue, "no accounts to monitor; skipping generic evm multicalls");
            return;
        }

        let balance_reader = GenericBalanceMulticall::new(GenericBalanceConfig {
            chain_id: handler.reader.chain_id,
            multicall_address: handler.reader.multicall_address,
            accounts: accounts.clone(),
            tokens: handler.reader.tokens.clone(),
            every_x_block: handler.reader.generic_balance_every_x_block,
        });
        handler
            .add_native_multicall_reader("generic_balance", Box::new(balance_reader))
            .await;
        info!(%venue, ?accounts, "registered generic balance multicall");

        if handler.reader.monitored_spenders.is_empty() {
            info!(%venue, "no monitored_spenders configured; skipping generic allowance reader");
            return;
        }

        let allowance_reader = GenericAllowanceMulticall::new(GenericAllowanceConfig {
            chain_id: handler.reader.chain_id,
            accounts,
            spenders: handler.reader.monitored_spenders.clone(),
            tokens: handler.reader.tokens.clone(),
            every_x_block: handler.reader.generic_allowance_every_x_block,
        });
        handler
            .add_native_multicall_reader("generic_allowance", Box::new(allowance_reader))
            .await;
        info!(%venue, "registered generic allowance multicall");
    }

    async fn setup_exchanges(
        &mut self,
        exchanges: HashMap<Account, ExchangeConfig>,
        readers: HashMap<Venue, ReaderExchangeConfig>,
    ) -> Result<()> {
        let mut hl_asset_index: Option<HyperliquidAssetIndex> = None;

        for (account, exchange) in exchanges {
            let exposures = self
                .spot_trades_exposures
                .load_account_exposure(account.clone())
                .await?;

            for (key, exposure) in exposures {
                info!(?exposure, "init_exposure exposure {key}");
                let _ = self
                    .state
                    .write()
                    .spot_exposures
                    .insert(key.clone(), exposure)
                    .unwrap_or_default();
            }

            info!("setup account {account}");
            match exchange {
                ExchangeConfig::Hyperliquid(config) => {
                    // HIP-3 dex list drives both signed-order asset-index
                    // resolution and per-dex polling of the isolated
                    // clearinghouse / open orders / fills.
                    let hip3_dexes = match readers.get(&account.venue) {
                        Some(ReaderExchangeConfig::Hyperliquid(rcfg)) => rcfg.hip3_dexes.clone(),
                        _ => Vec::new(),
                    };

                    let asset_index = match hl_asset_index.clone() {
                        Some(idx) => idx,
                        None => {
                            let idx = HyperliquidAssetIndex::new();
                            if let Err(err) = idx.refresh_with_hip3(&hip3_dexes).await {
                                warn!(?err, "hyperliquid asset index refresh failed — signed orders may fail until a retry");
                            }
                            hl_asset_index = Some(idx.clone());
                            idx
                        }
                    };
                    let exchange = HyperLiquidPrivate::new(
                        account.clone(),
                        config.clone(),
                        self.mappings.clone(),
                        asset_index,
                        self.changes_tx.clone(),
                        hip3_dexes,
                        &mut self.hyperliquid_ws_hub,
                    )
                    .await;

                    self.reader_exchanges.register_private_exchange(
                        account.clone(),
                        Arc::new(exchange.http),
                        config.private_exchange_polling_config,
                    );

                    self.execution_exchanges
                        .register(account, Arc::new(exchange.exchange));

                    self.handles.extend(exchange.handles);
                }
                ExchangeConfig::BinancePerp(config) => {
                    let (api_key, secret_key) = config.get_credentials()?;

                    let exchange = BinancePerpPrivate::new(
                        account.clone(),
                        self.changes_tx.clone(),
                        self.mappings.clone(),
                        api_key,
                        secret_key,
                    )
                    .await?;

                    self.reader_exchanges.register_private_exchange(
                        account.clone(),
                        Arc::new(exchange.http),
                        config.private_exchange_polling_config,
                    );

                    self.execution_exchanges
                        .register(account, Arc::new(exchange.exchange));

                    self.handles.extend(exchange.handles);
                }
                ExchangeConfig::BinanceSpot(config) => {
                    let (api_key, secret_key) = config.get_credentials()?;

                    let exchange = BinanceSpotPrivate::new(
                        account.clone(),
                        self.changes_tx.clone(),
                        self.mappings.clone(),
                        api_key,
                        secret_key,
                    )
                    .await?;

                    self.reader_exchanges.register_private_exchange(
                        account.clone(),
                        Arc::new(exchange.http),
                        config.private_exchange_polling_config,
                    );

                    self.execution_exchanges
                        .register(account, Arc::new(exchange.exchange));

                    self.handles.extend(exchange.handles);
                }
                ExchangeConfig::Mock(_) => {
                    // Mock accounts don't register here — we stash them and
                    // let the reader loop build the `MockExchangeAdapter`
                    // with the full (accounts × instruments) subscription
                    // set. The adapter-owned executor then gets registered
                    // per account in `spawn_mock_reader`.
                    self.mock_accounts
                        .entry(account.venue.clone())
                        .or_default()
                        .push(account);
                }
                ExchangeConfig::Polymarket(config) => {
                    let exchange = polymarket::PolymarketPrivate::new(
                        account.clone(),
                        config,
                        self.mappings.clone(),
                        self.changes_tx.clone(),
                    )
                    .await?;

                    self.reader_exchanges.register_private_exchange(
                        account.clone(),
                        exchange.http.clone(),
                        Default::default(),
                    );
                    self.execution_exchanges
                        .register(account, exchange.exchange.clone());
                    self.handles.extend(exchange.handles);
                }
            }
        }

        for (venue, exchange) in readers {
            self.spawn_public_reader(venue, exchange).await;
        }

        Ok(())
    }

    /// Spawn the WS/streamer tasks for a single public reader and register
    /// the polling reader. All spawned handles are tracked against `venue`
    /// so `stop_public_reader` can tear down just that venue.
    async fn spawn_public_reader(&mut self, venue: Venue, exchange: ReaderExchangeConfig) {
        info!("setup venue {venue}");
        let md = self.md_registry.clone();
        match exchange.clone() {
            ReaderExchangeConfig::Hyperliquid(config) => {
                let exchange = HyperLiquidPublic::new(
                    venue.clone(),
                    config.clone(),
                    self.changes_tx.clone(),
                    self.mappings.clone(),
                    md,
                );

                for h in &exchange.handles {
                    self.reader_exchanges
                        .track_public_handle(venue.clone(), h.abort_handle());
                }

                self.reader_exchanges.register_public_exchange(
                    venue.clone(),
                    Arc::new(exchange.http),
                    config.public_exchange_polling_config,
                    Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
                );

                self.public_reader_handles
                    .entry(venue.clone())
                    .or_default()
                    .extend(exchange.handles);
            }
            ReaderExchangeConfig::BinanceSpot(config) => {
                let exchange = BinanceSpotPublic::new(
                    venue.clone(),
                    config.clone(),
                    self.changes_tx.clone(),
                    self.mappings.clone(),
                    md,
                )
                .await;

                for h in &exchange.handles {
                    self.reader_exchanges
                        .track_public_handle(venue.clone(), h.abort_handle());
                }

                self.reader_exchanges.register_public_exchange(
                    venue.clone(),
                    Arc::new(exchange.http),
                    config.public_exchange_polling_config,
                    Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
                );

                self.public_reader_handles
                    .entry(venue.clone())
                    .or_default()
                    .extend(exchange.handles);
            }
            ReaderExchangeConfig::BinancePerp(config) => {
                let exchange = BinancePerpPublic::new(
                    venue.clone(),
                    config.clone(),
                    self.changes_tx.clone(),
                    self.mappings.clone(),
                    md,
                )
                .await;

                for h in &exchange.handles {
                    self.reader_exchanges
                        .track_public_handle(venue.clone(), h.abort_handle());
                }

                self.reader_exchanges.register_public_exchange(
                    venue.clone(),
                    Arc::new(exchange.http),
                    config.public_exchange_polling_config,
                    Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
                );

                self.public_reader_handles
                    .entry(venue.clone())
                    .or_default()
                    .extend(exchange.handles);
            }
            ReaderExchangeConfig::Mock(config) => {
                if let Err(err) = self.spawn_mock_reader(venue.clone(), &config).await {
                    error!(%venue, ?err, "failed to spawn mock-exchange reader");
                }
            }
            ReaderExchangeConfig::Polymarket(config) => {
                let polling = config.effective_public_polling_config();
                let exchange = polymarket::PolymarketPublic::new(
                    venue.clone(),
                    config.clone(),
                    self.changes_tx.clone(),
                    md,
                    self.mappings.clone(),
                );
                for h in &exchange.handles {
                    self.reader_exchanges
                        .track_public_handle(venue.clone(), h.abort_handle());
                }
                self.reader_exchanges.register_public_exchange(
                    venue.clone(),
                    exchange.http,
                    polling,
                    Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
                );
            }
        }

        self.readers_config.insert(venue, exchange);
    }

    async fn spawn_mock_reader(
        &mut self,
        venue: Venue,
        config: &rengine_config::MockExchangePublicConfig,
    ) -> Result<()> {
        let accounts = self.mock_accounts.get(&venue).cloned().unwrap_or_default();
        let candidate =
            build_mock_candidate(&venue, config, &accounts, self.mappings.clone()).await?;
        self.install_mock_reader(venue, config, candidate);
        Ok(())
    }

    /// No I/O or awaiting here: swap ownership, register polling tasks, and
    /// replace the generation-specific receiver as one crank operation.
    fn install_mock_reader(
        &mut self,
        venue: Venue,
        config: &rengine_config::MockExchangePublicConfig,
        candidate: MockReaderCandidate,
    ) {
        self.reader_exchanges.stop_public_venue(&venue);
        self.public_reader_handles.remove(&venue);
        let (adapter, stream) = candidate.into_installed();
        if let Some(mut retired) = self.mock_changes.insert(venue.clone(), stream) {
            let tx = self.changes_tx.clone();
            self.mock_retired_jobs.spawn(async move {
                while let Some(mut batch) = retired.next().await {
                    batch.retain(|a| {
                        matches!(
                            a,
                            Action::HandleExecutionResult(_) | Action::RecordTrades(_)
                        )
                    });
                    if !batch.is_empty() {
                        send_changes(&tx, batch);
                    }
                }
            });
        }
        self.reader_exchanges
            .track_public_handle(venue.clone(), adapter.ws_handle.abort_handle());
        self.reader_exchanges.register_public_exchange(
            venue.clone(),
            adapter.public_reader.clone(),
            config.public_exchange_polling_config.clone(),
            Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
        );
        for account in self.mock_accounts.get(&venue).cloned().unwrap_or_default() {
            let bound = MockExchangeBoundExecutor::new(adapter.executor.clone(), account.clone());
            self.execution_exchanges.register(account, Arc::new(bound));
        }
    }

    fn start_mock_reload(
        &mut self,
        venue: Venue,
        config: rengine_config::MockExchangePublicConfig,
        markets: Vec<MarketSelectionDb>,
        resp: oneshot::Sender<Result<()>>,
    ) {
        if !self.mock_reload_busy.insert(venue.clone()) {
            let _ = resp.send(Err(anyhow!(
                "mock market reload already in progress for {venue}"
            )));
            return;
        }
        let accounts = self.mock_accounts.get(&venue).cloned().unwrap_or_default();
        let repository = self.db.duckdb.clone();
        self.mock_reload_jobs.spawn(async move {
            // An accepted operation runs to completion even if its caller
            // disconnects: cancelling a DB write cannot reliably roll it back.
            let result = std::panic::AssertUnwindSafe(prepare_mock_reload(
                venue.clone(),
                config,
                accounts,
                markets,
                repository,
            ))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(anyhow!("mock market preparation panicked")));
            (venue, resp, result)
        });
    }

    fn finish_mock_reload(&mut self, completion: MockReloadCompletion) {
        let (venue, resp, result) = completion;
        self.mock_reload_busy.remove(&venue);
        let result = result.map(|prepared| {
            self.mappings.extend(prepared.mapping);
            self.install_mock_reader(venue.clone(), &prepared.config, prepared.candidate);
            self.readers_config
                .insert(venue.clone(), ReaderExchangeConfig::Mock(prepared.config));
            self.purge_unsubscribed_state(&venue, &prepared.markets);
        });
        if resp.send(result).is_err() {
            warn!(%venue, "mock reload response channel closed");
        }
    }

    /// Apply a new persisted market selection for `venue`: write to the
    /// `DuckDB` table, mutate the live reader config, and tear down + respawn
    /// the venue's public reader. Other venues are not touched. MOCK must use
    /// `VenueConfigurator::set_enabled_markets` so preparation runs off-crank.
    pub async fn set_enabled_markets(
        &mut self,
        venue: Venue,
        markets: Vec<MarketSelectionDb>,
    ) -> Result<()> {
        let Some(mut reader) = self.readers_config.get(&venue).cloned() else {
            bail!("no reader configured for venue {venue}");
        };

        if matches!(reader, ReaderExchangeConfig::Mock(_)) {
            bail!("mock market reloads must be submitted through VenueConfigurator");
        }
        self.db
            .duckdb
            .set_markets(venue.clone(), markets.clone())
            .await?;

        // Build a Config-shaped wrapper so we can reuse apply_market_selection.
        let mut tmp = rengine_config::Config::default();
        tmp.readers.insert(venue.clone(), reader.clone());
        tmp.apply_market_selection(&markets);
        if let Some(updated) = tmp.readers.remove(&venue) {
            reader = updated;
        }

        self.reader_exchanges.stop_public_venue(&venue);
        // Drop the previous reader's WS/streamer JoinHandles for this venue;
        // the tasks were aborted by `stop_public_venue` above.
        self.public_reader_handles.remove(&venue);
        self.spawn_public_reader(venue.clone(), reader).await;
        self.purge_unsubscribed_state(&venue, &markets);
        Ok(())
    }

    /// Drop `State` entries (top books, market specs) for markets on `venue`
    /// that are no longer in the persisted selection. Without this, the UI
    /// dropdown — which derives its instrument list from `state.book` keys —
    /// keeps showing unselected markets with stale quotes after the reader
    /// restart. The WS pump has already been aborted, so no new updates land
    /// for these keys; we just remove the last-known values.
    fn purge_unsubscribed_state(&self, venue: &Venue, markets: &[MarketSelectionDb]) {
        let allowed: HashSet<Instrument> = markets
            .iter()
            .filter_map(|row| {
                self.mappings
                    .map_instrument(venue, &row.instrument)
                    .ok()
                    .map(|d| d.key())
            })
            .collect();
        let mut state = self.state.write();
        state
            .book
            .retain(|k, _| &k.venue != venue || allowed.contains(&k.instrument));
        state
            .market_specs
            .retain(|k, _| &k.venue != venue || allowed.contains(&k.instrument));
        // L2 depth is exposed to strategies via the `orderbook` binding; drop
        // it for deselected markets too, otherwise a strategy keeps reading the
        // last (now frozen) L2 snapshot as if it were live.
        state
            .orderbooks
            .retain(|k, _| &k.venue != venue || allowed.contains(&k.instrument));
    }

    /// Read the current persisted selection for `venue` straight from the DB.
    pub async fn enabled_markets(&self, venue: Venue) -> Result<Vec<MarketSelectionDb>> {
        self.db.duckdb.list_markets(venue).await
    }

    /// Runtime equivalent of `set_enabled_markets` for adding instruments
    /// that weren't in the venue's startup mapping. Atomic-swap mapping
    /// extension + metadata upsert + enabled-markets append + reader
    /// respawn — all serialised on the crank so trading state stays
    /// consistent. Existing entries in any of these are preserved (the
    /// mapping merge keeps the older details, the enabled-markets union
    /// dedupes on `(venue, instrument, market_type)`).
    ///
    /// Restart-survival: the metadata rows persisted in step 2 carry the
    /// market's `condition_id` in `extra_json`. On engine startup, the
    /// reconciliation pass in [`Engine::new`] reads those rows back per
    /// polymarket reader and feeds the `condition_ids` into the reader's
    /// `pinned_condition_ids`, so `discover_mapping` and the public
    /// reader's token-index refresh both pull them in alongside the top-N
    /// by volume. The persisted enabled row therefore stays valid across
    /// restarts without any extra plumbing.
    pub async fn extend_mapping_and_enable(
        &mut self,
        venue: Venue,
        mapping_fragment: MappingInner,
        metadata: Vec<MarketMetadataDb>,
        markets_to_enable: Vec<MarketSelectionDb>,
    ) -> Result<()> {
        if matches!(
            self.readers_config.get(&venue),
            Some(ReaderExchangeConfig::Mock(_))
        ) {
            bail!("mock market reloads must use SetEnabledMarkets");
        }
        // 1. Atomic mapping swap. Other readers (different venues) keep
        // their old Arc; this venue's existing reader will be torn down in
        // step 4 and respawned with the new mapping.
        self.mappings.extend(mapping_fragment);

        // 2. Persist metadata so the UI / list_market_metadata sees the new
        // rows after the next refresh, and so the engine can rebuild the
        // catalogue on a future restart.
        if !metadata.is_empty() {
            self.db.duckdb.upsert_market_metadata(metadata).await?;
        }

        // 3. Union the new markets with whatever the venue already has
        // enabled, dedupe, and persist.
        let mut existing = self.db.duckdb.list_markets(venue.clone()).await?;
        let mut seen: HashSet<(Instrument, MarketType)> = existing
            .iter()
            .map(|r| (r.instrument.clone(), r.market_type))
            .collect();
        for m in markets_to_enable {
            if seen.insert((m.instrument.clone(), m.market_type)) {
                existing.push(m);
            }
        }
        let merged = existing;

        // 4. Pin the new condition_ids on the in-memory reader config so
        // the respawned reader's `refresh_token_index` knows to fetch them
        // even though they're outside Gamma's top-N. The startup
        // reconciliation pass already pinned everything from
        // market_metadata; here we mirror that for the freshly-added rows
        // before the respawn happens (one read of metadata is wasteful so
        // we extract the ids straight from the upsert payload above).
        let new_condition_ids: Vec<String> = self
            .db
            .duckdb
            .list_market_metadata(venue.clone())
            .await?
            .iter()
            .filter_map(|row| {
                let v = serde_json::from_str::<serde_json::Value>(&row.extra_json).ok()?;
                v.get("condition_id")
                    .and_then(|x| x.as_str())
                    .map(str::to_string)
            })
            .collect();
        if let Some(ReaderExchangeConfig::Polymarket(cfg)) = self.readers_config.get_mut(&venue) {
            cfg.pinned_condition_ids = new_condition_ids;
        }

        // 5. Same restart dance as `set_enabled_markets` so the public
        // reader picks up the extended mapping + new subscription set.
        self.db
            .duckdb
            .set_markets(venue.clone(), merged.clone())
            .await?;

        let Some(mut reader) = self.readers_config.get(&venue).cloned() else {
            bail!("no reader configured for venue {venue}");
        };

        let mut tmp = rengine_config::Config::default();
        tmp.readers.insert(venue.clone(), reader.clone());
        tmp.apply_market_selection(&merged);
        if let Some(updated) = tmp.readers.remove(&venue) {
            reader = updated;
        }

        self.reader_exchanges.stop_public_venue(&venue);
        // Drop the previous reader's WS/streamer JoinHandles for this venue;
        // the tasks were aborted by `stop_public_venue` above.
        self.public_reader_handles.remove(&venue);
        self.spawn_public_reader(venue.clone(), reader).await;
        // Don't purge — every entry in `merged` is now subscribed and the
        // mapping has all of them.
        Ok(())
    }

    /// Force an on-demand metadata refresh for `venue`. Asks the registered
    /// public reader for the freshest [`MarketMetadataDb`] rows and
    /// persists them. Returns how many rows landed in the table. Idempotent:
    /// the metadata table key is `(venue, instrument)` so repeated calls
    /// just overwrite.
    pub async fn refresh_market_metadata(&self, venue: Venue) -> Result<usize> {
        let reader = self
            .reader_exchanges
            .public_reader(&venue)
            .ok_or_else(|| anyhow!("no public reader for venue {venue}"))?;
        let rows = reader.fetch_market_metadata().await?;
        let count = rows.len();
        if !rows.is_empty() {
            self.db.duckdb.upsert_market_metadata(rows).await?;
        }
        Ok(count)
    }

    /// Configured reader kind by venue. Used by the API/MCP layer so the
    /// frontend can show per-venue tabs without reaching into engine
    /// internals.
    pub fn readers_config_snapshot(&self) -> HashMap<Venue, ReaderKind> {
        self.readers_config
            .iter()
            .map(|(v, cfg)| (v.clone(), ReaderKind::from(cfg)))
            .collect()
    }

    /// Build the clone-able handle the HTTP/MCP layer uses to drive
    /// venue-selection changes. Call this after `Engine::new` returns but
    /// before `crank` starts — the resulting handle is valid for the
    /// lifetime of the engine.
    pub fn venue_configurator(&self) -> VenueConfigurator {
        VenueConfigurator::new(
            self.readers_config_snapshot(),
            self.mappings.clone(),
            self.db.duckdb.clone(),
            self.venue_cmd_tx.clone(),
        )
    }

    async fn setup_evm_readers(
        repo: Arc<dyn MultiCallRepository>,
        evm_logs_repo: Arc<dyn EvmLogsRepository>,
        analytic_repo: Option<Arc<dyn AnalyticRepository>>,
        changes_tx: ChangesTx,
        state: Arc<RwLock<State>>,
        evm_readers_config: HashMap<Venue, EvmReaderConfig>,
    ) -> HashMap<Venue, Arc<EvmReaderHandler>> {
        let futures = evm_readers_config.into_iter().map(|(venue, config)| {
            let state = state.clone();
            let changes_tx = changes_tx.clone();
            let repo_clone = repo.clone();
            let evm_logs_repo_clone = evm_logs_repo.clone();
            let analytic_repo = analytic_repo.clone();
            async move {
                match EvmReaderHandler::try_new(
                    venue.clone(),
                    config,
                    state,
                    repo_clone,
                    evm_logs_repo_clone,
                    analytic_repo,
                    changes_tx,
                )
                .await
                {
                    Ok(handler) => Ok((venue, handler)),
                    Err(err) => Err(err),
                }
            }
        });

        let results = join_all(futures).await;

        let mut handlers = HashMap::new();
        for res in results {
            match res {
                Ok((venue, handler)) => {
                    info!(%venue, "evm reader initialized");
                    handlers.insert(venue, Arc::new(handler));
                }
                Err(err) => {
                    error!(?err, "couldn't initialize evm reader");
                }
            }
        }

        handlers
    }

    pub async fn evm_handler(&self, venue: Venue) -> Option<Arc<EvmReaderHandler>> {
        self.evm_readers.get(&venue).await
    }

    /// Add a new EVM reader chain, or replace an existing one (same `venue`
    /// overrides — whether it came from TOML or a prior dynamic add).
    ///
    /// Build-new-then-swap: the new handler is constructed first, which probes
    /// the RPC via `EvmReaderHandler::try_new`; only on success is the old
    /// handler swapped in and its tasks aborted. A dead RPC therefore fails
    /// the call without disturbing the currently-running chain. The config is
    /// persisted (DB row overrides TOML on the next boot) and the chain gets a
    /// shared-signer EOA executor plus generic balance/allowance multicalls.
    pub async fn add_or_update_evm_reader(
        &mut self,
        venue: Venue,
        mut config: EvmReaderConfig,
    ) -> Result<()> {
        // Merge curated default tokens for this chain (mirrors boot wiring).
        if config.use_default_tokens {
            let defaults = DefaultTokens::load();
            let known: HashSet<_> = config.tokens.iter().map(|t| t.address).collect();
            for t in defaults.for_chain(config.chain_id) {
                if !known.contains(&t.address) {
                    config.tokens.push(t.clone());
                }
            }
        }

        let config_json =
            serde_json::to_string(&config).context("serializing evm reader config")?;

        // Construct the new handler first — `try_new` fetches the latest block
        // and fails fast on a bad URL, before we touch the live map or DB.
        let handler = EvmReaderHandler::try_new(
            venue.clone(),
            config,
            self.state.clone(),
            self.db.duckdb.clone(),
            self.db.duckdb.clone(),
            self.db.analytic_repo(),
            self.changes_tx.clone(),
        )
        .await
        .with_context(|| format!("building evm reader for {venue}"))?;
        let handler = Arc::new(handler);

        if let Some(old) = self
            .evm_readers
            .insert(venue.clone(), handler.clone())
            .await
        {
            old.abort();
        }

        self.db
            .duckdb
            .upsert_evm_reader(EvmReaderDb {
                venue: venue.to_string(),
                config_json,
            })
            .await?;

        // Auto-wire the shared-signer EOA executor, then (re-)register the
        // generic balance/allowance multicalls so the new chain immediately
        // tracks the executor's on-chain balances.
        if let Some(key) = self.evm_shared_signer.clone() {
            self.ensure_shared_executor(&venue, &key).await;
        }
        self.register_generic_evm_multicall_for(&venue, &handler)
            .await;

        info!(%venue, "evm reader added/updated at runtime");
        Ok(())
    }

    /// Remove an EVM reader chain (and its auto-executor): abort the reader's
    /// background tasks and delete the persisted row so it stays gone across
    /// restarts.
    pub async fn remove_evm_reader(&mut self, venue: Venue) -> Result<()> {
        if let Some(old) = self.evm_readers.remove(&venue).await {
            old.abort();
        }
        self.evm_executors
            .remove(&Self::shared_executor_account(&venue));
        self.db.duckdb.remove_evm_reader(venue.clone()).await?;
        info!(%venue, "evm reader removed at runtime");
        Ok(())
    }

    /// Clone of the internal `ChangesTx`. Integration tests use this to feed
    /// actions from a test-only exchange (e.g. the mock-exchange adapter) into
    /// the same channel the engine already listens on.
    pub fn changes_tx_clone(&self) -> ChangesTx {
        self.changes_tx.clone()
    }

    /// Shared handle to the engine's `DuckDB` actor. Integration tests read
    /// persisted trades/exposures from here after driving fills through the
    /// adapter, without needing to plumb `Db` out separately.
    pub fn duckdb(&self) -> Arc<rengine_db::DuckDb> {
        self.db.duckdb.clone()
    }

    /// Register an execution exchange after construction, bypassing the
    /// `ExchangeConfig`-driven wiring in `setup_exchanges`. Intended for tests
    /// that inject a hand-built `ExchangeExecution` implementation.
    pub fn register_execution_exchange<E>(&mut self, account: Account, exec: Arc<E>)
    where
        E: rengine_interfaces::ExchangeExecution + Send + Sync + 'static,
    {
        self.execution_exchanges.register(account, exec);
    }

    pub async fn new(
        mut config: Config,
        events_tx: LiveEventTx,
    ) -> Result<(Self, UnboundedSender<ExecutionRequest>)> {
        let (tx, rx) = unbounded_channel();
        let (external_requests_tx, external_requests_rx) = unbounded_channel::<ExecutionRequest>();
        let (snapshot_client, snapshot_requests_rx) = SnapshotClient::channel();

        let state: Arc<RwLock<State>> = Default::default();

        let save_public_trades = config
            .db
            .clickhouse
            .as_ref()
            .map(|c| c.save_public_trade)
            .unwrap_or(false);
        let save_l2_book = config
            .db
            .clickhouse
            .as_ref()
            .map(|c| c.save_l2_book)
            .unwrap_or(false);

        let db_config = mem::take(&mut config.db);
        let db = Db::new(db_config).await?;

        // Hydrate dynamic market selection from DuckDB before we spawn the
        // public readers. Persisted selection takes precedence over whatever
        // the TOML declared so UI-driven edits survive restart.
        //
        // On first boot the DB has no rows for a given venue while the TOML
        // already lists markets. Without this reconciliation the UI reads
        // "0 enabled" from the DB while the reader is actively streaming the
        // TOML list — leading to the "markets appear subscribed even though
        // I didn't select them" footgun. Seed each venue missing from the DB
        // with its TOML defaults so the two views stay in sync.
        let persisted = match db.duckdb.list_all_markets().await {
            Ok(rows) => rows,
            Err(err) => {
                warn!(
                    ?err,
                    "failed to load persisted market selection — continuing with TOML defaults"
                );
                Vec::new()
            }
        };

        let venues_with_persisted: HashSet<Venue> =
            persisted.iter().map(|r| r.venue.clone()).collect();
        let reader_venues: Vec<Venue> = config.readers.keys().cloned().collect();
        for venue in reader_venues {
            if venues_with_persisted.contains(&venue) {
                continue;
            }
            let rows = config.reader_markets(&venue);
            if rows.is_empty() {
                continue;
            }
            info!(
                %venue,
                count = rows.len(),
                "seeding market selection with TOML defaults"
            );
            if let Err(err) = db.duckdb.set_markets(venue.clone(), rows).await {
                warn!(%venue, ?err, "failed to seed market selection with TOML defaults");
            }
        }

        if !persisted.is_empty() {
            info!(
                rows = persisted.len(),
                "applying persisted market selection"
            );
            config.apply_market_selection(&persisted);
        }

        // Restart-survival for runtime-added Polymarket markets. The config
        // loader's `discover_mapping` only pulled the top-N by volume; any
        // condition_id that was added at runtime via `extend_and_enable`
        // wouldn't be in there if it's outside that ranking. We:
        //   1. Read every persisted `market_metadata` row for each polymarket
        //      reader venue and pull the condition_id out of `extra_json`.
        //   2. Stash those ids on the reader's `pinned_condition_ids` so
        //      its own `refresh_token_index` knows to look them up too.
        //   3. Fetch them from Gamma now and merge the resulting outcomes
        //      into `config.mappings` so the Mapping built below already
        //      contains them — no second pass needed.
        // Failure here is non-fatal: a Gamma hiccup at startup shouldn't
        // prevent the engine from booting; the user will just see the
        // pinned markets disappear from the mapping until the next refresh
        // succeeds.
        for (venue, reader_cfg) in &mut config.readers {
            let ReaderExchangeConfig::Polymarket(poly_cfg) = reader_cfg else {
                continue;
            };
            let metadata_rows = match db.duckdb.list_market_metadata(venue.clone()).await {
                Ok(rows) => rows,
                Err(err) => {
                    warn!(%venue, ?err, "failed to read polymarket metadata for restart reconciliation");
                    continue;
                }
            };
            let pinned: Vec<String> = metadata_rows
                .iter()
                .filter_map(|row| {
                    let v = serde_json::from_str::<serde_json::Value>(&row.extra_json).ok()?;
                    v.get("condition_id")
                        .and_then(|x| x.as_str())
                        .map(str::to_string)
                })
                .collect();
            if pinned.is_empty() {
                continue;
            }
            poly_cfg.pinned_condition_ids = pinned.clone();

            // Fetch + merge supplemental mapping fragment so the Mapping
            // built right below already covers the pinned ids. The top-N
            // fragment is already in `config.mappings` from config-loader
            // discovery, so we use `fetch_by_condition_ids` (cheap, ~1
            // request per 100 ids) instead of re-running `discover_mapping`.
            let client = GammaClient::new(poly_cfg.gamma_base_url.clone());
            match client.fetch_by_condition_ids(&pinned).await {
                Ok(outcomes) if !outcomes.is_empty() => {
                    let (fragment, _meta) = prediction_markets::mapping_and_metadata_from_outcomes(
                        venue.clone(),
                        &outcomes,
                    );
                    config.mappings.merge(fragment);
                    info!(
                        %venue,
                        pinned_count = pinned.len(),
                        merged = outcomes.len(),
                        "reconciled polymarket pinned markets"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(%venue, ?err, "polymarket pinned-market fetch failed at startup");
                }
            }
        }

        let multicall_repo = db.duckdb.clone();
        let evm_logs_repo = db.duckdb.clone();

        // Overlay DB-persisted (UI-added) EVM reader chains on top of the TOML
        // defaults. A row keyed by the same venue overrides the TOML entry —
        // exactly the "same name as config ⇒ override" semantics, and how
        // UI-added chains survive a restart. Failure is non-fatal: a bad row
        // shouldn't stop the engine booting on its TOML chains.
        match db.duckdb.list_evm_readers().await {
            Ok(rows) => {
                for row in rows {
                    match serde_json::from_str::<EvmReaderConfig>(&row.config_json) {
                        Ok(cfg) => {
                            info!(venue = %row.venue, "overlaying persisted evm reader");
                            config.evm_readers.insert(row.venue.into(), cfg);
                        }
                        Err(err) => {
                            warn!(venue = %row.venue, ?err, "skipping unparseable persisted evm reader")
                        }
                    }
                }
            }
            Err(err) => warn!(
                ?err,
                "failed to load persisted evm readers — using TOML only"
            ),
        }
        // Re-merge curated default tokens so overlaid chains get them too
        // (idempotent: dedup is by token address).
        config.merge_default_tokens(&DefaultTokens::load());

        // The single shared signer that drives auto-EOA executors on every
        // chain. Resolve before `config.evm_executors` is moved below.
        let evm_shared_signer = config.shared_evm_signer();

        let evm_readers = Self::setup_evm_readers(
            multicall_repo,
            evm_logs_repo,
            db.analytic_repo(),
            tx.clone(),
            state.clone(),
            config.evm_readers,
        )
        .await;

        let mappings = Mapping::new(config.mappings);
        let (md_registry, md_receivers) = MarketDataRegistry::new();
        let (venue_cmd_tx, venue_cmd_rx) = unbounded_channel::<VenueCommand>();

        let mut engine = Self {
            state: state.clone(),
            strategies_handler: StrategiesHandler::new(state.clone(), db.duckdb.clone()).await?,
            transformers_handler: TransformersHandler::new(state.clone(), db.duckdb.clone())
                .await?,
            changes_tx: tx.clone(),
            changes_rx: rx,
            external_requests_rx,
            snapshot_client,
            snapshot_requests_rx,
            order_health_revisions_seen: HashMap::new(),
            reader_exchanges: Exchanges::new(tx.clone()),
            execution_exchanges: ExecutionExchanges::new(mappings.clone()),
            mappings,
            spot_trades_exposures: TradesExposure::new(db.duckdb.clone()),
            handles: Default::default(),
            public_reader_handles: Default::default(),
            evm_readers: EvmReaders::from_map(evm_readers),
            evm_executors: Default::default(),
            evm_shared_signer,
            save_public_trades,
            save_l2_book,
            db,
            top_book_streams: StreamMap::new(),
            register_rx: md_receivers.top_rx,
            l2_depth_streams: StreamMap::new(),
            l2_register_rx: md_receivers.l2_rx,
            md_registry,
            readers_config: Default::default(),
            mock_accounts: Default::default(),
            mock_reload_jobs: JoinSet::new(),
            mock_reload_busy: HashSet::new(),
            mock_retired_jobs: JoinSet::new(),
            mock_changes: StreamMap::new(),
            venue_cmd_tx,
            venue_cmd_rx,
            events_tx,
            hyperliquid_ws_hub: HyperliquidWsHub::new(),
        };

        engine.setup_evm_executors(config.evm_executors).await?;
        engine.register_generic_evm_multicalls().await;
        engine
            .setup_exchanges(config.exchanges, config.readers)
            .await?;
        let hub_handles = engine.hyperliquid_ws_hub.take_handles();
        engine.handles.extend(hub_handles);
        info!("all exchanges initialized");

        // Wait a bit to read state from exchanges
        // tokio::time::sleep(Duration::from_secs(5)).await;

        Ok((engine, external_requests_tx))
    }

    pub fn state(&self) -> Arc<RwLock<State>> {
        self.state.clone()
    }

    /// Agent consumers get replies, never a guard or handle to live state.
    pub fn snapshot_client(&self) -> SnapshotClient {
        self.snapshot_client.clone()
    }

    /// Shared handle to the trades/exposures store, so HTTP and MCP handlers
    /// can read historical trades, aggregated exposures, and manage
    /// initial-balance overrides without going through the engine crank loop.
    pub fn trades_repo(&self) -> Arc<dyn TradesRepository> {
        self.db.duckdb.clone()
    }

    pub async fn stop(&mut self) {
        self.mock_reload_jobs.shutdown().await;
        self.mock_reload_busy.clear();
        self.mock_retired_jobs.shutdown().await;
        self.execution_exchanges.flush().await;
        self.db.stop().await;
        self.reader_exchanges.stop();

        for handle in &self.handles {
            handle.abort();
        }
        for handles in self.public_reader_handles.values() {
            for handle in handles {
                handle.abort();
            }
        }
    }

    fn handle_set_balance(
        &self,
        state: &mut State,
        time: DateTime<Utc>,
        key: BalanceKey,
        balance: Decimal,
    ) -> Record {
        state.balances.insert(key.clone(), balance);

        Record::Balance(BalanceDb {
            account: key.account.to_string(),
            balance,
            received_at: time,
            symbol: key.symbol,
        })
    }

    /// Persist the latest L2 orderbook into state so strategies can read it
    /// via the `orderbook` binding. The registry guarantees each book is
    /// already trimmed to the configured max depth.
    ///
    /// Returns an `L2Book` record so the caller can ship the snapshot to
    /// `ClickHouse` when `save_l2_book` is on. Serializing here costs one JSON
    /// encode per snapshot; the caller decides whether to keep the record.
    fn handle_set_orderbook(
        &self,
        updated_keys: &mut HashSet<StateUpdateKey>,
        state: &mut State,
        time: DateTime<Utc>,
        mut venue_key: VenueBookKey,
        book: OrderBook,
    ) -> Result<Option<Record>> {
        let instrument = self
            .mappings
            .map_instrument(&venue_key.venue, &venue_key.instrument)?;
        venue_key.instrument = instrument.key();
        let venue = venue_key.venue.clone();
        let sequence = book.sequence;
        updated_keys.insert(StateUpdateKey::SetOrderbook(venue_key.clone()));

        // Only pay the JSON encode + String allocation when the snapshot is
        // actually going to be persisted. This runs on the per-update hot path
        // under the engine-wide `state.write()` lock, so doing it for nothing
        // (the default `save_l2_book = false`) stalls every reader/strategy.
        let record = if self.save_l2_book {
            Some(Record::L2Book(L2BookDb {
                received_at: time,
                venue,
                base: instrument.base,
                quote: instrument.quote,
                market_type: instrument.market_type.to_string(),
                sequence,
                book_json: serde_json::to_string(&book)?,
            }))
        } else {
            None
        };

        state.orderbooks.insert(venue_key, book);

        Ok(record)
    }

    fn handle_set_top_book(
        &self,
        updated_keys: &mut HashSet<StateUpdateKey>,
        state: &mut State,
        time: DateTime<Utc>,
        mut venue_key: VenueBookKey,
        book: TopBookUpdate,
        record_analytics: bool,
    ) -> Result<Option<Record>> {
        let instrument = self
            .mappings
            .map_instrument(&venue_key.venue, &venue_key.instrument)?;

        venue_key.instrument = instrument.key();
        let record = if record_analytics {
            Some(Record::TopBook(top_book_record(
                venue_key.venue.clone(),
                &instrument,
                &book,
                time,
            )))
        } else {
            None
        };
        updated_keys.insert(StateUpdateKey::SetTopBook(venue_key.clone()));
        state.book.insert(venue_key, book);

        Ok(record)
    }

    fn handle_set_open_order(
        mappings: &Mapping,
        execution_exchanges: &mut ExecutionExchanges,
        state: &mut State,
        mut book_key: BookKey,
        id: String,
        open_order: OpenOrder,
    ) -> Result<()> {
        let instrument =
            mappings.map_instrument(&book_key.account.venue, &book_key.instrument)?;

        if instrument.market_type != book_key.account.market_type {
            return Ok(());
        }

        book_key.instrument = instrument.key();

        if !open_order.is_snapshot {
            if let Err(err) = execution_exchanges.remove_open_order(&book_key, &open_order) {
                warn!(?err)
            }
        }

        let open_orders = state.open_orders.entry(book_key).or_default();
        open_orders.insert(id, open_order.info);

        Ok(())
    }

    fn handle_remove_open_order(
        &self,
        state: &mut State,
        mut book_key: BookKey,
        id: String,
    ) -> Result<()> {
        let instrument = self
            .mappings
            .map_instrument(&book_key.account.venue, &book_key.instrument)?;

        if instrument.market_type != book_key.account.market_type {
            return Ok(());
        }

        info!(?id, "handle remove open order {book_key}");

        book_key.instrument = instrument.key();

        if let Some(open_orders) = state.open_orders.get_mut(&book_key) {
            open_orders.remove(&id);
        }

        Ok(())
    }

    fn handle_update_open_order(
        &self,
        state: &mut State,
        mut book_key: BookKey,
        id: String,
        size: Decimal,
    ) -> Result<()> {
        let instrument = self
            .mappings
            .map_instrument(&book_key.account.venue, &book_key.instrument)?;

        if instrument.market_type != book_key.account.market_type {
            return Ok(());
        }

        book_key.instrument = instrument.key();
        info!(?id, ?size, "handle update open order {book_key}");

        let open_orders = state.open_orders.get_mut(&book_key).ok_or_else(|| {
            anyhow!(
                "missing book key in perp_open_orders: {:?}",
                book_key.instrument
            )
        })?;

        if let Some(mut order) = open_orders.remove(&id) {
            order.size = size;
            if order.size > Decimal::ZERO {
                open_orders.insert(id, order);
            }
        }

        Ok(())
    }

    fn handle_set_perp_positon(
        &self,
        state: &mut State,
        mut book_key: BookKey,
        position: PerpPosition,
    ) -> Result<Option<Record>> {
        let instrument = self
            .mappings
            .map_instrument(&book_key.account.venue, &book_key.instrument)?;
        book_key.instrument = instrument.key();
        info!(?position, "handle set perp position {book_key}");

        // FIXME: improve position mapping
        let record =
            perp_position_record(&book_key.account, instrument.key(), &position, Utc::now());

        // Flat positions must not linger in state — strategies treat an absent
        // entry as "no position" via the default sentinel returned by
        // `get_perp_position`. Storing a zero-sized struct would leak as a
        // ghost entry on `state.positions.iter()`, and `perp_position_record`
        // skips persisting it so we don't write a misleading side/size=0 row.
        if position.size.is_zero() {
            state.positions.remove(&book_key);
        } else {
            state.positions.insert(book_key, position);
        }

        Ok(record.map(Record::Position))
    }

    fn handle_set_trade_flow(
        &self,
        updated_keys: &mut HashSet<StateUpdateKey>,
        aggregated_trades: &mut HashMap<VenueBookKey, Vec<PublicTrade>>,
        mut key: VenueBookKey,
        trades: PublicTrades,
    ) -> Result<Vec<Record>> {
        let instrument = self.mappings.map_instrument(&key.venue, &key.instrument)?;

        key.instrument = instrument.key();
        updated_keys.insert(StateUpdateKey::SetTradeFlow(key.clone()));

        // Public trade streams are among the highest-rate inputs and this runs
        // under the engine-wide `state.write()` lock. Skip building the
        // persisted rows entirely when persistence is off — the aggregated
        // trade flow fed to transformers below is unaffected.
        let records = if self.save_public_trades {
            trades
                .data
                .iter()
                .filter_map(|trade| {
                    let Some(time) = millis_to_datetime(trade.time) else {
                        warn!(
                            time = trade.time,
                            venue = %key.venue,
                            "skipping public trade with out-of-range timestamp"
                        );
                        return None;
                    };
                    Some(Record::PublicTrade(PublicTradeDb {
                        received_at: Utc::now(),
                        venue: key.venue.clone(),
                        instrument: key.instrument.clone(),
                        price: trade.price,
                        size: trade.size,
                        side: trade.side.to_string(),
                        time,
                        trade_id: trade.trade_id.clone(),
                    }))
                })
                .collect()
        } else {
            Vec::new()
        };

        // Aggregate trades instead of overwriting
        aggregated_trades
            .entry(key)
            .or_default()
            .extend(trades.data);

        Ok(records)
    }

    fn handle_actions(&mut self, actions: Vec<Action>) -> Result<ActionResult> {
        let record_analytics = self.db.analytic_repo().is_some();
        let mut state = self.state.write();
        let mut records = Vec::new();
        let mut aggregated_trades: HashMap<VenueBookKey, Vec<PublicTrade>> = HashMap::new();

        let mut updated_keys: HashSet<StateUpdateKey> = <_>::default();

        let now = Utc::now();

        for action in actions {
            match action {
                Action::SetBalance(key, balance) => {
                    let record = self.handle_set_balance(&mut state, now, key, balance);
                    if record_analytics {
                        records.push(record);
                    }
                }
                Action::SetIndicator(key, indicator) => {
                    let changed = state
                        .indicators
                        .get(&key)
                        .map(|prev| prev != &indicator)
                        .unwrap_or(true);
                    if !changed {
                        continue;
                    }

                    state.indicators.insert(key.clone(), indicator);

                    updated_keys.insert(StateUpdateKey::SetIndicator(key.clone()));

                    if record_analytics {
                        records.push(Record::Indicator(IndicatorDb {
                            set_at: Utc::now(),
                            key,
                            value: indicator,
                        }));
                    }
                }
                Action::SetTopBook(book_key, book) => {
                    match self.handle_set_top_book(
                        &mut updated_keys,
                        &mut state,
                        now,
                        book_key,
                        book,
                        record_analytics,
                    ) {
                        Ok(Some(record)) => records.push(record),
                        Ok(None) => {}
                        Err(err) => error!("couldn't create top book record {err}"),
                    };
                }
                Action::SetOrderbook(book_key, book) => {
                    match self.handle_set_orderbook(
                        &mut updated_keys,
                        &mut state,
                        now,
                        book_key,
                        book,
                    ) {
                        Ok(Some(record)) => records.push(record),
                        Ok(None) => {}
                        Err(err) => warn!("couldn't apply orderbook update {err}"),
                    }
                }
                Action::SetOpenOrder(book_key, id, open_order) => {
                    if let Err(err) = Self::handle_set_open_order(
                        &self.mappings,
                        &mut self.execution_exchanges,
                        &mut state,
                        book_key,
                        id,
                        open_order,
                    ) {
                        warn!("couldn't send open order {err:?}");
                    };
                }
                Action::RemoveOpenOrder(book_key, id) => {
                    if let Err(err) = self.handle_remove_open_order(&mut state, book_key, id) {
                        warn!("couldn't remove open order {err:?}");
                    };
                }
                Action::UpdateOpenOrder(book_key, id, size) => {
                    if let Err(err) = self.handle_update_open_order(&mut state, book_key, id, size)
                    {
                        warn!("couldn't update open order {err:?}");
                    };
                }
                Action::SetPerpPosition(book_key, position) => {
                    match self.handle_set_perp_positon(&mut state, book_key, position) {
                        Ok(Some(record)) => records.push(record),
                        Ok(None) => {}
                        Err(err) => warn!("couldn't set perp position {err:?}"),
                    };
                }
                Action::SetTradeFlow(key, trades) => {
                    match self.handle_set_trade_flow(
                        &mut updated_keys,
                        &mut aggregated_trades,
                        key,
                        trades,
                    ) {
                        // `new_records` is already empty unless `save_public_trades`
                        // is on (gated inside `handle_set_trade_flow`).
                        Ok(new_records) => records.extend(new_records),
                        Err(err) => warn!("couldn't set trade flow {err:?}"),
                    }
                }
                Action::RecordTrades(trades) => {
                    let trades_values = trades.iter().map(|(_, trade)| trade);

                    let (exposures, trades) =
                        self.spot_trades_exposures.apply_trades(trades_values);

                    for (key, exposure) in exposures {
                        records.push(Record::Exposure(ExposureDb {
                            set_at: Utc::now(),
                            account: key.account.to_string(),
                            symbol: key.symbol.clone(),
                            balance: exposure,
                        }));
                        info!(?exposure, "new exposure {key}");
                        let old_exposure = state
                            .spot_exposures
                            .insert(key.clone(), exposure)
                            .unwrap_or_default();
                        info!(?old_exposure, "old exposure {key}");
                    }

                    records.extend(trades.into_iter().map(Record::Trade));
                }
                Action::HandleExecutionResult(results) => {
                    let ExecutionResult::Orderbook(results) = results;
                    match results.data {
                        OrderbookResults::BulkPost(post_results) => {
                            self.execution_exchanges.release_post_results(&post_results);
                            for post in post_results {
                                match &post.status {
                                    BulkPostStatus::Error(err) => {
                                        error!(?post, ?err, "couldn't post");
                                    }
                                    _ => info!("success post {post:?}"),
                                }
                            }
                        }
                        OrderbookResults::BulkCancel(cancel_results) => {
                            for cancel in cancel_results {
                                match &cancel.status {
                                    BulkCancelStatus::Gone => {
                                        info!(
                                            ?cancel,
                                            "order gone from exchange, removing from local state"
                                        );
                                        remove_open_order_by_reference(
                                            &mut state.open_orders,
                                            &cancel.order_id,
                                        );
                                    }
                                    BulkCancelStatus::Error(err) => {
                                        error!(?cancel, ?err, "couldn't cancel");
                                    }
                                    BulkCancelStatus::Success => info!(?cancel, "success cancel"),
                                }
                            }
                        }
                        OrderbookResults::BulkModify(modify_results) => {
                            for modify in modify_results {
                                match &modify.status {
                                    BulkPostStatus::Error(err) => {
                                        error!(?modify, ?err, "couldn't modify");
                                    }
                                    _ => info!(?modify, "success modify"),
                                }
                            }
                        }
                    }
                }
                Action::SetMarketSpec(key, spec) => {
                    state.market_specs.insert(key, spec);
                }
                Action::SetStorage(key, value) => {
                    state.storage.insert(key.clone(), value.clone());

                    records.push(Record::Storage(StorageDb {
                        set_at: Utc::now(),
                        key,
                        value,
                    }));
                }
                Action::EndExecution(lock, chain_id, block_number) => {
                    info!(?lock, chain_id, block_number, "execution ended");
                    if let Some(count) = state.pending_transactions.get_mut(&lock) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            state.pending_transactions.remove(&lock);
                        }
                    }
                }
            }
        }

        Ok((records, updated_keys, aggregated_trades))
    }

    /// Dispatch requests, rejecting queued orders across health transitions.
    /// EVM submissions get
    /// their own tokio task and feed `EndExecution` back through `changes_tx`
    /// on failure / through the receipt poller on success. Orderbook dispatches
    /// stay inline: WS-backed venues return after queueing, but MOCK awaits
    /// the complete HTTP result. Active-call counts are NOT WS settlement.
    ///
    /// Returns an empty `Vec<Record>` to preserve the call shape — per-tx
    /// records are now persisted from inside the spawned tasks.
    pub async fn handle_requests<I>(&mut self, requests: I) -> Vec<Record>
    where
        I: Iterator<Item = ExecutionRequest>,
    {
        let records = Vec::new();
        let mut requests: Vec<_> = requests.collect();
        let mut revisions_changed = false;
        {
            let state = self.state.read();
            let has_change = state.order_health_revisions.len()
                != self.order_health_revisions_seen.len()
                || state.order_health_revisions.iter().any(|(account, revision)| {
                    self.order_health_revisions_seen.get(account) != Some(revision)
                });
            if has_change {
                revisions_changed = true;
                let changed: HashSet<_> = state
                    .order_health_revisions
                    .iter()
                    .filter(|(account, revision)| {
                        self.order_health_revisions_seen.get(*account) != Some(*revision)
                    })
                    .map(|(account, _)| account.clone())
                    .collect();
                for _ in 0..self.external_requests_rx.len() {
                    if let Ok(request) = self.external_requests_rx.try_recv() {
                        requests.push(request);
                    }
                }
                requests.retain(|request| {
                    let discard = order_admission_account(request)
                        .is_some_and(|account| changed.contains(account));
                    if discard {
                        warn!(?request, "discarding queued order across health transition");
                    }
                    !discard
                });
                self.order_health_revisions_seen = state.order_health_revisions.clone();
            }
        }
        let _ = revisions_changed;

        for request in requests {
            match request {
                ExecutionRequest::EvmTx((lock, account, tx)) => {
                    let Some(executor) = self.evm_executors.get(&account).cloned() else {
                        error!(?lock, ?account, "no evm executor for account");
                        continue;
                    };

                    *self
                        .state
                        .write()
                        .pending_transactions
                        .entry(lock.clone())
                        .or_insert(0) += 1;

                    let chain_id = executor.chain_id();
                    let changes_tx = self.changes_tx.clone();
                    let analytic_repo = self.db.analytic_repo();
                    let tx_bytes = tx.0.clone();
                    let task_lock = lock.clone();

                    tokio::spawn(async move {
                        let mut pending_guard = PendingTxGuard {
                            changes_tx: changes_tx.clone(),
                            lock: task_lock.clone(),
                            chain_id,
                            armed: true,
                        };
                        let result = executor.execute(task_lock.clone(), tx_bytes).await;
                        let failed = match &result {
                            Ok(Some(Record::EvmTx(db))) => {
                                db.error.is_some() || db.tx_hash.is_empty()
                            }
                            Err(_) => true,
                            _ => false,
                        };
                        if failed {
                            warn!(
                                lock = ?task_lock,
                                "evm tx never reached the chain; emitting EndExecution to clear pending"
                            );
                            send_changes(
                                &changes_tx,
                                vec![Action::EndExecution(task_lock.clone(), chain_id, 0)],
                            );
                        }

                        pending_guard.defuse();

                        if let (Some(repo), Ok(Some(record))) = (analytic_repo, result) {
                            if let Err(err) = repo.batch_insert(vec![record]).await {
                                error!(?err, lock = ?task_lock, "couldn't persist evm tx record");
                            }
                        }
                    });
                }
                ExecutionRequest::Orderbook(actions) => {
                    let req = ExecutionRequest::Orderbook(actions);
                    let revision = order_admission_account(&req)
                        .and_then(|account| self.order_health_revisions_seen.get(account))
                        .copied()
                        .unwrap_or(0);
                    let pending_guard = match PendingOrderGuard::begin(&self.state, &req, revision)
                    {
                        Ok(guard) => guard,
                        Err(err) => {
                            warn!(request = ?req, ?err, "rejecting order dispatch");
                            continue;
                        }
                    };
                    let ExecutionRequest::Orderbook(actions) = req else {
                        unreachable!()
                    };
                    if let Err(err) = self.execution_exchanges.dispatch_order_action(
                        actions,
                        pending_guard.map(|g| Box::new(g) as Box<dyn std::any::Any + Send>),
                    ) {
                        error!(?err, "error dispatching order action");
                    }
                }
                ExecutionRequest::SetIndicator(key, value) => {
                    self.state.write().indicators.insert(key, value);
                }
                ExecutionRequest::Nothing => {}
            }
        }

        records
    }

    pub async fn handle_changes(
        &mut self,
        size: usize,
        actions: &mut Vec<Vec<Action>>,
    ) -> Result<()> {
        let record_analytics = self.db.analytic_repo().is_some();
        let instant = Instant::now();
        let actions: Vec<Action> = actions.drain(..size).flatten().collect();

        let (mut records, mut updated_keys, aggregated_trades) = self.handle_actions(actions)?;
        record_latency(LatencyId::HandleChanges, instant);

        let mut all_requests = vec![];

        let instant = Instant::now();
        let mut transformer_actions = Vec::new();
        let transformer_results = self
            .transformers_handler
            .execute_transformers(&updated_keys, instant, aggregated_trades)
            .await;

        let mut transformer_telemetry = Vec::new();
        for mut result in transformer_results {
            let req_count = result.execution_result.requests.len();
            let requests = std::mem::take(&mut result.execution_result.requests);
            for request in requests {
                match request {
                    ExecutionRequest::SetIndicator(key, value) => {
                        transformer_actions.push(Action::SetIndicator(key, value));
                    }
                    other => all_requests.push(other),
                }
            }
            transformer_telemetry.push((result, req_count));
        }

        if !transformer_actions.is_empty() {
            let (new_records, new_keys, _) = self.handle_actions(transformer_actions)?;
            records.extend(new_records);
            updated_keys.extend(new_keys);
        }
        record_latency(LatencyId::TransformersExecution, instant);

        let instant = Instant::now();
        let strategy_results = self
            .strategies_handler
            .execute_strategies(updated_keys, instant)
            .await;

        let mut strategy_telemetry = Vec::new();
        for mut result in strategy_results {
            let req_count = result.execution_result.requests.len();
            if record_analytics && (req_count > 0 || !result.execution_result.logs.is_empty()) {
                if let Ok(strategy_db) = StrategyLogsDb::try_from(&result) {
                    records.push(Record::StrategyLog(strategy_db));
                }
            }
            all_requests.extend(std::mem::take(&mut result.execution_result.requests));
            strategy_telemetry.push((result, req_count));
        }
        record_latency(LatencyId::StrategiesExecution, instant);

        let instant = Instant::now();
        let request_records = self.handle_requests(all_requests.into_iter()).await;
        records.extend(request_records);
        record_latency(LatencyId::HandleRequests, instant);

        for (result, request_count) in transformer_telemetry {
            if record_analytics && !result.execution_result.logs.is_empty() {
                if let Ok(transformer_db) = TransformerLogsDb::try_from(&result) {
                    records.push(Record::TransformerLog(transformer_db));
                }
            }
            let _ = self.events_tx.send(LiveEvent::Transformer {
                emitted_at: result.emitted_at,
                id: result.transformer_id,
                logs: result.execution_result.logs,
                request_count,
            });
        }

        for (result, request_count) in strategy_telemetry {
            let _ = self.events_tx.send(LiveEvent::Strategy {
                emitted_at: result.emitted_at,
                id: result.strategy_id,
                logs: result.execution_result.logs,
                request_count,
            });
        }

        if let Some(repo) = self.db.analytic_repo() {
            if !records.is_empty() {
                tokio::spawn(async move {
                    if let Err(err) = repo.batch_insert(records).await {
                        error!(?err, "couldn't batch insert record");
                    }
                });
            }
        }

        Ok(())
    }

    pub async fn crank(&mut self, mut shutdown: oneshot::Receiver<()>) -> Result<()> {
        let mut actions = Vec::with_capacity(Self::BUFFER_SIZE);

        loop {
            let outer_instant = Instant::now();
            tokio::select! {
                _ = &mut shutdown => {
                    break;
                }
                Some(request) = self.snapshot_requests_rx.recv() => {
                    request.respond(self.state.try_read().as_deref());
                }
                Some((key, rx)) = self.register_rx.recv() => {
                    self.top_book_streams.insert(key, WatchStream::new(rx));
                }
                Some((key, rx)) = self.l2_register_rx.recv() => {
                    self.l2_depth_streams.insert(key, WatchStream::new(rx));
                }
                Some(completion) = self.mock_reload_jobs.join_next() => {
                    match completion {
                        Ok(completion) => self.finish_mock_reload(completion),
                        Err(err) => error!(?err, "mock reload worker failed"),
                    }
                }
                Some(_) = self.mock_retired_jobs.join_next() => {}
                Some((_venue, batch)) = self.mock_changes.next() => {
                    actions.push(batch);
                    while actions.len() < Self::BUFFER_SIZE {
                        match self.mock_changes.next().now_or_never() {
                            Some(Some((_venue, batch))) => actions.push(batch),
                            _ => break,
                        }
                    }
                    if let Err(err) = self.handle_changes(actions.len(), &mut actions).await {
                        error!(?err, "couldn't handle mock changes");
                    }
                    actions.clear();
                }
                Some((key, update)) = self.l2_depth_streams.next() => {
                    let action = Action::SetOrderbook(key, update);
                    actions.push(vec![action]);

                    loop {
                        if actions.len() >= Self::BUFFER_SIZE {
                            break;
                        }
                        match self.l2_depth_streams.next().now_or_never() {
                            Some(Some((key, update))) => {
                                actions.push(vec![Action::SetOrderbook(key, update)]);
                            }
                            _ => break,
                        }
                    }
                    while actions.len() < Self::BUFFER_SIZE {
                        match self.top_book_streams.next().now_or_never() {
                            Some(Some((key, update))) => {
                                actions.push(vec![Action::SetTopBook(key, update)]);
                            }
                            _ => break,
                        }
                    }

                    if let Err(err) = self.handle_changes(actions.len(), &mut actions).await {
                        error!(?err, "couldn't handle changes from l2 depth stream");
                    }
                    actions.clear();
                }
                Some((key, update)) = self.top_book_streams.next() => {
                    let action = Action::SetTopBook(key, update);
                    actions.push(vec![action]);

                    loop {
                        if actions.len() >= Self::BUFFER_SIZE {
                            break;
                        }

                        match self.top_book_streams.next().now_or_never() {
                            Some(Some((key, update))) => {
                                let action = Action::SetTopBook(key, update);
                                actions.push(vec![action]);
                            }
                            _ => break,
                        }
                    }
                    while actions.len() < Self::BUFFER_SIZE {
                        match self.l2_depth_streams.next().now_or_never() {
                            Some(Some((key, update))) => {
                                actions.push(vec![Action::SetOrderbook(key, update)]);
                            }
                            _ => break,
                        }
                    }

                    if let Err(err) = self.handle_changes(actions.len(), &mut actions).await {
                        error!(?err, "couldn't handle changes from top book stream");
                    }
                    actions.clear();
                }
                size = self.changes_rx.recv_many(&mut actions, Self::BUFFER_SIZE) => {
                    if size == 0 {
                        break;
                    }
                    let instant = Instant::now();

                    if let Err(err) = self.handle_changes(size, &mut actions).await {
                        error!(?err, "couldn't handle changes");
                    }


                    actions.clear();
                    record_latency(LatencyId::CrankLoop, instant);
                }
                Some(cmd) = self.venue_cmd_rx.recv() => {
                    match cmd {
                        VenueCommand::SetEnabledMarkets { venue, markets, resp } => {
                            if let Some(ReaderExchangeConfig::Mock(config)) = self.readers_config.get(&venue).cloned() {
                                self.start_mock_reload(venue, config, markets, resp);
                            } else {
                                let result = self.set_enabled_markets(venue, markets).await;
                                if let Err(err) = resp.send(result) {
                                    warn!(?err, "venue command response channel closed");
                                }
                            }
                        }
                        VenueCommand::RefreshMarketMetadata { venue, resp } => {
                            // Run the fetch + upsert off the crank so an explicit
                            // refresh doesn't stall trading for the HTTP/DB round
                            // trip; the reply still goes back on `resp` from the
                            // spawned task.
                            match self.reader_exchanges.public_reader(&venue) {
                                Some(reader) => {
                                    let duckdb = self.db.duckdb.clone();
                                    tokio::spawn(async move {
                                        let result = async {
                                            let rows = reader.fetch_market_metadata().await?;
                                            let count = rows.len();
                                            if !rows.is_empty() {
                                                duckdb.upsert_market_metadata(rows).await?;
                                            }
                                            Ok::<usize, anyhow::Error>(count)
                                        }
                                        .await;
                                        if resp.send(result).is_err() {
                                            warn!("venue command response channel closed");
                                        }
                                    });
                                }
                                None => {
                                    let _ = resp
                                        .send(Err(anyhow!("no public reader for venue {venue}")));
                                }
                            }
                        }
                        VenueCommand::ExtendAndEnable {
                            venue,
                            mapping_fragment,
                            metadata,
                            markets_to_enable,
                            resp,
                        } => {
                            let result = self
                                .extend_mapping_and_enable(
                                    venue,
                                    mapping_fragment,
                                    metadata,
                                    markets_to_enable,
                                )
                                .await;
                            if let Err(err) = resp.send(result) {
                                warn!(?err, "venue command response channel closed");
                            }
                        }
                        VenueCommand::AddOrUpdateEvmReader {
                            venue,
                            config,
                            resp,
                        } => {
                            let result = self.add_or_update_evm_reader(venue, config).await;
                            if let Err(err) = resp.send(result) {
                                warn!(?err, "venue command response channel closed");
                            }
                        }
                        VenueCommand::RemoveEvmReader { venue, resp } => {
                            let result = self.remove_evm_reader(venue).await;
                            if let Err(err) = resp.send(result) {
                                warn!(?err, "venue command response channel closed");
                            }
                        }
                    }
                }
                Some(request) = self.external_requests_rx.recv() => {
                    let instant = Instant::now();
                    let records = self.handle_requests(iter::once(request)).await;
                    if let Some(repo) = self.db.analytic_repo() {
                        if let Err(err) = repo.batch_insert(records).await {
                            error!(?err, "couldn't batch insert record");
                        }
                    }
                    record_latency(LatencyId::HandleRequests, instant);
                }
                _ = time::sleep(Duration::from_millis(10)) => {
                    // We want to trigger the timers
                    if let Err(err) = self.handle_changes(0, &mut actions).await {
                        error!(?err, "couldn't handle changes");
                    }
                }
            }
            record_latency(LatencyId::OuterCrankLoop, outer_instant);
        }

        while let Ok(batch) = self.changes_rx.try_recv() {
            actions.push(batch);
            if actions.len() >= Self::BUFFER_SIZE {
                let _ = self.handle_actions(actions.drain(..).flatten().collect());
            }
        }
        if !actions.is_empty() {
            let _ = self.handle_actions(actions.drain(..).flatten().collect());
        }

        self.stop().await;
        Ok(())
    }
}

#[cfg(test)]
mod mock_reload_tests;

#[cfg(test)]
mod helper_tests {
    use super::*;
    use rengine_types::{Level, Side, TimeInForce};
    use rust_decimal_macros::dec;

    fn acc() -> Account {
        Account {
            venue: "hl".into(),
            market_type: MarketType::Perp,
            account_id: "a".into(),
        }
    }

    fn paused_health() -> rengine_types::ServiceHealth {
        rengine_types::ServiceHealth {
            status: rengine_types::ReportedStatus::Paused,
            message: "cleanup".into(),
            observed_at_ms: 0,
            valid_until_ms: u64::MAX,
            account: Some(acc()),
            trading_enabled: false,
        }
    }

    #[tokio::test]
    async fn held_agent_snapshot_is_scoped_and_cannot_pin_crank_updates() {
        let (mut engine, _requests) = Engine::new_test().await.unwrap();
        let account = acc();
        let instruments = vec![Instrument::from("btc/usdc-perp")];
        {
            let mut state = engine.state.write();
            state.balances.insert(
                BalanceKey {
                    account: account.clone(),
                    symbol: "usdc".into(),
                },
                dec!(123),
            );
            state
                .balances
                .insert("hl|perp|other|usdc".parse().unwrap(), dec!(999));
            for instrument in ["btc/usdc-perp", "eth/usdc-perp"] {
                state.orderbooks.insert(
                    VenueBookKey {
                        venue: account.venue.clone(),
                        instrument: instrument.into(),
                    },
                    OrderBook {
                        bids: vec![
                            Level {
                                price: dec!(99),
                                size: dec!(1),
                            },
                            Level {
                                price: dec!(98),
                                size: dec!(2),
                            },
                        ],
                        asks: vec![
                            Level {
                                price: dec!(101),
                                size: dec!(3),
                            },
                            Level {
                                price: dec!(102),
                                size: dec!(4),
                            },
                        ],
                        ..OrderBook::default()
                    },
                );
            }
            state.indicators.insert("progress".into(), dec!(1));
            state.indicators.insert("unwatched".into(), dec!(77));
            state.storage.insert("private-storage".into(), vec![7]);
        }
        let snapshots = engine.snapshot_client();
        let changes = engine.changes_tx.clone();
        let (stop, stopped) = oneshot::channel();
        let consumer = async move {
            let mut held = snapshots.read(&account, &instruments).await.unwrap();
            assert_eq!(held.balances.len(), 1);
            assert_eq!(held.balances.values().next(), Some(&dec!(123)));
            assert_eq!(held.orderbooks.len(), 1);
            assert_eq!(
                held.orderbooks.keys().next().unwrap().instrument,
                instruments[0]
            );
            assert_eq!(held.orderbooks.values().next().unwrap().asks.len(), 1);
            let wake = snapshots
                .read_wake(&account, &instruments, vec!["progress".into()])
                .await
                .unwrap();
            assert!(wake.balances.is_empty());
            assert!(wake.market_specs.is_empty());
            assert_eq!(wake.indicators.len(), 1);
            assert_eq!(wake.indicators.get("progress"), Some(&dec!(1)));
            assert_eq!(wake.orderbooks.values().next().unwrap().bids.len(), 1);
            let order = snapshots
                .read_order(&account, &instruments[0], vec!["progress".into()])
                .await
                .unwrap();
            assert_eq!(order.balances.len(), 1);
            assert_eq!(order.indicators.len(), 1);
            assert_eq!(order.orderbooks.len(), 1);
            let depth = order.orderbooks.values().next().unwrap();
            assert_eq!(depth.asks.len(), 2);
            assert_eq!(depth.asks[1].price, dec!(102));
            send_changes(
                &changes,
                vec![Action::SetIndicator("progress".into(), dec!(2))],
            );
            time::timeout(Duration::from_secs(1), async {
                loop {
                    let current = snapshots.read(&account, &instruments).await.unwrap();
                    if current.indicators.get("progress") == Some(&dec!(2)) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("holding an agent snapshot must not stall crank updates");
            assert_eq!(held.indicators.get("progress"), Some(&dec!(1)));
            held.indicators.insert("progress".into(), dec!(99));
            assert_eq!(
                snapshots
                    .read(&account, &instruments)
                    .await
                    .unwrap()
                    .indicators
                    .get("progress"),
                Some(&dec!(2))
            );
            stop.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(engine.crank(stopped), consumer);
        result.unwrap();
    }

    #[tokio::test]
    async fn health_gate_quiescence_and_cancel_bypass() {
        use rengine_types::ExecutionType;
        let state = Arc::new(RwLock::new(State::default()));
        let post = ExecutionRequest::Orderbook(OrderActions::BulkPost((
            acc(),
            vec![],
            ExecutionType::Unmanaged,
        )));
        let modify = ExecutionRequest::Orderbook(OrderActions::BulkModify((
            acc(),
            vec![],
            ExecutionType::Unmanaged,
        )));
        let cancel = ExecutionRequest::Orderbook(OrderActions::BulkCancel((
            acc(),
            vec![],
            ExecutionType::Unmanaged,
        )));
        let (finish_tx, finish_rx) = oneshot::channel::<()>();
        let mut active = Box::pin(async {
            let _guard = PendingOrderGuard::begin(&state, &post, 0).unwrap();
            finish_rx.await.unwrap();
        });
        assert!(futures::poll!(&mut active).is_pending());
        assert_eq!(state.read().inflight_order_requests[&acc()], 1);
        state
            .write()
            .service_health
            .insert("supervisor".into(), paused_health());
        assert!(PendingOrderGuard::begin(&state, &post, 0).is_err());
        assert!(PendingOrderGuard::begin(&state, &modify, 0).is_err());
        assert!(PendingOrderGuard::begin(&state, &cancel, 0)
            .unwrap()
            .is_none());
        assert_eq!(state.read().inflight_order_requests[&acc()], 1);
        finish_tx.send(()).unwrap();
        active.await;
        assert!(state.read().inflight_order_requests.is_empty());
        assert!(PendingOrderGuard::begin(&state, &post, 0).is_err());
    }

    #[tokio::test]
    async fn health_inflight_guard_clears_on_future_drop() {
        let state = Arc::new(RwLock::new(State::default()));
        let request = ExecutionRequest::Orderbook(OrderActions::BulkPost((
            acc(),
            vec![],
            rengine_types::ExecutionType::Managed,
        )));
        let mut active = Box::pin(async {
            let _guard = PendingOrderGuard::begin(&state, &request, 0).unwrap();
            std::future::pending::<()>().await;
        });
        assert!(futures::poll!(&mut active).is_pending());
        let second = PendingOrderGuard::begin(&state, &request, 0).unwrap();
        assert_eq!(state.read().inflight_order_requests[&acc()], 2);
        drop(active);
        assert_eq!(state.read().inflight_order_requests[&acc()], 1);
        drop(second);
        assert!(state.read().inflight_order_requests.is_empty());
    }

    #[tokio::test]
    async fn health_engine_blocks_posts_and_modifies_but_dispatches_cancels() {
        use rengine_interfaces::test_utils::MockExchange;
        use rengine_types::ExecutionType;
        let (mut engine, tx) = Engine::new_test().await.unwrap();
        let instrument: Instrument = "eth/usdc-perp".into();
        let details = InstrumentDetails {
            base: "eth".into(),
            quote: "usdc".into(),
            market_type: MarketType::Perp,
        };
        engine.execution_exchanges =
            ExecutionExchanges::new(Mapping::new(MappingInner::from_venue_parts(
                acc().venue,
                HashMap::from([(instrument.clone(), details)]),
                HashMap::new(),
            )));
        let mock = Arc::new(MockExchange::new(
            Mapping::default(),
            Duration::from_secs(1),
        ));
        engine.execution_exchanges.register(acc(), mock.clone());
        let info = OrderInfo {
            side: Side::Bid,
            price: dec!(100),
            size: dec!(1),
            tif: TimeInForce::GoodUntilCancelled,
            client_order_id: None,
            order_type: Default::default(),
        };
        let reference = OrderReference::ExternalOrderId("1".into());
        let post = ExecutionRequest::Orderbook(OrderActions::BulkPost((
            acc(),
            vec![(instrument.clone(), info.clone())],
            ExecutionType::Unmanaged,
        )));
        engine.handle_requests(iter::once(post.clone())).await;
        engine.execution_exchanges.flush().await;
        assert_eq!(mock.posted_orders.lock().unwrap().len(), 1);
        engine
            .state
            .write()
            .set_service_health("supervisor".into(), paused_health(), 0);
        let requests = vec![
            post.clone(),
            ExecutionRequest::Orderbook(OrderActions::BulkModify((
                acc(),
                vec![(instrument.clone(), reference.clone(), info)],
                ExecutionType::Unmanaged,
            ))),
            ExecutionRequest::Orderbook(OrderActions::BulkCancel((
                acc(),
                vec![(instrument.clone(), reference.clone())],
                ExecutionType::Unmanaged,
            ))),
        ];
        engine.handle_requests(requests.into_iter()).await;
        engine.execution_exchanges.flush().await;
        assert!(engine.state.read().inflight_order_requests.is_empty());
        assert_eq!(mock.posted_orders.lock().unwrap().len(), 1);
        assert!(mock.modified_orders.lock().unwrap().is_empty());
        assert_eq!(mock.cancelled_orders.lock().unwrap().len(), 1);
        // Old queued orders MUST NOT revive if pause and resume both happen
        // before the crank next receives from the channel.
        tx.send(post.clone()).unwrap();
        tx.send(ExecutionRequest::Orderbook(OrderActions::BulkCancel((
            acc(),
            vec![(instrument, reference)],
            ExecutionType::Unmanaged,
        ))))
        .unwrap();
        let mut healthy = paused_health();
        healthy.status = rengine_types::ReportedStatus::Healthy;
        healthy.trading_enabled = true;
        engine
            .state
            .write()
            .set_service_health("supervisor".into(), healthy, 0);
        assert!(PendingOrderGuard::begin(&engine.state, &post, 0).is_err());
        engine.handle_requests(iter::empty()).await;
        engine.execution_exchanges.flush().await;
        assert!(engine.external_requests_rx.is_empty());
        assert_eq!(mock.posted_orders.lock().unwrap().len(), 1);
        assert_eq!(mock.cancelled_orders.lock().unwrap().len(), 2);
        engine.handle_requests(iter::once(post)).await;
        engine.execution_exchanges.flush().await;
        assert_eq!(mock.posted_orders.lock().unwrap().len(), 2);
        let other: Account = "MOCK|perp|unregistered".parse().unwrap();
        engine
            .handle_requests(iter::once(ExecutionRequest::Orderbook(
                OrderActions::BulkPost((other, vec![], ExecutionType::Unmanaged)),
            )))
            .await;
        engine.execution_exchanges.flush().await;
        assert!(engine.state.read().inflight_order_requests.is_empty());
    }

    fn pos(size: Decimal) -> PerpPosition {
        PerpPosition {
            size,
            entry_price: dec!(0),
            mark_price: dec!(0),
            leverage: dec!(0),
            liquidation_price: dec!(0),
            unrealized_pnl: dec!(0),
        }
    }

    /// Regression: bid/ask legs must not be crossed when building the
    /// persisted top-of-book record (`bid_size` once read `top_ask.size`).
    #[test]
    fn top_book_record_keeps_bid_and_ask_legs_separate() {
        let details = InstrumentDetails {
            base: "eth".into(),
            quote: "usdc".into(),
            market_type: MarketType::Spot,
        };
        let book = TopBookUpdate {
            top_ask: Level {
                price: dec!(101),
                size: dec!(7),
            },
            top_bid: Level {
                price: dec!(99),
                size: dec!(3),
            },
        };
        let time = Utc.timestamp_opt(1_700_000_000, 0).unwrap();

        let rec = top_book_record("binance".into(), &details, &book, time);

        assert_eq!(rec.bid_price, dec!(99));
        assert_eq!(rec.bid_size, dec!(3), "bid_size must come from top_bid");
        assert_eq!(rec.ask_price, dec!(101));
        assert_eq!(rec.ask_size, dec!(7));
        assert_eq!(rec.base.as_str(), "eth");
        assert_eq!(rec.quote.as_str(), "usdc");
        assert_eq!(rec.market_type, "spot");
    }

    #[test]
    fn flat_perp_position_is_not_persisted() {
        let sym: Instrument = "eth/usdc-perp".into();
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();

        assert!(
            perp_position_record(&acc(), sym.clone(), &pos(dec!(0)), now).is_none(),
            "flat position must not produce a record"
        );

        let long = perp_position_record(&acc(), sym.clone(), &pos(dec!(5)), now).unwrap();
        assert_eq!(long.side, "long");
        assert_eq!(long.size, dec!(5));

        let short = perp_position_record(&acc(), sym, &pos(dec!(-5)), now).unwrap();
        assert_eq!(short.side, "short");
        assert_eq!(short.size, dec!(-5));
    }

    #[test]
    fn millis_to_datetime_handles_out_of_range_without_panicking() {
        assert!(millis_to_datetime(0).is_some());
        let dt = millis_to_datetime(1_700_000_000_000).unwrap();
        assert_eq!(dt.timestamp_millis(), 1_700_000_000_000);

        // Overflows i64.
        assert!(millis_to_datetime(u64::MAX).is_none());
        // Fits i64 but is far outside chrono's representable range.
        assert!(millis_to_datetime(9_000_000_000_000_000_000).is_none());
    }

    #[test]
    fn remove_open_order_by_reference_matches_external_and_client_ids() {
        let book_key = BookKey {
            account: acc(),
            instrument: "eth/usdc-perp".into(),
        };
        let info = OrderInfo {
            side: Side::Bid,
            price: dec!(100),
            size: dec!(1),
            tif: TimeInForce::PostOnly,
            order_type: Default::default(),
            client_order_id: Some("mycloid".into()),
        };

        let mut open_orders: HashMap<BookKey, HashMap<String, OrderInfo>> = HashMap::new();
        open_orders
            .entry(book_key.clone())
            .or_default()
            .insert("ext-123".to_string(), info.clone());

        // Remove by external order id (the map's key).
        assert!(remove_open_order_by_reference(
            &mut open_orders,
            &OrderReference::ExternalOrderId("ext-123".into()),
        ));
        assert!(open_orders.get(&book_key).unwrap().is_empty());

        // The open-order map is keyed by external id, but a cancel can
        // reference the order by client-order-id — it must still be found.
        open_orders
            .get_mut(&book_key)
            .unwrap()
            .insert("ext-123".to_string(), info);
        assert!(remove_open_order_by_reference(
            &mut open_orders,
            &OrderReference::ClientOrderId("mycloid".into()),
        ));
        assert!(open_orders.get(&book_key).unwrap().is_empty());

        // Unknown reference removes nothing.
        assert!(!remove_open_order_by_reference(
            &mut open_orders,
            &OrderReference::ExternalOrderId("nope".into()),
        ));
    }
}
