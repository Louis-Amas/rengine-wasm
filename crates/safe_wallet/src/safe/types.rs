//! Safe transaction primitives — `SafeTransaction`, `Operation`, `SafeSignature`, `MultiSendTx`.

use alloy::primitives::{Address, Bytes, U256};
use anyhow::{bail, Error};
use serde::{Deserialize, Serialize};

/// Safe `Operation` enum: matches the on-chain `Enum.Operation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum Operation {
    #[default]
    Call = 0,
    DelegateCall = 1,
}

impl From<Operation> for u8 {
    fn from(op: Operation) -> Self {
        op as Self
    }
}

impl TryFrom<u8> for Operation {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Call),
            1 => Ok(Self::DelegateCall),
            v => bail!("invalid Safe operation: {v}"),
        }
    }
}

/// A Safe transaction ready for hashing and execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafeTransaction {
    pub to: Address,
    pub value: U256,
    pub data: Bytes,
    pub operation: Operation,
    pub safe_tx_gas: U256,
    pub base_gas: U256,
    pub gas_price: U256,
    pub gas_token: Address,
    pub refund_receiver: Address,
    pub nonce: U256,
}

impl SafeTransaction {
    /// Build a minimal Safe transaction with no gas refund handling.
    pub const fn new(to: Address, value: U256, data: Bytes, nonce: U256) -> Self {
        Self {
            to,
            value,
            data,
            operation: Operation::Call,
            safe_tx_gas: U256::ZERO,
            base_gas: U256::ZERO,
            gas_price: U256::ZERO,
            gas_token: Address::ZERO,
            refund_receiver: Address::ZERO,
            nonce,
        }
    }

    /// Build a Safe `DelegateCall` transaction.
    pub const fn delegate_call(to: Address, data: Bytes, nonce: U256) -> Self {
        Self {
            to,
            value: U256::ZERO,
            data,
            operation: Operation::DelegateCall,
            safe_tx_gas: U256::ZERO,
            base_gas: U256::ZERO,
            gas_price: U256::ZERO,
            gas_token: Address::ZERO,
            refund_receiver: Address::ZERO,
            nonce,
        }
    }
}

/// One signature in a Safe `signatures` blob. Safe expects them concatenated
/// in ascending order by `signer` — see [`SafeClient::build_exec_transaction_calldata`].
///
/// [`SafeClient::build_exec_transaction_calldata`]: crate::safe::SafeClient::build_exec_transaction_calldata
#[derive(Debug, Clone)]
pub struct SafeSignature {
    pub signer: Address,
    /// 65-byte raw signature (r || s || v).
    pub data: Bytes,
}

impl SafeSignature {
    pub fn new(signer: Address, data: impl Into<Bytes>) -> Self {
        Self {
            signer,
            data: data.into(),
        }
    }

    /// "Approved hash" signature: indicates the owner has approved this hash
    /// via `approveHash`. Encoded as `r = signer (left-padded)`, `s = 0`, `v = 1`.
    pub fn approved_hash(signer: Address) -> Self {
        let mut data = vec![0u8; 65];
        data[12..32].copy_from_slice(signer.as_slice());
        data[64] = 1;
        Self {
            signer,
            data: data.into(),
        }
    }
}

/// A single transaction in a `MultiSend` batch.
#[derive(Debug, Clone)]
pub struct MultiSendTx {
    pub operation: Operation,
    pub to: Address,
    pub value: U256,
    pub data: Bytes,
}

impl MultiSendTx {
    /// Encode this transaction in `MultiSend`'s packed format:
    /// `op (1) || to (20) || value (32) || data.len() (32) || data`.
    pub fn encode(&self) -> Vec<u8> {
        let mut encoded = Vec::with_capacity(85 + self.data.len());
        encoded.push(self.operation as u8);
        encoded.extend_from_slice(self.to.as_slice());
        encoded.extend_from_slice(&self.value.to_be_bytes::<32>());
        encoded.extend_from_slice(&U256::from(self.data.len()).to_be_bytes::<32>());
        encoded.extend_from_slice(&self.data);
        encoded
    }
}

/// Concatenate the packed encodings of every transaction.
pub fn encode_multi_send_data(transactions: &[MultiSendTx]) -> Bytes {
    let mut encoded = Vec::new();
    for tx in transactions {
        encoded.extend(tx.encode());
    }
    encoded.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn safe_transaction_new() {
        let to = address!("1234567890123456789012345678901234567890");
        let tx = SafeTransaction::new(to, U256::from(1000), Bytes::new(), U256::ZERO);
        assert_eq!(tx.to, to);
        assert_eq!(tx.value, U256::from(1000));
        assert_eq!(tx.operation, Operation::Call);
    }

    #[test]
    fn multi_send_tx_encodes_to_expected_length() {
        let tx = MultiSendTx {
            operation: Operation::Call,
            to: address!("1234567890123456789012345678901234567890"),
            value: U256::from(1000),
            data: Bytes::from_static(&[0x12, 0x34]),
        };
        let encoded = tx.encode();
        // 1 (op) + 20 (addr) + 32 (value) + 32 (len) + 2 (data)
        assert_eq!(encoded.len(), 87);
        assert_eq!(encoded[0], 0);
    }

    #[test]
    fn approved_hash_signature_layout() {
        let signer = address!("1234567890123456789012345678901234567890");
        let sig = SafeSignature::approved_hash(signer);
        assert_eq!(sig.signer, signer);
        assert_eq!(sig.data.len(), 65);
        assert_eq!(sig.data[64], 1);
    }
}
