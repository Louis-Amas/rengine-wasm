use crate::AppState;
use axum::{
    extract::State as AxumState,
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Sse,
    },
};
use futures::stream::{self, Stream};
pub use rengine_core::LiveEvent;
use std::convert::Infallible;
use tokio::sync::broadcast;
use tokio_stream::{wrappers::BroadcastStream, StreamExt};

pub fn channel() -> broadcast::Sender<LiveEvent> {


    let (tx, _rx) = broadcast::channel(256);
    tx
}


pub async fn stream(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let rx = state.events_tx.subscribe();
    let stream: Box<dyn Stream<Item = Result<Event, Infallible>> + Send + Unpin> =
        Box::new(BroadcastStream::new(rx).filter_map(|res| match res {
            Ok(event) => {
                let json = serde_json::to_string(&event).ok()?;
                Some(Ok(Event::default().data(json)))
            }

            Err(_) => None,
        }));


    let warm = stream::once(async { Ok::<_, Infallible>(Event::default().comment("connected")) });
    Sse::new(warm.chain(stream)).keep_alive(KeepAlive::default())
}
