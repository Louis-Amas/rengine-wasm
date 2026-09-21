//! Anvil integration test for the built-in `generic_allowance` multicall.
//!
//! Deploys ERC20Mock, has the owner approve a known spender, registers a
//! `GenericAllowanceMulticall` for (owner, spender, token), mines a block,
//! and asserts the handler emits `Action::SetIndicator` with the matching
//! allowance.

use alloy::{
    network::EthereumWallet,
    node_bindings::Anvil,
    primitives::{Address, Bytes, U256},
    providers::{ext::AnvilApi, ProviderBuilder},
    rpc::types::TransactionRequest,
    signers::local::PrivateKeySigner,
    sol_types::SolCall,
};
use evm::{
    multicalls::{GenericAllowanceConfig, GenericAllowanceMulticall},
    test_utils::{deploy_erc20_mock, deploy_multicall3},
    EvmReaderHandler,
};
use evm_types::erc20::ERC20Mock;
use rengine_config::{EvmReaderConfig, TokenConfig};
use rengine_interfaces::db::{
    MockAnalyticRepository, MockEvmLogsRepository, MockMultiCallRepository,
};
use rengine_types::{Action, Decimal, State};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc::unbounded_channel;
use wasm_runtime::RwLock;

#[tokio::test]
async fn generic_allowance_multicall_emits_indicator() {
    let anvil = Anvil::new().spawn();
    let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
    let owner: Address = signer.address();

    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(anvil.endpoint().parse().unwrap());

    let token = deploy_erc20_mock(&provider).await.unwrap();
    let multicall_address = deploy_multicall3(&provider).await.unwrap();

    // Owner approves a fixed spender for some allowance.
    let spender = Address::from([0x42; 20]);
    let amount = U256::from(1234u64);
    let _ = alloy::providers::Provider::send_transaction(
        &provider,
        TransactionRequest::default()
            .to(token)
            .input(Bytes::from(ERC20Mock::approveCall { spender, amount }.abi_encode()).into()),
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

    let token_decimals: u8 = 18;
    let reader = GenericAllowanceMulticall::new(GenericAllowanceConfig {
        chain_id: 31337,
        accounts: vec![owner],
        spenders: vec![spender],
        tokens: vec![TokenConfig {
            address: token,
            decimals: token_decimals,
            symbol: Some("MOCK".into()),
        }],
        every_x_block: 1,
    });
    handler
        .add_native_multicall_reader("generic_allowance", Box::new(reader))
        .await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    provider.anvil_mine(Some(1), None).await.unwrap();

    let expected_key = format!("evm-allowance-31337-{owner}-{spender}-{token}");

    let observed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let actions = changes_rx.recv().await?;
            for action in actions {
                if let Action::SetIndicator(key, value) = action {
                    if key.as_str() == expected_key {
                        return Some(value);
                    }
                }
            }
        }
    })
    .await
    .expect("timed out waiting for generic allowance indicator")
    .expect("changes channel closed before indicator arrived");

    // 1234 wei scaled by 18 decimals is a tiny number; just assert it round-trips.
    let expected = Decimal::new(1234, 18);
    assert_eq!(observed, expected);
}
