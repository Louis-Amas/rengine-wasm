use crate::{
    assets::HyperliquidAssetIndex,
    types::Tif,
    ws::{Outgoing, Payload, PostReply, PostRequest, RequestType},
};
use alloy::{
    primitives::{address, keccak256, Address, B256, U256},
    signers::{local::PrivateKeySigner, Signer},
    sol,
    sol_types::{eip712_domain, Eip712Domain, SolStruct},
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use chrono::Utc;
use const_hex::Buffer;
use rengine_interfaces::{ExchangeExecution, LiveExecution};
use rengine_metrics::latencies::{record_latency, LatencyId};
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    Action, ExecutionResult, Instrument, Mapping, OrderInfo, OrderReference, OrderType, Side,
    TimeInForce, Timestamp, TimestampedData,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, Serializer};
use std::{
    fmt,
    sync::{
        atomic::{AtomicI64, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc::UnboundedSender, oneshot},
    time::timeout,
};
use tracing::{error, warn};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Limit {
    pub(crate) tif: Tif,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Trigger {
    pub(crate) is_market: bool,
    pub(crate) trigger_px: String,
    pub(crate) tpsl: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Order {
    Limit(Limit),
    Trigger(Trigger),
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrderRequest {
    #[serde(rename = "a", alias = "asset")]
    pub(crate) asset: u32,
    #[serde(rename = "b", alias = "isBuy")]
    pub(crate) is_buy: bool,
    #[serde(
        rename = "p",
        alias = "limitPx",
        serialize_with = "serialize_decimal_trimmed"
    )]
    pub(crate) limit_px: Decimal,
    #[serde(
        rename = "s",
        alias = "sz",
        serialize_with = "serialize_decimal_trimmed"
    )]
    pub(crate) sz: Decimal,
    #[serde(rename = "r", alias = "reduceOnly", default)]
    pub(crate) reduce_only: bool,
    #[serde(rename = "t", alias = "orderType")]
    pub(crate) order_type: Order,
    #[serde(rename = "c", alias = "cloid", skip_serializing_if = "Option::is_none")]
    pub(crate) cloid: Option<String>,
}

fn serialize_decimal_trimmed<S>(d: &Decimal, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let trimmed = d.normalize().to_string();

    serializer.serialize_str(&trimmed)
}


const MARKET_SLIPPAGE_BPS: u32 = 500;


fn round_to_5_sig_figs(price: Decimal) -> Decimal {
    if price.is_zero() {
        return price;
    }
    let mut int_digits: i32 = 0;
    let mut v = price.abs();
    while v >= Decimal::ONE {
        v /= Decimal::TEN;
        int_digits += 1;
    }
    let dp = (5i32 - int_digits).max(0) as u32;
    price.round_dp(dp)
}

fn market_slippage_price(reference_price: Decimal, side: Side) -> Decimal {
    let bps = Decimal::new(MARKET_SLIPPAGE_BPS.into(), 4);
    let factor = match side {
        Side::Bid => Decimal::ONE + bps,
        Side::Ask => Decimal::ONE - bps,
    };
    round_to_5_sig_figs(reference_price * factor)
}

impl OrderRequest {
    fn from_order_info(
        asset_index: &HyperliquidAssetIndex,
        asset: Instrument,
        order: OrderInfo,
    ) -> Result<Self> {
        let id = asset_index.resolve(&asset)?;

        let is_buy = order.side == Side::Bid;

        let (reduce_only, tif) = match order.tif {
            TimeInForce::ReduceOnly => (true, Tif::Gtc),
            other => (false, other.into()),
        };


        let (tif, limit_px) = if order.order_type == OrderType::Market {
            (Tif::Ioc, market_slippage_price(order.price, order.side))
        } else {
            (tif, order.price)
        };

        let order = Self {
            asset: id,
            is_buy,
            limit_px,
            sz: order.size,
            reduce_only,
            order_type: Order::Limit(Limit { tif }),
            cloid: order.client_order_id.map(|c| c.to_string()),
        };

        Ok(order)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BulkOrder {
    pub(crate) orders: Vec<OrderRequest>,
    pub(crate) grouping: String,


}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct CancelRequest {
    #[serde(rename = "a", alias = "asset")]
    pub asset: u32,
    #[serde(rename = "o", alias = "oid")]
    pub oid: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BulkCancel {
    pub cancels: Vec<CancelRequest>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct CancelByCloidRequest {
    pub asset: u32,
    pub cloid: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BulkCancelByCloid {
    pub cancels: Vec<CancelByCloidRequest>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModifyRequest {
    pub oid: u64,
    pub order: OrderRequest,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BulkModifyStruct {
    pub modifies: Vec<ModifyRequest>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type")]
#[serde(rename_all = "camelCase")]
pub(crate) enum Actions {


    Order(BulkOrder),
    Cancel(BulkCancel),
    #[serde(rename = "cancelByCloid")]
    CancelByCloid(BulkCancelByCloid),
    #[serde(rename = "batchModify")]
    BatchModify(BulkModifyStruct),


}

impl Actions {
    fn hash(&self, timestamp: u64, _: Option<Address>) -> Result<B256> {
        let mut bytes = rmp_serde::to_vec_named(self)?;
        bytes.extend(timestamp.to_be_bytes());
        bytes.push(0);

        Ok(keccak256(bytes))
    }
}

sol! {
    #[derive(Debug, serde::Serialize)]
    struct Agent {
        string source;
        bytes32 connectionId;
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Signature {
    pub r: U256,
    pub s: U256,
    pub v: u64,
}

impl From<&Signature> for [u8; 65] {
    fn from(src: &Signature) -> [u8; 65] {
        let mut sig = [0u8; 65];
        sig[..32].copy_from_slice(&src.r.to_be_bytes::<32>());
        sig[32..64].copy_from_slice(&src.s.to_be_bytes::<32>());


        sig[64] = src.v as u8;
        sig
    }
}

impl fmt::Display for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(Buffer::<65, false>::new().format(&self.into()))
    }
}

pub(crate) async fn sign_l1_action(
    wallet: &PrivateKeySigner,
    connection_id: B256,
) -> Result<Signature> {
    let source = "a".to_string();

    let payload = Agent {
        source,
        connectionId: connection_id,
    };

    let domain = eip712_domain! {
        name: "Exchange",
        version: "1",
        chain_id: 1337,
        verifying_contract: address!("0x0000000000000000000000000000000000000000"),
    };

    sign_typed_data(&payload, wallet, &domain).await
}

async fn sign_typed_data<T: SolStruct>(
    payload: &T,
    wallet: &PrivateKeySigner,
    domain: &Eip712Domain,
) -> Result<Signature> {
    let hash = payload.eip712_signing_hash(domain);

    sign_hash(hash, wallet).await
}

async fn sign_hash(hash: B256, wallet: &PrivateKeySigner) -> Result<Signature> {
    let sig = wallet.sign_hash(&hash).await?;

    let r = U256::from_be_bytes(sig.r().to_be_bytes::<32>());
    let s = U256::from_be_bytes(sig.s().to_be_bytes::<32>());
    let v = if sig.v() { 28 } else { 27 };

    let signature = Signature { r, s, v };

    Ok(signature)
}

pub struct HyperLiquidPerp {
    key: PrivateKeySigner,
    outcoming_message_tx: UnboundedSender<Outgoing>,
    ws_id: Arc<AtomicU64>,
    nonce_gen: NonceGen,
    pub instrument_mapping: Mapping,
    pub asset_index: HyperliquidAssetIndex,
    max_response_duration: Duration,
    changes_tx: ChangesTx,
}

impl HyperLiquidPerp {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        key: PrivateKeySigner,
        instrument_mapping: Mapping,
        asset_index: HyperliquidAssetIndex,
        outcoming_message_tx: UnboundedSender<Outgoing>,
        max_response_duration: Duration,
        ws_id: Arc<AtomicU64>,
        changes_tx: ChangesTx,
    ) -> Self {
        Self {
            key,
            outcoming_message_tx,
            ws_id,
            nonce_gen: Default::default(),
            instrument_mapping,
            asset_index,
            max_response_duration,
            changes_tx,
        }
    }

    async fn send_action(&self, action: Actions) -> Result<oneshot::Receiver<PostReply>> {
        let now = Utc::now().timestamp_millis();
        let nonce = self.nonce_gen.nonce(now) as u64;

        let connection_id = action.hash(nonce, None)?;
        let signature = sign_l1_action(&self.key, connection_id).await?;

        let payload = Payload {
            action,
            nonce,
            signature,
        };
        let request = PostRequest {
            request_type: RequestType::Action,
            payload,
        };
        let id = self.ws_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel::<PostReply>();
        let not_after = tokio::time::Instant::now() + self.max_response_duration;

        if let Err(err) = self.outcoming_message_tx.send(Outgoing::Post {
            id,
            request,
            reply: reply_tx,
            not_after,
        }) {
            error!(?err, "[hyperliquid] failure sending message");
            bail!("failure sending ws post message");
        }

        Ok(reply_rx)
    }

    fn spawn_post_handler<F>(&self, reply_rx: oneshot::Receiver<PostReply>, build: F)
    where
        F: FnOnce(PostReply) -> Option<Action> + Send + 'static,
    {
        let changes_tx = self.changes_tx.clone();
        let max_wait = self.max_response_duration;
        tokio::spawn(async move {
            match timeout(max_wait, reply_rx).await {
                Ok(Ok(reply)) => {
                    if let Some(action) = build(reply) {
                        send_changes(&changes_tx, vec![action]);
                    }
                }
                Ok(Err(_)) => {
                    warn!("[hyperliquid] post reply oneshot dropped before reply arrived");
                }
                Err(_) => {
                    warn!("[hyperliquid] timed out waiting for post reply");
                }
            }
        });
    }
}

impl LiveExecution for HyperLiquidPerp {}

#[async_trait]
impl ExchangeExecution for HyperLiquidPerp {
    async fn post_orders(&self, orders: Vec<(Instrument, OrderInfo)>) -> Result<()> {
        let orders_cloned = orders.clone();
        let requests: Result<Vec<_>> = orders
            .into_iter()
            .map(|(asset, order)| OrderRequest::from_order_info(&self.asset_index, asset, order))
            .collect();

        let action = Actions::Order(BulkOrder {
            orders: requests?,
            grouping: "na".to_string(),
        });

        let emited_at = Timestamp::now();
        let instant = Instant::now();
        let reply_rx = self.send_action(action).await?;

        self.spawn_post_handler(reply_rx, move |reply| match reply {
            PostReply::Order(data) => {
                record_latency(LatencyId::HyperLiquidOrderPlace, instant);
                let results = data.bulk_post_results(orders_cloned);
                Some(Action::HandleExecutionResult(ExecutionResult::Orderbook(
                    TimestampedData {
                        data: results,
                        emited_at,
                        received_at: Timestamp::now(),
                    },
                )))
            }
            other => {
                warn!(
                    ?other,
                    "[hyperliquid] unexpected post reply for order action"
                );
                None
            }
        });

        Ok(())
    }

    async fn cancel_orders(&self, cancels: Vec<(Instrument, OrderReference)>) -> Result<()> {
        let mut oid_cancels = Vec::new();
        let mut cloid_cancels = Vec::new();

        for (asset, reference) in cancels {
            match reference {
                OrderReference::ExternalOrderId(oid) => oid_cancels.push((asset, oid)),
                OrderReference::ClientOrderId(cloid) => cloid_cancels.push((asset, cloid)),
            }
        }

        if !oid_cancels.is_empty() {
            let cancels_cloned: Vec<(Instrument, OrderReference)> = oid_cancels
                .iter()
                .map(|(a, o)| (a.clone(), OrderReference::ExternalOrderId(o.clone())))
                .collect();

            let requests: Result<Vec<_>> = oid_cancels
                .into_iter()
                .map(|(asset, oid)| {
                    Ok(CancelRequest {
                        asset: self.asset_index.resolve(&asset)?,
                        oid: oid.parse()?,
                    })
                })
                .collect();

            let action = Actions::Cancel(BulkCancel { cancels: requests? });
            let emited_at = Timestamp::now();
            let instant = Instant::now();
            let reply_rx = self.send_action(action).await?;
            self.spawn_post_handler(reply_rx, move |reply| match reply {
                PostReply::Cancel(data) => {
                    record_latency(LatencyId::HyperLiquidOrderCancel, instant);
                    let results = data.bulk_cancel_results(cancels_cloned);
                    Some(Action::HandleExecutionResult(ExecutionResult::Orderbook(
                        TimestampedData {
                            data: results,
                            emited_at,
                            received_at: Timestamp::now(),
                        },
                    )))
                }
                other => {
                    warn!(
                        ?other,
                        "[hyperliquid] unexpected post reply for cancel action"
                    );
                    None
                }
            });
        }

        if !cloid_cancels.is_empty() {
            let cancels_cloned: Vec<(Instrument, OrderReference)> = cloid_cancels
                .iter()
                .map(|(a, c)| (a.clone(), OrderReference::ClientOrderId(c.clone())))
                .collect();

            let requests: Result<Vec<_>> = cloid_cancels
                .into_iter()
                .map(|(asset, cloid)| {
                    Ok(CancelByCloidRequest {
                        asset: self.asset_index.resolve(&asset)?,
                        cloid: cloid.to_string(),
                    })
                })
                .collect();

            let action = Actions::CancelByCloid(BulkCancelByCloid { cancels: requests? });
            let emited_at = Timestamp::now();
            let instant = Instant::now();
            let reply_rx = self.send_action(action).await?;
            self.spawn_post_handler(reply_rx, move |reply| match reply {
                PostReply::Cancel(data) => {
                    record_latency(LatencyId::HyperLiquidOrderCancel, instant);
                    let results = data.bulk_cancel_results(cancels_cloned);
                    Some(Action::HandleExecutionResult(ExecutionResult::Orderbook(
                        TimestampedData {
                            data: results,
                            emited_at,
                            received_at: Timestamp::now(),
                        },
                    )))
                }
                other => {
                    warn!(
                        ?other,
                        "[hyperliquid] unexpected post reply for cancel-by-cloid action"
                    );
                    None
                }
            });
        }

        Ok(())
    }

    async fn modify_orders(
        &self,
        modifies: Vec<(Instrument, OrderReference, OrderInfo)>,
    ) -> Result<()> {
        if modifies.is_empty() {
            return Ok(());
        }

        let modifies_cloned = modifies.clone();
        let requests: Result<Vec<_>> = modifies
            .into_iter()
            .map(|(asset, order_ref, order)| {
                let oid = match &order_ref {
                    OrderReference::ExternalOrderId(id) => id.parse()?,
                    OrderReference::ClientOrderId(_) => {
                        bail!("modify requires ExternalOrderId, got ClientOrderId")
                    }
                };
                let order_request = OrderRequest::from_order_info(&self.asset_index, asset, order)?;
                Ok(ModifyRequest {
                    oid,
                    order: order_request,
                })
            })
            .collect();

        let action = Actions::BatchModify(BulkModifyStruct {
            modifies: requests?,
        });

        let emited_at = Timestamp::now();
        let instant = Instant::now();
        let reply_rx = self.send_action(action).await?;
        self.spawn_post_handler(reply_rx, move |reply| match reply {
            PostReply::BatchModify(data) => {
                record_latency(LatencyId::HyperLiquidOrderModify, instant);
                let results = data.bulk_modify_results(modifies_cloned);
                Some(Action::HandleExecutionResult(ExecutionResult::Orderbook(
                    TimestampedData {
                        data: results,
                        emited_at,
                        received_at: Timestamp::now(),
                    },
                )))
            }
            other => {
                warn!(
                    ?other,
                    "[hyperliquid] unexpected post reply for modify action"
                );
                None
            }
        });

        Ok(())
    }

    fn max_response_duration(&self) -> Duration {
        self.max_response_duration
    }
}

#[derive(Debug, Default)]
pub(crate) struct NonceGen {
    last: AtomicI64,
}

impl NonceGen {


    pub(crate) fn nonce(&self, now_ms: i64) -> i64 {
        let mut prev = self.last.load(Ordering::Relaxed);
        loop {
            let next = if now_ms > prev { now_ms } else { prev + 1 };
            match self
                .last
                .compare_exchange(prev, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return next,
                Err(p) => prev = p,
            }
        }
    }
}
