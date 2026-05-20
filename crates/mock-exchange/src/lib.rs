//! In-process mock exchange supporting spot and perp markets, with HTTP and
//! WebSocket APIs suitable for integration tests.

pub mod client;
pub mod engine;
pub mod exchange;
pub mod http;
pub mod live_replay;
#[macro_use]
pub mod macros;
pub mod types;
pub mod utils;
pub mod ws;

use crate::exchange::Exchange;
use anyhow::Result;
use http::HttpServer;
use live_replay::{spawn_live_replay, LiveBookFeed, LiveBookSource};
use std::sync::Arc;
use tokio::{
    sync::{
        mpsc::{unbounded_channel, UnboundedSender},
        RwLock,
    },
    task::JoinHandle,
};
use tracing::{error, info, warn};
use types::{EventReceiver, ExchangeConfig, LatencyConfig};
use ws::WsServer;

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
    persistence_path: Option<String>,
    reconnection_tx: Option<UnboundedSender<()>>,
    latency_config: Arc<RwLock<LatencyConfig>>,
}

impl MockExchange {
    pub async fn new(http_port: u16, ws_port: u16, config: Option<ExchangeConfig>) -> Result<Self> {
        Self::new_with_live_feeds(http_port, ws_port, config, Vec::new()).await
    }

    /// Same as [`MockExchange::new`] but attaches a set of pre-constructed
    /// [`LiveBookFeed`]s. The mock owns each replay task and aborts them on
    /// [`stop`](Self::stop). Use this when you already have the feed channels
    /// on hand — otherwise prefer [`new_with_sources`](Self::new_with_sources),
    /// which lets each source decide how to produce them.
    pub async fn new_with_live_feeds(
        http_port: u16,
        ws_port: u16,
        config: Option<ExchangeConfig>,
        live_feeds: Vec<LiveBookFeed>,
    ) -> Result<Self> {
        Self::boot(http_port, ws_port, config, live_feeds, Vec::new()).await
    }

    /// Preferred entry point for live replay: accepts one or more
    /// [`LiveBookSource`]s, each of which connects to its venue and produces
    /// per-market feeds. Background tasks spawned by every source (WS loops,
    /// reconnect handlers) are held alongside the replay handles and aborted
    /// on [`stop`](Self::stop).
    pub async fn new_with_sources(
        http_port: u16,
        ws_port: u16,
        config: Option<ExchangeConfig>,
        sources: Vec<Box<dyn LiveBookSource>>,
    ) -> Result<Self> {
        let mut feeds = Vec::new();
        let mut source_handles = Vec::new();
        for source in sources {
            let connection = source.connect().await?;
            feeds.extend(connection.feeds);
            source_handles.extend(connection.handles);
        }
        Self::boot(http_port, ws_port, config, feeds, source_handles).await
    }

    async fn boot(
        http_port: u16,
        ws_port: u16,
        config: Option<ExchangeConfig>,
        live_feeds: Vec<LiveBookFeed>,
        source_handles: Vec<JoinHandle<Result<()>>>,
    ) -> Result<Self> {
        let latency_config: Arc<RwLock<LatencyConfig>> = Default::default();

        let (exchange, events_rx) =
            if let Some(path) = config.as_ref().and_then(|c| c.persistence_path.clone()) {
                Exchange::load_from_file(&path, latency_config.clone())
                    .unwrap_or_else(|_| Exchange::new(latency_config.clone()))
            } else {
                Exchange::new(latency_config.clone())
            };

        let exchange = Arc::new(RwLock::new(exchange));

        // Pre-register every live-feed market in the engine's book
        // registry BEFORE the HTTP server starts serving `/markets`.
        // Otherwise downstream readers (e.g. rengine trader) race the
        // first L2 snapshot arrival from upstream and end up with a
        // mapping that's missing whatever market hadn't ticked yet.
        // Empty books are fine — subsequent snapshot events populate
        // them via the live-replay loop.
        {
            let mut ex = exchange.write().await;
            for feed in &live_feeds {
                ex.state.engine.register_market(feed.market.clone());
            }
        }

        let persistence_path = config.and_then(|c| c.persistence_path);

        let mut mock = Self {
            exchange: exchange.clone(),
            handles: Vec::new(),
            persistence_path,
            reconnection_tx: None,
            latency_config: latency_config.clone(),
        };

        mock.start(events_rx, http_port, ws_port, latency_config)
            .await;

        for feed in live_feeds {
            let handle = spawn_live_replay(exchange.clone(), feed);
            mock.handles.push(handle);
        }
        mock.handles.extend(source_handles);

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
        for handle in &self.handles {
            handle.abort();
        }

        self.handles.clear();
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
