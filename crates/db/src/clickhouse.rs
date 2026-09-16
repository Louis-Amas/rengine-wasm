use crate::migrate::Migration;
use anyhow::{Context, Result};
use clickhouse::{inserter::Inserter, Client};
use rengine_config::ClickHouseConfig;
use rengine_interfaces::db::AnalyticRepository;
use rengine_types::db::{
    BalanceDb, CounterRow, EvmTxDb, ExposureDb, IndicatorDb, L2BookDb, LatencySnapshotRow,
    OpenOrderDb, PositionDb, PublicTradeDb, Record, RelayEventDb, StorageDb, StrategyLogsDb,
    TopBookDb, TradeDb, TransformerLogsDb,
};
use std::{marker::PhantomData, sync::Arc, time::Duration};

/// Stateless-ish `ClickHouse` sink. Owns the client and the migration bookkeeping; flushing
/// a batch creates short-lived inserters, writes every row, then commits once.
pub struct ClickHouseSink {
    client: Arc<Client>,
}

impl ClickHouseSink {
    pub async fn try_new(config: &ClickHouseConfig) -> Result<Self> {
        let client = Client::default()
            .with_url(&config.url)
            .with_user(&config.user)
            .with_password(&config.password)
            .with_database(&config.db_name)
            .with_option("allow_experimental_json_type", "1")
            .with_option("input_format_binary_read_json_as_string", "1")
            .with_option("output_format_binary_write_json_as_string", "1");

        let client = Arc::new(client);
        Migration::new(client.clone())
            .run()
            .await
            .context("ClickHouse migrations")?;

        Ok(Self { client })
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

/// A short-lived group of per-table inserters. Created per flush, destroyed on commit.
struct Batch<'a> {
    top_book: Inserter<TopBookDb>,
    balance: Inserter<BalanceDb>,
    trade: Inserter<TradeDb>,
    open_order: Inserter<OpenOrderDb>,
    position: Inserter<PositionDb>,
    exposure: Inserter<ExposureDb>,
    indicator: Inserter<IndicatorDb>,
    strategy_log: Inserter<StrategyLogsDb>,
    transformer_log: Inserter<TransformerLogsDb>,
    public_trade: Inserter<PublicTradeDb>,
    latency: Inserter<LatencySnapshotRow>,
    counter: Inserter<CounterRow>,
    storage: Inserter<StorageDb>,
    evm_tx: Inserter<EvmTxDb>,
    l2_book: Inserter<L2BookDb>,
    relay_event: Inserter<RelayEventDb>,
    _marker: PhantomData<&'a ()>,
}

impl Batch<'_> {
    fn new(client: &Client) -> Self {
        // Period is `None` — we commit explicitly at the end of the batch.
        let p: Option<Duration> = None;
        Self {
            top_book: client.inserter::<TopBookDb>("top_book").with_period(p),
            balance: client.inserter::<BalanceDb>("balance").with_period(p),
            trade: client.inserter::<TradeDb>("trade").with_period(p),
            open_order: client.inserter::<OpenOrderDb>("open_order").with_period(p),
            position: client.inserter::<PositionDb>("position").with_period(p),
            exposure: client.inserter::<ExposureDb>("exposure").with_period(p),
            indicator: client.inserter::<IndicatorDb>("indicator").with_period(p),
            strategy_log: client
                .inserter::<StrategyLogsDb>("strategy_log")
                .with_period(p),
            transformer_log: client
                .inserter::<TransformerLogsDb>("transformer_log")
                .with_period(p),
            public_trade: client
                .inserter::<PublicTradeDb>("public_trade")
                .with_period(p),
            latency: client
                .inserter::<LatencySnapshotRow>("latency")
                .with_period(p),
            counter: client
                .inserter::<CounterRow>("counter_metric")
                .with_period(p),
            storage: client.inserter::<StorageDb>("storage").with_period(p),
            evm_tx: client.inserter::<EvmTxDb>("evm_tx").with_period(p),
            l2_book: client.inserter::<L2BookDb>("l2_book").with_period(p),
            relay_event: client
                .inserter::<RelayEventDb>("relay_event")
                .with_period(p),
            _marker: PhantomData,
        }
    }

    async fn write(&mut self, record: Record) -> Result<()> {
        match record {
            Record::TopBook(v) => self.top_book.write(&v).await,
            Record::Balance(v) => self.balance.write(&v).await,
            Record::Trade(v) => self.trade.write(&v).await,
            Record::OpenOrder(v) => self.open_order.write(&v).await,
            Record::Position(v) => self.position.write(&v).await,
            Record::Exposure(v) => self.exposure.write(&v).await,
            Record::Indicator(v) => self.indicator.write(&v).await,
            Record::StrategyLog(v) => self.strategy_log.write(&v).await,
            Record::TransformerLog(v) => self.transformer_log.write(&v).await,
            Record::Latency(v) => self.latency.write(&v).await,
            Record::Counter(v) => self.counter.write(&v).await,
            Record::Storage(v) => self.storage.write(&v).await,
            Record::PublicTrade(v) => self.public_trade.write(&v).await,
            Record::EvmTx(v) => self.evm_tx.write(&v).await,
            Record::L2Book(v) => self.l2_book.write(&v).await,
            Record::RelayEvent(v) => self.relay_event.write(&v).await,
        }
        .context("ClickHouse write")?;
        Ok(())
    }

    async fn commit(self) -> Result<()> {
        // Commit all tables. We keep committing on error so partial batches still land,
        // then surface the first failure.
        let results = tokio::join!(
            self.top_book.end(),
            self.balance.end(),
            self.trade.end(),
            self.open_order.end(),
            self.position.end(),
            self.exposure.end(),
            self.indicator.end(),
            self.strategy_log.end(),
            self.transformer_log.end(),
            self.public_trade.end(),
            self.latency.end(),
            self.counter.end(),
            self.storage.end(),
            self.evm_tx.end(),
            self.l2_book.end(),
            self.relay_event.end(),
        );

        let results = [
            results.0, results.1, results.2, results.3, results.4, results.5, results.6, results.7,
            results.8, results.9, results.10, results.11, results.12, results.13, results.14,
            results.15,
        ];
        for r in results {
            r.context("ClickHouse commit")?;
        }
        Ok(())
    }
}
