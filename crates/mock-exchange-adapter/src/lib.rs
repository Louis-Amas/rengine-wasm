//! Rengine adapter for the in-process `mock-exchange`.
//!
//! Strategies that want to test against `mock-exchange` through rengine's
//! standard traits (`PublicExchangeReader`, `ExchangePrivateReader`,
//! `ExchangeExecution`) instantiate [`MockExchangeAdapter`], register the
//! resulting executor with `ExecutionExchanges`, and let the adapter forward
//! the WebSocket stream into the shared `ChangesTx`.

pub mod adapter;
pub mod conversions;
pub mod live_source;

pub use adapter::{
    MockExchangeAdapter, MockExchangeBoundExecutor, MockExchangeExecutor,
    MockExchangePrivateReader, MockExchangePublicReader, SubscriptionSpec,
};
pub use live_source::HyperliquidLiveSource;

use anyhow::Result;
use mock_exchange::client::ExchangeClient;
use rengine_types::{Instrument, InstrumentDetails, MappingInner, Symbol, Venue};
use std::collections::HashMap;

use crate::conversions::market_type_from_mock;

/// Discover the default mapping by asking a running `mock-exchange` for its
/// current markets. Each `base/quote-market_type` market becomes an
/// instrument keyed by its canonical rengine string (e.g. `eth/usdc-spot`)
/// with the same base/quote carried through verbatim — the mock preserves
/// whatever casing the caller seeded, so rengine keys match the mock's
/// internal keys exactly.
pub async fn discover_mapping(http_base_url: &str, venue: Venue) -> Result<MappingInner> {
    let client = ExchangeClient::new(http_base_url.to_string());
    let markets = client.list_markets().await?;

    let mut instruments: HashMap<Instrument, InstrumentDetails> = HashMap::new();
    let mut tokens: HashMap<Symbol, Symbol> = HashMap::new();

    for market in markets {
        let details = InstrumentDetails {
            base: Symbol::from(market.base.as_str()),
            quote: Symbol::from(market.quote.as_str()),
            market_type: market_type_from_mock(market.market_type),
        };
        // The mock returns markets addressed the same way rengine carries
        // them — "base/quote-marketType" via `InstrumentDetails::key()`.
        instruments.insert(details.key(), details.clone());
        tokens.insert(details.base.clone(), details.base.clone());
        tokens.insert(details.quote.clone(), details.quote.clone());
    }

    Ok(MappingInner::from_venue_parts(venue, instruments, tokens))
}
