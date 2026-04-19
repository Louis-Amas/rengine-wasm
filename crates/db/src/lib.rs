mod clickhouse;
mod duckdb;
mod migrate;
mod offloader;

use crate::offloader::{spawn_metrics_drainer, Offloader};
use anyhow::Result;
use rengine_config::DbConfig;
use rengine_interfaces::db::AnalyticRepository;
use std::sync::Arc;
use tokio::task::JoinHandle;

pub use crate::clickhouse::ClickHouseSink;
pub use crate::duckdb::DuckDb;

/// Aggregates the `DuckDb` actor (primary write target) and an optional `ClickHouse`
/// offloader that periodically drains the DuckDB analytic queue.
pub struct Db {
    pub duckdb: Arc<DuckDb>,
    clickhouse: Option<Arc<ClickHouseSink>>,
    offloader: Option<Offloader>,
    metrics_handle: Option<JoinHandle<()>>,
}

impl Db {
    pub async fn new(config: DbConfig) -> Result<Self> {
        let duckdb = Arc::new(DuckDb::new(&config.duck_db_path).await?);

        let (clickhouse, offloader, metrics_handle) = if let Some(ch_cfg) = config.clickhouse {
            let sink = Arc::new(ClickHouseSink::try_new(&ch_cfg).await?);
            let offloader = Offloader::spawn(
                duckdb.clone(),
                sink.clone(),
                ch_cfg.offload_interval,
                ch_cfg.offload_batch_size,
            );
            let metrics_handle = spawn_metrics_drainer(duckdb.clone(), ch_cfg.metrics_interval);
            (Some(sink), Some(offloader), Some(metrics_handle))
        } else {
            (None, None, None)
        };

        Ok(Self {
            duckdb,
            clickhouse,
            offloader,
            metrics_handle,
        })
    }

    /// `ClickHouse` sink if configured, for direct access (e.g. in tests).
    pub fn clickhouse(&self) -> Option<&Arc<ClickHouseSink>> {
        self.clickhouse.as_ref()
    }

    /// Returns an analytic sink if offloading to `ClickHouse` is enabled. When it's not,
    /// returns `None` so callers can skip queuing records they don't intend to persist.
    pub fn analytic_repo(&self) -> Option<Arc<dyn AnalyticRepository>> {
        self.clickhouse
            .as_ref()
            .map(|_| self.duckdb.clone() as Arc<dyn AnalyticRepository>)
    }

    pub async fn stop(&mut self) {
        if let Some(h) = self.metrics_handle.take() {
            h.abort();
        }
        if let Some(off) = self.offloader.take() {
            off.stop().await;
        }
        self.duckdb.stop();
    }
}
