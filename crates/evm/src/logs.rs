use crate::ws::EthWsMessage;
use alloy::{hex, rpc::types::Log};
use anyhow::Result;
use evm_types::LogSubscription;
use frunk::{hlist, HCons, HNil};
use frunk_ws::{
    engine::{bind_stream, run_ws_loop},
    handler::to_handler,
    handlers::logging::{check_last_msg_timeout, update_last_msg, LastMsg},
    types::{ConnectHandler, ContextState, HandlerOutcome, WsStream},
};
use futures::{future::BoxFuture, FutureExt, SinkExt};
use rengine_types::Action;
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use wasm_runtime::{evm_logs::EvmLogsRuntime, EvmLogs, Runtime};

pub struct LogReader {
    pub reader: EvmLogs,
    pub runtime: Runtime,
    pub subscription: LogSubscription,
    pub state: Vec<u8>,
}

pub struct LogReaderState {
    pub log_reader: LogReader,
    pub action_tx: mpsc::Sender<Vec<Action>>,
}

pub type WsState = HCons<LogReaderState, HCons<LastMsg, HCons<ContextState, HNil>>>;

impl LogReader {
    pub fn new(reader: EvmLogs, mut runtime: Runtime) -> Result<Self> {
        let (state, subscription_bytes) = runtime.execute_evm_logs_init(&reader)?;
        let subscription: LogSubscription = borsh::from_slice(&subscription_bytes)?;
        Ok(Self {
            reader,
            runtime,
            subscription,
            state,
        })
    }

    pub fn handle_log(&mut self, log: &Log) -> Result<Vec<Action>> {
        let log_bytes = serde_json::to_vec(log)?;
        let (new_state, action_bytes) =
            self.runtime
                .execute_evm_logs_handle(&self.reader, &self.state, &log_bytes)?;
        self.state = new_state;
        let actions: Vec<Action> = borsh::from_slice(&action_bytes)?;
        Ok(actions)
    }
}

fn subscribe_handler<'a>(ws: &'a mut WsStream, state: &'a mut WsState) -> BoxFuture<'a, ()> {
    async move {
        let log_state: &mut LogReaderState = state.get_mut();
        let address_str = format!(
            "0x{}",
            hex::encode(log_state.log_reader.subscription.address)
        );
        let topics_json: Vec<String> = log_state
            .log_reader
            .subscription
            .topics
            .iter()
            .map(|t| format!("0x{}", hex::encode(t)))
            .collect();

        let params = json!([
            "logs",
            {
                "address": address_str,
                "topics": topics_json
            }
        ]);

        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_subscribe",
            "params": params
        });

        if let Err(e) = ws.send(WsMessage::Text(request.to_string())).await {
            tracing::error!("Failed to subscribe: {:?}", e);
        }
    }
    .boxed()
}

fn log_handler<'a>(
    _ws: &'a mut WsStream,
    state: &'a mut WsState,
    msg: &'a WsMessage,
) -> BoxFuture<'a, Result<HandlerOutcome>> {
    async move {
        if let WsMessage::Text(text) = msg {
            if let Ok(EthWsMessage::Subscription { params }) =
                serde_json::from_str::<EthWsMessage<Log>>(text)
            {
                let log = params.result;
                let log_state: &mut LogReaderState = state.get_mut();
                match log_state.log_reader.handle_log(&log) {
                    Ok(actions) => {
                        if !actions.is_empty() {
                            if let Err(e) = log_state.action_tx.send(actions).await {
                                tracing::error!("Failed to send actions: {:?}", e);
                                return Ok(HandlerOutcome::Stop);
                            }
                        }
                    }
                    Err(e) => tracing::error!("Error handling log: {:?}", e),
                }
            }
        }
        Ok(HandlerOutcome::Continue)
    }
    .boxed()
}

pub async fn run_log_reader(
    url: String,
    log_reader: LogReader,
    action_tx: mpsc::Sender<Vec<Action>>,
) -> Result<()> {
    let state = hlist![
        LogReaderState {
            log_reader,
            action_tx
        },
        LastMsg::default(),
        ContextState::new("EvmLogs")
    ];

    let on_connect: Vec<ConnectHandler<WsState>> = vec![Box::new(subscribe_handler)];

    let handlers = hlist![to_handler(log_handler), to_handler(update_last_msg)];

    let log_state: &LogReaderState = state.get();
    let timeout = log_state
        .log_reader
        .subscription
        .timeout
        .unwrap_or(Duration::from_secs(600));

    let watchdog_stream =
        tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(Duration::from_secs(5)));
    let action_watchdog = bind_stream(watchdog_stream, move |ws, state: &mut WsState, _| {
        check_last_msg_timeout(ws, state, timeout)
    });

    run_ws_loop(url, state, on_connect, handlers, vec![action_watchdog]).await
}
