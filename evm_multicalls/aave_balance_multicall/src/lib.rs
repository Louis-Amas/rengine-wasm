use alloy::{
    primitives::{Address, U256},
    sol_types::{SolCall, SolValue},
};
use anyhow::Result;
use evm_multicall_api::{
    bindings::export, impl_guest_from_multi_callplugin, Call3, MulticallPlugin, MulticallResult,
};
use evm_types::{
    erc20::ERC20Mock::{allowanceCall, balanceOfCall},
    u256_to_decimal_with_scale,
};
use rengine_types::{evm::MulticallPluginConfig, Action};
use serde::Deserialize;
use std::str::FromStr;

struct AaveBalanceMulticall;

#[derive(Default, borsh::BorshSerialize, borsh::BorshDeserialize)]
pub struct State {}

#[derive(Clone, Debug, Deserialize)]
pub struct Config {

    pub account: String,

    pub token: String,

    pub atoken: String,


    pub aave_pool: String,

    pub token_decimals: u32,

    #[serde(default = "default_prefix")]
    pub indicator_prefix: String,

    #[serde(default = "default_every_x_block")]
    pub every_x_block: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            account: String::new(),
            token: String::new(),
            atoken: String::new(),
            aave_pool: String::new(),
            token_decimals: 18,
            indicator_prefix: default_prefix(),
            every_x_block: default_every_x_block(),
        }
    }
}

fn default_prefix() -> String {
    "aave-rebalance".to_string()
}

const fn default_every_x_block() -> u64 {
    1
}

fn parse_address(s: &str, field: &str) -> Address {
    Address::from_str(s).unwrap_or_else(|_| panic!("aave_balance_multicall: invalid {field} `{s}`"))
}

impl MulticallPlugin for AaveBalanceMulticall {
    type Config = Config;
    type State = State;

    fn config(cfg: &Config) -> MulticallPluginConfig {
        MulticallPluginConfig {
            every_x_block: cfg.every_x_block,
        }
    }

    fn requests(cfg: &Config) -> Vec<Call3> {
        let account = parse_address(&cfg.account, "account");
        let token = parse_address(&cfg.token, "token");
        let atoken = parse_address(&cfg.atoken, "atoken");
        let aave_pool = parse_address(&cfg.aave_pool, "aave_pool");

        let balance_call = balanceOfCall { account }.abi_encode();
        let allowance_call = allowanceCall {
            owner: account,
            spender: aave_pool,
        }
        .abi_encode();

        vec![
            Call3 {
                target: token,
                allowFailure: false,
                callData: balance_call.clone().into(),
            },
            Call3 {
                target: atoken,
                allowFailure: false,
                callData: balance_call.into(),
            },
            Call3 {
                target: token,
                allowFailure: false,
                callData: allowance_call.into(),
            },
        ]
    }

    fn handle(
        cfg: &Config,
        state: Self::State,
        results: Vec<MulticallResult>,
    ) -> Result<(Self::State, Vec<Action>), String> {
        if results.len() < 3 {
            return Err(format!("expected 3 results, got {}", results.len()));
        }

        let wallet = U256::abi_decode(&results[0].returnData).map_err(|err| err.to_string())?;
        let aave = U256::abi_decode(&results[1].returnData).map_err(|err| err.to_string())?;
        let allowance = U256::abi_decode(&results[2].returnData).map_err(|err| err.to_string())?;

        let wallet_decimal = u256_to_decimal_with_scale(wallet, cfg.token_decimals);
        let aave_decimal = u256_to_decimal_with_scale(aave, cfg.token_decimals);
        let allowance_decimal = u256_to_decimal_with_scale(allowance, cfg.token_decimals);

        let actions = vec![
            Action::SetIndicator(
                format!("{}:wallet", cfg.indicator_prefix).into(),
                wallet_decimal,
            ),
            Action::SetIndicator(
                format!("{}:aave", cfg.indicator_prefix).into(),
                aave_decimal,
            ),
            Action::SetIndicator(
                format!("{}:allowance", cfg.indicator_prefix).into(),
                allowance_decimal,
            ),
        ];

        Ok((state, actions))
    }
}

impl_guest_from_multi_callplugin!(AaveBalanceMulticall);

export!(AaveBalanceMulticall with_types_in evm_multicall_api::bindings);
