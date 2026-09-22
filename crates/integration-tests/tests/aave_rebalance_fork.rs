//! End-to-end check of `aave_balance_multicall` + `aave_rebalance` against a
//! forked Arbitrum mainnet.
//!
//! Ignored by default — needs an Arbitrum RPC endpoint:
//!
//! ```bash
//! ARBITRUM_HTTP_URL=https://... \
//!   cargo test -p integration-tests --test aave_rebalance_fork -- --ignored --nocapture
//! ```
//!
//! Optional `PRIVATE_KEY` from `.env` is honored; otherwise anvil's
//! default funded key is used. The test funds the wallet's USDC balance via
//! `anvil_setStorageAt` on the USDC balances mapping (slot 9 on Arbitrum's
//! native USDC) — no real funds are touched.
//!
//! The scenario mirrors the user's spec:
//!
//! * Target wallet balance: **30 USDC**
//! * Buffer: **20%** (withdraw when wallet drops below 24 USDC)
//!
//! Path exercised:
//!
//! 1. Seed wallet with 100 USDC → multicall reports `wallet=100, aave=0`.
//! 2. Strategy decides `Deposit(70)` → submit `approve` + `supply` to Aave
//!    pool. Re-read via multicall: `wallet≈30, aave≈70`.
//! 3. Drain wallet to 10 USDC → multicall reports `wallet=10, aave≈70`.
//! 4. Strategy decides `Withdraw(20)` → submit on-chain. Re-read: wallet
//!    replenished, aave drained accordingly.

use alloy::{
    network::EthereumWallet,
    node_bindings::Anvil,
    primitives::{address, keccak256, Address, Bytes, B256, U256},
    providers::{bindings::IMulticall3, ext::AnvilApi, Provider, ProviderBuilder},
    rpc::types::TransactionRequest,
    signers::local::PrivateKeySigner,
    sol_types::{sol_data::Array, SolCall, SolType, SolValue},
};
use anyhow::Result;
use evm_types::{EvmTxRequest, Result as MulticallResult};
use rengine_types::{Action, ExecutionRequest};
use std::{env, fs, path::PathBuf, sync::Arc};
use wasm_runtime::{multicall::MulticallRuntime, runtime::Runtime, strategy::StrategyRuntime};

// Arbitrum mainnet addresses
const USDC_ARB: Address = address!("0xaf88d065e77c8cc2239327c5edb3a432268e5831");
const AUSDC_ARB: Address = address!("0x724dc807b04555b71ed48a6896b6F41593b8C637");
const AAVE_POOL_ARB: Address = address!("0x794a61358D6845594F94dc1DB02A252b5b4814aD");
const MULTICALL3: Address = address!("0xcA11bde05977b3631167028862bE2a173976CA11");

/// Storage slot of the USDC balances mapping (`mapping(address => uint256)`
/// at slot 9) on Arbitrum native USDC.
const USDC_BALANCE_SLOT: u8 = 9;

const TOKEN_DECIMALS: u32 = 6;

fn arbitrum_rpc() -> Option<String> {
    env::var("ARBITRUM_HTTP_URL").ok()
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn load_multicall_cwasm() -> Vec<u8> {
    let path = workspace_root()
        .join("evm_multicalls_wasm")
        .join("aave_balance_multicall.cwasm");
    fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "missing {} — run `make build-multicalls compile-multicalls` first: {e}",
            path.display(),
        )
    })
}

fn load_strategy_cwasm() -> Vec<u8> {
    let path = workspace_root()
        .join("strategies-wasm")
        .join("aave_rebalance.cwasm");
    fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "missing {} — run `make build-strategies compile-strategies` first: {e}",
            path.display(),
        )
    })
}

/// `keccak256(abi.encode(holder, slot))` — the standard ERC20 balances slot.
fn balance_storage_slot(holder: Address, base_slot: u8) -> B256 {
    keccak256(&(holder, U256::from(base_slot)).abi_encode())
}

fn token_units(human: u64) -> U256 {
    U256::from(human) * U256::from(10u64.pow(TOKEN_DECIMALS))
}

async fn set_usdc_balance<P: AnvilApi<alloy::network::Ethereum>>(
    provider: &P,
    holder: Address,
    amount: U256,
) -> Result<()> {
    let slot = balance_storage_slot(holder, USDC_BALANCE_SLOT);
    provider
        .anvil_set_storage_at(USDC_ARB, slot.into(), amount.into())
        .await?;
    Ok(())
}

/// Submit a single `Vec<Call3>` through the canonical on-chain Multicall3
/// and ABI-decode the matching `Vec<Result>` so we can hand it back to the
/// WASM multicall's `handle` step.
async fn run_multicall_via_chain(
    provider: &impl Provider,
    calls: Vec<IMulticall3::Call3>,
) -> Result<Vec<MulticallResult>> {
    let calldata = IMulticall3::aggregate3Call {
        calls: calls.clone(),
    }
    .abi_encode();

    let out = provider
        .call(
            TransactionRequest::default()
                .to(MULTICALL3)
                .input(Bytes::from(calldata).into()),
        )
        .await?;

    let decoded = <Array<IMulticall3::Result> as SolType>::abi_decode(&out)?;
    Ok(decoded
        .into_iter()
        .map(|r| MulticallResult {
            success: r.success,
            returnData: r.returnData,
        })
        .collect())
}

/// Drive the WASM multicall once: build calls, hit the on-chain
/// `Multicall3`, push the results back into `handle`, return the resulting
/// indicator actions.
async fn run_aave_multicall(
    runtime: &mut Runtime,
    wasm: &[u8],
    config_toml: &str,
    provider: &impl Provider,
) -> Result<Vec<Action>> {
    let reader = runtime.instantiate_multicall_reader(wasm)?;
    let state_bytes = runtime.execute_multicall_reader_init(&reader, config_toml)?;
    let calls = runtime.execute_multicall_reader_requests(&reader)?;

    // The wit-generated Call3 and the alloy on-chain Call3 share the same
    // ABI layout but live in different modules — re-encode rather than
    // play type-system gymnastics.
    let onchain_calls: Vec<IMulticall3::Call3> = calls
        .into_iter()
        .map(|c| IMulticall3::Call3 {
            target: c.target,
            allowFailure: c.allowFailure,
            callData: c.callData,
        })
        .collect();

    let results = run_multicall_via_chain(provider, onchain_calls).await?;
    let (_new_state, actions) =
        runtime.execute_multicall_reader_handle(&reader, &state_bytes, &results)?;
    Ok(actions)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs ARBITRUM_HTTP_URL and a real Arbitrum RPC"]
async fn aave_rebalance_round_trip_on_arbitrum_fork() {
    let _ = dotenvy_load();
    let Some(rpc_url) = arbitrum_rpc() else {
        eprintln!("skipping: set ARBITRUM_HTTP_URL to enable");
        return;
    };

    // 1) Fork Arbitrum
    let anvil = Anvil::new().fork(&rpc_url).spawn();
    let signer: PrivateKeySigner = env::var("PRIVATE_KEY")
        .ok()
        .and_then(|s| s.trim_start_matches("0x").parse().ok())
        .unwrap_or_else(|| anvil.keys()[0].clone().into());
    let wallet_addr = signer.address();
    eprintln!("using wallet {wallet_addr}");

    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(anvil.endpoint().parse().unwrap());

    provider
        .anvil_set_balance(wallet_addr, U256::from(10u128.pow(19)))
        .await
        .unwrap();

    // 2) Seed wallet with 100 USDC
    let starting_usdc = token_units(100);
    set_usdc_balance(&provider, wallet_addr, starting_usdc)
        .await
        .unwrap();

    // 3) Load WASM components
    let multicall_wasm = load_multicall_cwasm();
    let strategy_wasm = load_strategy_cwasm();

    let multicall_toml = format!(
        r#"
account          = "{wallet_addr:?}"
token            = "{USDC_ARB:?}"
atoken           = "{AUSDC_ARB:?}"
token_decimals   = {TOKEN_DECIMALS}
indicator_prefix = "aave-rebalance"
every_x_block    = 1
"#,
    );
    let strategy_toml = format!(
        r#"
account          = "anvil|default"
onchain_address  = "{wallet_addr:?}"
indicator_prefix = "aave-rebalance"
token            = "{USDC_ARB:?}"
aave_pool        = "{AAVE_POOL_ARB:?}"
token_decimals   = {TOKEN_DECIMALS}
target           = "30"
buffer_pct       = "20"
dust             = "0.5"
"#,
    );

    let state: Arc<rengine_types::SharedState> = Default::default();
    let mut runtime = Runtime::new(state.clone()).unwrap();

    // 4) First multicall pass: expect wallet=100, aave=0
    let actions = run_aave_multicall(&mut runtime, &multicall_wasm, &multicall_toml, &provider)
        .await
        .unwrap();
    apply_actions(&state, &actions);
    assert_indicator(&state, "aave-rebalance:wallet", "100");
    assert_indicator(&state, "aave-rebalance:aave", "0");

    // 5) Strategy tick #1 → emits approve only (supply is staged for next
    // tick, after the approve receipt would normally clear the pending
    // counter on the host side).
    let strategy = runtime.instantiate_strategy(&strategy_wasm).unwrap();
    runtime.subscriptions(&strategy, &strategy_toml).unwrap();
    let approve_reqs = runtime.execute(&strategy, None).unwrap();
    assert_eq!(
        approve_reqs.requests.len(),
        1,
        "expected just approve, got {:?}",
        approve_reqs.requests
    );
    submit_evm_tx(&provider, &approve_reqs.requests[0])
        .await
        .unwrap();

    // 5b) Strategy tick #2 → now that approve has landed and (in a real
    // engine) `pending_transactions[approve] == 0`, emit supply. This
    // test doesn't run the full engine loop so the pending counter was
    // never bumped; the gate is exercised more thoroughly in the
    // strategy unit tests.
    let supply_reqs = runtime.execute(&strategy, None).unwrap();
    assert_eq!(
        supply_reqs.requests.len(),
        1,
        "expected supply on second tick, got {:?}",
        supply_reqs.requests
    );
    submit_evm_tx(&provider, &supply_reqs.requests[0])
        .await
        .unwrap();

    // 6) Re-read: wallet ~30, aave ~70
    let actions = run_aave_multicall(&mut runtime, &multicall_wasm, &multicall_toml, &provider)
        .await
        .unwrap();
    apply_actions(&state, &actions);
    let wallet_after = read_indicator(&state, "aave-rebalance:wallet");
    let aave_after = read_indicator(&state, "aave-rebalance:aave");
    eprintln!("after deposit: wallet={wallet_after} aave={aave_after}");
    assert!(
        (wallet_after - rust_decimal::Decimal::from(30)).abs() < rust_decimal::Decimal::ONE,
        "wallet should be ~30 USDC, got {wallet_after}",
    );
    assert!(
        aave_after >= rust_decimal::Decimal::from(69),
        "aave should be >= 69 USDC (interest may bump it slightly higher), got {aave_after}",
    );

    // 7) Drain wallet to 10 USDC → strategy should withdraw ~20 USDC
    set_usdc_balance(&provider, wallet_addr, token_units(10))
        .await
        .unwrap();
    let actions = run_aave_multicall(&mut runtime, &multicall_wasm, &multicall_toml, &provider)
        .await
        .unwrap();
    apply_actions(&state, &actions);
    assert_indicator(&state, "aave-rebalance:wallet", "10");

    let withdraw_reqs = runtime.execute(&strategy, None).unwrap();
    assert_eq!(
        withdraw_reqs.requests.len(),
        1,
        "expected single withdraw tx, got {:?}",
        withdraw_reqs.requests
    );
    submit_evm_tx(&provider, &withdraw_reqs.requests[0])
        .await
        .unwrap();

    // 8) Confirm wallet was replenished close to target
    let actions = run_aave_multicall(&mut runtime, &multicall_wasm, &multicall_toml, &provider)
        .await
        .unwrap();
    apply_actions(&state, &actions);
    let wallet_final = read_indicator(&state, "aave-rebalance:wallet");
    eprintln!("after withdraw: wallet={wallet_final}");
    assert!(
        wallet_final >= rust_decimal::Decimal::from(29),
        "wallet should be ~30 USDC after withdraw, got {wallet_final}",
    );
}

// --- helpers --------------------------------------------------------------

fn apply_actions(state: &Arc<rengine_types::SharedState>, actions: &[Action]) {
    let mut guard = state.edit();
    for action in actions {
        if let Action::SetIndicator(key, value) = action {
            guard.indicators.insert(key.clone(), *value);
        }
    }
}

fn read_indicator(state: &Arc<rengine_types::SharedState>, key: &str) -> rust_decimal::Decimal {
    let key: rengine_types::IndicatorKey = key.into();
    *state
        .read()
        .indicators
        .get(&key)
        .expect("indicator not set")
}

fn assert_indicator(state: &Arc<rengine_types::SharedState>, key: &str, expected: &str) {
    let got = read_indicator(state, key);
    let want: rust_decimal::Decimal = expected.parse().unwrap();
    assert_eq!(got, want, "indicator {key}: got {got} want {want}");
}

async fn submit_evm_tx(provider: &impl Provider, req: &ExecutionRequest) -> Result<()> {
    let ExecutionRequest::EvmTx((label, _account, payload)) = req else {
        anyhow::bail!("expected EvmTx, got {req:?}");
    };
    let decoded = <EvmTxRequest as SolValue>::abi_decode(&payload.0)?;
    eprintln!("submitting {label} → {:?}", decoded.to);
    let pending = provider
        .send_transaction(
            TransactionRequest::default()
                .to(decoded.to)
                .value(decoded.value)
                .input(Bytes::from(decoded.data.to_vec()).into()),
        )
        .await?;
    let receipt = pending.get_receipt().await?;
    anyhow::ensure!(
        receipt.status(),
        "tx {label} reverted (hash: {})",
        receipt.transaction_hash,
    );
    Ok(())
}

/// `.env` is parsed manually so we don't drag in the `dotenvy` crate just
/// for one optional file. Best-effort — missing file is fine.
fn dotenvy_load() -> Result<()> {
    let path = workspace_root().join(".env");
    let Ok(content) = fs::read_to_string(&path) else {
        return Ok(());
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        if env::var_os(key).is_none() {
            // Strip surrounding quotes if present.
            let value = value
                .trim()
                .trim_start_matches('"')
                .trim_end_matches('"')
                .trim_start_matches('\'')
                .trim_end_matches('\'');
            // SAFETY: tests run single-threaded with respect to env in this
            // file, and we only set vars not already present.
            unsafe {
                env::set_var(key, value);
            }
        }
    }
    Ok(())
}
