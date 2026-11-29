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

struct ExposureBand;

#[derive(Default)]
pub struct State;

#[derive(Clone, Debug, Deserialize)]
pub struct Config {

    pub account: String,

    pub instrument: String,

    #[serde(default)]
    pub base: String,

    #[serde(default)]
    pub lower_bound: Decimal,

    #[serde(default)]
    pub upper_bound: Decimal,


    #[serde(default)]
    pub target: Option<Decimal>,


    #[serde(default = "default_dust_base")]
    pub dust_base: Decimal,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            account: String::new(),
            instrument: String::new(),
            base: String::new(),
            lower_bound: Decimal::ZERO,
            upper_bound: Decimal::ZERO,
            target: None,
            dust_base: default_dust_base(),
        }
    }
}

fn default_dust_base() -> Decimal {
    dec!(0.0001)
}

impl Plugin for ExposureBand {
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
        _state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {
        if config.account.is_empty()
            || config.instrument.is_empty()
            || config.base.is_empty()
            || config.upper_bound <= config.lower_bound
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


        let exposure = get_spot_exposure(&exposure_key)?;
        let target = config
            .target
            .unwrap_or_else(|| (config.lower_bound + config.upper_bound) / dec!(2));

        let book = get_book(&venue_book.to_string())?;

        let (mut asks, mut bids) = (Vec::new(), Vec::new());

        if exposure < config.lower_bound {
            let diff = target - exposure;
            if diff > config.dust_base {
                let size = diff.round_dp_with_strategy(6, rust_decimal::RoundingStrategy::ToZero);
                if size > dec!(0) {
                    trace!("exposure_band buy {size} at {}", book.top_ask.price);
                    bids.push(Order {
                        size,
                        price: book.top_ask.price,
                        tif: TimeInForce::GoodUntilCancelled,
                    });
                }
            }
        } else if exposure > config.upper_bound {
            let diff = exposure - target;
            if diff > config.dust_base {
                let size = diff.round_dp_with_strategy(6, rust_decimal::RoundingStrategy::ToZero);
                if size > dec!(0) {
                    trace!("exposure_band sell {size} at {}", book.top_bid.price);
                    asks.push(Order {
                        size,
                        price: book.top_bid.price,
                        tif: TimeInForce::GoodUntilCancelled,
                    });
                }
            }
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

impl_guest_from_plugin!(ExposureBand, "exposure_band");

export!(ExposureBand with_types_in strategy_api::bindings);
