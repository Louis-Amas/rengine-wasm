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
use rengine_interfaces::ExchangeExecution;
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

type ChangesTx = rengine_non_wasm_types::ChangesTx;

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
                    if let Err(e) = changes_tx.send(actions.into()) {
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
        // Validate the entire batch before dispatching any amendment.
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

#[cfg(test)]
mod tests {

    #[test]
    fn signature_uses_sorted_parameters_and_excludes_signature() {
        let (executor, _) = offline_executor();
        let params = serde_json::json!({"timestamp":1000,"symbol":"BTCUSDC","apiKey":"key","signature":"ignored"});
        let signature = executor.sign(&params).unwrap();
        let expected = B64.encode(
            executor
                .signer
                .sign(b"apiKey=key&symbol=BTCUSDC&timestamp=1000")
                .to_bytes(),
        );
        assert_eq!(signature, expected);
    }

    #[tokio::test]
    async fn post_only_market_is_rejected_before_dispatch() {
        let (executor, mut rx) = offline_executor();
        let mut order = limit_order();
        order.order_type = rengine_types::OrderType::Market;
        assert!(executor
            .post_orders(vec![("BTCUSDC".into(), order)])
            .await
            .is_err());
        assert!(rx.try_recv().is_err());
    }

    fn offline_executor() -> (BinanceSpotExecutor, mpsc::UnboundedReceiver<String>) {
        let (request_tx, rx) = mpsc::unbounded_channel();
        (
            BinanceSpotExecutor {
                api_key: "offline-key".into(),
                signer: SigningKey::from_bytes(&[7; 32]),
                request_tx,
                pending_requests: Default::default(),
            },
            rx,
        )
    }

    fn limit_order() -> OrderInfo {
        OrderInfo::new(Side::Bid, dec!(100), dec!(2), TimeInForce::PostOnly)
    }

    #[tokio::test]
    async fn market_payload_omits_limit_fields_and_preserves_pair() {
        let (executor, mut rx) = offline_executor();
        let mut order = limit_order();
        order.order_type = rengine_types::OrderType::Market;
        order.tif = TimeInForce::GoodUntilCancelled;
        executor
            .post_orders(vec![("BTCUSDC".into(), order)])
            .await
            .unwrap();
        let message: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        let params = &message["params"];
        assert_eq!(message["method"], "order.place");
        assert_eq!(params["type"], "MARKET");
        assert_eq!(params["symbol"], "BTCUSDC");
        for field in ["price", "timeInForce", "priceMatch", "pegPriceType"] {
            assert!(params.get(field).is_none(), "{field}");
        }
        assert!(params["signature"].as_str().unwrap().len() > 40);
    }

    #[tokio::test]
    async fn modify_dispatches_signed_requests_for_both_reference_types() {
        let (executor, mut rx) = offline_executor();
        let refs = [
            OrderReference::ExternalOrderId("42".into()),
            OrderReference::ClientOrderId("my-order".into()),
        ];
        for reference in refs {
            executor
                .modify_orders(vec![("BTCUSDC".into(), reference, limit_order())])
                .await
                .unwrap();
            let message: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            assert_eq!(message["method"], "order.cancelReplace");
            let params = &message["params"];
            assert_eq!(params["symbol"], "BTCUSDC");
            assert_eq!(params["price"], "100");
            assert_eq!(params["quantity"], "2");
            assert!(params["signature"].as_str().is_some());
            assert!(
                params.get("cancelOrderId").is_some()
                    || params.get("cancelOrigClientOrderId").is_some()
            );
            assert_eq!(params["cancelReplaceMode"], "STOP_ON_FAILURE");
        }
        assert_eq!(executor.pending_requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn invalid_modify_batch_does_not_send_any_request() {
        let (executor, mut rx) = offline_executor();
        let result = executor
            .modify_orders(vec![
                (
                    "BTCUSDC".into(),
                    OrderReference::ExternalOrderId("42".into()),
                    limit_order(),
                ),
                (
                    "BTCUSDC".into(),
                    OrderReference::ExternalOrderId("invalid".into()),
                    limit_order(),
                ),
            ])
            .await;
        assert!(result.is_err());
        assert!(rx.try_recv().is_err());
        assert!(executor.pending_requests.lock().unwrap().is_empty());
    }

    #[test]
    fn terminal_ack_never_becomes_a_resting_order() {
        let status = post_status(
            serde_json::json!({"orderId":42,"status":"EXPIRED","executedQty":"0","cummulativeQuoteQty":"200"}),
        );
        assert!(matches!(status, BulkPostStatus::Error(_)));
        let status = post_status(
            serde_json::json!({"orderId":42,"status":"FILLED","executedQty":"2","cummulativeQuoteQty":"200"}),
        );
        assert!(matches!(status, BulkPostStatus::Filled { size, .. } if size == dec!(2)));
    }

    #[test]
    fn modify_response_uses_modify_result_and_keeps_original_reference() {
        let value = serde_json::json!({"orderId":43,"status":"NEW","executedQty":"0","cummulativeQuoteQty":"200"});
        let value = serde_json::json!({"cancelResult":"SUCCESS", "newOrderResult":"SUCCESS", "newOrderResponse":value});
        let msg = serde_json::from_value(
            serde_json::json!({"id":"request", "status":200,"result":value}),
        )
        .unwrap();
        let original = OrderReference::ClientOrderId("old-client".into());
        let actions = execution_actions(
            ExtraData::Modify("BTCUSDC".into(), original.clone(), limit_order()),
            msg,
        );
        let Action::HandleExecutionResult(ExecutionResult::Orderbook(result)) =
            actions.last().unwrap()
        else {
            panic!("missing result");
        };
        let OrderbookResults::BulkModify(rows) = &result.data else {
            panic!("wrong result type");
        };
        assert_eq!(rows[0].order_id, original);
        assert!(
            matches!(&rows[0].status, BulkPostStatus::Resting { order_id } if order_id == "43")
        );
    }

    #[test]
    fn cancel_replace_partial_failure_reports_cancel_and_failed_replacement() {
        let msg = serde_json::from_value(serde_json::json!({
            "id":"request", "status":409,
            "error":{"code":-2021,"msg":"partially failed", "data":{
                "cancelResult":"SUCCESS", "newOrderResult":"FAILURE",
                "newOrderResponse":{"code":-2010,"msg":"insufficient balance"}
            }}
        }))
        .unwrap();
        let actions = execution_actions(
            ExtraData::Modify(
                "BTCUSDC".into(),
                OrderReference::ExternalOrderId("42".into()),
                limit_order(),
            ),
            msg,
        );
        assert_eq!(actions.len(), 2);
        let Action::HandleExecutionResult(ExecutionResult::Orderbook(result)) = &actions[1] else {
            panic!();
        };
        let OrderbookResults::BulkModify(rows) = &result.data else {
            panic!();
        };
        assert!(
            matches!(&rows[0].status, BulkPostStatus::Error(error) if error.contains("cancel succeeded") && error.contains("insufficient balance"))
        );
    }

    use super::*;
    use rengine_types::{Side, TimeInForce};
    use rengine_utils::init_logging;
    use rust_decimal_macros::dec;
    use std::env;
    use tokio::time::sleep;

    #[tokio::test]
    #[ignore]
    async fn test_binance_spot_executor() {
        init_logging();

        let api_key = env::var("BINANCE_API_KEY").unwrap_or_default();
        let secret_key = env::var("BINANCE_SECRET_KEY").unwrap_or_default();
        let (changes_tx, _) = mpsc::unbounded_channel();
        let executor = BinanceSpotExecutor::new(api_key, secret_key, changes_tx).unwrap();

        let instrument = Instrument::from("BTCUSDC");
        let order = OrderInfo {
            side: Side::Bid,
            price: dec!(80000),
            size: dec!(0.0001),
            tif: TimeInForce::PostOnly,
            client_order_id: None,
            order_type: Default::default(),
        };

        dbg!(&order);

        executor
            .post_orders(vec![(instrument, order)])
            .await
            .unwrap();

        sleep(Duration::from_secs(5)).await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_binance_spot_cancel() {
        init_logging();

        let api_key = env::var("BINANCE_API_KEY").unwrap_or_default();
        let secret_key = env::var("BINANCE_SECRET_KEY").unwrap_or_default();
        let (changes_tx, _) = mpsc::unbounded_channel();
        let executor = BinanceSpotExecutor::new(api_key, secret_key, changes_tx).unwrap();

        let instrument = Instrument::from("BTCUSDC");
        let client_order_id = "test_order_12345";
        let order = OrderInfo {
            side: Side::Ask,
            price: dec!(95000),
            size: dec!(0.0001),
            tif: TimeInForce::PostOnly,
            client_order_id: Some(client_order_id.to_string().into()),
            order_type: Default::default(),
        };

        dbg!(&order);

        executor
            .post_orders(vec![(instrument.clone(), order)])
            .await
            .unwrap();

        sleep(Duration::from_secs(5)).await;

        executor
            .cancel_orders(vec![(
                instrument,
                OrderReference::ClientOrderId(client_order_id.to_string().into()),
            )])
            .await
            .unwrap();

        sleep(Duration::from_secs(5)).await;
    }
}
