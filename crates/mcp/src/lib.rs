mod tools;

use anyhow::Result;
use parking_lot::{Mutex, RwLock};
use rengine_core::{
    EvmReaders, LiveEvent, StrategiesHandler, TransformersHandler, VenueConfigurator,
};
use rengine_interfaces::db::TradesRepository;
use rengine_types::{ExecutionRequest, State};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use std::{collections::VecDeque, net::SocketAddr, sync::Arc};
use tokio::{
    net::TcpListener,
    sync::{broadcast, mpsc::UnboundedSender},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::info;


const RECENT_EVENTS_CAPACITY: usize = 256;

#[derive(Clone)]
pub struct McpState {
    pub(crate) strategies_handler: StrategiesHandler,
    pub(crate) transformers_handler: TransformersHandler,
    pub(crate) evm_readers: EvmReaders,
    pub(crate) state: Arc<RwLock<State>>,
    pub(crate) external_requests_tx: UnboundedSender<ExecutionRequest>,
    pub(crate) venue_configurator: VenueConfigurator,


    pub(crate) trades_repo: Arc<dyn TradesRepository>,
    pub(crate) wasm_builder_url: Option<String>,
    pub(crate) http_client: reqwest::Client,


    pub(crate) recent_events: Arc<Mutex<VecDeque<LiveEvent>>>,
    pub(crate) events_tx: broadcast::Sender<LiveEvent>,
}

impl McpState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        strategies_handler: StrategiesHandler,
        transformers_handler: TransformersHandler,
        evm_readers: EvmReaders,
        state: Arc<RwLock<State>>,
        external_requests_tx: UnboundedSender<ExecutionRequest>,
        venue_configurator: VenueConfigurator,
        trades_repo: Arc<dyn TradesRepository>,
        wasm_builder_url: Option<String>,
        events_tx: broadcast::Sender<LiveEvent>,
    ) -> Self {
        Self {
            strategies_handler,
            transformers_handler,
            evm_readers,
            state,
            external_requests_tx,
            venue_configurator,
            trades_repo,
            wasm_builder_url,
            http_client: reqwest::Client::new(),
            recent_events: Arc::new(Mutex::new(VecDeque::with_capacity(RECENT_EVENTS_CAPACITY))),
            events_tx,
        }
    }
}

pub async fn spawn_mcp_server(
    state: McpState,
    addr: SocketAddr,
    cancellation_token: CancellationToken,
) -> Result<JoinHandle<Result<()>>> {
    info!("starting MCP server on {addr}");


    let buffer = state.recent_events.clone();
    let mut rx = state.events_tx.subscribe();
    let drain_ct = cancellation_token.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = drain_ct.cancelled() => break,
                res = rx.recv() => match res {
                    Ok(event) => {
                        let mut buf = buffer.lock();
                        if buf.len() == RECENT_EVENTS_CAPACITY {
                            buf.pop_front();
                        }
                        buf.push_back(event);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
    });

    let config =
        StreamableHttpServerConfig::default().with_cancellation_token(cancellation_token.clone());

    let service = StreamableHttpService::new(
        move || Ok(state.clone()),
        LocalSessionManager::default().into(),
        config,
    );

    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = TcpListener::bind(addr).await?;

    let handle = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                cancellation_token.cancelled().await;
            })
            .await
            .map_err(|e| anyhow::anyhow!("MCP server error: {e}"))
    });

    Ok(handle)
}
