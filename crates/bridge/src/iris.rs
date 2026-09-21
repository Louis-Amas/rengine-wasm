//! Circle Iris API client (CCTP v2): fast-transfer fee tiers and
//! burn-attestation polling.
//!
//! Mirrors the legacy engine's `rebalancer_v2/protocols/cctp.rs` HTTP layer:
//! `GET /v2/burn/USDC/fees/{src}/{dst}` picks the fast tier
//! (`finalityThreshold <= 1000`), and `GET /v2/messages/{srcDomain}?transactionHash=…`
//! is polled every 3 s (300 s budget) until `messages[0].status == "complete"`.

use alloy::hex;
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::time::interval;
use tracing::warn;

/// Production base URL; tests pass their own via [`IrisClient::new`].
pub(crate) const IRIS_BASE_URL: &str = "https://iris-api.circle.com";

/// Circle's fast tier is every `finalityThreshold` at or below this.
const FAST_FINALITY_MAX: u64 = 1000;
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Most attestations land in under 3 minutes; 300 s gives buffer.
const ATTESTATION_BUDGET: Duration = Duration::from_secs(300);

pub(crate) struct IrisClient {
    http: reqwest::Client,
    base_url: String,
}

/// One entry of the `/v2/burn/USDC/fees` response.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FeeTier {
    pub(crate) finality_threshold: u64,
    /// Fee in bps; Iris has served both integers and floats here.
    pub(crate) minimum_fee: serde_json::Number,
}

/// Iris has served both a bare array and a `{ "data": [...] }` wrapper.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum FeeResponse {
    List(Vec<FeeTier>),
    Wrapper { data: Vec<FeeTier> },
}

impl FeeResponse {
    fn into_tiers(self) -> Vec<FeeTier> {
        match self {
            Self::List(tiers) => tiers,
            Self::Wrapper { data } => data,
        }
    }
}

/// A completed attestation: the opaque blobs `receiveMessage` needs plus the
/// durable CCTP nonce (the bridge's `transfer_id`).
#[derive(Debug, Clone)]
pub(crate) struct Attestation {
    pub(crate) message: Vec<u8>,
    pub(crate) attestation: Vec<u8>,
    pub(crate) nonce: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MessagesResponse {
    messages: Vec<IrisMessage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IrisMessage {
    /// `pending_confirmations` → … → `complete`.
    status: String,
    /// `0x…` hex blob once complete.
    message: Option<String>,
    /// `"PENDING"` until ready, then `0x…` hex.
    attestation: Option<String>,
    decoded_message: Option<DecodedMessage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DecodedMessage {
    /// Unique CCTP transfer identifier.
    nonce: String,
}

impl IrisClient {
    pub(crate) fn new(http: reqwest::Client, base_url: &str) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    /// Fee (bps) of the fast tier for a `src → dst` USDC burn.
    pub(crate) async fn fast_fee_bps(&self, src_domain: u32, dst_domain: u32) -> Result<u64> {
        let url = format!(
            "{}/v2/burn/USDC/fees/{src_domain}/{dst_domain}",
            self.base_url
        );
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .context("Iris fee request failed")?
            .error_for_status()
            .context("Iris fee request returned an error status")?
            .json::<FeeResponse>()
            .await
            .context("Iris fee response JSON parse")?;
        select_fast_fee_bps(&response.into_tiers())
    }

    /// Poll until the attestation for `burn_tx_hash` is complete.
    pub(crate) async fn wait_for_attestation(
        &self,
        src_domain: u32,
        burn_tx_hash: &str,
    ) -> Result<Attestation> {
        let url = format!("{}/v2/messages/{src_domain}", self.base_url);
        let deadline = Instant::now() + ATTESTATION_BUDGET;
        let mut ticker = interval(POLL_INTERVAL);
        loop {
            ticker.tick().await;
            if Instant::now() >= deadline {
                bail!("timed out waiting for Iris attestation of {burn_tx_hash}");
            }
            let response = match self
                .http
                .get(&url)
                .query(&[("transactionHash", burn_tx_hash)])
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    warn!("Iris attestation request failed: {e}");
                    continue;
                }
            };
            // Iris 404s until the burn is indexed; any non-success is a retry.
            if !response.status().is_success() {
                continue;
            }
            let body = match response.text().await {
                Ok(text) => text,
                Err(e) => {
                    warn!("failed to read Iris attestation body: {e}");
                    continue;
                }
            };
            let parsed = match serde_json::from_str::<MessagesResponse>(&body) {
                Ok(parsed) => parsed,
                Err(e) => {
                    warn!(body = %body, "failed to parse Iris attestation response: {e}");
                    continue;
                }
            };
            match extract_complete(parsed) {
                Ok(Some(attestation)) => return Ok(attestation),
                Ok(None) => {}
                Err(e) => warn!("malformed complete Iris message: {e:#}"),
            }
        }
    }
}

/// Pick the fast tier (`finalityThreshold <= 1000`) and return its fee bps.
pub(crate) fn select_fast_fee_bps(tiers: &[FeeTier]) -> Result<u64> {
    if tiers.is_empty() {
        bail!("CCTP: Iris fees array is empty");
    }
    let tier = tiers
        .iter()
        .find(|t| t.finality_threshold <= FAST_FINALITY_MAX)
        .ok_or_else(|| {
            anyhow!("CCTP: no fast fee tier (finalityThreshold <= {FAST_FINALITY_MAX})")
        })?;
    number_to_bps(&tier.minimum_fee)
}

/// Iris serves `minimumFee` as either an integer or a float; convert without
/// float casts by round-tripping through `Decimal`.
fn number_to_bps(fee: &serde_json::Number) -> Result<u64> {
    if let Some(bps) = fee.as_u64() {
        return Ok(bps);
    }
    let decimal: rust_decimal::Decimal = fee
        .to_string()
        .parse()
        .with_context(|| format!("invalid minimumFee: {fee}"))?;
    decimal
        .round()
        .to_string()
        .parse::<u64>()
        .with_context(|| format!("minimumFee out of range: {fee}"))
}

/// `Some(attestation)` when `messages[0]` is complete, `None` while pending.
pub(crate) fn extract_complete(response: MessagesResponse) -> Result<Option<Attestation>> {
    let Some(message) = response.messages.into_iter().next() else {
        return Ok(None);
    };
    if message.status != "complete" {
        return Ok(None);
    }
    let message_hex = message
        .message
        .ok_or_else(|| anyhow!("complete Iris message missing 'message'"))?;
    let attestation_hex = message
        .attestation
        .ok_or_else(|| anyhow!("complete Iris message missing 'attestation'"))?;
    let decoded_message = hex::decode(&message_hex).context("message hex decode")?;
    let decoded_attestation = hex::decode(&attestation_hex).context("attestation hex decode")?;
    Ok(Some(Attestation {
        message: decoded_message,
        attestation: decoded_attestation,
        nonce: message.decoded_message.map(|d| d.nonce),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shape mirrors a real Iris v2 fees response (bare list form).
    const FEES_LIST_FIXTURE: &str = r#"[
        { "finalityThreshold": 1000, "minimumFee": 1 },
        { "finalityThreshold": 2000, "minimumFee": 0 }
    ]"#;

    /// Wrapper form with a float fee.
    const FEES_WRAPPER_FIXTURE: &str = r#"{ "data": [
        { "finalityThreshold": 2000, "minimumFee": 0 },
        { "finalityThreshold": 500, "minimumFee": 14.0 }
    ] }"#;

    /// Shape mirrors a real Iris v2 messages response once complete.
    const ATTESTATION_COMPLETE_FIXTURE: &str = r#"{
        "messages": [
            {
                "message": "0xdeadbeef",
                "eventNonce": "1",
                "attestation": "0xc0ffee",
                "decodedMessage": {
                    "sourceDomain": "3",
                    "destinationDomain": "6",
                    "nonce": "0x1111111111111111111111111111111111111111111111111111111111111111",
                    "sender": "0x0000000000000000000000000000000000000001",
                    "recipient": "0x0000000000000000000000000000000000000002"
                },
                "cctpVersion": 2,
                "status": "complete"
            }
        ]
    }"#;

    const ATTESTATION_PENDING_FIXTURE: &str = r#"{
        "messages": [
            {
                "attestation": "PENDING",
                "cctpVersion": 2,
                "status": "pending_confirmations"
            }
        ]
    }"#;

    #[test]
    fn selects_fast_tier_from_list() {
        let parsed: FeeResponse = serde_json::from_str(FEES_LIST_FIXTURE).expect("parse");
        let bps = select_fast_fee_bps(&parsed.into_tiers()).expect("select");
        assert_eq!(bps, 1);
    }

    #[test]
    fn selects_fast_tier_from_wrapper_and_rounds_float_fee() {
        let parsed: FeeResponse = serde_json::from_str(FEES_WRAPPER_FIXTURE).expect("parse");
        let bps = select_fast_fee_bps(&parsed.into_tiers()).expect("select");
        assert_eq!(bps, 14);
    }

    #[test]
    fn no_fast_tier_errors() {
        let tiers = vec![FeeTier {
            finality_threshold: 2000,
            minimum_fee: serde_json::Number::from(0u64),
        }];
        assert!(select_fast_fee_bps(&tiers).is_err());
    }

    #[test]
    fn empty_tiers_errors() {
        assert!(select_fast_fee_bps(&[]).is_err());
    }

    #[test]
    fn complete_attestation_parses_blobs_and_nonce() {
        let parsed: MessagesResponse =
            serde_json::from_str(ATTESTATION_COMPLETE_FIXTURE).expect("parse");
        let attestation = extract_complete(parsed)
            .expect("extract")
            .expect("complete");
        assert_eq!(attestation.message, vec![0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(attestation.attestation, vec![0xc0, 0xff, 0xee]);
        assert_eq!(
            attestation.nonce.as_deref(),
            Some("0x1111111111111111111111111111111111111111111111111111111111111111")
        );
    }

    #[test]
    fn pending_attestation_yields_none() {
        let parsed: MessagesResponse =
            serde_json::from_str(ATTESTATION_PENDING_FIXTURE).expect("parse");
        assert!(extract_complete(parsed).expect("extract").is_none());
    }
}
