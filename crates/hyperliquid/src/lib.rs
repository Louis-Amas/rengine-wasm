pub use assets::{HyperliquidAssetIndex, OUTCOME_ID_OFFSET, SPOT_ID_OFFSET};
pub use execution::HyperLiquidPerp;
pub use http::{HttpClient, MAINNET_URL, TESTNET_URL};
pub use outcomes::{
    disable_outcome, enable_outcome, list_outcomes, register_outcome, OutcomeEntry,
    OutcomeMetaResponse, OutcomeSideSpec,
};
pub use ws_hub::HyperliquidWsHub;

pub mod assets;
pub(crate) mod execution;
pub(crate) mod http;
pub mod hyperliquid;
pub mod outcomes;
pub mod private;
pub mod public;
pub(crate) mod types;
pub(crate) mod ws;
pub mod ws_hub;

use anyhow::Result;
use rengine_types::{Instrument, InstrumentDetails, MappingInner, MarketType, Symbol, Venue};
use std::collections::HashMap;

/// Fetch Hyperliquid `meta` + `spotMeta` and produce both:
/// - a [`MappingInner`] populated for `venue` (instrument keys are the
///   venue-native coin name, `InstrumentDetails` have lowercased base/quote),
/// - a [`HyperliquidAssetIndex`] ready for signed-order execution.
///
/// Spot entries named like `@151` (unnamed retail pairs) are included only
/// in the asset index, not the instrument mapping — strategies can't
/// sensibly trade them without human-readable tickers.
///
/// `hip3_dexes` names any HIP-3 builder-deployed perp dexes the caller
/// wants enabled at startup. Each listed dex is fetched and its markets
/// (keyed as `dex:coin`) are added to the mapping and asset index. A
/// failing dex is logged and skipped so one bad name doesn't break the
/// whole venue.
pub async fn discover_mapping(
    venue: Venue,
    hip3_dexes: &[String],
) -> Result<(MappingInner, HyperliquidAssetIndex)> {
    let client = http::HttpClient::default();
    let (perp, spot) = tokio::try_join!(client.perp_meta(), client.spot_meta())?;

    let mut instruments: HashMap<Instrument, InstrumentDetails> = HashMap::new();
    let mut tokens: HashMap<Symbol, Symbol> = HashMap::new();

    // Hyperliquid perps are USDC-margined but `meta.universe` only carries
    // the base name. Pick `usdc` so the rengine-standard key
    // `InstrumentDetails::key()` comes out as `eth/usdc-perp`, matching
    // what strategies and balance endpoints already use.
    for entry in &perp.universe {
        let name = entry.name.as_str();
        let base = name.to_lowercase();
        let quote = "usdc";
        instruments.insert(
            Instrument::from(name),
            InstrumentDetails {
                base: Symbol::from(base.as_str()),
                quote: Symbol::from(quote),
                market_type: MarketType::Perp,
            },
        );
        tokens.insert(Symbol::from(name), Symbol::from(base.as_str()));
    }

    let tokens_by_index: HashMap<u32, &http::SpotToken> =
        spot.tokens.iter().map(|t| (t.index, t)).collect();

    for market in &spot.universe {
        let Some(&base_idx) = market.tokens.first() else {
            continue;
        };
        let Some(&quote_idx) = market.tokens.get(1) else {
            continue;
        };
        let Some(base_tok) = tokens_by_index.get(&base_idx) else {
            continue;
        };
        let Some(quote_tok) = tokens_by_index.get(&quote_idx) else {
            continue;
        };
        let base = base_tok.name.to_lowercase();
        let quote = quote_tok.name.to_lowercase();

        // Key the instrument by exactly what Hyperliquid returns. Using
        // two keys for the same pair (e.g. `@151` + `ueth/usdc`) would
        // double-subscribe in the public reader *and* make reverse-lookup
        // from `InstrumentDetails::key()` nondeterministic — the user's
        // config can still override the native key if they want a
        // prettier in-engine form.
        let native = Instrument::from(market.name.as_str());
        let details = InstrumentDetails {
            base: Symbol::from(base.as_str()),
            quote: Symbol::from(quote.as_str()),
            market_type: MarketType::Spot,
        };
        instruments.insert(native, details);

        tokens.insert(
            Symbol::from(base_tok.name.as_str()),
            Symbol::from(base.as_str()),
        );
        tokens.insert(
            Symbol::from(quote_tok.name.as_str()),
            Symbol::from(quote.as_str()),
        );
    }

    let asset_index = HyperliquidAssetIndex::new();
    {
        let table = HyperliquidAssetIndex::from_metas(&perp, &spot);
        *asset_index.inner_write() = table;
    }

    // Fold HIP-3 dexes into both the instrument mapping and the asset index.
    // A per-dex failure logs and skips — a bad dex name must not sink the
    // canonical venue setup.
    for dex in hip3_dexes {
        match client.perp_meta_for_dex(dex).await {
            Ok(meta) => {
                for entry in &meta.universe {
                    // The meta endpoint returns pre-qualified names like
                    // `xyz:XYZ100`; use them verbatim as the instrument key.
                    let coin = entry.name.as_str();
                    // Base ticker: strip the dex prefix if present.
                    let base = coin.rsplit(':').next().unwrap_or(coin).to_lowercase();
                    instruments.insert(
                        Instrument::from(coin),
                        InstrumentDetails {
                            base: Symbol::from(base.as_str()),
                            quote: Symbol::from("usdc"),
                            market_type: MarketType::Perp,
                        },
                    );
                }
                if let Err(err) = asset_index.register_hip3_dex(&client, dex).await {
                    tracing::warn!(dex = %dex, ?err, "failed to register hip3 asset index");
                }
            }
            Err(err) => tracing::warn!(dex = %dex, ?err, "skipping hip3 dex — meta fetch failed"),
        }
    }

    let mapping = MappingInner::from_venue_parts(venue, instruments, tokens);
    Ok((mapping, asset_index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn discover_mapping_covers_btc_eth_and_purr_usdc() {
        let venue: Venue = "hyperliquid".into();
        let (mapping, index) = discover_mapping(venue.clone(), &[])
            .await
            .expect("discover_mapping succeeds against live Hyperliquid");

        let instruments = mapping
            .instrument_mapping()
            .get(&venue)
            .expect("venue populated");

        let btc = instruments
            .get(&Instrument::from("BTC"))
            .expect("BTC perp discovered");
        assert_eq!(btc.base.as_str(), "btc");
        assert_eq!(btc.quote.as_str(), "usdc");
        assert_eq!(btc.market_type, MarketType::Perp);

        let purr = instruments
            .get(&Instrument::from("PURR/USDC"))
            .expect("PURR/USDC spot discovered");
        assert_eq!(purr.base.as_str(), "purr");
        assert_eq!(purr.quote.as_str(), "usdc");
        assert_eq!(purr.market_type, MarketType::Spot);

        // The asset index should resolve every common spelling.
        assert!(index.resolve(&Symbol::from("BTC")).is_ok());
        assert!(index.resolve(&Symbol::from("btc")).is_ok());
        assert!(index.resolve(&Symbol::from("@0")).is_ok());
        assert!(index.resolve(&Symbol::from("PURR/USDC")).is_ok());
    }
}
