pub use assets::{HyperliquidAssetIndex, SPOT_ID_OFFSET};
pub use execution::HyperLiquidPerp;
pub use ws_hub::HyperliquidWsHub;

pub mod assets;
pub(crate) mod execution;
pub(crate) mod http;
pub mod hyperliquid;
pub mod private;
pub mod public;
pub(crate) mod types;
pub(crate) mod ws;
pub mod ws_hub;

use anyhow::Result;
use rengine_types::{Instrument, InstrumentDetails, MappingInner, MarketType, Symbol, Venue};
use std::collections::HashMap;


pub async fn discover_mapping(
    venue: Venue,
    hip3_dexes: &[String],
) -> Result<(MappingInner, HyperliquidAssetIndex)> {
    let client = http::HttpClient::default();
    let (perp, spot) = tokio::try_join!(client.perp_meta(), client.spot_meta())?;

    let mut instruments: HashMap<Instrument, InstrumentDetails> = HashMap::new();
    let mut tokens: HashMap<Symbol, Symbol> = HashMap::new();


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


    for dex in hip3_dexes {
        match client.perp_meta_for_dex(dex).await {
            Ok(meta) => {
                for entry in &meta.universe {


                    let coin = entry.name.as_str();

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
