//! Relay tracking for rengine.
//!
//! Consumes Relay Kafka CDC, EVM chains and
//! Solana, and feeds typed `Action::Relay` updates into the engine's
//! existing reader → `ChangesTx` → `State` pipeline. See
//! `docs/relay-tracking.md`.
//!
//! Module map:
//! * [`config`]   — validated `[relay]` configuration.
//! * [`source`]   — typed CDC row projections; [`kafka`] decodes them.
//! * [`metadata`] — asset-registry loading from startup PostgreSQL metadata + config.
//! * [`chain`]    — chain-reader contract; `chain::evm` / `chain::solana`.
//! * [`tracker`]  — orchestration: CDC, chain evidence, recovery, emission.
//! * [`recovery`] — `DuckDB` restore + overlap re-scan planning.

pub mod chain;
pub mod config;
pub mod kafka;
pub mod metadata;
pub mod metadata_db;
pub mod persistence;
pub mod recovery;
pub mod source;
pub mod targets;
pub mod tracker;

pub use chain::{
    ActivityPage, ChainHead, DiscoveryWindow, ExecutionEvidence, RelayChainReader, TrackedSet,
};
pub use config::{ResolvedChain, ResolvedRelayConfig};
pub use kafka::KafkaSource;
pub use metadata::load_registry;
pub use recovery::{restore_events, restore_from_repository, RestoreReport, StartReason};
pub use tracker::{RelayTracker, RelayTrackerDeps};
