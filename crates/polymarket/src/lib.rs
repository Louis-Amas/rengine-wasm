//! Polymarket adapter.
//!
//! Polymarket exposes two public APIs we care about:
//!
//! * **Gamma API** (`https://gamma-api.polymarket.com`) — the catalogue. Used
//!   at startup to discover active markets, their YES/NO token ids, expiry,
//!   and summary stats (volume / liquidity).
//! * **CLOB API** (`https://clob.polymarket.com`) — the live orderbook and
//!   trade endpoints. We use it for per-instrument book snapshots and, on the
//!   execution side, for signed order submission.
//!
//! Prediction-market execution uses the CLOB EIP-712 order struct. The
//! signing path lives in [`execution`]; the public side here only needs
//! an unauthenticated reqwest client.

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

/// Fetch every active Polymarket market from the Gamma API and convert it
/// into a [`MappingInner`] fragment + the matching metadata rows. Called by
/// the engine's config loader when no mapping is pre-declared for the
/// Polymarket venue.
///
/// The Gamma response is paginated; we currently pull the first page of
/// "active, non-closed" markets which is plenty for a trader that's going
/// to down-select anyway. Strategies/policies that want the long tail can
/// refresh from the reader's `fetch_market_metadata` on their own cadence.
pub async fn discover_mapping(
    venue: Venue,
    cfg: &PolymarketPublicConfig,
) -> Result<(MappingInner, Vec<MarketMetadataDb>)> {
    let client = gamma::GammaClient::new(cfg.gamma_base_url.clone());
    let mut outcomes = client.discover_outcomes(cfg.max_markets).await?;

    // Merge in any markets the user pinned at runtime so they survive
    // engine restart. Dedupe against the top-N fetch (a pinned id might
    // already be in there if it's high-volume now).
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
