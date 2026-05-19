//! Local private-key signer.

use alloy::{
    primitives::{Address, Bytes, FixedBytes},
    signers::{local::PrivateKeySigner, Signer},
};
use anyhow::{Context, Result};
use async_trait::async_trait;

use super::traits::TransactionSigner;

/// Wraps alloy's `PrivateKeySigner` and adapts it to [`TransactionSigner`].
pub struct LocalSigner {
    signer: PrivateKeySigner,
    address: Address,
}

impl LocalSigner {
    #[allow(clippy::missing_const_for_fn)]
    pub fn new(signer: PrivateKeySigner) -> Self {
        let address = signer.address();
        Self { signer, address }
    }

    pub const fn address(&self) -> Address {
        self.address
    }

    pub const fn inner(&self) -> &PrivateKeySigner {
        &self.signer
    }
}

#[async_trait]
impl TransactionSigner for LocalSigner {
    fn address(&self) -> Address {
        self.address
    }

    async fn sign_hash(&self, hash: FixedBytes<32>) -> Result<Bytes> {
        let signature = self
            .signer
            .sign_hash(&hash)
            .await
            .context("failed to sign hash with local signer")?;

        // Encode as legacy `r || s || v` (v in {27, 28}).
        let mut bytes = Vec::with_capacity(65);
        bytes.extend_from_slice(signature.r().to_be_bytes::<32>().as_slice());
        bytes.extend_from_slice(signature.s().to_be_bytes::<32>().as_slice());
        let v_byte = if signature.v() { 28u8 } else { 27u8 };
        bytes.push(v_byte);

        Ok(bytes.into())
    }
}
