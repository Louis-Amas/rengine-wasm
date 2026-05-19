use crate::clickhouse::ClickHouseSink;
use chrono::Utc;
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

/// Periodically read local metrics counters and ship them straight to
/// `ClickHouse`. No local queue — if the sink is unreachable, the tick is
/// dropped and we move on.
pub(crate) fn spawn_metrics_drainer(sink: Arc<ClickHouseSink>, period: Duration) -> JoinHandle<()> {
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

            if let Err(err) = sink.flush(batch).await {
                error!(?err, "failed to flush metrics records to ClickHouse");
            }
        }
    })
}
