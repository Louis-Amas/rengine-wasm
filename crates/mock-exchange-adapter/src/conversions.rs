//! Conversions between mock-exchange's wire types and rengine's domain types.

use anyhow::{anyhow, Result};
use mock_exchange::types::{
    self as me, Market as MockMarket, OrderType as MockOrderType, Side as MockSide,
    TimeInForce as MockTif,
};
use rengine_types::{
    InstrumentDetails, Mapping, MarketType, OrderInfo, OrderType, Side, TimeInForce, Venue,
};

pub const fn side_to_mock(side: Side) -> MockSide {
    match side {
        Side::Bid => MockSide::Buy,
        Side::Ask => MockSide::Sell,
    }
}

pub const fn side_from_mock(side: MockSide) -> Side {
    match side {
        MockSide::Buy => Side::Bid,
        MockSide::Sell => Side::Ask,
    }
}

pub const fn tif_to_mock(tif: &TimeInForce) -> MockTif {
    match tif {
        TimeInForce::PostOnly => MockTif::PostOnly,
        TimeInForce::ReduceOnly => MockTif::ReduceOnly,
        TimeInForce::ImmediateOrCancel => MockTif::Ioc,
        TimeInForce::GoodUntilCancelled | TimeInForce::Unknown => MockTif::Gtc,
    }
}

pub const fn tif_from_mock(tif: MockTif) -> TimeInForce {
    match tif {
        MockTif::Gtc => TimeInForce::GoodUntilCancelled,
        MockTif::Ioc => TimeInForce::ImmediateOrCancel,
        MockTif::PostOnly => TimeInForce::PostOnly,
        MockTif::ReduceOnly => TimeInForce::ReduceOnly,
    }
}

pub const fn order_type_to_mock(info: &OrderInfo) -> MockOrderType {
    match info.order_type {
        OrderType::Market if matches!(info.tif, TimeInForce::ReduceOnly) => {
            MockOrderType::ReduceOnlyMarket
        }
        OrderType::Market => MockOrderType::Market,
        _ => MockOrderType::Limit {
            price: info.price,
            tif: tif_to_mock(&info.tif),
        },
    }
}

pub const fn market_type_to_mock(mt: MarketType) -> me::MarketType {
    match mt {
        MarketType::Spot => me::MarketType::Spot,
        MarketType::Perp => me::MarketType::Perp,
        // Mock exchange only models spot+perp; prediction markets never
        // reach this adapter. Panic rather than silently coercing.
        MarketType::Prediction => panic!("mock exchange does not support prediction markets"),
    }
}

pub const fn market_type_from_mock(mt: me::MarketType) -> MarketType {
    match mt {
        me::MarketType::Spot => MarketType::Spot,
        me::MarketType::Perp => MarketType::Perp,
    }
}

/// Build the mock-exchange `Market` for a given rengine `InstrumentDetails`.
/// Symbol case is preserved so that `InstrumentDetails::key()` round-trips
/// through `Market::to_string()` back to the rengine key — the adapter's WS
/// pump relies on this for reverse-mapping incoming coin strings.
pub fn mock_market_from_details(details: &InstrumentDetails) -> MockMarket {
    MockMarket {
        base: details.base.as_str().to_string(),
        quote: details.quote.as_str().to_string(),
        market_type: market_type_to_mock(details.market_type),
    }
}

/// Resolve a rengine venue+instrument pair into a mock-exchange market.
pub fn resolve_mock_market(
    mapping: &Mapping,
    venue: &Venue,
    instrument: &rengine_types::Instrument,
) -> Result<(InstrumentDetails, MockMarket)> {
    let details = mapping
        .map_instrument(venue, instrument)
        .map_err(|e| anyhow!("map_instrument({venue}, {instrument}) failed: {e}"))?;
    let market = mock_market_from_details(&details);
    Ok((details, market))
}
