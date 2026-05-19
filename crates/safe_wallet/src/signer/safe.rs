//! `SafeSigner` — single-owner ERC-1271 signer that produces signatures the
//! Safe's `isValidSignature` will accept.
//!
//! `sign_hash` passes through to the owner (used on the on-chain
//! `execTransaction` path — Safe recovers against the `safeTxHash` directly).
//! `sign` wraps the digest in Safe's `SafeMessage` EIP-712 envelope and signs
//! that, so `Safe.isValidSignature(digest, sig)` recovers the owner inside
//! `checkSignatures`. Requires Safe v1.3+
//! (`EIP712Domain(uint256 chainId,address verifyingContract)`).

use std::sync::Arc;

use alloy::{
    primitives::{Address, Bytes, FixedBytes},
    sol,
    sol_types::{eip712_domain, SolStruct},
};
use anyhow::{ensure, Result};
use async_trait::async_trait;

use super::traits::TransactionSigner;

sol! {
    /// `SafeMessage(bytes message)` from Safe's `CompatibilityFallbackHandler`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signer::traits::MockSigner;
    use alloy::primitives::{address, b256};

    fn mock_owner(addr: Address) -> Arc<dyn TransactionSigner> {
        let mut sig = vec![0u8; 65];
        sig[12..32].copy_from_slice(addr.as_slice());
        sig[64] = 27;
        Arc::new(MockSigner::new(addr, sig))
    }

    #[tokio::test]
    async fn address_returns_safe() {
        let safe = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let signer = SafeSigner::new(
            safe,
            1,
            mock_owner(address!("1111111111111111111111111111111111111111")),
        );
        assert_eq!(signer.address(), safe);
    }

    #[tokio::test]
    async fn sign_hash_passes_through_to_owner() {
        let owner_addr = address!("1111111111111111111111111111111111111111");
        let signer = SafeSigner::new(
            address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            1,
            mock_owner(owner_addr),
        );
        let sig = signer.sign_hash(FixedBytes::ZERO).await.unwrap();
        assert_eq!(sig.len(), 65);
        assert_eq!(&sig[12..32], owner_addr.as_slice());
        assert_eq!(sig[64], 27);
    }

    /// Safe's on-chain `domainSeparator()` for this Safe+chain must match what
    /// alloy's `eip712_domain!` produces — otherwise `isValidSignature` will
    /// never recover the correct owner.
    #[test]
    fn domain_separator_matches_arbitrum_safe_v1_3_0() {
        let expected = b256!("22e703e66c70969ce64db639683abc5b9cef2952c879c46fd88034ea534202b7");
        let domain = eip712_domain! {
            chain_id: 42161u64,
            verifying_contract: address!("9BbadFf0f992f1cB1CF856A58F81240eBAC7476e"),
        };
        assert_eq!(domain.separator(), expected);
    }

    #[test]
    fn safe_message_hash_is_nonzero_and_input_dependent() {
        let signer = SafeSigner::new(
            address!("9BbadFf0f992f1cB1CF856A58F81240eBAC7476e"),
            42161,
            mock_owner(address!("2002d368c670f5dB65f732152F8887677933D830")),
        );
        let h1 = signer.safe_message_hash(b256!(
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        ));
        let h2 = signer.safe_message_hash(FixedBytes::ZERO);
        assert_ne!(h1, FixedBytes::<32>::ZERO);
        assert_ne!(h1, h2);
    }
}
