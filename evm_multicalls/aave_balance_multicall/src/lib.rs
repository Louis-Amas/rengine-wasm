//! **Aave balance multicall** — every N blocks, reads the wallet ERC20 balance
//! and the matching aToken balance for one (account, token) pair on the host
//! chain, and publishes them as two indicators:
//!
//! - `{indicator_prefix}:wallet`    — free ERC20 balance held by `account`
//! - `{indicator_prefix}:aave`      — supplied balance on Aave (1:1 aToken)
//! - `{indicator_prefix}:allowance` — current ERC20 allowance from `account`
//!   to the Aave pool. Lets the rebalancer stay stateless: if the allowance
//!   already covers the next deposit it can skip `approve` and go straight
//!   to `supply`.
//!
//! aTokens rebase 1:1 with the underlying supply, so `aToken.balanceOf(acct)`
//! is the redeemable underlying. The companion `aave_rebalance` strategy
//! reads these indicators and decides whether to deposit excess wallet
//! balance into Aave or withdraw to replenish.
//!
//! All parameters are read from the per-instance TOML config the host
//! provides at init time — nothing is baked into the WASM binary.
//!
//! ## Example config
//!
//! ```toml
//! account          = "0x648Ff8f5699702d52Dae6b356EFAe7CA800e3327"
//! token            = "0xaf88d065e77c8cc2239327c5edb3a432268e5831"   # USDC.e on Arbitrum
//! atoken           = "0x724dc807b04555b71ed48a6896b6F41593b8C637"   # aArbUSDCn
//! aave_pool        = "0x794a61358D6845594F94dc1DB02A252b5b4814aD"   # Aave V3 Pool
//! token_decimals   = 6
//! indicator_prefix = "aave-rebalance"
//! every_x_block    = 5
//! ```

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
    /// Wallet whose balances are being tracked.
    pub account: String,
    /// Underlying ERC20 token.
    pub token: String,
    /// Aave V3 aToken matching `token` on the same chain.
    pub atoken: String,
    /// Aave V3 Pool address — read as the `spender` for the allowance
    /// indicator so the rebalancer can decide stateless whether `approve`
    /// is still needed.
    pub aave_pool: String,
    /// Decimals of `token` (aToken always matches).
    pub token_decimals: u32,
    /// Indicator namespace shared with the rebalancer strategy.
    #[serde(default = "default_prefix")]
    pub indicator_prefix: String,
    /// Scan cadence in blocks.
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
