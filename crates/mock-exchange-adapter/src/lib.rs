pub mod adapter;
pub mod conversions;
pub mod live_source;

use crate::conversions::market_type_from_mock;
pub use adapter::{
    FeedState, MockExchangeAdapter, MockExchangeBoundExecutor, MockExchangeExecutor,
    MockExchangePrivateReader, MockExchangePublicReader, SubscriptionSpec,
};
use anyhow::Result;
pub use live_source::HyperliquidLiveSource;
use mock_exchange::client::ExchangeClient;
use rengine_types::{Instrument, InstrumentDetails, MappingInner, Symbol, Venue};
use std::{collections::HashMap, io, time::Duration};
use tokio::time::sleep;


fn is_connection_refused(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|io_err| io_err.kind() == io::ErrorKind::ConnectionRefused)
    })
}


pub async fn discover_mapping(http_base_url: &str, venue: Venue) -> Result<MappingInner> {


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

                        return Err(err);
                    }
                    if attempt > delays_ms.len() {


                        return Err(err);
                    }
                    let delay = delays_ms[attempt - 1];
                    tracing::warn!(
                        attempt,
                        delay_ms = delay,
                        url = %http_base_url,
                        "mock-exchange list_markets ECONNREFUSED; retrying"
                    );
                    sleep(Duration::from_millis(delay)).await;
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


        instruments.insert(details.key(), details.clone());
        tokens.insert(details.base.clone(), details.base.clone());
        tokens.insert(details.quote.clone(), details.quote.clone());
    }

    Ok(MappingInner::from_venue_parts(venue, instruments, tokens))
}
