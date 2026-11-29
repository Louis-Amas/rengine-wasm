use super::traits::TransactionSigner;
use alloy::{
    primitives::{Address, Bytes, FixedBytes},
    sol,
    sol_types::{eip712_domain, SolStruct},
};
use anyhow::{ensure, Result};
use async_trait::async_trait;
use std::sync::Arc;

sol! {

    struct SafeMessage {
        bytes message;
    }
}

pub struct SafeSigner {
    safe_address: Address,
    chain_id: u32,
    owner: Arc<dyn TransactionSigner>,
}

impl SafeSigner {
    pub fn new(safe_address: Address, chain_id: u32, owner: Arc<dyn TransactionSigner>) -> Self {
        Self {
            safe_address,
            chain_id,
            owner,
        }
    }

    fn safe_message_hash(&self, data_hash: FixedBytes<32>) -> FixedBytes<32> {
        let domain = eip712_domain! {
            chain_id: self.chain_id as u64,
            verifying_contract: self.safe_address,
        };
        let msg = SafeMessage {
            message: Bytes::copy_from_slice(data_hash.as_slice()),
        };
        msg.eip712_signing_hash(&domain)
    }
}

#[async_trait]
impl TransactionSigner for SafeSigner {
    fn address(&self) -> Address {
        self.safe_address
    }

    async fn sign_hash(&self, hash: FixedBytes<32>) -> Result<Bytes> {
        self.owner.sign_hash(hash).await
    }

    async fn sign(&self, hash: FixedBytes<32>) -> Result<Bytes> {
        let message_hash = self.safe_message_hash(hash);
        let sig = self.owner.sign_hash(message_hash).await?;
        ensure!(
            sig.len() == 65,
            "expected 65-byte signature, got {}",
            sig.len()
        );
        Ok(sig)
    }
}
