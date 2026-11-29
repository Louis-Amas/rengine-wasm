pub mod fixtures;
pub mod harness;
pub mod mapping;
pub mod seed;

pub use fixtures::*;
pub use harness::{EngineHarness, PreEngineHarness, StrategySpec};
pub use mapping::{eth_usdc_mapping_inner, mock_mapping_inner};


pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rengine_core=debug".into()),
        )
        .with_test_writer()
        .try_init();
}
