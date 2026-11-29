use crate::Side;
use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};

#[derive(
    Clone, BorshSerialize, BorshDeserialize, Debug, Serialize, Deserialize, PartialEq, Eq, Hash,
)]
pub struct Level {
    pub size: Decimal,
    pub price: Decimal,
}

#[derive(Clone, BorshSerialize, BorshDeserialize, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TopBookUpdate {
    pub top_ask: Level,
    pub top_bid: Level,
}

impl TopBookUpdate {
    pub fn mid(&self) -> Decimal {
        dec!(0.5) * (self.top_bid.price + self.top_ask.price)
    }
}


#[derive(Clone, BorshSerialize, BorshDeserialize, Debug, Default, Serialize, Deserialize)]
pub struct OrderBook {
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
    pub sequence: u64,
    pub received_at_ms: u64,
}

impl OrderBook {
    pub fn mid(&self) -> Option<Decimal> {
        let bid = self.bids.first()?;
        let ask = self.asks.first()?;
        Some(dec!(0.5) * (bid.price + ask.price))
    }


    pub fn induced_price(&self, side: Side, size: Decimal) -> Option<Decimal> {
        if size <= Decimal::ZERO {
            return None;
        }
        let levels: &[Level] = match side {
            Side::Bid => &self.asks,
            Side::Ask => &self.bids,
        };
        let mut remaining = size;
        let mut notional = Decimal::ZERO;
        for level in levels {
            if level.size <= Decimal::ZERO {
                continue;
            }
            let take = remaining.min(level.size);
            notional += take * level.price;
            remaining -= take;
            if remaining <= Decimal::ZERO {
                return Some(notional / size);
            }
        }
        None
    }
}
