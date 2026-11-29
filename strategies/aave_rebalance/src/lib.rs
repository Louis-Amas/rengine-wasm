use alloy::{
    primitives::{Address, U256},
    sol,
    sol_types::{SolCall, SolValue},
};

use evm_types::{erc20::ERC20Mock::approveCall, EvmTxRequest};
use rengine_types::{EvmAccount, ExecutionRequest, StateUpdateKey, StrategyConfiguration};
use rust_decimal::{prelude::ToPrimitive, Decimal, MathematicalOps, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::{collections::HashSet, str::FromStr, time::Duration};
use strategy_api::{
    bindings::export, get_indicator, get_pending_transactions, impl_guest_from_plugin, trace,
    Plugin,
};


const LOCK_APPROVE: &str = "aave-rebalance:approve";
const LOCK_SUPPLY: &str = "aave-rebalance:supply";
const LOCK_WITHDRAW: &str = "aave-rebalance:withdraw";

sol! {

    interface IPool {
        function supply(address asset, uint256 amount, address onBehalfOf, uint16 referralCode);
        function withdraw(address asset, uint256 amount, address to) returns (uint256);
    }
}

struct AaveRebalance;


#[derive(Default)]
pub struct State;

#[derive(Clone, Debug, Deserialize)]
pub struct Config {


    pub account: String,


    pub onchain_address: String,

    #[serde(default = "default_prefix")]
    pub indicator_prefix: String,

    pub token: String,

    pub aave_pool: String,

    pub token_decimals: u32,

    pub target: Decimal,

    #[serde(default)]
    pub buffer_pct: Decimal,

    #[serde(default = "default_dust")]
    pub dust: Decimal,


    #[serde(default)]
    pub cooldown_secs: u64,


    #[serde(
        default = "default_tick_interval",
        with = "rengine_serde_utils::option_duration_serde"
    )]
    pub tick_interval: Option<Duration>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            account: String::new(),
            onchain_address: String::new(),
            indicator_prefix: default_prefix(),
            token: String::new(),
            aave_pool: String::new(),
            token_decimals: 18,
            target: Decimal::ZERO,
            buffer_pct: Decimal::ZERO,
            dust: default_dust(),
            cooldown_secs: 0,
            tick_interval: default_tick_interval(),
        }
    }
}

fn default_prefix() -> String {
    "aave-rebalance".to_string()
}

fn default_dust() -> Decimal {
    dec!(0)
}

fn default_tick_interval() -> Option<Duration> {
    Some(Duration::from_secs(10))
}

impl Plugin for AaveRebalance {
    type Config = Config;
    type State = State;

    fn init(config: &Self::Config) -> StrategyConfiguration {
        let mut triggers = HashSet::new();
        triggers.insert(StateUpdateKey::SetIndicator(
            wallet_key(&config.indicator_prefix).into(),
        ));
        triggers.insert(StateUpdateKey::SetIndicator(
            aave_key(&config.indicator_prefix).into(),
        ));
        triggers.insert(StateUpdateKey::SetIndicator(
            allowance_key(&config.indicator_prefix).into(),
        ));
        if let Some(interval) = config.tick_interval {
            if !interval.is_zero() {
                triggers.insert(StateUpdateKey::Timer { interval });
            }
        }
        StrategyConfiguration {
            triggers_keys: triggers,
            cooldown: if config.cooldown_secs > 0 {
                Some(Duration::from_secs(config.cooldown_secs))
            } else {
                None
            },
        }
    }

    fn execute(
        config: &Self::Config,
        _state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {
        if !config_is_valid(config) {
            return Ok(Vec::new());
        }


        let approve_pending = get_pending_transactions(LOCK_APPROVE) > 0;
        let supply_pending = get_pending_transactions(LOCK_SUPPLY) > 0;
        let withdraw_pending = get_pending_transactions(LOCK_WITHDRAW) > 0;
        if approve_pending || supply_pending || withdraw_pending {
            return Ok(Vec::new());
        }

        let account = EvmAccount::from_str(&config.account).map_err(|e| e.to_string())?;
        let onchain_address = parse_address(&config.onchain_address, "onchain_address")?;
        let token = parse_address(&config.token, "token")?;
        let aave_pool = parse_address(&config.aave_pool, "aave_pool")?;

        let wallet = get_indicator(&wallet_key(&config.indicator_prefix)).unwrap_or(Decimal::ZERO);
        let aave = get_indicator(&aave_key(&config.indicator_prefix)).unwrap_or(Decimal::ZERO);
        let allowance =
            get_indicator(&allowance_key(&config.indicator_prefix)).unwrap_or(Decimal::ZERO);

        let decision = decide(wallet, aave, config.target, config.buffer_pct, config.dust);

        match decision {
            Decision::None => Ok(Vec::new()),
            Decision::Deposit(amount) => {
                let amount_wei = to_wei(amount, config.token_decimals)?;
                if amount_wei.is_zero() {
                    return Ok(Vec::new());
                }


                if allowance >= amount {
                    trace!(
                        "aave_rebalance supply {amount} wallet={wallet} aave={aave} allowance={allowance} (allowance covers, skipping approve)"
                    );
                    let supply = build_evm_tx(
                        aave_pool,
                        IPool::supplyCall {
                            asset: token,
                            amount: amount_wei,
                            onBehalfOf: onchain_address,
                            referralCode: 0,
                        }
                        .abi_encode(),
                    );
                    return Ok(vec![ExecutionRequest::EvmTx((
                        LOCK_SUPPLY.into(),
                        account,
                        supply.into(),
                    ))]);
                }


                trace!(
                    "aave_rebalance approve+supply {amount} wallet={wallet} aave={aave} allowance={allowance} (batched)"
                );
                let approve = build_evm_tx(
                    token,
                    approveCall {
                        spender: aave_pool,
                        amount: amount_wei,
                    }
                    .abi_encode(),
                );
                let supply = build_evm_tx(
                    aave_pool,
                    IPool::supplyCall {
                        asset: token,
                        amount: amount_wei,
                        onBehalfOf: onchain_address,
                        referralCode: 0,
                    }
                    .abi_encode(),
                );
                Ok(vec![
                    ExecutionRequest::EvmTx((
                        LOCK_APPROVE.into(),
                        account.clone(),
                        approve.into(),
                    )),
                    ExecutionRequest::EvmTx((LOCK_SUPPLY.into(), account, supply.into())),
                ])
            }
            Decision::Withdraw(amount) => {
                let amount_wei = to_wei(amount, config.token_decimals)?;
                if amount_wei.is_zero() {
                    return Ok(Vec::new());
                }
                trace!(
                    "aave_rebalance withdraw {amount} wallet={wallet} aave={aave} target={}",
                    config.target
                );
                let withdraw = build_evm_tx(
                    aave_pool,
                    IPool::withdrawCall {
                        asset: token,
                        amount: amount_wei,
                        to: onchain_address,
                    }
                    .abi_encode(),
                );
                Ok(vec![ExecutionRequest::EvmTx((
                    LOCK_WITHDRAW.into(),
                    account,
                    withdraw.into(),
                ))])
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Decision {
    None,
    Deposit(Decimal),
    Withdraw(Decimal),
}

fn decide(
    wallet: Decimal,
    aave: Decimal,
    target: Decimal,
    buffer_pct: Decimal,
    dust: Decimal,
) -> Decision {
    if wallet > target + dust {
        return Decision::Deposit(wallet - target);
    }
    let lower = target - target * buffer_pct / dec!(100);
    if wallet + dust < lower && aave > dust {
        let shortfall = target - wallet;
        let amount = shortfall.min(aave);
        if amount > dust {
            return Decision::Withdraw(amount);
        }
    }
    Decision::None
}

fn config_is_valid(c: &Config) -> bool {
    !c.account.is_empty()
        && !c.onchain_address.is_empty()
        && !c.token.is_empty()
        && !c.aave_pool.is_empty()
        && c.target > Decimal::ZERO
        && c.buffer_pct >= Decimal::ZERO
        && c.token_decimals <= 36
}

fn wallet_key(prefix: &str) -> String {
    format!("{prefix}:wallet")
}

fn aave_key(prefix: &str) -> String {
    format!("{prefix}:aave")
}

fn allowance_key(prefix: &str) -> String {
    format!("{prefix}:allowance")
}

fn parse_address(s: &str, field: &str) -> Result<Address, String> {
    Address::from_str(s).map_err(|e| format!("invalid {field} address `{s}`: {e}"))
}


const GAS_LIMIT: u64 = 3_000_000;

fn build_evm_tx(to: Address, data: Vec<u8>) -> Vec<u8> {
    EvmTxRequest {
        to,
        value: U256::ZERO,
        data: data.into(),
        gas_limit: GAS_LIMIT,
    }
    .abi_encode()
}


fn to_wei(amount: Decimal, decimals: u32) -> Result<U256, String> {
    if amount <= Decimal::ZERO {
        return Ok(U256::ZERO);
    }
    let scale = decimals.min(Decimal::MAX_SCALE);
    let scaled = amount
        .checked_mul(scale_factor(scale))
        .ok_or_else(|| format!("amount {amount} overflows when scaling to {decimals} decimals"))?
        .round_dp_with_strategy(0, RoundingStrategy::ToZero);


    let as_u128 = scaled
        .to_u128()
        .ok_or_else(|| format!("scaled amount {scaled} does not fit in u128"))?;
    let mut value = U256::from(as_u128);
    if decimals > scale {
        value *= U256::from(10u64).pow(U256::from(decimals - scale));
    }
    Ok(value)
}

fn scale_factor(decimals: u32) -> Decimal {

    Decimal::from(10i64).powu(u64::from(decimals))
}

impl_guest_from_plugin!(AaveRebalance, "aave_rebalance");

export!(AaveRebalance with_types_in strategy_api::bindings);
