use alloy::providers::bindings::IMulticall3::{Call3, Result as MulticallResult};
use anyhow::Result;
use rengine_types::{evm::MulticallPluginConfig, Action};


pub trait NativeMulticallReader: Send + Sync {

    fn config(&self) -> MulticallPluginConfig;


    fn requests(&self) -> Vec<Call3>;


    fn handle(&self, results: &[MulticallResult]) -> Result<Vec<Action>>;
}
