use alloy::primitives::Address;
use anyhow::Result;
use binance_perp::{
    public::http::HttpClient as BinancePerpHttpClient, BinancePerpConfig, BinancePerpPublicConfig,
};
use binance_spot::{
    public::http::HttpClient as BinanceSpotHttpClient, BinanceSpotConfig, BinanceSpotPublicConfig,
};
use futures::future::join_all;
use hyperliquid::hyperliquid::{HyperLiquidPrivateConfig, HyperLiquidPublicConfig, MarketConfig};
use polymarket::{PolymarketPrivateConfig, PolymarketPublicConfig};
use rengine_types::{
    db::MarketSelectionDb, Account, EvmAccount, Instrument, MappingInner, MarketType, Venue,
};
use rengine_utils::duration_serde;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::Duration,
};
use tracing::{info, warn};

pub mod relay;
pub use relay::{
    RelayChainConfig, RelayCompactionConfig, RelayConfig, RelayKafkaConfig, RelayMetadataConfig,
    RelayPostgresConfig, RelayTargetsConfig, TraceMode,
};

/// Reader config for an in-process `mock-exchange`.
///
/// The adapter builds a single `MockExchangeAdapter` that owns the WS pump
/// plus public/private/executor halves. Accounts that trade on this mock are
/// declared separately under `[exchanges.<venue>|<market_type>|<id>]` with
/// `type = "mock"`, matching the layout used by hyperliquid and binance.
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct MockExchangePublicConfig {
    /// Base URL of the mock-exchange HTTP API (e.g. `http://mock-exchange:9000`).
    pub http_url: String,
    /// URL of the mock-exchange WS stream (e.g. `ws://mock-exchange:9001`).
    pub ws_url: String,
    /// Instruments to subscribe to. Each entry is a rengine canonical key
    /// (`base/quote-market_type`, e.g. `BTC/USDC-spot`). Empty means "no
    /// subscriptions".
    #[serde(default)]
    pub markets: Vec<Instrument>,
    #[serde(default)]
    pub public_exchange_polling_config: rengine_types::PublicExchangePollingConfig,
}

/// Execution-side config for a mock-exchange account. No credentials are
/// needed — the mock accepts any `account_id` the engine sends. This struct
/// exists so the serde tag-based parser in [`ExchangeConfig`] recognises
/// `type = "mock"` accounts.
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct MockExchangePrivateConfig {}

#[derive(Clone, Deserialize, Debug, Serialize)]
pub struct ClickHouseConfig {
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub url: String,
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub db_name: String,
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub user: String,
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub password: String,
    #[serde(with = "duration_serde")]
    pub metrics_interval: Duration,
    /// How often the background worker exports pending DuckDB analytics.
    /// Rows are batched per table to limit MergeTree part creation. Defaults to 5s.
    #[serde(default = "default_offload_interval", with = "duration_serde")]
    pub offload_interval: Duration,
    #[serde(default)]
    pub save_public_trade: bool,
    #[serde(default)]
    pub save_l2_book: bool,
}

const fn default_offload_interval() -> Duration {
    Duration::from_secs(5)
}

#[derive(Deserialize, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbConfig {
    pub duck_db_path: String,
    pub clickhouse: Option<ClickHouseConfig>,
    /// Maximum serialized analytics awaiting export (default 1 GiB). Full queues
    /// backpressure producers; delivered records are removed, recovery state stays.
    #[serde(default = "default_analytics_max_pending_bytes")]
    pub analytics_max_pending_bytes: u64,
    /// Local capture options. None preserves the legacy ClickHouse flags.
    #[serde(default)]
    pub save_public_trade: Option<bool>,
    #[serde(default)]
    pub save_l2_book: Option<bool>,
}

const fn default_analytics_max_pending_bytes() -> u64 {
    1024 * 1024 * 1024
}

impl DbConfig {
    pub fn record_public_trades(&self) -> bool {
        self.save_public_trade.unwrap_or_else(|| {
            self.clickhouse
                .as_ref()
                .is_some_and(|c| c.save_public_trade)
        })
    }
    pub fn record_l2_books(&self) -> bool {
        self.save_l2_book
            .unwrap_or_else(|| self.clickhouse.as_ref().is_some_and(|c| c.save_l2_book))
    }
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            duck_db_path: ":memory:".to_string(),
            clickhouse: Default::default(),
            analytics_max_pending_bytes: default_analytics_max_pending_bytes(),
            save_public_trade: None,
            save_l2_book: None,
        }
    }
}

/// Execution-side config for an [`EvmAccount`].
///
/// The `kind` tag picks between submitting transactions directly with the
/// signer's EOA (`eoa`) or relaying them through a Gnosis Safe via
/// `execTransaction` (`safe`).
#[derive(Deserialize, Debug, Serialize, Clone)]
#[serde(tag = "kind")]
#[serde(rename_all = "snake_case")]
pub enum EvmExecutionConfig {
    Eoa {
        #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
        private_key: String,
    },
    Safe {
        #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
        private_key: String,
        safe_address: Address,
    },
}

/// The single shared EVM signer (`[evm_executor]`). Its `private_key` is the
/// one and only signing key the engine uses to auto-build an EOA executor for
/// every EVM chain. Resolved from `$ENV` at config-load.
#[derive(Deserialize, Debug, Serialize, Clone)]
pub struct EvmExecutorConfig {
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub private_key: String,
}

#[derive(Deserialize, Debug, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ExchangeConfig {
    Hyperliquid(HyperLiquidPrivateConfig),
    BinancePerp(BinancePerpConfig),
    BinanceSpot(BinanceSpotConfig),
    Mock(MockExchangePrivateConfig),
    Polymarket(PolymarketPrivateConfig),
}

#[derive(Clone, Deserialize, Debug, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "snake_case")]
pub enum ReaderExchangeConfig {
    Hyperliquid(HyperLiquidPublicConfig),
    BinanceSpot(BinanceSpotPublicConfig),
    BinancePerp(BinancePerpPublicConfig),
    Mock(MockExchangePublicConfig),
    Polymarket(PolymarketPublicConfig),
}

/// Lightweight kind marker for the UI/API so callers can render venue tabs
/// without serializing the whole reader config (which may contain
/// credentials for the private side, though not for readers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderKind {
    Hyperliquid,
    BinanceSpot,
    BinancePerp,
    Mock,
    Polymarket,
}

impl From<&ReaderExchangeConfig> for ReaderKind {
    fn from(value: &ReaderExchangeConfig) -> Self {
        match value {
            ReaderExchangeConfig::Hyperliquid(_) => Self::Hyperliquid,
            ReaderExchangeConfig::BinanceSpot(_) => Self::BinanceSpot,
            ReaderExchangeConfig::BinancePerp(_) => Self::BinancePerp,
            ReaderExchangeConfig::Mock(_) => Self::Mock,
            ReaderExchangeConfig::Polymarket(_) => Self::Polymarket,
        }
    }
}

/// ERC20 token entry the built-in generic balance / allowance multicalls
/// scan against. `symbol` is informational; only the on-chain `address` and
/// `decimals` are used when decoding values into `rust_decimal`s.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TokenConfig {
    pub address: Address,
    pub decimals: u8,
    #[serde(default)]
    pub symbol: Option<String>,
}

/// Chain → tokens registry built from `default_tokens.toml`. The file
/// groups entries under arbitrary human names (`[ethereum]`, `[base]`, …);
/// only the `chain_id` field on each group is load-bearing for lookup.
#[derive(Debug, Deserialize)]
struct DefaultTokensFile {
    #[serde(flatten)]
    chains: HashMap<String, DefaultTokensChain>,
}

#[derive(Debug, Deserialize)]
struct DefaultTokensChain {
    chain_id: u64,
    #[serde(default)]
    tokens: Vec<TokenConfig>,
}

/// Curated list of ERC20 tokens shipped with the engine, keyed by chain id.
/// Built once at config-load time and passed wherever it's needed — no
/// global state. Construct with [`DefaultTokens::load`].
#[derive(Debug, Clone, Default)]
pub struct DefaultTokens {
    by_chain: HashMap<u64, Vec<TokenConfig>>,
}

impl DefaultTokens {
    /// Parse the curated `crates/config/default_tokens.toml` baked into the
    /// binary. Panics if the embedded file fails to parse — the file is a
    /// build-time invariant, not user input.
    pub fn load() -> Self {
        const FILE: &str = include_str!("../default_tokens.toml");
        let parsed: DefaultTokensFile =
            toml::from_str(FILE).expect("default_tokens.toml failed to parse");
        Self {
            by_chain: parsed
                .chains
                .into_values()
                .map(|c| (c.chain_id, c.tokens))
                .collect(),
        }
    }

    pub fn for_chain(&self, chain_id: u64) -> &[TokenConfig] {
        self.by_chain
            .get(&chain_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvmReaderConfig {
    /// Empty selects HTTP block polling instead of a WebSocket subscription.
    #[serde(default, deserialize_with = "rengine_utils::env_string::deserialize")]
    pub ws_url: String,
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub http_url: String,
    /// New-head polling cadence when ws_url is empty.
    #[serde(default = "default_block_poll_interval", with = "duration_serde")]
    pub block_poll_interval: Duration,
    #[serde(default = "default_idle_timeout", with = "duration_serde")]
    pub idle_timeout: Duration,
    #[serde(default = "default_multicall_address")]
    pub multicall_address: Address,
    pub chain_id: u64,
    #[serde(default = "default_tx_timeout", with = "duration_serde")]
    pub tx_timeout: Duration,
    #[serde(default = "default_tx_poll_interval", with = "duration_serde")]
    pub tx_poll_interval: Duration,
    /// Extend the per-chain default token set (shipped in
    /// `default_tokens.toml`) with engine-provided defaults at config-load
    /// time. Set to `false` if you want full control over the token list.
    #[serde(default = "default_true")]
    pub use_default_tokens: bool,
    /// ERC20 tokens the built-in generic balance + allowance multicalls
    /// monitor. Native balances are always included automatically.
    /// Defaults from `default_tokens.toml` are merged in unless
    /// `use_default_tokens = false`.
    #[serde(default)]
    pub tokens: Vec<TokenConfig>,
    /// Extra holder addresses to monitor on top of the configured
    /// `EvmExecutors`. Empty by default — the engine wires executor signer
    /// addresses (or the Safe address for Safe executors) in automatically.
    #[serde(default)]
    pub monitored_accounts: Vec<Address>,
    /// Spender addresses the built-in generic allowance multicall reads
    /// `IERC20.allowance(account, spender)` against. No allowance calls are
    /// emitted if this is empty.
    #[serde(default)]
    pub monitored_spenders: Vec<Address>,
    /// `every_x_block` cadence for the auto-registered generic balance
    /// multicall. Defaults to 1 (every block).
    #[serde(default = "default_every_x_block")]
    pub generic_balance_every_x_block: u64,
    /// `every_x_block` cadence for the auto-registered generic allowance
    /// multicall. Defaults to 1 (every block).
    #[serde(default = "default_every_x_block")]
    pub generic_allowance_every_x_block: u64,
    /// Execute the per-block `aggregate3` read against the trigger block
    /// (`eth_call` with an explicit block number) instead of `latest`, so
    /// native multicall readers receive results tied to an exact block.
    /// Required for Relay balance checkpoints. Off by default: some
    /// load-balanced RPCs reject calls pinned to a head they have not seen.
    #[serde(default)]
    pub pin_multicall_to_trigger_block: bool,
}

const fn default_every_x_block() -> u64 {
    1
}

const fn default_block_poll_interval() -> Duration {
    Duration::from_secs(1)
}

const fn default_true() -> bool {
    true
}

#[derive(Default, Debug, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub db: DbConfig,
    #[serde(default)]
    pub exchanges: HashMap<Account, ExchangeConfig>,
    #[serde(default)]
    pub evm_executors: HashMap<EvmAccount, EvmExecutionConfig>,
    #[serde(default)]
    pub readers: HashMap<Venue, ReaderExchangeConfig>,
    #[serde(default)]
    pub evm_readers: HashMap<Venue, EvmReaderConfig>,
    /// Single shared EVM signer. When set, **every** configured EVM chain
    /// (and every chain added later from the UI) automatically gets an EOA
    /// executor built from this one `private_key`, keyed by the chain name as
    /// prefix (`EvmAccount { venue=<chain>, account_id="default" }`). This is
    /// the simple "one key for all chains" path — you never configure or
    /// persist a key per chain. Explicit `[evm_executors.*]` entries below
    /// still win for any account that needs a different key or a Safe.
    #[serde(default)]
    pub evm_executor: Option<EvmExecutorConfig>,
    #[serde(flatten)]
    pub mappings: MappingInner,
    #[serde(default = "default_http_api_port")]
    pub http_api_port: u16,
    /// Port for the MCP server. If not set, the MCP server is not started.
    pub mcp_port: Option<u16>,
    /// URL of the wasm-builder service (e.g. `http://localhost:3001`). If not set, build/check tools are disabled.
    pub wasm_builder_url: Option<String>,
    /// Relay tracking (`[relay]`). Absent means the Relay readers are not
    /// started; every other subsystem is unaffected.
    #[serde(default)]
    pub relay: Option<RelayConfig>,
}

const fn default_http_api_port() -> u16 {
    3000
}

const fn default_tx_timeout() -> Duration {
    Duration::from_secs(60)
}

const fn default_idle_timeout() -> Duration {
    Duration::from_secs(60)
}

/// Canonical Multicall3, deployed at the same address on virtually every EVM
/// chain. Used when a reader (e.g. one added from the UI) doesn't specify one.
const fn default_multicall_address() -> Address {
    alloy::primitives::address!("cA11bde05977b3631167028862bE2a173976CA11")
}

const fn default_tx_poll_interval() -> Duration {
    Duration::from_secs(1)
}

impl Config {
    pub fn config_from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let toml_str = fs::read_to_string(path)?;
        let config = toml::from_str::<Self>(&toml_str)?;
        Ok(config)
    }

    /// Parse a config file and auto-populate missing per-venue mappings by
    /// hitting each reader's public metadata endpoint. User-specified entries
    /// always win over discovery.
    ///
    /// Every configured reader whose venue has no existing mapping gets its
    /// default fetched from the exchange. Venues that already have entries
    /// only get `token_mapping` aliases backfilled from their instrument
    /// declarations — discovery isn't re-run in that case.
    pub async fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let mut config = Self::config_from_file(path)?;
        config.merge_default_tokens(&DefaultTokens::load());
        config.resolve_mappings().await;
        Ok(config)
    }

    /// The single shared signer key used to auto-build an EOA executor for
    /// every EVM chain. Prefers the explicit `[evm_executor]` field; if that
    /// is unset, falls back to the private key of any statically configured
    /// `[evm_executors.*]` entry so existing single-key setups keep working
    /// without adding the new field. Returns `None` when no signer is
    /// configured at all (read-only deployment).
    pub fn shared_evm_signer(&self) -> Option<String> {
        if let Some(cfg) = &self.evm_executor {
            return Some(cfg.private_key.clone());
        }
        self.evm_executors.values().next().map(|c| match c {
            EvmExecutionConfig::Eoa { private_key }
            | EvmExecutionConfig::Safe { private_key, .. } => private_key.clone(),
        })
    }

    /// Extend each `EvmReaderConfig.tokens` with the curated defaults for
    /// its chain. User-supplied entries win on address collisions; defaults
    /// only fill gaps. Skipped per-venue when `use_default_tokens = false`.
    pub fn merge_default_tokens(&mut self, defaults: &DefaultTokens) {
        for (venue, reader) in &mut self.evm_readers {
            if !reader.use_default_tokens {
                continue;
            }
            let known: HashSet<Address> = reader.tokens.iter().map(|t| t.address).collect();
            let added: Vec<TokenConfig> = defaults
                .for_chain(reader.chain_id)
                .iter()
                .filter(|t| !known.contains(&t.address))
                .cloned()
                .collect();
            if !added.is_empty() {
                info!(
                    %venue,
                    chain_id = reader.chain_id,
                    count = added.len(),
                    "merged default tokens"
                );
                reader.tokens.extend(added);
            }
        }
    }

    /// Run auto-discovery against each configured reader that doesn't
    /// already have a mapping. Never fails the whole config load — if an
    /// exchange is unreachable, that venue is simply left unmapped and the
    /// failure is logged.
    pub async fn resolve_mappings(&mut self) {
        let discoveries = self
            .readers
            .iter()
            .filter(|(venue, _)| self.mappings.is_empty_for(venue))
            .map(|(venue, reader)| {
                info!(%venue, "no mapping configured — discovering from exchange");
                let venue = venue.clone();
                async move {
                    let discovered = match reader {
                        ReaderExchangeConfig::Hyperliquid(cfg) => {
                            hyperliquid::discover_mapping(venue.clone(), &cfg.hip3_dexes)
                                .await
                                .map(|(mapping, _index)| mapping)
                        }
                        ReaderExchangeConfig::BinanceSpot(_) => {
                            BinanceSpotHttpClient::default()
                                .discover_mapping(venue.clone())
                                .await
                        }
                        ReaderExchangeConfig::BinancePerp(_) => {
                            BinancePerpHttpClient::default()
                                .discover_mapping(venue.clone())
                                .await
                        }
                        ReaderExchangeConfig::Mock(cfg) => {
                            // Mock exchange publishes its markets over HTTP. If
                            // it isn't up yet we just log and skip; the
                            // adapter's WS pump will retry on its own schedule.
                            mock_exchange_adapter::discover_mapping(&cfg.http_url, venue.clone())
                                .await
                        }
                        ReaderExchangeConfig::Polymarket(cfg) => {
                            // Gamma serves the catalogue over HTTP. The
                            // metadata rows it also produces are persisted by
                            // the engine when it seeds `market_metadata`; at
                            // config-load time we only keep the mapping
                            // fragment.
                            polymarket::discover_mapping(venue.clone(), cfg)
                                .await
                                .map(|(mapping, _meta)| mapping)
                        }
                    };
                    (venue, discovered)
                }
            });

        for (venue, discovered) in join_all(discoveries).await {
            match discovered {
                Ok(fragment) => self.mappings.merge(fragment),
                Err(err) => {
                    warn!(%venue, ?err, "mapping discovery failed — continuing without defaults")
                }
            }
        }

        // Fill in obvious uppercase→lowercase token aliases for any venue
        // that was configured manually but didn't list them explicitly.
        self.mappings.backfill_token_aliases();

        // Translate any human-friendly market `symbol` values in reader
        // configs (e.g. `"eth/usdc"` or `"eth"`) into the exchange-native
        // form (e.g. `"@151"`) so downstream code doesn't have to.
        self.resolve_reader_markets();
    }

    /// Snapshot the markets currently declared in a venue's reader config.
    /// The inverse of [`Self::apply_market_selection`]: used to seed the
    /// persisted selection with TOML defaults on first boot so the UI
    /// doesn't show "0 enabled" while the reader is actively streaming the
    /// TOML list. Binance variants with `markets = None` return an empty
    /// vec — there's no explicit list to persist.
    pub fn reader_markets(&self, venue: &Venue) -> Vec<MarketSelectionDb> {
        let Some(reader) = self.readers.get(venue) else {
            return Vec::new();
        };
        match reader {
            ReaderExchangeConfig::Hyperliquid(cfg) => cfg
                .markets
                .iter()
                .map(|m| MarketSelectionDb {
                    venue: venue.clone(),
                    instrument: m.symbol.clone(),
                    market_type: m.market_type,
                })
                .collect(),
            ReaderExchangeConfig::BinanceSpot(cfg) => cfg
                .markets
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|i| MarketSelectionDb {
                    venue: venue.clone(),
                    instrument: i.clone(),
                    market_type: MarketType::Spot,
                })
                .collect(),
            ReaderExchangeConfig::BinancePerp(cfg) => cfg
                .markets
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|i| MarketSelectionDb {
                    venue: venue.clone(),
                    instrument: i.clone(),
                    market_type: MarketType::Perp,
                })
                .collect(),
            ReaderExchangeConfig::Mock(cfg) => cfg
                .markets
                .iter()
                .filter_map(|i| {
                    let suffix = i.as_str().rsplit('-').next()?;
                    let market_type = suffix.parse::<MarketType>().ok()?;
                    Some(MarketSelectionDb {
                        venue: venue.clone(),
                        instrument: i.clone(),
                        market_type,
                    })
                })
                .collect(),
            ReaderExchangeConfig::Polymarket(cfg) => cfg
                .markets
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|i| MarketSelectionDb {
                    venue: venue.clone(),
                    instrument: i.clone(),
                    market_type: MarketType::Prediction,
                })
                .collect(),
        }
    }

    /// Overlay persisted market-selection rows onto the in-memory reader
    /// configs. Per-venue semantics:
    ///   * Hyperliquid — replaces `markets` wholesale with the DB rows.
    ///   * Binance spot/perp — sets `markets = Some(<filtered>)` so the WS
    ///     reader subscribes to that exact subset. Filters by `market_type`
    ///     so a spot row can't accidentally land in the perp reader.
    ///
    /// Venues present in `selection` but absent from `self.readers` are
    /// logged and skipped. Venues present in `self.readers` without any
    /// DB row keep whatever the TOML (or defaults) specified.
    pub fn apply_market_selection(&mut self, selection: &[MarketSelectionDb]) {
        let mut by_venue: HashMap<Venue, Vec<&MarketSelectionDb>> = HashMap::new();
        for row in selection {
            by_venue.entry(row.venue.clone()).or_default().push(row);
        }

        for (venue, rows) in by_venue {
            let Some(reader) = self.readers.get_mut(&venue) else {
                warn!(%venue, count = rows.len(), "market_selection row targets unknown venue — ignored");
                continue;
            };
            match reader {
                ReaderExchangeConfig::Hyperliquid(cfg) => {
                    cfg.markets = rows
                        .iter()
                        .map(|r| MarketConfig {
                            symbol: r.instrument.clone(),
                            market_type: r.market_type,
                        })
                        .collect();
                    // Selected symbols like `xyz:COIN` implicitly activate
                    // the `xyz` HIP-3 dex. Fold any such prefixes into
                    // `hip3_dexes` so a DB-driven selection can't end up
                    // with an unregistered asset id at signing time.
                    for market in &cfg.markets {
                        let s = market.symbol.as_str();
                        if let Some((dex, _)) = s.split_once(':') {
                            if !dex.is_empty() && !cfg.hip3_dexes.iter().any(|d| d == dex) {
                                cfg.hip3_dexes.push(dex.to_string());
                            }
                        }
                    }
                    info!(
                        %venue,
                        count = cfg.markets.len(),
                        hip3_dexes = ?cfg.hip3_dexes,
                        "applied hyperliquid market selection"
                    );
                }
                ReaderExchangeConfig::BinanceSpot(cfg) => {
                    let instruments: Vec<_> = rows
                        .iter()
                        .filter(|r| r.market_type == MarketType::Spot)
                        .map(|r| r.instrument.clone())
                        .collect();
                    info!(%venue, count = instruments.len(), "applied binance-spot market selection");
                    cfg.markets = Some(instruments);
                }
                ReaderExchangeConfig::BinancePerp(cfg) => {
                    let instruments: Vec<_> = rows
                        .iter()
                        .filter(|r| r.market_type == MarketType::Perp)
                        .map(|r| r.instrument.clone())
                        .collect();
                    info!(%venue, count = instruments.len(), "applied binance-perp market selection");
                    cfg.markets = Some(instruments);
                }
                ReaderExchangeConfig::Mock(cfg) => {
                    // Mock instrument keys already encode market_type
                    // (`btc/usdc-spot`) so no extra filter is needed. We
                    // trust the DB row's `instrument` field verbatim.
                    cfg.markets = rows.iter().map(|r| r.instrument.clone()).collect();
                    info!(%venue, count = cfg.markets.len(), "applied mock market selection");
                }
                ReaderExchangeConfig::Polymarket(cfg) => {
                    let instruments: Vec<_> = rows
                        .iter()
                        .filter(|r| r.market_type == MarketType::Prediction)
                        .map(|r| r.instrument.clone())
                        .collect();
                    info!(%venue, count = instruments.len(), "applied polymarket market selection");
                    cfg.markets = Some(instruments);
                }
            }
        }
    }

    /// Rewrite reader-config market symbols that aren't native exchange
    /// keys but do match a discovered instrument by `base/quote` or by
    /// `base` alone (when unambiguous). Unresolved entries are left as-is
    /// — the exchange-specific reader will fail fast, which is the right
    /// behaviour for typos.
    fn resolve_reader_markets(&mut self) {
        for (venue, reader) in &mut self.readers {
            let Some(instruments) = self.mappings.instrument_mapping().get(venue) else {
                continue;
            };
            // Only Hyperliquid has a user-provided market list; Binance
            // readers subscribe to whatever's in the mapping directly.
            if let ReaderExchangeConfig::Hyperliquid(cfg) = reader {
                for market in &mut cfg.markets {
                    // 1) Already native.
                    let native_key = rengine_types::Instrument::from(market.symbol.as_str());
                    if instruments.contains_key(&native_key) {
                        continue;
                    }

                    // 2) `base/quote` form (case-insensitive).
                    let needle = market.symbol.to_lowercase();
                    let by_pair = instruments.iter().find(|(_, d)| {
                        d.market_type == market.market_type
                            && format!("{}/{}", d.base, d.quote) == needle
                    });
                    if let Some((native, _)) = by_pair {
                        info!(
                            %venue,
                            from = %market.symbol,
                            to = %native,
                            "resolved friendly base/quote to native key"
                        );
                        market.symbol = native.as_str().into();
                        continue;
                    }

                    // 3) `base` alone — only if unambiguous for this
                    //    market_type. Two pairs with the same base
                    //    (e.g. UETH/USDC vs UETH/USDH) require an
                    //    explicit `base/quote`.
                    let candidates: Vec<_> = instruments
                        .iter()
                        .filter(|(_, d)| {
                            d.market_type == market.market_type && d.base.as_str() == needle
                        })
                        .collect();
                    match candidates.as_slice() {
                        [(native, _)] => {
                            info!(
                                %venue,
                                from = %market.symbol,
                                to = %native,
                                "resolved friendly base to native key"
                            );
                            market.symbol = native.as_str().into();
                        }
                        [] => {
                            warn!(
                                %venue,
                                symbol = %market.symbol,
                                market_type = ?market.market_type,
                                "market symbol doesn't match any discovered instrument — leaving as-is"
                            );
                        }
                        multi => {
                            warn!(
                                %venue,
                                symbol = %market.symbol,
                                count = multi.len(),
                                "market symbol matches several pairs; disambiguate with `base/quote`"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::{
        default_every_x_block, default_tx_poll_interval, default_tx_timeout, Config, DefaultTokens,
        EvmReaderConfig, ExchangeConfig, TokenConfig,
    };
    use crate::ReaderExchangeConfig;
    use alloy::primitives::address;
    use binance_perp::BinancePerpPublicConfig;
    use binance_spot::BinanceSpotPublicConfig;
    use hyperliquid::hyperliquid::{
        HyperLiquidAccountExecutionConfig, HyperLiquidPrivateConfig, HyperLiquidPublicConfig,
        MarketConfig,
    };
    use rengine_types::{
        db::MarketSelectionDb, Account, Instrument, InstrumentDetails, MappingInner, MarketType,
        Symbol, Venue,
    };
    use std::{collections::HashMap, path::Path, str::FromStr, time::Duration};

    #[test]
    fn parse_repo_mock_toml() {
        // Regression: the on-disk `config/mock.toml` must stay in sync with
        // the `Config` schema so `RENGINE_CONFIG=config/mock.toml` keeps
        // working out of the box.
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("config/mock.toml");
        let config = Config::config_from_file(&path)
            .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()));
        assert_eq!(config.http_api_port, 8080);
        assert!(config.readers.contains_key(&Venue::from("mock-exchange")));
        assert!(config
            .exchanges
            .contains_key(&Account::from_str("mock-exchange|spot|demo_spot").unwrap()));
        assert!(config
            .exchanges
            .contains_key(&Account::from_str("mock-exchange|perp|demo_perp").unwrap()));
    }

    #[test]
    fn parse_mock_toml_fixture() {
        let toml_str = r#"
[exchanges."mock-exchange|spot|demo"]
type = "mock"

[exchanges."mock-exchange|perp|demo"]
type = "mock"

[readers."mock-exchange"]
type = "mock"
http_url = "http://mock-exchange:9000"
ws_url = "ws://mock-exchange:9001"
markets = ["BTC/USDC-spot", "BTC/USDC-perp", "ETH/USDC-perp"]
"#;

        let config: Config = toml::from_str(toml_str).expect("parses");

        let venue: Venue = "mock-exchange".into();
        match &config.readers[&venue] {
            ReaderExchangeConfig::Mock(cfg) => {
                assert_eq!(cfg.http_url, "http://mock-exchange:9000");
                assert_eq!(cfg.ws_url, "ws://mock-exchange:9001");
                assert_eq!(cfg.markets.len(), 3);
            }
            _ => panic!("wrong reader variant"),
        }

        let spot_acct = Account {
            venue: venue.clone(),
            market_type: MarketType::Spot,
            account_id: "demo".into(),
        };
        let perp_acct = Account {
            venue,
            market_type: MarketType::Perp,
            account_id: "demo".into(),
        };
        assert!(matches!(
            config.exchanges.get(&spot_acct),
            Some(ExchangeConfig::Mock(_))
        ));
        assert!(matches!(
            config.exchanges.get(&perp_acct),
            Some(ExchangeConfig::Mock(_))
        ));
    }

    #[test]
    fn apply_market_selection_patches_reader_configs() {
        let mut config = Config::default();
        let hl: Venue = "hyperliquid".into();
        let bs: Venue = "binance-spot".into();
        let bp: Venue = "binance-perp".into();

        config.readers.insert(
            hl.clone(),
            ReaderExchangeConfig::Hyperliquid(HyperLiquidPublicConfig::default()),
        );
        config.readers.insert(
            bs.clone(),
            ReaderExchangeConfig::BinanceSpot(BinanceSpotPublicConfig::default()),
        );
        config.readers.insert(
            bp.clone(),
            ReaderExchangeConfig::BinancePerp(BinancePerpPublicConfig::default()),
        );

        let selection = vec![
            MarketSelectionDb {
                venue: hl.clone(),
                instrument: "@151".into(),
                market_type: MarketType::Spot,
            },
            MarketSelectionDb {
                venue: hl.clone(),
                instrument: "ETH".into(),
                market_type: MarketType::Perp,
            },
            MarketSelectionDb {
                venue: bs.clone(),
                instrument: "BTCUSDT".into(),
                market_type: MarketType::Spot,
            },
            // A perp row on binance-spot should be filtered out — venue reader
            // only subscribes to spot streams.
            MarketSelectionDb {
                venue: bs.clone(),
                instrument: "NOT_A_SPOT".into(),
                market_type: MarketType::Perp,
            },
            MarketSelectionDb {
                venue: bp.clone(),
                instrument: "ETHUSDT".into(),
                market_type: MarketType::Perp,
            },
            // A row targeting an unknown venue must be silently skipped.
            MarketSelectionDb {
                venue: "unknown-venue".into(),
                instrument: "FOO".into(),
                market_type: MarketType::Spot,
            },
        ];

        config.apply_market_selection(&selection);

        match &config.readers[&hl] {
            ReaderExchangeConfig::Hyperliquid(cfg) => {
                let got: Vec<_> = cfg
                    .markets
                    .iter()
                    .map(|m| (m.symbol.as_str().to_string(), m.market_type))
                    .collect();
                assert!(got.contains(&("@151".to_string(), MarketType::Spot)));
                assert!(got.contains(&("ETH".to_string(), MarketType::Perp)));
                assert_eq!(got.len(), 2);
            }
            _ => panic!("wrong variant for hyperliquid"),
        }

        match &config.readers[&bs] {
            ReaderExchangeConfig::BinanceSpot(cfg) => {
                let markets = cfg.markets.as_ref().unwrap();
                let instruments: Vec<_> = markets.iter().map(|i| i.as_str().to_string()).collect();
                assert_eq!(instruments, vec!["BTCUSDT"]);
            }
            _ => panic!("wrong variant for binance-spot"),
        }

        match &config.readers[&bp] {
            ReaderExchangeConfig::BinancePerp(cfg) => {
                let markets = cfg.markets.as_ref().unwrap();
                let instruments: Vec<_> = markets.iter().map(|i| i.as_str().to_string()).collect();
                assert_eq!(instruments, vec!["ETHUSDT"]);
            }
            _ => panic!("wrong variant for binance-perp"),
        }
    }

    #[tokio::test]
    async fn friendly_market_symbols_rewritten_to_native() {
        // Pre-seed a mapping so `resolve_mappings` skips the network.
        let venue: Venue = "hyperliquid".into();
        let mut instruments = HashMap::new();
        instruments.insert(
            Instrument::from("@151"),
            InstrumentDetails {
                base: Symbol::from("ueth"),
                quote: Symbol::from("usdc"),
                market_type: MarketType::Spot,
            },
        );
        instruments.insert(
            Instrument::from("ETH"),
            InstrumentDetails {
                base: Symbol::from("eth"),
                quote: Symbol::from("usdc"),
                market_type: MarketType::Perp,
            },
        );
        let mappings = MappingInner::from_venue_parts(venue.clone(), instruments, HashMap::new());

        let mut config = Config {
            mappings,
            ..Default::default()
        };
        config.readers.insert(
            venue.clone(),
            ReaderExchangeConfig::Hyperliquid(HyperLiquidPublicConfig {
                markets: vec![
                    MarketConfig {
                        symbol: "ueth/usdc".into(),
                        market_type: MarketType::Spot,
                    },
                    MarketConfig {
                        symbol: "eth".into(),
                        market_type: MarketType::Perp,
                    },
                    MarketConfig {
                        // Already native — should stay.
                        symbol: "@151".into(),
                        market_type: MarketType::Spot,
                    },
                ],
                hip3_dexes: Vec::new(),
                public_exchange_polling_config: Default::default(),
            }),
        );

        // Using resolve_mappings directly would try to hit the network for
        // an empty venue; but our mapping isn't empty so the discovery path
        // is skipped and only the rewrite + token backfill runs.
        config.resolve_mappings().await;

        let ReaderExchangeConfig::Hyperliquid(resolved) = &config.readers[&venue] else {
            panic!("wrong variant");
        };
        let symbols: Vec<_> = resolved
            .markets
            .iter()
            .map(|m| m.symbol.as_str().to_string())
            .collect();
        assert_eq!(symbols, vec!["@151", "ETH", "@151"]);
    }

    #[test]
    fn test_read_config_from_toml() {
        let mut config = Config::default();
        let account = Account {
            venue: "hyperliquid".into(),
            account_id: "account".into(),
            market_type: MarketType::Spot,
        };

        let reader = ReaderExchangeConfig::Hyperliquid(HyperLiquidPublicConfig {
            markets: vec![
                MarketConfig {
                    symbol: "eth".into(),
                    market_type: MarketType::Perp,
                },
                MarketConfig {
                    symbol: "usdc".into(),
                    market_type: MarketType::Perp,
                },
            ],
            hip3_dexes: Vec::new(),
            public_exchange_polling_config: Default::default(),
        });

        let writer = ExchangeConfig::Hyperliquid(HyperLiquidPrivateConfig {
            max_response_duration: Duration::from_secs(1),
            account_address: address!("0x0000000000000000000000000000000000000000"),
            trading_account: HyperLiquidAccountExecutionConfig {
                signer: "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"
                    .parse()
                    .unwrap(),
            },
            private_exchange_polling_config: Default::default(),
        });

        config.readers.insert(account.venue.clone(), reader);
        config.exchanges.insert(account, writer);

        let result = toml::to_string(&config).unwrap();

        println!("{result}");

        let toml = r#"
[db]
duckDbPath = ":memory:"

[exchanges."hyperliquid|spot|account"]
type = "hyperliquid"
max_response_duration = "1s"
account_address = "0000000000000000000000000000000000000000"

[exchanges."hyperliquid|spot|account".trading_account]
signer = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"

[readers.hyperliquid]
type = "hyperliquid"

[[readers.hyperliquid.markets]]
symbol = "eth"
market_type = "perp"

[[readers.hyperliquid.markets]]
symbol = "usdc"
market_type = "perp"

[instrument_mapping."hyperliquid"."ETH"]
base = "eth"
quote = "usd"
marketType = "perp"

[token_mapping."hyperliquid"]
"ETH" = "eth"
        "#;

        let config: Config = toml::from_str(toml).expect("Failed to parse TOML");

        let account = Account {
            venue: "hyperliquid".into(),
            account_id: "account".into(),
            market_type: MarketType::Spot,
        };

        let exchange = config
            .exchanges
            .get(&account)
            .expect("Missing hyperliquid config");

        match &exchange {
            ExchangeConfig::Hyperliquid(h) => {
                assert_eq!(
                    h.trading_account.signer,
                    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"
                        .parse()
                        .unwrap()
                );
            }
            _ => panic!("Unexpected config type"),
        }
    }

    fn dummy_reader_cfg(chain_id: u64) -> EvmReaderConfig {
        EvmReaderConfig {
            ws_url: "ws://dummy".into(),
            http_url: "http://dummy".into(),
            block_poll_interval: std::time::Duration::from_secs(1),
            idle_timeout: Duration::from_secs(10),
            multicall_address: address!("cA11bde05977b3631167028862bE2a173976CA11"),
            chain_id,
            tx_timeout: default_tx_timeout(),
            tx_poll_interval: default_tx_poll_interval(),
            use_default_tokens: true,
            tokens: vec![],
            monitored_accounts: vec![],
            monitored_spenders: vec![],
            generic_balance_every_x_block: default_every_x_block(),
            generic_allowance_every_x_block: default_every_x_block(),
            pin_multicall_to_trigger_block: false,
        }
    }

    #[test]
    fn default_tokens_loads_curated_chains() {
        let registry = DefaultTokens::load();
        // Spot-check a couple of major chains.
        assert!(
            registry
                .for_chain(1)
                .iter()
                .any(|t| t.symbol.as_deref() == Some("USDC")),
            "mainnet defaults should include USDC"
        );
        assert!(
            registry
                .for_chain(8453)
                .iter()
                .any(|t| t.symbol.as_deref() == Some("WETH")),
            "Base defaults should include WETH"
        );
        // Unknown chain ids return an empty slice rather than panicking.
        assert!(registry.for_chain(424242).is_empty());
    }

    #[test]
    fn merge_default_tokens_extends_empty_tokens_list() {
        let mut config = Config::default();
        let venue: Venue = "base".into();
        config
            .evm_readers
            .insert(venue.clone(), dummy_reader_cfg(8453));

        config.merge_default_tokens(&DefaultTokens::load());

        let merged = &config.evm_readers[&venue].tokens;
        assert!(!merged.is_empty(), "Base tokens should be filled in");
        assert!(merged.iter().any(|t| t.symbol.as_deref() == Some("USDC")));
    }

    #[test]
    fn merge_default_tokens_user_address_wins_on_collision() {
        // Pre-seed with a custom entry at the same address as Base USDC,
        // but with bogus decimals; the merge must preserve the user entry.
        let mut config = Config::default();
        let venue: Venue = "base".into();
        let mut cfg = dummy_reader_cfg(8453);
        cfg.tokens.push(TokenConfig {
            address: address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
            decimals: 99,
            symbol: Some("CUSTOM".into()),
        });
        config.evm_readers.insert(venue.clone(), cfg);

        config.merge_default_tokens(&DefaultTokens::load());

        let usdc_addr = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
        let entries: Vec<&TokenConfig> = config.evm_readers[&venue]
            .tokens
            .iter()
            .filter(|t| t.address == usdc_addr)
            .collect();
        assert_eq!(entries.len(), 1, "merge should not duplicate addresses");
        assert_eq!(entries[0].decimals, 99, "user entry must win on collision");
    }

    #[test]
    fn merge_default_tokens_skipped_when_disabled() {
        let mut config = Config::default();
        let venue: Venue = "base".into();
        let mut cfg = dummy_reader_cfg(8453);
        cfg.use_default_tokens = false;
        config.evm_readers.insert(venue.clone(), cfg);

        config.merge_default_tokens(&DefaultTokens::load());

        assert!(
            config.evm_readers[&venue].tokens.is_empty(),
            "use_default_tokens = false must leave tokens untouched"
        );
    }
}
