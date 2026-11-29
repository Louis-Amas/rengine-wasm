use alloy::primitives::{Address, Bytes, U256};
use anyhow::{bail, Error};
use serde::{Deserialize, Serialize};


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


#[derive(Debug, Clone)]
pub struct SafeSignature {
    pub signer: Address,

    pub data: Bytes,
}

impl SafeSignature {
    pub fn new(signer: Address, data: impl Into<Bytes>) -> Self {
        Self {
            signer,
            data: data.into(),
        }
    }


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


#[derive(Debug, Clone)]
pub struct MultiSendTx {
    pub operation: Operation,
    pub to: Address,
    pub value: U256,
    pub data: Bytes,
}

impl MultiSendTx {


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


pub fn encode_multi_send_data(transactions: &[MultiSendTx]) -> Bytes {
    let mut encoded = Vec::new();
    for tx in transactions {
        encoded.extend(tx.encode());
    }
    encoded.into()
}
