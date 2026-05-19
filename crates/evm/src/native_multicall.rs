//! In-process multicall readers.
//!
//! Mirrors the WASM-loaded multicall pipeline but skips the `wasmtime` hop —
//! useful for built-in readers (`generic_balance`, `generic_allowance`, …)
//! whose call set is known to the host and would only add latency by going
//! through the component model.
//!
//! The host runs both kinds of readers in the same on-chain `aggregate3`
//! batch, so adding a native reader does not cost an extra RPC round-trip.

use alloy::providers::bindings::IMulticall3::{Call3, Result as MulticallResult};
use anyhow::Result;
use rengine_types::{evm::MulticallPluginConfig, Action};

/// In-process equivalent of the WIT `multicall` world.
///
/// Implementors emit a fixed set of [`Call3`]s and translate the matching
/// slice of [`MulticallResult`]s into [`Action`]s. Readers are expected to
/// be cheap and synchronous; long-running work belongs in a dedicated task.
pub trait NativeMulticallReader: Send + Sync {
    /// Static config (currently just the `every_x_block` cadence).
    fn config(&self) -> MulticallPluginConfig;

    /// Calls to embed in the engine's `aggregate3` batch. May be empty —
    /// empty-call readers are skipped by the dispatcher.
    fn requests(&self) -> Vec<Call3>;

    /// Translate the matching result slice into `Action`s.
    fn handle(&self, results: &[MulticallResult]) -> Result<Vec<Action>>;
}
