//! Small seeding helpers built on the `place_limit!` macro so test call-sites
//! stay compact.

use anyhow::Result;
use mock_exchange::{client::ExchangeClient, place_limit, types::Market as MockMarket};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

pub const MAKER: &str = "maker";

/// Fund the `maker` and post a 1-lot buy at `bid` and a 1-lot sell at `ask`.
/// Returns `(bid_id, ask_id)` so tests can cancel them individually later.
pub async fn seed_two_sided_book(
    client: &ExchangeClient,
    market: MockMarket,
    base: &str,
    quote: &str,
    bid: Decimal,
    ask: Decimal,
) -> Result<(u64, u64)> {
    client
        .set_balance(quote, MAKER, dec!(1_000_000_000))
        .await?;
    client.set_balance(base, MAKER, dec!(1_000)).await?;
    let bid_id = place_limit!(client, market.clone(), Buy, MAKER, bid, dec!(1)).await?;
    let ask_id = place_limit!(client, market, Sell, MAKER, ask, dec!(1)).await?;
    Ok((bid_id, ask_id))
}
