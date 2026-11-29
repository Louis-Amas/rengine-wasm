use crate::ws::{Message, Outgoing, Subscription, WsClient, WS_URL};
use alloy::primitives::Address;
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    iter,
    sync::{atomic::AtomicU64, Arc},
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc},
    task::JoinHandle,
};
use tracing::{error, warn};

pub(crate) struct WsHandle {
    pub(crate) outgoing_tx: mpsc::UnboundedSender<Outgoing>,
    pub(crate) incoming_rx: broadcast::Receiver<Arc<Message>>,
    pub(crate) reconnect_rx: broadcast::Receiver<()>,
    pub(crate) reconnect_tx: broadcast::Sender<()>,
    pub(crate) ws_id: Arc<AtomicU64>,
}

struct WsConnection {
    outgoing_tx: mpsc::UnboundedSender<Outgoing>,
    incoming_bcast: broadcast::Sender<Arc<Message>>,
    reconnect_bcast: broadcast::Sender<()>,
    ws_id: Arc<AtomicU64>,
    subscribed_dexes: HashSet<Option<String>>,
    handles: Vec<JoinHandle<Result<()>>>,
}

pub struct HyperliquidWsHub {
    connections: HashMap<Address, WsConnection>,
    idle_timeout: Duration,
    ws_url: String,
}

impl Default for HyperliquidWsHub {
    fn default() -> Self {
        Self::new()
    }
}

impl HyperliquidWsHub {
    pub fn new() -> Self {
        Self {
            connections: HashMap::new(),
            idle_timeout: Duration::from_secs(30),
            ws_url: WS_URL.to_string(),
        }
    }

    pub fn with_url(mut self, ws_url: String) -> Self {
        self.ws_url = ws_url;
        self
    }

    pub const fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    pub(crate) fn register(&mut self, addr: Address, hip3_dexes: &[String]) -> WsHandle {
        let requested: HashSet<Option<String>> = iter::once(None)
            .chain(hip3_dexes.iter().map(|d| Some(d.clone())))
            .collect();

        if let Some(conn) = self.connections.get_mut(&addr) {
            for dex in &requested {
                if !conn.subscribed_dexes.contains(dex) {
                    warn!(
                        ?addr,
                        ?dex,
                        "hyperliquid hub: new dex requested for existing connection; \
                         dynamic Subscribe is not supported, ignoring"
                    );
                }
            }
            return WsHandle {
                outgoing_tx: conn.outgoing_tx.clone(),
                incoming_rx: conn.incoming_bcast.subscribe(),
                reconnect_rx: conn.reconnect_bcast.subscribe(),
                reconnect_tx: conn.reconnect_bcast.clone(),
                ws_id: conn.ws_id.clone(),
            };
        }

        let (outgoing_tx, outgoing_rx) = mpsc::unbounded_channel::<Outgoing>();
        let (incoming_tx, incoming_rx_raw) = mpsc::unbounded_channel::<Message>();
        let (incoming_bcast, _) = broadcast::channel::<Arc<Message>>(1024);
        let (reconnect_bcast, _) = broadcast::channel::<()>(16);
        let ws_id: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));

        let mut subs: Vec<Subscription> = Vec::with_capacity(requested.len() * 2);
        for dex in &requested {
            subs.push(Subscription::UserEvents {
                user: addr,
                dex: dex.clone(),
            });
            subs.push(Subscription::OrderUpdates {
                user: addr,
                dex: dex.clone(),
            });
        }

        let ws_client = WsClient::new_with_url(
            subs,
            reconnect_bcast.clone(),
            incoming_tx,
            outgoing_rx,
            self.idle_timeout,
            self.ws_url.clone(),
        );
        let ws_handle = tokio::spawn(ws_client.run());

        let fanout_bcast = incoming_bcast.clone();
        let fanout_handle = tokio::spawn(fanout_task(incoming_rx_raw, fanout_bcast));

        let handle = WsHandle {
            outgoing_tx: outgoing_tx.clone(),
            incoming_rx: incoming_bcast.subscribe(),
            reconnect_rx: reconnect_bcast.subscribe(),
            reconnect_tx: reconnect_bcast.clone(),
            ws_id: ws_id.clone(),
        };

        self.connections.insert(
            addr,
            WsConnection {
                outgoing_tx,
                incoming_bcast,
                reconnect_bcast,
                ws_id,
                subscribed_dexes: requested,
                handles: vec![ws_handle, fanout_handle],
            },
        );

        handle
    }

    pub fn take_handles(&mut self) -> Vec<JoinHandle<Result<()>>> {
        let mut out = Vec::new();
        for conn in self.connections.values_mut() {
            out.append(&mut conn.handles);
        }
        out
    }
}

async fn fanout_task(
    mut incoming_rx: mpsc::UnboundedReceiver<Message>,
    incoming_bcast: broadcast::Sender<Arc<Message>>,
) -> Result<()> {
    while let Some(msg) = incoming_rx.recv().await {
        let _ = incoming_bcast.send(Arc::new(msg));
    }
    error!("[hyperliquid hub] fanout task exited");
    Ok(())
}
