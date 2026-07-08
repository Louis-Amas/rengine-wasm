use anyhow::Result;
use rengine_types::{
    db::{
        BridgeEventDb, EvmLogsDb, EvmReaderDb, Exposure, InitialCexBalance, MarketMetadataDb,
        MarketSelectionDb, MultiCallDb, Record, StrategyDb, TradeDb, TransformerDb,
    },
    Account, BridgeProtocol, Decimal, Instrument, MultiCallId, Symbol, Venue,
};

#[async_trait::async_trait]
#[mockall::automock]
pub trait StrategyRepository: Send + Sync {
    async fn add_strategy(&self, strategy: StrategyDb) -> Result<()>;
    async fn set_enable(&self, name: &str, enabled: bool) -> Result<()>;
    /// Partial update — only `config_toml` is rewritten so operator-tuned
    /// state (enabled / wasm / source) stays untouched during a hot reload.
    async fn set_strategy_config(&self, name: &str, config_toml: &str) -> Result<()>;
    async fn list_strategies(&self) -> Result<Vec<StrategyDb>>;
}

#[async_trait::async_trait]
#[mockall::automock]
pub trait TransformerRepository: Send + Sync {
    async fn add_transformer(&self, transformer: TransformerDb) -> Result<()>;
    async fn set_transformer_enable(&self, name: &str, enabled: bool) -> Result<()>;
    /// Partial update — only `config_toml` is rewritten so operator-tuned
    /// state (enabled / wasm / source) stays untouched during a hot reload.
    async fn set_transformer_config(&self, name: &str, config_toml: &str) -> Result<()>;
    async fn list_transformers(&self) -> Result<Vec<TransformerDb>>;
}

#[async_trait::async_trait]
#[mockall::automock]
pub trait MultiCallRepository: Send + Sync {
    async fn add_multicall_reader(&self, multicall: MultiCallDb) -> Result<()>;
    async fn remove_multicall_reader(&self, venue: Venue, name: MultiCallId) -> Result<()>;
    async fn list_multicall(&self, venue: Venue) -> Result<Vec<MultiCallDb>>;
    /// Partial update — only `config_toml` is rewritten so the persisted
    /// wasm/source stay untouched during a hot reload.
    async fn set_multicall_config(
        &self,
        venue: Venue,
        name: MultiCallId,
        config_toml: &str,
    ) -> Result<()>;
}

#[async_trait::async_trait]
#[mockall::automock]
pub trait TradesRepository: Send + Sync {
    async fn record_trades(&self, trades: Vec<TradeDb>) -> Result<()>;
    async fn list_trades(&self, account: Account) -> Result<Vec<TradeDb>>;
    async fn load_exposures(&self, account: Account) -> Result<Vec<Exposure>>;

    /// Upsert a manual (non-trade) deposit that should not count as exposure.
    async fn upsert_initial_cex_balance(
        &self,
        account: Account,
        symbol: Symbol,
        amount: Decimal,
    ) -> Result<()>;
    /// Load all initial CEX balances for the given account.
    async fn load_initial_cex_balances(&self, account: Account) -> Result<Vec<InitialCexBalance>>;
    /// Remove an initial CEX balance entry. Returns true if a row was deleted.
    async fn delete_initial_cex_balance(&self, account: Account, symbol: Symbol) -> Result<bool>;
}

#[async_trait::async_trait]
#[mockall::automock]
pub trait AnalyticRepository: Send + Sync {
    async fn batch_insert(&self, records: Vec<Record>) -> Result<()>;
}

#[async_trait::async_trait]
#[mockall::automock]
pub trait EvmLogsRepository: Send + Sync {
    async fn add_evm_logs(&self, evm_logs: EvmLogsDb) -> Result<()>;
    async fn remove_evm_logs(&self, venue: Venue, name: String) -> Result<()>;
    async fn list_evm_logs(&self, venue: Venue) -> Result<Vec<EvmLogsDb>>;
}

/// Persistence for dynamically-added EVM reader chains. Rows here overlay the
/// TOML `[evm_readers.*]` defaults at boot (DB wins on a venue collision) so
/// chains added from the UI survive a restart. Executors are *not* persisted:
/// every EVM chain auto-gets an executor from the single shared signer in
/// config, so adding a reader is enough to get execution on that chain.
#[async_trait::async_trait]
#[mockall::automock]
pub trait EvmReaderRepository: Send + Sync {
    /// Insert or replace the reader config for a venue (keyed by venue).
    async fn upsert_evm_reader(&self, reader: EvmReaderDb) -> Result<()>;
    async fn remove_evm_reader(&self, venue: Venue) -> Result<()>;
    async fn list_evm_readers(&self) -> Result<Vec<EvmReaderDb>>;
}

/// Durable log of cross-chain bridge operations. Bridges are persisted as
/// *events* (a `deposit` row when the source tx mines, a `receive`/`failed`
/// row when the destination leg settles); "pending" is derived — deposits
/// without a matching settlement row — so in-flight bridges survive engine
/// restarts and are rebuilt into `State::pending_operations` + completed by
/// the restore tasks at boot.
#[async_trait::async_trait]
#[mockall::automock]
pub trait BridgeRepository: Send + Sync {
    async fn insert_bridge_event(&self, event: BridgeEventDb) -> Result<()>;
    /// Backfill the durable cross-chain correlation id (CCTP nonce /
    /// `LayerZero` guid) on a deposit row once the attestation/scan surfaces it.
    async fn set_bridge_transfer_id(
        &self,
        protocol: BridgeProtocol,
        tx_hash: String,
        transfer_id: String,
    ) -> Result<()>;
    /// Deposit rows from the last 48h with no matching `receive`/`failed`
    /// row — the in-flight set to restore on boot.
    async fn pending_bridge_deposits(&self) -> Result<Vec<BridgeEventDb>>;
}

#[async_trait::async_trait]
#[mockall::automock]
pub trait MarketMetadataRepository: Send + Sync {
    /// Upsert a batch of rows. Rows targeting different venues can be mixed.
    /// `updated_at` on the incoming rows is authoritative.
    async fn upsert_market_metadata(&self, rows: Vec<MarketMetadataDb>) -> Result<()>;

    /// Every row for `venue`. Intended for bulk-inspection tools (MCP,
    /// dashboards).
    async fn list_market_metadata(&self, venue: Venue) -> Result<Vec<MarketMetadataDb>>;

    /// Single-row lookup; returns `None` if no row exists yet.
    async fn get_market_metadata(
        &self,
        venue: Venue,
        instrument: Instrument,
    ) -> Result<Option<MarketMetadataDb>>;

    /// Clear rows for instruments no longer in the enabled-market set. The
    /// engine calls this after a selection change so the table doesn't
    /// accumulate stale entries.
    async fn purge_market_metadata(&self, venue: Venue, keep: Vec<Instrument>) -> Result<()>;
}

#[async_trait::async_trait]
#[mockall::automock]
pub trait MarketSelectionRepository: Send + Sync {
    /// Replace the entire enabled-market set for `venue`. An empty `markets`
    /// clears the venue (engine falls back to whatever the reader does
    /// when no selection is configured).
    async fn set_markets(&self, venue: Venue, markets: Vec<MarketSelectionDb>) -> Result<()>;
    async fn list_markets(&self, venue: Venue) -> Result<Vec<MarketSelectionDb>>;
    async fn list_all_markets(&self) -> Result<Vec<MarketSelectionDb>>;
}
