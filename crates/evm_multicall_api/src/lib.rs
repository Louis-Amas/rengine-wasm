use anyhow::Result;
pub use evm_types::{Call3, Result as MulticallResult};
use rengine_types::{
    evm::MulticallPluginConfig, Action, Decimal, OrderInfo, PerpPosition, TopBookUpdate,
};
use std::{collections::HashMap, fmt::Arguments};

pub mod bindings {
    use wit_bindgen::generate;
    generate!({path: "multicall.wit", pub_export_macro: true, export_macro_name: "export", });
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

/// Multicall-side mirror of [`strategy_api::get_perp_position`]. Returns
/// `PerpPosition::default()` when the strategy has no open position on the
/// requested book.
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

pub fn trace(args: Arguments) {
    bindings::trace(&args.to_string());
}

// Now define a macro to use like printf!
#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {
        $crate::trace(format_args!($($arg)*))
    };
}

pub trait MulticallPlugin {
    /// Per-instance configuration parsed from the TOML blob the host passes
    /// to `init`. Use `()` for parameterless multicalls.
    type Config: serde::de::DeserializeOwned + Default + Clone + 'static;
    type State: borsh::BorshSerialize + borsh::BorshDeserialize + Default;

    fn init(_config: &Self::Config) -> Self::State {
        Self::State::default()
    }
    fn config(plugin_config: &Self::Config) -> MulticallPluginConfig;
    fn requests(plugin_config: &Self::Config) -> Vec<Call3>;
    fn handle(
        plugin_config: &Self::Config,
        state: Self::State,
        results: Vec<MulticallResult>,
    ) -> Result<(Self::State, Vec<Action>), String>;
}

/// Parse TOML config for a multicall plugin. A comment-only or whitespace-only
/// TOML yields `Config::default()` — matching the strategy/transformer parse
/// behavior so operators can seed multicalls with commented-out templates.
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
macro_rules! impl_guest_from_multi_callplugin {
    ($plugin_type:ty) => {
        std::thread_local! {
            static __MULTICALL_PLUGIN: std::cell::RefCell<
                <$plugin_type as $crate::MulticallPlugin>::Config,
            > = std::cell::RefCell::new(
                <<$plugin_type as $crate::MulticallPlugin>::Config as Default>::default(),
            );
        }

        impl $crate::bindings::Guest for $plugin_type {
            fn init(config_toml: String) -> Vec<u8> {
                let config = match $crate::parse_config::<
                    <$plugin_type as $crate::MulticallPlugin>::Config,
                >(&config_toml)
                {
                    Ok(c) => c,
                    Err(err) => panic!("multicall config parse error: {}", err),
                };
                let state = __MULTICALL_PLUGIN.with(|cell| {
                    *cell.borrow_mut() = config.clone();
                    <$plugin_type as $crate::MulticallPlugin>::init(&config)
                });
                borsh::to_vec(&state).unwrap()
            }

            fn config() -> Vec<u8> {
                use rengine_types::evm::MulticallPluginConfig;

                let plugin_cfg = __MULTICALL_PLUGIN.with(|cell| cell.borrow().clone());
                let config = <$plugin_type as $crate::MulticallPlugin>::config(&plugin_cfg);
                borsh::to_vec(&config).unwrap()
            }

            fn requests() -> Vec<u8> {
                use alloy::sol_types::{sol_data::Array, SolType};
                use evm_types::Call3;

                let plugin_cfg = __MULTICALL_PLUGIN.with(|cell| cell.borrow().clone());
                let calls = <$plugin_type as $crate::MulticallPlugin>::requests(&plugin_cfg);
                <Array<Call3> as SolType>::abi_encode(&calls)
            }

            fn handle(state: Vec<u8>, results: Vec<u8>) -> Result<(Vec<u8>, Vec<u8>), String> {
                use alloy::sol_types::{sol_data::Array, SolType};
                use evm_types::{Call3, Result as MulticallResult};
                use rengine_types::Action;

                let state = if state.is_empty() {
                    <$plugin_type as $crate::MulticallPlugin>::State::default()
                } else {
                    borsh::from_slice(&state).unwrap_or_default()
                };

                let decoded: Vec<MulticallResult> =
                    <Array<MulticallResult> as SolType>::abi_decode(&results)
                        .map_err(|err| err.to_string())?;

                let plugin_cfg = __MULTICALL_PLUGIN.with(|cell| cell.borrow().clone());
                let (new_state, actions) =
                    <$plugin_type as $crate::MulticallPlugin>::handle(&plugin_cfg, state, decoded)?;

                let state_bytes = borsh::to_vec(&new_state).map_err(|err| err.to_string())?;
                let actions_bytes = borsh::to_vec(&actions).map_err(|err| err.to_string())?;
                Ok((state_bytes, actions_bytes))
            }
        }
    };
}

pub use crate::bindings::{export, Guest};
