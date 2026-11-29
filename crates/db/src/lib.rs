mod clickhouse;
mod duckdb;
mod metrics;
mod migrate;
mod offload;

use crate::{metrics::spawn_metrics_drainer, offload::OffloadSink};
pub use crate::{clickhouse::ClickHouseSink, duckdb::DuckDb};
use anyhow::Result;
use rengine_config::DbConfig;
use rengine_interfaces::db::AnalyticRepository;
use std::sync::Arc;
use tokio::task::JoinHandle;


pub struct Db {
    pub duckdb: Arc<DuckDb>,
    clickhouse: Option<Arc<ClickHouseSink>>,
    analytic: Option<Arc<dyn AnalyticRepository>>,
    metrics_handle: Option<JoinHandle<()>>,
    offload_handle: Option<JoinHandle<()>>,
}

impl Db {
    pub async fn new(config: DbConfig) -> Result<Self> {
        let duckdb = Arc::new(DuckDb::new(&config.duck_db_path).await?);

        let (clickhouse, analytic, metrics_handle, offload_handle) =
            if let Some(ch_cfg) = config.clickhouse {
                let sink = Arc::new(ClickHouseSink::try_new(&ch_cfg).await?);
                let metrics_handle = spawn_metrics_drainer(sink.clone(), ch_cfg.metrics_interval);


                let (offload, offload_handle) =
                    OffloadSink::new(sink.clone(), ch_cfg.offload_interval);
                let analytic: Arc<dyn AnalyticRepository> = Arc::new(offload);
                (
                    Some(sink),
                    Some(analytic),
                    Some(metrics_handle),
                    Some(offload_handle),
                )
            } else {
                (None, None, None, None)
            };

        Ok(Self {
            duckdb,
            clickhouse,
            analytic,
            metrics_handle,
            offload_handle,
        })
    }


    pub const fn clickhouse(&self) -> Option<&Arc<ClickHouseSink>> {
        self.clickhouse.as_ref()
    }


    pub fn analytic_repo(&self) -> Option<Arc<dyn AnalyticRepository>> {
        self.analytic.clone()
    }

    pub async fn stop(&mut self) {
        if let Some(h) = self.metrics_handle.take() {
            h.abort();
        }
        if let Some(h) = self.offload_handle.take() {
            h.abort();
        }
        self.duckdb.stop_async().await;
    }
}
