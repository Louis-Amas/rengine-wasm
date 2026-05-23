use crate::{
    assets::HyperliquidAssetIndex,
    types::Tif,
    ws::{ExtraData, Payload, PostReply, PostRequest, RequestType, WsHyperliquidMessage},
    ws_hub::PendingPosts,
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
use rengine_interfaces::ExchangeExecution;
use rengine_metrics::latencies::{record_latency, LatencyId};
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    Action, ExecutionResult, Mapping, OrderInfo, OrderReference, OrderType, Side, Symbol,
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

/// 5% slippage cap for Market-as-IOC orders on Hyperliquid. Matches what the
/// Hyperliquid web UI uses for its own market button — generous enough to walk
/// the book on thin perps, tight enough to cap pathological fills.
const MARKET_SLIPPAGE_BPS: u32 = 500;

/// Round a price to 5 significant figures — Hyperliquid's universal price cap.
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
        asset: Symbol,
        order: OrderInfo,
    ) -> Result<Self> {
        let id = asset_index.resolve(&asset)?;

        let is_buy = order.side == Side::Bid;

        let (reduce_only, tif) = match order.tif {
            TimeInForce::ReduceOnly => (true, Tif::Gtc),
            other => (false, other.into()),
        };

        // Hyperliquid has no native Market type — a "market" order is a marketable
        // Limit with IOC, priced a few percent through the touch so it crosses
        // multiple levels and the IOC drops any unfilled remainder instead of
        // letting it rest. Rounded to 5 sig figs (HL's universal price cap).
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
    // #[serde(default, skip_serializing_if = "Option::is_none")]
    // pub(crate) builder: Option<BuilderInfo>,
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
    // UsdSend(UsdSend),
    // UpdateLeverage(UpdateLeverage),
    // UpdateIsolatedMargin(UpdateIsolatedMargin),
    Order(BulkOrder),
    Cancel(BulkCancel),
    #[serde(rename = "cancelByCloid")]
    CancelByCloid(BulkCancelByCloid),
    #[serde(rename = "batchModify")]
    BatchModify(BulkModifyStruct),
    // ApproveAgent(ApproveAgent),
    // Withdraw3(Withdraw3),
    // SpotUser(SpotUser),
    // VaultTransfer(VaultTransfer),
    // SpotSend(SpotSend),
    // SetReferrer(SetReferrer),
    // ApproveBuilderFee(ApproveBuilderFee),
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
        // TODO: What if we try to serialize a signature where
        // the `v` is not normalized?

        // The u64 to u8 cast is safe because `sig.v` can only ever be 27 or 28
        // here. Regarding EIP-155, the modification to `v` happens during tx
        // creation only _after_ the transaction is signed using
        // `ethers_signers::to_eip155_v`.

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
    outcoming_message_tx: UnboundedSender<(WsHyperliquidMessage, Option<ExtraData>)>,
    ws_id: Arc<AtomicU64>,
    pending_posts: PendingPosts,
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
        outcoming_message_tx: UnboundedSender<(WsHyperliquidMessage, Option<ExtraData>)>,
        max_response_duration: Duration,
        ws_id: Arc<AtomicU64>,
        pending_posts: PendingPosts,
        changes_tx: ChangesTx,
    ) -> Self {
        Self {
            key,
            outcoming_message_tx,
            ws_id,
            pending_posts,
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
        // why: unique ws message id matched against pending_posts in the hub fanout task
        let id = self.ws_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel::<PostReply>();
        self.pending_posts.lock().await.insert(id, reply_tx);

        let ws_message = WsHyperliquidMessage::Post { id, request };

        if let Err(err) = self.outcoming_message_tx.send((ws_message, None)) {
            error!(?err, "[hyperliquid] failure sending message");
            self.pending_posts.lock().await.remove(&id);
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

#[async_trait]
impl ExchangeExecution for HyperLiquidPerp {
    async fn post_orders(&self, orders: Vec<(Symbol, OrderInfo)>) -> Result<()> {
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

    async fn cancel_orders(&self, cancels: Vec<(Symbol, OrderReference)>) -> Result<()> {
        let mut oid_cancels = Vec::new();
        let mut cloid_cancels = Vec::new();

        for (asset, reference) in cancels {
            match reference {
                OrderReference::ExternalOrderId(oid) => oid_cancels.push((asset, oid)),
                OrderReference::ClientOrderId(cloid) => cloid_cancels.push((asset, cloid)),
            }
        }

        if !oid_cancels.is_empty() {
            let cancels_cloned: Vec<(Symbol, OrderReference)> = oid_cancels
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
            let cancels_cloned: Vec<(Symbol, OrderReference)> = cloid_cancels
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
        modifies: Vec<(Symbol, OrderReference, OrderInfo)>,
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
    /// Generate a monotonic unique nonce based on the given timestamp in milliseconds.
    ///
    /// - If `now_ms` is greater than the last nonce, it returns `now_ms`.
    /// - Otherwise, it increments from the last known nonce to ensure monotonicity.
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

#[cfg(test)]
mod test {
    use crate::{
        assets::hip3_asset_id,
        execution::{
            market_slippage_price, round_to_5_sig_figs, sign_l1_action, Actions, BulkOrder, Limit,
            Order, OrderRequest, Tif,
        },
        http::HttpClient,
        ws::{Payload, PostRequest, RequestType, WsHyperliquidMessage},
    };
    use alloy::{primitives::B256, signers::local::PrivateKeySigner};
    use anyhow::Result;
    use chrono::Utc;
    use rengine_types::Side;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use std::str::FromStr;

    #[test]
    fn market_slippage_crosses_through_touch_and_respects_5_sig_figs() {
        // Ask: market sell — limit must be below the touch, but still a valid 5-sig-fig price.
        assert_eq!(market_slippage_price(dec!(2032.6), Side::Ask), dec!(1931));
        // Bid: market buy — limit must be above the touch.
        assert_eq!(market_slippage_price(dec!(2032.6), Side::Bid), dec!(2134.2));
        // Triple-digit price.
        assert_eq!(market_slippage_price(dec!(94.355), Side::Ask), dec!(89.637));
        assert_eq!(market_slippage_price(dec!(94.355), Side::Bid), dec!(99.073));
        // Integer price stays an integer (HL always allows integer prices).
        assert_eq!(market_slippage_price(dec!(67000), Side::Bid), dec!(70350));
    }

    #[test]
    fn round_to_5_sig_figs_handles_zero_and_negatives() {
        assert_eq!(round_to_5_sig_figs(dec!(0)), dec!(0));
        assert_eq!(round_to_5_sig_figs(dec!(123.456789)), dec!(123.46));
        assert_eq!(round_to_5_sig_figs(dec!(-123.456789)), dec!(-123.46));
    }

    fn get_wallet() -> Result<PrivateKeySigner> {
        "e908f86dbb4d55ac876378565aafeabc187f6690f046459397b17d9b9a19688e"
            .parse()
            .map_err(Into::into)
    }

    fn get_hotwallet() -> Result<PrivateKeySigner> {
        todo!();
    }

    #[tokio::test]
    async fn test_sign_l1_action() -> Result<()> {
        let wallet = get_wallet()?;
        let connection_id =
            B256::from_str("0xde6c4037798a4434ca03cd05f00e3b803126221375cd1e7eaaaf041768be06eb")?;

        let expected_mainnet_sig = "fa8a41f6a3fa728206df80801a83bcbfbab08649cd34d9c0bfba7c7b2f99340f53a00226604567b98a1492803190d65a201d6805e5831b7044f17fd530aec7841c";

        let signature_to_string = sign_l1_action(&wallet, connection_id).await?.to_string();

        assert_eq!(signature_to_string, expected_mainnet_sig);

        Ok(())
    }

    #[ignore]
    #[tokio::test]
    async fn test_order_serialize_and_signature() -> Result<()> {
        let wallet = get_hotwallet()?;

        let order = OrderRequest {
            asset: 1,
            is_buy: true,
            limit_px: dec!(1800),
            sz: dec!(0.0061),
            reduce_only: false,
            order_type: Order::Limit(Limit { tif: Tif::Gtc }),
            cloid: None,
        };

        let order_str = serde_json::to_string(&order).unwrap();
        println!("{order_str}");

        let action = Actions::Order(BulkOrder {
            orders: vec![order],
            grouping: "na".to_string(),
        });

        let action_str = serde_json::to_string(&action).unwrap();
        println!("{action_str}");

        let nonce = Utc::now().timestamp_millis() as u64;
        let connection_id = action.hash(nonce, None)?;

        let signature = sign_l1_action(&wallet, connection_id).await?;

        let payload = Payload {
            action,
            nonce,
            signature,
        };

        let request = PostRequest {
            request_type: RequestType::Action,
            payload,
        };
        let ws_message = WsHyperliquidMessage::Post { id: 1, request };
        let ws_message_str = serde_json::to_string(&ws_message).unwrap();

        println!("{ws_message_str}");

        Ok(())
    }

    /// Live HIP-3 order placement against mainnet. Reads configuration from
    /// env so the secret never lands in a committed string:
    ///
    /// ```text
    /// HYPERLIQUID_PRIVATE_KEY  = 0x.. (64 hex chars, the agent/API wallet)
    /// HYPERLIQUID_HIP3_DEX     = dex name from perpDexs (e.g. "test")
    /// HYPERLIQUID_HIP3_COIN    = coin name inside that dex's meta (e.g. "ABC")
    /// HYPERLIQUID_HIP3_PX      = limit price, decimal string
    /// HYPERLIQUID_HIP3_SZ      = size in base units, decimal string
    /// HYPERLIQUID_HIP3_IS_BUY  = "true" | "false" (default: true)
    /// ```
    ///
    /// Pick a price deep on the passive side of the book so the order rests
    /// rather than executing — this test is for plumbing, not for moving the
    /// market. The response is printed for inspection.
    #[ignore]
    #[tokio::test]
    async fn test_hip3_place_order_live() -> Result<()> {
        use serde_json::json;
        use std::env;

        let pk = env::var("HYPERLIQUID_PRIVATE_KEY")
            .expect("set HYPERLIQUID_PRIVATE_KEY to the agent wallet key (hex)");
        let dex = env::var("HYPERLIQUID_HIP3_DEX")
            .expect("set HYPERLIQUID_HIP3_DEX to the builder-deployed dex name");
        let coin = env::var("HYPERLIQUID_HIP3_COIN")
            .expect("set HYPERLIQUID_HIP3_COIN to a coin inside that dex");
        let px: Decimal = env::var("HYPERLIQUID_HIP3_PX")
            .expect("set HYPERLIQUID_HIP3_PX (decimal string)")
            .parse()?;
        let sz: Decimal = env::var("HYPERLIQUID_HIP3_SZ")
            .expect("set HYPERLIQUID_HIP3_SZ (decimal string)")
            .parse()?;
        let is_buy = env::var("HYPERLIQUID_HIP3_IS_BUY")
            .map(|v| v != "false")
            .unwrap_or(true);

        let wallet: PrivateKeySigner = pk.trim_start_matches("0x").parse()?;
        let client = HttpClient::default();

        // Resolve perp_dex_index + position of coin in that dex's meta.
        let perp_dex_index = client.hip3_perp_dex_index(&dex).await?;
        let meta = client.perp_meta_for_dex(&dex).await?;
        let index_in_meta = meta
            .universe
            .iter()
            .position(|e| e.name.as_str() == coin)
            .unwrap_or_else(|| panic!("coin {coin} not in hip3 dex {dex}"));
        let asset_id = hip3_asset_id(perp_dex_index, index_in_meta as u32);
        println!(
            "placing on {dex}:{coin} perp_dex_index={perp_dex_index} index_in_meta={index_in_meta} asset_id={asset_id}"
        );

        let order = OrderRequest {
            asset: asset_id,
            is_buy,
            limit_px: px,
            sz,
            reduce_only: false,
            order_type: Order::Limit(Limit { tif: Tif::Alo }),
            cloid: None,
        };
        let action = Actions::Order(BulkOrder {
            orders: vec![order],
            grouping: "na".to_string(),
        });

        let nonce = Utc::now().timestamp_millis() as u64;
        let connection_id = action.hash(nonce, None)?;
        let signature = sign_l1_action(&wallet, connection_id).await?;

        // Mirror the exchange-endpoint payload shape: {action, nonce, signature}.
        let body = json!({
            "action": action,
            "nonce": nonce,
            "signature": {
                "r": format!("0x{:064x}", signature.r),
                "s": format!("0x{:064x}", signature.s),
                "v": signature.v,
            },
        });

        let resp = client.post_exchange(&body).await?;
        println!("exchange response: {resp}");
        Ok(())
    }
}
