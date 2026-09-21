//! Kafka is Relay's only upstream data source. No broker commits are used as
//! recovery authority: raw rows and next offsets travel in the same engine
//! batch as their derived ledger updates, then await the DuckDB write receipt.
//! Every instance manually assigns all partitions (never group-sharded state).
pub mod decode;
pub mod tx_refs;

use anyhow::{Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rdkafka::{
    config::ClientConfig,
    consumer::{BaseConsumer, Consumer, StreamConsumer},
    Message, Offset, TopicPartitionList,
};
use rengine_config::RelayKafkaConfig;
use rengine_types::{
    relay::{Cursor, RelayAction},
    Timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::timeout;

pub const TABLES: &[&str] = &[
    "currencies",
    "swap_currencies",
    "processed_requests",
    "processed_request_entries",
    "balance_events",
    "balances",
    "app_fee_claims",
];
pub const ACK: &str = "relay:kafka:ack";
pub const HEALTH: &str = "relay:kafka:health";
const ROW_PREFIX: &str = "relay:kafka:row:";
const OFFSET_PREFIX: &str = "relay:kafka:offset:";
const IDENTITY: &str = "relay:kafka:identity";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedRow {
    pub table: String,
    pub row: Value,
    pub deleted: bool,
}
#[derive(Clone)]
pub struct Record {
    pub topic: String,
    pub partition: i32,
    pub offset: i64,
    pub timestamp_ms: Option<i64>,
    pub key: Option<Vec<u8>>,
    pub payload: Option<Vec<u8>>,
}
#[derive(Default)]
pub struct Projection {
    pub rows: BTreeMap<String, CachedRow>,
    pub offsets: BTreeMap<(String, i32), i64>,
    pub liquidity_topic: Option<String>,
    liquidity_book: rengine_types::relay::liquidity::Book,
}

fn cursor(name: impl Into<String>, value: impl Into<String>) -> RelayAction {
    RelayAction::SetCursor(Cursor {
        name: name.into().into(),
        value: value.into().into(),
        updated_at: Timestamp::now(),
    })
}

impl Projection {
    pub fn restore(cursors: &BTreeMap<smol_str::SmolStr, Cursor>) -> Result<Self> {
        let mut out = Self::default();
        for c in cursors.values() {
            if c.name.starts_with(ROW_PREFIX) {
                out.rows.insert(
                    c.name.to_string(),
                    serde_json::from_str(&c.value).context("invalid persisted CDC row")?,
                );
            }
            if c.name.starts_with(OFFSET_PREFIX) {
                let (topic, partition, next): (String, i32, i64) =
                    serde_json::from_str(&c.value).context("invalid persisted Kafka offset")?;
                anyhow::ensure!(next >= 0, "negative persisted Kafka offset");
                out.offsets.insert((topic, partition), next);
            }
        }
        for row in out
            .rows
            .values()
            .filter(|r| r.table == "liquidity_commands")
        {
            out.liquidity_book
                .apply(serde_json::from_value(row.row.clone())?)?;
        }
        Ok(out)
    }
    pub fn offset_action(topic: &str, partition: i32, next: i64) -> RelayAction {
        cursor(
            format!("{OFFSET_PREFIX}{topic}:{partition}"),
            serde_json::to_string(&(topic, partition, next)).expect("offset serializes"),
        )
    }
    pub fn snapshot_actions(&self) -> Result<Vec<RelayAction>> {
        let mut actions = self
            .rows
            .iter()
            .map(|(key, row)| Ok(cursor(key.clone(), serde_json::to_string(row)?)))
            .collect::<Result<Vec<_>>>()?;
        actions.extend(
            self.offsets
                .iter()
                .map(|((topic, partition), next)| Self::offset_action(topic, *partition, *next)),
        );
        Ok(actions)
    }
    /// Validate and merge before mutating any cache or offset. Poison records
    /// stop ingestion; they are never acknowledged or automatically skipped.
    pub fn apply(&mut self, record: Record) -> Result<(Option<decode::Row>, Vec<RelayAction>)> {
        if self.liquidity_topic.as_deref() == Some(record.topic.as_str()) {
            anyhow::ensure!(
                record.partition == 0,
                "liquidity commands require one ordered partition"
            );
            let value: Value = serde_json::from_slice(
                record
                    .payload
                    .as_deref()
                    .context("liquidity command tombstones are not allowed")?,
            )?;
            let command: rengine_types::relay::liquidity::Command =
                serde_json::from_value(value.clone())
                    .context("invalid canonical liquidity command")?;
            // Atomic validation precedes both the cache and its source offset.
            self.liquidity_book.apply(command.clone())?;
            let next = record
                .offset
                .checked_add(1)
                .context("Kafka offset overflow")?;
            let key = format!("{ROW_PREFIX}liquidity:{:020}", record.offset);
            let row = CachedRow {
                table: "liquidity_commands".into(),
                row: value,
                deleted: false,
            };
            let actions = vec![
                cursor(key.clone(), serde_json::to_string(&row)?),
                Self::offset_action(&record.topic, record.partition, next),
            ];
            self.rows.insert(key, row);
            self.offsets.insert((record.topic, record.partition), next);
            return Ok((Some(decode::Row::Liquidity(command)), actions));
        }
        let table = record
            .topic
            .rsplit('.')
            .next()
            .context("topic has no table")?;
        anyhow::ensure!(TABLES.contains(&table), "unexpected topic {}", record.topic);
        let key: Value =
            serde_json::from_slice(record.key.as_deref().context("CDC record has no key")?)?;
        let key = key.get("payload").unwrap_or(&key);
        anyhow::ensure!(key.is_object(), "CDC key must be a JSON object");
        let row_key = format!(
            "{ROW_PREFIX}{}:{}",
            record.topic,
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(key)?)
        );
        let mut actions = Vec::new();
        let mut changed = None;
        let payload = record
            .payload
            .as_deref()
            .map(serde_json::from_slice::<Value>)
            .transpose()
            .context("invalid Debezium JSON")?;
        let value = payload.as_ref().map(|v| v.get("payload").unwrap_or(v));
        // A compacted topic may retain only a tombstone after our checkpoint.
        // Apply it to the cached row too; otherwise a deleted balance survives.
        let tombstone = value.is_none_or(Value::is_null);
        let value = if tombstone {
            self.rows.get(&row_key).filter(|r| !r.deleted).map(|previous| serde_json::json!({"op":"d","before":previous.row,"ts_ms":record.timestamp_ms}))
        } else {
            value.cloned()
        };
        if let Some(value) = value {
            let value = value.get("payload").unwrap_or(&value);
            if !value.is_null() {
                let op = value["op"].as_str().context("CDC envelope missing op")?;
                anyhow::ensure!(
                    ["r", "c", "u", "d"].contains(&op),
                    "unsupported CDC op {op}"
                );
                let deleted = op == "d";
                let previous = self.rows.get(&row_key);
                let mut row = if deleted {
                    previous
                        .map(|r| r.row.clone())
                        .unwrap_or_else(|| value["before"].clone())
                } else {
                    value["after"].clone()
                };
                decode::merge_toast(&mut row, previous.map(|p| &p.row))?;
                // A deletion of a current internal balance means no remaining
                // balance. Historical orders, events and claims are retained.
                if deleted && table == "balances" {
                    row["amount"] = Value::String("0".into());
                    let at = value["ts_ms"]
                        .as_i64()
                        .and_then(chrono::DateTime::from_timestamp_millis)
                        .context("balance deletion requires ts_ms")?;
                    row["updated_at"] = Value::String(at.to_rfc3339());
                }
                let decoded =
                    decode::decode(table, &row).with_context(|| format!("decoding {table}"))?;
                changed = Some(decoded);
                let cached = CachedRow {
                    table: table.into(),
                    row,
                    deleted,
                };
                actions.push(cursor(row_key.clone(), serde_json::to_string(&cached)?));
                self.rows.insert(row_key, cached);
            }
        }
        let next = record
            .offset
            .checked_add(1)
            .context("Kafka offset overflow")?;
        self.offsets
            .insert((record.topic.clone(), record.partition), next);
        actions.push(Self::offset_action(&record.topic, record.partition, next));
        Ok((changed, actions))
    }
    pub fn currencies(&self) -> Result<Vec<crate::source::CurrencyRow>> {
        self.rows
            .values()
            .filter(|r| !r.deleted && ["currencies", "swap_currencies"].contains(&r.table.as_str()))
            .map(|r| match decode::decode(&r.table, &r.row)? {
                decode::Row::Currency(c) => Ok(c),
                _ => unreachable!(),
            })
            .collect()
    }
}

pub struct KafkaSource {
    consumer: Arc<StreamConsumer>,
    // Keep metadata/offset probes off the connection carrying long-poll fetches.
    monitor: Arc<BaseConsumer>,
    pub projection: Projection,
    topics: Vec<String>,
    identity: String,
    restored_identity: Option<String>,
    partitions: BTreeMap<(String, i32), i64>,
}

impl KafkaSource {
    pub async fn connect(
        config: &RelayKafkaConfig,
        include_swap: bool,
        cursors: &BTreeMap<smol_str::SmolStr, Cursor>,
    ) -> Result<Self> {
        let identity = config.topic_prefix.clone();
        let restored_identity = cursors.get(IDENTITY).map(|c| c.value.to_string());
        let mut client = ClientConfig::new();
        for (key, value) in &config.properties {
            anyhow::ensure!(
                key.starts_with("security.") || key.starts_with("sasl.") || key.starts_with("ssl."),
                "Kafka property {key} is not a security/transport property"
            );
            let value = if let Some(name) = value.strip_prefix('$') {
                std::env::var(name).with_context(|| {
                    format!("missing Kafka property environment variable {name}")
                })?
            } else {
                value.clone()
            };
            client.set(key, value);
        }
        client
            .set("bootstrap.servers", &config.brokers)
            .set("group.id", &config.group_id)
            .set("enable.auto.commit", "false")
            .set("enable.auto.offset.store", "false")
            .set("auto.offset.reset", "error")
            .set("allow.auto.create.topics", "false")
            .set("isolation.level", "read_committed");
        let consumer: StreamConsumer = client.create().context("creating Kafka consumer")?;
        let monitor: BaseConsumer = client.create().context("creating Kafka monitor")?;
        let mut topics: Vec<String> = TABLES
            .iter()
            .filter(|t| include_swap || **t != "swap_currencies")
            .map(|t| format!("{}.{t}", config.topic_prefix))
            .collect();
        if let Some(topic) = &config.liquidity_operations_topic {
            anyhow::ensure!(
                !topic.trim().is_empty() && !topics.contains(topic),
                "invalid liquidity operations topic"
            );
            topics.push(topic.clone());
        }
        let mut projection = Projection::restore(cursors)?;
        projection.liquidity_topic = config.liquidity_operations_topic.clone();
        let mut source = Self {
            consumer: Arc::new(consumer),
            monitor: Arc::new(monitor),
            projection,
            topics,
            identity,
            restored_identity,
            partitions: BTreeMap::new(),
        };
        timeout(config.startup_timeout, source.bootstrap())
            .await
            .context("Kafka CDC bootstrap timed out (missing snapshot or unreachable broker)")??;
        Ok(source)
    }
    async fn watermarks(&self) -> Result<BTreeMap<(String, i32), (i64, i64)>> {
        let consumer = self.monitor.clone();
        let topics = self.topics.clone();
        tokio::task::spawn_blocking(move || {
            let mut result = BTreeMap::new();
            for topic in topics {
                let metadata = consumer.fetch_metadata(Some(&topic), Duration::from_secs(3))?;
                let info = metadata
                    .topics()
                    .iter()
                    .find(|t| t.name() == topic)
                    .context("required CDC topic missing")?;
                anyhow::ensure!(
                    info.error().is_none() && !info.partitions().is_empty(),
                    "required CDC topic {topic} unavailable: {:?}",
                    info.error()
                );
                for partition in info.partitions() {
                    anyhow::ensure!(partition.error().is_none(), "CDC partition unavailable");
                    result.insert(
                        (topic.clone(), partition.id()),
                        consumer.fetch_watermarks(
                            &topic,
                            partition.id(),
                            Duration::from_secs(3),
                        )?,
                    );
                }
            }
            Ok(result)
        })
        .await?
    }
    async fn bootstrap(&mut self) -> Result<()> {
        let watermarks = self.watermarks().await?;
        if let Some(topic) = &self.projection.liquidity_topic {
            anyhow::ensure!(
                watermarks.keys().filter(|(name, _)| name == topic).count() == 1
                    && watermarks.contains_key(&(topic.clone(), 0)),
                "liquidity commands require exactly one partition"
            );
        }
        let monitor = self.monitor.clone();
        let cluster = tokio::task::spawn_blocking(move || {
            monitor.client().fetch_cluster_id(Duration::from_secs(3))
        })
        .await?
        .context("Kafka cluster identity unavailable")?;
        self.identity = serde_json::to_string(&(&self.identity, cluster))?;
        if let Some(old) = &self.restored_identity {
            anyhow::ensure!(
                old == &self.identity,
                "Kafka cluster or topic prefix changed; use the matching recovery store"
            );
        }
        let mut assignment = TopicPartitionList::new();
        for ((topic, partition), (low, high)) in &watermarks {
            let next = self
                .projection
                .offsets
                .get(&(topic.clone(), *partition))
                .copied()
                .unwrap_or(0);
            anyhow::ensure!(next >= *low && next <= *high, "Kafka retention/reset gap in {topic}[{partition}]: required {next}, available {low}..{high}; restore a complete CDC snapshot");
            assignment.add_partition_offset(topic, *partition, Offset::Offset(next))?;
            self.partitions.insert((topic.clone(), *partition), *high);
            self.projection
                .offsets
                .entry((topic.clone(), *partition))
                .or_insert(next);
        }
        anyhow::ensure!(
            self.projection
                .offsets
                .keys()
                .all(|p| self.partitions.contains_key(p)),
            "CDC topic/partition removed from configuration; use a separate recovery store"
        );
        self.consumer.assign(&assignment)?;
        while self
            .partitions
            .iter()
            .any(|(key, high)| self.projection.offsets.get(key).copied().unwrap_or(0) < *high)
        {
            let record = self.recv().await?;
            self.projection.apply(record)?;
        }
        Ok(())
    }
    pub async fn recv(&self) -> Result<Record> {
        let m = self.consumer.recv().await?;
        Ok(Record {
            topic: m.topic().into(),
            partition: m.partition(),
            offset: m.offset(),
            timestamp_ms: m.timestamp().to_millis(),
            key: m.key().map(<[u8]>::to_vec),
            payload: m.payload().map(<[u8]>::to_vec),
        })
    }
    pub fn snapshot_actions(&self) -> Result<Vec<RelayAction>> {
        let mut actions = self.projection.snapshot_actions()?;
        actions.push(cursor(IDENTITY, self.identity.clone()));
        actions.push(cursor(
            "relay:liquidity:source",
            self.projection
                .liquidity_topic
                .as_deref()
                .unwrap_or("disabled"),
        ));
        Ok(actions)
    }
    pub async fn caught_up(&self) -> Result<bool> {
        let watermarks = self.watermarks().await?;
        anyhow::ensure!(
            watermarks.keys().eq(self.partitions.keys()),
            "Kafka partitions changed; restart to assign the complete stream"
        );
        for (key, (low, high)) in watermarks {
            let next = self.projection.offsets.get(&key).copied().unwrap_or(0);
            anyhow::ensure!(
                next >= low && next <= high,
                "Kafka retention/reset gap; refusing to skip records"
            );
            if next < high {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
