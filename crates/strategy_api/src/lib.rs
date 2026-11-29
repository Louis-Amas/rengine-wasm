pub mod orderbook;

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


pub fn get_orderbook(key: &str) -> Result<OrderBook, String> {
    let value = bindings::orderbook(key)?;
    borsh::from_slice(&value).map_err(|err| err.to_string())
}


pub fn get_induced_price(key: &str, side: Side, size: Decimal) -> Result<Option<Decimal>, String> {
    let book = get_orderbook(key)?;
    Ok(book.induced_price(side, size))
}

pub fn get_open_orders(key: &str) -> Result<HashMap<String, OrderInfo>, String> {
    let value = bindings::open_orders(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}


pub fn get_perp_position(key: &str) -> Result<PerpPosition, String> {
    match bindings::perp_positions(key) {
        Ok(value) => borsh::from_slice(&value).map_err(|err| err.to_string()),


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


pub fn get_trade_flow_for(key: &str) -> Result<Vec<PublicTrade>, String> {
    let value = bindings::trade_flow_by_key(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}


pub fn list_books(contains: &str) -> Vec<String> {
    bindings::list_books(contains)
}


pub fn get_market_spec(key: &str) -> Result<MarketSpec, String> {
    let value = bindings::market_spec(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}


pub fn get_pending_transactions(key: &str) -> u32 {
    bindings::pending_transactions(key)
}

pub fn trace(args: Arguments<'_>) {
    bindings::trace(&args.to_string());
}


#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {
        $crate::trace(format_args!($($arg)*))
    };
}


pub trait Plugin {
    type Config: serde::de::DeserializeOwned + Default + 'static;
    type State: Default + 'static;

    fn init(config: &Self::Config) -> StrategyConfiguration;
    fn execute(
        config: &Self::Config,
        state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String>;
}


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
