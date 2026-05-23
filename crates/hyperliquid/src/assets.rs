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

/// Base id offset for HIP-3 builder-deployed perpetuals.
///
/// Per the Hyperliquid docs, the asset id for a HIP-3 perp is
/// `HIP3_ID_OFFSET + perp_dex_index * HIP3_DEX_STRIDE + index_in_meta`,
/// where `perp_dex_index` comes from the `perpDexs` info endpoint (position
/// 0 is the canonical dex and is not reachable through this formula).
pub const HIP3_ID_OFFSET: u32 = 100_000;
pub const HIP3_DEX_STRIDE: u32 = 10_000;

/// Compute the on-chain asset id for a HIP-3 builder-deployed perp.
pub const fn hip3_asset_id(perp_dex_index: u32, index_in_meta: u32) -> u32 {
    HIP3_ID_OFFSET + perp_dex_index * HIP3_DEX_STRIDE + index_in_meta
}

/// Base id offset for HIP-4 outcome-market sides.
///
/// Per the Hyperliquid asset-ids doc, each outcome side encodes as
/// `encoding = 10 * outcome + side`, and the asset id is
/// `OUTCOME_ID_OFFSET + encoding`. The wire coin string is `#<encoding>`.
pub const OUTCOME_ID_OFFSET: u32 = 100_000_000;
pub const OUTCOME_SIDES_PER_MARKET: u32 = 10;

/// Compute the on-chain asset id for one side of a HIP-4 outcome market.
pub const fn outcome_asset_id(outcome: u32, side: u8) -> u32 {
    OUTCOME_ID_OFFSET + outcome * OUTCOME_SIDES_PER_MARKET + side as u32
}

/// Name → asset id lookup. Cheap to clone — the inner table is `Arc`-shared.
#[derive(Clone, Default, Debug)]
pub struct HyperliquidAssetIndex {
    inner: Arc<RwLock<HashMap<Symbol, u32>>>,
    /// Per-outcome alias bookkeeping so [`Self::remove_outcome_aliases`]
    /// knows exactly which keys to drop without scanning the full table.
    outcomes: Arc<RwLock<HashMap<u32, Vec<Symbol>>>>,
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

    /// Like [`Self::refresh`], but additionally registers each listed HIP-3
    /// builder-deployed dex. A failure on any single HIP-3 dex is logged and
    /// skipped — a typo or a de-listed dex shouldn't prevent the canonical
    /// venue from coming up.
    pub async fn refresh_with_hip3(&self, hip3_dexes: &[String]) -> Result<()> {
        let client = HttpClient::default();
        self.refresh_with_client(&client).await?;
        for dex in hip3_dexes {
            if let Err(err) = self.register_hip3_dex(&client, dex).await {
                tracing::warn!(
                    dex = %dex,
                    ?err,
                    "failed to register hip3 dex — its assets will not be signable"
                );
            }
        }
        Ok(())
    }

    pub(crate) async fn refresh_with_client(&self, client: &HttpClient) -> Result<()> {
        let (perp, spot) = tokio::try_join!(client.perp_meta(), client.spot_meta())?;
        let table = Self::from_metas(&perp, &spot);
        *self.inner.write().expect("asset index lock poisoned") = table;
        Ok(())
    }

    /// Register every asset of a HIP-3 builder-deployed dex into the index.
    ///
    /// The Hyperliquid meta endpoint returns names for HIP-3 assets
    /// pre-qualified as `dex:coin` (e.g. `xyz:XYZ100`), so we insert
    /// uppercase/lowercase aliases of that form directly. We also register a
    /// bare-coin alias (`XYZ100`) so strategies can address the market
    /// without knowing the dex — but only via `or_insert` so a HIP-3 ticker
    /// never shadows a canonical Hyperliquid perp (e.g. `BTC`).
    pub(crate) async fn register_hip3_dex(&self, client: &HttpClient, dex: &str) -> Result<()> {
        let perp_dex_index = client.hip3_perp_dex_index(dex).await?;
        let meta = client.perp_meta_for_dex(dex).await?;

        let mut guard = self.inner.write().expect("asset index lock poisoned");
        for (idx, entry) in meta.universe.iter().enumerate() {
            let id = hip3_asset_id(perp_dex_index, idx as u32);
            insert_aliases(&mut guard, entry.name.as_str(), id);

            // Bare-coin alias — the part after the last `:`. Only claim it
            // if nothing else holds it.
            if let Some(bare) = entry.name.as_str().rsplit(':').next() {
                if bare != entry.name.as_str() {
                    guard.entry(Symbol::from(bare)).or_insert(id);
                }
            }
        }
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

    /// Insert HIP-4 outcome aliases and remember them under `outcome_id` so a
    /// later [`Self::remove_outcome_aliases`] can drop exactly the same keys.
    /// Existing entries are not overwritten — same `or_insert` semantics as
    /// the perp/spot path, so a HIP-4 alias never shadows a canonical ticker.
    pub(crate) fn insert_outcome_aliases(&self, outcome_id: u32, aliases: &[(Symbol, u32)]) {
        use std::collections::hash_map::Entry;
        let mut table = self.inner.write().expect("asset index lock poisoned");
        let mut outcomes = self.outcomes.write().expect("outcomes lock poisoned");
        let bucket = outcomes.entry(outcome_id).or_default();
        for (alias, id) in aliases {
            // why: only record the symbol in our bookkeeping if we actually
            // claimed it — otherwise a future disable could yank an alias
            // that belongs to a canonical perp / spot market.
            if let Entry::Vacant(slot) = table.entry(alias.clone()) {
                slot.insert(*id);
                bucket.push(alias.clone());
            }
        }
    }

    /// Remove every alias previously registered for `outcome_id`. The outcome
    /// bookkeeping entry itself is also cleared so a subsequent enable starts
    /// fresh. No-op if the outcome wasn't enabled.
    pub fn remove_outcome_aliases(&self, outcome_id: u32) {
        let mut outcomes = self.outcomes.write().expect("outcomes lock poisoned");
        let Some(aliases) = outcomes.remove(&outcome_id) else {
            return;
        };
        let mut table = self.inner.write().expect("asset index lock poisoned");
        for alias in aliases {
            table.remove(&alias);
        }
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
    use crate::http::{
        HttpClient, PerpUniverseEntry, SpotMetaResponse, SpotToken, SpotUniverseEntry,
    };

    #[test]
    fn hip3_asset_id_formula_matches_docs_example() {
        // From the docs: `test:ABC` on testnet with perp_dex_index = 1 and
        // index_in_meta = 0 resolves to asset id 110_000.
        assert_eq!(hip3_asset_id(1, 0), 110_000);
        assert_eq!(hip3_asset_id(2, 3), 120_003);
    }

    /// Live registration of a HIP-3 dex into the asset index. Configure with
    /// `HYPERLIQUID_HIP3_DEX=<name>`; the test then round-trips each listed
    /// coin back through `resolve()` and compares against the explicit
    /// formula.
    #[tokio::test]
    #[ignore]
    async fn register_hip3_dex_live() {
        use std::env;
        let dex =
            env::var("HYPERLIQUID_HIP3_DEX").expect("set HYPERLIQUID_HIP3_DEX for this live test");
        let client = HttpClient::default();
        let index = HyperliquidAssetIndex::new();
        index.register_hip3_dex(&client, &dex).await.unwrap();

        let perp_dex_index = client.hip3_perp_dex_index(&dex).await.unwrap();
        let meta = client.perp_meta_for_dex(&dex).await.unwrap();
        for (i, entry) in meta.universe.iter().enumerate() {
            let qualified = Symbol::from(format!("{dex}:{}", entry.name).as_str());
            let expected = hip3_asset_id(perp_dex_index, i as u32);
            let got = index.resolve(&qualified).unwrap();
            assert_eq!(got, expected, "mismatch for {qualified}");
        }
    }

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
