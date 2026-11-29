use rengine_types::{ClientOrderId, Decimal, OrderInfo, OrderType, Side, TimeInForce};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tif {
    Gtc,
    Ioc,
    PostOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderKind {
    Limit { price: Decimal, tif: Tif },
    Market { reference_price: Decimal },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderSpec {
    pub side: Side,
    pub size: Decimal,
    pub kind: OrderKind,
    pub reduce_only: bool,
    pub client_order_id: Option<ClientOrderId>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum OrderSpecError {
    UnknownTif,
    UnsupportedPegged,
    MarketPostOnly,
    NonPositiveSize,
    NonPositivePrice,
}

impl fmt::Display for OrderSpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTif => f.write_str("time-in-force unknown cannot be submitted"),
            Self::UnsupportedPegged => f.write_str("pegged orders are not supported"),
            Self::MarketPostOnly => f.write_str("market order cannot be post-only"),
            Self::NonPositiveSize => f.write_str("size must be positive"),
            Self::NonPositivePrice => f.write_str("price must be positive"),
        }
    }
}

impl std::error::Error for OrderSpecError {}

impl TryFrom<&OrderInfo> for OrderSpec {
    type Error = OrderSpecError;

    fn try_from(info: &OrderInfo) -> Result<Self, Self::Error> {
        if info.size <= Decimal::ZERO {
            return Err(OrderSpecError::NonPositiveSize);
        }
        if info.price <= Decimal::ZERO {
            return Err(OrderSpecError::NonPositivePrice);
        }
        let (tif, reduce_only) = match info.tif {
            TimeInForce::GoodUntilCancelled => (Tif::Gtc, false),
            TimeInForce::ImmediateOrCancel => (Tif::Ioc, false),
            TimeInForce::PostOnly => (Tif::PostOnly, false),
            TimeInForce::ReduceOnly => (Tif::Ioc, true),
            TimeInForce::Unknown => return Err(OrderSpecError::UnknownTif),
        };
        let kind = match info.order_type {
            OrderType::Limit => OrderKind::Limit {
                price: info.price,
                tif,
            },
            OrderType::Market => {
                if tif == Tif::PostOnly {
                    return Err(OrderSpecError::MarketPostOnly);
                }
                OrderKind::Market {
                    reference_price: info.price,
                }
            }
            OrderType::Pegged => return Err(OrderSpecError::UnsupportedPegged),
        };
        Ok(Self {
            side: info.side,
            size: info.size,
            kind,
            reduce_only,
            client_order_id: info.client_order_id.clone(),
        })
    }
}
