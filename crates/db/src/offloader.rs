use crate::{clickhouse::ClickHouseSink, duckdb::DuckDb};
use anyhow::Result;
use chrono::Utc;
use rengine_metrics::{
    counters::get_all_counters,
    latencies::{get_all_nonempty_stats, reset_all_latencies},
};
use rengine_types::db::{CounterRow, Record};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{interval, Instant, MissedTickBehavior},
};
use tracing::{debug, error, warn};

/// Background worker: on a fixed cadence drains the `DuckDb` analytic queue and flushes
/// batches into `ClickHouse`. Every flush is all-or-nothing with respect to row deletion.
pub(crate) struct Offloader {
    handle: JoinHandle<()>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl Offloader {
    pub(crate) fn spawn(
        duckdb: Arc<DuckDb>,
        sink: Arc<ClickHouseSink>,
        interval_d: Duration,
        batch_size: usize,
    ) -> Self {
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();

        let handle = tokio::spawn(async move {
            let mut ticker = interval(interval_d);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => {
                        debug!("offloader shutdown signal received");
                        break;
                    }
                    _ = ticker.tick() => {
                        if let Err(err) = drain(&duckdb, &sink, batch_size).await {
                            error!(?err, "offloader drain failed");
                        }
                    }
                }
            }

            // Final drain on shutdown.
            if let Err(err) = drain_all(&duckdb, &sink, batch_size).await {
                error!(?err, "offloader final drain failed");
            }
        });

        Self {
            handle,
            shutdown_tx: Some(shutdown_tx),
        }
    }

    pub(crate) async fn stop(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Err(err) = (&mut self.handle).await {
            if !err.is_cancelled() {
                warn!(?err, "offloader task join error");
            }
        }
    }
}

/// Fetch one batch from `DuckDB` and ship it. Returns `Ok(0)` if the queue was empty.
async fn drain(duckdb: &DuckDb, sink: &ClickHouseSink, batch_size: usize) -> Result<usize> {
    let Some((max_seq, records)) = duckdb.fetch_analytics_batch(batch_size).await? else {
        return Ok(0);
    };

    let n = records.len();
    let started = Instant::now();
    sink.flush(records).await?;
    duckdb.delete_analytics_up_to(max_seq).await?;
    debug!(
        rows = n,
        max_seq,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "offloaded batch"
    );
    Ok(n)
}

/// Drain until the queue is empty or a batch fails.
async fn drain_all(duckdb: &DuckDb, sink: &ClickHouseSink, batch_size: usize) -> Result<()> {
    while drain(duckdb, sink, batch_size).await? > 0 {}
    Ok(())
}

/// Periodically delete `analytic_queue` rows older than `retention` so the local queue
/// doesn't grow unbounded when offloading lags or the sink is unreachable.
pub(crate) fn spawn_analytics_janitor(
    duckdb: Arc<DuckDb>,
    retention: Duration,
    cleanup_interval: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = interval(cleanup_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // The first tick fires immediately; skip it so startup isn't blocked on a purge.
        ticker.tick().await;

        loop {
            ticker.tick().await;
            match duckdb.purge_old_analytics(retention).await {
                Ok(0) => {}
                Ok(removed) => debug!(removed, "analytics janitor purged old rows"),
                Err(err) => error!(?err, "analytics janitor purge failed"),
            }
        }
    })
}

/// Periodically read local metrics counters and drop them into the `DuckDB` queue so they
/// get offloaded by the same pipeline.
pub(crate) fn spawn_metrics_drainer(duckdb: Arc<DuckDb>, period: Duration) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = interval(period);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            ticker.tick().await;

            let latencies = get_all_nonempty_stats();
            reset_all_latencies();

            let mut batch: Vec<Record> = latencies.into_iter().map(Record::Latency).collect();

            let now = Utc::now();
            for counter in get_all_counters() {
                batch.push(Record::Counter(CounterRow {
                    recorded_at: now,
                    name: counter.name.to_string(),
                    count: counter.count,
                }));
            }

            if batch.is_empty() {
                continue;
            }

            if let Err(err) = duckdb.record_analytics(batch).await {
                error!(?err, "failed to queue metrics records");
            }
        }
    })
}
