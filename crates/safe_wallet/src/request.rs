//! Request-level Safe types for cross-module submission of batched intent.
//!
//! These types are what an executor or strategy passes to the Safe
//! infrastructure — they get translated into a [`SafeTransaction`] plus a
//! `MultiSend` payload at execution time.

use alloy::primitives::{Address, Bytes, U256};
use serde::{Deserialize, Serialize};

use crate::safe::{encode_multi_send_data, MultiSendTx, Operation};

/// Batched intent: execute one or more calls atomically through a Safe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafeTxRequest {
    pub safe_address: Address,
    pub multi_send_address: Address,
    pub chain_id: u64,
    pub transactions: Vec<SafeCallData>,
    /// If unset, the executor reads the live nonce from the Safe contract.
    pub nonce: Option<U256>,
}

/// One call inside a [`SafeTxRequest`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafeCallData {
    pub to: Address,
    #[serde(default)]
    pub value: U256,
    pub data: Bytes,
    #[serde(default)]
    pub operation: SafeOperation,
}

/// Safe operation type — request-side variant. Maps to [`Operation`].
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

    /// Translate to a `MultiSend`-packed byte blob (no `multiSendCall` wrapper).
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn safe_tx_request_construction() {
        let safe = address!("1234567890123456789012345678901234567890");
        let multi_send = address!("2222222222222222222222222222222222222222");

        let txs = vec![
            SafeCallData::call(
                address!("3333333333333333333333333333333333333333"),
                vec![0x12, 0x34],
            ),
            SafeCallData::call_with_value(
                address!("4444444444444444444444444444444444444444"),
                U256::from(1000),
                vec![0x56, 0x78],
            ),
        ];

        let req = SafeTxRequest::new(safe, multi_send, 8453, txs);
        assert_eq!(req.safe_address, safe);
        assert_eq!(req.transactions.len(), 2);
        assert!(req.nonce.is_none());
    }

    #[test]
    fn encode_multi_send_is_non_empty() {
        let req = SafeTxRequest::new(
            address!("1234567890123456789012345678901234567890"),
            address!("2222222222222222222222222222222222222222"),
            8453,
            vec![SafeCallData::call(
                address!("3333333333333333333333333333333333333333"),
                vec![0x12, 0x34],
            )],
        );
        assert!(!req.encode_multi_send().is_empty());
    }
}
