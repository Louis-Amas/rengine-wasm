mod clickhouse;
mod duckdb;
mod metrics;
mod migrate;
mod offload;
mod outbox;

pub use crate::{clickhouse::ClickHouseSink, duckdb::DuckDb, outbox::AnalyticsStatus};
use crate::{
    metrics::spawn_metrics_drainer,
    offload::{spawn_offload_drainer, DurableSink},
};
use anyhow::Result;
use rengine_config::DbConfig;
use rengine_interfaces::db::AnalyticRepository;
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinHandle};

/// DuckDB owns recovery state and all pending analytics. ClickHouse is an
/// optional asynchronous export destination; it is not required at startup.
pub struct Db {
    pub duckdb: Arc<DuckDb>,
    analytic: Arc<dyn AnalyticRepository>,
    stopping: watch::Sender<bool>,
    metrics_handle: Option<JoinHandle<()>>,
    offload_handle: Option<JoinHandle<()>>,
}

impl Db {
    pub async fn new(config: DbConfig) -> Result<Self> {
        let duckdb = Arc::new(
            DuckDb::with_outbox_limit(&config.duck_db_path, config.analytics_max_pending_bytes)
                .await?,
        );
        let (stopping, stopped) = watch::channel(false);
        let analytic: Arc<dyn AnalyticRepository> = Arc::new(DurableSink {
            db: duckdb.clone(),
            stopping: stopped,
        });
        let metrics_interval = config
            .clickhouse
            .as_ref()
            .map_or(Duration::from_secs(10), |c| c.metrics_interval);
        let metrics_handle = Some(spawn_metrics_drainer(analytic.clone(), metrics_interval));
        let offload_handle = config
            .clickhouse
            .map(|ch_cfg| spawn_offload_drainer(duckdb.clone(), ch_cfg));
        Ok(Self {
            duckdb,
            analytic,
            stopping,
            metrics_handle,
            offload_handle,
        })
    }

    /// Local DuckDB writer, independent of the optional exporter.
    pub fn analytics(&self) -> Arc<dyn AnalyticRepository> {
        self.analytic.clone()
    }

    pub async fn record_analytics(&self, records: Vec<rengine_types::db::Record>) -> Result<()> {
        self.analytic.batch_insert(records).await
    }

    /// Wake blocked producers when the engine receives a shutdown request.
    pub fn analytics_shutdown_signal(&self) -> watch::Sender<bool> {
        self.stopping.clone()
    }

    pub async fn stop(&mut self) {
        self.stopping.send_replace(true);
        if let Some(h) = self.metrics_handle.take() {
            h.abort();
            let _ = h.await;
        }
        if let Some(h) = self.offload_handle.take() {
            h.abort();
            let _ = h.await;
        }
        // Claimed deliveries survive cancellation, including a lost remote ACK.
        // Finish transactions already handed to the actor before closing it.
        if let Err(err) = self.duckdb.shutdown().await {
            tracing::error!(?err, "DuckDB shutdown barrier failed");
        }
    }
}
