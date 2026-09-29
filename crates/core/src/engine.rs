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
use polymarket::gamma::GammaClient;
use relay::{
    chain::{
        evm::{EvmRelayReader, RelayBalanceMulticall},
        solana::SolanaRelayReader,
        RelayChainReader, TrackedSet,
    },
    load_registry,
    persistence::persist_batches,
    restore_from_repository, OrderSource, RelayTracker, RelayTrackerDeps, ResolvedRelayConfig,
};
use rengine_config::{
    Config, DefaultTokens, EvmExecutionConfig, EvmReaderConfig, ExchangeConfig,
    ReaderExchangeConfig, ReaderKind, RelayConfig,
};
use rengine_db::{self, Db};
use rengine_interfaces::db::{
    AnalyticRepository, EvmLogsRepository, EvmReaderRepository, MarketMetadataRepository,
    MarketSelectionRepository, MultiCallRepository, RelayRepository, TradesRepository,
};
use rengine_metrics::latencies::{record_latency, LatencyId};
use rengine_non_wasm_types::{send_changes, ChangesRx, ChangesTx, MarketDataRegistry};
use rengine_types::{
    db::{
        BalanceDb, EvmReaderDb, ExposureDb, IndicatorDb, L2BookDb, MarketMetadataDb,
        MarketSelectionDb, PositionDb, PublicTradeDb, Record, StorageDb, StrategyLogsDb, TopBookDb,
        TransformerLogsDb,
    },
    relay::{ChainId, CoverageGap, CoverageScope, GapKind, RelayAction, RelayEvent, VmKind},
    Account, Action, BalanceKey, BookKey, BulkCancelStatus, BulkPostStatus, EvmAccount,
    ExecutionLabel, ExecutionRequest, ExecutionResult, Instrument, InstrumentDetails, Mapping,
    MappingInner, MarketType, OpenOrder, OrderBook, OrderInfo, OrderReference, OrderbookResults,
    PerpPosition, PublicTrade, PublicTrades, State, StateUpdateKey, Timestamp, TopBookUpdate,
    Venue, VenueBookKey,
};
use rust_decimal::Decimal;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
    task::JoinHandle,
    time,
};
use tokio_stream::{wrappers::WatchStream, StreamExt, StreamMap};
use tracing::{error, info, warn};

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
    label: ExecutionLabel,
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
                label = ?self.label,
                "evm dispatch task exited without settling; emitting EndExecution to clear pending"
            );
            send_changes(
                &self.changes_tx,
                vec![Action::EndExecution(self.label.clone(), self.chain_id, 0)],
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
/// `(records, updated keys, aggregated public trades, relay recovery events)`.
/// The Relay events come from `State.relay.apply` and are forwarded in order
/// to the `DuckDB` persist task (`relay_persist_tx`).
type ActionResult = (
    Vec<Record>,
    HashSet<StateUpdateKey>,
    HashMap<VenueBookKey, Vec<PublicTrade>>,
    Vec<RelayEvent>,
);

use crate::events::{LiveEvent, LiveEventTx};

pub struct Engine {
    owned_state: State,
    observer_only: bool,
    analytics_tx: Option<tokio::sync::mpsc::Sender<rengine_metrics::queue::Queued<Vec<Record>>>>,
    analytics_task: Option<JoinHandle<()>>,
    state: Arc<rengine_types::SharedState>,
    pub strategies_handler: StrategiesHandler,
    pub transformers_handler: TransformersHandler,
    changes_tx: ChangesTx,
    changes_rx: ChangesRx,
    external_requests_rx: UnboundedReceiver<ExecutionRequest>,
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
    /// FIFO hand-off of Relay recovery events to the single `DuckDB` persist
    /// task. A full handoff backpressures the crank instead of growing without bound.
    /// `None` when `[relay]` is not configured.
    relay_persist_tx: Option<tokio::sync::mpsc::Sender<relay::persistence::PersistenceRequest>>,
    /// The persist task itself. It exits once `relay_persist_tx` is dropped
    /// and the channel is drained; `stop()` awaits it (bounded) *before*
    /// closing the database so queued recovery batches are not discarded.
    relay_persist_task: Option<JoinHandle<()>>,
    relay_compaction: rengine_config::RelayCompactionConfig,
    /// Relay tracker tasks (`[relay]`); aborted in `stop()`. `None` when
    /// Relay tracking is not configured or its setup failed.
    relay_tracker: Option<RelayTracker>,
}

impl Engine {
    const BUFFER_SIZE: usize = 128;
    /// How long `stop()` waits for the Relay persist task to flush the
    /// recovery batches already queued before the database is closed.
    const RELAY_PERSIST_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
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
                    .edit()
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

                self.reader_exchanges
                    .register_public_exchange(
                        venue.clone(),
                        Arc::new(exchange.http),
                        config.public_exchange_polling_config,
                        Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
                    )
                    .await;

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

                self.reader_exchanges
                    .register_public_exchange(
                        venue.clone(),
                        Arc::new(exchange.http),
                        config.public_exchange_polling_config,
                        Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
                    )
                    .await;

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

                self.reader_exchanges
                    .register_public_exchange(
                        venue.clone(),
                        Arc::new(exchange.http),
                        config.public_exchange_polling_config,
                        Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
                    )
                    .await;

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
                self.reader_exchanges
                    .register_public_exchange(
                        venue.clone(),
                        exchange.http,
                        polling,
                        Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
                    )
                    .await;
            }
        }

        self.readers_config.insert(venue, exchange);
    }

    async fn spawn_mock_reader(
        &mut self,
        venue: Venue,
        config: &rengine_config::MockExchangePublicConfig,
    ) -> Result<()> {
        // Accounts registered in the exchanges loop with `type = "mock"`
        // pool into `self.mock_accounts`. The reader + adapter get a
        // SubscriptionSpec for each (account × instruments) pair. When
        // there's no mock exchange account, we still want the adapter to
        // stream book updates, so we fall back to a readonly placeholder.
        //
        // `clone` — not `remove` — because `set_enabled_markets` respawns
        // the venue through this same path. Draining would leave the
        // second spawn with no accounts and silently fall through to the
        // readonly subscription.
        let accounts = self.mock_accounts.get(&venue).cloned().unwrap_or_default();

        let mut subs: Vec<SubscriptionSpec> = if accounts.is_empty() {
            let market_type = config
                .markets
                .first()
                .and_then(|k| parse_market_type_from_instrument(k.as_str()))
                .unwrap_or(MarketType::Spot);
            vec![SubscriptionSpec {
                account: Account {
                    venue: venue.clone(),
                    market_type,
                    account_id: "__readonly__".into(),
                },
                instruments: config.markets.clone(),
            }]
        } else {
            accounts
                .iter()
                .map(|account| SubscriptionSpec {
                    account: account.clone(),
                    instruments: config.markets.clone(),
                })
                .collect()
        };
        subs.shrink_to_fit();

        let adapter = Arc::new(
            MockExchangeAdapter::new(
                config.http_url.clone(),
                config.ws_url.clone(),
                self.mappings.clone(),
                self.changes_tx.clone(),
                subs,
            )
            .await?,
        );

        // The adapter's WS pump handle is tracked per-venue so a restart
        // on `set_enabled_markets` tears it down cleanly.
        self.reader_exchanges
            .track_public_handle(venue.clone(), adapter.ws_handle.abort_handle());

        self.reader_exchanges
            .register_public_exchange(
                venue.clone(),
                adapter.public_reader.clone(),
                config.public_exchange_polling_config.clone(),
                Some(self.db.duckdb.clone() as Arc<dyn MarketMetadataRepository>),
            )
            .await;

        for account in accounts {
            let bound = MockExchangeBoundExecutor::new(adapter.executor.clone(), account.clone());
            self.execution_exchanges.register(account, Arc::new(bound));
        }

        Ok(())
    }

    /// Apply a new persisted market selection for `venue`: write to the
    /// `DuckDB` table, mutate the live reader config, and tear down + respawn
    /// the venue's public reader. Other venues are not touched.
    pub async fn set_enabled_markets(
        &mut self,
        venue: Venue,
        markets: Vec<MarketSelectionDb>,
    ) -> Result<()> {
        self.db
            .duckdb
            .set_markets(venue.clone(), markets.clone())
            .await?;

        let Some(mut reader) = self.readers_config.get(&venue).cloned() else {
            bail!("no reader configured for venue {venue}");
        };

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
    fn purge_unsubscribed_state(&mut self, venue: &Venue, markets: &[MarketSelectionDb]) {
        let allowed: HashSet<Instrument> = markets
            .iter()
            .filter_map(|row| {
                self.mappings
                    .map_instrument(venue, &row.instrument)
                    .ok()
                    .map(|d| d.key())
            })
            .collect();
        let state = &mut self.owned_state;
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
        self.publish_state();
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
        state: Arc<rengine_types::SharedState>,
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
            Some(self.db.analytics()),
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

        let state: Arc<rengine_types::SharedState> = Default::default();

        let save_public_trades = config.db.record_public_trades();
        let save_l2_book = config.db.record_l2_books();

        let db_config = mem::take(&mut config.db);
        let db = Db::new(db_config).await?;
        // Taken before the other `config` fields are moved below; wired after
        // the EVM readers/executors exist (`setup_relay`).
        let relay_config = config.relay.take();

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
            Some(db.analytics()),
            tx.clone(),
            state.clone(),
            config.evm_readers,
        )
        .await;

        let mappings = Mapping::new(config.mappings);
        let (md_registry, md_receivers) = MarketDataRegistry::new();
        let (venue_cmd_tx, venue_cmd_rx) = unbounded_channel::<VenueCommand>();

        let (analytics_tx, analytics_rx) = tokio::sync::mpsc::channel(512);
        let analytics_task =
            tokio::spawn(crate::analytics_writer::run(db.analytics(), analytics_rx));
        let mut engine = Self {
            owned_state: State::default(),
            observer_only: false,
            analytics_tx: Some(analytics_tx),
            analytics_task: Some(analytics_task),
            state: state.clone(),
            strategies_handler: StrategiesHandler::new(state.clone(), db.duckdb.clone()).await?,
            transformers_handler: TransformersHandler::new(state.clone(), db.duckdb.clone())
                .await?,
            changes_tx: tx.clone(),
            changes_rx: rx,
            external_requests_rx,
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
            venue_cmd_tx,
            venue_cmd_rx,
            events_tx,
            hyperliquid_ws_hub: HyperliquidWsHub::new(),
            relay_persist_tx: None,
            relay_persist_task: None,
            relay_compaction: Default::default(),
            relay_tracker: None,
        };

        engine.setup_evm_executors(config.evm_executors).await?;
        engine.register_generic_evm_multicalls().await;
        if let Some(relay_config) = relay_config {
            if let Err(error) = engine.setup_relay(relay_config).await {
                engine.stop().await;
                return Err(error.context("required Relay tracking could not start"));
            }
        }
        engine
            .setup_exchanges(config.exchanges, config.readers)
            .await?;
        let hub_handles = engine.hyperliquid_ws_hub.take_handles();
        engine.handles.extend(hub_handles);
        info!("all exchanges initialized");

        // Wait a bit to read state from exchanges
        // tokio::time::sleep(Duration::from_secs(5)).await;

        engine.owned_state = (*engine.state.read()).clone();
        Ok((engine, external_requests_tx))
    }

    /// A read-only observer never takes strategy/transformer locks or dispatches trades.
    /// Call during setup before starting the crank.
    pub fn set_observer_only(&mut self) {
        self.observer_only = true;
    }

    pub fn state(&self) -> Arc<rengine_types::SharedState> {
        self.state.clone()
    }

    /// Shared handle to the trades/exposures store, so HTTP and MCP handlers
    /// can read historical trades, aggregated exposures, and manage
    /// initial-balance overrides without going through the engine crank loop.
    pub fn trades_repo(&self) -> Arc<dyn TradesRepository> {
        self.db.duckdb.clone()
    }

    pub async fn stop(&mut self) {
        // Relay: stop producing first, then let the persist task drain what
        // the crank already handed it, and only then close the database.
        if let Some(tracker) = self.relay_tracker.take() {
            tracker.abort();
        }
        self.reader_exchanges.stop();

        for handle in &self.handles {
            handle.abort();
        }
        for handles in self.public_reader_handles.values() {
            for handle in handles {
                handle.abort();
            }
        }
        // EVM readers own their own block loop and WS pump; stop them too so an
        // in-process restart (tests, embedded use) does not leave readers of
        // the old engine emitting into a dropped crank.
        for (_, handler) in self.evm_readers.snapshot().await {
            handler.abort();
        }
        drop(self.relay_persist_tx.take());
        if let Some(task) = self.relay_persist_task.take() {
            let abort = task.abort_handle();
            match time::timeout(Self::RELAY_PERSIST_DRAIN_TIMEOUT, task).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => error!(?err, "relay persist task failed while draining"),
                Err(_) => {
                    abort.abort();
                    error!(
                        timeout = ?Self::RELAY_PERSIST_DRAIN_TIMEOUT,
                        "relay persist task did not drain in time; remaining recovery batches dropped"
                    );
                }
            }
        }
        drop(self.analytics_tx.take());
        if let Some(task) = self.analytics_task.take() {
            let abort = task.abort_handle();
            match time::timeout(Self::RELAY_PERSIST_DRAIN_TIMEOUT, task).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => error!(?error, "analytics writer failed while draining"),
                Err(_) => {
                    abort.abort();
                    error!("analytics writer did not drain before shutdown timeout");
                }
            }
        }
        self.db.stop().await;
    }

    /// Wire Relay tracking (`[relay]`): restore the recovery store into
    /// `state.relay`, start the single `DuckDB` persist task, connect the
    /// selected order source, read token metadata once from PostgreSQL, and build
    /// the asset registry and one chain reader per
    /// configured chain (EVM chains reuse the venue's RPC provider and get
    /// the pinned `relay_balance` multicall), then start the tracker tasks.
    /// Relay is required when configured: any setup or restore failure aborts startup.
    async fn setup_relay(&mut self, config: RelayConfig) -> Result<()> {
        self.relay_compaction = config.compaction.clone();
        let resolved =
            ResolvedRelayConfig::resolve(&config).context("invalid [relay] configuration")?;
        let report = restore_from_repository(self.db.duckdb.as_ref(), &self.state)
            .await
            .context("could not restore Relay ledger; refusing to reset its baseline")?;
        info!(
            events = report.events,
            executions = report.executions,
            movements = report.movements,
            "restored relay state from duckdb"
        );

        {
            let mut state = self.state.edit();
            state.relay.tracking_only = config.tracking_only;
            if config.tracking_only {
                state.relay.enable_tracking();
                state.relay.assets.clear();
            }
            anyhow::ensure!(
                state.relay.liquidity_error.is_none(),
                "cannot restore liquidity journal: {:?}",
                state.relay.liquidity_error
            );
            state
                .relay
                .exposure_reset()
                .context("cannot recover exposure baseline")?;
            state.relay.balance_policies = resolved
                .chains
                .iter()
                .map(|(id, chain)| {
                    let holdings = chain
                        .wallets
                        .iter()
                        .flat_map(|wallet| {
                            chain.checkpoint_assets().into_iter().map(move |asset| {
                                rengine_types::relay::HoldingKey {
                                    wallet: wallet.clone(),
                                    asset,
                                }
                            })
                        })
                        .collect();
                    (
                        *id,
                        rengine_types::relay::ChainBalancePolicy {
                            ttl_ms: (chain.block_time.as_millis() * 3) as u64,
                            holdings,
                        },
                    )
                })
                .collect();
        }

        // One bounded FIFO persist task keeps DuckDB upserts in action order.
        // Compaction fences this queue before pruning. The task ends when all
        // senders are gone and the queue is empty (`stop()` relies on that).
        let (persist_tx, persist_rx) =
            tokio::sync::mpsc::channel::<relay::persistence::PersistenceRequest>(512);
        let duckdb = self.db.duckdb.clone();
        let (receipt_tx, receipt_rx) = tokio::sync::watch::channel(0_u64);
        self.relay_persist_task = Some(tokio::spawn(persist_batches(
            duckdb,
            persist_rx,
            self.changes_tx.clone(),
            Some(receipt_tx),
        )));
        self.relay_persist_tx = Some(persist_tx);

        let cursors = self.state.read().relay.cursors.clone();
        self.state.edit().relay.cursors.insert(
            relay::order_source::HEALTH.into(),
            rengine_types::relay::Cursor {
                name: relay::order_source::HEALTH.into(),
                value: "starting".into(),
                updated_at: Timestamp::now(),
            },
        );
        let source = OrderSource::connect(&resolved, &cursors)
            .await
            .context("could not bootstrap required Relay order source")?;
        let registry = Arc::new(
            load_registry(
                &relay::metadata_db::read_metadata(
                    &resolved.metadata,
                    &resolved.chain_ids(),
                    resolved.load_swap_currencies,
                )
                .await?,
                &resolved,
            )
            .context("could not load required Relay asset registry from PostgreSQL")?,
        );
        info!(
            assets = registry.supported_len(),
            conflicts = registry.conflicts().count(),
            out_of_range = registry.out_of_range().count(),
            "relay asset registry loaded"
        );

        let mut chains: BTreeMap<ChainId, Arc<dyn RelayChainReader>> = BTreeMap::new();
        for (chain_id, chain) in &resolved.chains {
            let chain_id = *chain_id;
            match chain.vm {
                VmKind::Evm => {
                    let venue: Venue = chain.venue.as_str().into();
                    let scope = CoverageScope::Source(format!("evm:{venue}").into());
                    let handler = self.evm_readers.get(&venue).await.with_context(|| {
                        format!("required Relay chain {chain_id} has no EVM reader {venue}")
                    })?;
                    anyhow::ensure!(
                        handler.reader.chain_id == chain_id,
                        "Relay chain {chain_id} disagrees with EVM reader {venue} chain {}",
                        handler.reader.chain_id
                    );
                    if !chain.rpc_balance_poll && !handler.reader.pin_multicall_to_trigger_block {
                        warn!(%venue, "pin_multicall_to_trigger_block = false: relay balance checkpoints will be unpinned");
                        self.relay_gap(
                            scope,
                            GapKind::Unpinned,
                            "pin_multicall_to_trigger_block = false: balance checkpoints are not pinned to their trigger block, reconciliations stay unverifiable".to_string(),
                        );
                    }
                    let tracked = TrackedSet {
                        chain_id,
                        vm: VmKind::Evm,
                        wallets: chain.wallets.clone(),
                        assets: chain.checkpoint_assets(),
                        registry: registry.clone(),
                    };
                    if !chain.rpc_balance_poll {
                        handler
                            .add_native_multicall_reader(
                                "relay_balance",
                                Box::new(RelayBalanceMulticall::new(
                                    handler.reader.multicall_address,
                                    tracked,
                                    chain.every_x_block,
                                )),
                            )
                            .await;
                    }
                    chains.insert(
                        chain_id,
                        Arc::new(EvmRelayReader::new(
                            handler.reader.provider.clone(),
                            chain.clone(),
                            registry.clone(),
                        )),
                    );
                    info!(%venue, chain_id, "relay evm reader attached");
                }
                VmKind::Svm => {
                    let rpc_url = chain
                        .rpc_url
                        .as_deref()
                        .context("required Solana chain has no RPC URL")?;
                    let reader = SolanaRelayReader::new(rpc_url, chain.clone(), registry.clone())
                        .with_context(|| {
                        format!("could not build required Solana reader {}", chain.venue)
                    })?;
                    chains.insert(chain_id, Arc::new(reader));
                }
            }
        }

        let tracker = RelayTracker::start(
            RelayTrackerDeps {
                config: resolved,
                registry,
                chains,
                changes_tx: self.changes_tx.clone(),
                state: self.state.clone(),
            },
            source,
            receipt_rx,
        );
        info!(tasks = tracker.task_count(), "relay tracking started");
        self.relay_tracker = Some(tracker);
        Ok(())
    }

    /// Reserve/publish on the state owner, commit on the ordered background
    /// writer, and acknowledge from a separate task so the crank never awaits IO.
    fn chain_settlement(
        &mut self,
        command: rengine_types::relay::settlement::Command,
        resp: oneshot::Sender<Result<u64>>,
    ) {
        let prepare = || -> Result<_> {
            anyhow::ensure!(
                !matches!(
                    command,
                    rengine_types::relay::settlement::Command::Invalidate { .. }
                ),
                "invalidation is owned by the chain reader"
            );
            let tx = self
                .relay_persist_tx
                .clone()
                .context("Relay writer is not configured")?;
            let (next, record) = self
                .owned_state
                .relay
                .prepare_settlement_command(command, Timestamp::now())?;
            self.persist_relay_events(record.into_iter().map(RelayEvent::Liquidity).collect())?;
            Ok((next, tx))
        };
        match prepare() {
            Err(error) => {
                let _ = resp.send(Err(error));
            }
            Ok((next, tx)) => {
                let sequence = next.sequence;
                self.owned_state.relay.liquidity = next;
                self.publish_state();
                tokio::spawn(async move {
                    let result = time::timeout(Duration::from_secs(30), async {
                        let (reply, done) = oneshot::channel();
                        tx.send(relay::persistence::PersistenceRequest::Barrier(reply)).await
                            .context("Relay writer closed; retry identical command")?;
                        done.await.context("Relay writer stopped before commit acknowledgment")?;
                        Ok(sequence)
                    }).await.context("commit acknowledgment timed out; reservation retained, retry identical command")
                        .and_then(|result| result);
                    let _ = resp.send(result);
                });
            }
        }
    }

    async fn reset_relay_exposure(&mut self) -> Result<rengine_types::relay::ExposureReset> {
        anyhow::ensure!(
            self.relay_tracker.is_some(),
            "Relay tracking is not running"
        );
        let cursor = self
            .state
            .read()
            .relay
            .prepare_exposure_reset(Timestamp::now())?;
        let event = RelayEvent::Cursor(cursor.clone());
        // This command runs on the crank, so two resets cannot race. Persist
        // before publishing or acknowledging it; failures leave the ledger unchanged.
        let mut audit = cursor.clone();
        audit.name = format!(
            "relay:exposure_reset:{}",
            DateTime::<Utc>::from(cursor.updated_at).to_rfc3339()
        )
        .into();
        self.db
            .duckdb
            .upsert_relay_events(vec![event.clone(), RelayEvent::Cursor(audit)])
            .await
            .context("could not persist exposure reset")?;
        self.owned_state.relay.restore_event(event);
        self.publish_state();
        self.owned_state
            .relay
            .exposure_reset()?
            .context("missing committed reset")
    }

    /// Record a coverage gap from the wiring layer through the same
    /// `Action::Relay` path every reader uses.
    fn relay_gap(&self, scope: CoverageScope, kind: GapKind, detail: String) {
        send_changes(
            &self.changes_tx,
            vec![Action::Relay(RelayAction::CoverageGap(CoverageGap::new(
                scope,
                kind,
                detail,
                Timestamp::now(),
            )))],
        );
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
    /// DuckDB analytics when `save_l2_book` is on. Serializing here costs one JSON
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
        // on the crank, so doing it for nothing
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
    ) -> Result<Record> {
        let instrument = self
            .mappings
            .map_instrument(&venue_key.venue, &venue_key.instrument)?;

        venue_key.instrument = instrument.key();
        let venue = venue_key.venue.clone();
        updated_keys.insert(StateUpdateKey::SetTopBook(venue_key.clone()));
        state.book.insert(venue_key, book.clone());

        Ok(Record::TopBook(top_book_record(
            venue,
            &instrument,
            &book,
            time,
        )))
    }

    fn handle_set_open_order(
        &self,
        state: &mut State,
        mut book_key: BookKey,
        id: String,
        open_order: OpenOrder,
    ) -> Result<()> {
        let instrument = self
            .mappings
            .map_instrument(&book_key.account.venue, &book_key.instrument)?;

        if instrument.market_type != book_key.account.market_type {
            return Ok(());
        }

        book_key.instrument = instrument.key();
        info!(?id, ?open_order, "handle set open order {book_key}");

        if !open_order.is_snapshot {
            if let Err(err) = self
                .execution_exchanges
                .remove_open_order(&book_key, &open_order)
            {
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
        // on the crank. Skip building the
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
        if actions.is_empty() {
            return Ok(Default::default());
        }
        let mut state = std::mem::take(&mut self.owned_state);
        let mut records = Vec::new();
        let mut aggregated_trades: HashMap<VenueBookKey, Vec<PublicTrade>> = HashMap::new();
        let mut relay_events: Vec<RelayEvent> = Vec::new();

        let mut updated_keys: HashSet<StateUpdateKey> = <_>::default();

        let now = Utc::now();

        for action in actions {
            match action {
                Action::SetBalance(key, balance) => {
                    let record = self.handle_set_balance(&mut state, now, key, balance);
                    records.push(record);
                }
                Action::SetIndicator(key, indicator) => {
                    // Multicalls fire every block and re-emit the same value
                    // most of the time; without a dedup we'd flood local analytics
                    // with identical rows and re-trigger any subscribed
                    // strategy on every tick. Only persist + announce when
                    // the value actually moves.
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

                    records.push(Record::Indicator(IndicatorDb {
                        set_at: Utc::now(),
                        key,
                        value: indicator,
                    }));
                }
                Action::SetTopBook(book_key, book) => {
                    match self.handle_set_top_book(
                        &mut updated_keys,
                        &mut state,
                        now,
                        book_key,
                        book,
                    ) {
                        Ok(record) => records.push(record),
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
                    if let Err(err) =
                        self.handle_set_open_order(&mut state, book_key, id, open_order)
                    {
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
                Action::EndExecution(label, chain_id, block_number) => {
                    info!(?label, chain_id, block_number, "execution ended");
                    if let Some(count) = state.pending_transactions.get_mut(&label) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            state.pending_transactions.remove(&label);
                        }
                    }
                }
                Action::Relay(action) => {
                    // Recovery and analytic outbox rows commit atomically in DuckDB.
                    // Do not also send Relay events to the generic analytics path.
                    if let RelayAction::BalanceObserved(c) = &action {
                        if let Some(old) = state.relay.latest.get(&c.key) {
                            if c.at.number < old.at.number {
                                rengine_metrics::counters::increment_counter(
                                    "relay|quality|older_balance_rejected",
                                );
                            } else if c.at == old.at && c.balance == old.balance {
                                rengine_metrics::counters::increment_counter(
                                    "relay|quality|duplicate_balance",
                                );
                            }
                        }
                    }
                    let kind = match &action {
                        RelayAction::BalanceObserved(_) => "balance",
                        RelayAction::ExecutionObserved { .. } => "execution",
                        RelayAction::OrderUpserted(_) => "order",
                        RelayAction::ReorgDetected { .. } => "other",
                        _ => "other",
                    };
                    let _timer =
                        rengine_metrics::operational::Timer::new(format!("crank|apply|{kind}"));
                    rengine_metrics::counters::increment_counter(format!("crank|actions|{kind}"));
                    let old_execution =
                        if let RelayAction::ExecutionObserved { execution, .. } = &action {
                            state.relay.executions.get(&execution.id).map(|old| {
                                (
                                    old.block,
                                    old.block_hash.clone(),
                                    old.status.clone(),
                                    old.fee.clone(),
                                    execution.block,
                                    execution.block_hash.clone(),
                                    execution.status.clone(),
                                    execution.fee.clone(),
                                )
                            })
                        } else {
                            None
                        };
                    let events = state.relay.apply(action, now.into());
                    if let Some((
                        block,
                        hash,
                        status,
                        fee,
                        new_block,
                        new_hash,
                        new_status,
                        new_fee,
                    )) = old_execution
                    {
                        if block == new_block
                            && hash == new_hash
                            && (status != new_status || fee != new_fee)
                            && !events.iter().any(|e| matches!(e, RelayEvent::Execution(_)))
                        {
                            rengine_metrics::counters::increment_counter(
                                "relay|quality|conflicting_execution_rejected",
                            );
                        }
                    }
                    if events.is_empty() {
                        rengine_metrics::counters::increment_counter(format!(
                            "relay|quality|no_change|{kind}"
                        ));
                    }
                    for event in &events {
                        if let RelayEvent::Coverage(_) = event {
                            rengine_metrics::counters::increment_counter(
                                "relay|quality|coverage_gap_updates",
                            );
                        }
                        if let RelayEvent::Execution(execution) = event {
                            rengine_metrics::counters::add_counter(
                                "relay|quality|execution_evidence_gaps",
                                execution.gaps.len() as u64,
                            );
                        }
                    }
                    relay_events.extend(events);
                }
            }
        }

        self.owned_state = state;
        self.publish_state();
        for event in &relay_events {
            if let RelayEvent::Checkpoint(c) = event {
                rengine_metrics::operational::age_since(
                    format!("relay|{}|observation_to_publish", c.key.chain_id()),
                    c.observed_at.into(),
                );
            }
        }
        Ok((records, updated_keys, aggregated_trades, relay_events))
    }

    /// Enqueue recovery events without waiting. Stop ingestion on overload or
    /// writer failure so later source cursors cannot acknowledge missing data.
    fn persist_relay_events(&self, events: Vec<RelayEvent>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let tx = self
            .relay_persist_tx
            .as_ref()
            .context("Relay writer is not configured")?;
        tx.try_send(relay::persistence::PersistenceRequest::from(rengine_types::db::RelayWriteBatch { events, recorded_at: Utc::now() }))
            .map_err(|_| anyhow!("Relay writer queue full or closed; stop ingestion before acknowledging further source data"))?;
        rengine_metrics::counters::set_gauge(
            "relay|persistence|queued_batches",
            (tx.max_capacity() - tx.capacity()) as u64,
        );
        Ok(())
    }

    /// Apply backpressure before taking an observer action frame. Only the
    /// crank sends to these channels, so capacity cannot be stolen between
    /// this check and handle_changes. Waiting in select keeps shutdown and
    /// commands responsive, and never publishes an unqueueable source cursor.
    fn observer_ingestion_ready(&self) -> impl std::future::Future<Output = Result<()>> + use<> {
        let observer_only = self.observer_only;
        let relay_persist_tx = self.relay_persist_tx.clone();
        let analytics_tx = self.analytics_tx.clone();
        async move {
            if !observer_only {
                return Ok(());
            }
            let _recovery = match &relay_persist_tx {
                Some(tx) => Some(tx.reserve().await.context("Relay writer closed")?),
                None => None,
            };
            let _analytics = analytics_tx
                .as_ref()
                .context("analytics writer stopped")?
                .reserve()
                .await
                .context("analytics writer closed")?;
            Ok(())
        }
    }

    fn enqueue_analytics(&self, records: Vec<Record>) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let bytes = records.capacity() * std::mem::size_of::<Record>();
        self.analytics_tx
            .as_ref()
            .context("analytics writer stopped")?
            .try_send(rengine_metrics::queue::Queued::new(
                "analytics_writer",
                records,
                bytes,
            ))
            .map_err(|_| anyhow!("analytics writer queue full or closed; stopping ingestion"))
    }

    fn publish_state(&self) {
        let started = Instant::now();
        self.state.publish(self.owned_state.clone());
        record_latency("state_publish", started);
    }

    /// Dispatch each request and return immediately. EVM submissions get
    /// their own tokio task and feed `EndExecution` back through `changes_tx`
    /// on failure / through the receipt poller on success. CEX dispatches
    /// stay inline because their `handle_execution_request` impls already
    /// return after queueing onto a WS channel.
    ///
    /// Returns an empty `Vec<Record>` to preserve the call shape — per-tx
    /// records are now persisted from inside the spawned tasks.
    pub async fn handle_requests<I>(&mut self, requests: I) -> Vec<Record>
    where
        I: Iterator<Item = ExecutionRequest>,
    {
        let records = Vec::new();
        if self.observer_only {
            return records;
        }

        for request in requests {
            match request {
                ExecutionRequest::EvmTx((label, account, tx)) => {
                    // EVM dispatch awaits `eth_estimateGas` + `eth_sendRawTransaction`
                    // RPC roundtrips, which used to block the engine crank
                    // loop for the duration of the slowest tx in the batch.
                    // Spawn it instead and let the receipt poller (or the
                    // failure-path End Execution emitted from inside the task)
                    // feed back via `changes_tx` through the normal change
                    // loop. CEX `handle_execution_request` already returns
                    // immediately (their impls queue onto a WS channel and
                    // handle replies in their own tasks), so it stays inline.
                    let Some(executor) = self.evm_executors.get(&account).cloned() else {
                        error!(?label, ?account, "no evm executor for account");
                        continue;
                    };

                    *self
                        .owned_state
                        .pending_transactions
                        .entry(label.clone())
                        .or_insert(0) += 1;

                    self.publish_state();
                    let chain_id = executor.chain_id();
                    let changes_tx = self.changes_tx.clone();
                    let analytic_repo = self.db.analytics();
                    let tx_bytes = tx.0.clone();
                    let task_label = label.clone();

                    tokio::spawn(async move {
                        // Armed until settlement responsibility is handed off
                        // below; if this task unwinds before then, the guard's
                        // Drop emits EndExecution so the strategy gate can't
                        // wedge permanently.
                        let mut pending_guard = PendingTxGuard {
                            changes_tx: changes_tx.clone(),
                            label: task_label.clone(),
                            chain_id,
                            armed: true,
                        };
                        let result = executor.execute(task_label.clone(), tx_bytes).await;
                        // Did the tx actually reach the chain? If not, the
                        // receipt poller will never emit `EndExecution`, so
                        // we synthesise one here through `changes_tx` to
                        // unblock the strategy's pending-gate. Mirrors what
                        // the previous in-crank cleanup did.
                        let failed = match &result {
                            // EOA executor returned a record but the tx never
                            // made it onto the chain (gas estimation reverted,
                            // RPC error before send, etc).
                            Ok(Some(Record::EvmTx(db))) => {
                                db.error.is_some() || db.tx_hash.is_empty()
                            }
                            // executor call itself errored — no record, no
                            // receipt to ever clear pending.
                            Err(_) => true,
                            // SafeExecutor: queued, receipt poller will
                            // settle; any other record type: not an evm tx.
                            _ => false,
                        };
                        if failed {
                            warn!(
                                label = ?task_label,
                                "evm tx never reached the chain; emitting EndExecution to clear pending"
                            );
                            send_changes(
                                &changes_tx,
                                vec![Action::EndExecution(task_label.clone(), chain_id, 0)],
                            );
                        }

                        // Settlement responsibility handed off: the failure
                        // path emitted EndExecution just now, the success path
                        // leaves it to the receipt poller. Disarm so the guard
                        // only fires on an abnormal (panic) exit. A panic in the
                        // persist below then can't double-clear pending.
                        pending_guard.defuse();

                        // Persist the per-tx record (success or failed) on
                        // its own. The crank loop's batch-insert at the end
                        // of `handle_changes` no longer sees these records,
                        // which is fine — they're independent of the rest.
                        if let Ok(Some(record)) = result {
                            if let Err(err) = analytic_repo.batch_insert(vec![record]).await {
                                error!(?err, label = ?task_label, "couldn't persist evm tx record");
                            }
                        }
                    });
                }
                other => {
                    // Non-EVM execution dispatches return quickly — the
                    // exchange impls (hyperliquid, binance, polymarket,
                    // mock) queue onto a WS channel / spawn their own reply
                    // handler — so awaiting here doesn't block on any RPC
                    // roundtrip and keeps the existing semantics intact.
                    info!(request = ?other, "handling execution request");
                    if let Err(err) = self
                        .execution_exchanges
                        .handle_execution_request(other.clone())
                        .await
                    {
                        error!(request = ?other, ?err, "error handling request");
                    }
                }
            }
        }

        records
    }

    pub async fn handle_changes(
        &mut self,
        size: usize,
        actions: &mut Vec<Vec<Action>>,
    ) -> Result<()> {
        let instant = Instant::now();
        let actions: Vec<Action> = actions.drain(..size).flatten().collect();

        let (mut records, mut updated_keys, aggregated_trades, relay_events) =
            self.handle_actions(actions)?;
        self.persist_relay_events(relay_events)?;
        record_latency(LatencyId::HandleChanges, instant);
        if self.observer_only {
            return self.enqueue_analytics(records);
        }

        let mut all_requests = vec![];

        // Transformers execution
        let instant = Instant::now();
        let mut transformer_actions = Vec::new();

        // We need to clone updated_keys because we need them for strategies later,
        // and we might add more keys from transformers.
        for result in self
            .transformers_handler
            .execute_transformers(&updated_keys, instant, aggregated_trades)
            .await
        {
            if !result.execution_result.logs.is_empty() {
                let transformer_db = TransformerLogsDb::try_from(&result)?;
                records.push(Record::TransformerLog(transformer_db));
            }

            let _ = self.events_tx.send(LiveEvent::Transformer {
                emitted_at: result.emitted_at,
                id: result.transformer_id.clone(),
                logs: result.execution_result.logs.clone(),
                request_count: result.execution_result.requests.len(),
            });

            for request in result.execution_result.requests {
                match request {
                    ExecutionRequest::SetIndicator(key, value) => {
                        transformer_actions.push(Action::SetIndicator(key, value));
                    }
                    other => all_requests.push(other),
                }
            }
        }

        if !transformer_actions.is_empty() {
            let (new_records, new_keys, _, relay_events) =
                self.handle_actions(transformer_actions)?;
            self.persist_relay_events(relay_events)?;
            records.extend(new_records);
            updated_keys.extend(new_keys);
        }
        record_latency(LatencyId::TransformersExecution, instant);

        let instant = Instant::now();
        for result in self
            .strategies_handler
            .execute_strategies(updated_keys, instant)
            .await
        {
            if !result.execution_result.requests.is_empty()
                || !result.execution_result.logs.is_empty()
            {
                let strategy_db = StrategyLogsDb::try_from(&result)?;
                records.push(Record::StrategyLog(strategy_db));
            }

            let _ = self.events_tx.send(LiveEvent::Strategy {
                emitted_at: result.emitted_at,
                id: result.strategy_id.clone(),
                logs: result.execution_result.logs.clone(),
                request_count: result.execution_result.requests.len(),
            });

            all_requests.extend(result.execution_result.requests);
        }
        record_latency(LatencyId::StrategiesExecution, instant);

        let instant = Instant::now();
        let request_records = self.handle_requests(all_requests.into_iter()).await;
        records.extend(request_records);
        record_latency(LatencyId::HandleRequests, instant);

        // Queue the records; serialization, commit and export run independently.
        self.enqueue_analytics(records)?;

        Ok(())
    }

    async fn compact_relay_recovery(&mut self) -> Result<()> {
        let Some(tx) = &self.relay_persist_tx else {
            return Ok(());
        };
        // FIFO fence: no queued recovery upsert may resurrect a row after pruning.
        let (reply, done) = oneshot::channel();
        time::timeout(Duration::from_secs(30), async {
            tx.send(relay::persistence::PersistenceRequest::Barrier(reply))
                .await?;
            done.await?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let before: Timestamp =
            (Utc::now() - chrono::Duration::from_std(self.relay_compaction.retain_for)?).into();
        let candidates = self.db.duckdb.relay_compaction_candidates(before).await?;
        let plan = self.state.read().relay.plan_compaction(
            before,
            self.relay_compaction.retain_blocks,
            &candidates,
        )?;
        if let Some(plan) = plan {
            if self.db.duckdb.compact_relay(plan.clone()).await? {
                self.owned_state.relay.install_compaction(&plan);
                self.publish_state();
                info!(
                    generation = plan.snapshot.generation,
                    rows = plan.remove.len(),
                    "compacted exported Relay recovery history"
                );
            }
        }
        Ok(())
    }

    pub async fn crank(&mut self, shutdown_request: oneshot::Receiver<()>) -> Result<()> {
        self.owned_state = (*self.state.read()).clone();
        let (shutdown_tx, mut shutdown) = oneshot::channel();
        let shutdown_forwarder = tokio::spawn(async move {
            let _ = shutdown_request.await;
            let _ = shutdown_tx.send(());
        });
        let mut compaction_timer = time::interval(self.relay_compaction.interval);
        compaction_timer.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut actions = Vec::with_capacity(Self::BUFFER_SIZE);
        let mut pending_actions = std::collections::VecDeque::new();
        let mut exposure_timer = time::interval(Duration::from_secs(5));
        exposure_timer.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        let result: Result<()> = async {
        loop {
            let outer_instant = Instant::now();
            let ingestion_ready = self.observer_ingestion_ready();
            tokio::select! {
                _ = compaction_timer.tick(), if self.relay_tracker.is_some() && self.relay_compaction.enabled => {
                    if let Err(err) = self.compact_relay_recovery().await { warn!(?err, "Relay recovery compaction skipped"); }
                }
                _ = exposure_timer.tick(), if self.relay_tracker.is_some() && !self.owned_state.relay.tracking_only => {
                    let now = Utc::now();
                    let row = rengine_types::db::RelayExposureDb::from_result(
                        self.state.read().relay.trade_exposure(now.into()), now,
                    );
                    self.enqueue_analytics(vec![Record::RelayExposure(row)])?;
                }
                _ = &mut shutdown => {
                    break;
                }
                Some((key, rx)) = self.register_rx.recv() => {
                    self.top_book_streams.insert(key, WatchStream::new(rx));
                }
                Some((key, rx)) = self.l2_register_rx.recv() => {
                    self.l2_depth_streams.insert(key, WatchStream::new(rx));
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

                    self.handle_changes(actions.len(), &mut actions).await?;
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

                    self.handle_changes(actions.len(), &mut actions).await?;
                    actions.clear();
                }
                batch = self.changes_rx.recv(), if pending_actions.is_empty() => {
                    let Some(batch) = batch else { break; };
                    let ticket = batch.ticket.clone();
                    pending_actions.extend(batch.into_iter().map(|action| (action, ticket.clone())));
                    // Coalesce already-ready producer messages into one bounded
                    // action frame. A burst of one-action messages must not
                    // become hundreds of individual persistence transactions.
                    while pending_actions.len() < Self::BUFFER_SIZE {
                        match self.changes_rx.try_recv() {
                            Ok(batch) => { let ticket = batch.ticket.clone(); pending_actions.extend(batch.into_iter().map(|action| (action, ticket.clone()))); },
                            Err(_) => break,
                        }
                    }
                    rengine_metrics::counters::set_gauge("crank|incoming_batches", self.changes_rx.len() as u64);
                }
                ready = ingestion_ready, if !pending_actions.is_empty() => {
                    ready?;
                    let count = pending_actions.len().min(Self::BUFFER_SIZE);
                    actions.push(pending_actions.drain(..count).map(|(action, at)| {
                        record_latency("crank|queue_wait", at.at);
                        action
                    }).collect());
                    rengine_metrics::counters::add_counter("crank|actions", count as u64);
                    rengine_metrics::counters::increment_counter("crank|batches");
                    rengine_metrics::counters::set_gauge("crank|batch_actions", count as u64);
                    let instant = Instant::now();
                    self.handle_changes(1, &mut actions).await?;
                    actions.clear();
                    record_latency(LatencyId::CrankLoop, instant);
                    rengine_metrics::counters::set_gauge("crank|pending_actions", pending_actions.len() as u64);
                    rengine_metrics::counters::set_gauge("crank|pending_oldest_age_ms", pending_actions.front().map_or(0, |(_, at)| at.at.elapsed().as_millis() as u64));
                    rengine_metrics::operational::progress("crank", "progress");
                }
                Some(cmd) = self.venue_cmd_rx.recv() => {
                    match cmd {
                        VenueCommand::ChainSettlement { command, resp } => self.chain_settlement(command, resp),
                        VenueCommand::ResetRelayExposure { resp } => {
                            let result = self.reset_relay_exposure().await;
                            let _ = resp.send(result);
                        }
                        VenueCommand::SetEnabledMarkets { venue, markets, resp } => {
                            let result = self.set_enabled_markets(venue, markets).await;
                            if let Err(err) = resp.send(result) {
                                warn!(?err, "venue command response channel closed");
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
                    self.enqueue_analytics(records)?;
                    record_latency(LatencyId::HandleRequests, instant);
                }
                _ = time::sleep(Duration::from_millis(10)) => {
                    // We want to trigger the timers
                    self.handle_changes(0, &mut actions).await?;
                }
            }
            record_latency(LatencyId::OuterCrankLoop, outer_instant);
        }

        Ok(())
        }.await;
        shutdown_forwarder.abort();
        self.stop().await;
        result
    }
}

#[cfg(test)]
mod helper_tests {
    use super::*;
    use rengine_types::{Level, Side, TimeInForce};
    use rust_decimal_macros::dec;

    fn settlement_fixture(engine: &mut Engine) -> rengine_types::relay::settlement::Command {
        use rengine_types::relay::*;
        let wallet = Address::evm("0x1111111111111111111111111111111111111111").unwrap();
        let holding = |chain_id| HoldingKey {
            wallet: wallet.clone(),
            asset: AssetId {
                chain_id,
                asset: AssetRef::Native,
            },
        };
        engine.owned_state.relay.enable_tracking();
        for chain_id in [1, 10] {
            let key = holding(chain_id);
            engine.owned_state.relay.balance_policies.insert(
                chain_id,
                ChainBalancePolicy {
                    ttl_ms: 60_000,
                    holdings: [key.clone()].into_iter().collect(),
                },
            );
            engine.owned_state.relay.latest.insert(
                key.clone(),
                BalanceCheckpoint {
                    key,
                    balance: Amount::parse_exact("100", 18).unwrap(),
                    at: ChainPoint {
                        number: 99,
                        pinned: true,
                        hash: Some("hash".into()),
                    },
                    observed_at: Timestamp::now(),
                    source: ObservationSource::EvmRpc,
                },
            );
        }
        settlement::Command::Register {
            transfer: settlement::Transfer {
                id: "crank-transfer".into(),
                provider: "test".into(),
                source: holding(1),
                destination: holding(10),
                source_amount: Amount::parse_exact("40", 18).unwrap(),
                expected_output: Amount::parse_exact("39", 18).unwrap(),
            },
        }
    }

    #[tokio::test]
    async fn settlement_reserves_without_waiting_and_acknowledges_only_after_writer_barrier() {
        let (mut engine, _) = Engine::new_test().await.unwrap();
        let command = settlement_fixture(&mut engine);
        let (writer, mut receiver) = tokio::sync::mpsc::channel(2);
        engine.relay_persist_tx = Some(writer);
        let (reply, mut done) = oneshot::channel();
        engine.chain_settlement(command.clone(), reply);
        assert_eq!(engine.state.read().relay.liquidity.sequence, 1);
        assert!(matches!(
            done.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let relay::persistence::PersistenceRequest::Events(batch) = receiver.recv().await.unwrap()
        else {
            panic!("journal must precede acknowledgment");
        };
        assert!(matches!(batch.events[0], RelayEvent::Liquidity(_)));
        let relay::persistence::PersistenceRequest::Barrier(commit) =
            receiver.recv().await.unwrap()
        else {
            panic!("expected durability fence");
        };
        assert!(matches!(
            done.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        commit.send(()).unwrap();
        assert_eq!(done.await.unwrap().unwrap(), 1);
        // Retrying an acknowledged command does not create another journal record.
        let (reply, done) = oneshot::channel();
        engine.chain_settlement(command, reply);
        let relay::persistence::PersistenceRequest::Barrier(commit) =
            receiver.recv().await.unwrap()
        else {
            panic!("duplicate must only fence");
        };
        commit.send(()).unwrap();
        assert_eq!(done.await.unwrap().unwrap(), 1);
        engine.stop().await;
    }

    #[tokio::test]
    async fn settlement_rejects_full_writer_without_publishing_a_reservation() {
        let (mut engine, _) = Engine::new_test().await.unwrap();
        let command = settlement_fixture(&mut engine);
        let (writer, _receiver) = tokio::sync::mpsc::channel(1);
        let (fence, _) = oneshot::channel();
        writer
            .try_send(relay::persistence::PersistenceRequest::Barrier(fence))
            .unwrap();
        engine.relay_persist_tx = Some(writer);
        let before = engine.owned_state.relay.liquidity.clone();
        let (reply, done) = oneshot::channel();
        engine.chain_settlement(command, reply);
        assert!(done
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("queue full or closed"));
        assert_eq!(engine.owned_state.relay.liquidity, before);
        engine.stop().await;
    }

    #[tokio::test]
    async fn observer_waits_for_both_writers_before_consuming_more_actions() {
        let (mut engine, _) = Engine::new_test().await.unwrap();
        engine.set_observer_only();
        let (writer, mut recovery) = tokio::sync::mpsc::channel(1);
        engine.relay_persist_tx = Some(writer);
        let (writer, mut analytics) = tokio::sync::mpsc::channel(1);
        engine.analytics_tx = Some(writer);
        let (reply, _) = oneshot::channel();
        engine.relay_persist_tx.as_ref().unwrap().try_send(
            relay::persistence::PersistenceRequest::Barrier(reply)
        ).unwrap();
        engine.analytics_tx.as_ref().unwrap().try_send(
            rengine_metrics::queue::Queued::new("analytics_writer", Vec::new(), 0)
        ).unwrap();
        assert!(engine.observer_ingestion_ready().now_or_never().is_none());
        recovery.recv().await.unwrap();
        // Analytics pressure also blocks ingestion; reserve cancellation must
        // release the recovery slot for the next select iteration.
        assert!(engine.observer_ingestion_ready().now_or_never().is_none());
        assert_eq!(engine.relay_persist_tx.as_ref().unwrap().capacity(), 1);
        analytics.recv().await.unwrap();
        engine.observer_ingestion_ready().now_or_never().unwrap().unwrap();
        drop(recovery);
        assert!(engine.observer_ingestion_ready().await.unwrap_err().to_string().contains("Relay writer closed"));
        engine.stop().await;
    }

    #[tokio::test]
    async fn crank_updates_ledger_while_persistence_is_not_consumed() {
        use rengine_types::relay::{Cursor, RelayAction};
        let (mut engine, _) = Engine::new_test().await.unwrap();
        engine.set_observer_only();
        engine.owned_state.relay.enable_tracking();
        let old_snapshot = engine.state.read();
        // A stalled writer: capacity for one batch, intentionally never polled.
        let (writer, mut receiver) = tokio::sync::mpsc::channel(1);
        engine.relay_persist_tx = Some(writer);
        let action = |value: &str| {
            Action::Relay(RelayAction::SetCursor(Cursor {
                name: "test:producer".into(),
                value: value.into(),
                updated_at: Timestamp::now(),
            }))
        };
        let mut first = vec![vec![action("first")]];
        engine
            .handle_changes(1, &mut first)
            .now_or_never()
            .expect("crank must not yield to persistence")
            .unwrap();
        assert_eq!(
            engine.state.read().relay.cursors["test:producer"].value,
            "first"
        );
        assert!(!old_snapshot.relay.cursors.contains_key("test:producer"));
        let mut second = vec![vec![action("second")]];
        let error = engine
            .handle_changes(1, &mut second)
            .now_or_never()
            .expect("a full writer must fail immediately")
            .unwrap_err();
        assert!(error.to_string().contains("queue full or closed"));
        // The accepted batch survives overload; the later cursor wasn't sent.
        let relay::persistence::PersistenceRequest::Events(batch) = receiver.try_recv().unwrap()
        else {
            panic!("expected event batch")
        };
        assert!(matches!(&batch.events[0], RelayEvent::Cursor(c) if c.value == "first"));
        assert!(receiver.try_recv().is_err());
        engine.stop().await;
    }

    #[tokio::test]
    async fn crank_mixed_batch_latency_with_large_history() {
        use rengine_types::relay::*;
        let (mut engine, _) = Engine::new_test().await.unwrap();
        engine.set_observer_only();
        let wallet = Address::evm("0x1111111111111111111111111111111111111111").unwrap();
        let make_execution = |n: u64| Execution {
            id: ExecutionId {
                chain_id: n % 52 + 1,
                tx: TxId::evm(&format!("0x{n:064x}")).unwrap(),
            },
            block: n,
            block_hash: None,
            timestamp: None,
            status: ExecutionStatus::Success,
            fee: None,
            fee_included_in_movements: false,
            finality: Finality::Final,
            order_refs: Default::default(),
            roles: Default::default(),
            discovered_via: Default::default(),
            gaps: Default::default(),
        };
        for n in 1..=50_000 {
            let execution = make_execution(n);
            engine
                .owned_state
                .relay
                .executions
                .insert(execution.id.clone(), execution);
        }
        for chain in 1..=52 {
            engine.owned_state.relay.balance_policies.insert(
                chain,
                ChainBalancePolicy {
                    ttl_ms: 6000,
                    holdings: [HoldingKey {
                        wallet: wallet.clone(),
                        asset: AssetId::native(chain),
                    }]
                    .into(),
                },
            );
        }
        engine.owned_state.relay.enable_tracking();
        engine.publish_state();
        let reader = engine.state.read();
        let (writer, mut receiver) = tokio::sync::mpsc::channel(512);
        engine.relay_persist_tx = Some(writer);
        let mut samples = Vec::new();
        for frame in 0..1000 {
            // Prepared messages: measure only crank processing, not producer construction.
            let mut batch = Vec::new();
            for item in 0..64 {
                let n = 50_001 + frame * 64 + item;
                let execution = make_execution(n);
                let chain = execution.id.chain_id;
                batch.push(Action::Relay(RelayAction::ExecutionObserved {
                    execution,
                    movements: Vec::new(),
                }));
                batch.push(Action::Relay(RelayAction::BalanceObserved(
                    BalanceCheckpoint {
                        key: HoldingKey {
                            wallet: wallet.clone(),
                            asset: AssetId::native(chain),
                        },
                        balance: Amount::zero(18).unwrap(),
                        at: ChainPoint {
                            number: n,
                            hash: None,
                            pinned: true,
                        },
                        observed_at: Timestamp::now(),
                        source: ObservationSource::EvmMulticall,
                    },
                )));
            }
            let mut actions = vec![batch];
            let start = Instant::now();
            engine
                .handle_changes(1, &mut actions)
                .now_or_never()
                .expect("observer must not wait for strategy locks or storage")
                .unwrap();
            samples.push(start.elapsed().as_micros());
            // Simulate writer consumption after the timed crank invocation.
            let accepted = receiver.try_recv().unwrap();
            assert!(matches!(
                accepted,
                relay::persistence::PersistenceRequest::Events(_)
            ));
        }
        assert_eq!(reader.relay.executions.len(), 50_000);
        assert_eq!(engine.state.read().relay.executions.len(), 114_000);
        samples.sort_unstable();
        eprintln!("offline full handle_changes: 1000 frames of 128 mixed actions, 50k initial executions, 52 chain policies, held snapshot: p50={}us p90={}us p99={}us max={}us", samples[499], samples[899], samples[989], samples[999]);
        engine.stop().await;
    }

    #[tokio::test]
    async fn incoming_burst_is_coalesced_before_writer_handoff() {
        let (mut engine, _) = Engine::new_test().await.unwrap();
        engine.set_observer_only();
        let state = engine.state();
        let (writer, mut records) = tokio::sync::mpsc::channel(100);
        engine.analytics_tx = Some(writer);
        for n in 1..=10_000 {
            engine
                .changes_tx
                .send(vec![Action::SetIndicator("burst".into(), Decimal::from(n))].into())
                .unwrap();
        }
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move { engine.crank(stopped).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.read().indicators.get("burst") != Some(&Decimal::from(10_000)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let _ = stop.send(());
        task.await.unwrap().unwrap();
        let mut count = 0;
        while let Ok(batch) = records.try_recv() {
            assert!(batch.len() <= 128);
            count += batch.len();
        }
        assert_eq!(
            count, 10_000,
            "all messages fit without a writer consuming during the burst"
        );
    }

    fn acc() -> Account {
        Account {
            venue: "hl".into(),
            market_type: MarketType::Perp,
            account_id: "a".into(),
        }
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
