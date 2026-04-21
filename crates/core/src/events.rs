//! Live engine events surfaced to control-plane subscribers (HTTP SSE).
//!
//! The engine owns the `broadcast::Sender`; the HTTP API owns
//! `broadcast::Receiver`s — one per connected UI tab.

use chrono::{DateTime, Utc};
use rengine_types::{StrategyId, TransformerId};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// A single frame on the live-event broadcast. One value per completed
/// execution cycle (strategy or transformer). `logs` forwards whatever the
/// WASM guest emitted via `trace(...)`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum LiveEvent {
    Strategy {
        emitted_at: DateTime<Utc>,
        id: StrategyId,
        logs: Vec<String>,
        request_count: usize,
    },
    Transformer {
        emitted_at: DateTime<Utc>,
        id: TransformerId,
        logs: Vec<String>,
        request_count: usize,
    },
}

pub type LiveEventTx = broadcast::Sender<LiveEvent>;
