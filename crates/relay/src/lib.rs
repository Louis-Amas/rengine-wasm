//! Relay tracking for rengine.
//!
//! Reads Relay's `PostgreSQL` (narrow, read-only projections), EVM chains and
//! Solana, and feeds typed `Action::Relay` updates into the engine's
//! existing reader → `ChangesTx` → `State` pipeline. See
//! `docs/relay-tracking.md`.
//!
//! Module map:
//! * [`config`]   — validated `[relay]` configuration.
//! * [`source`]   — Relay SQL source contract; [`sql`] implements it.
//! * [`metadata`] — asset-registry loading from Relay SQL + config.
//! * [`chain`]    — chain-reader contract; `chain::evm` / `chain::solana`.
//! * [`tracker`]  — orchestration: polls, cursors, recovery, emission.
//! * [`recovery`] — `DuckDB` restore + overlap re-scan planning.

pub mod chain;
pub mod config;
pub mod metadata;
pub mod persistence;
pub mod recovery;
pub mod source;
pub mod sql;
pub mod tracker;

pub use chain::{
    ActivityPage, ChainHead, DiscoveryWindow, ExecutionEvidence, RelayChainReader, TrackedSet,
};
pub use config::{ResolvedChain, ResolvedRelayConfig};
pub use metadata::load_registry;
pub use recovery::{
    restore_events, restore_from_repository, RestoreReport, StartReason, BALANCE_EVENT_CURSOR,
    CLAIM_CURSOR, ORDER_CURSOR,
};
pub use source::RelaySource;
pub use sql::PostgresRelaySource;
pub use tracker::{RelayTracker, RelayTrackerDeps};
