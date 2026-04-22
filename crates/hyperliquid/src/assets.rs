//! Dynamic Hyperliquid asset-id index.
//!
//! Hyperliquid addresses markets in signed actions by an integer `asset` id:
//! perps are `0..perp_universe.len()` in the order returned by `meta`, and
//! spot markets use `10_000 + spot_universe_entry.index` where `index`
//! matches the `@N` naming convention (e.g. `@151` → `10_151`).
//!
//! The previous implementation was a hand-rolled `phf_map` listing a handful
//! of tokens. That left most of Hyperliquid's ~200 markets unreachable from
//! signed orders. [`HyperliquidAssetIndex`] replaces it with a map built at
//! startup from the `meta` and `spotMeta` endpoints, keyed by every common
//! spelling (uppercase, lowercase, `@N`, and `BASE/QUOTE`).

use crate::http::{HttpClient, PerpMetaResponse, SpotMetaResponse, SpotToken};
use anyhow::{anyhow, Result};
use rengine_types::Symbol;
use std::{
    collections::HashMap,
    sync::{Arc, RwLock, RwLockWriteGuard},
};

/// Base id offset used by Hyperliquid to distinguish spot from perp assets.
pub const SPOT_ID_OFFSET: u32 = 10_000;

/// Name → asset id lookup. Cheap to clone — the inner table is `Arc`-shared.
#[derive(Clone, Default, Debug)]
pub struct HyperliquidAssetIndex {
    inner: Arc<RwLock<HashMap<Symbol, u32>>>,
}

impl HyperliquidAssetIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build an index from raw meta + spotMeta responses (used by tests and
    /// by [`Self::refresh_from_http`]).
    pub(crate) fn from_metas(
        perp: &PerpMetaResponse,
        spot: &SpotMetaResponse,
    ) -> HashMap<Symbol, u32> {
        let mut table: HashMap<Symbol, u32> = HashMap::new();
        for (idx, entry) in perp.universe.iter().enumerate() {
            let id = idx as u32;
            insert_aliases(&mut table, entry.name.as_str(), id);
        }
        let tokens_by_index: HashMap<u32, &SpotToken> =
            spot.tokens.iter().map(|t| (t.index, t)).collect();

        for market in &spot.universe {
            let id = SPOT_ID_OFFSET + market.index;
            // `@N` pseudo-name is always valid.
            table
                .entry(Symbol::from(format!("@{}", market.index).as_str()))
                .or_insert(id);
            insert_aliases(&mut table, market.name.as_str(), id);

            // Also register the `base/quote` form. Most Hyperliquid spot
            // pairs live under an `@N` native name, so strategies that
            // address a pair as `hype/usdc` would otherwise never find it.
            if let (Some(&base_idx), Some(&quote_idx)) =
                (market.tokens.first(), market.tokens.get(1))
            {
                if let (Some(base_tok), Some(quote_tok)) = (
                    tokens_by_index.get(&base_idx),
                    tokens_by_index.get(&quote_idx),
                ) {
                    let alias = format!("{}/{}", base_tok.name, quote_tok.name);
                    insert_aliases(&mut table, alias.as_str(), id);
                }
            }
        }
        table
    }

    /// Fetch the latest `meta` + `spotMeta` from Hyperliquid and rebuild the
    /// index in place.
    pub async fn refresh(&self) -> Result<()> {
        let client = HttpClient::default();
        self.refresh_with_client(&client).await
    }

    pub(crate) async fn refresh_with_client(&self, client: &HttpClient) -> Result<()> {
        let (perp, spot) = tokio::try_join!(client.perp_meta(), client.spot_meta())?;
        let table = Self::from_metas(&perp, &spot);
        *self.inner.write().expect("asset index lock poisoned") = table;
        Ok(())
    }

    /// Look up an asset id. Accepts uppercase, lowercase, `@N`, and
    /// `BASE/QUOTE` forms as long as any alias was populated by the meta
    /// endpoints.
    pub fn resolve(&self, asset: &Symbol) -> Result<u32> {
        // `std::sync::RwLock` — reads don't block the tokio runtime the way
        // `tokio::sync::RwLock::blocking_read` does, and order placement
        // runs entirely in sync code so we never hold the guard across an
        // `.await`.
        let guard = self.inner.read().expect("asset index lock poisoned");
        guard
            .get(asset)
            .copied()
            .ok_or_else(|| anyhow!("unknown hyperliquid asset {asset}"))
    }

    pub(crate) fn inner_write(&self) -> RwLockWriteGuard<'_, HashMap<Symbol, u32>> {
        self.inner.write().expect("asset index lock poisoned")
    }
}

fn insert_aliases(table: &mut HashMap<Symbol, u32>, name: &str, id: u32) {
    table.entry(Symbol::from(name)).or_insert(id);
    let lower = name.to_lowercase();
    if lower != name {
        table.entry(Symbol::from(lower.as_str())).or_insert(id);
    }
    let upper = name.to_uppercase();
    if upper != name {
        table.entry(Symbol::from(upper.as_str())).or_insert(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{PerpUniverseEntry, SpotMetaResponse, SpotToken, SpotUniverseEntry};

    fn sample_metas() -> (PerpMetaResponse, SpotMetaResponse) {
        let perp = PerpMetaResponse {
            universe: vec![
                PerpUniverseEntry {
                    name: "BTC".into(),
                    sz_decimals: 5,
                    max_leverage: Some(50),
                    only_isolated: None,
                },
                PerpUniverseEntry {
                    name: "ETH".into(),
                    sz_decimals: 4,
                    max_leverage: Some(50),
                    only_isolated: None,
                },
            ],
        };
        let spot = SpotMetaResponse {
            tokens: vec![
                SpotToken {
                    name: "USDC".into(),
                    sz_decimals: 2,
                    wei_decimals: 8,
                    index: 0,
                    token_id: "0x0".into(),
                    is_canonical: true,
                    evm_contract: None,
                    full_name: None,
                },
                SpotToken {
                    name: "PURR".into(),
                    sz_decimals: 0,
                    wei_decimals: 5,
                    index: 1,
                    token_id: "0x1".into(),
                    is_canonical: true,
                    evm_contract: None,
                    full_name: None,
                },
            ],
            universe: vec![SpotUniverseEntry {
                name: "PURR/USDC".into(),
                tokens: vec![1, 0],
                index: 0,
                is_canonical: true,
            }],
        };
        (perp, spot)
    }

    #[test]
    fn from_metas_covers_every_common_spelling() {
        let (perp, spot) = sample_metas();
        let table = HyperliquidAssetIndex::from_metas(&perp, &spot);

        // Perp ids are the universe position.
        assert_eq!(table.get(&Symbol::from("BTC")).copied(), Some(0));
        assert_eq!(table.get(&Symbol::from("btc")).copied(), Some(0));
        assert_eq!(table.get(&Symbol::from("ETH")).copied(), Some(1));
        assert_eq!(table.get(&Symbol::from("eth")).copied(), Some(1));

        // Spot ids are offset by 10_000 plus the universe index.
        let expected = SPOT_ID_OFFSET;
        assert_eq!(table.get(&Symbol::from("@0")).copied(), Some(expected));
        assert_eq!(
            table.get(&Symbol::from("PURR/USDC")).copied(),
            Some(expected)
        );
        assert_eq!(
            table.get(&Symbol::from("purr/usdc")).copied(),
            Some(expected)
        );
    }
}
