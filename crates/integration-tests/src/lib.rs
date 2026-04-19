//! Shared harness + fixtures for rengine end-to-end tests.
//!
//! Tests built on top of this crate boot a real [`rengine_core::Engine`] wired
//! to an in-process [`mock_exchange::MockExchange`] via
//! [`mock_exchange_adapter::MockExchangeAdapter`]. Strategies are loaded as
//! real `.cwasm` artifacts — no logic is mirrored in Rust.
//!
//! Strategies must be pre-built. From the workspace root:
//!
//! ```bash
//! make build-strategies compile-strategies
//! ```

pub mod fixtures;
pub mod harness;
pub mod mapping;
pub mod seed;

pub use fixtures::*;
pub use harness::{EngineHarness, PreEngineHarness, StrategySpec};
pub use mapping::{eth_usdc_mapping_inner, mock_mapping_inner};

/// Initialize a `tracing_subscriber` once per test binary. Honours
/// `RUST_LOG`; falls back to `info,rengine_core=debug` if unset.
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rengine_core=debug".into()),
        )
        .with_test_writer()
        .try_init();
}
