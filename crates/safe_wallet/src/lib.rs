//! Gnosis Safe support: contract bindings, addresses, transaction helpers,
//! client, deployer, and ERC-1271-compatible signer wrappers.
//!
//! High-level pieces:
//! - [`contracts`] — `sol!`-generated bindings for Safe v1.5 + v1.3
//! - [`addresses`] — canonical CREATE2 addresses for Safe / `SafeProxyFactory` / `MultiSend`
//! - [`safe`] — typed Safe transaction primitives + on-chain client + test deployer
//! - [`signer`] — `TransactionSigner` trait, `LocalSigner`, `SafeSigner` (ERC-1271 wrapper)
//! - [`request`] — request-level types (`SafeTxRequest`, `SafeCallData`) for
//!   passing batched intent across module boundaries

pub mod addresses;
pub mod contracts;
pub mod request;
pub mod safe;
pub mod signer;

pub use addresses::{
    get_multi_send_address, get_multi_send_call_only_address, get_safe_addresses,
    get_safe_addresses_with_variant, DeploymentVariant, SafeAddresses,
    COMPATIBILITY_FALLBACK_HANDLER_V130, FALLBACK_HANDLER_STORAGE_SLOT, MULTI_SEND,
    MULTI_SEND_CALL_ONLY, MULTI_SEND_CALL_ONLY_V130, MULTI_SEND_V130, SAFE_L2_SINGLETON,
    SAFE_L2_SINGLETON_V130, SAFE_PROXY_FACTORY, SAFE_PROXY_FACTORY_V130, SAFE_SINGLETON,
    SAFE_SINGLETON_V130,
};
pub use contracts::{MultiSend, Safe, SafeProxyFactory};
pub use request::{SafeCallData, SafeOperation, SafeTxRequest};
#[cfg(feature = "testing")]
pub use safe::{create_test_safe, create_test_safe_v130};
pub use safe::{
    encode_create_safe_v130, encode_multi_send_data, MultiSendTx, Operation, SafeClient,
    SafeDeployer, SafeSignature, SafeTransaction,
};
pub use signer::{LocalSigner, SafeSigner, TransactionSigner};
