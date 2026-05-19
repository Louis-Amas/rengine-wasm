//! Generic ERC20 allowance multicall.
//!
//! Batches `IERC20.allowance(owner, spender)` for every
//! (account, spender, token) triple and emits [`Action::SetIndicator`].
//!
//! Indicator key format:
//! `evm-allowance-{chain_id}-{account}-{spender}-{token_address}`.

use alloy::{
    primitives::{Address, U256},
    providers::bindings::IMulticall3::{Call3, Result as MulticallResult},
    sol,
    sol_types::{SolCall, SolValue},
};
use anyhow::Result;
use evm_types::u256_to_decimal_with_scale;
use rengine_config::TokenConfig;
use rengine_types::{evm::MulticallPluginConfig, Action};

use crate::native_multicall::NativeMulticallReader;

sol! {
    function allowance(address owner, address spender) external view returns (uint256);
}

#[derive(Debug, Clone)]
pub struct GenericAllowanceConfig {
    pub chain_id: u64,
    pub accounts: Vec<Address>,
    pub spenders: Vec<Address>,
    pub tokens: Vec<TokenConfig>,
    pub every_x_block: u64,
}

pub struct GenericAllowanceMulticall {
    config: GenericAllowanceConfig,
}

impl GenericAllowanceMulticall {
    pub const fn new(config: GenericAllowanceConfig) -> Self {
        Self { config }
    }

    fn allowance_key(&self, account: Address, spender: Address, token: Address) -> String {
        format!(
            "evm-allowance-{}-{account}-{spender}-{token}",
            self.config.chain_id
        )
    }
}

impl NativeMulticallReader for GenericAllowanceMulticall {
    fn config(&self) -> MulticallPluginConfig {
        MulticallPluginConfig {
            every_x_block: self.config.every_x_block,
        }
    }

    fn requests(&self) -> Vec<Call3> {
        let mut calls = Vec::with_capacity(
            self.config.accounts.len() * self.config.spenders.len() * self.config.tokens.len(),
        );

        for account in &self.config.accounts {
            for spender in &self.config.spenders {
                for token in &self.config.tokens {
                    calls.push(Call3 {
                        target: token.address,
                        allowFailure: true,
                        callData: allowanceCall {
                            owner: *account,
                            spender: *spender,
                        }
                        .abi_encode()
                        .into(),
                    });
                }
            }
        }

        calls
    }

    fn handle(&self, results: &[MulticallResult]) -> Result<Vec<Action>> {
        let mut actions = Vec::new();
        let mut it = results.iter();

        for account in &self.config.accounts {
            for spender in &self.config.spenders {
                for token in &self.config.tokens {
                    let Some(result) = it.next() else { break };
                    if !result.success {
                        continue;
                    }
                    let Ok(raw) = U256::abi_decode(&result.returnData) else {
                        continue;
                    };
                    let key = self.allowance_key(*account, *spender, token.address);
                    actions.push(Action::SetIndicator(
                        key.into(),
                        u256_to_decimal_with_scale(raw, token.decimals.into()),
                    ));
                }
            }
        }

        Ok(actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::{primitives::U256, sol_types::SolValue};

    fn cfg() -> GenericAllowanceConfig {
        GenericAllowanceConfig {
            chain_id: 1,
            accounts: vec![alloy::primitives::address!(
                "0x1111111111111111111111111111111111111111"
            )],
            spenders: vec![alloy::primitives::address!(
                "0x2222222222222222222222222222222222222222"
            )],
            tokens: vec![TokenConfig {
                address: alloy::primitives::address!(
                    "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
                ),
                decimals: 6,
                symbol: None,
            }],
            every_x_block: 1,
        }
    }

    #[test]
    fn requests_count_is_account_x_spender_x_token() {
        let reader = GenericAllowanceMulticall::new(cfg());
        assert_eq!(reader.requests().len(), 1);
    }

    #[test]
    fn handle_decodes_allowance() {
        let reader = GenericAllowanceMulticall::new(cfg());
        let approval = U256::from(500u64);
        let results = vec![MulticallResult {
            success: true,
            returnData: approval.abi_encode().into(),
        }];

        let actions = reader.handle(&results).unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::SetIndicator(_, _)));
    }
}
