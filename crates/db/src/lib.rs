mod clickhouse;
mod duckdb;
mod metrics;
mod migrate;

use crate::metrics::spawn_metrics_drainer;
pub use crate::{clickhouse::ClickHouseSink, duckdb::DuckDb};
use anyhow::Result;
use rengine_config::DbConfig;
use rengine_interfaces::db::AnalyticRepository;
use std::sync::Arc;
use tokio::task::JoinHandle;

/// Aggregates the `DuckDb` actor (used for local persistence — strategies,
/// transformers, trades, market metadata, …) and an optional `ClickHouse`
/// sink that records (top books, trades, indicators, …) are flushed to
/// directly.
pub struct Db {
    pub duckdb: Arc<DuckDb>,
    clickhouse: Option<Arc<ClickHouseSink>>,
    metrics_handle: Option<JoinHandle<()>>,
}

impl Db {
    pub async fn new(config: DbConfig) -> Result<Self> {
        let duckdb = Arc::new(DuckDb::new(&config.duck_db_path).await?);

        let (clickhouse, metrics_handle) = if let Some(ch_cfg) = config.clickhouse {
            let sink = Arc::new(ClickHouseSink::try_new(&ch_cfg).await?);
            let metrics_handle = spawn_metrics_drainer(sink.clone(), ch_cfg.metrics_interval);
            (Some(sink), Some(metrics_handle))
        } else {
            (None, None)
        };

        Ok(Self {
            duckdb,
            clickhouse,
            metrics_handle,
        })
    }

    /// `ClickHouse` sink if configured, for direct access (e.g. in tests).
    pub const fn clickhouse(&self) -> Option<&Arc<ClickHouseSink>> {
        self.clickhouse.as_ref()
    }

    /// Returns an analytic sink if `ClickHouse` is configured. Records are
    /// written directly through the sink — no local queue.
    pub fn analytic_repo(&self) -> Option<Arc<dyn AnalyticRepository>> {
        self.clickhouse
            .as_ref()
            .map(|s| s.clone() as Arc<dyn AnalyticRepository>)
    }

    pub async fn stop(&mut self) {
        if let Some(h) = self.metrics_handle.take() {
            h.abort();
        }
        self.duckdb.stop();
    }
}
