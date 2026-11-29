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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ws::Message;
    use alloy::primitives::address;
    use futures::{SinkExt, StreamExt};
    use std::sync::atomic::Ordering;
    use tokio::{
        net::TcpListener,
        sync::oneshot as tokio_oneshot,
        time::{timeout, Duration as TokioDuration},
    };
    use tokio_tungstenite::{accept_async, tungstenite::Message as WsMessage};

    // why: binds a localhost port; ignored by default so CI noise stays low
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn shared_ws_per_trading_address() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr_local = listener.local_addr().expect("local_addr");
        let ws_url = format!("ws://{addr_local}");

        let (accepted_tx, mut accepted_rx) = mpsc::unbounded_channel::<()>();
        let (subs_tx, mut subs_rx) = mpsc::unbounded_channel::<String>();
        let (server_send_tx, mut server_send_rx) = mpsc::unbounded_channel::<String>();
        let (shutdown_tx, mut shutdown_rx) = tokio_oneshot::channel::<()>();

        tokio::spawn(async move {
            tokio::select! {
                _ = &mut shutdown_rx => {}
                accept_res = listener.accept() => {
                    let (stream, _) = accept_res.expect("accept");
                    accepted_tx.send(()).ok();
                    let ws = accept_async(stream).await.expect("ws accept");
                    let (mut writer, mut reader) = ws.split();

                    let writer_task = tokio::spawn(async move {
                        while let Some(msg) = server_send_rx.recv().await {
                            if writer.send(WsMessage::Text(msg)).await.is_err() {
                                break;
                            }
                        }
                    });

                    while let Some(Ok(msg)) = reader.next().await {
                        if let WsMessage::Text(t) = msg {
                            let s = t.as_str();
                            if s.contains("\"method\":\"subscribe\"") {
                                let _ = subs_tx.send(s.to_owned());
                            }
                        }
                    }
                    drop(writer_task);
                }
            }
        });

        let trading_addr = address!("0xcce1000000000000000000000000000000000001");

        let mut hub = HyperliquidWsHub::new()
            .with_url(ws_url.clone())
            .with_idle_timeout(TokioDuration::from_secs(30));

        let mut handle_a = hub.register(trading_addr, &["foo".to_string()]);
        let mut handle_b = hub.register(trading_addr, &["foo".to_string()]);

        // Only one TCP connection should be accepted.
        timeout(TokioDuration::from_secs(3), accepted_rx.recv())
            .await
            .expect("first connection")
            .expect("first connection signal");
        assert!(
            timeout(TokioDuration::from_millis(500), accepted_rx.recv())
                .await
                .is_err(),
            "second connection should NOT happen — hub must share the ws"
        );

        // Server received the union of Subscribe messages once: 4 expected
        // (UserEvents + OrderUpdates) x (None + Some("foo")).
        let mut collected = Vec::new();
        for _ in 0..4 {
            let s = timeout(TokioDuration::from_secs(2), subs_rx.recv())
                .await
                .expect("subscribe msg")
                .expect("subscribe msg available");
            collected.push(s);
        }
        assert!(timeout(TokioDuration::from_millis(300), subs_rx.recv())
            .await
            .is_err());

        // Sanity: ensure the expected channel names show up at least once each.
        let joined = collected.join(",");
        assert!(joined.contains("userEvents"), "missing userEvents sub");
        assert!(joined.contains("orderUpdates"), "missing orderUpdates sub");
        assert!(joined.contains("\"dex\":\"foo\""), "missing hip3 dex sub");

        // Send a synthetic userEvents fills=empty (parseable) — both handles must see it.
        let user_msg = r#"{"channel":"user","data":{"fills":[]}}"#.to_string();
        server_send_tx.send(user_msg).expect("send user_msg");

        let recv_a = timeout(TokioDuration::from_secs(2), handle_a.incoming_rx.recv())
            .await
            .expect("handle_a recv")
            .expect("handle_a msg");
        let recv_b = timeout(TokioDuration::from_secs(2), handle_b.incoming_rx.recv())
            .await
            .expect("handle_b recv")
            .expect("handle_b msg");
        assert!(matches!(&*recv_a, Message::User(_)));
        assert!(matches!(&*recv_b, Message::User(_)));

        let id = handle_a.ws_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = tokio_oneshot::channel();
        handle_a
            .outgoing_tx
            .send(Outgoing::Post {
                id,
                request: crate::ws::PostRequest {
                    request_type: crate::ws::RequestType::Action,
                    payload: crate::ws::Payload {
                        action: crate::execution::Actions::Cancel(crate::execution::BulkCancel {
                            cancels: vec![],
                        }),
                        nonce: 1,
                        signature: crate::execution::Signature {
                            r: alloy::primitives::U256::ZERO,
                            s: alloy::primitives::U256::ZERO,
                            v: 27,
                        },
                    },
                },
                reply: reply_tx,
                not_after: tokio::time::Instant::now() + TokioDuration::from_secs(5),
            })
            .expect("send outgoing post");

        let post_msg = format!(
            r#"{{"channel":"post","data":{{"id":{id},"response":{{"type":"action","payload":{{"status":"ok","response":{{"type":"cancel","data":{{"statuses":["success"]}}}}}}}}}}}}"#
        );
        server_send_tx.send(post_msg).expect("send post_msg");

        let reply = timeout(TokioDuration::from_secs(2), reply_rx)
            .await
            .expect("post reply timed out")
            .expect("post reply sender dropped");
        assert!(matches!(reply, crate::ws::PostReply::Cancel(_)));

        let _ = shutdown_tx.send(());
    }
}
