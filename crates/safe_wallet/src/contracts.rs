//! Contract bindings for Gnosis Safe contracts using the alloy `sol!` macro.
//!
//! Both v1.5.0 (latest) and v1.3.0 (widely supported by the Safe UI) are exposed.

#![allow(clippy::too_many_arguments)]

use alloy::sol;

// ============================================================================
// Safe v1.5.0 (latest)
// ============================================================================

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    Safe,
    "src/abi/safe.json"
);

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    SafeProxyFactory,
    "src/abi/safe_proxy_factory.json"
);

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    MultiSend,
    "src/abi/multi_send.json"
);

// ============================================================================
// Safe v1.3.0 (widely supported by Safe UI)
// ============================================================================

/// Safe v1.3.0 contract bindings.
pub mod v130 {
    use alloy::sol;

    sol!(
        #[allow(missing_docs)]
        #[sol(rpc)]
        Safe,
        "src/abi/safe_v130.json"
    );

    sol!(
        #[allow(missing_docs)]
        #[sol(rpc)]
        SafeProxyFactory,
        "src/abi/safe_proxy_factory_v130.json"
    );

    sol!(
        #[allow(missing_docs)]
        #[sol(rpc)]
        MultiSend,
        "src/abi/multi_send_v130.json"
    );
}
