use crate::types::NewHead;
use anyhow::Result;
use frunk::{hlist, hlist::Selector, HCons, HNil};
use frunk_ws::{
    engine::{bind_stream, run_ws_loop},
    handlers::logging::{check_last_msg_timeout, update_last_msg, LastMsg},
    types::{ConnectHandler, ContextState, HandlerOutcome, WsStream},
};
use futures::{future::BoxFuture, FutureExt, SinkExt};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{error, info, warn};


#[derive(Serialize, Debug)]
struct JsonRpcRequest<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: serde_json::Value,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(bound(deserialize = "T: DeserializeOwned"))]
pub(crate) struct SubscriptionParams<T: DeserializeOwned> {
    pub(crate) result: T,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(bound(deserialize = "T: DeserializeOwned"))]
#[serde(tag = "method", rename_all = "camelCase")]
pub(crate) enum EthWsMessage<T: DeserializeOwned> {
    #[serde(rename = "eth_subscription")]
    Subscription { params: SubscriptionParams<T> },
    #[serde(other)]
    Unknown,
}

#[derive(Clone)]
pub(crate) struct BlockSender(pub(crate) watch::Sender<NewHead>);

#[derive(Clone)]
pub(crate) struct ReconnectSender(pub(crate) broadcast::Sender<()>);

pub(crate) type WsState =
    HCons<BlockSender, HCons<LastMsg, HCons<ReconnectSender, HCons<ContextState, HNil>>>>;

pub(crate) struct EvmWebsocketClient {
    reconnect_signal_tx: broadcast::Sender<()>,
    latest_block: watch::Sender<NewHead>,
    idle_timeout: Duration,
}

impl EvmWebsocketClient {
    pub(crate) fn new(
        reconnect_signal_tx: broadcast::Sender<()>,
        latest_block: watch::Sender<NewHead>,
        idle_timeout: Duration,
    ) -> Self {
        Self {
            reconnect_signal_tx,
            latest_block,
            idle_timeout,
        }
    }

    pub(crate) async fn run(self, url: String) {
        let state: WsState = hlist![
            BlockSender(self.latest_block),
            LastMsg::default(),
            ReconnectSender(self.reconnect_signal_tx),
            ContextState::new("EvmWebsocketClient")
        ];

        let on_connect: Vec<ConnectHandler<WsState>> =
            vec![Box::new(|ws: &mut WsStream, state: &mut WsState| {
                async move {

                    let sender: &mut ReconnectSender = state.get_mut();
                    let _ = sender.0.send(());


                    let subscribe_msg = serde_json::to_string(&JsonRpcRequest {
                        jsonrpc: "2.0",
                        id: 1,
                        method: "eth_subscribe",
                        params: serde_json::json!(["newHeads"]),
                    })
                    .unwrap();

                    if let Err(err) = ws.send(WsMessage::Text(subscribe_msg)).await {
                        error!("[evm_ws] Failed to send subscription: {err:?}");
                    } else {
                        info!("[evm_ws] Subscribed to newHeads");
                    }
                }
                .boxed()
            })];


        let handlers = hlist![update_last_msg, handle_subscription];


        let ping_stream = bind_stream(
            tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(
                Duration::from_secs(30),
            )),
            |ws, _state: &mut WsState, _| {
                async move {
                    if let Err(err) = ws.send(WsMessage::Ping(vec![])).await {
                        warn!("[evm_ws] Ping failed: {err:?}");
                    }
                    HandlerOutcome::Continue
                }
                .boxed()
            },
        );

        let idle_timeout = self.idle_timeout;
        let watchdog_stream = bind_stream(
            tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(
                Duration::from_secs(1),
            )),
            move |ws, state: &mut WsState, _| check_last_msg_timeout(ws, state, idle_timeout),
        );

        if let Err(e) = run_ws_loop(
            url,
            state,
            on_connect,
            handlers,
            vec![ping_stream, watchdog_stream],
        )
        .await
        {
            error!("[evm_ws] Loop failed: {e:?}");
        }
    }
}


fn handle_subscription<'a, S, I>(
    _ws: &'a mut WsStream,
    state: &'a mut S,
    msg: &'a WsMessage,
) -> BoxFuture<'a, Result<HandlerOutcome>>
where
    S: Selector<BlockSender, I> + Send + 'static,
{
    async move {
        if let WsMessage::Text(raw) = msg {
            let parsed = serde_json::from_str::<EthWsMessage<NewHead>>(raw);
            match parsed {
                Ok(EthWsMessage::Subscription { params }) => {
                    let sender: &mut BlockSender = state.get_mut();
                    if let Err(err) = sender.0.send(params.result) {
                        error!("[evm_ws] Failed to send message to channel: {err:?}");
                    }
                }
                Err(err) if !raw.contains("\"result\"") => {
                    warn!("[evm_ws] Could not parse msg: {raw}, err: {err:?}");
                }
                _ => {}
            }
        }
        Ok(HandlerOutcome::Continue)
    }
    .boxed()
}
