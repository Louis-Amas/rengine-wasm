pub mod orderbook;
pub mod relay;

use anyhow::Result;
use rengine_types::{
    Decimal, ExecutionRequest, MarketSpec, OrderBook, OrderInfo, PerpPosition, PublicTrade, Side,
    StrategyConfiguration, TopBookUpdate, VenueBookKey,
};
use std::{collections::HashMap, fmt::Arguments};

pub mod bindings {

    use wit_bindgen::generate;
    generate!({path: "strategy.wit", pub_export_macro: true,export_macro_name: "export", });
}

pub fn get_indicator(key: &str) -> Result<Decimal, String> {
    let value = bindings::indicator(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

pub fn get_balance(key: &str) -> Result<Decimal, String> {
    let value = bindings::balance(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

pub fn get_book(key: &str) -> Result<TopBookUpdate, String> {
    let value = bindings::book(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

/// Fetch the latest L2 order book for `key`. Returns up to the venue's
/// configured max depth per side, best-first.
pub fn get_orderbook(key: &str) -> Result<OrderBook, String> {
    let value = bindings::orderbook(key)?;
    borsh::from_slice(&value).map_err(|err| err.to_string())
}

/// Average fill price induced by sweeping `size` against the current
/// book on `side`. `Side::Bid` models a buy (consumes asks), `Side::Ask`
/// models a sell (consumes bids). Returns `None` if the book can't cover
/// the requested size.
pub fn get_induced_price(key: &str, side: Side, size: Decimal) -> Result<Option<Decimal>, String> {
    let book = get_orderbook(key)?;
    Ok(book.induced_price(side, size))
}

pub fn get_open_orders(key: &str) -> Result<HashMap<String, OrderInfo>, String> {
    let value = bindings::open_orders(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

/// Strategy-visible perp position for a `BookKey`. Returns
/// `PerpPosition::default()` when the strategy has no open position on that
/// book — i.e. an absent entry in `state.positions` is interpreted as "flat",
/// not as an error. Strategies typically use
/// `.unwrap_or_default().size` to get the signed open quantity.
pub fn get_perp_position(key: &str) -> Result<PerpPosition, String> {
    match bindings::perp_positions(key) {
        Ok(value) => borsh::from_slice(&value).map_err(|err| err.to_string()),
        // Missing-position errors are expected — the host emits one whenever
        // the strategy has no open position on this key. Translate them into
        // the default sentinel so call sites don't have to special-case.
        Err(_) => Ok(PerpPosition::default()),
    }
}

pub fn get_spot_exposure(key: &str) -> Result<Decimal, String> {
    let value = bindings::spot_exposure(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

pub fn get_trade_flow() -> Result<HashMap<VenueBookKey, Vec<PublicTrade>>, String> {
    let value = bindings::trade_flow()?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

/// Trade flow for a single market (`VenueBookKey` string form). Prefer this
/// over [`get_trade_flow`] when only one market is consumed: the host
/// serializes just that market's tape instead of the whole venue-wide map.
/// Returns an empty `Vec` when the market saw no trades this tick.
pub fn get_trade_flow_for(key: &str) -> Result<Vec<PublicTrade>, String> {
    let value = bindings::trade_flow_by_key(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

/// Current top-of-book keys (`venue|instrument`) whose string contains
/// `contains` (whitespace in the needle is normalized to hyphens to match
/// slug-form instruments; empty returns all). Use to locate a rolling market
/// whose instrument key rotates each window — e.g.
/// `list_books("bitcoin up or down")` — then read it with [`get_book`] /
/// [`get_orderbook`] and post orders on the returned key.
pub fn list_books(contains: &str) -> Vec<String> {
    bindings::list_books(contains)
}

/// Get the market specification for a trading instrument.
/// The key format is "venue|instrument" (e.g., "hyperliquid|eth/usdc-perp").
/// Returns contract size, price precision, minimum price, etc.
pub fn get_market_spec(key: &str) -> Result<MarketSpec, String> {
    let value = bindings::market_spec(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

/// Count of in-flight EVM transactions for an execution label. Returns 0
/// when nothing is pending. Use this to chain dependent txs across
/// strategy ticks (e.g. wait for an `approve` to mine before emitting
/// `supply`).
pub fn get_pending_transactions(key: &str) -> u32 {
    bindings::pending_transactions(key)
}

pub fn trace(args: Arguments<'_>) {
    bindings::trace(&args.to_string());
}

// Now define a macro to use like printf!
#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {
        $crate::trace(format_args!($($arg)*))
    };
}

/// A plugin whose state lives in the component's own linear memory
/// across `exec` calls. The host never sees — nor serialises — the
/// state. The first call to `exec` lazily creates `State::default()`
/// and subsequent calls receive the same instance by `&mut`.
pub trait Plugin {
    type Config: serde::de::DeserializeOwned + Default + 'static;
    type State: Default + 'static;

    fn init(config: &Self::Config) -> StrategyConfiguration;
    fn execute(
        config: &Self::Config,
        state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String>;
}

/// Parse TOML config for a plugin. A comment-only or whitespace-only TOML
/// yields `Config::default()` — this lets us seed built-in plugins with a
/// commented-out field template that operators can uncomment in the UI
/// without tripping serde's "missing field" errors at boot.
pub fn parse_config<C: serde::de::DeserializeOwned + Default>(
    config_toml: &str,
) -> Result<C, String> {
    let has_directives = config_toml
        .lines()
        .any(|line| !line.trim_start().starts_with('#') && !line.trim().is_empty());
    if !has_directives {
        Ok(C::default())
    } else {
        toml::from_str(config_toml).map_err(|err| format!("invalid config TOML: {err}"))
    }
}

/// Wire a `Plugin` implementation into the component `Guest` trait.
///
/// Config and State both live in one guest-side `thread_local!` so they
/// reside in the component's linear memory for the lifetime of the
/// instance. `init` overwrites both; `exec` borrows them mutably and
/// passes them to `Plugin::execute`. WASI p2 components run
/// single-threaded, so the `RefCell` borrow can never be contested.
/// The host contract guarantees `init` is called before `exec`, so no
/// "initialised?" flag is needed — `Default` just seeds the cell.
#[macro_export]
macro_rules! impl_guest_from_plugin {
    ($plugin_type:ty, $name:literal) => {
        std::thread_local! {
            static __PLUGIN: std::cell::RefCell<(
                <$plugin_type as $crate::Plugin>::Config,
                <$plugin_type as $crate::Plugin>::State,
            )> = std::cell::RefCell::new((
                <<$plugin_type as $crate::Plugin>::Config>::default(),
                <<$plugin_type as $crate::Plugin>::State>::default(),
            ));
        }

        impl $crate::bindings::Guest for $plugin_type {
            fn init(config_toml: String) -> Vec<u8> {
                let config = match $crate::parse_config::<<$plugin_type as $crate::Plugin>::Config>(
                    &config_toml,
                ) {
                    Ok(c) => c,
                    Err(err) => panic!(concat!($name, ": {}"), err),
                };
                __PLUGIN.with(|cell| {
                    let mut slot = cell.borrow_mut();
                    slot.0 = config;
                    slot.1 = <<$plugin_type as $crate::Plugin>::State>::default();
                    let keys = <$plugin_type as $crate::Plugin>::init(&slot.0);
                    borsh::to_vec(&keys).map_err(|err| err.to_string()).unwrap()
                })
            }

            fn exec() -> Result<Vec<u8>, String> {
                __PLUGIN.with(|cell| {
                    let mut slot = cell.borrow_mut();
                    let (config, state) = &mut *slot;
                    let requests = <$plugin_type as $crate::Plugin>::execute(config, state)?;
                    borsh::to_vec(&requests).map_err(|err| err.to_string())
                })
            }
        }
    };
}

pub use crate::bindings::{export, Guest};
