use chrono::{DateTime, Utc};
use rengine_types::{StrategyId, TransformerId};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;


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
