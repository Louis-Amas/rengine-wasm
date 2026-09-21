//! Anvil integration tests for `SafeExecutor` end-to-end.
//!
//! These tests fork an L2 mainnet so the canonical Safe v1.5.0 contracts
//! (`SafeSingleton`, `SafeProxyFactory`, `MultiSendCallOnly`,
//! `CompatibilityFallbackHandler`) are present. Without a fork the canonical
//! addresses are empty and `SafeProxyFactory` would revert.
//!
//! Set `RPC_ENDPOINT_BASE` (or any other public RPC URL for a Safe-deployed
//! chain) to enable; tests are skipped otherwise so `cargo test` stays green
//! in CI without network credentials.
//!
//! ```bash
//! RPC_ENDPOINT_BASE=https://mainnet.base.org cargo test -p evm --test anvil_safe_signing
//! ```

use alloy::{
    network::EthereumWallet,
    node_bindings::Anvil,
    primitives::{Address, Bytes, U256},
    providers::{ext::AnvilApi, Provider, ProviderBuilder},
    rpc::types::TransactionRequest,
    signers::local::PrivateKeySigner,
    sol_types::{SolCall, SolValue},
};
use evm::{
    safe_executor::{SafeExecutor, SafeNonceCache},
    test_utils::{deploy_erc20_mock, deploy_multicall3},
    EvmReaderHandler,
};
use evm_types::{erc20::ERC20Mock, EvmTxRequest};
use rengine_config::EvmReaderConfig;
use rengine_interfaces::db::{
    MockAnalyticRepository, MockEvmLogsRepository, MockMultiCallRepository,
};
use rengine_types::{Action, State};
use safe_wallet::create_test_safe;
use std::{env, sync::Arc, time::Duration};
use tokio::sync::mpsc::unbounded_channel;
use wasm_runtime::RwLock;

const BASE_CHAIN_ID: u64 = 8453;

fn fork_rpc_url() -> Option<String> {
    env::var("RPC_ENDPOINT_BASE")
        .ok()
        .or_else(|| env::var("RPC_ENDPOINT_8453").ok())
}

#[tokio::test]
async fn safe_executor_executes_erc20_approve_through_safe() {
    let Some(rpc_url) = fork_rpc_url() else {
        eprintln!(
            "Skipping safe_executor_executes_erc20_approve_through_safe: \
             set RPC_ENDPOINT_BASE to a Base mainnet RPC URL to enable"
        );
        return;
    };

    let anvil = Anvil::new().fork(&rpc_url).spawn();

    let owner_pk = alloy::hex::encode(anvil.keys()[0].to_bytes());
    let owner_signer: PrivateKeySigner = owner_pk.parse().unwrap();
    let owner_addr = owner_signer.address();

    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(owner_signer))
        .connect_http(anvil.endpoint().parse().unwrap());

    // Make sure the deployer has enough native to push the Safe deployment
    // through. `Anvil::fork` keeps the forked block's gas price, which can be
    // higher than the default `Anvil::new` configuration.
    provider
        .anvil_set_balance(owner_addr, U256::from(10_000_000_000_000_000_000u128))
        .await
        .unwrap();

    let safe_address = create_test_safe(&anvil.endpoint(), BASE_CHAIN_ID as u32, owner_addr)
        .await
        .expect("Safe deployment failed — fork RPC likely missing canonical Safe contracts");

    // Token + multicall: deployed locally so the test is deterministic.
    let token = deploy_erc20_mock(&provider).await.unwrap();
    let multicall_address = deploy_multicall3(&provider).await.unwrap();

    // Give the Safe some tokens so it can approve a spender for itself.
    let mint_amount = U256::from(1_000_000u64);
    let _ = provider
        .send_transaction(
            TransactionRequest::default().to(token).input(
                Bytes::from(
                    ERC20Mock::transferCall {
                        to: safe_address,
                        amount: mint_amount,
                    }
                    .abi_encode(),
                )
                .into(),
            ),
        )
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    let cfg = EvmReaderConfig {
        ws_url: anvil.ws_endpoint(),
        http_url: anvil.endpoint(),
        block_poll_interval: std::time::Duration::from_secs(1),
        idle_timeout: Duration::from_secs(10),
        multicall_address,
        chain_id: BASE_CHAIN_ID,
        tx_timeout: Duration::from_secs(60),
        tx_poll_interval: Duration::from_millis(100),
        use_default_tokens: false,
        tokens: vec![],
        monitored_accounts: vec![],
        monitored_spenders: vec![],
        generic_balance_every_x_block: 1,
        generic_allowance_every_x_block: 1,
        pin_multicall_to_trigger_block: false,
    };

    let state = Arc::new(RwLock::new(State::default()));
    let (changes_tx, mut changes_rx) = unbounded_channel();

    let mut mock_repo = MockMultiCallRepository::default();
    mock_repo
        .expect_list_multicall()
        .returning(|_| Box::pin(async { Ok(vec![]) }));
    let repo = Arc::new(mock_repo);

    let mut mock_analytic = MockAnalyticRepository::default();
    mock_analytic
        .expect_batch_insert()
        .returning(|_| Box::pin(async { Ok(()) }));
    let analytic_repo = Arc::new(mock_analytic);

    let mut mock_evm_logs_repo = MockEvmLogsRepository::default();
    mock_evm_logs_repo
        .expect_list_evm_logs()
        .returning(|_| Box::pin(async { Ok(vec![]) }));
    let evm_logs_repo = Arc::new(mock_evm_logs_repo);

    let handler = EvmReaderHandler::try_new(
        "base".into(),
        cfg,
        state,
        repo,
        evm_logs_repo,
        Some(analytic_repo),
        changes_tx,
    )
    .await
    .expect("failed to init EvmReaderHandler");

    let safe_nonce = Arc::new(SafeNonceCache::new());
    let executor = SafeExecutor::new(
        anvil.endpoint(),
        owner_pk,
        safe_address,
        BASE_CHAIN_ID,
        safe_nonce,
        handler.pending_tx_tx.clone(),
    )
    .await
    .expect("failed to construct SafeExecutor");

    // Make the Safe approve `spender` for some of its own balance.
    let spender = Address::from([0x42; 20]);
    let amount = U256::from(500u64);
    let approve_call = ERC20Mock::approveCall { spender, amount };
    let req = EvmTxRequest {
        to: token,
        value: U256::ZERO,
        data: Bytes::from(approve_call.abi_encode()),
        gas_limit: 0,
    };

    let label = "safe-approve";
    let _settle_rx = executor
        .execute_evm_tx(label.into(), req.abi_encode())
        .await
        .expect("safe execTransaction submission failed");

    // The receipt poller should emit a labeled EndExecution.
    let (seen_label, chain_id, block_number) =
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let actions = changes_rx
                    .recv()
                    .await
                    .expect("changes channel closed before EndExecution");
                for action in actions {
                    if let Action::EndExecution(label, chain_id, block_number) = action {
                        return (label, chain_id, block_number);
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for EndExecution");

    assert_eq!(seen_label.as_str(), label);
    assert_eq!(chain_id, BASE_CHAIN_ID);
    assert!(block_number > 0);

    // Confirm the Safe really did approve the spender on-chain.
    let allowance_call = ERC20Mock::allowanceCall {
        owner: safe_address,
        spender,
    };
    let res = provider
        .call(
            TransactionRequest::default()
                .to(token)
                .input(Bytes::from(allowance_call.abi_encode()).into()),
        )
        .await
        .unwrap();
    let allowance = ERC20Mock::allowanceCall::abi_decode_returns(&res).unwrap();
    assert_eq!(
        allowance, amount,
        "Safe-routed approve did not land on-chain"
    );
}
