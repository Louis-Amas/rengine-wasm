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

use crate::conversions::market_type_from_mock;
pub use adapter::{
    MockExchangeAdapter, MockExchangeBoundExecutor, MockExchangeExecutor,
    MockExchangePrivateReader, MockExchangePublicReader, SubscriptionSpec,
};
use anyhow::Result;
pub use live_source::HyperliquidLiveSource;
use mock_exchange::client::ExchangeClient;
use rengine_types::{Instrument, InstrumentDetails, MappingInner, Symbol, Venue};
use std::collections::HashMap;

/// Discover the default mapping by asking a running `mock-exchange` for its
/// current markets. Each `base/quote-market_type` market becomes an
/// instrument keyed by its canonical rengine string (e.g. `eth/usdc-spot`)
/// with the same base/quote carried through verbatim — the mock preserves
/// whatever casing the caller seeded, so rengine keys match the mock's
/// internal keys exactly.
/// Walk the error chain looking for an io::Error whose kind is
/// `ConnectionRefused` — the canonical "peer isn't listening yet" signal
/// reqwest surfaces through hyper. We only retry on that; any other error
/// (4xx, 5xx, malformed JSON, timeouts, DNS, …) is surfaced immediately
/// so real failures don't disappear into a quiet backoff loop.
fn is_connection_refused(err: &anyhow::Error) -> bool {
    let mut cur: &(dyn std::error::Error + 'static) = err.as_ref();
    loop {
        if let Some(io_err) = cur.downcast_ref::<std::io::Error>() {
            return io_err.kind() == std::io::ErrorKind::ConnectionRefused;
        }
        match cur.source() {
            Some(next) => cur = next,
            None => return false,
        }
    }
}

pub async fn discover_mapping(http_base_url: &str, venue: Venue) -> Result<MappingInner> {
    // The mock-exchange and trader come up in parallel in compose. If the
    // trader wins the race, an immediate `list_markets()` returns
    // ECONNREFUSED and the venue ends up with an empty mapping — every
    // later WS subscribe then bails on `missing venue`. Retry a few
    // times with backoff so the trader survives its peer's slow boot.
    //
    // ONLY ConnectionRefused triggers the retry. Anything else (DNS
    // failure, 4xx/5xx with a body, JSON decode error, etc.) is a real
    // problem worth surfacing immediately.
    let client = ExchangeClient::new(http_base_url.to_string());
    let delays_ms: [u64; 6] = [250, 500, 1_000, 2_000, 4_000, 8_000];
    let markets = {
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match client.list_markets().await {
                Ok(m) => break m,
                Err(err) => {
                    if !is_connection_refused(&err) {
                        // Not the transient peer-not-ready case — bail.
                        return Err(err);
                    }
                    if attempt > delays_ms.len() {
                        // Genuinely ECONNREFUSED for the whole retry window
                        // — surface to caller so config-load logs see the
                        // venue stayed dark.
                        return Err(err);
                    }
                    let delay = delays_ms[attempt - 1];
                    tracing::warn!(
                        attempt,
                        delay_ms = delay,
                        url = %http_base_url,
                        "mock-exchange list_markets ECONNREFUSED; retrying"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
            }
        }
    };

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
