//! `LayerZero` Scan delivery poller, shared by the Stargate and OFT flows.
//!
//! `GET /v1/messages/tx/{srcTxHash}` until the message carries a destination
//! tx (the legacy engine keyed on the destination hash appearing, which is
//! how DELIVERED surfaces; SUCCEEDED/CONFIRMED variants are covered by the
//! same rule), bailing hard on FAILED. Exponential backoff from 10 s capped
//! at 60 s, ~75 min total budget.

use crate::{amounts::from_base_units, received_amount, BridgeCtx, DstOutcome};
use alloy::primitives::{Address, B256};
use anyhow::{bail, Result};
use rengine_types::PendingBridge;
use reqwest::header::ACCEPT;
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::time::sleep;
use tracing::{debug, info, warn};

/// Production base URL; tests parse fixtures directly.
pub(crate) const LZSCAN_BASE_URL: &str = "https://scan.layerzero-api.com";

const INITIAL_DELAY: Duration = Duration::from_secs(10);
const MAX_DELAY: Duration = Duration::from_secs(60);
/// `LayerZero` bus routes can take a long while; 75 minutes mirrors legacy.
const DELIVERY_BUDGET: Duration = Duration::from_secs(75 * 60);

pub(crate) struct LzScanClient {
    http: reqwest::Client,
    base_url: String,
}

/// A delivered message: destination tx hash + the `LayerZero` guid used as the
/// bridge's durable `transfer_id`.
#[derive(Debug, Clone)]
pub(crate) struct Delivery {
    pub(crate) dst_tx_hash: String,
    pub(crate) guid: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ScanResponse {
    data: Vec<ScanMessage>,
}

#[derive(Debug, Deserialize)]
struct ScanMessage {
    #[serde(default)]
    guid: Option<String>,
    status: ScanStatus,
    destination: Option<ScanDestination>,
}

#[derive(Debug, Deserialize)]
struct ScanStatus {
    name: String,
}

#[derive(Debug, Deserialize)]
struct ScanDestination {
    tx: Option<ScanTx>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanTx {
    tx_hash: String,
}

impl LzScanClient {
    pub(crate) fn new(http: reqwest::Client, base_url: &str) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    /// Poll until the message for `src_tx_hash` is delivered (or FAILED /
    /// budget exhausted).
    pub(crate) async fn wait_for_delivery(&self, src_tx_hash: &str) -> Result<Delivery> {
        let url = format!("{}/v1/messages/tx/{src_tx_hash}", self.base_url);
        let start = Instant::now();
        let mut delay = INITIAL_DELAY;
        loop {
            // Transient errors surface as Ok(None); Err is terminal (FAILED).
            if let Some(delivery) = self.poll_once(&url).await? {
                return Ok(delivery);
            }
            if start.elapsed() >= DELIVERY_BUDGET {
                bail!("timed out waiting for LayerZero delivery of {src_tx_hash} (> {DELIVERY_BUDGET:?})");
            }
            sleep(delay).await;
            delay = (delay * 2).min(MAX_DELAY);
        }
    }

    async fn poll_once(&self, url: &str) -> Result<Option<Delivery>> {
        let response = match self
            .http
            .get(url)
            .header(ACCEPT, "application/json")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!("LayerZero scan request failed: {e}");
                return Ok(None);
            }
        };
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            debug!("LayerZero scan: message not indexed yet");
            return Ok(None);
        }
        if !response.status().is_success() {
            warn!(status = %response.status(), "LayerZero scan returned non-success");
            return Ok(None);
        }
        let body = match response.json::<ScanResponse>().await {
            Ok(body) => body,
            Err(e) => {
                warn!("invalid JSON from LayerZero scan: {e}");
                return Ok(None);
            }
        };
        delivery_from_response(body)
    }
}

/// `Ok(Some)` once the destination tx is known, `Ok(None)` while in flight,
/// `Err` when `LayerZero` marks the message FAILED.
pub(crate) fn delivery_from_response(response: ScanResponse) -> Result<Option<Delivery>> {
    let Some(message) = response.data.into_iter().next() else {
        return Ok(None);
    };
    if message.status.name.eq_ignore_ascii_case("FAILED") {
        bail!("LayerZero destination tx failed");
    }
    let dst_tx_hash = message.destination.and_then(|d| d.tx).map(|t| t.tx_hash);
    Ok(dst_tx_hash.map(|dst_tx_hash| Delivery {
        dst_tx_hash,
        guid: message.guid,
    }))
}

/// Shared destination leg for the LayerZero-tracked protocols (Stargate v2 +
/// OFT): wait for delivery, backfill the guid as `transfer_id`, then decode
/// the delivered ERC20 amount from the destination receipt.
pub(crate) async fn complete_via_lzscan(
    ctx: &BridgeCtx,
    pending: &mut PendingBridge,
    src_tx_hash: &str,
    dst_token: Address,
    dst_decimals: u8,
) -> Result<DstOutcome> {
    let scan = LzScanClient::new(ctx.http.clone(), LZSCAN_BASE_URL);
    let delivery = scan.wait_for_delivery(src_tx_hash).await?;
    info!(
        %src_tx_hash,
        dst_tx_hash = %delivery.dst_tx_hash,
        "LayerZero message delivered"
    );

    if let Some(guid) = &delivery.guid {
        if pending.transfer_id.as_deref() != Some(guid.as_str()) {
            if let Err(e) = ctx
                .repo
                .set_bridge_transfer_id(
                    pending.request.protocol,
                    src_tx_hash.to_string(),
                    guid.clone(),
                )
                .await
            {
                warn!(%src_tx_hash, "failed to backfill LayerZero guid: {e:#}");
            }
            pending.transfer_id = Some(guid.clone());
        }
    }

    let recipient = ctx.dst_executor.monitored_address();
    let received = match delivery.dst_tx_hash.parse::<B256>() {
        Ok(hash) => match received_amount(&ctx.dst_provider, hash, dst_token, recipient).await {
            Some(units) => match from_base_units(units, dst_decimals) {
                Ok(amount) => Some(amount),
                Err(e) => {
                    warn!("received amount conversion failed: {e:#}");
                    None
                }
            },
            None => None,
        },
        Err(e) => {
            warn!(dst_tx_hash = %delivery.dst_tx_hash, "unparseable destination tx hash: {e}");
            None
        }
    };

    Ok(DstOutcome {
        dst_tx_hash: delivery.dst_tx_hash,
        received,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shape mirrors a real `LayerZero` scan response for a delivered message.
    const DELIVERED_FIXTURE: &str = r#"{
        "data": [
            {
                "pathway": { "srcEid": 30110, "dstEid": 30184 },
                "guid": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "source": { "tx": { "txHash": "0xsrc" } },
                "destination": {
                    "status": "SUCCEEDED",
                    "tx": { "txHash": "0x2222222222222222222222222222222222222222222222222222222222222222" }
                },
                "status": { "name": "DELIVERED", "message": "Message delivered" }
            }
        ]
    }"#;

    const INFLIGHT_FIXTURE: &str = r#"{
        "data": [
            {
                "guid": "0xbbbb",
                "status": { "name": "INFLIGHT" }
            }
        ]
    }"#;

    const FAILED_FIXTURE: &str = r#"{
        "data": [
            {
                "guid": "0xcccc",
                "status": { "name": "FAILED" },
                "destination": { "tx": { "txHash": "0xdead" } }
            }
        ]
    }"#;

    #[test]
    fn delivered_yields_dst_tx_and_guid() {
        let parsed: ScanResponse = serde_json::from_str(DELIVERED_FIXTURE).expect("parse");
        let delivery = delivery_from_response(parsed)
            .expect("no failure")
            .expect("delivered");
        assert_eq!(
            delivery.dst_tx_hash,
            "0x2222222222222222222222222222222222222222222222222222222222222222"
        );
        assert_eq!(
            delivery.guid.as_deref(),
            Some("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn inflight_yields_none() {
        let parsed: ScanResponse = serde_json::from_str(INFLIGHT_FIXTURE).expect("parse");
        assert!(delivery_from_response(parsed)
            .expect("no failure")
            .is_none());
    }

    #[test]
    fn failed_is_a_hard_error() {
        let parsed: ScanResponse = serde_json::from_str(FAILED_FIXTURE).expect("parse");
        assert!(delivery_from_response(parsed).is_err());
    }

    #[test]
    fn empty_data_yields_none() {
        let parsed: ScanResponse = serde_json::from_str(r#"{ "data": [] }"#).expect("parse");
        assert!(delivery_from_response(parsed)
            .expect("no failure")
            .is_none());
    }
}
