//! Rengine adapter for the in-process `mock-exchange`.
//!
//! Strategies that want to test against `mock-exchange` through rengine's
//! standard traits (`PublicExchangeReader`, `ExchangePrivateReader`,
//! `ExchangeExecution`) instantiate [`MockExchangeAdapter`], register the
//! resulting executor with `ExecutionExchanges`, and let the adapter forward
//! the WebSocket stream into the shared `ChangesTx`.

pub mod adapter;
pub mod conversions;

pub use adapter::{
    MockExchangeAdapter, MockExchangeBoundExecutor, MockExchangeExecutor,
    MockExchangePrivateReader, MockExchangePublicReader, SubscriptionSpec,
};
