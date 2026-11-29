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
    get_book, get_open_orders, impl_guest_from_plugin,
    orderbook::{orders, reconcile_orders},
    trace, Plugin,
};

struct OneAskOneBidWithSpread;

#[derive(Default)]
pub struct State;


#[derive(Clone, Debug, Deserialize)]
pub struct Config {

    pub account: String,

    pub instrument: String,

    #[serde(default = "default_usd_size")]
    pub usd_size: Decimal,

    #[serde(default = "default_spread")]
    pub spread_in_usd: Decimal,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            account: String::new(),
            instrument: String::new(),
            usd_size: default_usd_size(),
            spread_in_usd: default_spread(),
        }
    }
}

fn default_usd_size() -> Decimal {
    dec!(20)
}

fn default_spread() -> Decimal {
    dec!(1000)
}

impl Plugin for OneAskOneBidWithSpread {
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
        if config.account.is_empty() || config.instrument.is_empty() {
            return Ok(Vec::new());
        }

        let venue_book = resolved_venue_book_key(config).map_err(|err| err.to_string())?;
        let book_key = resolved_book_key(config).map_err(|err| err.to_string())?;

        let venue_book_str = venue_book.to_string();
        let book_key_str = book_key.to_string();

        let book = get_book(&venue_book_str)?;

        let ask_price = book.top_ask.price + config.spread_in_usd;
        let ask = Order {
            size: (config.usd_size / ask_price)
                .round_dp_with_strategy(4, rust_decimal::RoundingStrategy::ToZero),
            price: ask_price,
            tif: TimeInForce::PostOnly,
        };

        let bid_price = book.top_bid.price - config.spread_in_usd;
        let bid = Order {
            size: (config.usd_size / bid_price)
                .round_dp_with_strategy(4, rust_decimal::RoundingStrategy::ToZero),
            price: bid_price,
            tif: TimeInForce::PostOnly,
        };

        let open_orders = get_open_orders(&book_key_str)?;

        let mut posts = <_>::default();
        let mut cancels = <_>::default();

        reconcile_orders(
            &book_key,
            vec![ask],
            vec![bid],
            &open_orders,
            &mut posts,
            &mut cancels,
        );

        let orders = orders(posts, cancels);

        trace!("orders {orders:?}");

        Ok(orders)
    }
}

fn resolved_account(config: &Config) -> anyhow::Result<Account> {
    Account::from_str(&config.account)
}

fn resolved_venue_book_key(config: &Config) -> anyhow::Result<VenueBookKey> {
    let account = resolved_account(config)?;
    Ok(VenueBookKey {
        venue: account.venue,
        instrument: Instrument::from(config.instrument.as_str()),
    })
}

fn resolved_book_key(config: &Config) -> anyhow::Result<BookKey> {
    let account = resolved_account(config)?;
    Ok(BookKey {
        account,
        instrument: Instrument::from(config.instrument.as_str()),
    })
}

impl_guest_from_plugin!(OneAskOneBidWithSpread, "one_ask_one_bid_with_spread");

export!(OneAskOneBidWithSpread with_types_in strategy_api::bindings);
