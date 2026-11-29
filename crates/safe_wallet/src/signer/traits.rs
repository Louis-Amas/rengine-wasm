use alloy::primitives::{keccak256, Address, Bytes, FixedBytes};
use anyhow::Result;
use async_trait::async_trait;

#[async_trait]
pub trait TransactionSigner: Send + Sync {

    fn address(&self) -> Address;


    async fn sign_hash(&self, hash: FixedBytes<32>) -> Result<Bytes>;


    async fn sign(&self, hash: FixedBytes<32>) -> Result<Bytes> {
        self.sign_hash(hash).await
    }


    async fn sign_typed_data(
        &self,
        domain_separator: FixedBytes<32>,
        struct_hash: FixedBytes<32>,
    ) -> Result<Bytes> {
        let mut data = Vec::with_capacity(66);
        data.extend_from_slice(b"\x19\x01");
        data.extend_from_slice(domain_separator.as_slice());
        data.extend_from_slice(struct_hash.as_slice());

        let hash = keccak256(&data);
        self.sign_hash(hash).await
    }
}


#[cfg(any(test, feature = "testing"))]
pub struct MockSigner {
    address: Address,
    signature: Bytes,
}

#[cfg(any(test, feature = "testing"))]
impl MockSigner {
    pub fn new(address: Address, signature: impl Into<Bytes>) -> Self {
        Self {
            address,
            signature: signature.into(),
        }
    }
}

#[cfg(any(test, feature = "testing"))]
#[async_trait]
impl TransactionSigner for MockSigner {
    fn address(&self) -> Address {
        self.address
    }

    async fn sign_hash(&self, _hash: FixedBytes<32>) -> Result<Bytes> {
        Ok(self.signature.clone())
    }
}
