//! `[bridge]` config section: per-chain contracts and token parameters for
//! the cross-chain bridge protocols (CCTP v2, Stargate v2, `LayerZero` OFT).
//!
//! Everything is keyed by the EVM reader *venue* name (`arbitrum`, `base`,
//! …) so a [`crate::EvmReaderConfig`] and its bridge parameters line up.
//! Strategies never see any of this — they emit `BridgeRequest`s in the
//! venue/token vocabulary and the engine resolves contracts from here.

use alloy::primitives::Address;
use rengine_types::{BridgeProtocol, Symbol, Venue};
use rengine_utils::duration_serde;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};
use tracing::info;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BridgeConfig {
    /// Cadence of the periodic restore pass that retries the destination leg
    /// of bridges whose monitor died (crash, transient Iris/LayerZero-scan
    /// outage). Each pass re-derives the in-flight set from the DB.
    #[serde(default = "default_restore_interval", with = "duration_serde")]
    pub restore_interval: Duration,
    /// Circle CCTP v2 per-chain parameters, keyed by EVM venue.
    #[serde(default)]
    pub cctp: HashMap<Venue, CctpChainConfig>,
    /// Stargate v2 per-chain parameters, keyed by EVM venue.
    #[serde(default)]
    pub stargate: HashMap<Venue, StargateChainConfig>,
    /// `LayerZero` OFT per-chain parameters, keyed by EVM venue.
    #[serde(default)]
    pub oft: HashMap<Venue, OftChainConfig>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            restore_interval: default_restore_interval(),
            cctp: HashMap::new(),
            stargate: HashMap::new(),
            oft: HashMap::new(),
        }
    }
}

const fn default_restore_interval() -> Duration {
    Duration::from_secs(60)
}

/// Circle CCTP v2 parameters for one chain. The messenger/transmitter
/// contracts are deployed at the same address on every supported mainnet, so
/// the curated defaults only need the per-chain `domain_id` + USDC address.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CctpChainConfig {
    /// Circle domain id — NOT the EVM chain id.
    pub domain_id: u32,
    #[serde(default = "default_token_messenger_v2")]
    pub token_messenger_v2: Address,
    #[serde(default = "default_message_transmitter_v2")]
    pub message_transmitter_v2: Address,
    pub usdc_address: Address,
    #[serde(default = "default_usdc_decimals")]
    pub usdc_decimals: u8,
    /// `minFinalityThreshold` for fast (soft-finality) transfers; Circle's
    /// fast tier is every value ≤ 1000.
    #[serde(default = "default_fast_finality")]
    pub min_finality_threshold_fast: u32,
}

/// CCTP v2 `TokenMessengerV2`, same address on every supported mainnet.
const fn default_token_messenger_v2() -> Address {
    alloy::primitives::address!("28b5a0e9C621a5BadaA536219b3a228C8168cf5d")
}

/// CCTP v2 `MessageTransmitterV2`, same address on every supported mainnet.
const fn default_message_transmitter_v2() -> Address {
    alloy::primitives::address!("81D40F21F12A8F0E3252Bccb954D722d4c464B64")
}

const fn default_usdc_decimals() -> u8 {
    6
}

const fn default_fast_finality() -> u32 {
    1000
}

/// A plain ERC20 the Stargate quote API bridges.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BridgeTokenConfig {
    pub address: Address,
    pub decimals: u8,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StargateChainConfig {
    /// `LayerZero` `chainKey` used by the transfer/scan APIs (usually the
    /// venue name: `arbitrum`, `base`, …).
    pub chain_key: String,
    /// Bridgeable tokens on this chain, keyed by lowercase token key.
    #[serde(default)]
    pub tokens: HashMap<Symbol, BridgeTokenConfig>,
}

/// One OFT-enabled token on one chain.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OftTokenConfig {
    /// The underlying ERC20 users hold.
    pub address: Address,
    /// The OFT contract `send` is called on. When it equals `address` the
    /// token is a native OFT and no approval is needed.
    pub oft_contract: Address,
    /// Gas forwarded for `lzReceive` on the destination.
    #[serde(default = "default_lzreceive_gas")]
    pub dst_lzreceive_gas: u64,
    pub decimals: u8,
}

const fn default_lzreceive_gas() -> u64 {
    200_000
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OftChainConfig {
    /// `LayerZero` v2 endpoint id (`eid`) of this chain.
    pub eid: u32,
    #[serde(default)]
    pub tokens: HashMap<Symbol, OftTokenConfig>,
}

/// Curated CCTP v2 defaults keyed by EVM chain id (Circle-published domain
/// ids + canonical USDC addresses). Merged into user config at load so a
/// `[bridge.cctp.<venue>]` section is only needed for chains Circle added
/// after this table was written.
#[derive(Debug, Deserialize)]
struct DefaultCctpFile {
    #[serde(flatten)]
    chains: HashMap<String, DefaultCctpChain>,
}

#[derive(Debug, Deserialize)]
struct DefaultCctpChain {
    chain_id: u64,
    domain_id: u32,
    usdc_address: Address,
}

impl BridgeConfig {
    /// On-chain address of `symbol` on `venue` for the given protocol, or
    /// `None` when the tuple isn't configured. CCTP only ever bridges USDC.
    pub fn token_address(
        &self,
        protocol: BridgeProtocol,
        venue: &Venue,
        symbol: &Symbol,
    ) -> Option<Address> {
        match protocol {
            BridgeProtocol::Cctp => (symbol.as_str() == "usdc")
                .then(|| self.cctp.get(venue).map(|c| c.usdc_address))
                .flatten(),
            BridgeProtocol::Stargate => self
                .stargate
                .get(venue)
                .and_then(|c| c.tokens.get(symbol))
                .map(|t| t.address),
            BridgeProtocol::Oft => self
                .oft
                .get(venue)
                .and_then(|c| c.tokens.get(symbol))
                .map(|t| t.address),
        }
    }

    /// Decimals of `symbol` on `venue` for the given protocol.
    pub fn token_decimals(
        &self,
        protocol: BridgeProtocol,
        venue: &Venue,
        symbol: &Symbol,
    ) -> Option<u8> {
        match protocol {
            BridgeProtocol::Cctp => (symbol.as_str() == "usdc")
                .then(|| self.cctp.get(venue).map(|c| c.usdc_decimals))
                .flatten(),
            BridgeProtocol::Stargate => self
                .stargate
                .get(venue)
                .and_then(|c| c.tokens.get(symbol))
                .map(|t| t.decimals),
            BridgeProtocol::Oft => self
                .oft
                .get(venue)
                .and_then(|c| c.tokens.get(symbol))
                .map(|t| t.decimals),
        }
    }

    /// Fill in CCTP entries for every EVM reader whose `chain_id` matches a
    /// curated Circle-supported chain. User-declared entries always win.
    pub fn merge_default_cctp(&mut self, evm_readers: &HashMap<Venue, crate::EvmReaderConfig>) {
        const FILE: &str = include_str!("../default_cctp.toml");
        let parsed: DefaultCctpFile =
            toml::from_str(FILE).expect("default_cctp.toml failed to parse");
        let by_chain_id: HashMap<u64, &DefaultCctpChain> = parsed
            .chains
            .values()
            .map(|c| (c.chain_id, c))
            .collect();

        for (venue, reader) in evm_readers {
            if self.cctp.contains_key(venue) {
                continue;
            }
            let Some(default) = by_chain_id.get(&reader.chain_id) else {
                continue;
            };
            info!(%venue, chain_id = reader.chain_id, domain_id = default.domain_id, "merged default CCTP config");
            self.cctp.insert(
                venue.clone(),
                CctpChainConfig {
                    domain_id: default.domain_id,
                    token_messenger_v2: default_token_messenger_v2(),
                    message_transmitter_v2: default_message_transmitter_v2(),
                    usdc_address: default.usdc_address,
                    usdc_decimals: default_usdc_decimals(),
                    min_finality_threshold_fast: default_fast_finality(),
                },
            );
        }
    }
}
