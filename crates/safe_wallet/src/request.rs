use crate::safe::{encode_multi_send_data, MultiSendTx, Operation};
use alloy::primitives::{Address, Bytes, U256};
use serde::{Deserialize, Serialize};


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafeTxRequest {
    pub safe_address: Address,
    pub multi_send_address: Address,
    pub chain_id: u64,
    pub transactions: Vec<SafeCallData>,

    pub nonce: Option<U256>,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafeCallData {
    pub to: Address,
    #[serde(default)]
    pub value: U256,
    pub data: Bytes,
    #[serde(default)]
    pub operation: SafeOperation,
}


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SafeOperation {
    #[default]
    Call,
    DelegateCall,
}

impl From<SafeOperation> for Operation {
    fn from(op: SafeOperation) -> Self {
        match op {
            SafeOperation::Call => Self::Call,
            SafeOperation::DelegateCall => Self::DelegateCall,
        }
    }
}

impl SafeTxRequest {
    pub const fn new(
        safe_address: Address,
        multi_send_address: Address,
        chain_id: u64,
        transactions: Vec<SafeCallData>,
    ) -> Self {
        Self {
            safe_address,
            multi_send_address,
            chain_id,
            transactions,
            nonce: None,
        }
    }

    pub const fn with_nonce(mut self, nonce: U256) -> Self {
        self.nonce = Some(nonce);
        self
    }


    pub fn encode_multi_send(&self) -> Bytes {
        let txs: Vec<MultiSendTx> = self
            .transactions
            .iter()
            .map(|tx| MultiSendTx {
                operation: tx.operation.into(),
                to: tx.to,
                value: tx.value,
                data: tx.data.clone(),
            })
            .collect();

        encode_multi_send_data(&txs)
    }
}

impl SafeCallData {
    pub fn call(to: Address, data: impl Into<Bytes>) -> Self {
        Self {
            to,
            value: U256::ZERO,
            data: data.into(),
            operation: SafeOperation::Call,
        }
    }

    pub fn call_with_value(to: Address, value: U256, data: impl Into<Bytes>) -> Self {
        Self {
            to,
            value,
            data: data.into(),
            operation: SafeOperation::Call,
        }
    }

    pub fn delegate_call(to: Address, data: impl Into<Bytes>) -> Self {
        Self {
            to,
            value: U256::ZERO,
            data: data.into(),
            operation: SafeOperation::DelegateCall,
        }
    }
}
