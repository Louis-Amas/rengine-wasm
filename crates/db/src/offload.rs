use crate::{outbox, ClickHouseSink, DuckDb};
use anyhow::{ensure, Result};
use rengine_interfaces::db::AnalyticRepository;
use rengine_types::db::Record;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{interval, MissedTickBehavior},
};
use tracing::{error, info};

/// Return success only after the local transaction commits. A remote outage
/// cannot drop records; a full local outbox backpressures the caller.
pub(crate) struct DurableSink {
    pub db: Arc<DuckDb>,
    pub stopping: watch::Receiver<bool>,
}

#[async_trait::async_trait]
impl AnalyticRepository for DurableSink {
    async fn batch_insert(&self, records: Vec<Record>) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let pending = outbox::encode(&records)?;
        rengine_metrics::latencies::record_latency("analytics|encode", started);
        ensure!(
            outbox::size(&pending) <= self.db.outbox_limit(),
            "analytic batch exceeds analyticsMaxPendingBytes; batch was not committed"
        );
        let mut stopping = self.stopping.clone();
        loop {
            ensure!(
                !*stopping.borrow(),
                "analytics shutting down; batch was not committed"
            );
            match rengine_metrics::observe(
                "analytics|local_commit",
                self.db.append_analytics(pending.clone()),
            )
            .await
            {
                Ok(()) => return Ok(()),
                Err(err) => error!(
                    ?err,
                    "local analytics commit failed; retaining batch and backpressuring producer"
                ),
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                _ = stopping.changed() => anyhow::bail!("analytics shutting down; batch was not committed"),
            }
        }
    }
}

pub(crate) fn spawn_offload_drainer(
    db: Arc<DuckDb>,
    config: rengine_config::ClickHouseConfig,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let task = rengine_metrics::operational::Task::new("clickhouse_exporter");
        // Only this background task owns the engine's ClickHouse connection.
        let sink = ClickHouseSink::new(&config);
        let period = config.offload_interval;
        let mut ticker = interval(period.max(Duration::from_millis(100)));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut initialized = false;
        loop {
            ticker.tick().await;
            task.progress();
            if !initialized {
                match tokio::time::timeout(Duration::from_secs(30), sink.initialize()).await {
                    Ok(Ok(())) => initialized = true,
                    result => {
                        error!(
                            ?result,
                            "ClickHouse unavailable; analytics remain in DuckDB"
                        );
                        continue;
                    }
                }
            }
            // Spend at most one interval draining a backlog. A fixed 64-delivery
            // cap at a 10s interval throttled healthy ClickHouse to 6.4 batches/s.
            // Keep work bounded, but keep draining while there is spare capacity.
            let deadline = std::time::Instant::now() + period.max(Duration::from_millis(100));
            for delivery_index in 0..4096 {
                if delivery_index > 0 && std::time::Instant::now() >= deadline {
                    break;
                }
                if delivery_index % 8 == 0 {
                    sample_backlog(&db).await;
                }
                match export_one(&db, &sink).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(err) => {
                        error!(
                            ?err,
                            "analytic delivery failed; durable batch retained for retry"
                        );
                        break;
                    }
                }
            }
            sample_backlog(&db).await;
        }
    })
}

pub(crate) async fn export_one(db: &DuckDb, sink: &ClickHouseSink) -> Result<bool> {
    let Some(delivery) = rengine_metrics::observe("analytics|claim", db.claim_analytics()).await?
    else {
        return Ok(false);
    };
    rengine_metrics::observe(format!("analytics|clickhouse|{}", delivery.table), async {
        tokio::time::timeout(Duration::from_secs(30), sink.deliver(&delivery)).await?
    })
    .await?;
    rengine_metrics::counters::add_counter(
        format!("analytics|exported_rows|{}", delivery.table),
        delivery.rows.len() as u64,
    );
    rengine_metrics::counters::add_counter(
        format!("analytics|exported_bytes|{}", delivery.table),
        delivery.rows.iter().map(|r| r.len() as u64).sum(),
    );
    if delivery.table == "relay_checkpoint" {
        for row in &delivery.rows {
            match checkpoint_observation(row) {
                Some((chain, at)) => rengine_metrics::operational::age_since(
                    format!("relay|{chain}|observation_to_clickhouse"),
                    at,
                ),
                None => rengine_metrics::counters::increment_counter(
                    "monitoring|checkpoint_export_timestamp_invalid",
                ),
            }
        }
    }
    rengine_metrics::observe(
        "analytics|acknowledge",
        db.acknowledge_analytics(delivery.id),
    )
    .await?;
    rengine_metrics::counters::set_gauge(
        "analytics|last_export_unix_ms",
        chrono::Utc::now().timestamp_millis() as u64,
    );
    Ok(true)
}

async fn sample_backlog(db: &DuckDb) {
    match db.analytics_status().await {
        Ok(status) => {
            use rengine_metrics::counters::set_gauge;
            set_gauge("analytics|pending_rows", status.pending_rows);
            set_gauge("analytics|pending_bytes", status.pending_bytes);
            // Compute age inside DuckDB using the same timezone as its naive
            // created_at defaults; interpreting local wall time as UTC hid lag.
            set_gauge(
                "analytics|oldest_pending_age_ms",
                status.oldest_pending_age_ms,
            );
            set_gauge(
                "analytics|status_sample_unix_ms",
                chrono::Utc::now().timestamp_millis() as u64,
            );
            if status.pending_rows > 0 {
                info!(?status, "analytic export backlog");
            }
        }
        Err(err) => error!(?err, "could not inspect analytic export backlog"),
    }
}

// ClickHouse's DateTime64(9) serde adapter writes integer Unix nanoseconds.
fn checkpoint_observation(row: &str) -> Option<(u64, chrono::DateTime<chrono::Utc>)> {
    let value: serde_json::Value = serde_json::from_str(row).ok()?;
    Some((
        value["chain_id"].as_u64()?,
        chrono::DateTime::from_timestamp_nanos(value["observed_at"].as_i64()?),
    ))
}

#[cfg(test)]
mod monitoring_tests {
    #[test]
    fn checkpoint_timing_uses_serialized_observation_not_export_record_time() {
        let row =
            r#"{"chain_id":1,"observed_at":1750000000000000000,"recorded_at":1750000009000000000}"#;
        let (chain, at) = super::checkpoint_observation(row).unwrap();
        assert_eq!(chain, 1);
        assert_eq!(at.timestamp_nanos_opt(), Some(1750000000000000000));
        assert!(super::checkpoint_observation(r#"{"chain_id":1}"#).is_none());
    }
}
