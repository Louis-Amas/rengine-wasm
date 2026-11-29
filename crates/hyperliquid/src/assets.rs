use crate::http::{HttpClient, PerpMetaResponse, SpotMetaResponse, SpotToken};
use anyhow::{anyhow, Result};
use rengine_types::Symbol;
use std::{
    collections::HashMap,
    sync::{Arc, RwLock, RwLockWriteGuard},
};


pub const SPOT_ID_OFFSET: u32 = 10_000;


pub const HIP3_ID_OFFSET: u32 = 100_000;
pub const HIP3_DEX_STRIDE: u32 = 10_000;


pub const fn hip3_asset_id(perp_dex_index: u32, index_in_meta: u32) -> u32 {
    HIP3_ID_OFFSET + perp_dex_index * HIP3_DEX_STRIDE + index_in_meta
}


#[derive(Clone, Default, Debug)]
pub struct HyperliquidAssetIndex {
    inner: Arc<RwLock<HashMap<Symbol, u32>>>,
}

impl HyperliquidAssetIndex {
    pub fn new() -> Self {
        Self::default()
    }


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

            table
                .entry(Symbol::from(format!("@{}", market.index).as_str()))
                .or_insert(id);
            insert_aliases(&mut table, market.name.as_str(), id);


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


    pub async fn refresh(&self) -> Result<()> {
        let client = HttpClient::default();
        self.refresh_with_client(&client).await
    }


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


    pub(crate) async fn register_hip3_dex(&self, client: &HttpClient, dex: &str) -> Result<()> {
        let perp_dex_index = client.hip3_perp_dex_index(dex).await?;
        let meta = client.perp_meta_for_dex(dex).await?;

        let mut guard = self.inner.write().expect("asset index lock poisoned");
        for (idx, entry) in meta.universe.iter().enumerate() {
            let id = hip3_asset_id(perp_dex_index, idx as u32);
            insert_aliases(&mut guard, entry.name.as_str(), id);


            if let Some(bare) = entry.name.as_str().rsplit(':').next() {
                if bare != entry.name.as_str() {
                    guard.entry(Symbol::from(bare)).or_insert(id);
                }
            }
        }
        Ok(())
    }


    pub fn resolve(&self, asset: &Symbol) -> Result<u32> {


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
