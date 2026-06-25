//! **TWAP** — maker-only time-weighted accumulation. Maintains a single
//! resting `PostOnly` clip at the top-of-book on `side`, sized to the lesser of
//! `clip_size` and the remaining distance to `total_size`. Uses the shared
//! `reconcile_orders` machinery so a book move cancels the stale clip and
//! re-posts at the new top, and once enough has filled the strategy reconciles
//! against empty targets — cancelling any leftovers and then staying quiet.
//!
//! Progress is inferred from the account's spot exposure. On its first `exec`,
//! the plugin latches the current exposure as the baseline; from then on
//! `filled = (current - baseline)` (signed by `side`), and
//! `remaining = total_size - filled`. This means the completion state survives
//! host re-instantiation *only* if the operator also sets `start_exposure` in
//! config (otherwise the baseline re-captures on the next init and the counter
//! effectively resets).
//!
//! # Example config
//!
//! ```toml
//! account    = "hyperliquid|spot|hotwallet"
//! instrument = "eth/usdc-spot"
//! base       = "eth"
//! side       = "buy"          # or "sell"
//! total_size = "1.0"
//! clip_size  = "0.1"
//! ```

use anyhow::Result;
use rengine_types::{
    Account, BookKey, ExecutionRequest, Instrument, Order, StateUpdateKey, StrategyConfiguration,
    TimeInForce, VenueBookKey,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::{collections::HashSet, str::FromStr};
use strategy_api::{
    bindings::export,
    get_book, get_open_orders, get_spot_exposure, impl_guest_from_plugin,
    orderbook::{orders, reconcile_orders},
    trace, Plugin,
};

struct Twap;

#[derive(Default)]
pub struct State {
    /// Captured on the first `exec` so subsequent calls can compute `filled`
    /// as a delta — rather than requiring the operator to zero exposure first.
    baseline: Option<Decimal>,
}

#[derive(Clone, Copy, Debug, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TwapSide {
    #[default]
    Buy,
    Sell,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// Canonical rengine account — `venue|market_type|account_id`.
    pub account: String,
    /// Instrument key on that venue — e.g. `eth/usdc-spot`.
    pub instrument: String,
    /// Base asset symbol — used to build the spot-exposure lookup key.
    #[serde(default)]
    pub base: String,
    /// Direction of the parent order.
    #[serde(default)]
    pub side: TwapSide,
    /// Total size to accumulate, in base units.
    #[serde(default)]
    pub total_size: Decimal,
    /// Maximum size of any single resting clip, in base units. The strategy
    /// posts `min(clip_size, total_size - filled)` each tick.
    #[serde(default)]
    pub clip_size: Decimal,
    /// Dust floor — `remaining` below this threshold counts as done.
    #[serde(default = "default_dust_base")]
    pub dust_base: Decimal,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            account: String::new(),
            instrument: String::new(),
            base: String::new(),
            side: TwapSide::Buy,
            total_size: Decimal::ZERO,
            clip_size: Decimal::ZERO,
            dust_base: default_dust_base(),
        }
    }
}

fn default_dust_base() -> Decimal {
    dec!(0.0001)
}

impl Plugin for Twap {
    type Config = Config;
    type State = State;

    fn init(config: &Self::Config) -> StrategyConfiguration {
        let mut triggers = HashSet::new();
        if let Ok(venue_book) = resolved_venue_book_key(config) {
            triggers.insert(StateUpdateKey::SetTopBook(venue_book));
        }
        StrategyConfiguration {
            triggers_keys: triggers,
            cooldown: None,
        }
    }

    fn execute(
        config: &Self::Config,
        state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {
        if config.account.is_empty()
            || config.instrument.is_empty()
            || config.base.is_empty()
            || config.total_size <= Decimal::ZERO
            || config.clip_size <= Decimal::ZERO
        {
            return Ok(Vec::new());
        }

        let account = Account::from_str(&config.account).map_err(|err| err.to_string())?;
        let instrument = Instrument::from(config.instrument.as_str());
        let venue_book = VenueBookKey {
            venue: account.venue.clone(),
            instrument: instrument.clone(),
        };
        let book_key = BookKey {
            account: account.clone(),
            instrument: instrument.clone(),
        };

        let exposure_key = format!(
            "{}|{}|{}|{}",
            account.venue, account.market_type, account.account_id, config.base,
        );
        // Propagate a read error rather than swallowing it as 0 — a swallowed
        // error would latch a bogus 0 as the fill baseline and corrupt
        // `remaining` for the whole parent order. A flat key returns Ok(0).
        let current_exposure = get_spot_exposure(&exposure_key)?;
        let baseline = *state.baseline.get_or_insert(current_exposure);

        let filled = match config.side {
            TwapSide::Buy => current_exposure - baseline,
            TwapSide::Sell => baseline - current_exposure,
        };
        let remaining = (config.total_size - filled).max(Decimal::ZERO);

        let book = get_book(&venue_book.to_string())?;

        let mut bids = Vec::new();
        let mut asks = Vec::new();

        if remaining > config.dust_base {
            let clip = remaining
                .min(config.clip_size)
                .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::ToZero);
            if clip > Decimal::ZERO {
                let (order, side_label) = match config.side {
                    TwapSide::Buy => (
                        Order {
                            size: clip,
                            price: book.top_bid.price,
                            tif: TimeInForce::PostOnly,
                        },
                        "bid",
                    ),
                    TwapSide::Sell => (
                        Order {
                            size: clip,
                            price: book.top_ask.price,
                            tif: TimeInForce::PostOnly,
                        },
                        "ask",
                    ),
                };
                trace!(
                    "twap resting {side_label} size={} price={} remaining={}",
                    order.size,
                    order.price,
                    remaining
                );
                match config.side {
                    TwapSide::Buy => bids.push(order),
                    TwapSide::Sell => asks.push(order),
                }
            }
        } else {
            trace!("twap done filled={filled} baseline={baseline} exposure={current_exposure}");
        }

        let open_orders = get_open_orders(&book_key.to_string())?;

        let mut posts = <_>::default();
        let mut cancels = <_>::default();
        reconcile_orders(
            &book_key,
            asks,
            bids,
            &open_orders,
            &mut posts,
            &mut cancels,
        );

        Ok(orders(posts, cancels))
    }
}

fn resolved_venue_book_key(config: &Config) -> anyhow::Result<VenueBookKey> {
    let account = Account::from_str(&config.account)?;
    Ok(VenueBookKey {
        venue: account.venue,
        instrument: Instrument::from(config.instrument.as_str()),
    })
}

impl_guest_from_plugin!(Twap, "twap");

export!(Twap with_types_in strategy_api::bindings);
