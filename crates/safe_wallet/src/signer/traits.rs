//! `TransactionSigner` — backend-agnostic signing trait.
//!
//! Abstracts over local private keys, cloud KMS, Safe-wrapped owners, etc.
//! The default `sign` implementation forwards to `sign_hash`; backends that
//! need EIP-712 wrapping (like [`SafeSigner`]) override it.
//!
//! [`SafeSigner`]: super::SafeSigner

use alloy::primitives::{keccak256, Address, Bytes, FixedBytes};
use anyhow::Result;
use async_trait::async_trait;

#[async_trait]
pub trait TransactionSigner: Send + Sync {
    /// The signer's on-chain identity.
    fn address(&self) -> Address;

    /// Sign a 32-byte hash. Returns a 65-byte `r || s || v` signature.
    async fn sign_hash(&self, hash: FixedBytes<32>) -> Result<Bytes>;

    /// Sign a digest for off-chain verification (ERC-1271). EOAs pass through
    /// to [`sign_hash`]; Safe wrappers re-hash through the Safe's EIP-712
    /// `SafeMessage` so `Safe.isValidSignature(digest, blob)` recovers the
    /// owner.
    ///
    /// [`sign_hash`]: TransactionSigner::sign_hash
    async fn sign(&self, hash: FixedBytes<32>) -> Result<Bytes> {
        self.sign_hash(hash).await
    }

    /// Sign typed data (EIP-712): `keccak256("\x19\x01" || domain || struct)`.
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

/// A fixed-signature mock signer for tests.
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[tokio::test]
    async fn mock_signer_returns_fixed_signature() {
        let addr = address!("1234567890123456789012345678901234567890");
        let sig = vec![0u8; 65];
        let signer = MockSigner::new(addr, sig);

        assert_eq!(signer.address(), addr);
        let result = signer.sign_hash(FixedBytes::ZERO).await.unwrap();
        assert_eq!(result.len(), 65);
    }
}
