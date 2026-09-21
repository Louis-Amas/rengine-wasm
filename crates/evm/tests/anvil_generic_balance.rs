//! Anvil integration test for the built-in `generic_balance` multicall.
//!
//! Spins up Anvil, deploys ERC20Mock + Multicall3, registers a
//! `GenericBalanceMulticall` on the live `EvmReaderHandler` for the owner
//! EOA, mines a block, and asserts that the handler emits
//! `Action::SetIndicator` for both the native balance and the token balance.

use alloy::{
    network::EthereumWallet,
    node_bindings::Anvil,
    primitives::Address,
    providers::{ext::AnvilApi, ProviderBuilder},
    signers::local::PrivateKeySigner,
};
use evm::{
    multicalls::{generic_balance::NATIVE_ADDRESS, GenericBalanceConfig, GenericBalanceMulticall},
    test_utils::{deploy_erc20_mock, deploy_multicall3},
    EvmReaderHandler,
};
use rengine_config::{EvmReaderConfig, TokenConfig};
use rengine_interfaces::db::{
    MockAnalyticRepository, MockEvmLogsRepository, MockMultiCallRepository,
};
use rengine_types::{Action, Decimal, State};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc::unbounded_channel;
use wasm_runtime::RwLock;

#[tokio::test]
async fn generic_balance_multicall_emits_native_and_erc20_indicators() {
    let anvil = Anvil::new().spawn();
    let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
    let owner: Address = signer.address();

    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(anvil.endpoint().parse().unwrap());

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

    let token_decimals: u8 = 18;
    let reader = GenericBalanceMulticall::new(GenericBalanceConfig {
        chain_id: 31337,
        multicall_address,
        accounts: vec![owner],
        tokens: vec![TokenConfig {
            address: token,
            decimals: token_decimals,
            symbol: Some("MOCK".into()),
        }],
        every_x_block: 1,
    });
    handler
        .add_native_multicall_reader("generic_balance", Box::new(reader))
        .await;

    // Give the WS client a moment to subscribe to newHeads before mining,
    // otherwise the mined block is missed and the reader never fires.
    tokio::time::sleep(Duration::from_millis(200)).await;
    provider.anvil_mine(Some(1), None).await.unwrap();

    let native_key = format!("evm-balance-31337-{owner}-{NATIVE_ADDRESS}");
    let token_key = format!("evm-balance-31337-{owner}-{token}");

    let mut saw_native = false;
    let mut saw_token = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !(saw_native && saw_token) {
            let Some(actions) = changes_rx.recv().await else {
                break;
            };
            for action in actions {
                if let Action::SetIndicator(key, value) = action {
                    if key.as_str() == native_key {
                        // Anvil prefunds dev accounts with 10000 ETH.
                        assert!(value > Decimal::ZERO);
                        saw_native = true;
                    } else if key.as_str() == token_key {
                        // ERC20Mock's constructor mints 1000 tokens (18 dec)
                        // to the deployer.
                        assert_eq!(value, Decimal::from(1000));
                        saw_token = true;
                    }
                }
            }
        }
    })
    .await
    .expect("timed out waiting for generic balance indicators");

    assert!(saw_native, "expected native balance SetIndicator");
    assert!(saw_token, "expected token balance SetIndicator");
}
