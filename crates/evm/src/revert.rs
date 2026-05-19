//! Best-effort extraction of human-readable revert reasons from RPC errors.
//!
//! Alloy surfaces revert data inside the JSON-RPC error payload as a `"data"`
//! field; tools like Hardhat / Anvil also embed an ABI-decoded reason in the
//! error message itself. We try the cheap message path first and fall back to
//! the raw error display.

use alloy::transports::TransportError;

/// Pull a short reason string out of an alloy [`TransportError`].
///
/// The full error display is preserved verbatim if no friendlier slice is
/// available — callers typically embed this in a higher-level message via
/// `format!`.
pub fn reason_from_rpc_error(err: &TransportError) -> String {
    let raw = err.to_string();

    if let Some(start) = raw.find("execution reverted") {
        let tail = &raw[start..];
        let end = tail
            .find('"')
            .or_else(|| tail.find(']'))
            .unwrap_or(tail.len());
        return tail[..end].trim().to_string();
    }

    raw
}
