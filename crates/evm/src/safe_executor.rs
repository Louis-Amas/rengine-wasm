//! Safe (Gnosis Safe) executor.
//!
//! Wraps an outgoing call as a Safe `execTransaction`: builds a
//! [`SafeTransaction`], asks the on-chain Safe for its EIP-712 hash, has a
//! single owner sign it, and broadcasts the `execTransaction` via the
//! underlying provider. The pending tx is forwarded to the
//! [`crate::EvmReader`] receipt-polling pipeline so the same revert decoding
//! / DB logging works for Safe-routed calls.
//!
//! The Safe contract maintains its own nonce (separate from the signer EOA's
//! nonce). We cache it locally and re-fetch from chain on failure, mirroring
//! the engine's approach.

use crate::{
    executor::{PendingTx, TxSettlement},
    revert,
};
use alloy::{
    network::EthereumWallet,
    primitives::{Address, Bytes, U256},
    providers::{Provider, ProviderBuilder, RootProvider},
    rpc::types::TransactionRequest,
    signers::local::PrivateKeySigner,
    sol_types::{SolCall, SolType},
};
use anyhow::{anyhow, bail, Context, Result};
use evm_types::EvmTxRequest;
use rengine_types::ExecutionLabel;
use safe_wallet::{
    contracts::v130::Safe as SafeV130,
    encode_multi_send_data, get_multi_send_call_only_address,
    safe::{SafeSignature, SafeTransaction},
    LocalSigner, MultiSendTx, SafeCallData, SafeClient, SafeTxRequest, TransactionSigner,
    COMPATIBILITY_FALLBACK_HANDLER_V130, FALLBACK_HANDLER_STORAGE_SLOT,
};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use tokio::sync::{mpsc::Sender, oneshot};
use tracing::{info, warn};

/// Cached Safe nonce. Safe transactions consume a contract-internal nonce
/// (`Safe.nonce()`) that is independent of the owner EOA's nonce.
#[derive(Debug, Default)]
pub struct SafeNonceCache {
    nonce: AtomicU64,
    initialized: AtomicBool,
}

impl SafeNonceCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Increment and return the previous value.
    pub fn get_and_increment(&self) -> u64 {
        self.nonce.fetch_add(1, Ordering::SeqCst)
    }

    /// Read the cached value without consuming it. Used for gas estimation.
    pub fn peek(&self) -> u64 {
        self.nonce.load(Ordering::SeqCst)
    }

    pub fn reset(&self, nonce: u64) {
        self.nonce.store(nonce, Ordering::SeqCst);
        self.initialized.store(true, Ordering::SeqCst);
    }

    pub fn invalidate(&self) {
        self.initialized.store(false, Ordering::SeqCst);
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::SeqCst)
    }
}

/// Executes calls through a Gnosis Safe with a single owner signer.
///
/// Holds two provider handles:
/// - `send_provider` is wallet-filled and used for `send_transaction`. The
///   `Arc<dyn Provider>` form is fine because only object-safe methods are
///   called on it.
/// - `read_provider` is a bare [`RootProvider`] passed to [`SafeClient`] for
///   contract reads. Kept concrete because the auto-derived `Provider` impl
///   for `Arc<dyn Provider>` requires `Sized`, which trait objects don't
///   satisfy.
pub struct SafeExecutor {
    pub safe_address: Address,
    pub multi_send_address: Address,
    pub chain_id: u64,
    pub send_provider: Arc<dyn Provider + Send + Sync>,
    pub read_provider: RootProvider,
    pub signer: Arc<dyn TransactionSigner>,
    pub safe_nonce: Arc<SafeNonceCache>,
    pub pending_tx_tx: Sender<PendingTx>,
}

impl SafeExecutor {
    /// Construct from a private key. Initializes the Safe nonce cache from chain.
    pub async fn new(
        rpc_url: String,
        private_key: String,
        safe_address: Address,
        chain_id: u64,
        safe_nonce: Arc<SafeNonceCache>,
        pending_tx_tx: Sender<PendingTx>,
    ) -> Result<Self> {
        let signer: PrivateKeySigner = private_key
            .parse()
            .map_err(|e| anyhow!("failed to parse private key: {e}"))?;
        let owner_address = signer.address();
        let wallet = EthereumWallet::from(signer.clone());
        let url: url::Url = rpc_url
            .parse()
            .map_err(|e| anyhow!("failed to parse rpc url: {e}"))?;

        let send_provider = ProviderBuilder::new()
            .wallet(wallet)
            .connect_http(url.clone());
        let send_provider: Arc<dyn Provider + Send + Sync> = Arc::new(send_provider);
        let read_provider = RootProvider::new_http(url);

        let safe_signer: Arc<dyn TransactionSigner> = Arc::new(LocalSigner::new(signer));

        let multi_send_address = get_multi_send_call_only_address(chain_id as u32);
        let executor = Self {
            safe_address,
            multi_send_address,
            chain_id,
            send_provider,
            read_provider,
            signer: safe_signer,
            safe_nonce,
            pending_tx_tx,
        };

        executor
            .ensure_owner_is_safe_owner(owner_address)
            .await
            .context("verifying signer is a Safe owner")?;
        executor.initialize_safe_nonce().await?;

        Ok(executor)
    }

    /// Construct from an existing [`RootProvider`] and a pre-built signer.
    ///
    /// The provider is used both for reads (passed by clone to
    /// [`SafeClient`]) and as the underlying handle for sends. The caller is
    /// responsible for ensuring the provider has a wallet filler if it
    /// should auto-sign outgoing transactions.
    pub async fn new_with_provider(
        provider: RootProvider,
        signer: Arc<dyn TransactionSigner>,
        safe_address: Address,
        chain_id: u64,
        safe_nonce: Arc<SafeNonceCache>,
        pending_tx_tx: Sender<PendingTx>,
    ) -> Result<Self> {
        let multi_send_address = get_multi_send_call_only_address(chain_id as u32);
        let send_provider: Arc<dyn Provider + Send + Sync> = Arc::new(provider.clone());
        let executor = Self {
            safe_address,
            multi_send_address,
            chain_id,
            send_provider,
            read_provider: provider,
            signer,
            safe_nonce,
            pending_tx_tx,
        };
        executor.initialize_safe_nonce().await?;
        Ok(executor)
    }

    fn safe_client(&self) -> SafeClient<RootProvider, alloy::network::Ethereum> {
        SafeClient::new(self.safe_address, self.read_provider.clone())
    }

    async fn ensure_owner_is_safe_owner(&self, owner: Address) -> Result<()> {
        let client = self.safe_client();
        let is_owner = client.is_owner(owner).await?;
        if !is_owner {
            bail!(
                "signer {owner} is not an owner of Safe {}",
                self.safe_address
            );
        }
        Ok(())
    }

    async fn initialize_safe_nonce(&self) -> Result<()> {
        if self.safe_nonce.is_initialized() {
            return Ok(());
        }
        let onchain = self
            .safe_client()
            .get_nonce()
            .await
            .context("fetching initial Safe nonce")?;
        self.safe_nonce.reset(onchain.to::<u64>());
        Ok(())
    }

    /// Refresh the Safe nonce cache from chain. Call on failures so the next
    /// transaction reads the authoritative value.
    pub async fn refresh_safe_nonce(&self) -> Result<u64> {
        let onchain = self.safe_client().get_nonce().await?;
        let n = onchain.to::<u64>();
        self.safe_nonce.reset(n);
        Ok(n)
    }

    /// Build a single-call `SafeTransaction` (no MultiSend wrapping).
    pub fn build_single_call_tx(
        &self,
        to: Address,
        value: U256,
        data: Bytes,
        nonce: U256,
    ) -> SafeTransaction {
        SafeTransaction::new(to, value, data, nonce)
    }

    /// Build a `MultiSend`-wrapped `SafeTransaction` from a list of inner calls.
    pub fn build_multi_send_tx(&self, calls: &[SafeCallData], nonce: U256) -> SafeTransaction {
        let txs: Vec<MultiSendTx> = calls
            .iter()
            .map(|c| MultiSendTx {
                operation: c.operation.into(),
                to: c.to,
                value: c.value,
                data: c.data.clone(),
            })
            .collect();
        let encoded = encode_multi_send_data(&txs);
        self.safe_client()
            .build_multi_send_tx(self.multi_send_address, encoded, nonce)
    }

    /// Sign and execute a [`SafeTransaction`]. The pending transaction is
    /// forwarded to the executor's receipt-polling pipeline so the result is
    /// surfaced via the returned `oneshot::Receiver` once mined.
    pub async fn execute_safe_tx(
        &self,
        label: ExecutionLabel,
        safe_tx: SafeTransaction,
    ) -> Result<oneshot::Receiver<Result<TxSettlement>>> {
        let client = self.safe_client();
        let hash = client
            .get_transaction_hash(&safe_tx)
            .await
            .context("computing Safe transaction hash")?;
        info!(?hash, nonce = %safe_tx.nonce, "computed Safe tx hash");

        let sig_bytes = self
            .signer
            .sign_hash(hash)
            .await
            .context("signing Safe transaction hash")?;
        let signature = SafeSignature {
            signer: self.signer.address(),
            data: sig_bytes,
        };

        let calldata = client.build_exec_transaction_calldata(&safe_tx, vec![signature]);
        let exec_request = TransactionRequest::default()
            .from(self.signer.address())
            .to(self.safe_address)
            .input(calldata.clone().into());
        let mut exec_request = exec_request;
        exec_request.chain_id = Some(self.chain_id);

        // Estimate fees + gas; surface decoded revert reasons on failure.
        let fees = self
            .send_provider
            .estimate_eip1559_fees()
            .await
            .map_err(|e| anyhow!("failed to estimate fees: {e}"))?;
        exec_request.max_fee_per_gas = Some(fees.max_fee_per_gas);
        exec_request.max_priority_fee_per_gas = Some(fees.max_priority_fee_per_gas);

        let gas_limit = self
            .send_provider
            .estimate_gas(exec_request.clone())
            .await
            .map_err(|e| {
                self.safe_nonce.invalidate();
                anyhow!(
                    "Safe execTransaction gas estimation reverted: {}",
                    revert::reason_from_rpc_error(&e)
                )
            })?;
        exec_request.gas = Some(gas_limit);

        let pending = self
            .send_provider
            .send_transaction(exec_request)
            .await
            .map_err(|e| {
                self.safe_nonce.invalidate();
                anyhow!(
                    "failed to send Safe execTransaction: {}",
                    revert::reason_from_rpc_error(&e)
                )
            })?;
        let tx_hash = *pending.tx_hash();

        let (tx_sender, tx_receiver) = oneshot::channel();
        self.pending_tx_tx
            .send(PendingTx {
                hash: tx_hash,
                // The EVM-level nonce belongs to the signer EOA. The receipt
                // poller only uses this for logging, so reporting 0 is fine.
                nonce: 0,
                from: self.signer.address(),
                to: Some(self.safe_address),
                value: U256::ZERO,
                gas_limit,
                max_fee_per_gas: Some(fees.max_fee_per_gas),
                max_priority_fee_per_gas: Some(fees.max_priority_fee_per_gas),
                data: calldata,
                result_sender: tx_sender,
                label,
                chain_id: self.chain_id,
            })
            .await
            .map_err(|_| anyhow!("failed to enqueue pending Safe tx for monitoring"))?;

        // Refresh the cached nonce on reverts so the next call doesn't reuse
        // a stale value (Safe will reject it).
        let safe_nonce = self.safe_nonce.clone();
        let (caller_tx, caller_rx) = oneshot::channel();
        tokio::spawn(async move {
            let result = match tx_receiver.await {
                Ok(r) => r,
                Err(e) => Err(anyhow!("tx monitor channel closed: {e}")),
            };
            if result.is_err() {
                safe_nonce.invalidate();
            }
            let _ = caller_tx.send(result);
        });

        Ok(caller_rx)
    }

    /// Convenience: build a single-call Safe transaction, consuming the next
    /// nonce, and execute it.
    pub async fn execute_call(
        &self,
        label: ExecutionLabel,
        to: Address,
        value: U256,
        data: Bytes,
    ) -> Result<oneshot::Receiver<Result<TxSettlement>>> {
        self.initialize_safe_nonce().await?;
        let nonce = U256::from(self.safe_nonce.get_and_increment());
        let safe_tx = self.build_single_call_tx(to, value, data, nonce);
        self.execute_safe_tx(label, safe_tx).await
    }

    /// Decode an ABI-encoded [`EvmTxRequest`] (the same payload the regular
    /// `EvmExecutor` accepts) and route it through this Safe.
    pub async fn execute_evm_tx(
        &self,
        label: ExecutionLabel,
        tx: Vec<u8>,
    ) -> Result<oneshot::Receiver<Result<TxSettlement>>> {
        let req = EvmTxRequest::abi_decode(&tx)
            .map_err(|e| anyhow!("failed to decode evm tx request: {e}"))?;
        self.execute_call(label, req.to, req.value, req.data).await
    }

    /// Submit through the Safe and block until the receipt poller settles
    /// the wrapping `execTransaction`. Same contract as
    /// [`crate::executor::EvmExecutor::execute_evm_tx_confirmed`].
    pub async fn execute_evm_tx_confirmed(
        &self,
        label: ExecutionLabel,
        tx: Vec<u8>,
    ) -> Result<TxSettlement> {
        let rx = self.execute_evm_tx(label, tx).await?;
        rx.await
            .map_err(|_| anyhow!("tx monitor channel dropped"))?
    }

    /// Convenience: execute a [`SafeTxRequest`] (possibly batched via `MultiSend`).
    pub async fn execute_request(
        &self,
        label: ExecutionLabel,
        req: &SafeTxRequest,
    ) -> Result<oneshot::Receiver<Result<TxSettlement>>> {
        self.initialize_safe_nonce().await?;
        let nonce = match req.nonce {
            Some(n) => n,
            None => U256::from(self.safe_nonce.get_and_increment()),
        };

        let safe_tx = if req.transactions.len() == 1 {
            let only = &req.transactions[0];
            SafeTransaction {
                to: only.to,
                value: only.value,
                data: only.data.clone(),
                operation: only.operation.into(),
                safe_tx_gas: U256::ZERO,
                base_gas: U256::ZERO,
                gas_price: U256::ZERO,
                gas_token: Address::ZERO,
                refund_receiver: Address::ZERO,
                nonce,
            }
        } else {
            self.build_multi_send_tx(&req.transactions, nonce)
        };

        self.execute_safe_tx(label, safe_tx).await
    }

    /// Ensure the Safe's fallback handler is the canonical v1.3.0
    /// `CompatibilityFallbackHandler`. Without it `Safe.isValidSignature`
    /// returns empty bytes and ERC-1271 authentication silently fails.
    ///
    /// Idempotent: a no-op when already set. On mismatch, broadcasts a Safe
    /// `execTransaction` wrapping `setFallbackHandler(canonical)`.
    pub async fn ensure_fallback_handler(&self) -> Result<()> {
        let desired = COMPATIBILITY_FALLBACK_HANDLER_V130;
        let slot_value = self
            .read_provider
            .get_storage_at(self.safe_address, FALLBACK_HANDLER_STORAGE_SLOT.into())
            .await
            .context("reading Safe fallback handler slot")?;
        let current = Address::from_slice(&slot_value.to_be_bytes::<32>()[12..]);

        if current == desired {
            info!(safe = %self.safe_address, handler = %current, "Safe fallback handler already set");
            return Ok(());
        }

        warn!(
            safe = %self.safe_address,
            current = %current,
            desired = %desired,
            "Safe fallback handler mismatch; updating via execTransaction"
        );

        let calldata = SafeV130::setFallbackHandlerCall { handler: desired }.abi_encode();
        let _rx = self
            .execute_call(
                "set-fallback-handler".into(),
                self.safe_address,
                U256::ZERO,
                Bytes::from(calldata),
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn safe_nonce_cache_basic() {
        let cache = SafeNonceCache::new();
        assert!(!cache.is_initialized());
        cache.reset(5);
        assert!(cache.is_initialized());
        assert_eq!(cache.peek(), 5);
        assert_eq!(cache.get_and_increment(), 5);
        assert_eq!(cache.peek(), 6);
        cache.invalidate();
        assert!(!cache.is_initialized());
    }

    #[test]
    fn build_single_call_tx_uses_call_operation() {
        // We can build this without a live provider — just verify the struct.
        let to = address!("1111111111111111111111111111111111111111");
        let nonce = U256::from(7);
        let tx = SafeTransaction::new(to, U256::ZERO, Bytes::new(), nonce);
        assert_eq!(tx.to, to);
        assert_eq!(tx.nonce, nonce);
        assert_eq!(tx.operation, safe_wallet::safe::Operation::Call);
    }
}
