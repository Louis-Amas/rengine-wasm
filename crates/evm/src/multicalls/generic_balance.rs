//! Generic native + ERC20 balance multicall.
//!
//! Batches `IMulticall3.getEthBalance(addr)` and `IERC20.balanceOf(addr)` for
//! every (account, token) pair into a single `aggregate3` call and emits
//! [`Action::SetIndicator`] with the resulting balance.
//!
//! Indicator key format:
//! `evm-balance-{chain_id}-{account}-{token_address}` where `token_address`
//! is `0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE` for the native asset.

use alloy::{
    primitives::{Address, U256},
    providers::bindings::IMulticall3::{getEthBalanceCall, Call3, Result as MulticallResult},
    sol,
    sol_types::{SolCall, SolValue},
};
use anyhow::Result;
use evm_types::u256_to_decimal_with_scale;
use rengine_config::TokenConfig;
use rengine_types::{evm::MulticallPluginConfig, Action};

use crate::native_multicall::NativeMulticallReader;

sol! {
    function balanceOf(address account) external view returns (uint256);
}

/// Canonical "this is the native asset" pseudo-address. Matches
/// `rebalancer_v2`'s convention so downstream consumers can treat native and
/// ERC20 balances uniformly.
pub const NATIVE_ADDRESS: Address = alloy::primitives::address!(
    "0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE"
);

#[derive(Debug, Clone)]
pub struct GenericBalanceConfig {
    pub chain_id: u64,
    pub multicall_address: Address,
    pub accounts: Vec<Address>,
    pub tokens: Vec<TokenConfig>,
    pub every_x_block: u64,
}

pub struct GenericBalanceMulticall {
    config: GenericBalanceConfig,
}

impl GenericBalanceMulticall {
    pub const fn new(config: GenericBalanceConfig) -> Self {
        Self { config }
    }

    fn balance_key(&self, account: Address, token: Address) -> String {
        format!("evm-balance-{}-{account}-{token}", self.config.chain_id)
    }
}

impl NativeMulticallReader for GenericBalanceMulticall {
    fn config(&self) -> MulticallPluginConfig {
        MulticallPluginConfig {
            every_x_block: self.config.every_x_block,
        }
    }

    fn requests(&self) -> Vec<Call3> {
        let mut calls = Vec::with_capacity(
            self.config.accounts.len() * (1 + self.config.tokens.len()),
        );

        for account in &self.config.accounts {
            // Native balance via Multicall3's helper.
            calls.push(Call3 {
                target: self.config.multicall_address,
                allowFailure: true,
                callData: getEthBalanceCall { addr: *account }.abi_encode().into(),
            });

            // ERC20 balanceOf for every configured token.
            for token in &self.config.tokens {
                calls.push(Call3 {
                    target: token.address,
                    allowFailure: true,
                    callData: balanceOfCall { account: *account }.abi_encode().into(),
                });
            }
        }

        calls
    }

    fn handle(&self, results: &[MulticallResult]) -> Result<Vec<Action>> {
        let mut actions = Vec::new();
        let mut it = results.iter();

        for account in &self.config.accounts {
            // Native first.
            if let Some(result) = it.next() {
                if result.success {
                    if let Ok(raw) = U256::abi_decode(&result.returnData) {
                        let key = self.balance_key(*account, NATIVE_ADDRESS);
                        actions.push(Action::SetIndicator(
                            key.into(),
                            u256_to_decimal_with_scale(raw, 18),
                        ));
                    }
                }
            }

            // Then each token.
            for token in &self.config.tokens {
                let Some(result) = it.next() else { break };
                if !result.success {
                    continue;
                }
                let Ok(raw) = U256::abi_decode(&result.returnData) else {
                    continue;
                };
                let key = self.balance_key(*account, token.address);
                actions.push(Action::SetIndicator(
                    key.into(),
                    u256_to_decimal_with_scale(raw, token.decimals.into()),
                ));
            }
        }

        Ok(actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::{primitives::U256, sol_types::SolValue};

    fn cfg() -> GenericBalanceConfig {
        GenericBalanceConfig {
            chain_id: 1,
            multicall_address: alloy::primitives::address!(
                "0xcA11bde05977b3631167028862bE2a173976CA11"
            ),
            accounts: vec![alloy::primitives::address!(
                "0x1111111111111111111111111111111111111111"
            )],
            tokens: vec![TokenConfig {
                address: alloy::primitives::address!(
                    "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
                ),
                decimals: 6,
                symbol: Some("USDC".into()),
            }],
            every_x_block: 1,
        }
    }

    #[test]
    fn requests_count_is_one_native_plus_one_per_token_per_account() {
        let reader = GenericBalanceMulticall::new(cfg());
        let calls = reader.requests();
        assert_eq!(calls.len(), 1 * (1 + 1));
    }

    #[test]
    fn handle_emits_set_indicator_for_native_and_token() {
        let reader = GenericBalanceMulticall::new(cfg());
        let one_eth = U256::from(1_000_000_000_000_000_000u128);
        let one_usdc = U256::from(1_000_000u64);
        let results = vec![
            MulticallResult {
                success: true,
                returnData: one_eth.abi_encode().into(),
            },
            MulticallResult {
                success: true,
                returnData: one_usdc.abi_encode().into(),
            },
        ];

        let actions = reader.handle(&results).unwrap();
        assert_eq!(actions.len(), 2);
        for action in &actions {
            assert!(matches!(action, Action::SetIndicator(_, _)));
        }
    }
}
