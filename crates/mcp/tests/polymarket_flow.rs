//! Integration coverage for the polymarket-facing MCP tools
//! (`search_polymarket_markets` and `discover_and_enable_polymarket_markets`).
//!
//! The MCP tools are thin wrappers over `GammaClient` plus
//! `prediction_markets::mapping_and_metadata_from_outcomes` and (for
//! discover-and-enable) `VenueConfigurator::extend_and_enable`. These tests
//! exercise everything up to the engine mutation step — standing up a real
//! `VenueConfigurator` requires the full engine (`DuckDB` store, public
//! readers), which is out of scope for an integration test of the discovery
//! pipeline.
//!
//! Both tests hit the live Polymarket Gamma catalogue. The
//! `discover_and_enable_polymarket_markets` test is `#[ignore]` because the
//! tool both discovers AND enables — the enable half mutates engine state
//! and needs a live engine to be exercised end-to-end. Run it manually with:
//!   `cargo test -p rengine-mcp --test polymarket_flow -- --ignored`

use polymarket::{config::DEFAULT_GAMMA_BASE_URL, gamma::GammaClient};
use prediction_markets::mapping_and_metadata_from_outcomes;
use rengine_types::{db::MarketSelectionDb, MarketType, Venue};
use std::slice;

#[tokio::test]
async fn search_polymarket_markets_live() {
    let client = GammaClient::new(DEFAULT_GAMMA_BASE_URL.to_string());
    let outcomes = client
        .search_outcomes("trump", 10)
        .await
        .expect("gamma search");

    assert!(
        !outcomes.is_empty(),
        "expected at least one outcome for query 'trump'"
    );
    for o in &outcomes {
        assert!(!o.condition_id.0.is_empty(), "blank condition_id");
        assert!(!o.token_id.0.is_empty(), "blank token_id");
        assert!(!o.instrument.as_str().is_empty(), "blank instrument");
    }
    assert!(outcomes.len() <= 10, "limit not respected");
}

/// Mirrors `discover_and_enable_polymarket_markets` up to (but not including)
/// the `VenueConfigurator::extend_and_enable` call: pulls a fresh outcome via
/// `search_outcomes`, re-fetches it by `condition_id`, and runs the same
/// mapping conversion the MCP handler uses to produce
/// `(MappingInner, Vec<MarketMetadataDb>)` + the `MarketSelectionDb` rows
/// that would be persisted.
///
/// `#[ignore]` because the tool both **discovers** (live HTTP) and **enables**
/// (mutates the running engine). The enable step is exercised by engine-level
/// tests; here we only verify the discover/transform half is wired up
/// correctly.
#[tokio::test]
#[ignore = "hits live Polymarket Gamma API; enable step requires a running engine"]
async fn discover_and_enable_polymarket_markets_live() {
    let client = GammaClient::new(DEFAULT_GAMMA_BASE_URL.to_string());

    let seed = client
        .search_outcomes("election", 5)
        .await
        .expect("gamma search");
    let condition_id = seed
        .first()
        .map(|o| o.condition_id.0.to_string())
        .expect("search returned no outcomes to seed discover");

    let outcomes = client
        .fetch_by_condition_ids(slice::from_ref(&condition_id))
        .await
        .expect("gamma fetch_by_condition_ids");
    assert!(
        !outcomes.is_empty(),
        "fetch_by_condition_ids returned no markets for {condition_id}"
    );
    assert!(
        outcomes
            .iter()
            .all(|o| o.condition_id.0.as_str() == condition_id),
        "fetch returned outcomes for unrelated condition_ids"
    );

    let venue: Venue = "polymarket".into();
    let (_fragment, metadata) = mapping_and_metadata_from_outcomes(venue.clone(), &outcomes);
    assert_eq!(
        metadata.len(),
        outcomes.len(),
        "one metadata row per outcome"
    );
    assert!(metadata.iter().all(|m| m.venue == venue));
    assert!(metadata
        .iter()
        .all(|m| m.market_type == MarketType::Prediction));

    let markets_to_enable: Vec<MarketSelectionDb> = outcomes
        .iter()
        .map(|o| MarketSelectionDb {
            venue: venue.clone(),
            instrument: o.instrument.clone(),
            market_type: MarketType::Prediction,
        })
        .collect();
    assert_eq!(markets_to_enable.len(), outcomes.len());
}
