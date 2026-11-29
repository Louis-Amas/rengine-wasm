use self::types::BinanceModifyOrderReq;
pub mod types;

use crate::execution::types::{
    ActionPayload, BinanceCancelOrderReq, BinanceCreateOrderReq, BinanceIncomingMsg,
    BinanceWsRequest, ExtraData,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use base64::engine::{general_purpose::STANDARD as B64, Engine as _};
use chrono::{DateTime, Utc};
use ed25519_dalek::{pkcs8::DecodePrivateKey, Signer, SigningKey};
use frunk_ws::{
    engine::{bind_stream, run_ws_loop},
    handler::to_handler,
    handlers::forwarder::{forward_messages, ForwarderState, JsonParser},
    types::{ContextState, HandlerOutcome},
};
use futures::{FutureExt, SinkExt};
use rengine_interfaces::{ExchangeExecution, LiveExecution};
use rengine_types::{
    state::Action, BulkCancelResult, BulkCancelStatus, BulkModifyResult, BulkPostResult,
    BulkPostStatus, ExecutionResult, Instrument, OrderInfo, OrderReference, OrderbookResults,
    Timestamp, TimestampedData,
};
use std::{
    collections::{BTreeMap, HashMap},
    env,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_tungstenite::tungstenite::Message;
use tracing::error;

type ChangesTx = mpsc::UnboundedSender<Vec<Action>>;

pub struct BinanceSpotExecutor {
    api_key: String,
    signer: SigningKey,
    request_tx: mpsc::UnboundedSender<String>,
    pending_requests: Arc<Mutex<HashMap<String, ExtraData>>>,
}

const WS_URL: &str = "wss://ws-api.binance.com:443/ws-api/v3";

impl BinanceSpotExecutor {
    pub fn new(api_key: String, secret_key: String, changes_tx: ChangesTx) -> Result<Self> {
        let (incoming_msgs_tx, incoming_msgs_rx) = mpsc::unbounded_channel::<BinanceIncomingMsg>();
        let (internal_request_tx, internal_request_rx) = mpsc::unbounded_channel::<String>();
        let request_stream = UnboundedReceiverStream::new(internal_request_rx);

        let pending_requests = Arc::new(Mutex::new(HashMap::new()));
        let pending_requests_clone = pending_requests.clone();

        let url = env::var("BINANCE_SPOT_WS_API_URL").unwrap_or_else(|_| WS_URL.to_string());

        tokio::spawn(async move {
            let url = url;

            let forwarder_state = ForwarderState {
                sender: incoming_msgs_tx.clone(),
            };
            let context_state = ContextState::new("BinanceSpotExecution");
            let state = frunk::hlist![forwarder_state, context_state];

            static PARSER: JsonParser<BinanceIncomingMsg> = JsonParser::new();

            let handler = to_handler(move |ws, state, msg| {
                forward_messages(ws, state, msg, &PARSER, |_| false)
            });

            let request_stream = bind_stream(request_stream, |ws, _state, msg| {
                async move {
                    if let Err(e) = ws.send(Message::Text(msg)).await {
                        error!("Failed to send request: {}", e);
                    }
                    HandlerOutcome::Continue
                }
                .boxed()
            });

            if let Err(e) = run_ws_loop(url, state, vec![], handler, vec![request_stream]).await {
                error!("Execution WS loop failed: {}", e);
            }
        });

        tokio::spawn(async move {
            let mut rx = incoming_msgs_rx;
            while let Some(msg) = rx.recv().await {
                let id = msg.event_id();
                let extra_data = {
                    let mut pending = pending_requests_clone.lock().unwrap();
                    pending.remove(&id)
                };

                if let Some(extra_data) = extra_data {
                    let actions = execution_actions(extra_data, msg);
                    if let Err(e) = changes_tx.send(actions) {
                        error!("Failed to send execution result: {}", e);
                    }
                } else {
                    tracing::warn!("Received response for unknown request: {}", id);
                }
            }
        });

        let pem_bytes = B64
            .decode(secret_key)
            .context("decoding base64 PEM content")?;
        let pem = String::from_utf8(pem_bytes).context("converting PEM bytes to UTF-8 string")?;
        let signer = SigningKey::from_pkcs8_pem(&pem).context("parsing Ed25519 PKCS#8 PEM")?;

        Ok(Self {
            api_key,
            signer,
            request_tx: internal_request_tx,
            pending_requests,
        })
    }

    fn sign<T: serde::Serialize>(&self, payload: &T) -> Result<String> {
        let obj = serde_json::to_value(payload)?;
        let params: BTreeMap<String, String> = obj
            .as_object()
            .ok_or_else(|| anyhow!("expected request parameters"))?
            .iter()
            .filter(|(key, value)| key.as_str() != "signature" && !value.is_null())
            .map(|(key, value)| {
                (
                    key.clone(),
                    value
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| value.to_string()),
                )
            })
            .collect();
        let query = serde_urlencoded::to_string(params)?;
        Ok(B64.encode(self.signer.sign(query.as_bytes()).to_bytes()))
    }
}

impl LiveExecution for BinanceSpotExecutor {}

#[async_trait]
impl ExchangeExecution for BinanceSpotExecutor {
    async fn post_orders(&self, orders: Vec<(Instrument, OrderInfo)>) -> Result<()> {
        for (_, order) in &orders {
            anyhow::ensure!(
                !(order.order_type == rengine_types::OrderType::Market
                    && order.tif == rengine_types::TimeInForce::PostOnly),
                "market orders cannot be post-only"
            );
            anyhow::ensure!(
                order.tif != rengine_types::TimeInForce::ReduceOnly,
                "reduce-only is unavailable on spot"
            );
        }
        for (instrument, order) in orders {
            let mut req = BinanceCreateOrderReq::from_order(
                instrument.clone(),
                order.clone(),
                self.api_key.clone(),
            );
            let signature = self.sign(&req)?;
            req.signature = Some(signature);

            let id = uuid::Uuid::new_v4().to_string();
            let payload = BinanceWsRequest::new(id.clone(), ActionPayload::Place(req));

            {
                let mut pending = self.pending_requests.lock().unwrap();
                pending.insert(id, ExtraData::Order(instrument, order));
            }

            let msg = serde_json::to_string(&payload)?;
            self.request_tx
                .send(msg)
                .map_err(|_| anyhow!("Channel closed"))?;
        }
        Ok(())
    }

    async fn cancel_orders(&self, cancels: Vec<(Instrument, OrderReference)>) -> Result<()> {
        for (instrument, order_ref) in cancels {
            let mut req = BinanceCancelOrderReq::from_cancel(
                instrument.clone(),
                order_ref.clone(),
                self.api_key.clone(),
            );
            let signature = self.sign(&req)?;
            req.signature = Some(signature);

            let id = uuid::Uuid::new_v4().to_string();
            let payload = BinanceWsRequest::new(id.clone(), ActionPayload::Cancel(req));

            {
                let mut pending = self.pending_requests.lock().unwrap();
                pending.insert(id, ExtraData::Cancel(instrument, order_ref));
            }

            let msg = serde_json::to_string(&payload)?;
            self.request_tx
                .send(msg)
                .map_err(|_| anyhow!("Channel closed"))?;
        }
        Ok(())
    }

    async fn modify_orders(
        &self,
        modifies: Vec<(Instrument, OrderReference, OrderInfo)>,
    ) -> Result<()> {

        let requests = modifies
            .into_iter()
            .map(|(instrument, reference, order)| {
                let request = BinanceModifyOrderReq::new(
                    instrument.clone(),
                    reference.clone(),
                    order.clone(),
                    self.api_key.clone(),
                )?;
                Ok((instrument, reference, order, request))
            })
            .collect::<Result<Vec<_>>>()?;
        for (instrument, reference, order, mut request) in requests {
            request.order.signature = Some(self.sign(&request)?);
            let id = uuid::Uuid::new_v4().to_string();
            let message = serde_json::to_string(&BinanceWsRequest::new(
                id.clone(),
                ActionPayload::Modify(request),
            ))?;
            self.pending_requests
                .lock()
                .unwrap()
                .insert(id.clone(), ExtraData::Modify(instrument, reference, order));
            if self.request_tx.send(message).is_err() {
                self.pending_requests.lock().unwrap().remove(&id);
                return Err(anyhow!("Channel closed"));
            }
        }
        Ok(())
    }

    fn max_response_duration(&self) -> Duration {
        Duration::from_millis(100)
    }
}

fn result_action(emited_at: Timestamp, data: OrderbookResults) -> Action {
    Action::HandleExecutionResult(ExecutionResult::Orderbook(TimestampedData {
        data,
        emited_at,
        received_at: Timestamp::now(),
    }))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderAck {
    order_id: u64,
    status: String,
    executed_qty: rengine_types::Decimal,
    cummulative_quote_qty: rengine_types::Decimal,
}
fn post_status(value: serde_json::Value) -> BulkPostStatus {
    let ack = match serde_json::from_value::<OrderAck>(value) {
        Ok(ack) => ack,
        Err(error) => return BulkPostStatus::Error(format!("invalid order response: {error}")),
    };
    match ack.status.as_str() {
        "NEW" | "PARTIALLY_FILLED" => BulkPostStatus::Resting {
            order_id: ack.order_id.to_string(),
        },
        "FILLED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "CANCELED" if !ack.executed_qty.is_zero() => {
            BulkPostStatus::Filled {
                order_id: ack.order_id.to_string(),
                size: ack.executed_qty,
                average_price: ack.cummulative_quote_qty / ack.executed_qty,
            }
        }
        _ => BulkPostStatus::Error(format!("order ended with status {}", ack.status)),
    }
}

fn execution_actions(extra: ExtraData, msg: BinanceIncomingMsg) -> Vec<Action> {
    let (response, error) = match msg {
        BinanceIncomingMsg::Success { result, .. } => (Some(result), None),
        BinanceIncomingMsg::Error { error, .. } => (error.data, Some(error.msg)),
    };
    let emited_at = response
        .as_ref()
        .and_then(|value| {
            value
                .get("transactTime")
                .or_else(|| value.get("updateTime"))
                .or_else(|| value.pointer("/newOrderResponse/transactTime"))
        })
        .and_then(|value| value.as_i64())
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map(Timestamp::from)
        .unwrap_or_else(Timestamp::now);
    match extra {
        ExtraData::Order(instrument, order) => {
            let status = match (response, error) {
                (_, Some(error)) => BulkPostStatus::Error(error),
                (Some(value), None) => post_status(value),
                _ => BulkPostStatus::Error("missing order response".into()),
            };
            vec![result_action(
                emited_at,
                OrderbookResults::BulkPost(vec![BulkPostResult {
                    instrument,
                    order,
                    status,
                }]),
            )]
        }
        ExtraData::Cancel(instrument, order_id) => {
            let status = match error {
                Some(error) => BulkCancelStatus::Error(error),
                None => BulkCancelStatus::Success,
            };
            vec![result_action(
                emited_at,
                OrderbookResults::BulkCancel(vec![BulkCancelResult {
                    instrument,
                    order_id,
                    status,
                }]),
            )]
        }
        ExtraData::Modify(instrument, order_id, order) => {
            let mut actions = Vec::new();
            let status = if let Some(value) = response {
                let canceled =
                    value.get("cancelResult").and_then(|v| v.as_str()) == Some("SUCCESS");
                if canceled {
                    actions.push(result_action(
                        emited_at,
                        OrderbookResults::BulkCancel(vec![BulkCancelResult {
                            instrument: instrument.clone(),
                            order_id: order_id.clone(),
                            status: BulkCancelStatus::Success,
                        }]),
                    ));
                }
                if value.get("newOrderResult").and_then(|v| v.as_str()) == Some("SUCCESS") {
                    post_status(value.get("newOrderResponse").cloned().unwrap_or_default())
                } else {
                    let reason = value
                        .pointer("/newOrderResponse/msg")
                        .and_then(|v| v.as_str())
                        .or(error.as_deref())
                        .unwrap_or("replacement not attempted");
                    BulkPostStatus::Error(format!(
                        "cancel {}; replacement failed: {reason}",
                        if canceled { "succeeded" } else { "failed" }
                    ))
                }
            } else {
                BulkPostStatus::Error(
                    error.unwrap_or_else(|| "missing cancel-replace response".into()),
                )
            };
            actions.push(result_action(
                emited_at,
                OrderbookResults::BulkModify(vec![BulkModifyResult {
                    instrument,
                    order_id,
                    order,
                    status,
                }]),
            ));
            actions
        }
    }
}
