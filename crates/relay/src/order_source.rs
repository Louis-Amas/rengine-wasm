//! Select one order transport. Recovery stores cannot silently switch sources.
use crate::{config::ResolvedRelayConfig, kafka::KafkaSource, postgres::PostgresSource};
use anyhow::{ensure, Result};
use rengine_types::relay::Cursor;
use smol_str::SmolStr;
use std::collections::BTreeMap;

pub const HEALTH: &str = "relay:source:health";
pub const MODE: &str = "relay:source:mode";

pub enum OrderSource {
    Kafka(KafkaSource),
    Postgres(PostgresSource),
}

impl OrderSource {
    pub async fn connect(
        config: &ResolvedRelayConfig,
        cursors: &BTreeMap<SmolStr, Cursor>,
    ) -> Result<Self> {
        let mode = if config.kafka.is_some() {
            "kafka"
        } else {
            "postgres"
        };
        let previous = cursors.get(MODE).map(|c| c.value.as_str()).or_else(|| {
            cursors
                .keys()
                .any(|k| k.starts_with("relay:kafka:"))
                .then_some("kafka")
        });
        ensure!(
            previous.is_none_or(|old| old == mode),
            "order source changed; use a separate DuckDB file for each source mode"
        );
        if let Some(kafka) = &config.kafka {
            Ok(Self::Kafka(KafkaSource::connect(kafka, cursors).await?))
        } else {
            Ok(Self::Postgres(
                PostgresSource::connect(config, cursors).await?,
            ))
        }
    }
}
