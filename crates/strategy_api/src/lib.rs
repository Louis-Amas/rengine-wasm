pub mod orderbook;

use anyhow::Result;
use rengine_types::{
    Decimal, ExecutionRequest, MarketSpec, OrderInfo, PublicTrade, StrategyConfiguration,
    TopBookUpdate, VenueBookKey,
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

pub fn get_open_orders(key: &str) -> Result<HashMap<String, OrderInfo>, String> {
    let value = bindings::open_orders(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

pub fn get_perp_position(key: &str) -> Result<Decimal, String> {
    let value = bindings::perp_positions(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

pub fn get_spot_exposure(key: &str) -> Result<Decimal, String> {
    let value = bindings::spot_exposure(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

pub fn get_trade_flow() -> Result<HashMap<VenueBookKey, Vec<PublicTrade>>, String> {
    let value = bindings::trade_flow()?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
}

/// Get the market specification for a trading instrument.
/// The key format is "venue|instrument" (e.g., "hyperliquid|eth/usdc-perp").
/// Returns contract size, price precision, minimum price, etc.
pub fn get_market_spec(key: &str) -> Result<MarketSpec, String> {
    let value = bindings::market_spec(key)?;

    borsh::from_slice(&value).map_err(|err| err.to_string())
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

/// Parse TOML config for a plugin. Empty string yields `Config::default()`.
pub fn parse_config<C: serde::de::DeserializeOwned + Default>(
    config_toml: &str,
) -> Result<C, String> {
    if config_toml.trim().is_empty() {
        Ok(C::default())
    } else {
        toml::from_str(config_toml).map_err(|err| format!("invalid config TOML: {err}"))
    }
}

/// Wire a `Plugin` implementation into the component `Guest` trait.
///
/// The plugin's `State` lives in a guest-side `thread_local!` and
/// therefore resides in the component's linear memory for the
/// lifetime of the instance. Each `exec` call borrows it mutably and
/// passes it to `Plugin::execute`. WASI p2 components run
/// single-threaded, so the `RefCell` borrow can never be contested.
#[macro_export]
macro_rules! impl_guest_from_plugin {
    ($plugin_type:ty, $name:literal) => {
        static __PLUGIN_CONFIG: std::sync::OnceLock<<$plugin_type as $crate::Plugin>::Config> =
            std::sync::OnceLock::new();

        std::thread_local! {
            static __PLUGIN_STATE: std::cell::RefCell<<$plugin_type as $crate::Plugin>::State> =
                std::cell::RefCell::new(<<$plugin_type as $crate::Plugin>::State>::default());
        }

        impl $crate::bindings::Guest for $plugin_type {
            fn init(config_toml: String) -> Vec<u8> {
                let config = match $crate::parse_config::<<$plugin_type as $crate::Plugin>::Config>(
                    &config_toml,
                ) {
                    Ok(c) => c,
                    Err(err) => panic!(concat!($name, ": {}"), err),
                };
                let _ = __PLUGIN_CONFIG.set(config);
                let config_ref = __PLUGIN_CONFIG.get().expect("config just set");
                let keys = <$plugin_type as $crate::Plugin>::init(config_ref);
                borsh::to_vec(&keys).map_err(|err| err.to_string()).unwrap()
            }

            fn exec() -> Result<Vec<u8>, String> {
                let config_ref = __PLUGIN_CONFIG
                    .get()
                    .ok_or_else(|| format!("{}: init() must be called before exec()", $name))?;

                let requests = __PLUGIN_STATE.with(|cell| {
                    let mut state = cell.borrow_mut();
                    <$plugin_type as $crate::Plugin>::execute(config_ref, &mut *state)
                })?;

                borsh::to_vec(&requests).map_err(|err| err.to_string())
            }
        }
    };
}

pub use crate::bindings::{export, Guest};
