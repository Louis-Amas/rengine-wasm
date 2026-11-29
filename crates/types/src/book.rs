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

/// L2 order book snapshot. `bids` are sorted best-first (highest price
/// first), `asks` are sorted best-first (lowest price first). Each vector
/// is already trimmed to the venue's configured maximum depth.
///
/// `sequence` is a monotonically increasing publisher-side counter,
/// useful for backtesting replays and dedup. `received_at_ms` is the UTC
/// ms timestamp at which the publisher built this snapshot.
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

    /// Average fill price induced by sweeping `size` against the book on
    /// the given `side`. Returns `None` if the book is empty or the book
    /// does not hold enough resting size to fill the request.
    ///
    /// Convention: `Side::Bid` sweeps asks (the caller is buying),
    /// `Side::Ask` sweeps bids (the caller is selling).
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

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn sample_book() -> OrderBook {
        OrderBook {
            bids: vec![
                Level {
                    price: dec!(100),
                    size: dec!(2),
                },
                Level {
                    price: dec!(99),
                    size: dec!(5),
                },
            ],
            asks: vec![
                Level {
                    price: dec!(101),
                    size: dec!(1),
                },
                Level {
                    price: dec!(102),
                    size: dec!(4),
                },
            ],
            sequence: 1,
            received_at_ms: 0,
        }
    }

    #[test]
    fn induced_price_walks_asks_on_bid_side() {
        let book = sample_book();
        // Buy 3: takes 1 @ 101 + 2 @ 102 => (101 + 204) / 3 = 305/3.
        let vwap = book.induced_price(Side::Bid, dec!(3)).unwrap();
        assert_eq!(vwap, dec!(305) / dec!(3));
    }

    #[test]
    fn induced_price_walks_bids_on_ask_side() {
        let book = sample_book();
        // Sell 4: takes 2 @ 100 + 2 @ 99 => (200 + 198) / 4 = 99.5.
        let vwap = book.induced_price(Side::Ask, dec!(4)).unwrap();
        assert_eq!(vwap, dec!(99.5));
    }

    #[test]
    fn induced_price_returns_none_if_book_too_thin() {
        let book = sample_book();
        assert!(book.induced_price(Side::Bid, dec!(100)).is_none());
        assert!(book.induced_price(Side::Ask, dec!(0)).is_none());
    }
}
