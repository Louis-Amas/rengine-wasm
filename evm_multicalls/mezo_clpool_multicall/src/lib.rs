//! **Mezo CLPool snapshot multicall** — every N blocks, reads an Aerodrome-fork
//! Concentrated-Liquidity Pool (`CLPool`) on Mezo and publishes a generic
//! price/liquidity/reserves snapshot. Works for any token0/token1 pair without
//! assuming a Hyperliquid counterpart book. For BTC/MUSD with HL cross-checks
//! use `mezo_btc_musd_arb_multicall` instead.
//!
//! Published indicators (all `rust_decimal::Decimal`, prefixed by
//! `indicator_prefix`). Price direction follows the pool's token ordering:
//! `pool_price` is token1 per token0, decimals-adjusted into human units.
//!
//! - `:pool_price`          — token1 per token0 in human units
//! - `:pool_tick`           — `slot0.tick`
//! - `:pool_liquidity`      — `liquidity()` (raw L, not a token amount)
//! - `:pool_token0_reserve` — token0 balance held by the pool (human units)
//! - `:pool_token1_reserve` — token1 balance held by the pool (human units)
//! - `:pool_tvl_token1`     — `token1_reserve + token0_reserve * pool_price`

use alloy::{
    primitives::{Address, U256},
    sol,
    sol_types::{SolCall, SolValue},
};
use anyhow::Result;
use evm_multicall_api::{
    bindings::export, impl_guest_from_multi_callplugin, Call3, MulticallPlugin, MulticallResult,
};
use evm_types::{erc20::ERC20Mock::balanceOfCall, u256_to_decimal_with_scale};
use rengine_types::{evm::MulticallPluginConfig, Action, Decimal};
use serde::Deserialize;
use std::str::FromStr;

sol! {
    /// Aerodrome / Velodrome / Slipstream CLPool — same selectors as Uniswap V3
    /// for `slot0` and `liquidity`, but `slot0` has 6 fields (no `feeProtocol`)
    /// because fees route through the gauge contract instead of the pool.
    function slot0() external view returns (
        uint160 sqrtPriceX96,
        int24 tick,
        uint16 observationIndex,
        uint16 observationCardinality,
        uint16 observationCardinalityNext,
        bool unlocked
    );

    function liquidity() external view returns (uint128);
}

struct MezoClpoolMulticall;

#[derive(Default, borsh::BorshSerialize, borsh::BorshDeserialize)]
pub struct State {}

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    pub pool: String,
    pub token0: String,
    pub token1: String,
    #[serde(default = "default_18")]
    pub token0_decimals: u32,
    #[serde(default = "default_18")]
    pub token1_decimals: u32,
    #[serde(default = "default_prefix")]
    pub indicator_prefix: String,
    #[serde(default = "default_every_x_block")]
    pub every_x_block: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pool: String::new(),
            token0: String::new(),
            token1: String::new(),
            token0_decimals: default_18(),
            token1_decimals: default_18(),
            indicator_prefix: default_prefix(),
            every_x_block: default_every_x_block(),
        }
    }
}

const fn default_18() -> u32 {
    18
}
fn default_prefix() -> String {
    "mezo-clpool".to_string()
}
const fn default_every_x_block() -> u64 {
    1
}

fn parse_address(s: &str, field: &str) -> Address {
    Address::from_str(s)
        .unwrap_or_else(|_| panic!("mezo_clpool_multicall: invalid {field} `{s}`"))
}

/// Convert `sqrtPriceX96` to `Decimal` without overflowing `U256`. See the
/// equivalent in `mezo_btc_musd_arb_multicall` for the splitting rationale.
fn sqrt_price_x96_to_decimal(x: U256) -> Decimal {
    let q96 = U256::from(1u128) << 96;
    let int_u256 = x >> 96;
    let int_dec = u256_to_decimal_with_scale(int_u256, 0);
    let frac_x96 = x & (q96 - U256::from(1u128));
    let scale = U256::from(10u128).pow(U256::from(28u128));
    let frac_scaled = frac_x96 * scale / q96;
    let frac_dec = u256_to_decimal_with_scale(frac_scaled, 28);
    int_dec + frac_dec
}

/// Multiply `value` by `10^diff` where `diff` may be negative.
fn apply_decimal_diff(value: Decimal, diff: i32) -> Decimal {
    if diff == 0 {
        value
    } else if diff > 0 {
        value * Decimal::from(10u128.pow(diff as u32))
    } else {
        value / Decimal::from(10u128.pow(diff.unsigned_abs()))
    }
}

impl MulticallPlugin for MezoClpoolMulticall {
    type Config = Config;
    type State = State;

    fn config(cfg: &Config) -> MulticallPluginConfig {
        MulticallPluginConfig {
            every_x_block: cfg.every_x_block,
        }
    }

    fn requests(cfg: &Config) -> Vec<Call3> {
        let pool = parse_address(&cfg.pool, "pool");
        let token0 = parse_address(&cfg.token0, "token0");
        let token1 = parse_address(&cfg.token1, "token1");

        let balance_of_pool = balanceOfCall { account: pool }.abi_encode();

        vec![
            Call3 {
                target: pool,
                allowFailure: false,
                callData: slot0Call {}.abi_encode().into(),
            },
            Call3 {
                target: pool,
                allowFailure: false,
                callData: liquidityCall {}.abi_encode().into(),
            },
            Call3 {
                target: token0,
                allowFailure: false,
                callData: balance_of_pool.clone().into(),
            },
            Call3 {
                target: token1,
                allowFailure: false,
                callData: balance_of_pool.into(),
            },
        ]
    }

    fn handle(
        cfg: &Config,
        state: Self::State,
        results: Vec<MulticallResult>,
    ) -> Result<(Self::State, Vec<Action>), String> {
        if results.len() < 4 {
            return Err(format!("expected 4 results, got {}", results.len()));
        }

        let slot0 = slot0Call::abi_decode_returns(&results[0].returnData)
            .map_err(|err| err.to_string())?;
        let liquidity_raw = U256::from(
            u128::abi_decode(&results[1].returnData).map_err(|err| err.to_string())?,
        );
        let token0_reserve_atomic =
            U256::abi_decode(&results[2].returnData).map_err(|err| err.to_string())?;
        let token1_reserve_atomic =
            U256::abi_decode(&results[3].returnData).map_err(|err| err.to_string())?;

        let sqrt_price = sqrt_price_x96_to_decimal(U256::from(slot0.sqrtPriceX96));
        let atomic_price = sqrt_price * sqrt_price;
        let pool_price = apply_decimal_diff(
            atomic_price,
            i32::try_from(cfg.token0_decimals).unwrap_or(18)
                - i32::try_from(cfg.token1_decimals).unwrap_or(18),
        );

        let tick_i32 = i32::try_from(slot0.tick).unwrap_or_default();
        let tick = Decimal::from(i64::from(tick_i32));
        let liquidity = u256_to_decimal_with_scale(liquidity_raw, 0);
        let token0_reserve =
            u256_to_decimal_with_scale(token0_reserve_atomic, cfg.token0_decimals);
        let token1_reserve =
            u256_to_decimal_with_scale(token1_reserve_atomic, cfg.token1_decimals);
        let tvl_token1 = token1_reserve + token0_reserve * pool_price;

        let prefix = &cfg.indicator_prefix;
        let actions = vec![
            Action::SetIndicator(format!("{prefix}:pool_price").into(), pool_price),
            Action::SetIndicator(format!("{prefix}:pool_tick").into(), tick),
            Action::SetIndicator(format!("{prefix}:pool_liquidity").into(), liquidity),
            Action::SetIndicator(
                format!("{prefix}:pool_token0_reserve").into(),
                token0_reserve,
            ),
            Action::SetIndicator(
                format!("{prefix}:pool_token1_reserve").into(),
                token1_reserve,
            ),
            Action::SetIndicator(format!("{prefix}:pool_tvl_token1").into(), tvl_token1),
        ];

        Ok((state, actions))
    }
}

impl_guest_from_multi_callplugin!(MezoClpoolMulticall);

export!(MezoClpoolMulticall with_types_in evm_multicall_api::bindings);
