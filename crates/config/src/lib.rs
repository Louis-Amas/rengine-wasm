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


#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct MockExchangePublicConfig {

    pub http_url: String,

    pub ws_url: String,


    #[serde(default)]
    pub markets: Vec<Instrument>,
    #[serde(default)]
    pub public_exchange_polling_config: rengine_types::PublicExchangePollingConfig,
}


#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct MockExchangePrivateConfig {}

#[derive(Deserialize, Debug, Serialize)]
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
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            duck_db_path: ":memory:".to_string(),
            clickhouse: Default::default(),
        }
    }
}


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


#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TokenConfig {
    pub address: Address,
    pub decimals: u8,
    #[serde(default)]
    pub symbol: Option<String>,
}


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


#[derive(Debug, Clone, Default)]
pub struct DefaultTokens {
    by_chain: HashMap<u64, Vec<TokenConfig>>,
}

impl DefaultTokens {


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
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub ws_url: String,
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub http_url: String,
    #[serde(default = "default_idle_timeout", with = "duration_serde")]
    pub idle_timeout: Duration,
    #[serde(default = "default_multicall_address")]
    pub multicall_address: Address,
    pub chain_id: u64,
    #[serde(default = "default_tx_timeout", with = "duration_serde")]
    pub tx_timeout: Duration,
    #[serde(default = "default_tx_poll_interval", with = "duration_serde")]
    pub tx_poll_interval: Duration,


    #[serde(default = "default_true")]
    pub use_default_tokens: bool,


    #[serde(default)]
    pub tokens: Vec<TokenConfig>,


    #[serde(default)]
    pub monitored_accounts: Vec<Address>,


    #[serde(default)]
    pub monitored_spenders: Vec<Address>,


    #[serde(default = "default_every_x_block")]
    pub generic_balance_every_x_block: u64,


    #[serde(default = "default_every_x_block")]
    pub generic_allowance_every_x_block: u64,
}

const fn default_every_x_block() -> u64 {
    1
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


    #[serde(default)]
    pub evm_executor: Option<EvmExecutorConfig>,
    #[serde(flatten)]
    pub mappings: MappingInner,
    #[serde(default = "default_http_api_port")]
    pub http_api_port: u16,

    pub mcp_port: Option<u16>,

    pub wasm_builder_url: Option<String>,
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


    pub async fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let mut config = Self::config_from_file(path)?;
        config.merge_default_tokens(&DefaultTokens::load());
        config.resolve_mappings().await;
        Ok(config)
    }


    pub fn shared_evm_signer(&self) -> Option<String> {
        if let Some(cfg) = &self.evm_executor {
            return Some(cfg.private_key.clone());
        }
        self.evm_executors.values().next().map(|c| match c {
            EvmExecutionConfig::Eoa { private_key }
            | EvmExecutionConfig::Safe { private_key, .. } => private_key.clone(),
        })
    }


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


                            mock_exchange_adapter::discover_mapping(&cfg.http_url, venue.clone())
                                .await
                        }
                        ReaderExchangeConfig::Polymarket(cfg) => {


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


        self.mappings.backfill_token_aliases();


        self.resolve_reader_markets();
    }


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
                    instrument: rengine_types::Instrument::new(m.symbol.as_str()),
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
                            symbol: rengine_types::Symbol::new(r.instrument.as_str()),
                            market_type: r.market_type,
                        })
                        .collect();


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


    fn resolve_reader_markets(&mut self) {
        for (venue, reader) in &mut self.readers {
            let Some(instruments) = self.mappings.instrument_mapping().get(venue) else {
                continue;
            };


            if let ReaderExchangeConfig::Hyperliquid(cfg) = reader {
                for market in &mut cfg.markets {

                    let native_key = rengine_types::Instrument::from(market.symbol.as_str());
                    if instruments.contains_key(&native_key) {
                        continue;
                    }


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
