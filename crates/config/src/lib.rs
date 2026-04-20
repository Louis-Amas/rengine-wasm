use alloy::primitives::Address;
use anyhow::Result;
use binance_perp::{
    public::http::HttpClient as BinancePerpHttpClient, BinancePerpConfig, BinancePerpPublicConfig,
};
use binance_spot::{
    public::http::HttpClient as BinanceSpotHttpClient, BinanceSpotConfig, BinanceSpotPublicConfig,
};
use hyperliquid::hyperliquid::{HyperLiquidPrivateConfig, HyperLiquidPublicConfig};
use rengine_types::{Account, EvmAccount, MappingInner, Venue};
use rengine_utils::duration_serde;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, path::Path, time::Duration};
use tracing::{info, warn};

#[derive(Deserialize, Debug, Serialize)]
pub struct ClickHouseConfig {
    pub url: String,
    pub db_name: String,
    pub user: String,
    pub password: String,
    /// How often the DuckDB analytic queue is offloaded to `ClickHouse`.
    #[serde(with = "duration_serde")]
    pub offload_interval: Duration,
    /// How many queued rows to read and ship per offload pass.
    #[serde(default = "default_offload_batch_size")]
    pub offload_batch_size: usize,
    #[serde(with = "duration_serde")]
    pub metrics_interval: Duration,
    #[serde(default)]
    pub save_public_trade: bool,
}

const fn default_offload_batch_size() -> usize {
    10_000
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
pub struct EvmExecutionConfig {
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
}

#[derive(Deserialize, Debug, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "snake_case")]
pub enum ReaderExchangeConfig {
    Hyperliquid(HyperLiquidPublicConfig),
    BinanceSpot(BinanceSpotPublicConfig),
    BinancePerp(BinancePerpPublicConfig),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EvmReaderConfig {
    pub ws_url: String,
    pub http_url: String,
    #[serde(with = "duration_serde")]
    pub idle_timeout: Duration,
    pub multicall_address: Address,
    pub chain_id: u64,
    #[serde(default = "default_tx_timeout", with = "duration_serde")]
    pub tx_timeout: Duration,
    #[serde(default = "default_tx_poll_interval", with = "duration_serde")]
    pub tx_poll_interval: Duration,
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
    #[serde(flatten)]
    pub mappings: MappingInner,
    #[serde(default = "default_http_api_port")]
    pub http_api_port: u16,
    /// Port for the MCP server. If not set, the MCP server is not started.
    pub mcp_port: Option<u16>,
    /// URL of the wasm-builder service (e.g. `http://localhost:3001`). If not set, build/check tools are disabled.
    pub wasm_builder_url: Option<String>,
}

const fn default_http_api_port() -> u16 {
    3000
}

const fn default_tx_timeout() -> Duration {
    Duration::from_secs(60)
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
        config.resolve_mappings().await;
        Ok(config)
    }

    /// Run auto-discovery against each configured reader that doesn't
    /// already have a mapping. Never fails the whole config load — if an
    /// exchange is unreachable, that venue is simply left unmapped and the
    /// failure is logged.
    pub async fn resolve_mappings(&mut self) {
        for (venue, reader) in &self.readers {
            if !self.mappings.is_empty_for(venue) {
                continue;
            }
            info!(%venue, "no mapping configured — discovering from exchange");
            let discovered = match reader {
                ReaderExchangeConfig::Hyperliquid(_) => {
                    hyperliquid::discover_mapping(venue.clone())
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
            };
            match discovered {
                Ok(fragment) => self.mappings.merge(fragment),
                Err(err) => warn!(%venue, ?err, "mapping discovery failed — continuing without defaults"),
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

    /// Rewrite reader-config market symbols that aren't native exchange
    /// keys but do match a discovered instrument by `base/quote` or by
    /// `base` alone (when unambiguous). Unresolved entries are left as-is
    /// — the exchange-specific reader will fail fast, which is the right
    /// behaviour for typos.
    fn resolve_reader_markets(&mut self) {
        for (venue, reader) in self.readers.iter_mut() {
            let Some(instruments) = self.mappings.instrument_mapping().get(venue) else {
                continue;
            };
            // Only Hyperliquid has a user-provided market list; Binance
            // readers subscribe to whatever's in the mapping directly.
            if let ReaderExchangeConfig::Hyperliquid(cfg) = reader {
                for market in cfg.markets.iter_mut() {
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
                            d.market_type == market.market_type
                                && d.base.as_str() == needle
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
    use super::{Config, ExchangeConfig};
    use crate::ReaderExchangeConfig;
    use alloy::primitives::address;
    use hyperliquid::hyperliquid::{HyperLiquidPrivateConfig, HyperLiquidPublicConfig, MarketConfig};
    use rengine_types::{
        Account, Instrument, InstrumentDetails, MappingInner, MarketType, Symbol, Venue,
    };
    use std::{collections::HashMap, time::Duration};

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

        let reader =
            ReaderExchangeConfig::Hyperliquid(hyperliquid::hyperliquid::HyperLiquidPublicConfig {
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
                public_exchange_polling_config: Default::default(),
            });

        let writer = ExchangeConfig::Hyperliquid(HyperLiquidPrivateConfig {
            max_response_duration: Duration::from_secs(1),
            account_address: address!("0x0000000000000000000000000000000000000000"),
            trading_account: hyperliquid::hyperliquid::HyperLiquidAccountExecutionConfig {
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
}
