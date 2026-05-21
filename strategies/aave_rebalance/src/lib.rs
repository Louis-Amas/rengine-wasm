//! **Aave rebalance** — keep a wallet ERC20 balance close to a `target` by
//! parking excess in Aave and pulling back from Aave when it dips.
//!
//! Drives off the indicators published by the `aave_balance_multicall`:
//!
//! - `{indicator_prefix}:wallet`    — free wallet balance (token units)
//! - `{indicator_prefix}:aave`      — supplied balance on Aave (token units)
//! - `{indicator_prefix}:allowance` — current ERC20 allowance to the Aave pool
//!
//! ## Decision rule
//!
//! Fully stateless — no in-process bookkeeping. The on-chain `allowance`
//! indicator tells us whether `approve` is still needed:
//!
//! * `wallet > target + dust`:
//!   - if `allowance >= (wallet - target)` → `supply(wallet - target)` directly
//!   - else → `approve(wallet - target)`; the next tick will see the bumped
//!     allowance via the multicall and emit `supply`.
//! * `wallet < target * (1 - buffer_pct/100) - dust` and Aave has balance
//!   → withdraw `min(target - wallet, aave)` from Aave.
//! * Otherwise no-op.
//!
//! `dust` exists so we don't churn at every micro-drift across the boundary.
//! `cooldown_secs` throttles re-firing while the previous deposit/withdraw
//! is still being mined and the indicators haven't refreshed yet.
//!
//! ## Example config
//!
//! ```toml
//! account          = "anvil|trader"
//! indicator_prefix = "aave-rebalance"
//! token            = "0xaf88d065e77c8cc2239327c5edb3a432268e5831"
//! aave_pool        = "0x794a61358D6845594F94dc1DB02A252b5b4814aD"
//! token_decimals   = 6
//! target           = "1000"
//! buffer_pct       = "2.5"
//! dust             = "1"
//! cooldown_secs    = 30
//! tick_interval    = "10s"   # re-evaluate every 10s on a timer
//! ```

use alloy::{
    primitives::{Address, U256},
    sol,
    sol_types::{SolCall, SolValue},
};
#[cfg(test)]
use evm_types::u256_to_decimal_with_scale;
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

// Execution labels — the engine tracks `pending_transactions` per label so
// the strategy can see whether the previous tx is still in flight.
const LABEL_APPROVE: &str = "aave-rebalance:approve";
const LABEL_SUPPLY: &str = "aave-rebalance:supply";
const LABEL_WITHDRAW: &str = "aave-rebalance:withdraw";

sol! {
    /// Aave V3 Pool — minimal subset.
    interface IPool {
        function supply(address asset, uint256 amount, address onBehalfOf, uint16 referralCode);
        function withdraw(address asset, uint256 amount, address to) returns (uint256);
    }
}

struct AaveRebalance;

/// Stateless. The decision is fully derived from the wallet / aave /
/// allowance indicators each tick — survives wasm re-instantiation and
/// process restarts without losing the approve→supply hand-off.
#[derive(Default)]
pub struct State;

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// rengine `EvmAccount` — `venue|account_id` (e.g. `arbitrum|default`).
    /// Used for tx routing to the right executor; opaque to this strategy.
    pub account: String,
    /// On-chain 20-byte address that holds the wallet balance and will
    /// own the Aave position. `onBehalfOf` / `withdraw.to` are set to this.
    /// Must match the address controlled by the executor's signer.
    pub onchain_address: String,
    /// Indicator namespace shared with `aave_balance_multicall`.
    #[serde(default = "default_prefix")]
    pub indicator_prefix: String,
    /// Underlying ERC20 token address.
    pub token: String,
    /// Aave V3 Pool address.
    pub aave_pool: String,
    /// Decimals of `token`.
    pub token_decimals: u32,
    /// Target wallet balance to maintain (in token units).
    pub target: Decimal,
    /// Withdraw from Aave when `wallet < target * (1 - buffer_pct/100)`.
    #[serde(default)]
    pub buffer_pct: Decimal,
    /// Ignore deltas smaller than this (in token units) — anti-churn.
    #[serde(default = "default_dust")]
    pub dust: Decimal,
    /// Cooldown between executions (seconds). Throttles re-firing while
    /// the previous deposit/withdraw is still being mined and the
    /// indicators haven't refreshed yet.
    #[serde(default)]
    pub cooldown_secs: u64,
    /// Periodic re-trigger interval as a humantime duration string
    /// (`"10s"`, `"1m30s"`, `"500ms"`). Defaults to `"10s"` so the strategy
    /// always sweeps wallet/Aave drift even when no `SetIndicator` fires.
    /// Set to `"0s"` to disable the timer and rely purely on indicator
    /// triggers.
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

        // ----- Gate on in-flight txs -----------------------------------
        // The engine increments `pending_transactions[label]` when it
        // dispatches an `EvmTx` and decrements it via `EndExecution` when
        // the receipt lands. Any non-zero count means "still pending" —
        // emitting another tx would race the network state.
        let approve_pending = get_pending_transactions(LABEL_APPROVE) > 0;
        let supply_pending = get_pending_transactions(LABEL_SUPPLY) > 0;
        let withdraw_pending = get_pending_transactions(LABEL_WITHDRAW) > 0;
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
                // Fast path: if on-chain allowance already covers the deposit
                // (e.g. a previous approve mined and the multicall picked it
                // up), skip approve and emit supply only.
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
                        LABEL_SUPPLY.into(),
                        account,
                        supply.into(),
                    ))]);
                }

                // Default path: emit approve + supply *in the same batch*.
                // Each tx gets a sequential nonce from the executor; approve
                // (lower nonce) mines first and lifts the allowance, so
                // supply (higher nonce, processed next) sees the allowance
                // it needs. No cross-tick state, no allowance-indicator
                // round-trip — the deposit completes in one cycle.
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
                        LABEL_APPROVE.into(),
                        account.clone(),
                        approve.into(),
                    )),
                    ExecutionRequest::EvmTx((LABEL_SUPPLY.into(), account, supply.into())),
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
                    LABEL_WITHDRAW.into(),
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

/// Hardcoded gas limit for approve / supply / withdraw txs. The executor
/// honours non-zero `gas_limit` verbatim, skipping `eth_estimateGas` — which
/// matters when approve + supply ship in the same batch (estimation runs
/// before approve mines, so on-chain allowance would still be too low).
///
/// Sized for Arbitrum: the L1 calldata posting cost is folded into the
/// intrinsic-gas check as L2 gas, so a 500k cap that's fine on mainnet
/// trips "intrinsic gas too low" on Arbitrum when L1 is busy. 3M covers
/// Aave V3 supply (~250-400k L2) plus a wide L1-fee margin and stays well
/// under Arbitrum's ~32M block limit.
const GAS_LIMIT: u64 = 3_000_000;

fn build_evm_tx(to: Address, data: Vec<u8>) -> Vec<u8> {
    EvmTxRequest {
        to,
        value: U256::ZERO,
        data: data.into(),
        gas_limit: U256::from(GAS_LIMIT),
    }
    .abi_encode()
}

/// Convert a token-units `Decimal` to a wei `U256` at `decimals` precision.
/// Truncates anything beyond `decimals` digits (round toward zero) so we
/// never deposit/withdraw more than we mean to.
fn to_wei(amount: Decimal, decimals: u32) -> Result<U256, String> {
    if amount <= Decimal::ZERO {
        return Ok(U256::ZERO);
    }
    let scale = decimals.min(Decimal::MAX_SCALE);
    let scaled = amount
        .checked_mul(scale_factor(scale))
        .ok_or_else(|| format!("amount {amount} overflows when scaling to {decimals} decimals"))?
        .round_dp_with_strategy(0, RoundingStrategy::ToZero);

    // Decimal up to ~7.92e28 — fits comfortably in u128.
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
    // decimals is clamped to Decimal::MAX_SCALE (28) by the caller.
    Decimal::from(10i64).powu(u64::from(decimals))
}

impl_guest_from_plugin!(AaveRebalance, "aave_rebalance");

export!(AaveRebalance with_types_in strategy_api::bindings);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deposit_when_wallet_above_target_plus_dust() {
        let d = decide(dec!(1500), dec!(0), dec!(1000), dec!(5), dec!(1));
        assert_eq!(d, Decision::Deposit(dec!(500)));
    }

    #[test]
    fn no_op_within_dust_of_target() {
        // 1000.5 - 1000 = 0.5 < dust=1 → no deposit
        let d = decide(dec!(1000.5), dec!(0), dec!(1000), dec!(5), dec!(1));
        assert_eq!(d, Decision::None);
    }

    #[test]
    fn withdraw_when_wallet_below_lower_band() {
        // lower = 1000 * (1 - 5/100) = 950. wallet=900 < 950-dust(1) → withdraw 100
        let d = decide(dec!(900), dec!(500), dec!(1000), dec!(5), dec!(1));
        assert_eq!(d, Decision::Withdraw(dec!(100)));
    }

    #[test]
    fn withdraw_capped_by_aave_balance() {
        // shortfall = 200 but aave only has 50
        let d = decide(dec!(800), dec!(50), dec!(1000), dec!(5), dec!(1));
        assert_eq!(d, Decision::Withdraw(dec!(50)));
    }

    #[test]
    fn no_withdraw_when_aave_empty() {
        let d = decide(dec!(800), dec!(0), dec!(1000), dec!(5), dec!(1));
        assert_eq!(d, Decision::None);
    }

    #[test]
    fn no_action_inside_buffer_band() {
        // lower = 950. wallet=960 > 950 and wallet < target+dust → nothing.
        let d = decide(dec!(960), dec!(500), dec!(1000), dec!(5), dec!(1));
        assert_eq!(d, Decision::None);
    }

    #[test]
    fn to_wei_basic_6_decimals() {
        assert_eq!(to_wei(dec!(1.5), 6).unwrap(), U256::from(1_500_000u64));
    }

    #[test]
    fn to_wei_18_decimals() {
        assert_eq!(
            to_wei(dec!(2), 18).unwrap(),
            U256::from(2_000_000_000_000_000_000u128),
        );
    }

    #[test]
    fn to_wei_truncates_excess_precision() {
        // 6 decimals → 1.5000001 truncated to 1.500000 → 1_500_000
        assert_eq!(
            to_wei(dec!(1.5000001), 6).unwrap(),
            U256::from(1_500_000u64),
        );
    }

    #[test]
    fn to_wei_handles_zero() {
        assert_eq!(to_wei(Decimal::ZERO, 18).unwrap(), U256::ZERO);
    }

    #[test]
    fn to_wei_decimal_roundtrip() {
        // u256_to_decimal_with_scale ∘ to_wei should round-trip for tame inputs.
        let original = dec!(123.456789);
        let wei = to_wei(original, 6).unwrap();
        let back = u256_to_decimal_with_scale(wei, 6);
        assert_eq!(back, original);
    }
}
