//! Anvil integration test exercising the label / `Action::EndExecution` flow.
//!
//! Submits an ABI-encoded `EvmTxRequest` through `EvmExecutor` with a known
//! label, lets `EvmReaderHandler` poll the receipt, and asserts that the
//! poller forwards a matching `Action::EndExecution` on the changes channel.

use alloy::{
    network::EthereumWallet,
    node_bindings::Anvil,
    primitives::{Address, Bytes, U256},
    providers::ProviderBuilder,
    signers::local::PrivateKeySigner,
    sol_types::{SolCall, SolValue},
};
use evm::{
    executor::{EvmExecutor, NonceManager},
    test_utils::{deploy_erc20_mock, deploy_multicall3},
    EvmReaderHandler,
};
use evm_types::{erc20::ERC20Mock, EvmTxRequest};
use rengine_config::EvmReaderConfig;
use rengine_interfaces::db::{
    MockAnalyticRepository, MockEvmLogsRepository, MockMultiCallRepository,
};
use rengine_types::{Action, State};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc::unbounded_channel;
use wasm_runtime::RwLock;

#[tokio::test]
async fn evm_executor_emits_end_execution_with_label() {
    let anvil = Anvil::new().spawn();
    let rpc_url = anvil.endpoint();
    let private_key = alloy::hex::encode(anvil.keys()[0].to_bytes());
    let signer: PrivateKeySigner = private_key.parse().unwrap();
    let from = signer.address();

    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(rpc_url.parse().unwrap());

    let token = deploy_erc20_mock(&provider).await.unwrap();
    let multicall_address = deploy_multicall3(&provider).await.unwrap();

    let cfg = EvmReaderConfig {
        ws_url: anvil.ws_endpoint(),
        http_url: anvil.endpoint(),
        block_poll_interval: std::time::Duration::from_secs(1),
        idle_timeout: Duration::from_secs(10),
        multicall_address,
        chain_id: 31337,
        tx_timeout: Duration::from_secs(30),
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
        "anvil".into(),
        cfg,
        state,
        repo,
        evm_logs_repo,
        Some(analytic_repo),
        changes_tx,
    )
    .await
    .expect("failed to init EvmReaderHandler");

    let nonce_manager = Arc::new(NonceManager::new());
    let executor = EvmExecutor::new(
        rpc_url,
        private_key,
        nonce_manager,
        handler.pending_tx_tx.clone(),
        31337,
        "anvil".into(),
    )
    .await
    .unwrap();

    // approve(spender, amount)
    let spender = Address::from([0x42; 20]);
    let amount = U256::from(1234u64);
    let approve_call = ERC20Mock::approveCall { spender, amount };
    let req = EvmTxRequest {
        to: token,
        value: U256::ZERO,
        data: Bytes::from(approve_call.abi_encode()),
        gas_limit: 0,
    };

    let label = "approve-label";
    executor
        .execute_evm_tx(label.into(), req.abi_encode())
        .await
        .unwrap();

    // Wait for the receipt poller to emit Action::EndExecution(label, ...)
    let end_execution = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let actions = changes_rx
                .recv()
                .await
                .expect("changes channel closed before EndExecution");
            for action in actions {
                if let Action::EndExecution(seen_label, chain_id, block_number) = action {
                    return (seen_label, chain_id, block_number);
                }
            }
        }
    })
    .await
    .expect("timed out waiting for EndExecution");

    assert_eq!(end_execution.0.as_str(), label);
    assert_eq!(end_execution.1, 31337);
    assert!(end_execution.2 > 0, "expected a non-zero block number");

    // Sanity: the approve actually happened.
    let allowance_call = ERC20Mock::allowanceCall {
        owner: from,
        spender,
    };
    let tx = alloy::rpc::types::TransactionRequest::default()
        .to(token)
        .input(Bytes::from(allowance_call.abi_encode()).into());
    let res = alloy::providers::Provider::call(&provider, tx)
        .await
        .unwrap();
    let allowance = ERC20Mock::allowanceCall::abi_decode_returns(&res).unwrap();
    assert_eq!(allowance, amount);
}
