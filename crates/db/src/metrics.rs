use chrono::Utc;
use rengine_interfaces::db::AnalyticRepository;
use rengine_metrics::{
    counters::get_all_counters,
    latencies::{get_all_nonempty_stats, reset_all_latencies},
};
use rengine_types::db::{CounterRow, Record};
use std::{sync::Arc, time::Duration};
use tokio::{
    task::JoinHandle,
    time::{interval, MissedTickBehavior},
};
use tracing::error;

/// Snapshot metrics into the same durable outbox as all other analytics.
pub(crate) fn spawn_metrics_drainer(
    sink: Arc<dyn AnalyticRepository>,
    period: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = interval(period.max(Duration::from_millis(100)));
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

            if let Err(err) = sink.batch_insert(batch).await {
                error!(?err, "failed to commit metrics records locally");
            }
        }
    })
}
