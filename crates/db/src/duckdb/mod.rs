mod evm_logs;
mod evm_readers;
mod market_metadata;
mod market_selection;
mod multicalls;
mod strategies;
mod trades;
mod transformers;
mod utils;

use anyhow::{anyhow, Result};
use duckdb::Connection;
use rengine_interfaces::db::{
    EvmLogsRepository, EvmReaderRepository, MarketMetadataRepository, MarketSelectionRepository,
    MultiCallRepository, StrategyRepository, TradesRepository, TransformerRepository,
};
use rengine_types::{
    db::{
        EvmLogsDb, EvmReaderDb, Exposure, InitialCexBalance, MarketMetadataDb, MarketSelectionDb,
        MultiCallDb, StrategyDb, TradeDb, TransformerDb,
    },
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

    trades::initialize(&mut conn)?;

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

    let handle = tokio::spawn(async move {
        while let Some(job) = rx.recv().await {
            job(&mut conn);
        }
        error!("duckdb actor exited: job channel closed (all senders dropped)");
    });

    Ok(handle)
}

pub struct DuckDb {
    tx: mpsc::UnboundedSender<Job>,
    handle: JoinHandle<()>,
}

impl DuckDb {
    pub async fn new(db_path: &str) -> Result<Self> {
        let (tx, rx) = unbounded_channel::<Job>();
        let handle = run_duckdb_actor(rx, db_path).await?;

        Ok(Self { tx, handle })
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
        self.call(move |conn| multicalls::add(conn, multicall)).await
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
        self.call(move |conn| evm_readers::upsert(conn, reader)).await
    }

    async fn remove_evm_reader(&self, venue: Venue) -> Result<()> {
        self.call(move |conn| evm_readers::remove(conn, venue)).await
    }

    async fn list_evm_readers(&self) -> Result<Vec<EvmReaderDb>> {
        self.call(|conn| evm_readers::list(conn)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use rengine_interfaces::db::{MarketSelectionRepository, StrategyRepository};
    use rengine_types::{db::StrategyDb, MarketType, Side};
    use rust_decimal_macros::dec;

    fn trade_fixture(account: &str, trade_id: i64) -> TradeDb {
        TradeDb {
            received_at: "2026-01-02T03:04:05.123456Z".parse().unwrap(),
            emitted_at: "2026-01-02T03:04:04.654321Z".parse().unwrap(),
            order_id: 9007199254740993,
            trade_id,
            account: account.into(),
            base: "BTC".into(),
            quote: "USD".into(),
            side: "bid".into(),
            market_type: "spot".into(),
            price: dec!(123.45),
            size: dec!(0.2),
            fee: dec!(0.000000000000000123),
            fee_symbol: "BTC".into(),
        }
    }

    #[tokio::test]
    async fn trades_scope_native_id_and_exposures_to_account() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let buyer = TradeDb {
            fee: Decimal::ZERO,
            ..trade_fixture("hyperliquid|spot|buyer", 0)
        };
        let seller = TradeDb {
            account: "hyperliquid|spot|seller".into(),
            side: "ask".into(),
            ..buyer.clone()
        };

        db.record_trades(vec![buyer.clone(), seller.clone()])
            .await
            .unwrap();
        for (trade, base, quote) in [
            (buyer, dec!(0.2), dec!(-24.69)),
            (seller, dec!(-0.2), dec!(24.69)),
        ] {
            let account: Account = trade.account.parse().unwrap();
            assert_eq!(db.list_trades(account.clone()).await.unwrap(), vec![trade]);
            let exposures = db.load_exposures(account.clone()).await.unwrap();
            assert_eq!(exposures.len(), 1);
            assert_eq!(exposures[0].account, account);
            assert_eq!(exposures[0].base_exposure, base);
            assert_eq!(exposures[0].quote_exposure, quote);
        }
    }

    #[tokio::test]
    async fn trades_reject_same_account_duplicates_and_roll_back_batch() {
        let db = DuckDb::new(":memory:").await.unwrap();
        let original = trade_fixture("hyperliquid|spot|buyer", 0);
        db.record_trades(vec![original.clone()]).await.unwrap();
        // Neither identical redelivery nor a conflicting payload is ignored.
        for duplicate in [
            original.clone(),
            TradeDb {
                price: dec!(999),
                ..original.clone()
            },
        ] {
            let new_trade = TradeDb {
                trade_id: 1,
                ..original.clone()
            };
            assert!(db.record_trades(vec![new_trade, duplicate]).await.is_err());
            assert_eq!(
                db.list_trades(original.account.parse().unwrap())
                    .await
                    .unwrap(),
                vec![original.clone()]
            );
        }
    }

    const LEGACY_TRADES_SQL: &str = r#"
        CREATE TABLE trade (
            received_at TIMESTAMP NOT NULL,
            emitted_at TIMESTAMP NOT NULL,
            order_id BIGINT NOT NULL,
            trade_id BIGINT NOT NULL UNIQUE,
            account TEXT NOT NULL,
            base TEXT NOT NULL,
            quote TEXT NOT NULL,
            side TEXT NOT NULL,
            market_type TEXT NOT NULL,
            price DECIMAL(28,18) NOT NULL,
            size DECIMAL(28,18) NOT NULL,
            fee DECIMAL(28,18) NOT NULL,
            fee_symbol TEXT NOT NULL
        );
        INSERT INTO trade VALUES
            ('2026-01-02 03:04:05.123456', '2026-01-02 03:04:04.654321',
             9007199254740993, 0, 'hyperliquid|spot|buyer', 'BTC', 'USD', 'bid',
             'spot', 123.45, 0.2, 0.000000000000000123, 'BTC'),
            ('2026-01-03 03:04:05.123457', '2026-01-03 03:04:04.000001',
             -7, 9223372036854775807, 'hyperliquid|perp|seller', 'ETH', 'EUR', 'ask',
             'perp', 9876543210.123456789012345678, 0.987654321098765432,
             -0.000000000000000001, 'EUR');
    "#;

    fn trade_test_path(name: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "rengine-db-{name}-{}-{nonce}.duckdb",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn trades_migrate_legacy_file_preserving_every_column_and_reopen() {
        let path = trade_test_path("migration");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(LEGACY_TRADES_SQL).unwrap();
        }
        let first = trade_fixture("hyperliquid|spot|buyer", 0);
        let second = TradeDb {
            received_at: "2026-01-03T03:04:05.123457Z".parse().unwrap(),
            emitted_at: "2026-01-03T03:04:04.000001Z".parse().unwrap(),
            order_id: -7,
            trade_id: i64::MAX,
            account: "hyperliquid|perp|seller".into(),
            base: "ETH".into(),
            quote: "EUR".into(),
            side: "ask".into(),
            market_type: "perp".into(),
            price: dec!(9876543210.123456789012345678),
            size: dec!(0.987654321098765432),
            fee: dec!(-0.000000000000000001),
            fee_symbol: "EUR".into(),
        };
        let counterparty = TradeDb {
            account: "hyperliquid|spot|counterparty".into(),
            side: "ask".into(),
            ..first.clone()
        };
        for reopen in 0..3 {
            let db = DuckDb::new(path.to_str().unwrap()).await.unwrap();
            for expected in [&first, &second] {
                assert_eq!(
                    db.list_trades(expected.account.parse().unwrap())
                        .await
                        .unwrap(),
                    vec![expected.clone()]
                );
            }
            if reopen == 0 {
                db.record_trades(vec![counterparty.clone()]).await.unwrap();
            }
            assert_eq!(
                db.list_trades(counterparty.account.parse().unwrap())
                    .await
                    .unwrap(),
                vec![counterparty.clone()]
            );
            assert!(db.record_trades(vec![first.clone()]).await.is_err());
            // Wait for the actor to release its connection before reopening.
            drop(db.tx);
            db.handle.await.unwrap();
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn trades_failed_migration_restores_legacy_table() {
        let path = trade_test_path("rollback");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(LEGACY_TRADES_SQL).unwrap();
            // An unknown column must fail the copy, not silently discard data.
            conn.execute_batch("ALTER TABLE trade ADD COLUMN extra TEXT DEFAULT 'keep me';")
                .unwrap();
        }
        assert!(DuckDb::new(path.to_str().unwrap()).await.is_err());
        {
            let conn = Connection::open(&path).unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM trade WHERE extra = 'keep me'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 2);
            let legacy: bool = conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM duckdb_constraints()
                 WHERE table_name = 'trade' AND constraint_type = 'UNIQUE'
                   AND constraint_column_names = ['trade_id'])",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(legacy);
            let leftovers: i64 = conn.query_row(
                "SELECT count(*) FROM duckdb_tables() WHERE table_name = 'trade_legacy_global_id'",
                [], |row| row.get(0),
            ).unwrap();
            assert_eq!(leftovers, 0);
        }
        std::fs::remove_file(path).unwrap();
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
