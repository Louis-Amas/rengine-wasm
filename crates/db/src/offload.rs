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
        let pending = outbox::encode(&records)?;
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
            match self.db.append_analytics(pending.clone()).await {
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
        // Only this background task owns the engine's ClickHouse connection.
        let sink = ClickHouseSink::new(&config);
        let period = config.offload_interval;
        let mut ticker = interval(period.max(Duration::from_millis(100)));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut initialized = false;
        loop {
            ticker.tick().await;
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
            // Bound work per tick while still draining a backlog faster than ingestion.
            for _ in 0..64 {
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
            match db.analytics_status().await {
                Ok(status) if status.pending_rows > 0 => info!(?status, "analytic export backlog"),
                Err(err) => error!(?err, "could not inspect analytic export backlog"),
                _ => {}
            }
        }
    })
}

pub(crate) async fn export_one(db: &DuckDb, sink: &ClickHouseSink) -> Result<bool> {
    let Some(delivery) = db.claim_analytics().await? else {
        return Ok(false);
    };
    tokio::time::timeout(Duration::from_secs(30), sink.deliver(&delivery)).await??;
    db.acknowledge_analytics(delivery.id).await?;
    Ok(true)
}
