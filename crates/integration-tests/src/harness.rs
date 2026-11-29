//! Two-phase harness: boot the mock exchange first so tests can seed state
//! before the engine's crank loop starts consuming events.

use anyhow::{anyhow, Context, Result};
use mock_exchange::{
    client::ExchangeClient, exchange::Exchange as MockExchangeCore,
    types::ExchangeConfig as MockExchangeConfig, utils::get_available_port, MockExchange,
};
use mock_exchange_adapter::{MockExchangeAdapter, MockExchangeBoundExecutor, SubscriptionSpec};
use parking_lot::RwLock;
use rengine_config::{Config, ExchangeConfig, MockExchangePrivateConfig};
use rengine_core::{
    Engine, EvmReaders, LiveEvent, StrategiesHandler, TransformersHandler, VenueConfigurator,
};
use rengine_db::DuckDb;
use rengine_interfaces::db::TradesRepository;
use rengine_non_wasm_types::{snapshots::SnapshotClient, ChangesTx};
use rengine_types::{
    Account, Action, BookKey, ExecutionRequest, Mapping, MappingInner, OrderInfo, State,
    StrategyId, TopBookUpdate, VenueBookKey,
};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{broadcast, mpsc::UnboundedSender, oneshot, RwLock as TokioRwLock},
    task::JoinHandle,
    time::{self, sleep},
};

/// Declarative strategy load. `config_toml` is passed verbatim to the plugin's
/// `init()` — empty means "use `Config::default()`", which on config-driven
/// strategies leaves the plugin inert.
pub struct StrategySpec {
    pub id: &'static str,
    pub wasm_name: &'static str,
    pub config_toml: String,
}

impl StrategySpec {
    pub const fn new(id: &'static str, wasm_name: &'static str) -> Self {
        Self {
            id,
            wasm_name,
            config_toml: String::new(),
        }
    }

    pub fn with_config(mut self, config_toml: impl Into<String>) -> Self {
        self.config_toml = config_toml.into();
        self
    }
}

fn strategies_wasm_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("strategies-wasm")
}

fn load_strategy_wasm(name: &str) -> Result<Vec<u8>> {
    let path = strategies_wasm_dir().join(format!("{name}.cwasm"));
    fs::read(&path).with_context(|| {
        format!(
            "couldn't read {}. Build WASM strategies first: \
             `make build-strategies compile-strategies` from the workspace root.",
            path.display()
        )
    })
}

/// Stage 1: exchange is up, client is ready, but the engine hasn't started yet.
/// Use this to seed initial state (maker orders, balances, etc.) before the
/// strategy sees its first tick — otherwise the empty book snapshot races
/// ahead and poisons the executor's TTL cache with bad posts.
pub struct PreEngineHarness {
    pub client: ExchangeClient,
    pub http_base_url: String,
    pub ws_url: String,
    pub mapping: Mapping,
    exchange: MockExchange,
    mapping_inner: MappingInner,
}

impl PreEngineHarness {
    /// Boot with a caller-supplied mapping.
    pub async fn boot(mapping_inner: MappingInner) -> Result<Self> {
        Self::boot_with_config(mapping_inner, MockExchangeConfig::default()).await
    }

    pub async fn boot_with_config(
        mapping_inner: MappingInner,
        config: MockExchangeConfig,
    ) -> Result<Self> {
        let http_port = get_available_port();
        let ws_port = get_available_port();
        let http_base_url = format!("http://127.0.0.1:{http_port}");
        let ws_url = format!("ws://127.0.0.1:{ws_port}");

        let exchange = MockExchange::new(http_port, ws_port, Some(config)).await?;
        sleep(Duration::from_millis(100)).await;

        let client = ExchangeClient::new(http_base_url.clone());
        let mapping = Mapping::new(mapping_inner.clone());

        Ok(Self {
            client,
            http_base_url,
            ws_url,
            mapping,
            exchange,
            mapping_inner,
        })
    }

    /// Stage 2: construct the engine, wire the adapter, load strategies, start
    /// the crank loop. Any seeding done on `self.client` between boot and this
    /// call is already reflected in the mock's state when the adapter
    /// subscribes, so the initial WS snapshot carries the seeded values.
    pub async fn start_engine(
        self,
        subscriptions: Vec<SubscriptionSpec>,
        strategies: &[StrategySpec],
    ) -> Result<EngineHarness> {
        self.start_engine_with(subscriptions, strategies, Vec::new())
            .await
    }

    /// Same as [`start_engine`](Self::start_engine) but pushes
    /// `initial_actions` onto the engine's changes channel before the adapter
    /// subscribes to the mock. Useful when a strategy reads indicators /
    /// exposures that aren't populated by any WS frame (e.g. funding rates)
    /// and has to see them before its first book tick.
    pub async fn start_engine_with(
        self,
        subscriptions: Vec<SubscriptionSpec>,
        strategies: &[StrategySpec],
        initial_actions: Vec<Action>,
    ) -> Result<EngineHarness> {
        self.start_engine_with_db(subscriptions, strategies, initial_actions, None)
            .await
    }

    /// Same as [`start_engine_with`](Self::start_engine_with) but lets the
    /// caller pin a `DuckDB` file path. Pass `Some(path)` when the test needs
    /// state to survive an engine restart (e.g. verifying that persisted
    /// trades + `initial_cex_balance` overrides are picked up on the next
    /// boot). `None` keeps the default in-memory db.
    pub async fn start_engine_with_db(
        self,
        subscriptions: Vec<SubscriptionSpec>,
        strategies: &[StrategySpec],
        initial_actions: Vec<Action>,
        duck_db_path: Option<String>,
    ) -> Result<EngineHarness> {
        let mut config = Config {
            mappings: self.mapping_inner,
            ..Config::default()
        };
        if let Some(path) = duck_db_path {
            config.db.duck_db_path = path;
        }
        // Advertise every subscribed account as a `Mock` exchange in the
        // config so `setup_exchanges` triggers `load_account_exposure` for
        // them at startup (that's where the `initial_cex_balance` override is
        // applied). We do NOT add a matching `ReaderExchangeConfig::Mock`
        // entry — the adapter + reader are wired manually below.
        for spec in &subscriptions {
            config
                .exchanges
                .entry(spec.account.clone())
                .or_insert_with(|| ExchangeConfig::Mock(MockExchangePrivateConfig {}));
        }

        let (events_tx, _) = broadcast::channel(16);
        let events_tx_handle = events_tx.clone();
        let (mut engine, external_requests_tx) = Engine::new(config, events_tx).await?;
        let state = engine.state();
        let snapshot_client = engine.snapshot_client();
        let changes_tx = engine.changes_tx_clone();
        let duckdb = engine.duckdb();
        let trades_repo = engine.trades_repo();

        // Seed the changes channel *before* the adapter subscribes, so the
        // first batch the engine processes has our initial_actions ahead of
        // any WS-delivered book snapshots. FIFO guarantees ordering.
        if !initial_actions.is_empty() {
            changes_tx
                .send(initial_actions)
                .map_err(|err| anyhow!("failed to seed initial actions: {err:?}"))?;
        }

        let adapter = Arc::new(
            MockExchangeAdapter::new(
                self.http_base_url.clone(),
                self.ws_url.clone(),
                self.mapping.clone(),
                changes_tx.clone(),
                subscriptions.clone(),
            )
            .await?,
        );

        for spec in &subscriptions {
            let bound =
                MockExchangeBoundExecutor::new(adapter.executor.clone(), spec.account.clone());
            engine.register_execution_exchange(spec.account.clone(), Arc::new(bound));
        }

        for spec in strategies {
            let wasm = load_strategy_wasm(spec.wasm_name)?;
            engine
                .strategies_handler
                .add(
                    StrategyId::from(spec.id),
                    &wasm,
                    true,
                    None,
                    spec.config_toml.clone(),
                )
                .await
                .with_context(|| format!("loading strategy {}", spec.id))?;
        }

        // Let the WS pump finish its handshake + subscriptions before the
        // engine starts cranking, so initial snapshot frames aren't missed.
        sleep(Duration::from_millis(200)).await;

        let strategies_handler = engine.strategies_handler.clone();
        let transformers_handler = engine.transformers_handler.clone();
        let evm_readers = engine.evm_readers.clone();
        let venue_configurator = engine.venue_configurator();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let crank_handle = tokio::spawn(async move { engine.crank(shutdown_rx).await });

        Ok(EngineHarness {
            client: self.client,
            http_base_url: self.http_base_url,
            ws_url: self.ws_url,
            mapping: self.mapping,
            state,
            snapshot_client,
            adapter,
            changes_tx,
            duckdb,
            trades_repo,
            exchange: self.exchange,
            shutdown_tx: Some(shutdown_tx),
            crank_handle: Some(crank_handle),
            strategies_handler,
            transformers_handler,
            evm_readers,
            venue_configurator,
            external_requests_tx,
            events_tx: events_tx_handle,
        })
    }
}

/// Stage 2: in-process `MockExchange` + live rengine Engine + loaded WASM
/// strategies, wired on the engine's real changes channel.
pub struct EngineHarness {
    pub client: ExchangeClient,
    pub http_base_url: String,
    pub ws_url: String,
    pub mapping: Mapping,
    pub state: Arc<RwLock<State>>,
    pub snapshot_client: SnapshotClient,
    pub adapter: Arc<MockExchangeAdapter>,
    pub changes_tx: ChangesTx,
    pub duckdb: Arc<DuckDb>,
    /// Trait-object alias of `duckdb` so tests can hand it directly to
    /// components (e.g. `McpState`) that require `Arc<dyn TradesRepository>`.
    pub trades_repo: Arc<dyn TradesRepository>,
    pub strategies_handler: StrategiesHandler,
    pub transformers_handler: TransformersHandler,
    pub evm_readers: EvmReaders,
    pub venue_configurator: VenueConfigurator,
    pub external_requests_tx: UnboundedSender<ExecutionRequest>,
    /// Clone of the engine's live-event broadcast sender. Shared so tests can
    /// wire the same channel into the MCP server (which fills its recent-events
    /// ring from here).
    pub events_tx: broadcast::Sender<LiveEvent>,

    exchange: MockExchange,
    shutdown_tx: Option<oneshot::Sender<()>>,
    crank_handle: Option<JoinHandle<Result<()>>>,
}

impl EngineHarness {
    /// Build a per-account bound executor sharing the adapter's order registry.
    /// Tests that want to drive the executor directly (ad-hoc post/cancel
    /// calls not coming from a strategy) use this.
    pub fn bound_executor(&self, account: Account) -> MockExchangeBoundExecutor {
        MockExchangeBoundExecutor::new(self.adapter.executor.clone(), account)
    }

    /// Shared handle to the underlying mock-exchange instance. Tests that
    /// need to bypass the adapter (e.g. directly write into `state.accounts`
    /// to seed a synthetic position, or call `register_market` to override
    /// the per-market risk config at runtime) use this.
    pub fn adapter_exchange_handle(&self) -> Arc<TokioRwLock<MockExchangeCore>> {
        self.exchange.exchange.clone()
    }

    pub fn read_top_book(&self, key: &VenueBookKey) -> Option<TopBookUpdate> {
        self.state.read().book.get(key).cloned()
    }

    pub fn read_open_orders(&self, key: &BookKey) -> HashMap<String, OrderInfo> {
        self.state
            .read()
            .open_orders
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// Block until `predicate(state)` returns true, polling every 50ms. Fails
    /// with the label if `timeout` elapses first.
    pub async fn wait_for<F>(&self, label: &str, timeout: Duration, mut predicate: F) -> Result<()>
    where
        F: FnMut(&State) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate(&self.state.read()) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(anyhow!("timed out after {timeout:?} waiting for: {label}"));
            }
            sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn stop(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.crank_handle.take() {
            let _ = time::timeout(Duration::from_secs(2), handle).await;
        }
        self.exchange.stop().await;
    }
}
