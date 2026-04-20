//! Live event stream over Server-Sent Events.
//!
//! The engine pushes `LiveEvent`s to a `broadcast::Sender`; `/events/stream`
//! clients (the UI debug tab) subscribe and forward frames as SSE `data:`
//! events. If the channel lags because a slow client can't keep up, the
//! framework skips ahead rather than backpressuring the engine.

use axum::{
    extract::State as AxumState,
    response::{sse::Event, IntoResponse, Sse},
};
use futures::stream::{self, Stream};
pub use rengine_core::LiveEvent;
use std::convert::Infallible;
use tokio::sync::broadcast;
use tokio_stream::{wrappers::BroadcastStream, StreamExt};

use crate::AppState;

pub fn channel() -> broadcast::Sender<LiveEvent> {
    // Small capacity — engine ticks are frequent but we only care about the
    // tail for the UI. Slow subscribers drop frames instead of blocking.
    let (tx, _rx) = broadcast::channel(256);
    tx
}

/// SSE endpoint: one connected UI tab per subscriber.
pub async fn stream(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let rx = state.events_tx.subscribe();
    let stream: Box<dyn Stream<Item = Result<Event, Infallible>> + Send + Unpin> = Box::new(
        BroadcastStream::new(rx).filter_map(|res| match res {
            Ok(event) => {
                let json = serde_json::to_string(&event).ok()?;
                Some(Ok(Event::default().data(json)))
            }
            // Lagged — skip; subscribers reconnect to catch up.
            Err(_) => None,
        }),
    );

    // Warm the connection with a `ready` comment so EventSource's `onopen`
    // fires immediately instead of waiting on the first real frame.
    let warm = stream::once(async {
        Ok::<_, Infallible>(Event::default().comment("connected"))
    });
    Sse::new(warm.chain(stream))
        .keep_alive(axum::response::sse::KeepAlive::default())
}
