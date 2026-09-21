//! rengine's Relay fleet: real chains on anvil, the real engine, real trades.
//!
//! * [`harness`] — chains (one anvil per chain id, tokens at their real
//!   addresses), startup PostgreSQL metadata and the solver simulator's Kafka
//!   writes, and the engine boot with `[relay]` enabled;
//! * [`trades`] — the production capture (`fixtures/relay_trades_last_10m.jsonl`),
//!   how each trade is planned and performed, and the exposure / fee reports;
//! * [`service`] — a long-running fleet that serves the production HTTP API
//!   (`/relay/*`) plus `/fleet/*` control routes to perform trades one at a
//!   time, so a UI can drive the real engine.
//!
//! The end-to-end tests in `crates/integration-tests/tests/relay_fleet_e2e`
//! use the first two; the `relay-fleet` binary runs the third.

pub mod harness;
pub mod service;
pub mod trades;
