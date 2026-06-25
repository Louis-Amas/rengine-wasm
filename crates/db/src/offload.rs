use crate::clickhouse::ClickHouseSink;
use anyhow::Result;
use rengine_interfaces::db::AnalyticRepository;
use rengine_types::db::Record;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{interval, MissedTickBehavior},
};
use tracing::{error, warn};

/// Upper bound on record-batches buffered between flushes. Each entry is one
/// `batch_insert` call's `Vec<Record>`. Generous enough to absorb several
/// seconds of crank output, but bounded so a `ClickHouse` outage can't grow the
/// buffer without limit — excess batches are dropped, matching the previous
/// direct-write path which dropped records on a write error.
const OFFLOAD_BUFFER_CAPACITY: usize = 65_536;

/// Buffering analytic sink. Hands records to a background drainer that flushes
/// them to `ClickHouse` once per `offload_interval` instead of committing a
/// fresh `MergeTree` part on every crank cycle.
///
/// The per-crank write path committed one part per table per crank (tens-to-
/// hundreds per second). Under any merge backlog those parts accumulated
/// unbounded and exhausted the filesystem's inodes, taking `ClickHouse` down.
/// One flush per interval collapses that to a handful of parts per partition.
pub(crate) struct OffloadSink {
    tx: mpsc::Sender<Vec<Record>>,
}

impl OffloadSink {
    /// Build the sink and spawn its drainer. The returned handle owns the
    /// flush loop; abort it on shutdown. Buffered records are best-effort and
    /// may be dropped on abort, matching the previous direct-write behaviour.
    pub(crate) fn new(sink: Arc<ClickHouseSink>, period: Duration) -> (Self, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(OFFLOAD_BUFFER_CAPACITY);
        let handle = spawn_offload_drainer(sink, rx, period);
        (Self { tx }, handle)
    }
}

#[async_trait::async_trait]
impl AnalyticRepository for OffloadSink {
    async fn batch_insert(&self, records: Vec<Record>) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        // Non-blocking hand-off: persistence must never backpressure the crank
        // loop. A full buffer means ClickHouse is unreachable or lagging, so we
        // drop — exactly what the old direct path did when a write errored.
        match self.tx.try_send(records) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!("analytic offload buffer full; dropping records");
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                warn!("analytic offload drainer gone; dropping records");
                Ok(())
            }
        }
    }
}

/// Drains every batch queued since the last tick and flushes them to
/// `ClickHouse` as a single commit. Exits when the channel closes.
fn spawn_offload_drainer(
    sink: Arc<ClickHouseSink>,
    mut rx: mpsc::Receiver<Vec<Record>>,
    period: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = interval(period);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            ticker.tick().await;

            let mut batch: Vec<Record> = Vec::new();
            let closed = loop {
                match rx.try_recv() {
                    Ok(records) => batch.extend(records),
                    Err(mpsc::error::TryRecvError::Empty) => break false,
                    Err(mpsc::error::TryRecvError::Disconnected) => break true,
                }
            };

            if !batch.is_empty() {
                if let Err(err) = sink.flush(batch).await {
                    error!(?err, "failed to flush analytic records to ClickHouse");
                }
            }

            if closed {
                return;
            }
        }
    })
}
