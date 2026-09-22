use anyhow::Result;
use rengine_types::{
    db::{
        EvmLogsDb, EvmReaderDb, Exposure, InitialCexBalance, MarketMetadataDb, MarketSelectionDb,
        MultiCallDb, Record, StrategyDb, TradeDb, TransformerDb,
    },
    relay::RelayEvent,
    Account, Decimal, Instrument, MultiCallId, Symbol, Venue,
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

/// Recovery store for Relay tracking (`DuckDB`). Every [`RelayEvent`] variant
/// maps to one table with the upsert key documented on its payload type
/// (execution: chain+tx; movement: chain+tx+position; checkpoint:
/// holding+block; order: request id; internal event: `balance_events.id`;
/// claim: claim id; coverage: scope+kind; reconciliation/baseline: holding;
/// cursor: name). Replaying the same event leaves the recovery projection unchanged.
/// Each accepted emission is also appended to analytic history; live RelayState
/// owns source deduplication before handing events to this repository.
#[async_trait::async_trait]
#[mockall::automock]
pub trait RelayRepository: Send + Sync {
    async fn upsert_relay_events(&self, events: Vec<RelayEvent>) -> Result<()>;
    /// Commit recovery projections and their original analytic history together.
    async fn commit_relay_batches(
        &self,
        batches: Vec<rengine_types::db::RelayWriteBatch>,
    ) -> Result<()>;
    /// Every persisted event, ordered so `RelayState::restore_event` can
    /// rebuild the working state (assets, wallets, checkpoints, executions,
    /// movements, orders, internal ledger, claims, coverage,
    /// reconciliations, cursors).
    async fn load_relay_snapshot(&self) -> Result<rengine_types::relay::RecoverySnapshot>;
    async fn load_relay_events(&self) -> Result<Vec<RelayEvent>>;
}
