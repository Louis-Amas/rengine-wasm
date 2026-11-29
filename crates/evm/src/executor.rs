use alloy::{
    hex,
    network::EthereumWallet,
    primitives::{Bytes, B256},
    providers::{Provider, ProviderBuilder, RootProvider},
    rpc::types::TransactionRequest,
    signers::local::PrivateKeySigner,
    sol_types::SolType,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use evm_types::EvmTxRequest;
use rengine_metrics::counters::increment_counter;
use rengine_types::{
    db::{EvmTxDb, Record},
    ExecutionLock, Venue,
};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tokio::sync::{mpsc::Sender, oneshot};
use tracing::warn;

#[derive(Debug)]
pub struct PendingTx {
    pub hash: B256,
    pub nonce: u64,
    pub from: alloy::primitives::Address,
    pub to: Option<alloy::primitives::Address>,
    pub value: alloy::primitives::U256,
    pub gas_limit: u64,
    pub max_fee_per_gas: Option<u128>,
    pub max_priority_fee_per_gas: Option<u128>,
    pub data: Bytes,
    pub result_sender: oneshot::Sender<Result<()>>,
    pub lock: ExecutionLock,
    pub chain_id: u64,
}

#[derive(Debug, Default)]
pub struct NonceManager {
    nonce: std::sync::OnceLock<AtomicU64>,
}

impl NonceManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn init(&self, nonce: u64) {
        let cell = self.nonce.get_or_init(|| AtomicU64::new(nonce));
        cell.store(nonce, Ordering::SeqCst);
    }

    pub fn get_and_increment(&self) -> u64 {
        self.nonce
            .get()
            .expect("NonceManager used before init")
            .fetch_add(1, Ordering::SeqCst)
    }

    pub fn reset(&self, nonce: u64) {
        self.init(nonce);
    }

    pub fn set_initialized(&self) {
        let _ = self.nonce.get_or_init(|| AtomicU64::new(0));
    }

    pub fn peek(&self) -> Option<u64> {
        self.nonce.get().map(|n| n.load(Ordering::SeqCst))
    }

    pub fn is_initialized(&self) -> bool {
        self.nonce.get().is_some()
    }
}

pub struct EvmExecutor {
    pub provider: Arc<dyn Provider + Send + Sync>,
    pub nonce_manager: Arc<NonceManager>,
    pub pending_tx_tx: Sender<PendingTx>,
    pub from: alloy::primitives::Address,
    pub chain_id: u64,
    pub venue: Venue,
}


fn is_nonce_too_low<E: std::fmt::Display>(err: &E) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("nonce too low")
}

impl EvmExecutor {
    pub async fn new(
        rpc_url: String,
        private_key: String,
        nonce_manager: Arc<NonceManager>,
        pending_tx_tx: Sender<PendingTx>,
        chain_id: u64,
        venue: Venue,
    ) -> Result<Self> {
        let signer: PrivateKeySigner = private_key
            .parse()
            .map_err(|e| anyhow!("failed to parse private key: {e}"))?;
        let from = signer.address();
        let wallet = EthereumWallet::from(signer);

        let provider = ProviderBuilder::new().wallet(wallet).connect_http(
            rpc_url
                .parse()
                .map_err(|e| anyhow!("failed to parse rpc url: {e}"))?,
        );

        if !nonce_manager.is_initialized() {
            let nonce = provider
                .get_transaction_count(from)
                .await
                .map_err(|e| anyhow!("failed to fetch nonce: {e}"))?;
            nonce_manager.reset(nonce);
            nonce_manager.set_initialized();
        }

        Ok(Self {
            provider: Arc::new(provider),
            nonce_manager,
            pending_tx_tx,
            from,
            chain_id,
            venue,
        })
    }

    pub async fn new_with_provider(
        provider: RootProvider,
        private_key: String,
        pending_tx_tx: Sender<PendingTx>,
        chain_id: u64,
        venue: Venue,
    ) -> Result<Self> {
        let signer: PrivateKeySigner = private_key
            .parse()
            .map_err(|e| anyhow!("failed to parse private key: {e}"))?;
        let from = signer.address();
        let wallet = EthereumWallet::from(signer);

        let provider = ProviderBuilder::new()
            .wallet(wallet)
            .connect_provider(provider);

        let nonce_manager = Arc::new(NonceManager::new());
        let nonce = provider
            .get_transaction_count(from)
            .await
            .map_err(|e| anyhow!("failed to fetch nonce: {e}"))?;
        nonce_manager.reset(nonce);
        nonce_manager.set_initialized();

        Ok(Self {
            provider: Arc::new(provider),
            nonce_manager,
            pending_tx_tx,
            from,
            chain_id,
            venue,
        })
    }

    pub async fn execute_evm_tx(
        &self,
        lock: ExecutionLock,
        tx: Vec<u8>,
    ) -> Result<Option<Record>> {
        let req = EvmTxRequest::abi_decode(&tx)
            .map_err(|e| anyhow!("failed to decode evm tx request: {e}"))?;

        let mut tx_req = TransactionRequest::default()
            .to(req.to)
            .value(req.value)
            .input(req.data.clone().into());

        tx_req.chain_id = Some(self.chain_id);


        let fees = self
            .provider
            .estimate_eip1559_fees()
            .await
            .map_err(|e| anyhow!("failed to estimate fees: {e}"))?;
        tx_req.max_fee_per_gas = Some(fees.max_fee_per_gas);
        tx_req.max_priority_fee_per_gas = Some(fees.max_priority_fee_per_gas);


        let gas_limit = if req.gas_limit != 0 {
            req.gas_limit
        } else {
            match self.provider.estimate_gas(tx_req.clone()).await {
                Ok(gas) => gas,
                Err(e) => {
                    tracing::error!(venue = %self.venue, chain_id = self.chain_id, "failed to estimate gas: {e}");
                    return Ok(Some(Record::EvmTx(EvmTxDb {
                        tx_hash: String::new(),
                        block_number: 0,
                        nonce: 0,
                        from: self.from.to_string(),
                        to: req.to.to_string(),
                        value: req.value.to_string(),
                        gas_limit: 0,
                        gas_price: None,
                        max_fee_per_gas: Some(fees.max_fee_per_gas.to_string()),
                        max_priority_fee_per_gas: Some(fees.max_priority_fee_per_gas.to_string()),
                        data: hex::encode(&req.data),
                        transfers: None,
                        error: Some(format!("failed to estimate gas: {e}")),
                        created_at: Utc::now(),
                    })));
                }
            }
        };

        let mut nonce = self.nonce_manager.get_and_increment();

        tx_req = tx_req.nonce(nonce);
        tx_req.gas = Some(gas_limit);


        let pending = match self.provider.send_transaction(tx_req.clone()).await {
            Ok(pending) => {
                increment_counter(format!("{}|evm", self.venue));
                pending
            }
            Err(e) if is_nonce_too_low(&e) => {
                tracing::warn!(
                    venue = %self.venue,
                    chain_id = self.chain_id,
                    "nonce too low at {nonce}, resyncing and retrying: {e}"
                );
                let current_nonce = self
                    .provider
                    .get_transaction_count(self.from)
                    .await
                    .map_err(|err| anyhow!("failed to fetch nonce after nonce-too-low: {err}"))?;
                self.nonce_manager.reset(current_nonce);
                nonce = self.nonce_manager.get_and_increment();
                tx_req = tx_req.nonce(nonce);
                match self.provider.send_transaction(tx_req.clone()).await {
                    Ok(pending) => {
                        increment_counter(format!("{}|evm", self.venue));
                        pending
                    }
                    Err(e) => {
                        increment_counter(format!("{}|evm", self.venue));
                        tracing::error!(venue = %self.venue, chain_id = self.chain_id, "failed to send transaction after nonce retry: {e}");
                        if let Ok(current_nonce) =
                            self.provider.get_transaction_count(self.from).await
                        {
                            self.nonce_manager.reset(current_nonce);
                        }
                        return Ok(Some(Record::EvmTx(EvmTxDb {
                            tx_hash: String::new(),
                            block_number: 0,
                            nonce,
                            from: self.from.to_string(),
                            to: req.to.to_string(),
                            value: req.value.to_string(),
                            gas_limit,
                            gas_price: None,
                            max_fee_per_gas: Some(fees.max_fee_per_gas.to_string()),
                            max_priority_fee_per_gas: Some(
                                fees.max_priority_fee_per_gas.to_string(),
                            ),
                            data: hex::encode(&req.data),
                            transfers: None,
                            error: Some(e.to_string()),
                            created_at: Utc::now(),
                        })));
                    }
                }
            }
            Err(e) => {
                increment_counter(format!("{}|evm", self.venue));
                tracing::error!(venue = %self.venue, chain_id = self.chain_id, "failed to send transaction: {e}");


                if let Ok(current_nonce) = self.provider.get_transaction_count(self.from).await {
                    self.nonce_manager.reset(current_nonce);
                }
                return Ok(Some(Record::EvmTx(EvmTxDb {
                    tx_hash: String::new(),
                    block_number: 0,
                    nonce,
                    from: self.from.to_string(),
                    to: req.to.to_string(),
                    value: req.value.to_string(),
                    gas_limit,
                    gas_price: None,
                    max_fee_per_gas: Some(fees.max_fee_per_gas.to_string()),
                    max_priority_fee_per_gas: Some(fees.max_priority_fee_per_gas.to_string()),
                    data: hex::encode(&req.data),
                    transfers: None,
                    error: Some(e.to_string()),
                    created_at: Utc::now(),
                })));
            }
        };
        let hash = *pending.tx_hash();

        let (tx_sender, tx_receiver) = oneshot::channel();


        self.pending_tx_tx
            .send(PendingTx {
                hash,
                nonce,
                from: self.from,
                to: Some(req.to),
                value: req.value,
                gas_limit,
                max_fee_per_gas: Some(fees.max_fee_per_gas),
                max_priority_fee_per_gas: Some(fees.max_priority_fee_per_gas),
                data: req.data.clone(),
                result_sender: tx_sender,
                lock,
                chain_id: self.chain_id,
            })
            .await
            .map_err(|_| anyhow!("failed to send pending tx to monitor"))?;


        let provider = self.provider.clone();
        let from = self.from;
        let nonce_manager = self.nonce_manager.clone();
        let venue = self.venue.clone();
        tokio::spawn(async move {
            match tx_receiver.await {
                Ok(Ok(())) => {
                    increment_counter(format!("{}|evm", venue));
                }
                Ok(Err(e)) => {
                    increment_counter(format!("{}|evm", venue));
                    warn!("transaction failed, resetting nonce: {e}");
                    if let Ok(nonce) = provider.get_transaction_count(from).await {
                        nonce_manager.reset(nonce);
                    }
                }
                Err(e) => {
                    increment_counter(format!("{}|evm", venue));
                    warn!("transaction monitor channel closed, resetting nonce: {e}");
                    if let Ok(nonce) = provider.get_transaction_count(from).await {
                        nonce_manager.reset(nonce);
                    }
                }
            }
        });
        Ok(None)
    }
}
