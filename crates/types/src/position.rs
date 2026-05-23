//! Unified perp-position view exposed to strategies.
//!
//! Connectors (binance-perp, hyperliquid, mock-exchange-adapter) emit one of
//! these per [`crate::BookKey`] whenever the venue reports a position change.
//! The engine stores them in `State.positions`; an entry exists iff the user
//! has a non-zero open position (the engine deletes the entry on flat).
//!
//! Strategies read positions through `strategy_api::get_perp_position`, which
//! returns a fully-populated `PerpPosition` on hit and `PerpPosition::default()`
//! on miss — i.e. flat. All fields are [`rust_decimal::Decimal`] (no `Option`),
//! reflecting the contract that any stored position is real.
//!
//! Note: `mark_price` / `liquidation_price` can be seconds-stale between REST
//! polls on venues whose WS user-fill stream only carries size + entry. The
//! connector merges fresh deltas onto the last full REST snapshot, but
//! strategies that need tight liquidation-distance should subscribe to the
//! public mark/mid feed and recompute on top.

use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(
    Clone, Debug, Default, Serialize, Deserialize, BorshSerialize, BorshDeserialize, PartialEq, Eq,
)]
pub struct PerpPosition {
    /// Signed open quantity (positive = long, negative = short).
    pub size: Decimal,
    /// Weighted-average entry price across all fills that built up `size`.
    pub entry_price: Decimal,
    /// Latest mark / mid the venue reports. Updated on every REST poll; may be
    /// merged forward from cache between polls when the WS stream doesn't
    /// carry a fresh mark.
    pub mark_price: Decimal,
    /// `notional / equity` — i.e. how many times the equity is levered into
    /// the open position. `0` when there is no position.
    pub leverage: Decimal,
    /// Venue-published (or, where missing, locally computed) liquidation
    /// price. `0` when there is no position or the venue did not provide one.
    pub liquidation_price: Decimal,
    /// `size * (mark_price - entry_price)`. Signed.
    pub unrealized_pnl: Decimal,
}
