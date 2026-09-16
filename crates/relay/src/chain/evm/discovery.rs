//! Pure helpers for order-independent EVM activity discovery: page bounds,
//! cursor handling, JSON-RPC error classification and transaction selection
//! from `trace_filter` output.

use crate::chain::DiscoveryWindow;
use alloy::{
    primitives::{Address as EvmAddress, B256},
    rpc::types::trace::parity::{
        Action as TraceAction, CallType, LocalizedTransactionTrace, TraceOutput,
    },
    transports::TransportError,
};
use anyhow::{Context, Result};
use std::collections::BTreeMap;

/// Discovered transactions: hash → `(block, position inside the block)`.
pub(crate) type Discovered = BTreeMap<B256, (u64, u64)>;

/// The activity cursor is the last scanned block number as decimal text.
pub(crate) fn parse_cursor(cursor: Option<&str>) -> Result<Option<u64>> {
    cursor
        .map(|text| {
            text.trim()
                .parse::<u64>()
                .with_context(|| format!("evm activity cursor `{text}` is not a block number"))
        })
        .transpose()
}

/// Inclusive `[start, end]` of the next page, or `None` when there is
/// nothing to scan yet. The cursor (last scanned block) wins over
/// `window.from`; without either the page covers the most recent `chunk`
/// blocks and the caller reports the skipped history.
///
/// Pages never reach past `head - confirmations`: a block that can still be
/// reorganised is not scanned, because a transaction a reorg later inserts
/// into an already-scanned block would never be discovered (the cursor has
/// moved on). Discovery therefore lags the head by the finality distance;
/// order-linked executions are fetched directly and do not wait.
pub(crate) fn page_bounds(
    cursor: Option<u64>,
    window: &DiscoveryWindow,
    head: u64,
    confirmations: u64,
    chunk: u64,
) -> Option<(u64, u64)> {
    let chunk = chunk.max(1);
    let settled = head.saturating_sub(confirmations);
    let upper = window.to.map_or(settled, |to| to.min(settled));
    let progressed = cursor.map(|last| last.saturating_add(1));
    let start = match (progressed, window.from) {
        (Some(next), Some(from)) => next.max(from),
        (Some(next), None) => next,
        (None, Some(from)) => from,
        (None, None) => upper.saturating_sub(chunk - 1),
    };
    if start > upper {
        return None;
    }
    Some((start, start.saturating_add(chunk - 1).min(upper)))
}

/// Cut a page at a block boundary so it never exceeds `limit` transactions
/// (`0` = unlimited). Returns the kept entries, sorted by `(block,
/// position)`, and the last block the page fully covers. A single block that
/// alone exceeds the limit is kept whole: a block cannot be half-scanned.
///
/// The returned end never drops below `start`: an entry from before the
/// page (a node answering outside the requested range) must not move the
/// cursor backwards, or the same page would be scanned again and again.
/// Everything up to `start` is then kept even beyond `limit`.
pub(crate) fn apply_limit(
    mut entries: Vec<(u64, u64, B256)>,
    limit: usize,
    start: u64,
    end: u64,
) -> (Vec<(u64, u64, B256)>, u64) {
    entries.sort_unstable();
    if limit == 0 || entries.len() <= limit {
        return (entries, end);
    }
    let first_block = entries[0].0;
    // First block that does not fit entirely.
    let boundary = entries[limit].0;
    let new_end = if boundary == first_block {
        first_block
    } else {
        boundary - 1
    };
    let new_end = new_end.max(start);
    entries.retain(|(block, _, _)| *block <= new_end);
    (entries, new_end)
}

/// Transactions from `trace_filter` output that matter for `wallet`:
/// everything the wallet itself sent (gas is spent even when the call
/// reverted or carried no value) and every successful value-moving frame it
/// sent or received. `DELEGATECALL` frames report an inherited value and are
/// ignored. Entries without a transaction hash or block number (pending or
/// malformed) have no position to page from and are skipped, exactly like
/// the log path skips such logs.
pub(crate) fn native_activity_hashes(
    traces: &[LocalizedTransactionTrace],
    wallet: EvmAddress,
) -> Discovered {
    let mut out = Discovered::new();
    for localized in traces {
        let (Some(hash), Some(block)) = (localized.transaction_hash, localized.block_number) else {
            continue;
        };
        let trace = &localized.trace;
        let (from, to, value, transfers_value) = match &trace.action {
            TraceAction::Call(call) => (
                call.from,
                Some(call.to),
                call.value,
                call.call_type == CallType::Call,
            ),
            TraceAction::Create(create) => (
                create.from,
                trace
                    .result
                    .as_ref()
                    .and_then(TraceOutput::created_contract),
                create.value,
                true,
            ),
            TraceAction::Selfdestruct(destroyed) => (
                destroyed.address,
                Some(destroyed.refund_address),
                destroyed.balance,
                true,
            ),
            TraceAction::Reward(_) => continue,
        };
        let sent_by_wallet = trace.trace_address.is_empty() && from == wallet;
        let moved_value = transfers_value
            && !value.is_zero()
            && trace.error.is_none()
            && (from == wallet || to == Some(wallet));
        if sent_by_wallet || moved_value {
            out.entry(hash)
                .or_insert_with(|| (block, localized.transaction_position.unwrap_or_default()));
        }
    }
    out
}

/// `(code, message)` of a JSON-RPC error object. Transport failures return
/// `None`: they are retried later, never classified.
fn rpc_error(err: &TransportError) -> Option<(i64, String)> {
    err.as_error_resp()
        .map(|payload| (payload.code, payload.message.to_string()))
}

/// How an endpoint refused a call, as opposed to a transient failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The endpoint does not have the method at all: JSON-RPC `-32601`
    /// ("Method not found"), "the method `debug_traceTransaction` does not
    /// exist/is not available", "Unsupported method: `trace_filter`".
    /// Remembered for the rest of the process — asking again cannot succeed.
    Method,
    /// The endpoint declined this particular call: the method exists but is
    /// switched off, gated, or has no state for the request (geth's
    /// "historical state not available in path scheme yet", "not
    /// whitelisted", "disabled"). Never remembered: the next call is tried
    /// again.
    Call,
}

pub(crate) fn classify_refusal(err: &TransportError) -> Option<Refusal> {
    rpc_error(err).and_then(|(code, message)| refusal_from_message(code, &message))
}

/// Only a refusal that names the *method* as missing is method-level; a
/// message about state, ranges or permissions is a failure of one call.
pub(crate) fn refusal_from_message(code: i64, message: &str) -> Option<Refusal> {
    const METHOD_NOT_FOUND: i64 = -32601;
    let lower = message.to_ascii_lowercase();
    let names_missing_method = lower.contains("method")
        && [
            "not found",
            "does not exist",
            "unsupported",
            "not supported",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
    if code == METHOD_NOT_FOUND || names_missing_method {
        return Some(Refusal::Method);
    }
    let declined = [
        "not supported",
        "unsupported",
        "does not exist",
        "not available",
        "not allowed",
        "disabled",
        "not enabled",
        "not whitelisted",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    declined.then_some(Refusal::Call)
}

/// The endpoint does not offer this method at all (see [`Refusal::Method`]).
/// Only this justifies not asking again for the rest of the process.
pub(crate) fn is_method_refused(err: &TransportError) -> bool {
    classify_refusal(err) == Some(Refusal::Method)
}

/// The node capped the result set or block range of a query (`eth_getLogs`
/// / `trace_filter`), so a smaller range is needed. Rate limiting is *not*
/// a cap: it is transient and must be retried as is.
pub(crate) fn is_result_cap_error(err: &TransportError) -> bool {
    rpc_error(err).is_some_and(|(_, message)| result_cap_message(&message))
}

pub(crate) fn result_cap_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let rate_limited = ["too many requests", "rate limit", "ratelimit", "429"]
        .iter()
        .any(|needle| lower.contains(needle));
    if rate_limited {
        return false;
    }
    [
        "more than",
        "exceed",
        "too many",
        "too large",
        "too wide",
        "too big",
        "limited to",
        "block range",
        "response size",
        "result",
        "limit",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}
