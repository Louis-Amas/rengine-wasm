//! Durable analytics waiting for ClickHouse. Pending writes are coalesced into
//! immutable, single-table deliveries before any network I/O. Acknowledgement
//! deletes only that delivery, never the engine's recovery projections.
use anyhow::{ensure, Context, Result};
use duckdb::{params, Connection};
use rengine_types::db::Record;
use serde::Serialize;
use std::collections::BTreeMap;

const MAX_ROWS: usize = 5_000;
const MAX_BYTES: usize = 4 * 1024 * 1024;

pub(crate) const CREATE_SQL: &str = r#"
CREATE SEQUENCE IF NOT EXISTS analytics_sequence;
CREATE TABLE IF NOT EXISTS analytics_outbox (
    sequence BIGINT DEFAULT nextval('analytics_sequence') PRIMARY KEY,
    table_name VARCHAR NOT NULL,
    payload VARCHAR NOT NULL,
    row_count BIGINT NOT NULL,
    payload_bytes BIGINT NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT current_timestamp
);
CREATE TABLE IF NOT EXISTS analytics_delivery (
    sequence BIGINT DEFAULT nextval('analytics_sequence') PRIMARY KEY,
    id VARCHAR UNIQUE NOT NULL,
    table_name VARCHAR NOT NULL,
    payload VARCHAR NOT NULL,
    row_count BIGINT NOT NULL,
    payload_bytes BIGINT NOT NULL,
    created_at TIMESTAMP NOT NULL,
    source_through BIGINT NOT NULL DEFAULT 0
);
ALTER TABLE analytics_delivery ADD COLUMN IF NOT EXISTS source_through BIGINT DEFAULT 0;
CREATE TABLE IF NOT EXISTS analytics_export_progress (singleton BOOLEAN PRIMARY KEY, through_sequence BIGINT NOT NULL);
INSERT INTO analytics_export_progress VALUES (true, 0) ON CONFLICT DO NOTHING;
"#;

#[derive(Clone, Debug)]
pub(crate) struct Delivery {
    pub id: String,
    pub table: String,
    pub rows: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AnalyticsStatus {
    pub pending_rows: u64,
    pub pending_bytes: u64,
    pub oldest_pending_at: Option<String>,
    pub oldest_pending_age_ms: u64,
}

pub(crate) fn status(conn: &Connection) -> Result<AnalyticsStatus> {
    Ok(conn.query_row(
        "SELECT CAST(coalesce(sum(row_count), 0) AS BIGINT),
                CAST(coalesce(sum(payload_bytes), 0) AS BIGINT),
                CAST(min(created_at) AS VARCHAR),
                CAST(coalesce(greatest(date_diff('millisecond', min(created_at),
                    CAST(current_timestamp AS TIMESTAMP)), 0), 0) AS BIGINT)
         FROM (SELECT row_count, payload_bytes, created_at FROM analytics_outbox
               UNION ALL SELECT row_count, payload_bytes, created_at FROM analytics_delivery)",
        [],
        |row| {
            Ok(AnalyticsStatus {
                pending_rows: row.get::<_, i64>(0)? as u64,
                pending_bytes: row.get::<_, i64>(1)? as u64,
                oldest_pending_at: row.get(2)?,
                oldest_pending_age_ms: row.get::<_, i64>(3)? as u64,
            })
        },
    )?)
}

#[derive(Clone)]
pub(crate) struct Pending {
    table: String,
    payload: String,
    rows: usize,
}

pub(crate) fn encode(records: &[Record]) -> Result<Vec<Pending>> {
    let mut tables: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for record in records {
        let (table, payload) = crate::clickhouse::encode_record(record)?;
        tables.entry(table).or_default().push(payload);
    }
    let mut pending = Vec::new();
    for (table, rows) in tables {
        let mut chunk = Vec::new();
        let mut bytes = 0;
        for row in rows {
            if !chunk.is_empty() && (chunk.len() >= MAX_ROWS || bytes + row.len() > MAX_BYTES) {
                pending.push(Pending {
                    table: table.into(),
                    payload: serde_json::to_string(&chunk)?,
                    rows: chunk.len(),
                });
                chunk.clear();
                bytes = 0;
            }
            bytes += row.len();
            chunk.push(row);
        }
        if !chunk.is_empty() {
            pending.push(Pending {
                table: table.into(),
                payload: serde_json::to_string(&chunk)?,
                rows: chunk.len(),
            });
        }
    }
    Ok(pending)
}

pub(crate) fn size(pending: &[Pending]) -> u64 {
    pending.iter().map(|p| p.payload.len() as u64).sum()
}

/// Caller supplies a transaction so a Relay projection and its history commit together.
pub(crate) fn append(conn: &Connection, pending: &[Pending], limit: u64) -> Result<Option<i64>> {
    if pending.is_empty() {
        return Ok(None);
    }
    let bytes = size(pending);
    ensure!(
        bytes <= limit,
        "analytic batch exceeds analyticsMaxPendingBytes ({bytes} > {limit})"
    );
    let current = status(conn)?;
    ensure!(
        current.pending_bytes.saturating_add(bytes) <= limit,
        "analytic outbox full: {} bytes pending; limit {limit}",
        current.pending_bytes
    );
    let mut stmt = conn.prepare_cached(
        "INSERT INTO analytics_outbox (table_name, payload, row_count, payload_bytes) VALUES (?, ?, ?, ?)"
    )?;
    for p in pending {
        stmt.execute(params![
            p.table,
            p.payload,
            p.rows as i64,
            p.payload.len() as i64
        ])?;
    }
    Ok(Some(conn.query_row(
        "SELECT max(sequence) FROM analytics_outbox",
        [],
        |r| r.get(0),
    )?))
}

/// Freeze bounded rows into stable delivery batches. Always retry the oldest
/// unfinished delivery before creating new ones; timestamps and row order stay fixed.
pub(crate) fn claim(conn: &mut Connection) -> Result<Option<Delivery>> {
    let tx = conn.transaction()?;
    let active: i64 = tx.query_row("SELECT count(*) FROM analytics_delivery", [], |r| r.get(0))?;
    if active == 0 {
        let pending = {
            let mut stmt = tx.prepare(
                "SELECT sequence, table_name, CAST(created_at AS VARCHAR), payload_bytes, row_count
                 FROM analytics_outbox ORDER BY sequence LIMIT 64",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            rows.collect::<duckdb::Result<Vec<_>>>()?
        };
        let mut tables: BTreeMap<String, (Vec<String>, String)> = BTreeMap::new();
        let mut bytes = 0;
        let mut count = 0;
        let mut source_through = 0;
        for (sequence, table, created_at, payload_bytes, row_count) in pending {
            if count > 0
                && (bytes + payload_bytes > MAX_BYTES as i64 || count + row_count > MAX_ROWS as i64)
            {
                break;
            }
            // Do not load 64 multi-megabyte payloads only to consume the first
            // bounded chunk. Inspect sizes first, then read selected payloads.
            let payload: String = tx.query_row(
                "SELECT payload FROM analytics_outbox WHERE sequence = ?",
                [sequence],
                |row| row.get(0),
            )?;
            let rows: Vec<String> =
                serde_json::from_str(&payload).context("corrupt analytic outbox payload")?;
            tables
                .entry(table)
                .or_insert_with(|| (Vec::new(), created_at))
                .0
                .extend(rows);
            tx.execute(
                "DELETE FROM analytics_outbox WHERE sequence = ?",
                [sequence],
            )?;
            bytes += payload_bytes;
            count += row_count;
            source_through = sequence;
        }
        for (table, (rows, created_at)) in tables {
            let payload = serde_json::to_string(&rows)?;
            tx.execute(
                "INSERT INTO analytics_delivery (id, table_name, payload, row_count, payload_bytes, created_at, source_through)
                 VALUES (?, ?, ?, ?, ?, CAST(? AS TIMESTAMP), ?)",
                params![uuid::Uuid::new_v4().to_string(), table, payload, rows.len() as i64, payload.len() as i64, created_at, source_through],
            )?;
        }
    }
    let next = {
        let mut stmt = tx.prepare(
            "SELECT id, table_name, payload FROM analytics_delivery ORDER BY sequence LIMIT 1",
        )?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            Some(Delivery {
                id: row.get(0)?,
                table: row.get(1)?,
                rows: serde_json::from_str(&row.get::<_, String>(2)?)?,
            })
        } else {
            None
        }
    };
    tx.commit()?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{offload::DurableSink, DuckDb};
    use chrono::{TimeZone, Utc};
    use rengine_interfaces::db::{AnalyticRepository, RelayRepository};
    use rengine_types::{
        db::{BalanceDb, CounterRow, RelayWriteBatch},
        relay::{Cursor, RelayEvent},
    };
    use rust_decimal_macros::dec;
    use std::{sync::Arc, time::Duration};

    fn counter() -> Record {
        Record::Counter(CounterRow {
            recorded_at: Utc.timestamp_opt(1700000000, 123456789).unwrap(),
            name: "outbox-test".into(),
            count: 7,
        })
    }

    #[test]
    fn backlog_age_uses_database_wall_clock() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("SET TimeZone='Europe/Paris'")?;
        conn.execute_batch(CREATE_SQL)?;
        assert_eq!(status(&conn)?.oldest_pending_age_ms, 0);
        conn.execute("INSERT INTO analytics_outbox (table_name,payload,row_count,payload_bytes,created_at) VALUES ('latency','[]',1,2,CAST(current_timestamp AS TIMESTAMP) - INTERVAL 5 SECOND)", [])?;
        let age = status(&conn)?.oldest_pending_age_ms;
        assert!((5000..10_000).contains(&age), "age={age}");
        Ok(())
    }
    fn balance() -> BalanceDb {
        BalanceDb {
            received_at: Utc::now()
                .date_naive()
                .and_hms_nano_opt(0, 0, 0, 987654321)
                .unwrap()
                .and_utc(),
            account: "test-account".into(),
            symbol: "ETH".into(),
            balance: dec!(1234567890.123456789012345678),
        }
    }
    fn cursor(value: &str) -> RelayEvent {
        RelayEvent::Cursor(Cursor {
            name: "test-cursor".into(),
            value: value.into(),
            updated_at: Utc::now().into(),
        })
    }

    fn engine_records() -> Vec<Record> {
        use rengine_types::db::*;
        let at = balance().received_at;
        vec![
            Record::TopBook(TopBookDb {
                received_at: at,
                venue: "test".into(),
                base: "ETH".into(),
                quote: "USD".into(),
                market_type: "spot".into(),
                bid_price: dec!(1234.567891234567891234),
                bid_size: dec!(2),
                ask_price: dec!(1235),
                ask_size: dec!(3),
            }),
            Record::L2Book(L2BookDb {
                received_at: at,
                venue: "test".into(),
                base: "ETH".into(),
                quote: "USD".into(),
                market_type: "spot".into(),
                sequence: 42,
                book_json: "{\"bids\":[],\"asks\":[]}".into(),
            }),
            Record::Trade(TradeDb {
                received_at: at,
                emitted_at: at,
                order_id: 1,
                trade_id: 2,
                account: "test".into(),
                base: "ETH".into(),
                quote: "USD".into(),
                side: "bid".into(),
                market_type: "spot".into(),
                price: dec!(1234),
                size: dec!(0.123456789012345678),
                fee: dec!(0.01),
                fee_symbol: "USD".into(),
            }),
            Record::OpenOrder(OpenOrderDb {
                received_at: at,
                order_id: "order".into(),
                venue: "test".into(),
                base: "ETH".into(),
                quote: "USD".into(),
                market_type: "spot".into(),
                side: "bid".into(),
                account_id: "account".into(),
                time_in_force: "gtc".into(),
                sent_at: at,
            }),
            Record::Position(PositionDb {
                received_at: at,
                venue: "test".into(),
                symbol: "ETH".into(),
                side: "bid".into(),
                account_id: "account".into(),
                position_type: "net".into(),
                size: dec!(2),
            }),
            Record::Exposure(ExposureDb {
                set_at: at,
                account: "account".into(),
                symbol: "ETH".into(),
                balance: dec!(-0.123456789012345678),
            }),
            Record::Indicator(IndicatorDb {
                set_at: at,
                key: "signal".into(),
                value: dec!(0.123456789012345678),
            }),
            Record::StrategyLog(StrategyLogsDb {
                emitted_at: at,
                strategy_id: "strategy".into(),
                logs: "test log".into(),
                requests: "{\"result\":[]}".into(),
            }),
            Record::TransformerLog(TransformerLogsDb {
                emitted_at: at,
                transformer_id: "transformer".into(),
                logs: "test log".into(),
                requests: "{\"result\":[]}".into(),
            }),
            Record::Latency(LatencySnapshotRow {
                recorded_at: at,
                latency_id: "test".into(),
                min_us: 1,
                max_us: 3,
                total_us: 4,
                count: 2,
            }),
            Record::Storage(StorageDb {
                set_at: at,
                key: "state".into(),
                value: vec![0, 1, 127, 255],
            }),
            Record::PublicTrade(PublicTradeDb {
                received_at: at,
                venue: "test".into(),
                instrument: "ETH/USD".into(),
                price: dec!(1234),
                size: dec!(0.123456789012345678),
                side: "bid".into(),
                time: at,
                trade_id: "trade".into(),
            }),
            Record::EvmTx(EvmTxDb {
                tx_hash: "0xtest".into(),
                block_number: 42,
                nonce: 1,
                from: "0x1".into(),
                to: "0x2".into(),
                value: "123456789012345678901234567890".into(),
                gas_limit: 21000,
                gas_price: None,
                max_fee_per_gas: Some("123".into()),
                max_priority_fee_per_gas: Some("1".into()),
                data: "0x".into(),
                transfers: None,
                error: None,
                created_at: chrono::DateTime::from_timestamp_millis(at.timestamp_millis()).unwrap(),
            }),
        ]
    }

    #[tokio::test]
    async fn restart_retains_delivery_identity_money_and_nanoseconds() -> Result<()> {
        let path = std::env::temp_dir().join(format!("analytics-{}.duckdb", uuid::Uuid::new_v4()));
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        db.append_analytics(encode(&[Record::Balance(balance()), counter()])?)
            .await?;
        let first = db.claim_analytics().await?.unwrap();
        assert_eq!(first.table, "balance");
        let decoded: BalanceDb = serde_json::from_str(&first.rows[0])?;
        assert_eq!(decoded, balance());
        db.shutdown().await?;
        drop(db);
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        let resumed = db.claim_analytics().await?.unwrap();
        assert_eq!(resumed.id, first.id);
        assert_eq!(resumed.rows, first.rows);
        assert_eq!(db.analytics_status().await?.pending_rows, 2);
        db.acknowledge_analytics(resumed.id).await?;
        let second = db.claim_analytics().await?.unwrap();
        assert_eq!(second.table, "counter_metric");
        db.acknowledge_analytics(second.id).await?;
        assert!(db.claim_analytics().await?.is_none());
        db.shutdown().await?;
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn relay_projection_and_history_rollback_together_on_full_outbox() -> Result<()> {
        let db = DuckDb::with_outbox_limit(":memory:", 1).await?;
        assert!(db
            .upsert_relay_events(vec![cursor("uncommitted")])
            .await
            .is_err());
        assert!(db.load_relay_events().await?.is_empty());
        assert_eq!(db.analytics_status().await?.pending_rows, 0);
        db.shutdown().await
    }

    #[tokio::test]
    async fn relay_history_keeps_versions_and_timestamps_before_projection_collapse() -> Result<()>
    {
        let db = DuckDb::new(":memory:").await?;
        let t1 = Utc.timestamp_opt(1700000000, 100).unwrap();
        let t2 = Utc.timestamp_opt(1700000000, 200).unwrap();
        db.commit_relay_batches(vec![
            RelayWriteBatch {
                recorded_at: t1,
                events: vec![cursor("first")],
            },
            RelayWriteBatch {
                recorded_at: t2,
                events: vec![cursor("second")],
            },
        ])
        .await?;
        let restored = db.load_relay_events().await?;
        assert_eq!(restored.len(), 1);
        assert!(matches!(&restored[0], RelayEvent::Cursor(c) if c.value == "second"));
        assert_eq!(db.analytics_status().await?.pending_rows, 4);
        let delivery = db.claim_analytics().await?.unwrap();
        assert_eq!(delivery.table, "relay_cursor");
        let rows: Vec<rengine_types::db::RelayCursorDb> = delivery
            .rows
            .iter()
            .map(|r| serde_json::from_str(r))
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(rows[0].recorded_at, t1);
        assert_eq!(rows[1].recorded_at, t2);
        db.shutdown().await
    }

    #[tokio::test]
    async fn raw_cdc_rows_are_recovered_without_analytic_export() -> Result<()> {
        let db = DuckDb::new(":memory:").await?;
        db.upsert_relay_events(vec![RelayEvent::Cursor(Cursor {
            name: "relay:kafka:row:private".into(),
            value: "raw-row".into(),
            updated_at: Utc::now().into(),
        })])
        .await?;
        assert_eq!(db.load_relay_events().await?.len(), 1);
        assert_eq!(db.analytics_status().await?.pending_rows, 0);
        db.shutdown().await
    }

    #[tokio::test]
    async fn full_queue_blocks_until_export_and_shutdown_wakes_blocked_producer() -> Result<()> {
        let pending = encode(&[counter()])?;
        let db = Arc::new(DuckDb::with_outbox_limit(":memory:", size(&pending)).await?);
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let sink = Arc::new(DurableSink {
            db: db.clone(),
            stopping,
        });
        sink.batch_insert(vec![counter()]).await?;
        let other = sink.clone();
        let producer = tokio::spawn(async move { other.batch_insert(vec![counter()]).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!producer.is_finished());
        let delivery = db.claim_analytics().await?.unwrap();
        db.acknowledge_analytics(delivery.id).await?;
        tokio::time::timeout(Duration::from_secs(3), producer).await???;
        assert_eq!(db.analytics_status().await?.pending_rows, 1);
        let producer = tokio::spawn(async move { sink.batch_insert(vec![counter()]).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.send_replace(true);
        assert!(tokio::time::timeout(Duration::from_secs(2), producer)
            .await??
            .is_err());
        assert_eq!(db.analytics_status().await?.pending_rows, 1);
        db.shutdown().await
    }

    #[tokio::test]
    async fn offline_db_starts_and_accepts_analytics_without_clickhouse() -> Result<()> {
        let mut db = crate::Db::new(rengine_config::DbConfig::default()).await?;
        db.record_analytics(vec![counter()]).await?;
        assert!(db.duckdb.analytics_status().await?.pending_rows >= 1);
        db.stop().await;
        Ok(())
    }

    /// Real 25.8 server: partial multi-table delivery, accepted INSERT with lost
    /// local ACK, retry after local restart, and retry after an actual HTTP failure.
    #[tokio::test]
    async fn clickhouse_outbox_retries_after_restart_without_duplicate_rows() -> Result<()> {
        if std::env::var("RELAY_CLICKHOUSE_TESTS").as_deref() != Ok("1") {
            return Ok(());
        }
        use testcontainers::{
            core::{IntoContainerPort, WaitFor},
            runners::AsyncRunner,
            GenericImage, ImageExt,
        };
        let container = GenericImage::new("clickhouse/clickhouse-server", "25.8-alpine")
            .with_exposed_port(8123.tcp())
            .with_wait_for(WaitFor::message_on_stderr("Logging errors to"))
            .with_env_var("CLICKHOUSE_USER", "user")
            .with_env_var("CLICKHOUSE_PASSWORD", "password")
            .with_env_var("CLICKHOUSE_DB", "rengine")
            .start()
            .await?;
        let port = container.get_host_port_ipv4(8123).await?;
        let mut cfg = rengine_config::ClickHouseConfig {
            url: format!("http://127.0.0.1:{port}"),
            db_name: "rengine".into(),
            user: "user".into(),
            password: "password".into(),
            metrics_interval: Duration::from_secs(60),
            offload_interval: Duration::from_millis(100),
            save_public_trade: false,
            save_l2_book: false,
        };
        let client = reqwest::Client::new();
        for _ in 0..100 {
            if client
                .get(format!("{}/ping", cfg.url))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let sink = crate::ClickHouseSink::try_new(&cfg).await?;
        // A ReplacingMergeTree background merge must not hide a duplicate in the test.
        client
            .post(&cfg.url)
            .basic_auth("user", Some("password"))
            .query(&[("database", "rengine")])
            .body("SYSTEM STOP MERGES balance")
            .send()
            .await?
            .error_for_status()?;
        let path = std::env::temp_dir().join(format!(
            "analytics-clickhouse-{}.duckdb",
            uuid::Uuid::new_v4()
        ));
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        db.append_analytics(encode(&[Record::Balance(balance()), counter()])?)
            .await?;
        let first = db.claim_analytics().await?.unwrap();
        sink.deliver(&first).await?;
        // Kill the local owner before persisting the acknowledgement.
        db.shutdown().await?;
        drop(db);
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        let again = db.claim_analytics().await?.unwrap();
        assert_eq!(again.id, first.id);
        sink.deliver(&again).await?;
        db.acknowledge_analytics(again.id).await?;
        // The first table is now ACKed. A failure in the remaining table must
        // leave only that table pending, not cause the first table to be resent.
        cfg.password = "wrong-password".into();
        let unavailable = crate::ClickHouseSink::new(&cfg);
        assert!(crate::offload::export_one(&db, &unavailable).await.is_err());
        assert_eq!(db.analytics_status().await?.pending_rows, 1);
        let remaining = db.claim_analytics().await?.unwrap();
        assert_eq!(remaining.table, "counter_metric");
        sink.deliver(&remaining).await?; // another lost ACK, on a plain MergeTree
        assert!(crate::offload::export_one(&db, &sink).await?);
        assert!(!crate::offload::export_one(&db, &sink).await?);
        for table in ["balance", "counter_metric"] {
            let response = client
                .post(&cfg.url)
                .basic_auth("user", Some("password"))
                .query(&[("database", "rengine")])
                .body(format!("SELECT count() FROM {table}"))
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            assert_eq!(response.trim(), "1", "duplicate or missing rows in {table}");
        }
        let response = client
            .post(&cfg.url)
            .basic_auth("user", Some("password"))
            .query(&[("database", "rengine")])
            .body("SELECT toString(balance) FROM balance")
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        assert_eq!(response.trim(), "1234567890.123456789012345678");
        db.shutdown().await?;
        drop(db);

        // Every non-Relay Record category crosses DuckDB and the same exporter.
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        let records = engine_records();
        db.append_analytics(encode(&records)?).await?;
        while crate::offload::export_one(&db, &sink).await? {}
        let query_client = clickhouse::Client::default()
            .with_url(&cfg.url)
            .with_user("user")
            .with_password("password")
            .with_database("rengine")
            .with_option("output_format_binary_write_json_as_string", "1");
        macro_rules! check_rows {
            ($($variant:ident : $row:ty => $table:literal),+ $(,)?) => {
                for record in records {
                    match record {
                        $(Record::$variant(expected) => {
                            let actual: $row = query_client.query(concat!("SELECT ?fields FROM ", $table)).fetch_one().await?;
                            assert_eq!(actual, expected, "{} round trip", $table);
                        },)+
                        _ => unreachable!(),
                    }
                }
            }
        }
        use rengine_types::db::*;
        check_rows! {
            TopBook: TopBookDb => "top_book", L2Book: L2BookDb => "l2_book",
            Trade: TradeDb => "trade", OpenOrder: OpenOrderDb => "open_order",
            Position: PositionDb => "position", Exposure: ExposureDb => "exposure",
            Indicator: IndicatorDb => "indicator", StrategyLog: StrategyLogsDb => "strategy_log",
            TransformerLog: TransformerLogsDb => "transformer_log", Latency: LatencySnapshotRow => "latency",
            Storage: StorageDb => "storage", PublicTrade: PublicTradeDb => "public_trade", EvmTx: EvmTxDb => "evm_tx",
        }
        db.shutdown().await?;
        drop(db);

        // The actual background worker: boot with an unavailable destination,
        // commit locally, shut down, then catch up using the same file.
        let make_config = |clickhouse| rengine_config::DbConfig {
            duck_db_path: path.to_string_lossy().into_owned(),
            clickhouse: Some(clickhouse),
            ..rengine_config::DbConfig::default()
        };
        let mut offline = tokio::time::timeout(
            Duration::from_secs(2),
            crate::Db::new(make_config(cfg.clone())),
        )
        .await??;
        offline
            .record_analytics(vec![Record::Counter(CounterRow {
                recorded_at: Utc::now(),
                name: "restart-worker".into(),
                count: 123,
            })])
            .await?;
        assert!(offline.duckdb.analytics_status().await?.pending_rows > 0);
        offline.stop().await;
        drop(offline);
        cfg.password = "password".into();
        let mut online = crate::Db::new(make_config(cfg.clone())).await?;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if online.duckdb.analytics_status().await?.pending_rows == 0 {
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;
        let response = client
            .post(&cfg.url)
            .basic_auth("user", Some("password"))
            .query(&[("database", "rengine")])
            .body("SELECT count() FROM counter_metric WHERE name = 'restart-worker'")
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        assert_eq!(response.trim(), "1");
        online.stop().await;
        std::fs::remove_file(path)?;
        Ok(())
    }
}
