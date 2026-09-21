//! Immutable token-metadata registry: the only place that knows an asset's
//! decimals and turns raw base units into exact [`Amount`]s.
//!
//! Loaded once per process from Relay Kafka CDC (`currencies`, optionally
//! `swap_currencies`) plus configured native assets. Conflicting records for
//! the same [`AssetId`] are **detected and kept unsupported** — no fallback is
//! picked. New metadata takes effect on restart.

use crate::relay::{
    amount::{Amount, AmountError, RawDelta, RawUnits, MAX_DECIMALS},
    asset::{AssetId, ChainId, VmKind},
};
use serde::{Deserialize, Serialize};
use smol_str::SmolStr;
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataSource {
    /// Relay `currencies` table.
    Currencies,
    /// Relay `swap_currencies` table.
    SwapCurrencies,
    /// Native asset declared in rengine's `[relay.chains.*]` config.
    Config,
}

/// One metadata record as read from a source, before validation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetRow {
    pub id: AssetId,
    /// Raw `decimals` (`SMALLINT` in Relay). Validated against
    /// [`crate::relay::amount::MAX_DECIMALS`] at build time.
    pub decimals: u16,
    pub symbol: SmolStr,
    pub name: SmolStr,
    pub source: MetadataSource,
}

/// Validated, supported asset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetMeta {
    pub id: AssetId,
    pub decimals: u8,
    pub symbol: SmolStr,
    pub name: SmolStr,
    /// Sources that agreed on this record.
    pub sources: BTreeSet<MetadataSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataConflict {
    pub id: AssetId,
    /// Distinct `(source, decimals)` pairs that disagreed.
    pub candidates: Vec<(MetadataSource, u16)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case", tag = "reason", content = "detail")]
pub enum UnsupportedReason {
    #[error("no metadata for asset")]
    UnknownAsset,
    #[error("conflicting decimals across sources: {0:?}")]
    ConflictingMetadata(Vec<(MetadataSource, u16)>),
    #[error("decimals {0} exceed the supported maximum of 28")]
    DecimalsOutOfRange(u16),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssetStatus<'a> {
    Supported(&'a AssetMeta),
    Unsupported(UnsupportedReason),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum ConversionError {
    #[error("asset {id} is unsupported: {reason}")]
    Unsupported {
        id: AssetId,
        reason: UnsupportedReason,
    },
    #[error("asset {id}: {source}")]
    Amount {
        id: AssetId,
        #[source]
        source: AmountError,
    },
}

/// Immutable registry. Build with [`AssetRegistry::build`]; there are no
/// mutation methods by design.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetRegistry {
    assets: HashMap<AssetId, AssetMeta>,
    conflicts: BTreeMap<AssetId, MetadataConflict>,
    out_of_range: BTreeMap<AssetId, u16>,
    /// VM per chain, so native assets and text addresses can be decoded.
    chain_vms: BTreeMap<ChainId, VmKind>,
}

impl AssetRegistry {
    /// Validate rows and detect conflicts. Rows for the same [`AssetId`]
    /// with identical `decimals` merge (symbol/name from the highest-priority
    /// source: config, then `currencies`, then `swap_currencies`). Rows that
    /// disagree on `decimals` make the asset unsupported.
    pub fn build(rows: Vec<AssetRow>, chain_vms: BTreeMap<ChainId, VmKind>) -> Self {
        let mut grouped: BTreeMap<AssetId, Vec<AssetRow>> = BTreeMap::new();
        for row in rows {
            grouped.entry(row.id.clone()).or_default().push(row);
        }

        let mut assets = HashMap::with_capacity(grouped.len());
        let mut conflicts = BTreeMap::new();
        let mut out_of_range = BTreeMap::new();

        for (id, mut group) in grouped {
            let mut decimals: BTreeSet<u16> = group.iter().map(|r| r.decimals).collect();
            if decimals.len() != 1 {
                let mut candidates: Vec<(MetadataSource, u16)> =
                    group.iter().map(|r| (r.source, r.decimals)).collect();
                candidates.sort();
                candidates.dedup();
                conflicts.insert(id.clone(), MetadataConflict { id, candidates });
                continue;
            }
            let raw_decimals = decimals.pop_first().expect("one distinct value");
            let Ok(decimals) = u8::try_from(raw_decimals) else {
                out_of_range.insert(id, raw_decimals);
                continue;
            };
            if decimals > MAX_DECIMALS {
                out_of_range.insert(id, raw_decimals);
                continue;
            }
            // Highest-priority source first for display fields.
            group.sort_by_key(|r| source_priority(r.source));
            let primary = &group[0];
            let sources = group.iter().map(|r| r.source).collect();
            assets.insert(
                id.clone(),
                AssetMeta {
                    id,
                    decimals,
                    symbol: primary.symbol.clone(),
                    name: primary.name.clone(),
                    sources,
                },
            );
        }

        Self {
            assets,
            conflicts,
            out_of_range,
            chain_vms,
        }
    }

    pub fn lookup(&self, id: &AssetId) -> AssetStatus<'_> {
        if let Some(meta) = self.assets.get(id) {
            return AssetStatus::Supported(meta);
        }
        if let Some(conflict) = self.conflicts.get(id) {
            return AssetStatus::Unsupported(UnsupportedReason::ConflictingMetadata(
                conflict.candidates.clone(),
            ));
        }
        if let Some(decimals) = self.out_of_range.get(id) {
            return AssetStatus::Unsupported(UnsupportedReason::DecimalsOutOfRange(*decimals));
        }
        AssetStatus::Unsupported(UnsupportedReason::UnknownAsset)
    }

    pub fn meta(&self, id: &AssetId) -> Option<&AssetMeta> {
        self.assets.get(id)
    }

    pub fn is_supported(&self, id: &AssetId) -> bool {
        self.assets.contains_key(id)
    }

    /// Decimals for a supported asset; explicit error otherwise. Never a
    /// default.
    pub fn decimals(&self, id: &AssetId) -> Result<u8, ConversionError> {
        match self.lookup(id) {
            AssetStatus::Supported(meta) => Ok(meta.decimals),
            AssetStatus::Unsupported(reason) => Err(ConversionError::Unsupported {
                id: id.clone(),
                reason,
            }),
        }
    }

    /// Exact base units → token units.
    pub fn convert(&self, id: &AssetId, raw: &RawUnits) -> Result<Amount, ConversionError> {
        let decimals = self.decimals(id)?;
        Amount::from_raw(raw, decimals).map_err(|source| ConversionError::Amount {
            id: id.clone(),
            source,
        })
    }

    /// Exact signed base units → token units.
    pub fn convert_delta(&self, id: &AssetId, raw: &RawDelta) -> Result<Amount, ConversionError> {
        let decimals = self.decimals(id)?;
        Amount::from_raw_delta(raw, decimals).map_err(|source| ConversionError::Amount {
            id: id.clone(),
            source,
        })
    }

    /// Zero at the asset's scale (for opening accumulators).
    pub fn zero(&self, id: &AssetId) -> Result<Amount, ConversionError> {
        let decimals = self.decimals(id)?;
        Amount::zero(decimals).map_err(|source| ConversionError::Amount {
            id: id.clone(),
            source,
        })
    }

    pub fn vm_of_chain(&self, chain_id: ChainId) -> Option<VmKind> {
        self.chain_vms.get(&chain_id).copied()
    }

    pub const fn chain_vms(&self) -> &BTreeMap<ChainId, VmKind> {
        &self.chain_vms
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &MetadataConflict> {
        self.conflicts.values()
    }

    pub fn out_of_range(&self) -> impl Iterator<Item = (&AssetId, u16)> {
        self.out_of_range.iter().map(|(id, d)| (id, *d))
    }

    pub fn supported(&self) -> impl Iterator<Item = &AssetMeta> {
        self.assets.values()
    }

    pub fn supported_len(&self) -> usize {
        self.assets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.assets.is_empty()
    }
}

const fn source_priority(source: MetadataSource) -> u8 {
    match source {
        MetadataSource::Config => 0,
        MetadataSource::Currencies => 1,
        MetadataSource::SwapCurrencies => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::asset::Address;

    const USDC: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";

    fn row(id: AssetId, decimals: u16, source: MetadataSource, symbol: &str) -> AssetRow {
        AssetRow {
            id,
            decimals,
            symbol: symbol.into(),
            name: symbol.into(),
            source,
        }
    }

    fn usdc() -> AssetId {
        AssetId::token(1, Address::evm(USDC).unwrap())
    }

    fn vms() -> BTreeMap<ChainId, VmKind> {
        BTreeMap::from([(1, VmKind::Evm)])
    }

    #[test]
    fn agreeing_sources_merge_and_convert_exactly() {
        let registry = AssetRegistry::build(
            vec![
                row(usdc(), 6, MetadataSource::SwapCurrencies, "usdc-swap"),
                row(usdc(), 6, MetadataSource::Currencies, "USDC"),
                row(AssetId::native(1), 18, MetadataSource::Config, "ETH"),
            ],
            vms(),
        );
        let meta = registry.meta(&usdc()).unwrap();
        assert_eq!(meta.decimals, 6);
        assert_eq!(meta.symbol, "USDC", "currencies beats swap_currencies");
        assert_eq!(meta.sources.len(), 2);

        let amount = registry
            .convert(&usdc(), &RawUnits::parse("1500000").unwrap())
            .unwrap();
        assert_eq!(amount.to_string(), "1.500000");
        let wei = registry
            .convert(&AssetId::native(1), &RawUnits::parse("1").unwrap())
            .unwrap();
        assert_eq!(wei.to_string(), "0.000000000000000001");
        let delta = registry
            .convert_delta(&usdc(), &RawDelta::parse("-250000").unwrap())
            .unwrap();
        assert_eq!(delta.to_string(), "-0.250000");
        assert_eq!(registry.vm_of_chain(1), Some(VmKind::Evm));
    }

    #[test]
    fn conflicting_decimals_are_unsupported_not_guessed() {
        let registry = AssetRegistry::build(
            vec![
                row(usdc(), 6, MetadataSource::Currencies, "USDC"),
                row(usdc(), 18, MetadataSource::SwapCurrencies, "USDC"),
            ],
            vms(),
        );
        assert!(registry.meta(&usdc()).is_none());
        match registry.lookup(&usdc()) {
            AssetStatus::Unsupported(UnsupportedReason::ConflictingMetadata(c)) => {
                assert_eq!(
                    c,
                    vec![
                        (MetadataSource::Currencies, 6),
                        (MetadataSource::SwapCurrencies, 18)
                    ]
                );
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        assert!(matches!(
            registry.convert(&usdc(), &RawUnits::ZERO),
            Err(ConversionError::Unsupported { .. })
        ));
        assert_eq!(registry.conflicts().count(), 1);
    }

    #[test]
    fn unknown_and_out_of_range_assets_are_explicit() {
        let registry = AssetRegistry::build(
            vec![row(AssetId::native(1), 30, MetadataSource::Config, "WEIRD")],
            vms(),
        );
        assert_eq!(
            registry.lookup(&usdc()),
            AssetStatus::Unsupported(UnsupportedReason::UnknownAsset)
        );
        assert_eq!(
            registry.lookup(&AssetId::native(1)),
            AssetStatus::Unsupported(UnsupportedReason::DecimalsOutOfRange(30))
        );
        assert!(registry.decimals(&AssetId::native(1)).is_err());
        // No default decimals: converting an unknown native asset fails.
        assert!(registry
            .convert(&AssetId::native(8453), &RawUnits::ZERO)
            .is_err());
    }

    #[test]
    fn same_symbol_different_chain_stays_separate() {
        let registry = AssetRegistry::build(
            vec![
                row(usdc(), 6, MetadataSource::Currencies, "USDC"),
                row(
                    AssetId::token(10, Address::evm(USDC).unwrap()),
                    18,
                    MetadataSource::Currencies,
                    "USDC",
                ),
            ],
            vms(),
        );
        assert_eq!(registry.supported_len(), 2);
        assert_eq!(registry.decimals(&usdc()).unwrap(), 6);
        assert_eq!(
            registry
                .decimals(&AssetId::token(10, Address::evm(USDC).unwrap()))
                .unwrap(),
            18
        );
    }
}
