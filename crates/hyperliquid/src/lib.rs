pub use assets::{HyperliquidAssetIndex, SPOT_ID_OFFSET};
pub use execution::HyperLiquidPerp;

pub mod assets;
pub(crate) mod execution;
pub(crate) mod http;
pub mod hyperliquid;
pub mod private;
pub mod public;
pub(crate) mod types;
pub(crate) mod ws;

use anyhow::Result;
use rengine_types::{
    Instrument, InstrumentDetails, MappingInner, MarketType, Symbol, Venue,
};
use std::collections::HashMap;

/// Fetch Hyperliquid `meta` + `spotMeta` and produce both:
/// - a [`MappingInner`] populated for `venue` (instrument keys are the
///   venue-native coin name, `InstrumentDetails` have lowercased base/quote),
/// - a [`HyperliquidAssetIndex`] ready for signed-order execution.
///
/// Spot entries named like `@151` (unnamed retail pairs) are included only
/// in the asset index, not the instrument mapping — strategies can't
/// sensibly trade them without human-readable tickers.
pub async fn discover_mapping(venue: Venue) -> Result<(MappingInner, HyperliquidAssetIndex)> {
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

        // Hyperliquid exposes most spot pairs under an `@N` pseudo-name —
        // only `PURR/USDC` and a few others have human-readable tickers.
        // Key the instrument by whichever the exchange gave us so that
        // signed orders, WS subscriptions and `l2_snapshot` calls all line
        // up, but also register a `base/quote` alias so configs can refer
        // to the pair in a readable way.
        let native = Instrument::from(market.name.as_str());
        let details = InstrumentDetails {
            base: Symbol::from(base.as_str()),
            quote: Symbol::from(quote.as_str()),
            market_type: MarketType::Spot,
        };
        instruments.insert(native, details.clone());

        if market.name.starts_with('@') {
            let alias = format!("{base}/{quote}");
            instruments
                .entry(Instrument::from(alias.as_str()))
                .or_insert(details);
        }

        tokens.insert(Symbol::from(base_tok.name.as_str()), Symbol::from(base.as_str()));
        tokens.insert(Symbol::from(quote_tok.name.as_str()), Symbol::from(quote.as_str()));
    }

    let asset_index = HyperliquidAssetIndex::new();
    {
        let table = HyperliquidAssetIndex::from_metas(&perp, &spot);
        *asset_index.inner_write() = table;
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
        let (mapping, index) = discover_mapping(venue.clone())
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
