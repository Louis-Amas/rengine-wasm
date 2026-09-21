//! Pure decoding of Relay JSON payloads into [`crate::source`] rows.
//!
//! No SQL and no I/O: everything here is unit-tested against the JSON
//! fixtures in `tests/fixtures/`. Hash text is kept **verbatim** (`0x…` on
//! EVM, base58 on SVM, bare hex on other VMs); the tracker parses it with the
//! VM of the sibling `chainId`. Nothing is dropped silently: a malformed
//! element is skipped with a `warn!` naming the request, field and index
//! **and** described in [`TxRefs::malformed`], which the CDC decoder copies to
//! `OrderRow::malformed_tx_refs` so the tracker can report an order-scoped
//! coverage gap per undecodable leg.

use crate::source::TxRefRow;
use serde_json::Value;
use tracing::{debug, warn};

/// The only `metadata.refundLeg` value Relay writes today. Anything else is
/// logged and **not** treated as a refund leg (no guessing).
pub const REFUND_LEG_SOLVER_TO_DEPOSITOR: &str = "solver-to-depositor";

/// Outcome of projecting one `fill_data->'inTxs'` / `->'outTxs'` array.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TxRefs {
    /// Decoded elements, in array order.
    pub rows: Vec<TxRefRow>,
    /// One short description per element (or whole field) that could not be
    /// decoded, e.g. `outTxs[2]: missing or non-integer chainId`. They end
    /// up in `OrderRow::malformed_tx_refs` and become order-scoped coverage
    /// gaps, so an order with an undecodable leg is visibly incomplete.
    pub malformed: Vec<String>,
}

/// Project a `fill_data->'inTxs'` / `->'outTxs'` array into [`TxRefs`].
///
/// `request_id` only labels warnings; `field` labels warnings and the
/// malformed-element descriptions. A JSON `null` (Relay writes it for
/// requests without transactions yet) decodes to nothing without noise; any
/// other non-array is reported as one malformed entry for the whole field.
pub fn tx_refs(array: &Value, request_id: &str, field: &str) -> TxRefs {
    let items = match array {
        Value::Array(items) => items,
        Value::Null => return TxRefs::default(),
        other => {
            let kind = json_kind(other);
            warn!(
                request_id,
                field, kind, "expected a JSON array of tx refs; ignoring the value"
            );
            return TxRefs {
                rows: Vec::new(),
                malformed: vec![format!(
                    "{field}: expected a JSON array of tx refs, got {kind}"
                )],
            };
        }
    };
    let mut refs = TxRefs {
        rows: Vec::with_capacity(items.len()),
        malformed: Vec::new(),
    };
    for (index, item) in items.iter().enumerate() {
        match tx_ref(item) {
            Ok(row) => refs.rows.push(row),
            Err(reason) => {
                warn!(
                    request_id,
                    field, index, reason, "skipping malformed tx ref"
                );
                refs.malformed.push(format!("{field}[{index}]: {reason}"));
            }
        }
    }
    refs
}

/// JSON integer as `i64`: a JSON number with an integral value or a string of
/// decimal digits (Relay serializes chain ids as numbers, but big ints
/// sometimes travel as strings). Floats are never accepted.
pub fn json_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn tx_ref(item: &Value) -> Result<TxRefRow, &'static str> {
    let Value::Object(object) = item else {
        return Err("element is not an object");
    };
    let chain_id = object
        .get("chainId")
        .and_then(json_i64)
        .ok_or("missing or non-integer chainId")?;
    let hash = object
        .get("hash")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .ok_or("missing or empty hash")?;
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let fee = object.get("fee").and_then(fee_text);
    let refund_leg = match object
        .get("metadata")
        .and_then(|metadata| metadata.get("refundLeg"))
        .and_then(Value::as_str)
    {
        None => false,
        Some(REFUND_LEG_SOLVER_TO_DEPOSITOR) => true,
        Some(other) => {
            warn!(
                hash,
                refund_leg = other,
                "unknown `metadata.refundLeg` value; not treated as a refund leg"
            );
            false
        }
    };
    Ok(TxRefRow {
        chain_id,
        hash: hash.to_owned(),
        status,
        fee,
        refund_leg,
    })
}

/// `AnalyticsTx.fee` as text. Strings are kept verbatim, integral JSON
/// numbers are rendered exactly; a non-integral number is dropped (the field
/// is informational and must never pass through a float).
fn fee_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(number) if number.is_i64() || number.is_u64() => Some(number.to_string()),
        Value::Number(number) => {
            debug!(%number, "non-integral JSON fee dropped");
            None
        }
        _ => None,
    }
}

const fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SUCCESS: &str = include_str!("../../tests/fixtures/fill_data_success.json");
    const FAILURE_REFUND: &str = include_str!("../../tests/fixtures/fill_data_failure_refund.json");
    const EDGE_CASES: &str = include_str!("../../tests/fixtures/fill_data_edge_cases.json");

    fn fill_data(text: &str) -> Value {
        serde_json::from_str(text).expect("fixture is valid JSON")
    }

    fn row(
        chain_id: i64,
        hash: &str,
        status: Option<&str>,
        fee: Option<&str>,
        refund_leg: bool,
    ) -> TxRefRow {
        TxRefRow {
            chain_id,
            hash: hash.to_owned(),
            status: status.map(str::to_owned),
            fee: fee.map(str::to_owned),
            refund_leg,
        }
    }

    #[test]
    fn success_fill_keeps_mixed_hash_encodings_verbatim() {
        let data = fill_data(SUCCESS);
        let in_txs = tx_refs(&data["inTxs"], "req", "inTxs");
        let out_txs = tx_refs(&data["outTxs"], "req", "outTxs");
        assert!(in_txs.malformed.is_empty() && out_txs.malformed.is_empty());
        assert_eq!(
            in_txs.rows,
            vec![row(
                8453,
                "0x8f3c0d1a0c5b2fbb8a4d3f2e1c0b9a8f7e6d5c4b3a2918070605040302010f0e",
                Some("success"),
                Some("21000000000000"),
                false,
            )]
        );
        assert_eq!(
            out_txs.rows,
            vec![row(
                792_703_809,
                "5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW",
                Some("success"),
                Some("5000"),
                false,
            )],
            "base58 hash text is not normalized or lowercased"
        );
    }

    #[test]
    fn failure_refund_marks_failed_attempt_and_refund_leg() {
        let data = fill_data(FAILURE_REFUND);
        let in_txs = tx_refs(&data["inTxs"], "req", "inTxs").rows;
        let out_txs = tx_refs(&data["outTxs"], "req", "outTxs").rows;
        assert_eq!(in_txs.len(), 1);
        assert_eq!(in_txs[0].chain_id, 792_703_809);
        assert_eq!(
            out_txs,
            vec![
                row(
                    8453,
                    "0xfa11ed00aa0000000000000000000000000000000000000000000000000000b1",
                    Some("failure"),
                    Some("31000000000000"),
                    false,
                ),
                row(
                    792_703_809,
                    "2VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkRF2",
                    Some("success"),
                    Some("5000"),
                    true,
                ),
            ]
        );
        // The sibling fields the CDC projection reads are present in the
        // fixture exactly as Relay writes them.
        assert_eq!(data["failedTxHash"], out_txs[0].hash);
        assert_eq!(data["failedTxBlockNumber"], 35_812_345);
        assert_eq!(data["refundChainId"], 792_703_809);
        assert!(data["manualRefundReview"]["solverRefundTxHash"].is_string());
    }

    #[test]
    fn malformed_elements_are_skipped_not_guessed() {
        let data = fill_data(EDGE_CASES);
        let in_txs = tx_refs(&data["inTxs"], "req", "inTxs");
        assert_eq!(
            in_txs.rows,
            vec![
                // chainId as a digit string, fee as an integral JSON number.
                row(
                    8453,
                    "0x0000000000000000000000000000000000000000000000000000000000000001",
                    Some("success"),
                    Some("21000"),
                    false,
                ),
                // No status, float fee dropped, unknown refundLeg ignored.
                row(
                    792_703_809,
                    "5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW",
                    None,
                    None,
                    false,
                ),
                // Bare hex hash (bvm style) kept verbatim; failure status.
                row(
                    8453,
                    "deadbeef00000000000000000000000000000000000000000000000000000003",
                    Some("failure"),
                    None,
                    false,
                ),
            ],
            "elements without hash / chainId, non-objects and blank hashes are skipped"
        );
        assert_eq!(
            in_txs.malformed,
            [
                "inTxs[1]: missing or empty hash",
                "inTxs[2]: missing or non-integer chainId",
                "inTxs[3]: element is not an object",
                "inTxs[4]: missing or empty hash",
            ],
            "every skipped element is described by field and index"
        );
        assert_eq!(
            tx_refs(&data["outTxs"], "req", "outTxs"),
            TxRefs::default(),
            "null → empty, nothing malformed"
        );
        assert_eq!(
            data["failedTxBlockNumber"], "0x2227c19",
            "hex block string stays for the integer decoder to reject"
        );
    }

    #[test]
    fn non_arrays_decode_to_nothing_but_are_reported() {
        assert_eq!(tx_refs(&Value::Null, "req", "inTxs"), TxRefs::default());
        assert_eq!(tx_refs(&json!([]), "req", "inTxs"), TxRefs::default());

        let object = tx_refs(&json!({"hash": "0x01", "chainId": 1}), "req", "inTxs");
        assert!(
            object.rows.is_empty(),
            "a lone object is not guessed to be a leg"
        );
        assert_eq!(
            object.malformed,
            ["inTxs: expected a JSON array of tx refs, got object"]
        );

        let text = tx_refs(&json!("0x01"), "req", "outTxs");
        assert!(text.rows.is_empty());
        assert_eq!(
            text.malformed,
            ["outTxs: expected a JSON array of tx refs, got string"]
        );
    }

    #[test]
    fn json_i64_accepts_integral_numbers_and_digit_strings_only() {
        assert_eq!(json_i64(&json!(8453)), Some(8453));
        assert_eq!(json_i64(&json!("792703809")), Some(792_703_809));
        assert_eq!(json_i64(&json!(" 10 ")), Some(10));
        assert_eq!(json_i64(&json!(8453.0)), None, "floats are never accepted");
        assert_eq!(json_i64(&json!("0x2105")), None);
        assert_eq!(json_i64(&json!(null)), None);
        assert_eq!(json_i64(&json!(true)), None);
    }

    #[test]
    fn fee_text_is_exact_or_absent() {
        assert_eq!(fee_text(&json!("5000")).as_deref(), Some("5000"));
        assert_eq!(fee_text(&json!(" 5000 ")).as_deref(), Some("5000"));
        assert_eq!(fee_text(&json!(21_000)).as_deref(), Some("21000"));
        assert_eq!(
            fee_text(&json!(18_446_744_073_709_551_615_u64)).as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(fee_text(&json!(0.0011)), None);
        assert_eq!(fee_text(&json!("")), None);
        assert_eq!(fee_text(&json!(null)), None);
    }
}
