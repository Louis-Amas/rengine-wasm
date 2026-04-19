//! Mapping fixtures for integration tests.
//!
//! The adapter emits `InstrumentDetails::key()` ("base/quote-mt") as the
//! instrument on incoming frames, and the engine then re-maps that through
//! `map_instrument`. Fixtures below build the mapping *programmatically*
//! rather than through TOML — mirroring what real exchange auto-discovery
//! does — so they double as reference implementations.

use rengine_types::{Instrument, InstrumentDetails, MappingInner, MarketType, Symbol, Venue};
use std::collections::HashMap;

fn single_venue(
    venue: &str,
    entries: Vec<(&str, &str, &str, MarketType)>,
) -> MappingInner {
    let venue = Venue::from(venue);
    let mut instruments: HashMap<Instrument, InstrumentDetails> = HashMap::new();
    let mut tokens: HashMap<Symbol, Symbol> = HashMap::new();

    for (native, base, quote, market_type) in entries {
        let details = InstrumentDetails {
            base: Symbol::from(base),
            quote: Symbol::from(quote),
            market_type,
        };
        instruments.insert(Instrument::from(native), details.clone());
        tokens.insert(details.base.clone(), details.base.clone());
        tokens.insert(details.quote.clone(), details.quote.clone());
    }

    let mut inner = MappingInner::from_venue_parts(venue, instruments, tokens);
    inner.backfill_token_aliases();
    inner
}

/// Default mapping used by strategy tests: venue `hyperliquid`, eth/usdc spot
/// and perp markets. The strategies hard-code this venue + pair.
pub fn eth_usdc_mapping_inner() -> MappingInner {
    single_venue(
        "hyperliquid",
        vec![
            ("eth/usdc-spot", "eth", "usdc", MarketType::Spot),
            ("eth/usdc-perp", "eth", "usdc", MarketType::Perp),
        ],
    )
}

/// Adapter-level tests use a generic `mock` venue with BTC-USD spot and
/// ETH-USDC perp — unrelated to any strategy's hard-coded venue name.
pub fn mock_mapping_inner() -> MappingInner {
    single_venue(
        "mock",
        vec![
            ("BTC/USD-spot", "BTC", "USD", MarketType::Spot),
            ("ETH/USDC-perp", "ETH", "USDC", MarketType::Perp),
        ],
    )
}
