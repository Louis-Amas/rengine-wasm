//! Engine-level integration test for runtime EVM chain management.
//!
//! Spins up Anvil and drives the `add_or_update_evm_reader` / `remove_evm_reader`
//! engine path that the UI's "add a chain" flow ultimately calls. Asserts:
//!   1. adding a chain makes its reader live, auto-wires a shared-signer EOA
//!      executor, and persists a row;
//!   2. re-adding the same venue overrides it (no duplicate, new config wins);
//!   3. removing it tears the reader + executor down and clears the row;
//!   4. a bad RPC url fails the add without disturbing existing chains.

use alloy::{node_bindings::Anvil, signers::local::PrivateKeySigner};
use rengine_config::{Config, EvmExecutorConfig, EvmReaderConfig};
use rengine_core::{Engine, LiveEvent};
use rengine_interfaces::db::EvmReaderRepository;
use rengine_types::{EvmAccount, Venue};
use std::time::Duration;

fn reader_cfg(http_url: String, ws_url: String, multicall: alloy::primitives::Address) -> EvmReaderConfig {
    EvmReaderConfig {
        ws_url,
        http_url,
        block_poll_interval: std::time::Duration::from_secs(1),
        idle_timeout: Duration::from_secs(10),
        multicall_address: multicall,
        chain_id: 31337, // anvil default
        tx_timeout: Duration::from_secs(30),
        tx_poll_interval: Duration::from_millis(100),
        use_default_tokens: false,
        tokens: vec![],
        monitored_accounts: vec![],
        monitored_spenders: vec![],
        generic_balance_every_x_block: 1,
        generic_allowance_every_x_block: 1,
        pin_multicall_to_trigger_block: false,
    }
}

#[tokio::test]
async fn add_update_remove_evm_chain_at_runtime() {
    let anvil = Anvil::new().spawn();
    let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
    let private_key = format!("0x{}", hex::encode(signer.to_bytes()));

    // Engine with the single shared signer configured but NO evm chains yet.
    let mut config = Config::default();
    config.evm_executor = Some(EvmExecutorConfig {
        private_key: private_key.clone(),
    });
    let (events_tx, _events_rx) = tokio::sync::broadcast::channel::<LiveEvent>(16);
    let (mut engine, _exec_tx) = Engine::new(config, events_tx)
        .await
        .expect("engine boot");

    let venue: Venue = "anvil".into();
    let account = EvmAccount {
        venue: venue.clone(),
        account_id: "default".into(),
    };

    // No EVM chains at boot.
    assert!(engine.evm_readers.get(&venue).await.is_none());
    assert!(!engine.evm_executors.contains_key(&account));

    // 1. Add the chain at runtime.
    engine
        .add_or_update_evm_reader(
            venue.clone(),
            reader_cfg(anvil.endpoint(), anvil.ws_endpoint(), alloy::primitives::Address::ZERO),
        )
        .await
        .expect("add evm reader");

    // Reader is live, shared-signer EOA executor auto-wired, row persisted.
    assert!(
        engine.evm_readers.get(&venue).await.is_some(),
        "reader should be registered"
    );
    assert!(
        engine.evm_executors.contains_key(&account),
        "shared-signer executor should be auto-created"
    );
    let rows = engine.duckdb().list_evm_readers().await.unwrap();
    assert_eq!(rows.len(), 1, "one persisted reader row");
    assert_eq!(rows[0].venue, "anvil");

    // 2. Override: re-add the same venue with a different multicall address.
    let new_multicall = alloy::primitives::Address::repeat_byte(0x11);
    engine
        .add_or_update_evm_reader(
            venue.clone(),
            reader_cfg(anvil.endpoint(), anvil.ws_endpoint(), new_multicall),
        )
        .await
        .expect("override evm reader");

    let handler = engine.evm_readers.get(&venue).await.expect("still present");
    assert_eq!(
        handler.reader.multicall_address, new_multicall,
        "override should apply the new config"
    );
    let rows = engine.duckdb().list_evm_readers().await.unwrap();
    assert_eq!(rows.len(), 1, "override must not duplicate the row");

    // 3. A bad RPC url fails the add and leaves the working chain untouched.
    let bad = engine
        .add_or_update_evm_reader(
            "broken".into(),
            reader_cfg(
                "http://127.0.0.1:1".into(),
                "ws://127.0.0.1:1".into(),
                alloy::primitives::Address::ZERO,
            ),
        )
        .await;
    assert!(bad.is_err(), "unreachable RPC should fail the add");
    assert!(
        engine.evm_readers.get(&"broken".into()).await.is_none(),
        "failed add must not register a reader"
    );
    assert!(
        engine.evm_readers.get(&venue).await.is_some(),
        "existing chain must be undisturbed by a failed add"
    );

    // 4. Remove tears down reader + executor and clears persistence.
    engine
        .remove_evm_reader(venue.clone())
        .await
        .expect("remove evm reader");
    assert!(engine.evm_readers.get(&venue).await.is_none());
    assert!(!engine.evm_executors.contains_key(&account));
    assert!(engine.duckdb().list_evm_readers().await.unwrap().is_empty());
}
