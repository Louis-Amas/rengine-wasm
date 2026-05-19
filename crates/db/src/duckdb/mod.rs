mod analytics;
mod evm_logs;
mod market_metadata;
mod market_selection;
mod multicalls;
mod strategies;
mod trades;
mod transformers;
mod utils;

use self::{
    analytics::{
        handle_delete_analytics, handle_fetch_analytics, handle_purge_old_analytics,
        handle_queue_size, handle_record_analytics,
    },
    evm_logs::{handle_add_evm_logs, handle_list_evm_logs, handle_remove_evm_logs},
    market_metadata::{
        handle_get as handle_get_market_metadata, handle_list as handle_list_market_metadata,
        handle_purge as handle_purge_market_metadata,
        handle_upsert as handle_upsert_market_metadata,
    },
    market_selection::{handle_list_all_markets, handle_list_markets, handle_set_markets},
    multicalls::{handle_add_multicall, handle_list_multicalls, handle_remove_multicall},
    strategies::{handle_add_strategy, handle_list_strategies, handle_toggle_strategy},
    trades::{
        handle_add_trades, handle_delete_initial_cex_balance, handle_list_trades,
        handle_load_exposures, handle_load_initial_cex_balances, handle_upsert_initial_cex_balance,
    },
    transformers::{
        handle_add_transformer, handle_list_transformers, handle_toggle_transformer,
        handle_update_transformer_config,
    },
};
use anyhow::Result;
use duckdb::Connection;
use rengine_interfaces::db::{
    AnalyticRepository, EvmLogsRepository, MarketMetadataRepository, MarketSelectionRepository,
    MultiCallRepository, StrategyRepository, TradesRepository, TransformerRepository,
};

/// Result of fetching analytic records: last seen seq + records, if any.
pub(super) type FetchAnalyticsResult = Result<Option<(i64, Vec<Record>)>>;
use rengine_types::{
    db::{
        EvmLogsDb, Exposure, InitialCexBalance, MarketMetadataDb, MarketSelectionDb, MultiCallDb,
        Record, StrategyDb, TradeDb, TransformerDb,
    },
    Account, Instrument, MultiCallId, Symbol, Venue,
};
use rust_decimal::Decimal;
use std::time::Duration;
use tokio::{
    sync::{
        mpsc::{self, unbounded_channel},
        oneshot,
    },
    task::JoinHandle,
};
use tracing::error;

enum DuckDbMessage {
    AddStrategy {
        strategy: StrategyDb,
        resp: oneshot::Sender<Result<()>>,
    },
    AddTransformer {
        transformer: TransformerDb,
        resp: oneshot::Sender<Result<()>>,
    },
    AddMultiCall {
        multicall: MultiCallDb,
        resp: oneshot::Sender<Result<()>>,
    },
    RemoveMultiCall {
        venue: Venue,
        name: MultiCallId,
        resp: oneshot::Sender<Result<()>>,
    },
    ListMulticall {
        venue: Venue,
        resp: oneshot::Sender<Result<Vec<MultiCallDb>>>,
    },
    ToggleStrategy {
        name: String,
        enabled: bool,
        resp: oneshot::Sender<Result<()>>,
    },
    ToggleTransformer {
        name: String,
        enabled: bool,
        resp: oneshot::Sender<Result<()>>,
    },
    UpdateTransformerConfig {
        name: String,
        config_toml: String,
        resp: oneshot::Sender<Result<()>>,
    },
    ListStrategies {
        resp: oneshot::Sender<Result<Vec<StrategyDb>>>,
    },
    ListTransformers {
        resp: oneshot::Sender<Result<Vec<TransformerDb>>>,
    },
    AddTrades {
        trades: Vec<TradeDb>,
        resp: oneshot::Sender<Result<()>>,
    },
    ListTrades {
        account: Account,
        resp: oneshot::Sender<Result<Vec<TradeDb>>>,
    },
    LoadExposures {
        account: Account,
        resp: oneshot::Sender<Result<Vec<Exposure>>>,
    },
    UpsertInitialCexBalance {
        account: Account,
        symbol: Symbol,
        amount: Decimal,
        resp: oneshot::Sender<Result<()>>,
    },
    LoadInitialCexBalances {
        account: Account,
        resp: oneshot::Sender<Result<Vec<InitialCexBalance>>>,
    },
    DeleteInitialCexBalance {
        account: Account,
        symbol: Symbol,
        resp: oneshot::Sender<Result<bool>>,
    },
    AddEvmLogs {
        evm_logs: EvmLogsDb,
        resp: oneshot::Sender<Result<()>>,
    },
    RemoveEvmLogs {
        venue: Venue,
        name: String,
        resp: oneshot::Sender<Result<()>>,
    },
    ListEvmLogs {
        venue: Venue,
        resp: oneshot::Sender<Result<Vec<EvmLogsDb>>>,
    },
    RecordAnalytics {
        records: Vec<Record>,
        resp: oneshot::Sender<Result<()>>,
    },
    FetchAnalytics {
        limit: usize,
        resp: oneshot::Sender<FetchAnalyticsResult>,
    },
    DeleteAnalytics {
        up_to_seq: i64,
        resp: oneshot::Sender<Result<()>>,
    },
    AnalyticsQueueSize {
        resp: oneshot::Sender<Result<u64>>,
    },
    PurgeOldAnalytics {
        retention_seconds: i64,
        resp: oneshot::Sender<Result<u64>>,
    },
    SetMarketSelection {
        venue: Venue,
        markets: Vec<MarketSelectionDb>,
        resp: oneshot::Sender<Result<()>>,
    },
    ListMarketSelection {
        venue: Venue,
        resp: oneshot::Sender<Result<Vec<MarketSelectionDb>>>,
    },
    ListAllMarketSelection {
        resp: oneshot::Sender<Result<Vec<MarketSelectionDb>>>,
    },
    UpsertMarketMetadata {
        rows: Vec<MarketMetadataDb>,
        resp: oneshot::Sender<Result<()>>,
    },
    ListMarketMetadata {
        venue: Venue,
        resp: oneshot::Sender<Result<Vec<MarketMetadataDb>>>,
    },
    GetMarketMetadata {
        venue: Venue,
        instrument: Instrument,
        resp: oneshot::Sender<Result<Option<MarketMetadataDb>>>,
    },
    PurgeMarketMetadata {
        venue: Venue,
        keep: Vec<Instrument>,
        resp: oneshot::Sender<Result<()>>,
    },
}

async fn run_duckdb_actor(
    mut rx: mpsc::UnboundedReceiver<DuckDbMessage>,
    db_path: &str,
) -> Result<JoinHandle<()>> {
    let mut conn = Connection::open(db_path)?;

    conn.execute(
        r#"
        CREATE TABLE IF NOT EXISTS strategy (
            strategy_name TEXT PRIMARY KEY,
            wasm BLOB NOT NULL,
            enabled BOOLEAN NOT NULL,
            source TEXT,
            config_toml TEXT NOT NULL DEFAULT ''
        );
        "#,
        [],
    )?;
    // Backfill column for pre-existing databases.
    let _ = conn.execute(
        "ALTER TABLE strategy ADD COLUMN config_toml TEXT NOT NULL DEFAULT '';",
        [],
    );

    conn.execute(
        r#"
        CREATE TABLE IF NOT EXISTS transformer (
            transformer_name TEXT PRIMARY KEY,
            wasm BLOB NOT NULL,
            enabled BOOLEAN NOT NULL,
            source TEXT,
            config_toml TEXT NOT NULL DEFAULT ''
        );
        "#,
        [],
    )?;
    let _ = conn.execute(
        "ALTER TABLE transformer ADD COLUMN config_toml TEXT NOT NULL DEFAULT '';",
        [],
    );

    conn.execute(
        r#"
        CREATE TABLE IF NOT EXISTS multicall (
            venue TEXT NOT NULL,
            name TEXT NOT NULL,
            wasm BLOB NOT NULL,
            source TEXT,
            PRIMARY KEY (venue, name)
        );
        "#,
        [],
    )?;

    conn.execute(
        r#"
        CREATE TABLE IF NOT EXISTS trade (
            received_at   TIMESTAMP    NOT NULL,
            emitted_at    TIMESTAMP    NOT NULL,
            order_id      BIGINT       NOT NULL,
            trade_id      BIGINT       NOT NULL UNIQUE,
            account       TEXT         NOT NULL,
            base          TEXT         NOT NULL,
            quote         TEXT         NOT NULL,
            side          TEXT         NOT NULL,
            market_type   TEXT         NOT NULL,
            price         DECIMAL(28,18) NOT NULL,
            size          DECIMAL(28,18) NOT NULL,
            fee           DECIMAL(28,18) NOT NULL,
            fee_symbol    TEXT         NOT NULL
        );
        "#,
        [],
    )?;

    conn.execute(
        r#"
        CREATE TABLE IF NOT EXISTS evm_logs (
            venue TEXT NOT NULL,
            name TEXT NOT NULL,
            wasm BLOB NOT NULL,
            source TEXT,
            PRIMARY KEY (venue, name)
        );
        "#,
        [],
    )?;

    conn.execute(
        r#"
        CREATE TABLE IF NOT EXISTS market_selection (
            venue TEXT NOT NULL,
            instrument TEXT NOT NULL,
            market_type TEXT NOT NULL,
            PRIMARY KEY (venue, instrument, market_type)
        );
        "#,
        [],
    )?;

    conn.execute(market_metadata::CREATE_SQL, [])?;

    // Manual deposits that should NOT count as trade-driven exposure.
    // Loaded at engine startup and subtracted from the exposure seed.
    conn.execute(
        r#"
        CREATE TABLE IF NOT EXISTS initial_cex_balance (
            account    TEXT           NOT NULL,
            symbol     TEXT           NOT NULL,
            amount     DECIMAL(28,18) NOT NULL,
            updated_at TIMESTAMP      NOT NULL,
            PRIMARY KEY (account, symbol)
        );
        "#,
        [],
    )?;

    conn.execute_batch(analytics::INIT_SQL)?;

    let handle = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            dispatch_message(&mut conn, msg);
        }
        error!("duckdb actor exited: message channel closed (all senders dropped)");
    });

    Ok(handle)
}

fn dispatch_message(conn: &mut Connection, msg: DuckDbMessage) {
    match msg {
        DuckDbMessage::AddStrategy { strategy, resp } => {
            handle_add_strategy(conn, strategy, resp);
        }
        DuckDbMessage::AddTransformer { transformer, resp } => {
            handle_add_transformer(conn, transformer, resp);
        }
        DuckDbMessage::AddMultiCall { multicall, resp } => {
            handle_add_multicall(conn, multicall, resp);
        }
        DuckDbMessage::RemoveMultiCall { venue, name, resp } => {
            handle_remove_multicall(conn, venue, name, resp);
        }
        DuckDbMessage::ListMulticall { venue, resp } => {
            handle_list_multicalls(conn, venue, resp);
        }
        DuckDbMessage::ToggleStrategy {
            name,
            enabled,
            resp,
        } => {
            handle_toggle_strategy(conn, name, enabled, resp);
        }
        DuckDbMessage::ToggleTransformer {
            name,
            enabled,
            resp,
        } => {
            handle_toggle_transformer(conn, name, enabled, resp);
        }
        DuckDbMessage::UpdateTransformerConfig {
            name,
            config_toml,
            resp,
        } => {
            handle_update_transformer_config(conn, name, config_toml, resp);
        }
        DuckDbMessage::ListStrategies { resp } => {
            handle_list_strategies(conn, resp);
        }
        DuckDbMessage::ListTransformers { resp } => {
            handle_list_transformers(conn, resp);
        }
        DuckDbMessage::AddTrades { trades, resp } => {
            handle_add_trades(conn, trades, resp);
        }
        DuckDbMessage::ListTrades { account, resp } => {
            handle_list_trades(conn, account, resp);
        }
        DuckDbMessage::LoadExposures { account, resp } => {
            handle_load_exposures(conn, account, resp);
        }
        DuckDbMessage::UpsertInitialCexBalance {
            account,
            symbol,
            amount,
            resp,
        } => {
            handle_upsert_initial_cex_balance(conn, account, symbol, amount, resp);
        }
        DuckDbMessage::LoadInitialCexBalances { account, resp } => {
            handle_load_initial_cex_balances(conn, account, resp);
        }
        DuckDbMessage::DeleteInitialCexBalance {
            account,
            symbol,
            resp,
        } => {
            handle_delete_initial_cex_balance(conn, account, symbol, resp);
        }
        DuckDbMessage::AddEvmLogs { evm_logs, resp } => {
            handle_add_evm_logs(conn, evm_logs, resp);
        }
        DuckDbMessage::RemoveEvmLogs { venue, name, resp } => {
            handle_remove_evm_logs(conn, venue, name, resp);
        }
        DuckDbMessage::ListEvmLogs { venue, resp } => {
            handle_list_evm_logs(conn, venue, resp);
        }
        DuckDbMessage::RecordAnalytics { records, resp } => {
            handle_record_analytics(conn, records, resp);
        }
        DuckDbMessage::FetchAnalytics { limit, resp } => {
            handle_fetch_analytics(conn, limit, resp);
        }
        DuckDbMessage::DeleteAnalytics { up_to_seq, resp } => {
            handle_delete_analytics(conn, up_to_seq, resp);
        }
        DuckDbMessage::AnalyticsQueueSize { resp } => {
            handle_queue_size(conn, resp);
        }
        DuckDbMessage::PurgeOldAnalytics {
            retention_seconds,
            resp,
        } => {
            handle_purge_old_analytics(conn, retention_seconds, resp);
        }
        DuckDbMessage::SetMarketSelection {
            venue,
            markets,
            resp,
        } => {
            handle_set_markets(conn, venue, markets, resp);
        }
        DuckDbMessage::ListMarketSelection { venue, resp } => {
            handle_list_markets(conn, venue, resp);
        }
        DuckDbMessage::ListAllMarketSelection { resp } => {
            handle_list_all_markets(conn, resp);
        }
        DuckDbMessage::UpsertMarketMetadata { rows, resp } => {
            handle_upsert_market_metadata(conn, rows, resp);
        }
        DuckDbMessage::ListMarketMetadata { venue, resp } => {
            handle_list_market_metadata(conn, venue, resp);
        }
        DuckDbMessage::GetMarketMetadata {
            venue,
            instrument,
            resp,
        } => {
            handle_get_market_metadata(conn, venue, instrument, resp);
        }
        DuckDbMessage::PurgeMarketMetadata { venue, keep, resp } => {
            handle_purge_market_metadata(conn, venue, keep, resp);
        }
    }
}

pub struct DuckDb {
    tx: mpsc::UnboundedSender<DuckDbMessage>,
    handle: JoinHandle<()>,
}

impl DuckDb {
    pub async fn new(db_path: &str) -> Result<Self> {
        let (tx, rx) = unbounded_channel();
        let handle = run_duckdb_actor(rx, db_path).await?;

        Ok(Self { tx, handle })
    }

    pub fn stop(&self) {
        self.handle.abort();
    }

    pub(crate) async fn record_analytics(&self, records: Vec<Record>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::RecordAnalytics {
            records,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    pub(crate) async fn fetch_analytics_batch(
        &self,
        limit: usize,
    ) -> Result<Option<(i64, Vec<Record>)>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::FetchAnalytics {
            limit,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    pub(crate) async fn delete_analytics_up_to(&self, up_to_seq: i64) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::DeleteAnalytics {
            up_to_seq,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    pub async fn analytics_queue_size(&self) -> Result<u64> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(DuckDbMessage::AnalyticsQueueSize { resp: resp_tx })?;
        resp_rx.await?
    }

    pub(crate) async fn purge_old_analytics(&self, retention: Duration) -> Result<u64> {
        let (resp_tx, resp_rx) = oneshot::channel();
        let retention_seconds = i64::try_from(retention.as_secs()).unwrap_or(i64::MAX);
        self.tx.send(DuckDbMessage::PurgeOldAnalytics {
            retention_seconds,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }
}

#[async_trait::async_trait]
impl AnalyticRepository for DuckDb {
    async fn batch_insert(&self, records: Vec<Record>) -> Result<()> {
        self.record_analytics(records).await
    }
}

#[async_trait::async_trait]
impl TradesRepository for DuckDb {
    async fn record_trades(&self, trades: Vec<TradeDb>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::AddTrades {
            trades,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn list_trades(&self, account: Account) -> Result<Vec<TradeDb>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::ListTrades {
            account,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn load_exposures(&self, account: Account) -> Result<Vec<Exposure>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::LoadExposures {
            account,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn upsert_initial_cex_balance(
        &self,
        account: Account,
        symbol: Symbol,
        amount: Decimal,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::UpsertInitialCexBalance {
            account,
            symbol,
            amount,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn load_initial_cex_balances(&self, account: Account) -> Result<Vec<InitialCexBalance>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::LoadInitialCexBalances {
            account,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn delete_initial_cex_balance(&self, account: Account, symbol: Symbol) -> Result<bool> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::DeleteInitialCexBalance {
            account,
            symbol,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }
}

#[async_trait::async_trait]
impl StrategyRepository for DuckDb {
    async fn add_strategy(&self, strategy: StrategyDb) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::AddStrategy {
            strategy,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn set_enable(&self, name: &str, enabled: bool) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::ToggleStrategy {
            name: name.to_string(),
            enabled,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn list_strategies(&self) -> Result<Vec<StrategyDb>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(DuckDbMessage::ListStrategies { resp: resp_tx })?;
        resp_rx.await?
    }
}

#[async_trait::async_trait]
impl TransformerRepository for DuckDb {
    async fn add_transformer(&self, transformer: TransformerDb) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::AddTransformer {
            transformer,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn set_transformer_enable(&self, name: &str, enabled: bool) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::ToggleTransformer {
            name: name.to_string(),
            enabled,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn set_transformer_config(&self, name: &str, config_toml: &str) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::UpdateTransformerConfig {
            name: name.to_string(),
            config_toml: config_toml.to_string(),
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn list_transformers(&self) -> Result<Vec<TransformerDb>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(DuckDbMessage::ListTransformers { resp: resp_tx })?;
        resp_rx.await?
    }
}

#[async_trait::async_trait]
impl MultiCallRepository for DuckDb {
    async fn add_multicall_reader(&self, multicall: MultiCallDb) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::AddMultiCall {
            multicall,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }
    async fn remove_multicall_reader(&self, venue: Venue, name: MultiCallId) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::RemoveMultiCall {
            venue,
            name,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn list_multicall(&self, venue: Venue) -> Result<Vec<MultiCallDb>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::ListMulticall {
            venue,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }
}

#[async_trait::async_trait]
impl MarketSelectionRepository for DuckDb {
    async fn set_markets(&self, venue: Venue, markets: Vec<MarketSelectionDb>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::SetMarketSelection {
            venue,
            markets,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn list_markets(&self, venue: Venue) -> Result<Vec<MarketSelectionDb>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::ListMarketSelection {
            venue,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn list_all_markets(&self) -> Result<Vec<MarketSelectionDb>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(DuckDbMessage::ListAllMarketSelection { resp: resp_tx })?;
        resp_rx.await?
    }
}

#[async_trait::async_trait]
impl MarketMetadataRepository for DuckDb {
    async fn upsert_market_metadata(&self, rows: Vec<MarketMetadataDb>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::UpsertMarketMetadata {
            rows,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn list_market_metadata(&self, venue: Venue) -> Result<Vec<MarketMetadataDb>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::ListMarketMetadata {
            venue,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn get_market_metadata(
        &self,
        venue: Venue,
        instrument: Instrument,
    ) -> Result<Option<MarketMetadataDb>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::GetMarketMetadata {
            venue,
            instrument,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn purge_market_metadata(&self, venue: Venue, keep: Vec<Instrument>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::PurgeMarketMetadata {
            venue,
            keep,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }
}

#[async_trait::async_trait]
impl EvmLogsRepository for DuckDb {
    async fn add_evm_logs(&self, evm_logs: EvmLogsDb) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::AddEvmLogs {
            evm_logs,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn remove_evm_logs(&self, venue: Venue, name: String) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::RemoveEvmLogs {
            venue,
            name,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }

    async fn list_evm_logs(&self, venue: Venue) -> Result<Vec<EvmLogsDb>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(DuckDbMessage::ListEvmLogs {
            venue,
            resp: resp_tx,
        })?;
        resp_rx.await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use rengine_interfaces::db::{MarketSelectionRepository, StrategyRepository};
    use rengine_types::{db::StrategyDb, MarketType, Side};
    use rust_decimal_macros::dec;

    #[tokio::test]
    async fn purge_old_analytics_respects_retention() {
        use rengine_types::db::{CounterRow, Record};
        use std::time::Duration;
        use tokio::time::sleep;

        let db = DuckDb::new(":memory:").await.unwrap();

        let mk_record = |name: &str| {
            Record::Counter(CounterRow {
                recorded_at: Utc::now(),
                name: name.to_string(),
                count: 1,
            })
        };

        // 1. Insert an "old" row, wait past the retention threshold.
        db.record_analytics(vec![mk_record("old")]).await.unwrap();
        sleep(Duration::from_millis(1_500)).await;

        // 2. Insert a "fresh" row right before the purge.
        db.record_analytics(vec![mk_record("fresh")]).await.unwrap();

        assert_eq!(db.analytics_queue_size().await.unwrap(), 2);

        // Purge anything older than 1 second — the "old" row qualifies, the "fresh" one doesn't.
        let removed = db
            .purge_old_analytics(Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(removed, 1, "only the old row should be purged");

        let remaining = db.analytics_queue_size().await.unwrap();
        assert_eq!(remaining, 1);

        // Sanity: the surviving row is the "fresh" one.
        let (_, records) = db.fetch_analytics_batch(10).await.unwrap().unwrap();
        match &records[0] {
            Record::Counter(row) => assert_eq!(row.name, "fresh"),
            other => panic!("unexpected record kind: {other:?}"),
        }
    }

    #[tokio::test]
    async fn purge_old_analytics_noop_when_nothing_expired() {
        use rengine_types::db::{CounterRow, Record};
        use std::time::Duration;

        let db = DuckDb::new(":memory:").await.unwrap();
        db.record_analytics(vec![Record::Counter(CounterRow {
            recorded_at: Utc::now(),
            name: "k".into(),
            count: 1,
        })])
        .await
        .unwrap();

        let removed = db
            .purge_old_analytics(Duration::from_secs(3600))
            .await
            .unwrap();
        assert_eq!(removed, 0);
        assert_eq!(db.analytics_queue_size().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn market_selection_roundtrip_and_replace() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let venue: Venue = "hyperliquid".into();

        // Initially empty.
        let rows = db.list_markets(venue.clone()).await.unwrap();
        assert!(rows.is_empty());

        // Seed three rows.
        let seed = vec![
            MarketSelectionDb {
                venue: venue.clone(),
                instrument: "@151".into(),
                market_type: MarketType::Spot,
            },
            MarketSelectionDb {
                venue: venue.clone(),
                instrument: "ETH".into(),
                market_type: MarketType::Perp,
            },
            MarketSelectionDb {
                venue: venue.clone(),
                instrument: "BTC".into(),
                market_type: MarketType::Perp,
            },
        ];
        db.set_markets(venue.clone(), seed.clone()).await.unwrap();

        let rows = db.list_markets(venue.clone()).await.unwrap();
        assert_eq!(rows.len(), 3);

        let all = db.list_all_markets().await.unwrap();
        assert_eq!(all.len(), 3);

        // Replace with a smaller set — old rows should be gone.
        let replacement = vec![MarketSelectionDb {
            venue: venue.clone(),
            instrument: "@151".into(),
            market_type: MarketType::Spot,
        }];
        db.set_markets(venue.clone(), replacement).await.unwrap();

        let rows = db.list_markets(venue.clone()).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].instrument.as_str(), "@151");

        // Clearing (empty set) wipes the venue.
        db.set_markets(venue.clone(), Vec::new()).await.unwrap();
        assert!(db.list_markets(venue).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn market_metadata_upsert_list_and_purge() {
        use rengine_interfaces::db::MarketMetadataRepository;
        use rengine_types::db::MarketMetadataDb;

        let db = DuckDb::new(":memory:").await.unwrap();
        let venue: Venue = "polymarket".into();
        let now = Utc::now();
        let rows = vec![
            MarketMetadataDb {
                venue: venue.clone(),
                instrument: "yes-abc".into(),
                market_type: MarketType::Prediction,
                base_volume_24h: None,
                quote_volume_24h: Some(dec!(12345.67)),
                open_interest: None,
                expiry: Some(now),
                resolution_source: Some("uma".into()),
                extra_json: r#"{"question":"x"}"#.to_string(),
                updated_at: now,
            },
            MarketMetadataDb {
                venue: venue.clone(),
                instrument: "no-abc".into(),
                market_type: MarketType::Prediction,
                base_volume_24h: None,
                quote_volume_24h: None,
                open_interest: None,
                expiry: None,
                resolution_source: None,
                extra_json: String::new(),
                updated_at: now,
            },
        ];
        db.upsert_market_metadata(rows.clone()).await.unwrap();

        let listed = db.list_market_metadata(venue.clone()).await.unwrap();
        assert_eq!(listed.len(), 2);

        let one = db
            .get_market_metadata(venue.clone(), "yes-abc".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(one.quote_volume_24h, Some(dec!(12345.67)));
        assert_eq!(one.resolution_source.as_deref(), Some("uma"));

        // Purge keeps only "yes-abc".
        db.purge_market_metadata(venue.clone(), vec!["yes-abc".into()])
            .await
            .unwrap();
        let after = db.list_market_metadata(venue.clone()).await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].instrument.as_str(), "yes-abc");

        // Clearing with empty keep wipes the venue.
        db.purge_market_metadata(venue.clone(), Vec::new())
            .await
            .unwrap();
        assert!(db.list_market_metadata(venue).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn market_selection_rejects_cross_venue_rows() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let venue: Venue = "hyperliquid".into();
        let other: Venue = "binance-spot".into();

        let err = db
            .set_markets(
                venue.clone(),
                vec![MarketSelectionDb {
                    venue: other,
                    instrument: "BTCUSDT".into(),
                    market_type: MarketType::Spot,
                }],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("doesn't match"));
    }

    #[tokio::test]
    async fn test_duckdb_actor() -> Result<()> {
        let db = DuckDb::new(":memory:").await?;

        let strategy = StrategyDb {
            strategy_name: "test_strategy".to_string(),
            wasm: vec![0x00, 0x61, 0x73, 0x6d],
            enabled: true,
            source: None,
            config_toml: String::new(),
        };

        db.add_strategy(strategy.clone()).await?;

        let strategies = db.list_strategies().await?;
        assert_eq!(strategies.len(), 1);

        let s = &strategies[0];
        assert_eq!(s.strategy_name, strategy.strategy_name);
        assert_eq!(s.wasm, strategy.wasm);
        assert!(s.enabled);

        db.set_enable(&strategy.strategy_name, false).await?;

        let strategies = db.list_strategies().await?;
        assert_eq!(strategies.len(), 1);
        assert!(!strategies[0].enabled);

        let account: Account = "hyperliquid|spot|account".parse().unwrap();
        let trade = TradeDb {
            received_at: Utc::now(),
            emitted_at: Utc::now(),
            order_id: 123,
            trade_id: 123,
            account: account.to_string(),
            base: "BTC".into(),
            quote: "USD".into(),
            side: Side::Bid.to_string(),
            market_type: "spot".into(),
            price: dec!(45000),
            size: dec!(0.1),
            fee: dec!(0.0005),
            fee_symbol: "BTC".into(),
        };

        db.record_trades(vec![trade]).await.unwrap();

        let trades = db.list_trades(account.clone()).await.unwrap();
        assert_eq!(trades.len(), 1);

        let exposure = db.load_exposures(account).await.unwrap();
        println!("{exposure:?}");

        db.stop();

        Ok(())
    }

    #[tokio::test]
    async fn test_exposure_multiple_trades() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let account: Account = "hyperliquid|spot|account".parse().unwrap();

        // Trade 1: Buy 0.1 BTC @ 45,000
        let t0 = Utc::now();

        // Trade 1: Buy 0.1 BTC @ 45,000
        let trade1 = TradeDb {
            received_at: t0,
            emitted_at: t0,
            order_id: 1,
            trade_id: 1,
            account: account.to_string(),
            base: "BTC".into(),
            quote: "USD".into(),
            side: Side::Bid.to_string(),
            market_type: "spot".into(),
            price: dec!(45000),
            size: dec!(0.1),
            fee: dec!(0.0005),
            fee_symbol: "BTC".into(),
        };

        // Trade 2: Buy 0.2 BTC @ 40,000
        let trade2 = TradeDb {
            received_at: t0 + chrono::Duration::hours(1),
            emitted_at: t0 + chrono::Duration::hours(1),
            order_id: 2,
            trade_id: 2,
            account: account.to_string(),
            base: "BTC".into(),
            quote: "USD".into(),
            side: Side::Bid.to_string(),
            market_type: "spot".into(),
            price: dec!(40000),
            size: dec!(0.2),
            fee: dec!(0.0010),
            fee_symbol: "BTC".into(),
        };

        // Trade 3: Sell 0.15 BTC @ 50,000
        let trade3 = TradeDb {
            received_at: t0 + chrono::Duration::hours(2),
            emitted_at: t0 + chrono::Duration::hours(2),
            order_id: 3,
            trade_id: 3,
            account: account.to_string(),
            base: "BTC".into(),
            quote: "USD".into(),
            side: Side::Ask.to_string(),
            market_type: "spot".into(),
            price: dec!(50000),
            size: dec!(0.15),
            fee: dec!(7.5), // fee in USD for example
            fee_symbol: "USD".into(),
        };

        let latest_time = trade3.received_at;
        db.record_trades(vec![trade1, trade2, trade3])
            .await
            .unwrap();

        let trades = db.list_trades(account.clone()).await.unwrap();
        assert_eq!(trades.len(), 3);

        let exposures = db.load_exposures(account.clone()).await.unwrap();
        println!("{exposures:?}");

        // ---- Expected exposure math ----
        // base_exposure = +0.1 + 0.2 - 0.15 = +0.15 BTC
        // quote_exposure = -(0.1*45000) -(0.2*40000) + (0.15*50000)
        //                 = -4500 -8000 +7500
        //                 = -5000 USD

        let exposure = exposures.first().unwrap();
        assert_eq!(exposure.base, "BTC");
        assert_eq!(exposure.quote, "USD");
        assert_eq!(exposure.base_exposure, dec!(0.15));
        assert_eq!(exposure.quote_exposure, dec!(-5000));

        let date: DateTime<Utc> = exposure.latest_emitted_at.into();
        assert_eq!(date.timestamp_micros(), latest_time.timestamp_micros());
    }
}
