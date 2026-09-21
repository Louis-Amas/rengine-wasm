//! Strict Debezium JSON decoding. Configure decimal.handling.mode=string and
//! binary.handling.mode=base64. JSON/JSONB columns may be encoded JSON strings.
use super::tx_refs::{json_i64, tx_refs};
use crate::source::*;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{DateTime, Utc};
use rengine_types::relay::MetadataSource;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    Liquidity(rengine_types::relay::liquidity::Command),
    Currency(CurrencyRow),
    Order(OrderRow),
    Entry(OrderEntryRow),
    Event(BalanceEventRow),
    Balance(BalanceRow),
    Claim(ClaimRow),
}

fn text(v: &Value, field: &str) -> Result<String> {
    v[field]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("missing text column {field}"))
}
fn optional(v: &Value, field: &str) -> Option<String> {
    v[field].as_str().map(str::to_owned)
}
fn integer(v: &Value, field: &str) -> Result<i64> {
    json_i64(&v[field]).with_context(|| format!("missing integer column {field}"))
}
fn amount(v: &Value, field: &str) -> Result<String> {
    let s = text(v, field).with_context(|| format!("{field}: require Debezium decimal.handling.mode=string (floating point and binary decimals refused)"))?;
    let digits = s.strip_prefix('-').unwrap_or(&s);
    anyhow::ensure!(
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        "{field}: expected exact integral base units"
    );
    Ok(s)
}
fn bytes(v: &Value, field: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(text(v, field)?)
        .with_context(|| format!("{field}: require Debezium binary.handling.mode=base64"))
}
fn timestamp(v: &Value, field: &str) -> Result<DateTime<Utc>> {
    match &v[field] {
        Value::String(s) => Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc)),
        Value::Number(n) => DateTime::from_timestamp_micros(
            n.as_i64()
                .context("timestamp must be integral microseconds")?,
        )
        .context("timestamp out of range"),
        _ => bail!("missing timestamp {field}"),
    }
}
fn json(v: &Value, field: &str) -> Result<Value> {
    match &v[field] {
        Value::String(s) => {
            serde_json::from_str(s).with_context(|| format!("invalid JSON column {field}"))
        }
        other => Ok(other.clone()),
    }
}

pub fn decode(table: &str, v: &Value) -> Result<Row> {
    Ok(match table {
        "liquidity_commands" => Row::Liquidity(serde_json::from_value(v.clone())?),
        "currencies" | "swap_currencies" => Row::Currency(CurrencyRow {
            chain_id: integer(v, "chain_id")?,
            address: bytes(v, "address")?,
            symbol: text(v, "symbol")?,
            name: text(v, "name")?,
            decimals: integer(v, "decimals")?.try_into()?,
            source: if table == "currencies" {
                MetadataSource::Currencies
            } else {
                MetadataSource::SwapCurrencies
            },
        }),
        "processed_requests" => {
            let request_id = text(v, "request_id")?;
            let fill = json(v, "fill_data")?;
            let request = json(v, "request_data")?;
            let mut ins = tx_refs(&fill["inTxs"], &request_id, "inTxs");
            let outs = tx_refs(&fill["outTxs"], &request_id, "outTxs");
            ins.malformed.extend(outs.malformed);
            Row::Order(OrderRow {
                request_id,
                status: text(v, "status")?,
                origin_chain_id: json_i64(&v["origin_chain_id"]),
                destination_chain_id: json_i64(&v["destination_chain_id"]),
                user: optional(&request["data"], "user"),
                recipient: optional(&request["data"], "recipient"),
                sponsor: optional(&request, "sponsor"),
                fail_reason: optional(&fill, "failReason"),
                in_txs: ins.rows,
                out_txs: outs.rows,
                failed_tx_hash: optional(&fill, "failedTxHash"),
                failed_tx_block: json_i64(&fill["failedTxBlockNumber"]),
                refund_chain_id: json_i64(&fill["refundChainId"]),
                manual_refund_tx_hash: optional(&fill["manualRefundReview"], "solverRefundTxHash"),
                malformed_tx_refs: ins.malformed,
                created_at: timestamp(v, "created_at")?,
                updated_at: timestamp(v, "updated_at")?,
            })
        }
        "processed_request_entries" => Row::Entry(OrderEntryRow {
            request_id: text(v, "request_id")?,
            kind: text(v, "kind")?,
            chain_id: integer(v, "chain_id")?,
            transaction_id: text(v, "transaction_id")?,
            block: integer(v, "block")?,
            wallet: text(v, "wallet")?,
            updated_at: timestamp(v, "updated_at")?,
        }),
        "balance_events" => {
            let context = json(v, "context_data")?;
            Row::Event(BalanceEventRow {
                id: integer(v, "id")?,
                chain_id: integer(v, "chain_id")?,
                wallet: bytes(v, "wallet")?,
                currency: bytes(v, "currency")?,
                delta: amount(v, "delta")?,
                balance_after: amount(v, "balance_after")?,
                context: text(v, "context")?,
                request_id: optional(v, "request_id"),
                context_request_id: optional(&context, "requestId"),
                context_data: (!context.is_null()).then_some(context),
                created_at: timestamp(v, "created_at")?,
            })
        }
        "balances" => Row::Balance(BalanceRow {
            chain_id: integer(v, "chain_id")?,
            wallet: bytes(v, "wallet")?,
            currency: bytes(v, "currency")?,
            amount: amount(v, "amount")?,
            updated_at: timestamp(v, "updated_at")?,
        }),
        "app_fee_claims" => Row::Claim(ClaimRow {
            claim_id: text(v, "claim_id")?,
            wallet: text(v, "wallet")?,
            recipient: text(v, "recipient")?,
            chain_id: integer(v, "chain_id")?,
            currency: text(v, "currency")?,
            amount: amount(v, "amount")?,
            tx_hash: optional(v, "tx_hash"),
            status: text(v, "status")?,
            created_at: timestamp(v, "created_at")?,
            updated_at: timestamp(v, "updated_at")?,
        }),
        _ => bail!("unexpected CDC table {table}"),
    })
}

/// TOAST placeholders mean unchanged, never a replacement with an empty value.
pub fn merge_toast(after: &mut Value, previous: Option<&Value>) -> Result<()> {
    let object = after
        .as_object_mut()
        .context("CDC after must be an object")?;
    for (field, value) in object {
        if value.as_str() == Some("__debezium_unavailable_value") {
            *value = previous
                .and_then(|p| p.get(field))
                .cloned()
                .with_context(|| {
                    format!("TOAST column {field} unavailable without a prior snapshot")
                })?;
        }
    }
    Ok(())
}
