//! Safe deployer — used for tests and one-off Safe creation.

use alloy::{
    network::{AnyNetwork, ReceiptResponse, TransactionBuilder},
    primitives::{keccak256, Address, Bytes, U256},
    providers::Provider,
    rpc::types::TransactionRequest,
    sol_types::SolCall,
};
use anyhow::{anyhow, bail, Context, Result};

use crate::contracts::{v130, Safe, SafeProxyFactory};

pub struct SafeDeployer<P> {
    provider: P,
}

impl<P> SafeDeployer<P>
where
    P: Provider<AnyNetwork>,
{
    pub const fn new(provider: P) -> Self {
        Self { provider }
    }

    pub const fn provider(&self) -> &P {
        &self.provider
    }

    async fn deploy_contract(&self, bytecode: &[u8]) -> Result<Address> {
        let tx = TransactionRequest::default().with_deploy_code(Bytes::copy_from_slice(bytecode));
        let receipt = self
            .provider
            .send_transaction(tx.into())
            .await
            .context("failed to send deployment transaction")?
            .get_receipt()
            .await
            .context("failed to get deployment receipt")?;

        receipt
            .contract_address()
            .ok_or_else(|| anyhow!("no contract address in receipt"))
    }

    pub async fn deploy_safe_singleton(&self, bytecode: &[u8]) -> Result<Address> {
        self.deploy_contract(bytecode).await
    }

    pub async fn deploy_proxy_factory(&self, bytecode: &[u8]) -> Result<Address> {
        self.deploy_contract(bytecode).await
    }

    /// Deploy a Safe v1.5.0 proxy.
    pub async fn create_safe(
        &self,
        factory_address: Address,
        singleton_address: Address,
        owners: Vec<Address>,
        threshold: u64,
    ) -> Result<Address> {
        validate_owners_and_threshold(&owners, threshold)?;

        let setup_data = Safe::setupCall {
            _owners: owners,
            _threshold: U256::from(threshold),
            to: Address::ZERO,
            data: Bytes::new(),
            fallbackHandler: Address::ZERO,
            paymentToken: Address::ZERO,
            payment: U256::ZERO,
            paymentReceiver: Address::ZERO,
        }
        .abi_encode();

        let salt = timestamp_salt();

        let factory = SafeProxyFactory::new(factory_address, &self.provider);
        let receipt = factory
            .createProxyWithNonce(singleton_address, setup_data.into(), salt)
            .send()
            .await
            .context("failed to send createProxyWithNonce")?
            .get_receipt()
            .await
            .context("failed to get createProxyWithNonce receipt")?;

        // v1.5.0 `ProxyCreation` has the proxy address as an indexed topic.
        let event_sig = keccak256("ProxyCreation(address,address)");
        let logs = receipt.logs();
        for log in logs {
            if log.topics().first() == Some(&event_sig) {
                if let Some(proxy_topic) = log.topics().get(1) {
                    return Ok(Address::from_slice(&proxy_topic.0[12..]));
                }
            }
        }

        bail!(
            "ProxyCreation event not found in receipt logs (found {})",
            logs.len()
        )
    }

    pub async fn create_single_owner_safe(
        &self,
        factory_address: Address,
        singleton_address: Address,
        owner: Address,
    ) -> Result<Address> {
        self.create_safe(factory_address, singleton_address, vec![owner], 1)
            .await
    }

    // ------------------------------------------------------------------
    // v1.3.0 variants (widely supported by Safe UI)
    // ------------------------------------------------------------------

    pub async fn create_safe_v130(
        &self,
        factory_address: Address,
        singleton_address: Address,
        owners: Vec<Address>,
        threshold: u64,
    ) -> Result<Address> {
        self.create_safe_v130_with_options(
            factory_address,
            singleton_address,
            owners,
            threshold,
            timestamp_salt(),
            None,
            None,
        )
        .await
    }

    pub async fn create_safe_v130_with_gas(
        &self,
        factory_address: Address,
        singleton_address: Address,
        owners: Vec<Address>,
        threshold: u64,
        gas_price: Option<u128>,
    ) -> Result<Address> {
        self.create_safe_v130_with_options(
            factory_address,
            singleton_address,
            owners,
            threshold,
            timestamp_salt(),
            gas_price,
            None,
        )
        .await
    }

    /// Full control over salt, gas price, and gas limit. Reuse the same
    /// `salt + singleton + owners + threshold` across chains to land on the
    /// same CREATE2 address everywhere.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_safe_v130_with_options(
        &self,
        factory_address: Address,
        singleton_address: Address,
        owners: Vec<Address>,
        threshold: u64,
        salt: U256,
        gas_price: Option<u128>,
        gas_limit: Option<u64>,
    ) -> Result<Address> {
        validate_owners_and_threshold(&owners, threshold)?;

        let setup_data = v130::Safe::setupCall {
            _owners: owners,
            _threshold: U256::from(threshold),
            to: Address::ZERO,
            data: Bytes::new(),
            fallbackHandler: Address::ZERO,
            paymentToken: Address::ZERO,
            payment: U256::ZERO,
            paymentReceiver: Address::ZERO,
        }
        .abi_encode();

        let factory = v130::SafeProxyFactory::new(factory_address, &self.provider);
        let mut call = factory.createProxyWithNonce(singleton_address, setup_data.into(), salt);

        if let Some(price) = gas_price {
            call = call.gas_price(price);
        }
        if let Some(limit) = gas_limit {
            call = call.gas(limit);
        }

        let receipt = call
            .send()
            .await
            .context("failed to send createProxyWithNonce")?
            .get_receipt()
            .await
            .context("failed to get createProxyWithNonce receipt")?;

        // v1.3.0's `ProxyCreation` puts the proxy address in the data field,
        // not an indexed topic.
        let event_sig = keccak256("ProxyCreation(address,address)");
        let logs = receipt.logs();
        for log in logs {
            if log.topics().first() == Some(&event_sig) && log.data().data.len() >= 32 {
                return Ok(Address::from_slice(&log.data().data[12..32]));
            }
        }

        bail!(
            "ProxyCreation event not found in receipt logs (found {})",
            logs.len()
        )
    }

    pub async fn create_single_owner_safe_v130(
        &self,
        factory_address: Address,
        singleton_address: Address,
        owner: Address,
    ) -> Result<Address> {
        self.create_safe_v130(factory_address, singleton_address, vec![owner], 1)
            .await
    }
}

fn validate_owners_and_threshold(owners: &[Address], threshold: u64) -> Result<()> {
    if owners.is_empty() {
        bail!("at least one owner is required");
    }
    if threshold == 0 || threshold > owners.len() as u64 {
        bail!(
            "invalid threshold: {threshold} (owners: {})",
            owners.len()
        );
    }
    Ok(())
}

fn timestamp_salt() -> U256 {
    use std::time::{SystemTime, UNIX_EPOCH};
    U256::from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0),
    )
}

// ============================================================================
// Standalone calldata encoders
// ============================================================================

/// Encode `createProxyWithNonce` calldata for Safe v1.3.0 without sending.
/// Useful when the submission goes through a different executor (e.g. a
/// queued execution pipeline).
pub fn encode_create_safe_v130(
    factory_address: Address,
    singleton_address: Address,
    owners: Vec<Address>,
    threshold: u64,
    salt: U256,
) -> Result<(Address, Vec<u8>)> {
    validate_owners_and_threshold(&owners, threshold)?;

    let setup_data = v130::Safe::setupCall {
        _owners: owners,
        _threshold: U256::from(threshold),
        to: Address::ZERO,
        data: Bytes::new(),
        fallbackHandler: Address::ZERO,
        paymentToken: Address::ZERO,
        payment: U256::ZERO,
        paymentReceiver: Address::ZERO,
    }
    .abi_encode();

    let calldata = v130::SafeProxyFactory::createProxyWithNonceCall {
        _singleton: singleton_address,
        initializer: setup_data.into(),
        saltNonce: salt,
    }
    .abi_encode();

    Ok((factory_address, calldata))
}

// ============================================================================
// Testing helpers
// ============================================================================

#[cfg(feature = "testing")]
const DEFAULT_ANVIL_PRIVATE_KEY: &str =
    "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

/// Spin up a Safe v1.5.0 against an Anvil node, owned by `owner` with threshold 1.
/// Funds the resulting Safe with 10 ETH.
#[cfg(feature = "testing")]
pub async fn create_test_safe(rpc_url: &str, chain_id: u32, owner: Address) -> Result<Address> {
    use alloy::{
        network::EthereumWallet, providers::ProviderBuilder, signers::local::PrivateKeySigner,
    };

    let deploy_signer: PrivateKeySigner = DEFAULT_ANVIL_PRIVATE_KEY
        .parse()
        .context("failed to parse default Anvil private key")?;
    let deploy_wallet = EthereumWallet::from(deploy_signer);

    let provider = ProviderBuilder::new()
        .network::<AnyNetwork>()
        .wallet(deploy_wallet)
        .connect_http(rpc_url.parse().context("failed to parse RPC URL")?);

    let safe_addrs = crate::get_safe_addresses(chain_id);
    let deployer = SafeDeployer::new(provider.clone());
    let safe_address = deployer
        .create_single_owner_safe(safe_addrs.proxy_factory, safe_addrs.safe_singleton, owner)
        .await?;

    use alloy::providers::ext::AnvilApi;
    let ten_eth = U256::from(10_000_000_000_000_000_000u128);
    provider.anvil_set_balance(safe_address, ten_eth).await?;

    Ok(safe_address)
}

/// Spin up a Safe v1.3.0 (use this when matching production Safes that haven't migrated).
#[cfg(feature = "testing")]
pub async fn create_test_safe_v130(
    rpc_url: &str,
    chain_id: u32,
    owner: Address,
) -> Result<Address> {
    use alloy::{
        network::EthereumWallet, providers::ProviderBuilder, signers::local::PrivateKeySigner,
    };

    use crate::{SAFE_L2_SINGLETON_V130, SAFE_PROXY_FACTORY_V130, SAFE_SINGLETON_V130};

    let deploy_signer: PrivateKeySigner = DEFAULT_ANVIL_PRIVATE_KEY
        .parse()
        .context("failed to parse default Anvil private key")?;
    let deploy_wallet = EthereumWallet::from(deploy_signer);

    let provider = ProviderBuilder::new()
        .network::<AnyNetwork>()
        .wallet(deploy_wallet)
        .connect_http(rpc_url.parse().context("failed to parse RPC URL")?);

    let deployer = SafeDeployer::new(provider.clone());

    let singleton = if chain_id == 1 {
        SAFE_SINGLETON_V130
    } else {
        SAFE_L2_SINGLETON_V130
    };

    let safe_address = deployer
        .create_single_owner_safe_v130(SAFE_PROXY_FACTORY_V130, singleton, owner)
        .await?;

    use alloy::providers::ext::AnvilApi;
    let ten_eth = U256::from(10_000_000_000_000_000_000u128);
    provider.anvil_set_balance(safe_address, ten_eth).await?;

    Ok(safe_address)
}
