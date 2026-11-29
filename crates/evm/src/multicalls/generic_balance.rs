use crate::native_multicall::NativeMulticallReader;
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

sol! {
    function balanceOf(address account) external view returns (uint256);
}


pub const NATIVE_ADDRESS: Address =
    alloy::primitives::address!("0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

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
        let mut calls =
            Vec::with_capacity(self.config.accounts.len() * (1 + self.config.tokens.len()));

        for account in &self.config.accounts {

            calls.push(Call3 {
                target: self.config.multicall_address,
                allowFailure: true,
                callData: getEthBalanceCall { addr: *account }.abi_encode().into(),
            });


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
