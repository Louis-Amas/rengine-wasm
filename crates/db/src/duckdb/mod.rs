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
use std::{
    sync::Mutex,
    thread::{self, JoinHandle},
};
use tokio::sync::{mpsc, oneshot};
use tracing::debug;

const DUCKDB_MAILBOX_CAPACITY: usize = 4096;

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

enum DuckDbCmd {
    Run(Job),
    Shutdown(oneshot::Sender<()>),
}

fn spawn_duckdb_actor(
    mut rx: mpsc::Receiver<DuckDbCmd>,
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


    conn.execute(
        r#"
        CREATE TABLE IF NOT EXISTS evm_reader (
            venue       TEXT PRIMARY KEY,
            config_json TEXT NOT NULL
        );
        "#,
        [],
    )?;

    let handle = thread::Builder::new()
        .name("rengine-duckdb".into())
        .spawn(move || {
            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    DuckDbCmd::Run(job) => job(&mut conn),
                    DuckDbCmd::Shutdown(ack) => {
                        drop(conn);
                        let _ = ack.send(());
                        return;
                    }
                }
            }
            debug!("duckdb actor exited: mailbox closed");
        })?;

    Ok(handle)
}

pub struct DuckDb {
    tx: Mutex<Option<mpsc::Sender<DuckDbCmd>>>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl DuckDb {
    pub async fn new(db_path: &str) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<DuckDbCmd>(DUCKDB_MAILBOX_CAPACITY);
        let handle = spawn_duckdb_actor(rx, db_path)?;

        Ok(Self {
            tx: Mutex::new(Some(tx)),
            handle: Mutex::new(Some(handle)),
        })
    }

    pub async fn stop_async(&self) {
        let tx = self.tx.lock().ok().and_then(|mut g| g.take());
        if let Some(tx) = tx {
            let (ack_tx, ack_rx) = oneshot::channel();
            if tx.send(DuckDbCmd::Shutdown(ack_tx)).await.is_ok() {
                let _ = ack_rx.await;
            }
        }
        let handle = self.handle.lock().ok().and_then(|mut g| g.take());
        if let Some(handle) = handle {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }

    pub fn stop(&self) {
        let tx = self.tx.lock().ok().and_then(|mut g| g.take());
        if let Some(tx) = tx {
            let (ack_tx, _ack_rx) = oneshot::channel();
            let _ = tx.try_send(DuckDbCmd::Shutdown(ack_tx));
        }
        if let Ok(mut handle) = self.handle.lock() {
            if let Some(handle) = handle.take() {
                let _ = handle.join();
            }
        }
    }

    async fn call<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let (resp_tx, resp_rx) = oneshot::channel();
        let tx = self
            .tx
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| anyhow!("duckdb actor stopped"))?;
        tx.send(DuckDbCmd::Run(Box::new(move |conn| {
            let _ = resp_tx.send(f(conn));
        })))
        .await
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
