//! **Funding-Rate Arbitrage** — long spot / short perp (or flat) driven by a
//! funding-rate indicator.
//!
//! # Config
//!
//! ```toml
//! spot_account       = "hyperliquid|spot|hotwallet"
//! perp_account       = "hyperliquid|perp|hotwallet"
//! base               = "eth"
//! quote              = "usdc"
//! funding_indicator  = "hyperliquid-funding-eth"
//! ```
//!
//! The venue, account, and pair were hardcoded before; now every connection
//! point is in `Config` so the strategy can be pointed at a mock exchange
//! (integration tests) or any live venue without a rebuild.

use anyhow::Result;
use rengine_types::{
    Account, BookKey, ExecutionRequest, Instrument, Order, StateUpdateKey, StrategyConfiguration,
    TimeInForce, VenueBookKey,
};
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::{collections::HashSet, str::FromStr};
use strategy_api::{
    bindings::export,
    get_book, get_indicator, get_open_orders, get_perp_position, get_spot_exposure,
    impl_guest_from_plugin,
    orderbook::{orders, reconcile_orders},
    Plugin,
};

struct Farb;

#[derive(Default)]
pub struct State;

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// Canonical rengine account for spot (`venue|spot|account_id`).
    pub spot_account: String,
    /// Canonical rengine account for perp (`venue|perp|account_id`).
    pub perp_account: String,
    /// Base asset (e.g. `eth`).
    pub base: String,
    /// Quote asset (e.g. `usdc`).
    pub quote: String,
    /// Indicator key carrying the funding rate.
    pub funding_indicator: String,
    /// Funding-rate magnitude above which the strategy opens an arb leg.
    #[serde(default = "default_funding_threshold")]
    pub funding_rate_threshold: Decimal,
    /// Target size per leg, in base units.
    #[serde(default = "default_clip_size_base")]
    pub clip_size_base: Decimal,
    /// Tolerance (in quote) used to decide when exposure is already "at target".
    #[serde(default = "default_almost_zero_quote")]
    pub almost_zero_quote: Decimal,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            spot_account: String::new(),
            perp_account: String::new(),
            base: String::new(),
            quote: String::new(),
            funding_indicator: String::new(),
            funding_rate_threshold: default_funding_threshold(),
            clip_size_base: default_clip_size_base(),
            almost_zero_quote: default_almost_zero_quote(),
        }
    }
}

fn default_funding_threshold() -> Decimal {
    dec!(0.0000115) // ≈ 10% APY
}

fn default_clip_size_base() -> Decimal {
    dec!(0.0044)
}

fn default_almost_zero_quote() -> Decimal {
    dec!(5)
}

struct Resolved {
    spot_account: Account,
    perp_account: Account,
    spot_book_key: BookKey,
    perp_book_key: BookKey,
    spot_venue_book_key: VenueBookKey,
    perp_venue_book_key: VenueBookKey,
    spot_instrument: Instrument,
    perp_instrument: Instrument,
}

impl Resolved {
    fn from_config(config: &Config) -> anyhow::Result<Self> {
        let spot_account = Account::from_str(&config.spot_account)?;
        let perp_account = Account::from_str(&config.perp_account)?;
        let pair = format!("{}/{}", config.base, config.quote);
        let spot_instrument = Instrument::from(format!("{pair}-spot").as_str());
        let perp_instrument = Instrument::from(format!("{pair}-perp").as_str());

        Ok(Self {
            spot_venue_book_key: VenueBookKey {
                venue: spot_account.venue.clone(),
                instrument: spot_instrument.clone(),
            },
            perp_venue_book_key: VenueBookKey {
                venue: perp_account.venue.clone(),
                instrument: perp_instrument.clone(),
            },
            spot_book_key: BookKey {
                account: spot_account.clone(),
                instrument: spot_instrument.clone(),
            },
            perp_book_key: BookKey {
                account: perp_account.clone(),
                instrument: perp_instrument.clone(),
            },
            spot_account,
            perp_account,
            spot_instrument,
            perp_instrument,
        })
    }
}

impl Plugin for Farb {
    type Config = Config;
    type State = State;

    fn init(config: &Self::Config) -> StrategyConfiguration {
        let mut triggers = HashSet::new();

        if let Ok(resolved) = Resolved::from_config(config) {
            triggers.insert(StateUpdateKey::SetTopBook(resolved.spot_venue_book_key));
            triggers.insert(StateUpdateKey::SetTopBook(resolved.perp_venue_book_key));
        }

        StrategyConfiguration {
            triggers_keys: triggers,
            cooldown: None,
        }
    }

    fn execute(
        config: &Self::Config,
        _state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {
        if config.spot_account.is_empty() || config.perp_account.is_empty() {
            return Ok(Vec::new());
        }

        let resolved = Resolved::from_config(config).map_err(|err| err.to_string())?;

        let spot_book = get_book(&resolved.spot_venue_book_key.to_string())?;
        let perp_book = get_book(&resolved.perp_venue_book_key.to_string())?;

        let funding_rate = get_indicator(&config.funding_indicator)?;

        let spot_exposure_key = format!(
            "{}|{}|{}|{}",
            resolved.spot_account.venue,
            resolved.spot_account.market_type,
            resolved.spot_account.account_id,
            config.base,
        );
        let perp_position_key = format!(
            "{}|{}",
            resolved.perp_account,
            resolved.perp_instrument.as_str(),
        );
        let _ = resolved.spot_instrument;

        // Propagate a read error (malformed key) instead of swallowing it as a
        // flat 0; a genuinely flat key returns Ok(0) from the host.
        let mut spot_exposure = get_spot_exposure(&spot_exposure_key)?;

        if spot_exposure > dec!(0) && spot_exposure < (dec!(5) * dec!(1) / spot_book.top_ask.price)
        {
            spot_exposure = dec!(0);
        }

        if spot_exposure < dec!(0) && spot_exposure > -(dec!(5) * dec!(1) / spot_book.top_ask.price)
        {
            spot_exposure = dec!(0);
        }

        let perp_position = get_perp_position(&perp_position_key)
            .map(|p| p.size)
            .unwrap_or(Decimal::ZERO);

        let almost_zero = config.almost_zero_quote / perp_book.mid();
        let clip_size_base = config.clip_size_base;
        let max_exposure = clip_size_base;

        let (mut spot_bids, mut spot_asks) = (vec![], vec![]);
        let (mut perp_bids, mut perp_asks) = (vec![], vec![]);

        let target_exposure = if funding_rate.abs() >= config.funding_rate_threshold {
            if funding_rate > dec!(0) {
                clip_size_base
            } else {
                Decimal::ZERO
            }
        } else if funding_rate < dec!(0) {
            Decimal::ZERO
        } else {
            return Ok(vec![]);
        };

        if spot_exposure.abs() <= max_exposure || target_exposure == Decimal::ZERO {
            let exposure_diff = (target_exposure - spot_exposure)
                .round_dp_with_strategy(4, RoundingStrategy::ToZero);

            if exposure_diff <= clip_size_base {
                if target_exposure == spot_exposure {
                    // at target
                } else if exposure_diff > almost_zero {
                    spot_bids.push(Order {
                        size: clip_size_base,
                        price: spot_book.top_bid.price,
                        tif: TimeInForce::PostOnly,
                    });
                } else if exposure_diff < -almost_zero {
                    spot_asks.push(Order {
                        size: clip_size_base,
                        price: spot_book.top_ask.price,
                        tif: TimeInForce::PostOnly,
                    });
                }
            }
        }

        let target_exposure = -target_exposure;
        if perp_position.abs() <= max_exposure {
            let exposure_diff = (target_exposure - perp_position)
                .round_dp_with_strategy(4, RoundingStrategy::ToZero);

            if target_exposure == perp_position {
                // at target
            } else if exposure_diff > almost_zero {
                perp_bids.push(Order {
                    size: clip_size_base,
                    price: perp_book.top_bid.price,
                    tif: TimeInForce::PostOnly,
                });
            } else if exposure_diff < -almost_zero {
                perp_asks.push(Order {
                    size: clip_size_base,
                    price: perp_book.top_ask.price,
                    tif: TimeInForce::PostOnly,
                });
            }
        }

        let mut posts = <_>::default();
        let mut cancels = <_>::default();

        let perp_open_orders = get_open_orders(&resolved.perp_book_key.to_string())?;
        reconcile_orders(
            &resolved.perp_book_key,
            perp_asks,
            perp_bids,
            &perp_open_orders,
            &mut posts,
            &mut cancels,
        );

        let spot_open_orders = get_open_orders(&resolved.spot_book_key.to_string())?;
        reconcile_orders(
            &resolved.spot_book_key,
            spot_asks,
            spot_bids,
            &spot_open_orders,
            &mut posts,
            &mut cancels,
        );

        Ok(orders(posts, cancels))
    }
}

impl_guest_from_plugin!(Farb, "farb");

export!(Farb with_types_in strategy_api::bindings);
