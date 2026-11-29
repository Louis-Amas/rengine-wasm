#![allow(clippy::too_many_arguments)]

use alloy::sol;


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
