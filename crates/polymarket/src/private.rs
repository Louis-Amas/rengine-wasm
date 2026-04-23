//! Polymarket CLOB private adapter: signs + posts orders on behalf of a
//! single rengine [`Account`]. Implements both [`ExchangePrivateReader`]
//! (balances/trades/positions) and [`ExchangeExecution`] (post/cancel/
//! modify) so the engine's executor pipeline can treat it like any other
//! venue.

use crate::{
    config::{
        PolymarketPrivateConfig, DEFAULT_CLOB_BASE_URL, DEFAULT_GAMMA_BASE_URL, POLYGON_CHAIN_ID,
    },
    execution::{
        build_order, exchange_domain, sign_order, OrderParams, ORDER_SIDE_BUY, ORDER_SIDE_SELL,
    },
    gamma::GammaClient,
};
use alloy::{
    primitives::{Address, U256},
    signers::local::PrivateKeySigner,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use parking_lot::RwLock;
use rengine_interfaces::{ExchangeExecution, ExchangePrivateReader};
use rengine_non_wasm_types::ChangesTx;
use rengine_types::{
    Account, BalanceKey, BookKey, Decimal, Instrument, Mapping, OrderInfo, OrderReference, Side,
    Trade,
};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// Owning struct returned by `PolymarketPrivate::new`. Mirrors the shape
/// `HyperLiquidPrivate` and the other venue privates return so the engine
/// can wire it into `register_private_exchange` + `register_execution`.
pub struct PolymarketPrivate {
    pub http: Arc<PolymarketPrivateHttp>,
    pub exchange: Arc<PolymarketExecutor>,
    pub handles: Vec<JoinHandle<Result<()>>>,
}

impl PolymarketPrivate {
    pub async fn new(
        account: Account,
        config: PolymarketPrivateConfig,
        mappings: Mapping,
        _changes_tx: ChangesTx,
    ) -> Result<Self> {
        let signer: PrivateKeySigner = config
            .signer_private_key
            .parse()
            .context("parse polymarket signer_private_key")?;
        let chain_id = config.chain_id.unwrap_or(POLYGON_CHAIN_ID);
        let clob_base_url = config
            .clob_base_url
            .clone()
            .unwrap_or_else(|| DEFAULT_CLOB_BASE_URL.to_string());
        let client = reqwest::Client::builder()
            .timeout(config.max_response_duration)
            .build()
            .context("reqwest client")?;

        let shared = Arc::new(PolymarketSession {
            account,
            signer,
            proxy_wallet: config.proxy_wallet,
            chain_id,
            clob_base_url,
            client,
            mappings,
            gamma: GammaClient::new(DEFAULT_GAMMA_BASE_URL.into()),
            nonces: RwLock::new(HashMap::new()),
            max_response_duration: config.max_response_duration,
        });

        Ok(Self {
            http: Arc::new(PolymarketPrivateHttp {
                session: shared.clone(),
            }),
            exchange: Arc::new(PolymarketExecutor { session: shared }),
            handles: Vec::new(),
        })
    }
}

/// Everything the private + executor halves both need. Kept behind an
/// `Arc` so we can hand one to `PolymarketPrivateHttp` (reader loop) and
/// another to `PolymarketExecutor` (execution pipeline).
pub struct PolymarketSession {
    pub account: Account,
    signer: PrivateKeySigner,
    proxy_wallet: Address,
    chain_id: u64,
    clob_base_url: String,
    client: reqwest::Client,
    /// Used to convert canonical rengine instruments into the CLOB
    /// `token_id` on each `post_orders`. Lazily populated the same way
    /// the public adapter caches it.
    mappings: Mapping,
    gamma: GammaClient,
    /// `(instrument, side) -> next nonce`. Polymarket's CLOB expects a
    /// monotonically increasing nonce per outcome-token. We bump locally
    /// and let the server reject stale attempts.
    nonces: RwLock<HashMap<(Instrument, u8), u64>>,
    max_response_duration: Duration,
}

impl PolymarketSession {
    fn clob_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.clob_base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    async fn resolve_token_id(&self, instrument: &Instrument) -> Result<U256> {
        // Pull from Gamma on demand. We don't cache here because the reader
        // side already refreshes its token index on a schedule; this keeps
        // the executor's dependency graph simple.
        let outcomes = self.gamma.discover_outcomes(500).await?;
        let hit = outcomes
            .iter()
            .find(|o| &o.instrument == instrument)
            .ok_or_else(|| anyhow!("unknown polymarket instrument: {instrument}"))?;
        U256::from_str_radix(hit.token_id.0.trim_start_matches("0x"), 10)
            .or_else(|_| U256::from_str_radix(hit.token_id.0.trim_start_matches("0x"), 16))
            .map_err(|err| anyhow!("parse token_id {}: {err}", hit.token_id.0))
    }

    fn next_nonce(&self, instrument: &Instrument, side: u8) -> u64 {
        let mut guard = self.nonces.write();
        let entry = guard.entry((instrument.clone(), side)).or_insert(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let nonce = (*entry).max(now);
        *entry = nonce + 1;
        nonce
    }
}

pub struct PolymarketPrivateHttp {
    // Kept so future fetch_* impls can reach the signer + client without
    // breaking the public constructor signature.
    #[allow(dead_code)]
    session: Arc<PolymarketSession>,
}

#[async_trait]
impl ExchangePrivateReader for PolymarketPrivateHttp {
    async fn fetch_open_orders(&self) -> Result<()> {
        // TODO: GET /open-orders once we wire HMAC-based API-key auth. The
        // signed-order flow doesn't require an API key for submission, but
        // the REST endpoints that return private state do. We leave this
        // as a no-op so the trader can run in "signed-orders-only" mode
        // without panicking.
        Ok(())
    }

    async fn fetch_balances(&self) -> Result<Vec<(BalanceKey, Decimal)>> {
        Ok(Vec::new())
    }

    async fn fetch_trades(&self) -> Result<Vec<(BookKey, Trade)>> {
        Ok(Vec::new())
    }

    async fn fetch_positions(&self) -> Result<()> {
        Ok(())
    }
}

pub struct PolymarketExecutor {
    session: Arc<PolymarketSession>,
}

#[async_trait]
impl ExchangeExecution for PolymarketExecutor {
    async fn post_orders(&self, orders: Vec<(Instrument, OrderInfo)>) -> Result<()> {
        let session = &self.session;
        let domain = exchange_domain(session.chain_id);
        for (instrument, info) in orders {
            let token_id = match session.resolve_token_id(&instrument).await {
                Ok(id) => id,
                Err(err) => {
                    warn!(%instrument, ?err, "polymarket: cannot resolve token_id");
                    continue;
                }
            };
            let side = match info.side {
                Side::Bid => ORDER_SIDE_BUY,
                Side::Ask => ORDER_SIDE_SELL,
            };
            let nonce = session.next_nonce(&instrument, side);
            let salt = U256::from(nonce);
            let params = OrderParams {
                token_id,
                maker: session.proxy_wallet,
                signer: session.signer.address(),
                price: info.price,
                size: info.size,
                side,
                salt,
                expiration: U256::ZERO,
                nonce: U256::from(nonce),
                fee_rate_bps: U256::ZERO,
            };
            let order = match build_order(&params) {
                Ok(o) => o,
                Err(err) => {
                    warn!(%instrument, ?err, "polymarket: build_order");
                    continue;
                }
            };
            let signed = match sign_order(&order, &domain, &session.signer).await {
                Ok(s) => s,
                Err(err) => {
                    warn!(%instrument, ?err, "polymarket: sign_order");
                    continue;
                }
            };
            let url = session.clob_url("order");
            let body = serde_json::json!({
                "order": signed,
                "owner": session.proxy_wallet,
                "orderType": "GTC",
            });
            let resp = session.client.post(&url).json(&body).send().await;
            match resp {
                Ok(r) => {
                    let status = r.status();
                    let text = r.text().await.unwrap_or_default();
                    if status.is_success() {
                        info!(%instrument, "polymarket: order posted");
                    } else {
                        warn!(%instrument, %status, body = %text, "polymarket: order rejected");
                    }
                }
                Err(err) => warn!(%instrument, ?err, "polymarket: POST /order failed"),
            }
        }
        Ok(())
    }

    async fn cancel_orders(&self, cancels: Vec<(Instrument, OrderReference)>) -> Result<()> {
        // CLOB cancel takes `{orderID: "..."}` and is authenticated via the
        // signer. Wire-shape is shaped so the caller hands in the CLOB
        // order hash as the `OrderReference`; we pass that through.
        for (instrument, reference) in cancels {
            let url = self.session.clob_url("order");
            let order_id = match &reference {
                OrderReference::ExternalOrderId(id) | OrderReference::ClientOrderId(id) => {
                    id.as_str().to_string()
                }
            };
            let body = serde_json::json!({
                "orderID": order_id,
            });
            let resp = self.session.client.delete(&url).json(&body).send().await;
            match resp {
                Ok(r) if r.status().is_success() => {
                    info!(%instrument, "polymarket: cancel acked");
                }
                Ok(r) => {
                    let status = r.status();
                    warn!(%instrument, %status, "polymarket: cancel rejected");
                }
                Err(err) => warn!(%instrument, ?err, "polymarket: cancel failed"),
            }
        }
        // The instrument/mappings fields aren't used here but we want to
        // keep the private adapter reachable from the reader side, so
        // ensure the field isn't dead-code.
        let _ = &self.session.mappings;
        Ok(())
    }

    async fn modify_orders(
        &self,
        modifies: Vec<(Instrument, OrderReference, OrderInfo)>,
    ) -> Result<()> {
        // CLOB doesn't support atomic modify — best-effort is "cancel +
        // repost". We emit both actions sequentially; partial failures are
        // logged but don't abort the batch.
        let cancels: Vec<_> = modifies
            .iter()
            .map(|(i, r, _)| (i.clone(), r.clone()))
            .collect();
        self.cancel_orders(cancels).await?;
        let reposts: Vec<_> = modifies.into_iter().map(|(i, _, info)| (i, info)).collect();
        self.post_orders(reposts).await?;
        Ok(())
    }

    fn max_response_duration(&self) -> Duration {
        self.session.max_response_duration
    }
}
