//! On-chain Safe client — read methods (`nonce`, `owners`, `threshold`,
//! `getTransactionHash`) and calldata builders (`execTransaction`, `MultiSend`).

use std::marker::PhantomData;

use alloy::{
    network::Network,
    primitives::{Address, Bytes, FixedBytes, U256},
    providers::Provider,
    sol_types::SolCall,
};
use anyhow::Result;

use super::types::{Operation, SafeSignature, SafeTransaction};
use crate::contracts::{MultiSend, Safe};

/// Client for interacting with a Gnosis Safe.
pub struct SafeClient<P, N: Network> {
    safe_address: Address,
    provider: P,
    _network: PhantomData<N>,
}

impl<P, N> SafeClient<P, N>
where
    P: Provider<N>,
    N: Network,
{
    pub const fn new(safe_address: Address, provider: P) -> Self {
        Self {
            safe_address,
            provider,
            _network: PhantomData,
        }
    }

    pub const fn address(&self) -> Address {
        self.safe_address
    }

    pub const fn provider(&self) -> &P {
        &self.provider
    }

    /// Current on-chain Safe nonce.
    pub async fn get_nonce(&self) -> Result<U256> {
        let safe = Safe::new(self.safe_address, &self.provider);
        Ok(safe.nonce().call().await?)
    }

    pub async fn get_owners(&self) -> Result<Vec<Address>> {
        let safe = Safe::new(self.safe_address, &self.provider);
        Ok(safe.getOwners().call().await?)
    }

    pub async fn get_threshold(&self) -> Result<U256> {
        let safe = Safe::new(self.safe_address, &self.provider);
        Ok(safe.getThreshold().call().await?)
    }

    pub async fn is_owner(&self, owner: Address) -> Result<bool> {
        let safe = Safe::new(self.safe_address, &self.provider);
        Ok(safe.isOwner(owner).call().await?)
    }

    /// EIP-712 hash of the Safe transaction — this is what owners sign.
    pub async fn get_transaction_hash(&self, tx: &SafeTransaction) -> Result<FixedBytes<32>> {
        let safe = Safe::new(self.safe_address, &self.provider);
        let hash = safe
            .getTransactionHash(
                tx.to,
                tx.value,
                tx.data.clone(),
                tx.operation as u8,
                tx.safe_tx_gas,
                tx.base_gas,
                tx.gas_price,
                tx.gas_token,
                tx.refund_receiver,
                tx.nonce,
            )
            .call()
            .await?;
        Ok(hash)
    }

    /// Build the `execTransaction` calldata. Signatures are sorted by signer
    /// address (Safe expects ascending order) and concatenated.
    pub fn build_exec_transaction_calldata(
        &self,
        tx: &SafeTransaction,
        signatures: Vec<SafeSignature>,
    ) -> Bytes {
        let mut sorted_sigs = signatures;
        sorted_sigs.sort_by_key(|s| s.signer);

        let sig_bytes: Vec<u8> = sorted_sigs.iter().flat_map(|s| s.data.to_vec()).collect();

        Safe::execTransactionCall {
            to: tx.to,
            value: tx.value,
            data: tx.data.clone(),
            operation: tx.operation as u8,
            safeTxGas: tx.safe_tx_gas,
            baseGas: tx.base_gas,
            gasPrice: tx.gas_price,
            gasToken: tx.gas_token,
            refundReceiver: tx.refund_receiver,
            signatures: sig_bytes.into(),
        }
        .abi_encode()
        .into()
    }

    /// Has `owner` pre-approved `hash` via `approveHash`?
    pub async fn is_approved_hash(&self, owner: Address, hash: FixedBytes<32>) -> Result<bool> {
        let safe = Safe::new(self.safe_address, &self.provider);
        let approved: U256 = safe.approvedHashes(owner, hash).call().await?;
        Ok(approved == U256::from(1))
    }

    /// Build a `MultiSend`-wrapped Safe transaction. The inner transactions
    /// are expected to be pre-encoded via [`encode_multi_send_data`].
    ///
    /// [`encode_multi_send_data`]: crate::safe::encode_multi_send_data
    pub fn build_multi_send_tx(
        &self,
        multi_send_address: Address,
        encoded_data: Bytes,
        nonce: U256,
    ) -> SafeTransaction {
        let data = MultiSend::multiSendCall {
            transactions: encoded_data,
        }
        .abi_encode()
        .into();

        SafeTransaction {
            to: multi_send_address,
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
