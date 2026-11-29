pub mod config;
pub mod execution;
pub mod gamma;
pub mod private;
pub mod public;
pub mod ws;

use anyhow::Result;
pub use config::{PolymarketPrivateConfig, PolymarketPublicConfig};
use prediction_markets::mapping_and_metadata_from_outcomes;
pub use private::PolymarketPrivate;
pub use public::PolymarketPublic;
use rengine_types::{db::MarketMetadataDb, MappingInner, Venue};
use std::collections::HashSet;


pub async fn discover_mapping(
    venue: Venue,
    cfg: &PolymarketPublicConfig,
) -> Result<(MappingInner, Vec<MarketMetadataDb>)> {
    let client = gamma::GammaClient::new(cfg.gamma_base_url.clone());
    let mut outcomes = client.discover_outcomes(cfg.max_markets).await?;


    if !cfg.pinned_condition_ids.is_empty() {
        let already: HashSet<&str> = outcomes.iter().map(|o| o.condition_id.0.as_str()).collect();
        let missing: Vec<String> = cfg
            .pinned_condition_ids
            .iter()
            .filter(|id| !already.contains(id.as_str()))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let extra = client.fetch_by_condition_ids(&missing).await?;
            outcomes.extend(extra);
        }
    }

    Ok(mapping_and_metadata_from_outcomes(venue, &outcomes))
}
