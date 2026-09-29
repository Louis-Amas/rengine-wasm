use crate::migrate::Migration;
use anyhow::{Context, Result};
use clickhouse::{
    inserter::{Inserter, Quantities},
    Client,
};
use futures::future::{join_all, BoxFuture};
use rengine_config::ClickHouseConfig;
use rengine_interfaces::db::AnalyticRepository;
use rengine_types::db::{
    BalanceDb, CounterRow, EvmTxDb, ExposureDb, IndicatorDb, L2BookDb, LatencySnapshotRow,
    OpenOrderDb, PositionDb, PublicTradeDb, Record, RelayAssetDb, RelayCheckpointDb, RelayClaimDb,
    RelayCoverageDb, RelayCursorDb, RelayEventDb, RelayExecutionDb, RelayExposureDb,
    RelayInternalBaselineDb, RelayInternalEventDb, RelayInvalidationDb, RelayLiquidityDb,
    RelayLiquidityLegDb, RelayLiquidityTargetDb, RelayMovementDb, RelayOrderDb, RelayOrderLegDb,
    RelayReconciliationDb, RelayWalletDb, StorageDb, StrategyLogsDb, TopBookDb, TradeDb,
    TransformerLogsDb,
};
use std::{sync::Arc, time::Duration};

/// Stateless-ish `ClickHouse` sink. Owns the client and the migration bookkeeping; flushing
/// a batch creates short-lived inserters, writes every row, then commits once.
pub struct ClickHouseSink {
    client: Arc<Client>,
}

impl ClickHouseSink {
    pub(crate) fn new(config: &ClickHouseConfig) -> Self {
        let client = Client::default()
            .with_url(&config.url)
            .with_user(&config.user)
            .with_password(&config.password)
            .with_database(&config.db_name)
            .with_option("allow_experimental_json_type", "1")
            .with_option("input_format_binary_read_json_as_string", "1")
            .with_option("output_format_binary_write_json_as_string", "1");

        Self {
            client: Arc::new(client),
        }
    }

    pub async fn try_new(config: &ClickHouseConfig) -> Result<Self> {
        let sink = Self::new(config);
        sink.initialize().await?;
        Ok(sink)
    }

    pub(crate) async fn initialize(&self) -> Result<()> {
        Migration::new(self.client.clone())
            .run()
            .await
            .context("ClickHouse migrations")?;
        // Existing tables also need retry deduplication. Keep this idempotent:
        // a restart after a partial schema setup must finish the remaining tables.
        for table in ANALYTIC_TABLES {
            self.client
                .query(&format!(
                "ALTER TABLE {table} MODIFY SETTING non_replicated_deduplication_window = 100000"
            ))
                .execute()
                .await?;
        }
        Ok(())
    }

    /// Insert a batch of records as a single commit. Returns the number of rows accepted.
    pub async fn flush(&self, records: Vec<Record>) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }

        let mut batch = Batch::new(&self.client);
        let n = records.len();

        for record in records {
            batch.write(record).await?;
        }

        batch.commit().await?;
        Ok(n)
    }
}

#[async_trait::async_trait]
impl AnalyticRepository for ClickHouseSink {
    async fn batch_insert(&self, records: Vec<Record>) -> Result<()> {
        self.flush(records).await.map(|_| ())
    }
}

/// Declares the [`Batch`] of per-table inserters: one `Record` variant, one
/// row type, one table. Adding a table is one line here plus its migration.
macro_rules! batch_tables {
    ($( $variant:ident => $field:ident : $row:ty = $table:literal, )+) => {
        /// A short-lived group of per-table inserters. Created per flush, destroyed on commit.
        struct Batch {
            $( $field: Inserter<$row>, )+
        }

        pub(crate) const ANALYTIC_TABLES: &[&str] = &[$($table,)+];

        /// Serialize the concrete row directly. Going through a serde JSON Value
        /// or tagged-enum Content would lose support for the i128 money columns.
        pub(crate) fn encode_record(record: &Record) -> Result<(&'static str, String)> {
            match record {
                $(Record::$variant(row) => Ok(($table, serde_json::to_string(row)?)),)+
            }
        }

        impl ClickHouseSink {
            /// One immutable, single-table delivery; identity and rows survive retries.
            pub(crate) async fn deliver(&self, batch: &crate::outbox::Delivery) -> Result<()> {
                match batch.table.as_str() {
                    $($table => {
                        let mut insert = self.client.insert::<$row>($table).await?
                            .with_option("insert_deduplicate", "1")
                            .with_option("insert_deduplication_token", &batch.id);
                        for payload in &batch.rows {
                            let row: $row = serde_json::from_str(payload)?;
                            insert.write(&row).await?;
                        }
                        insert.end().await?;
                    },)+
                    table => anyhow::bail!("unknown analytic outbox table: {table}"),
                }
                Ok(())
            }
        }

        impl Batch {
            fn new(client: &Client) -> Self {
                // Period is `None` — we commit explicitly at the end of the batch.
                let p: Option<Duration> = None;
                Self {
                    $( $field: client.inserter::<$row>($table).with_period(p), )+
                }
            }

            async fn write(&mut self, record: Record) -> Result<()> {
                match record {
                    $( Record::$variant(v) => self.$field.write(&v).await, )+
                }
                .context("ClickHouse write")?;
                Ok(())
            }

            async fn commit(self) -> Result<()> {
                // Commit all tables. We keep committing on error so partial batches still land,
                // then surface the first failure.
                let ends: Vec<BoxFuture<'static, clickhouse::error::Result<Quantities>>> = vec![
                    $( Box::pin(self.$field.end()), )+
                ];
                for result in join_all(ends).await {
                    result.context("ClickHouse commit")?;
                }
                Ok(())
            }
        }
    };
}

batch_tables! {
    TopBook => top_book: TopBookDb = "top_book",
    Balance => balance: BalanceDb = "balance",
    Trade => trade: TradeDb = "trade",
    OpenOrder => open_order: OpenOrderDb = "open_order",
    Position => position: PositionDb = "position",
    Exposure => exposure: ExposureDb = "exposure",
    Indicator => indicator: IndicatorDb = "indicator",
    StrategyLog => strategy_log: StrategyLogsDb = "strategy_log",
    TransformerLog => transformer_log: TransformerLogsDb = "transformer_log",
    PublicTrade => public_trade: PublicTradeDb = "public_trade",
    Latency => latency: LatencySnapshotRow = "latency",
    Counter => counter: CounterRow = "counter_metric",
    Storage => storage: StorageDb = "storage",
    EvmTx => evm_tx: EvmTxDb = "evm_tx",
    L2Book => l2_book: L2BookDb = "l2_book",
    RelayEvent => relay_event: RelayEventDb = "relay_event",
    RelayLiquidity => relay_liquidity: RelayLiquidityDb = "relay_liquidity",
    RelayLiquidityLeg => relay_liquidity_leg: RelayLiquidityLegDb = "relay_liquidity_leg",
    RelayLiquidityTarget => relay_liquidity_target: RelayLiquidityTargetDb = "relay_liquidity_target",
    RelayAsset => relay_asset: RelayAssetDb = "relay_asset",
    RelayWallet => relay_wallet: RelayWalletDb = "relay_wallet",
    RelayCheckpoint => relay_checkpoint: RelayCheckpointDb = "relay_checkpoint",
    RelayExecution => relay_execution: RelayExecutionDb = "relay_execution",
    RelayMovement => relay_movement: RelayMovementDb = "relay_movement",
    RelayOrder => relay_order: RelayOrderDb = "relay_order",
    RelayOrderLeg => relay_order_leg: RelayOrderLegDb = "relay_order_leg",
    RelayInternalEvent => relay_internal_event: RelayInternalEventDb = "relay_internal_event",
    RelayInternalBaseline => relay_internal_baseline: RelayInternalBaselineDb = "relay_internal_baseline",
    RelayClaim => relay_claim: RelayClaimDb = "relay_claim",
    RelayCoverage => relay_coverage: RelayCoverageDb = "relay_coverage",
    RelayReconciliation => relay_reconciliation: RelayReconciliationDb = "relay_reconciliation",
    RelayCursor => relay_cursor: RelayCursorDb = "relay_cursor",
    RelayInvalidation => relay_invalidation: RelayInvalidationDb = "relay_invalidation",
    RelayExposure => relay_exposure: RelayExposureDb = "relay_exposure",
}
