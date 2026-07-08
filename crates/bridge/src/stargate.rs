//! Stargate v2 via the `LayerZero` transfer ("VT") API.
//!
//! Quote: `POST /v1/quotes` (body shape mirrors the legacy engine:
//! `srcChainKey`/`dstChainKey`/`srcTokenAddress`/… + `options.amountType =
//! EXACT_SRC_AMOUNT`). Route selection prefers taxi over bus. Every user step
//! (approval when needed, then the bridge call) is executed in order through
//! the source executor's `execute_confirmed`; the last step's settlement is
//! the deposit tx. Delivery tracking is the shared `LayerZero` scan poller.

use crate::{lzscan::complete_via_lzscan, BridgeCtx, DstOutcome};
use alloy::{
    primitives::{Address, Bytes, U256},
    sol_types::SolValue,
};
use anyhow::{anyhow, bail, Context, Result};
use evm::executor::TxSettlement;
use evm_types::EvmTxRequest;
use rengine_config::{BridgeTokenConfig, StargateChainConfig};
use rengine_types::{ExecutionLabel, PendingBridge};
use serde::{Deserialize, Serialize};
use std::{env, time::Duration};
use tokio::time::sleep;
use tracing::{info, warn};

/// Production base URL; tests build request bodies / parse fixtures directly.
pub(crate) const TRANSFER_API_BASE_URL: &str = "https://transfer.layerzero-api.com";

/// Stargate v2 quantizes to 6 shared decimals for stables; a quote shortfall
/// below one shared-decimal unit is rounding dust, not missing pool capacity.
const STARGATE_SHARED_DECIMALS: u8 = 6;
const MAX_QUOTE_ATTEMPTS: u32 = 3;

pub(crate) struct StargateClient {
    http: reqwest::Client,
    base_url: String,
    /// Optional `x-api-key` for the VT API, taken from `LZ_API_KEY` when set.
    api_key: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuoteRequest {
    pub(crate) src_chain_key: String,
    pub(crate) dst_chain_key: String,
    pub(crate) src_token_address: Address,
    pub(crate) dst_token_address: Address,
    pub(crate) src_wallet_address: Address,
    pub(crate) dst_wallet_address: Address,
    /// Base units, decimal string.
    pub(crate) amount: String,
    pub(crate) options: QuoteOptions,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuoteOptions {
    amount_type: String,
    fee_tolerance: FeeTolerance,
}

#[derive(Debug, Serialize)]
struct FeeTolerance {
    #[serde(rename = "type")]
    tolerance_type: String,
    amount: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct QuoteResponse {
    pub(crate) quotes: Vec<Quote>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Quote {
    pub(crate) id: String,
    /// Raw amount the route can actually bridge — may be less than requested
    /// when pool capacity is constrained.
    pub(crate) src_amount: String,
    pub(crate) route_steps: Vec<RouteStep>,
    pub(crate) user_steps: Vec<UserStep>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RouteStep {
    #[serde(rename = "type")]
    pub(crate) route_type: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub(crate) enum UserStep {
    #[serde(rename = "TRANSACTION")]
    Transaction {
        description: String,
        transaction: TransactionWrapper,
    },
    /// Signature-based steps (e.g. AORI) — not executable transactions.
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TransactionWrapper {
    pub(crate) encoded: EncodedTx,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct EncodedTx {
    pub(crate) data: Bytes,
    pub(crate) to: Address,
    /// Native value in wei as decimal string. Absent on approval steps.
    pub(crate) value: Option<String>,
}

/// One side (source or destination) of a quote request.
pub(crate) struct QuoteLeg {
    pub(crate) chain_key: String,
    pub(crate) token: Address,
    pub(crate) wallet: Address,
}

/// Build the VT quote body. The slippage tolerance is expressed as whole
/// percent (the API's `feeTolerance` unit), rounded up from bps with a floor
/// of 1%.
pub(crate) fn quote_request(
    src: QuoteLeg,
    dst: QuoteLeg,
    amount: U256,
    max_slippage_bps: u32,
) -> QuoteRequest {
    QuoteRequest {
        src_chain_key: src.chain_key,
        dst_chain_key: dst.chain_key,
        src_token_address: src.token,
        dst_token_address: dst.token,
        src_wallet_address: src.wallet,
        dst_wallet_address: dst.wallet,
        amount: amount.to_string(),
        options: QuoteOptions {
            amount_type: "EXACT_SRC_AMOUNT".to_string(),
            fee_tolerance: FeeTolerance {
                tolerance_type: "PERCENT".to_string(),
                amount: fee_tolerance_percent(max_slippage_bps),
            },
        },
    }
}

/// bps → whole percent, rounded up, min 1.
pub(crate) const fn fee_tolerance_percent(bps: u32) -> u64 {
    let percent = (bps as u64).div_ceil(100);
    if percent == 0 {
        1
    } else {
        percent
    }
}

fn is_taxi(route_type: &str) -> bool {
    route_type == "STARGATE_V2_TAXI" || route_type == "stargate/v2/taxi"
}

fn is_bus(route_type: &str) -> bool {
    route_type == "STARGATE_V2_BUS" || route_type == "stargate/v2/bus"
}

/// Prefer taxi over bus; skip quotes with neither (e.g. AORI).
pub(crate) fn select_route(quotes: Vec<Quote>) -> Result<Quote> {
    quotes
        .into_iter()
        .filter(|q| {
            q.route_steps
                .iter()
                .any(|s| is_taxi(&s.route_type) || is_bus(&s.route_type))
        })
        .min_by_key(|q| u8::from(!q.route_steps.iter().any(|s| is_taxi(&s.route_type))))
        .ok_or_else(|| anyhow!("stargate: no Stargate V2 routes returned"))
}

/// Bail when the quote can bridge a full shared-decimal unit less than
/// requested (real pool-capacity shortfall); smaller gaps are quantization
/// dust for tokens with more than 6 local decimals.
pub(crate) fn check_pool_capacity(
    requested: U256,
    quoted_src_amount: &str,
    local_decimals: u8,
) -> Result<()> {
    let quoted = quoted_src_amount
        .parse::<U256>()
        .with_context(|| format!("stargate: invalid srcAmount in quote: '{quoted_src_amount}'"))?;
    let sd_unit = if local_decimals > STARGATE_SHARED_DECIMALS {
        U256::from(10u64).pow(U256::from(local_decimals - STARGATE_SHARED_DECIMALS))
    } else {
        U256::from(1u64)
    };
    let shortfall = requested.saturating_sub(quoted);
    if shortfall >= sd_unit {
        bail!(
            "stargate: pool capacity insufficient; requested {requested} but quote can only bridge {quoted}"
        );
    }
    Ok(())
}

impl StargateClient {
    pub(crate) fn new(http: reqwest::Client, base_url: &str) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: env::var("LZ_API_KEY").ok(),
        }
    }

    /// POST the quote with retry on 5xx/timeout (3 attempts, linear backoff).
    /// 4xx is not retried — that's a caller bug.
    pub(crate) async fn quotes(&self, body: &QuoteRequest) -> Result<QuoteResponse> {
        let url = format!("{}/v1/quotes", self.base_url);
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let mut request = self.http.post(&url).json(body);
            if let Some(key) = &self.api_key {
                request = request.header("x-api-key", key);
            }
            match request.send().await {
                Ok(r) if r.status().is_success() => {
                    return r
                        .json::<QuoteResponse>()
                        .await
                        .context("VT API quote JSON parse");
                }
                Ok(r) if r.status().is_server_error() && attempt < MAX_QUOTE_ATTEMPTS => {
                    warn!(status = %r.status(), attempt, "VT API 5xx, retrying");
                    sleep(Duration::from_millis(500 * u64::from(attempt))).await;
                }
                Ok(r) => {
                    let status = r.status();
                    let body = r.text().await.unwrap_or_default();
                    bail!("VT API quote returned {status}: {body}");
                }
                Err(e) if e.is_timeout() && attempt < MAX_QUOTE_ATTEMPTS => {
                    warn!(attempt, "VT API timeout, retrying: {e}");
                    sleep(Duration::from_millis(500 * u64::from(attempt))).await;
                }
                Err(e) => return Err(e).context("VT API quote request"),
            }
        }
    }
}

struct Resolved<'a> {
    src_chain: &'a StargateChainConfig,
    dst_chain: &'a StargateChainConfig,
    src_token: &'a BridgeTokenConfig,
    dst_token: &'a BridgeTokenConfig,
}

fn resolve<'a>(ctx: &'a BridgeCtx, pending: &PendingBridge) -> Result<Resolved<'a>> {
    let src_venue = &pending.request.src.venue;
    let dst_venue = &pending.request.dst.venue;
    let symbol = &pending.request.symbol;
    let src_chain = ctx
        .config
        .stargate
        .get(src_venue)
        .with_context(|| format!("no [bridge.stargate.{src_venue}] config"))?;
    let dst_chain = ctx
        .config
        .stargate
        .get(dst_venue)
        .with_context(|| format!("no [bridge.stargate.{dst_venue}] config"))?;
    let src_token = src_chain
        .tokens
        .get(symbol)
        .with_context(|| format!("no [bridge.stargate.{src_venue}.tokens.{symbol}] config"))?;
    let dst_token = dst_chain
        .tokens
        .get(symbol)
        .with_context(|| format!("no [bridge.stargate.{dst_venue}.tokens.{symbol}] config"))?;
    Ok(Resolved {
        src_chain,
        dst_chain,
        src_token,
        dst_token,
    })
}

fn parse_step_value(value: Option<&str>) -> Result<U256> {
    match value {
        Some(s) if !s.is_empty() && s != "0" => s
            .parse::<U256>()
            .with_context(|| format!("stargate: invalid value string '{s}'")),
        _ => Ok(U256::ZERO),
    }
}

/// Source leg: VT quote → execute every user step in order. Returns the
/// settlement of the last step (the bridge deposit tx).
pub(crate) async fn send_source(
    ctx: &BridgeCtx,
    label: &ExecutionLabel,
    pending: &PendingBridge,
) -> Result<TxSettlement> {
    let resolved = resolve(ctx, pending)?;
    let amount = evm_types::decimal_to_u256_with_scale(
        pending.request.amount,
        u32::from(resolved.src_token.decimals),
    )?;

    let client = StargateClient::new(ctx.http.clone(), TRANSFER_API_BASE_URL);
    let body = quote_request(
        QuoteLeg {
            chain_key: resolved.src_chain.chain_key.clone(),
            token: resolved.src_token.address,
            wallet: ctx.src_executor.monitored_address(),
        },
        QuoteLeg {
            chain_key: resolved.dst_chain.chain_key.clone(),
            token: resolved.dst_token.address,
            wallet: ctx.dst_executor.monitored_address(),
        },
        amount,
        pending.request.max_slippage_bps,
    );
    let quote = select_route(client.quotes(&body).await?.quotes)?;
    check_pool_capacity(amount, &quote.src_amount, resolved.src_token.decimals)?;

    let steps: Vec<(String, EncodedTx)> = quote
        .user_steps
        .into_iter()
        .filter_map(|step| match step {
            UserStep::Transaction {
                description,
                transaction,
            } => Some((description, transaction.encoded)),
            UserStep::Other => None,
        })
        .collect();
    if steps.is_empty() {
        bail!("stargate: quote returned no executable transaction steps");
    }
    info!(%label, quote_id = %quote.id, step_count = steps.len(), "stargate quote received");

    let mut last = None;
    for (description, tx) in steps {
        let value = parse_step_value(tx.value.as_deref())?;
        let request = EvmTxRequest {
            to: tx.to,
            value,
            data: tx.data,
            gas_limit: 0,
        };
        info!(%label, %description, to = %request.to, "submitting stargate step");
        let settlement = ctx
            .src_executor
            .execute_confirmed(label.clone(), request.abi_encode())
            .await
            .with_context(|| format!("stargate step '{description}' failed"))?;
        last = Some(settlement);
    }
    last.ok_or_else(|| anyhow!("stargate: no steps executed"))
}

/// Destination leg: shared `LayerZero` scan wait + received-amount decode.
pub(crate) async fn complete(
    ctx: &BridgeCtx,
    pending: &mut PendingBridge,
    src_tx_hash: &str,
) -> Result<DstOutcome> {
    let (dst_token_address, dst_token_decimals) = {
        let resolved = resolve(ctx, pending)?;
        (resolved.dst_token.address, resolved.dst_token.decimals)
    };
    complete_via_lzscan(
        ctx,
        pending,
        src_tx_hash,
        dst_token_address,
        dst_token_decimals,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    /// Shape mirrors a real VT API quotes response: a bus quote first, then a
    /// taxi quote with [approve, bridge] user steps.
    const QUOTES_FIXTURE: &str = r#"{
        "quotes": [
            {
                "id": "bus-quote",
                "srcAmount": "5000000",
                "dstAmount": "4999000",
                "routeSteps": [ { "type": "STARGATE_V2_BUS" } ],
                "userSteps": [
                    {
                        "type": "TRANSACTION",
                        "description": "bridge",
                        "transaction": { "encoded": {
                            "data": "0x02",
                            "to": "0x0000000000000000000000000000000000000002",
                            "value": "100"
                        } }
                    }
                ]
            },
            {
                "id": "taxi-quote",
                "srcAmount": "5000000",
                "dstAmount": "4999500",
                "routeSteps": [ { "type": "STARGATE_V2_TAXI" } ],
                "userSteps": [
                    {
                        "type": "TRANSACTION",
                        "description": "approve",
                        "transaction": { "encoded": {
                            "data": "0x095ea7b3",
                            "to": "0x0000000000000000000000000000000000000010"
                        } }
                    },
                    {
                        "type": "SIGNATURE",
                        "description": "not a tx"
                    },
                    {
                        "type": "TRANSACTION",
                        "description": "bridge",
                        "transaction": { "encoded": {
                            "data": "0x0301",
                            "to": "0x0000000000000000000000000000000000000011",
                            "value": "42000000000000000"
                        } }
                    }
                ]
            }
        ]
    }"#;

    #[test]
    fn quote_request_body_shape() {
        let body = quote_request(
            QuoteLeg {
                chain_key: "arbitrum".to_string(),
                token: address!("0xaf88d065e77c8cC2239327C5EDb3A432268e5831"),
                wallet: address!("0x1111111111111111111111111111111111111111"),
            },
            QuoteLeg {
                chain_key: "base".to_string(),
                token: address!("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
                wallet: address!("0x2222222222222222222222222222222222222222"),
            },
            U256::from(5_000_000u64),
            30,
        );
        let json = serde_json::to_value(&body).expect("serialize");
        assert_eq!(json["srcChainKey"], "arbitrum");
        assert_eq!(json["dstChainKey"], "base");
        assert_eq!(
            json["srcTokenAddress"],
            "0xaf88d065e77c8cc2239327c5edb3a432268e5831"
        );
        assert_eq!(
            json["dstTokenAddress"],
            "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913"
        );
        assert_eq!(
            json["srcWalletAddress"],
            "0x1111111111111111111111111111111111111111"
        );
        assert_eq!(
            json["dstWalletAddress"],
            "0x2222222222222222222222222222222222222222"
        );
        assert_eq!(json["amount"], "5000000");
        assert_eq!(json["options"]["amountType"], "EXACT_SRC_AMOUNT");
        assert_eq!(json["options"]["feeTolerance"]["type"], "PERCENT");
        // 30 bps rounds up to the 1% floor.
        assert_eq!(json["options"]["feeTolerance"]["amount"], 1);
    }

    #[test]
    fn fee_tolerance_rounds_up_with_floor() {
        assert_eq!(fee_tolerance_percent(0), 1);
        assert_eq!(fee_tolerance_percent(30), 1);
        assert_eq!(fee_tolerance_percent(100), 1);
        assert_eq!(fee_tolerance_percent(101), 2);
        assert_eq!(fee_tolerance_percent(250), 3);
    }

    #[test]
    fn selects_taxi_over_bus_and_keeps_only_tx_steps() {
        let parsed: QuoteResponse = serde_json::from_str(QUOTES_FIXTURE).expect("parse");
        let quote = select_route(parsed.quotes).expect("route");
        assert_eq!(quote.id, "taxi-quote");
        let steps: Vec<_> = quote
            .user_steps
            .into_iter()
            .filter_map(|s| match s {
                UserStep::Transaction {
                    description,
                    transaction,
                } => Some((description, transaction.encoded)),
                UserStep::Other => None,
            })
            .collect();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].0, "approve");
        assert_eq!(steps[0].1.value, None);
        assert_eq!(steps[1].0, "bridge");
        assert_eq!(steps[1].1.value.as_deref(), Some("42000000000000000"));
        assert_eq!(
            steps[1].1.to,
            address!("0x0000000000000000000000000000000000000011")
        );
    }

    #[test]
    fn bus_is_used_when_no_taxi() {
        let parsed: QuoteResponse = serde_json::from_str(QUOTES_FIXTURE).expect("parse");
        let bus_only: Vec<Quote> = parsed
            .quotes
            .into_iter()
            .filter(|q| q.id == "bus-quote")
            .collect();
        let quote = select_route(bus_only).expect("route");
        assert_eq!(quote.id, "bus-quote");
    }

    #[test]
    fn lowercase_route_names_are_accepted() {
        let json = r#"{
            "quotes": [
                {
                    "id": "spec-name",
                    "srcAmount": "1",
                    "routeSteps": [ { "type": "stargate/v2/taxi" } ],
                    "userSteps": []
                }
            ]
        }"#;
        let parsed: QuoteResponse = serde_json::from_str(json).expect("parse");
        assert_eq!(select_route(parsed.quotes).expect("route").id, "spec-name");
    }

    #[test]
    fn pool_capacity_tolerates_quantization_dust_only() {
        // 18-decimal token, shared decimals 6 → sd unit = 1e12.
        let requested = U256::from(2_000_000_000_000_000_000u128); // 2.0
        let dust_short = (requested - U256::from(999_999_999_999u64)).to_string();
        assert!(check_pool_capacity(requested, &dust_short, 18).is_ok());
        let real_short = (requested - U256::from(1_000_000_000_000u64)).to_string();
        assert!(check_pool_capacity(requested, &real_short, 18).is_err());
        // 6-decimal token: any shortfall is real.
        let requested = U256::from(5_000_000u64);
        assert!(check_pool_capacity(requested, "5000000", 6).is_ok());
        assert!(check_pool_capacity(requested, "4999999", 6).is_err());
    }

    #[test]
    fn step_value_parsing() {
        assert_eq!(parse_step_value(None).expect("none"), U256::ZERO);
        assert_eq!(parse_step_value(Some("")).expect("empty"), U256::ZERO);
        assert_eq!(parse_step_value(Some("0")).expect("zero"), U256::ZERO);
        assert_eq!(
            parse_step_value(Some("42000000000000000")).expect("value"),
            U256::from(42_000_000_000_000_000u64)
        );
        assert!(parse_step_value(Some("not-a-number")).is_err());
    }
}
