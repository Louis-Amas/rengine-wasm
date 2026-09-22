mod evm_logs;
mod evm_readers;
mod market_metadata;
mod market_selection;
mod multicalls;
mod relay;
mod relay_compaction;
mod strategies;
mod trades;
mod transformers;
mod utils;

use anyhow::{anyhow, Result};
use duckdb::Connection;
use rengine_interfaces::db::{
    EvmLogsRepository, EvmReaderRepository, MarketMetadataRepository, MarketSelectionRepository,
    MultiCallRepository, RelayRepository, StrategyRepository, TradesRepository,
    TransformerRepository,
};
use rengine_types::{
    db::{
        EvmLogsDb, EvmReaderDb, Exposure, InitialCexBalance, MarketMetadataDb, MarketSelectionDb,
        MultiCallDb, StrategyDb, TradeDb, TransformerDb,
    },
    relay::RelayEvent,
    Account, Instrument, MultiCallId, Symbol, Venue,
};
use rust_decimal::Decimal;
use tokio::{
    sync::{
        mpsc::{self, unbounded_channel},
        oneshot,
    },
    task::JoinHandle,
};
use tracing::error;

/// A unit of work for the `DuckDB` actor: a closure that runs on the single
/// connection-owning thread. Repository methods build one of these, hand it
/// to the actor, and await the result over a `oneshot`. This replaces the
/// former hand-written message enum + dispatch match — adding an operation is
/// now just one repository method, no enum variant or dispatch arm.
type Job = Box<dyn FnOnce(&mut Connection) + Send>;

async fn run_duckdb_actor(
    mut rx: mpsc::UnboundedReceiver<Job>,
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
            config_toml TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (venue, name)
        );
        "#,
        [],
    )?;
    // Nullable + permissive default: DuckDB refuses `NOT NULL` on ALTER ADD
    // COLUMN when the table already has rows. The reader treats the column
    // as `Option<String>` (with `unwrap_or_default`) so a NULL is harmless.
    let _ = conn.execute("ALTER TABLE multicall ADD COLUMN config_toml TEXT;", []);
    let _ = conn.execute(
        "UPDATE multicall SET config_toml = '' WHERE config_toml IS NULL;",
        [],
    );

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

    // Dynamically-added EVM reader chains (UI-driven). The whole
    // `EvmReaderConfig` is stored as JSON so the schema is forward-compatible
    // with new reader knobs. Overlays TOML defaults at boot. Executors are
    // NOT persisted: every EVM chain auto-gets an executor built from the
    // single shared signer in config, so there is nothing chain-specific to
    // store.
    conn.execute(
        r#"
        CREATE TABLE IF NOT EXISTS evm_reader (
            venue       TEXT PRIMARY KEY,
            config_json TEXT NOT NULL
        );
        "#,
        [],
    )?;

    // Relay tracking recovery store: one table per `RelayEvent` variant,
    // amounts as exact decimal text. See `relay.rs`.
    relay::create_tables(&conn)?;
    conn.execute_batch(relay_compaction::CREATE_SQL)?;
    conn.execute_batch(crate::outbox::CREATE_SQL)?;

    let handle = tokio::spawn(async move {
        while let Some(job) = rx.recv().await {
            job(&mut conn);
        }
        error!("duckdb actor exited: job channel closed (all senders dropped)");
    });

    Ok(handle)
}

pub struct DuckDb {
    outbox_limit: u64,
    tx: mpsc::UnboundedSender<Job>,
    handle: JoinHandle<()>,
}

impl DuckDb {
    pub async fn new(db_path: &str) -> Result<Self> {
        Self::with_outbox_limit(db_path, 1024 * 1024 * 1024).await
    }

    pub(crate) async fn with_outbox_limit(db_path: &str, outbox_limit: u64) -> Result<Self> {
        anyhow::ensure!(
            outbox_limit > 0,
            "analyticsMaxPendingBytes must be positive"
        );
        let (tx, rx) = unbounded_channel::<Job>();
        let handle = run_duckdb_actor(rx, db_path).await?;

        Ok(Self {
            tx,
            handle,
            outbox_limit,
        })
    }

    pub async fn analytics_status(&self) -> Result<crate::AnalyticsStatus> {
        self.call(|conn| crate::outbox::status(conn)).await
    }

    pub(crate) fn outbox_limit(&self) -> u64 {
        self.outbox_limit
    }

    pub(crate) async fn append_analytics(
        &self,
        pending: Vec<crate::outbox::Pending>,
    ) -> Result<()> {
        let limit = self.outbox_limit;
        self.call(move |conn| {
            let tx = conn.transaction()?;
            crate::outbox::append(&tx, &pending, limit)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn claim_analytics(&self) -> Result<Option<crate::outbox::Delivery>> {
        self.call(crate::outbox::claim).await
    }

    pub(crate) async fn acknowledge_analytics(&self, id: String) -> Result<()> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let through: Option<i64> = tx.query_row("SELECT max(source_through) FROM analytics_delivery WHERE id = ?", [&id], |r| r.get(0))?;
            tx.execute("DELETE FROM analytics_delivery WHERE id = ?", [&id])?;
            let remaining: i64 = tx.query_row("SELECT count(*) FROM analytics_delivery", [], |r| r.get(0))?;
            if remaining == 0 {
                if let Some(through) = through {
                    tx.execute("UPDATE analytics_export_progress SET through_sequence = greatest(through_sequence, ?)", [through])?;
                }
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn relay_compaction_candidates(
        &self,
        before: rengine_types::Timestamp,
    ) -> Result<rengine_types::relay::CompactionCandidates> {
        self.call(move |conn| relay_compaction::candidates(conn, before))
            .await
    }

    pub async fn compact_relay(&self, plan: rengine_types::relay::CompactionPlan) -> Result<bool> {
        self.call(move |conn| relay_compaction::compact(conn, plan))
            .await
    }

    /// Wait until work already submitted to the connection has completed.
    pub(crate) async fn barrier(&self) -> Result<()> {
        self.call(|_| Ok(())).await
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.barrier().await?;
        self.stop();
        while !self.handle.is_finished() {
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    pub fn stop(&self) {
        self.handle.abort();
    }

    /// Run `f` against the actor-owned `Connection` and await its result. The
    /// closure executes on the single DB thread, so every operation is
    /// serialized and the (non-`Send`-friendly) `Connection` never leaves its
    /// thread. This is the one chokepoint every repository method goes
    /// through.
    async fn call<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(Box::new(move |conn| {
                let _ = resp_tx.send(f(conn));
            }))
            .map_err(|_| anyhow!("duckdb actor channel closed"))?;
        resp_rx
            .await
            .map_err(|_| anyhow!("duckdb actor dropped the response"))?
    }
}

#[async_trait::async_trait]
impl TradesRepository for DuckDb {
    async fn record_trades(&self, rows: Vec<TradeDb>) -> Result<()> {
        self.call(move |conn| trades::add_trades(conn, rows)).await
    }

    async fn list_trades(&self, account: Account) -> Result<Vec<TradeDb>> {
        self.call(move |conn| trades::list_trades(conn, account))
            .await
    }

    async fn load_exposures(&self, account: Account) -> Result<Vec<Exposure>> {
        self.call(move |conn| trades::load_exposures(conn, account))
            .await
    }

    async fn upsert_initial_cex_balance(
        &self,
        account: Account,
        symbol: Symbol,
        amount: Decimal,
    ) -> Result<()> {
        self.call(move |conn| trades::upsert_initial_cex_balance(conn, account, symbol, amount))
            .await
    }

    async fn load_initial_cex_balances(&self, account: Account) -> Result<Vec<InitialCexBalance>> {
        self.call(move |conn| trades::load_initial_cex_balances(conn, account))
            .await
    }

    async fn delete_initial_cex_balance(&self, account: Account, symbol: Symbol) -> Result<bool> {
        self.call(move |conn| trades::delete_initial_cex_balance(conn, account, symbol))
            .await
    }
}

#[async_trait::async_trait]
impl StrategyRepository for DuckDb {
    async fn add_strategy(&self, strategy: StrategyDb) -> Result<()> {
        self.call(move |conn| strategies::add(conn, strategy)).await
    }

    async fn set_enable(&self, name: &str, enabled: bool) -> Result<()> {
        let name = name.to_string();
        self.call(move |conn| strategies::toggle(conn, name, enabled))
            .await
    }

    async fn set_strategy_config(&self, name: &str, config_toml: &str) -> Result<()> {
        let (name, config_toml) = (name.to_string(), config_toml.to_string());
        self.call(move |conn| strategies::update_config(conn, name, config_toml))
            .await
    }

    async fn list_strategies(&self) -> Result<Vec<StrategyDb>> {
        self.call(|conn| strategies::list(conn)).await
    }
}

#[async_trait::async_trait]
impl TransformerRepository for DuckDb {
    async fn add_transformer(&self, transformer: TransformerDb) -> Result<()> {
        self.call(move |conn| transformers::add(conn, transformer))
            .await
    }

    async fn set_transformer_enable(&self, name: &str, enabled: bool) -> Result<()> {
        let name = name.to_string();
        self.call(move |conn| transformers::toggle(conn, name, enabled))
            .await
    }

    async fn set_transformer_config(&self, name: &str, config_toml: &str) -> Result<()> {
        let (name, config_toml) = (name.to_string(), config_toml.to_string());
        self.call(move |conn| transformers::update_config(conn, name, config_toml))
            .await
    }

    async fn list_transformers(&self) -> Result<Vec<TransformerDb>> {
        self.call(|conn| transformers::list(conn)).await
    }
}

#[async_trait::async_trait]
impl MultiCallRepository for DuckDb {
    async fn add_multicall_reader(&self, multicall: MultiCallDb) -> Result<()> {
        self.call(move |conn| multicalls::add(conn, multicall))
            .await
    }
    async fn remove_multicall_reader(&self, venue: Venue, name: MultiCallId) -> Result<()> {
        self.call(move |conn| multicalls::remove(conn, venue, name))
            .await
    }

    async fn list_multicall(&self, venue: Venue) -> Result<Vec<MultiCallDb>> {
        self.call(move |conn| multicalls::list(conn, venue)).await
    }

    async fn set_multicall_config(
        &self,
        venue: Venue,
        name: MultiCallId,
        config_toml: &str,
    ) -> Result<()> {
        let config_toml = config_toml.to_string();
        self.call(move |conn| multicalls::update_config(conn, venue, name, config_toml))
            .await
    }
}

#[async_trait::async_trait]
impl MarketSelectionRepository for DuckDb {
    async fn set_markets(&self, venue: Venue, markets: Vec<MarketSelectionDb>) -> Result<()> {
        self.call(move |conn| market_selection::set_markets(conn, venue, markets))
            .await
    }

    async fn list_markets(&self, venue: Venue) -> Result<Vec<MarketSelectionDb>> {
        self.call(move |conn| market_selection::list_markets(conn, venue))
            .await
    }

    async fn list_all_markets(&self) -> Result<Vec<MarketSelectionDb>> {
        self.call(|conn| market_selection::list_all_markets(conn))
            .await
    }
}

#[async_trait::async_trait]
impl MarketMetadataRepository for DuckDb {
    async fn upsert_market_metadata(&self, rows: Vec<MarketMetadataDb>) -> Result<()> {
        self.call(move |conn| market_metadata::upsert(conn, rows))
            .await
    }

    async fn list_market_metadata(&self, venue: Venue) -> Result<Vec<MarketMetadataDb>> {
        self.call(move |conn| market_metadata::list(conn, venue))
            .await
    }

    async fn get_market_metadata(
        &self,
        venue: Venue,
        instrument: Instrument,
    ) -> Result<Option<MarketMetadataDb>> {
        self.call(move |conn| market_metadata::get(conn, venue, instrument))
            .await
    }

    async fn purge_market_metadata(&self, venue: Venue, keep: Vec<Instrument>) -> Result<()> {
        self.call(move |conn| market_metadata::purge(conn, venue, keep))
            .await
    }
}

#[async_trait::async_trait]
impl EvmLogsRepository for DuckDb {
    async fn add_evm_logs(&self, evm_logs: EvmLogsDb) -> Result<()> {
        self.call(move |conn| evm_logs::add(conn, evm_logs)).await
    }

    async fn remove_evm_logs(&self, venue: Venue, name: String) -> Result<()> {
        self.call(move |conn| evm_logs::remove(conn, venue, name))
            .await
    }

    async fn list_evm_logs(&self, venue: Venue) -> Result<Vec<EvmLogsDb>> {
        self.call(move |conn| evm_logs::list(conn, venue)).await
    }
}

#[async_trait::async_trait]
impl EvmReaderRepository for DuckDb {
    async fn upsert_evm_reader(&self, reader: EvmReaderDb) -> Result<()> {
        self.call(move |conn| evm_readers::upsert(conn, reader))
            .await
    }

    async fn remove_evm_reader(&self, venue: Venue) -> Result<()> {
        self.call(move |conn| evm_readers::remove(conn, venue))
            .await
    }

    async fn list_evm_readers(&self) -> Result<Vec<EvmReaderDb>> {
        self.call(|conn| evm_readers::list(conn)).await
    }
}

#[async_trait::async_trait]
impl RelayRepository for DuckDb {
    async fn upsert_relay_events(&self, events: Vec<RelayEvent>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let limit = self.outbox_limit;
        self.call(move |conn| relay::upsert(conn, events, limit))
            .await
    }

    async fn commit_relay_batches(
        &self,
        batches: Vec<rengine_types::db::RelayWriteBatch>,
    ) -> Result<()> {
        let limit = self.outbox_limit;
        self.call(move |conn| relay::commit_batches(conn, batches, limit))
            .await
    }

    async fn load_relay_snapshot(&self) -> Result<rengine_types::relay::RecoverySnapshot> {
        self.call(|conn| relay_compaction::load(conn)).await
    }

    async fn load_relay_events(&self) -> Result<Vec<RelayEvent>> {
        self.call(|conn| relay::load(conn)).await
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

    /// A batch with duplicate `(venue, instrument)` keys must not abort the
    /// upsert (`DuckDB` rejects delete-then-reinsert of the same key inside one
    /// transaction). The reader can hand us repeats — e.g. polymarket Gamma
    /// pagination over a drifting `volume24hr` order. We keep the last row.
    #[tokio::test]
    async fn market_metadata_upsert_dedups_duplicate_keys_in_batch() {
        use rengine_interfaces::db::MarketMetadataRepository;
        use rengine_types::db::MarketMetadataDb;

        let db = DuckDb::new(":memory:").await.unwrap();
        let venue: Venue = "polymarket".into();
        let now = Utc::now();
        let mk = |vol: rust_decimal::Decimal| MarketMetadataDb {
            venue: venue.clone(),
            instrument: "will-australia-win-yes".into(),
            market_type: MarketType::Prediction,
            base_volume_24h: None,
            quote_volume_24h: Some(vol),
            open_interest: None,
            expiry: None,
            resolution_source: None,
            extra_json: String::new(),
            updated_at: now,
        };

        // Same key twice in one batch — would otherwise raise
        // "Duplicate key violates primary key constraint".
        db.upsert_market_metadata(vec![mk(dec!(1)), mk(dec!(2))])
            .await
            .expect("duplicate-key batch must not abort the upsert");

        let listed = db.list_market_metadata(venue.clone()).await.unwrap();
        assert_eq!(listed.len(), 1, "duplicate keys collapse to one row");
        assert_eq!(
            listed[0].quote_volume_24h,
            Some(dec!(2)),
            "last occurrence wins"
        );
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
