//! In-process mock exchange supporting spot and perp markets, with HTTP and
//! WebSocket APIs suitable for integration tests.

pub mod client;
pub mod engine;
pub mod exchange;
pub mod http;
pub mod live_replay;
#[macro_use]
pub mod macros;
pub mod synthetic;
pub mod types;
pub mod utils;
pub mod ws;

use crate::exchange::Exchange;
use anyhow::{ensure, Result};
use http::HttpServer;
use live_replay::{spawn_live_replay, LiveBookFeed, LiveBookSource};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::{
    sync::{
        mpsc::{unbounded_channel, UnboundedSender},
        RwLock,
    },
    task::JoinHandle,
};
use tracing::{error, info, warn};
use types::{EventReceiver, ExchangeConfig, LatencyConfig, Market};
use ws::WsServer;

/// Parse an operator's complete desired replication set. Unlike `Market`'s
/// permissive parser, this requires nonempty, unique, lowercase canonical names.
/// Venue discovery must still validate that every name is actually supported.
pub fn parse_replicated_markets(json: &str) -> Result<Vec<String>> {
    let names: Vec<String> = serde_json::from_str(json)?;
    ensure!(!names.is_empty(), "replicated market set must not be empty");
    let mut seen = HashSet::new();
    for name in &names {
        let market: Market = name.parse()?;
        ensure!(
            !market.base.is_empty()
                && !market.quote.is_empty()
                && !name.chars().any(char::is_whitespace)
                && !market.base.contains('/')
                && !market.quote.contains('/')
                && name == &name.to_lowercase()
                && name == &market.to_string(),
            "expected canonical market name: {name}"
        );
        ensure!(seen.insert(name), "duplicate replicated market: {name}");
    }
    Ok(names)
}

/// Pending source tasks must never detach if connection/validation fails or
/// the caller cancels an attachment future while it awaits another source.
#[derive(Default)]
struct PendingSources {
    feeds: Vec<LiveBookFeed>,
    handles: Vec<JoinHandle<Result<()>>>,
}

impl PendingSources {
    async fn connect(sources: Vec<Box<dyn LiveBookSource>>) -> Result<Self> {
        let mut pending = Self::default();
        for source in sources {
            let connection = source.connect().await?;
            pending.feeds.extend(connection.feeds);
            pending.handles.extend(connection.handles);
        }
        Ok(pending)
    }
}

impl Drop for PendingSources {
    fn drop(&mut self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}

async fn periodic_liquidation_task(
    exchange: Arc<RwLock<Exchange>>,
    interval: Duration,
) -> Result<()> {
    use tokio::time::{interval as tokio_interval, MissedTickBehavior};
    let mut ticker = tokio_interval(interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        let mut ex = exchange.write().await;
        if !ex.is_initialized {
            continue;
        }
        if let Err(err) = ex.check_liquidations() {
            warn!(?err, "periodic liquidation sweep failed");
        }
        ex.emit_position_snapshots();
    }
}

async fn periodic_funding_task(
    exchange: Arc<RwLock<Exchange>>,
    interval: Duration,
) -> Result<()> {
    use tokio::time::{interval as tokio_interval, MissedTickBehavior};
    let mut ticker = tokio_interval(interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        let mut ex = exchange.write().await;
        if !ex.is_initialized {
            continue;
        }
        ex.settle_funding();
    }
}

pub const DEFAULT_ACCOUNT: &str = "mock_exchange_default_account";

/// Sentinel account name used by [`Exchange::publish_public_trade`] to
/// broadcast a public trade-tape event over the existing
/// `ExchangeEvent::Trades` channel without affecting any real account's
/// balance / position state. WS subscribers that want the public tape
/// subscribe to this account's trades stream.
pub const PUBLIC_TRADE_ACCOUNT: &str = "__public_trade_tape__";

pub struct MockExchange {
    pub exchange: Arc<RwLock<Exchange>>,
    handles: Vec<JoinHandle<Result<()>>>,
    live_markets: HashSet<Market>,
    stopped: bool,
    persistence_path: Option<String>,
    reconnection_tx: Option<UnboundedSender<()>>,
    latency_config: Arc<RwLock<LatencyConfig>>,
}

impl MockExchange {
    pub async fn new(http_port: u16, ws_port: u16, config: Option<ExchangeConfig>) -> Result<Self> {
        Self::new_with_live_feeds(http_port, ws_port, config, Vec::new()).await
    }

    pub async fn new_deterministic(
        http_port: u16,
        ws_port: u16,
        config: Option<ExchangeConfig>,
        initial_id: u64,
    ) -> Result<Self> {
        Self::boot(
            http_port,
            ws_port,
            config,
            PendingSources::default(),
            Some(initial_id),
        )
        .await
    }

    pub async fn new_with_live_feeds(
        http_port: u16,
        ws_port: u16,
        config: Option<ExchangeConfig>,
        live_feeds: Vec<LiveBookFeed>,
    ) -> Result<Self> {
        Self::boot(
            http_port,
            ws_port,
            config,
            PendingSources {
                feeds: live_feeds,
                handles: Vec::new(),
            },
            None,
        )
        .await
    }

    pub async fn new_with_sources(
        http_port: u16,
        ws_port: u16,
        config: Option<ExchangeConfig>,
        sources: Vec<Box<dyn LiveBookSource>>,
    ) -> Result<Self> {
        let pending = PendingSources::connect(sources).await?;
        Self::boot(http_port, ws_port, config, pending, None).await
    }

    /// Attach only new live markets, without replacing any existing task or
    /// account. The entire batch is connected and validated before any market
    /// is registered. On failure/cancellation all returned source handles are
    /// aborted. Sources are responsible for tasks not yet returned by connect.
    pub async fn add_sources(&mut self, sources: Vec<Box<dyn LiveBookSource>>) -> Result<()> {
        ensure!(!self.stopped, "mock exchange is stopped");
        ensure!(!sources.is_empty(), "source additions must not be empty");
        let pending = PendingSources::connect(sources).await?;
        self.attach_live_feeds(pending).await
    }

    /// Channel-based counterpart of [`Self::add_sources`]. Duplicate markets
    /// (including already attached feeds) reject the entire batch.
    pub async fn add_live_feeds(&mut self, feeds: Vec<LiveBookFeed>) -> Result<()> {
        self.attach_live_feeds(PendingSources {
            feeds,
            handles: Vec::new(),
        })
        .await
    }

    pub fn live_markets(&self) -> &HashSet<Market> {
        &self.live_markets
    }

    async fn attach_live_feeds(&mut self, mut pending: PendingSources) -> Result<()> {
        ensure!(!self.stopped, "mock exchange is stopped");
        ensure!(
            !pending.feeds.is_empty(),
            "live feed additions must not be empty"
        );
        let mut markets = self.live_markets.clone();
        for feed in &pending.feeds {
            ensure!(
                markets.insert(feed.market.clone()),
                "duplicate live feed: {}",
                feed.market
            );
        }
        let mut exchange = self.exchange.write().await;
        // No fallible operation or await after registration starts: cancellation
        // cannot leave a partially attached batch or detach pending tasks.
        for feed in pending.feeds.drain(..) {
            exchange
                .state
                .engine
                .register_market(feed.market.clone(), None);
            self.handles
                .push(spawn_live_replay(self.exchange.clone(), feed));
        }
        self.handles.append(&mut pending.handles);
        self.live_markets = markets;
        Ok(())
    }

    async fn boot(
        http_port: u16,
        ws_port: u16,
        config: Option<ExchangeConfig>,
        mut pending: PendingSources,
        deterministic_id: Option<u64>,
    ) -> Result<Self> {
        let mut live_markets = HashSet::new();
        for feed in &pending.feeds {
            ensure!(
                live_markets.insert(feed.market.clone()),
                "duplicate live feed: {}",
                feed.market
            );
        }
        let latency_config: Arc<RwLock<LatencyConfig>> = Default::default();

        let (exchange, events_rx) =
            if let Some(path) = config.as_ref().and_then(|c| c.persistence_path.clone()) {
                if std::path::Path::new(&path).exists() {
                    Exchange::load_from_file(&path, latency_config.clone())?
                } else if let Some(seed_id) = deterministic_id {
                    Exchange::new_deterministic(latency_config.clone(), seed_id)
                } else {
                    Exchange::new(latency_config.clone())
                }
            } else if let Some(seed_id) = deterministic_id {
                Exchange::new_deterministic(latency_config.clone(), seed_id)
            } else {
                Exchange::new(latency_config.clone())
            };

        let exchange = Arc::new(RwLock::new(exchange));
        if let Some(config) = &config {
            anyhow::ensure!(
                config.fees.maker >= rust_decimal::Decimal::ZERO
                    && config.fees.taker >= rust_decimal::Decimal::ZERO,
                "fees must be non-negative"
            );
            exchange.write().await.state.fees = config.fees.clone();
        }

        let risk_overrides = config
            .as_ref()
            .map(|c| c.risk_overrides.clone())
            .unwrap_or_default();
        let liquidation_check_interval = config
            .as_ref()
            .map(|c| c.liquidation_check_interval)
            .unwrap_or_else(|| Duration::from_millis(1000));
        let funding_settlement_interval = config
            .as_ref()
            .map(|c| c.funding_settlement_interval)
            .unwrap_or_else(|| Duration::from_secs(3600));

        // Pre-register every live-feed market in the engine's book
        // registry BEFORE the HTTP server starts serving `/markets`.
        // Otherwise downstream readers (e.g. rengine trader) race the
        // first L2 snapshot arrival from upstream and end up with a
        // mapping that's missing whatever market hadn't ticked yet.
        // Empty books are fine — subsequent snapshot events populate
        // them via the live-replay loop.
        //
        // Risk overrides from the config also flow in here — markets not
        // listed inherit `MarketRisk::default()`. Doing this before the WS
        // server starts keeps the risk gate consistent from tick zero.
        {
            let mut ex = exchange.write().await;
            for feed in &pending.feeds {
                let risk = risk_overrides.get(&feed.market).cloned();
                ex.state.engine.register_market(feed.market.clone(), risk);
            }
            for (market, risk) in &risk_overrides {
                ex.state
                    .engine
                    .register_market(market.clone(), Some(risk.clone()));
            }
        }

        let persistence_path = config.and_then(|c| c.persistence_path);

        let mut mock = Self {
            exchange: exchange.clone(),
            handles: Vec::new(),
            live_markets,
            stopped: false,
            persistence_path,
            reconnection_tx: None,
            latency_config: latency_config.clone(),
        };

        mock.start(events_rx, http_port, ws_port, latency_config)
            .await;

        let liquidation_handle = tokio::spawn(periodic_liquidation_task(
            exchange.clone(),
            liquidation_check_interval,
        ));
        mock.handles.push(liquidation_handle);

        if !funding_settlement_interval.is_zero() {
            let funding_handle = tokio::spawn(periodic_funding_task(
                exchange.clone(),
                funding_settlement_interval,
            ));
            mock.handles.push(funding_handle);
        }

        for feed in pending.feeds.drain(..) {
            let handle = spawn_live_replay(exchange.clone(), feed);
            mock.handles.push(handle);
        }
        mock.handles.append(&mut pending.handles);

        info!("MockExchange started on http: {http_port} and ws: {ws_port}");

        Ok(mock)
    }

    async fn start(
        &mut self,
        receiver: EventReceiver,
        http_port: u16,
        ws_port: u16,
        latency_config: Arc<RwLock<LatencyConfig>>,
    ) {
        let (tx, rx) = unbounded_channel();
        self.reconnection_tx = Some(tx.clone());

        let ws_handle = tokio::spawn(WsServer::run(self.exchange.clone(), receiver, ws_port, rx));
        self.handles.push(ws_handle);

        let http_handle = tokio::spawn(HttpServer::run(
            self.exchange.clone(),
            http_port,
            tx,
            latency_config,
        ));
        self.handles.push(http_handle);
    }

    pub async fn stop(&mut self) {
        self.stopped = true;
        for handle in &self.handles {
            handle.abort();
        }

        for handle in self.handles.drain(..) {
            let _ = handle.await;
        }
        if let Some(path) = &self.persistence_path {
            if let Err(err) = self.exchange.write().await.save_to_file(path) {
                error!("couldn't save to file {err:?}");
            }
        }
    }

    pub fn trigger_ws_disconnection(&self) {
        if let Some(tx) = &self.reconnection_tx {
            if let Err(err) = tx.send(()) {
                warn!("couldn't trigger disconnection {err:?}");
            }
        }
    }

    pub async fn update_latency(&self, latency_config: LatencyConfig) {
        let mut config = self.latency_config.write().await;
        *config = latency_config;
    }
}

impl Drop for MockExchange {
    fn drop(&mut self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}
