use crate::native_multicall::NativeMulticallReader;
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
