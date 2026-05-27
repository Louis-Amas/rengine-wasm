//! Deribit connector: perpetuals + options over the JSON-RPC v2 REST API.
//!
//! The crate mirrors the other CEX connectors: a public reader
//! ([`DeribitPublic`]) for market data, a private reader + executor pair
//! ([`DeribitPrivate`]) for account state and order entry. Options are
//! modelled with the [`rengine_types::MarketType::Option`] market type;
//! their strike / expiry / call-put identity is folded into the canonical
//! instrument key (see [`instrument`]) and surfaced typed via market
//! metadata.

mod client;
pub mod config;
mod conversions;
mod de;
pub mod execution;
pub mod instrument;
pub mod private;
pub mod public;
pub mod types;
pub mod ws;

pub use client::{DeribitClient, DERIBIT_DEFAULT_HTTP};
pub use config::{DeribitConfig, DeribitPublicConfig};
pub use execution::DeribitExecutor;
pub use instrument::OptionKind;
pub use private::DeribitPrivate;
pub use public::{discover_mapping, DeribitPublic};
