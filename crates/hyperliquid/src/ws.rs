use crate::{
    execution::{Actions, Signature},
    types::{HyperliquidTrades, L2Book, OrderUpdates, User},
};
use alloy::primitives::Address;
use anyhow::{anyhow, Result};
use futures::{SinkExt, StreamExt};
use rengine_types::{
    BulkCancelResult, BulkCancelStatus, BulkModifyResult, BulkModifyStatus, BulkPostResult,
    BulkPostStatus, Instrument, OrderInfo, OrderReference, OrderbookResults, Symbol,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{self, time::Duration};
use tokio::{
    select,
    sync::{broadcast, mpsc},
    time,
    time::{sleep, Instant as InstantTokio},
};
use tokio_tungstenite::{connect_async, tungstenite::Message as WsMessage};
use tracing::{debug, error, info, warn};

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
#[serde(rename_all = "camelCase")]
pub(crate) enum Subscription {
    // AllMids,
    Trades {
        coin: Symbol,
    },
    L2Book {
        coin: Symbol,
    },
    UserEvents {
        user: Address,
        /// HIP-3 builder-deployed dexes emit user events on their own
        /// channel. `None` subscribes the canonical dex. Flattens out of
        /// the JSON when absent so canonical subscriptions stay unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    // UserFills { user: Address },
    // Candle { coin: String, interval: String },
    OrderUpdates {
        user: Address,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    // UserFundings { user: Address },
    // UserNonFundingLedgerUpdates { user: Address },
    // Notification { user: Address },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RequestType {
    #[serde(rename = "action")]
    Action,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PostRequest {
    #[serde(rename = "type")]
    pub request_type: RequestType,
    pub payload: Payload,
}

#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct Payload {
    pub action: Actions,
    pub nonce: u64,
    pub signature: Signature,
    // pub vaultAddress: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "method", rename_all = "lowercase")]
pub(crate) enum WsHyperliquidMessage {
    Ping,
    Subscribe { subscription: Subscription },
    Post { id: u64, request: PostRequest },
}

#[derive(Deserialize, Clone, Debug)]
pub(crate) struct PostData {
    pub(crate) data: PostResponseWrapper,
}

#[derive(Deserialize, Clone, Debug)]
pub(crate) struct PostResponseWrapper {
    pub(crate) id: u64,
    pub(crate) response: PostResponse,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum PostResponse {
    Action { payload: ActionPayload },
}

#[derive(Deserialize, Clone, Debug)]
pub(crate) struct ActionPayload {
    pub response: ActionResponse,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) enum OrderDataStatus {
    WaitingForFill,
    WaitingForTrigger,
    Error(String),
    Resting(RestingOrder),
    Filled(FilledOrder),
}

impl From<OrderDataStatus> for BulkPostStatus {
    fn from(value: OrderDataStatus) -> Self {
        match value {
            OrderDataStatus::Filled(order) => Self::Filled {
                order_id: order.oid.to_string(),
                size: order.total_sz,
                average_price: order.avg_px,
            },
            OrderDataStatus::Resting(order) => Self::Resting {
                order_id: order.oid.to_string(),
            },
            OrderDataStatus::Error(err_msg) => Self::Error(err_msg),
            _ => Self::Error("Unknown".to_string()),
        }
    }
}

#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CancelDataStatus {
    Success,
    Error(String),
}

impl From<CancelDataStatus> for BulkCancelStatus {
    fn from(value: CancelDataStatus) -> Self {
        match value {
            CancelDataStatus::Success => Self::Success,
            // Hyperliquid lumps "never placed", "already canceled", and "filled"
            // into one error string. None of those should leave a ghost order
            // sitting in local open_orders — map to `Gone` so the engine cleans up.
            CancelDataStatus::Error(err) if err.contains("already canceled, or filled") => {
                Self::Gone
            }
            CancelDataStatus::Error(err) => Self::Error(err),
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct ExchangeDataStatuses<T> {
    pub(crate) statuses: Vec<T>,
}

impl ExchangeDataStatuses<OrderDataStatus> {
    pub(crate) fn bulk_post_results(
        self,
        orders: Vec<(Instrument, OrderInfo)>,
    ) -> OrderbookResults {
        let stats = self.statuses.into_iter().map(BulkPostStatus::from);
        let paired: Vec<_> = orders
            .into_iter()
            .zip(stats)
            .map(|((instrument, order), status)| BulkPostResult {
                instrument,
                order,
                status,
            })
            .collect();
        OrderbookResults::BulkPost(paired)
    }

    pub(crate) fn bulk_modify_results(
        self,
        modifies: Vec<(Instrument, OrderReference, OrderInfo)>,
    ) -> OrderbookResults {
        let stats = self.statuses.into_iter().map(BulkModifyStatus::from);
        let paired: Vec<_> = modifies
            .into_iter()
            .zip(stats)
            .map(|((instrument, order_id, order), status)| BulkModifyResult {
                instrument,
                order_id,
                order,
                status,
            })
            .collect();
        OrderbookResults::BulkModify(paired)
    }
}

impl ExchangeDataStatuses<CancelDataStatus> {
    pub(crate) fn bulk_cancel_results(
        self,
        cancels: Vec<(Instrument, OrderReference)>,
    ) -> OrderbookResults {
        let stats = self.statuses.into_iter().map(BulkCancelStatus::from);
        let paired: Vec<_> = cancels
            .into_iter()
            .zip(stats)
            .map(|((instrument, order_ref), status)| BulkCancelResult {
                instrument,
                order_id: order_ref,
                status,
            })
            .collect();
        OrderbookResults::BulkCancel(paired)
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum ActionResponse {
    Cancel {
        data: ExchangeDataStatuses<CancelDataStatus>,
    },
    Order {
        data: ExchangeDataStatuses<OrderDataStatus>,
    },
    BatchModify {
        data: ExchangeDataStatuses<OrderDataStatus>,
    },
}

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct RestingOrder {
    pub(crate) oid: u64,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FilledOrder {
    pub(crate) total_sz: Decimal,
    pub(crate) avg_px: Decimal,
    pub(crate) oid: u64,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "channel")]
#[serde(rename_all = "camelCase")]
pub(crate) enum Message {
    NoData,
    Post(PostData),
    SubscriptionResponse,
    Error {
        data: String,
    },
    // AllMids(AllMids),
    Trades(HyperliquidTrades),
    L2Book(L2Book),
    User(User),
    // UserFills(UserFills),
    // Candle(Candle),
    // SubscriptionResponse,
    OrderUpdates(OrderUpdates),
    // UserFundings(UserFundings),
    // UserNonFundingLedgerUpdates(UserNonFundingLedgerUpdates),
    // Notification(Notification),
    Pong,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone)]
pub(crate) enum PostReply {
    Order(ExchangeDataStatuses<OrderDataStatus>),
    Cancel(ExchangeDataStatuses<CancelDataStatus>),
    BatchModify(ExchangeDataStatuses<OrderDataStatus>),
}

impl PostReply {
    pub(crate) fn from_post(data: PostData) -> Self {
        let PostResponse::Action { payload } = data.data.response;
        match payload.response {
            ActionResponse::Order { data } => Self::Order(data),
            ActionResponse::Cancel { data } => Self::Cancel(data),
            ActionResponse::BatchModify { data } => Self::BatchModify(data),
        }
    }
}

// why: kept as a placeholder type — the outgoing channel still threads
// Option<ExtraData> for backward compatibility with the public WsClient
// usage, but the private path no longer populates it (replies are routed
// via pending_posts instead).
#[derive(Debug)]
pub(crate) enum ExtraData {}

pub(crate) const WS_URL: &str = "wss://api.hyperliquid.xyz/ws";

pub(crate) struct WsClient {
    subscriptions: Vec<Subscription>,
    reconnect_signal_tx: broadcast::Sender<()>,
    incoming_message_sender: mpsc::UnboundedSender<(Message, Option<ExtraData>)>,
    outcoming_message_receiver: mpsc::UnboundedReceiver<(WsHyperliquidMessage, Option<ExtraData>)>,
    idle_timeout: Duration,
    ws_url: String,
}

impl WsClient {
    pub(crate) fn new(
        subscriptions: Vec<Subscription>,
        reconnect_signal_tx: broadcast::Sender<()>,
        incoming_message_sender: mpsc::UnboundedSender<(Message, Option<ExtraData>)>,
        outcoming_message_receiver: mpsc::UnboundedReceiver<(
            WsHyperliquidMessage,
            Option<ExtraData>,
        )>,
        idle_timeout: Duration,
    ) -> Self {
        Self::new_with_url(
            subscriptions,
            reconnect_signal_tx,
            incoming_message_sender,
            outcoming_message_receiver,
            idle_timeout,
            WS_URL.to_string(),
        )
    }

    pub(crate) const fn new_with_url(
        subscriptions: Vec<Subscription>,
        reconnect_signal_tx: broadcast::Sender<()>,
        incoming_message_sender: mpsc::UnboundedSender<(Message, Option<ExtraData>)>,
        outcoming_message_receiver: mpsc::UnboundedReceiver<(
            WsHyperliquidMessage,
            Option<ExtraData>,
        )>,
        idle_timeout: Duration,
        ws_url: String,
    ) -> Self {
        Self {
            subscriptions,
            reconnect_signal_tx,
            incoming_message_sender,
            outcoming_message_receiver,
            idle_timeout,
            ws_url,
        }
    }

    pub(crate) async fn run(mut self) -> Result<()> {
        let subs_msgs: Vec<String> = self
            .subscriptions
            .into_iter()
            .map(|sub| {
                let msg = WsHyperliquidMessage::Subscribe { subscription: sub };
                serde_json::to_string(&msg)
            })
            .collect::<Result<_, _>>()
            .map_err(|err| anyhow!(err))?;

        let ping_msg = serde_json::to_string(&WsHyperliquidMessage::Ping)?;
        loop {
            info!("[hyperliquid] try to connect to stream");
            if let Err(err) = self.reconnect_signal_tx.send(()) {
                error!(
                    "[hyperliquid] catastrophic failure couldn't send reconnection signal, {err:?}"
                );
            }
            let (mut stream, _) = match connect_async(&self.ws_url).await {
                Ok(stream) => stream,
                Err(err) => {
                    error!("couldn't connect to hyperliquid stream {err:?}");
                    time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };

            info!("[hyperliquid] connected stream");
            for msg in &subs_msgs {
                if let Err(err) = stream.send(WsMessage::text(msg)).await {
                    warn!("couldn't send ws message {err:?}");
                }
            }
            info!("[hyperliquid] subscribed to all channel");

            let mut ticker = time::interval(Duration::from_secs(10));

            let mut idle_timer = Box::pin(sleep(self.idle_timeout));

            loop {
                select! {
                    _ = &mut idle_timer => {
                        warn!("[hyperliquid] no message received for {:?}, reconnecting...", self.idle_timeout);
                        break;
                    }
                    received = stream.next() => {
                        let msg = match received {
                            Some(Ok(msg)) => msg,
                            Some(Err(err)) => {
                                warn!("[hyperliquid] websocket read failed: {err:?}, reconnecting...");
                                break;
                            }
                            None => {
                                info!("[hyperliquid] websocket stream ended, reconnecting...");
                                break;
                            }
                        };
                        match msg {
                            WsMessage::Text(msg) => {
                                let parsed = match serde_json::from_str::<Message>(&msg) {
                                    Ok(msg) => msg,
                                    Err(err) => {
                                        warn!("[hyperliquid] couldn't parse msg {msg} {err:?}");
                                        continue;
                                    }
                                };
                                idle_timer.as_mut().reset(InstantTokio::now() + self.idle_timeout);


                                match &parsed {
                                    Message::Unknown => {
                                        warn!("[hyperliquid] unknown channel msg {msg}");
                                        continue;
                                    }
                                    Message::Error { data } => {
                                        if data.starts_with("Already subscribed") {
                                            debug!("[hyperliquid] {data}");
                                        } else {
                                            warn!("[hyperliquid] ws error {data}");
                                        }
                                        continue;
                                    }
                                    _ => {}
                                }

                                if let Err(err) = self.incoming_message_sender.send((parsed, None)) {
                                    error!("[hyperliquid] catastrophic error sending message {err:?}");
                                }
                            }
                            WsMessage::Close(frame) => {
                                info!("[hyperliquid] websocket closed: {frame:?}, reconnecting...");
                                // Tungstenite queues the close reply when reading the frame.
                                if let Err(err) = stream.flush().await {
                                    warn!("[hyperliquid] couldn't flush close reply: {err:?}");
                                }
                                break;
                            }
                            WsMessage::Ping(_) => {
                                // Flush tungstenite's automatic Pong without sending a duplicate.
                                if let Err(err) = stream.flush().await {
                                    warn!("[hyperliquid] couldn't flush pong: {err:?}, reconnecting...");
                                    break;
                                }
                            }
                            WsMessage::Pong(_) => {}
                            WsMessage::Binary(_) | WsMessage::Frame(_) => {
                                warn!("[hyperliquid] ignoring unexpected non-text websocket data");
                            }
                        }
                    },
                    Some((original_msg, _)) = self.outcoming_message_receiver.recv() => {
                        let Ok(msg) = serde_json::to_string(&original_msg) else {
                            warn!("[hyperliquid] couldn't serialize msg {original_msg:?}");
                            continue;
                        };

                        if let Err(err) = stream.send(WsMessage::Text(msg)).await {
                            warn!("[hyperliquid] couldn't send ws message {err:?}");
                        }
                    }
                    _ = ticker.tick() => {
                        if let Err(err) = stream.send(WsMessage::Text(ping_msg.clone())).await {
                            error!("[hyperliquid] failed to send ping: {err:?}");
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::{Message, Subscription};
    use crate::ws::{
        ActionResponse, CancelDataStatus, OrderDataStatus, PostResponse, WsHyperliquidMessage,
    };
    use alloy::primitives::address;

    async fn assert_prompt_reconnect(clean_close: bool) {
        use super::WsClient;
        use futures::{SinkExt, StreamExt};
        use std::time::Duration;
        use tokio::{
            net::TcpListener,
            sync::{broadcast, mpsc},
            time::timeout,
        };
        use tokio_tungstenite::{accept_async, tungstenite::Message as WsMessage};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (reconnect_tx, mut reconnect_rx) = broadcast::channel(8);
        let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel();
        let (_outgoing_tx, outgoing_rx) = mpsc::unbounded_channel();
        let client = WsClient::new_with_url(
            vec![Subscription::L2Book { coin: "ETH".into() }],
            reconnect_tx,
            incoming_tx,
            outgoing_rx,
            Duration::from_secs(60),
            format!("ws://{}", listener.local_addr().unwrap()),
        );
        let task = tokio::spawn(client.run());
        let result = timeout(Duration::from_secs(3), async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = accept_async(socket).await.unwrap();
            reconnect_rx.recv().await.unwrap();
            let subscription = peer.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(subscription.to_text().unwrap()).unwrap(),
                serde_json::json!({"method": "subscribe", "subscription": {"type": "l2Book", "coin": "ETH"}}),
            );
            // Consume the immediate first tick: the next heartbeat is ten seconds away.
            let ping = peer.next().await.unwrap().unwrap();
            assert_eq!(ping.to_text().unwrap(), r#"{"method":"ping"}"#);

            // Control frames must not trigger reconnects, and Ping must be answered.
            peer.send(WsMessage::Pong(vec![1])).await.unwrap();
            peer.send(WsMessage::Ping(vec![2, 3])).await.unwrap();
            assert_eq!(peer.next().await.unwrap().unwrap(), WsMessage::Pong(vec![2, 3]));
            assert!(reconnect_rx.try_recv().is_err());

            let closing_peer = if clean_close {
                peer.close(None).await.unwrap();
                // Keep TCP open so reconnect cannot be attributed to a later read error.
                Some(peer)
            } else {
                drop(peer);
                None
            };

            // Reconnect and replay subscriptions well before the heartbeat/idle deadline.
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = accept_async(socket).await.unwrap();
            reconnect_rx.recv().await.unwrap();
            assert_eq!(peer.next().await.unwrap().unwrap(), subscription);
            peer.send(WsMessage::Text(r#"{"channel":"pong"}"#.into())).await.unwrap();
            assert!(matches!(incoming_rx.recv().await, Some((Message::Pong, None))));
            if let Some(mut closing_peer) = closing_peer {
                assert!(matches!(closing_peer.next().await, Some(Ok(WsMessage::Close(_)))));
            }
        }).await;
        task.abort();
        let _ = task.await;
        result.expect("client must reconnect and resume messages before its next heartbeat");
    }

    #[tokio::test]
    async fn reconnects_promptly_after_close_and_resubscribes() {
        assert_prompt_reconnect(true).await;
    }

    #[tokio::test]
    async fn reconnects_promptly_after_transport_loss_and_resubscribes() {
        assert_prompt_reconnect(false).await;
    }

    #[test]
    fn test_serialize_subscription() {
        let sub = Subscription::L2Book { coin: "ETH".into() };

        let sub_str = serde_json::to_string(&sub).unwrap();

        println!("{sub_str}");

        let sub = WsHyperliquidMessage::Subscribe { subscription: sub };

        let sub_str = serde_json::to_string(&sub).unwrap();

        println!("{sub_str}");
    }

    #[test]
    fn test_serialize_subscription_user() {
        let sub = Subscription::UserEvents {
            user: address!("0xa6F1eF0733FC462627f280053040f5f47D7fA0c6"),
            dex: None,
        };

        let sub_str = serde_json::to_string(&sub).unwrap();

        println!("{sub_str}");

        let sub = WsHyperliquidMessage::Subscribe { subscription: sub };

        let sub_str = serde_json::to_string(&sub).unwrap();

        println!("{sub_str}");
    }

    #[test]
    fn test_serialize_subscription_user_hip3_dex() {
        let sub = Subscription::OrderUpdates {
            user: address!("0xa6F1eF0733FC462627f280053040f5f47D7fA0c6"),
            dex: Some("xyz".to_string()),
        };

        let sub_str = serde_json::to_string(&sub).unwrap();

        assert_eq!(
            sub_str,
            r#"{"type":"orderUpdates","user":"0xa6f1ef0733fc462627f280053040f5f47d7fa0c6","dex":"xyz"}"#
        );
    }

    #[test]
    fn test_deserialize_post_cancel_success() {
        let raw = r#"
        {
            "channel": "post",
            "data": {
                "id": 137,
                "response": {
                    "type": "action",
                    "payload": {
                        "status": "ok",
                        "response": {
                            "type": "cancel",
                            "data": {
                                "statuses": ["success", "success", "success"]
                            }
                        }
                    }
                }
            }
        }
        "#;

        let message: Message = serde_json::from_str(raw).expect("Failed to deserialize");

        match message {
            Message::Post(post) => {
                assert_eq!(post.data.id, 137);
                match &post.data.response {
                    PostResponse::Action { payload } => {
                        let ActionResponse::Cancel { data } = &payload.response else {
                            panic!("not working");
                        };
                        assert_eq!(data.statuses.len(), 3);

                        data.statuses
                            .iter()
                            .for_each(|status| assert_eq!(status, &CancelDataStatus::Success));
                    }
                }
            }
            _ => panic!("Expected Message::Post"),
        }
    }

    #[test]
    fn test_deserialize_post_order_response() {
        let raw = r#"
    {
        "channel": "post",
        "data": {
            "id": 1,
            "response": {
                "type": "action",
                "payload": {
                    "status": "ok",
                    "response": {
                        "type": "order",
                        "data": {
                            "statuses": [
                                {
                                    "resting": {
                                        "oid": 102250555965
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        }
    }
    "#;

        let message: Message = serde_json::from_str(raw).expect("Failed to deserialize");

        match message {
            Message::Post(post) => {
                assert_eq!(post.data.id, 1);
                match &post.data.response {
                    PostResponse::Action { payload } => match &payload.response {
                        ActionResponse::Order { data } => {
                            assert_eq!(data.statuses.len(), 1);
                            let OrderDataStatus::Resting(order) = &data.statuses[0] else {
                                panic!("is not a resting order");
                            };
                            assert_eq!(order.oid, 102250555965);
                        }
                        _ => panic!("Expected order response"),
                    },
                }
            }
            _ => panic!("Expected Message::Post"),
        }
    }
}
