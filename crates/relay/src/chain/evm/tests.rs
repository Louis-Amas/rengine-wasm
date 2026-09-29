//! Unit tests for the EVM reader's pure functions on hand-written JSON
//! fixtures (`fixtures/`) mirroring real `eth_getTransactionByHash`,
//! `eth_getTransactionReceipt`, `debug_traceTransaction` (`callTracer`) and
//! `trace_transaction` payloads on Base (chain 8453). No node is involved.

use super::{
    checkpoints_from_raw,
    derive::{
        derive_execution, execution_fee_raw, finality_for, l1_fee_from_receipt_json, u256_to_raw,
        ExecutionInputs, TraceEvidence,
    },
    discovery::{
        apply_limit, classify_refusal, is_method_refused, is_result_cap_error,
        native_activity_hashes, page_bounds, parse_cursor, refusal_from_message,
        result_cap_message, Refusal,
    },
    multicall::{batch_plan, decode_balance_results, BatchEntry},
    split_reads, EvmRelayReader, RelayBalanceMulticall,
};
use crate::{
    chain::{DiscoveryWindow, ExecutionEvidence, RelayChainReader, TrackedSet},
    config::ResolvedChain,
};
use alloy::{
    primitives::{Address as EvmAddress, Bytes, B256, U256},
    providers::{
        bindings::IMulticall3::{getEthBalanceCall, Result as MulticallResult},
        RootProvider,
    },
    rpc::types::{
        trace::{geth::CallFrame, parity::LocalizedTransactionTrace},
        Transaction, TransactionReceipt,
    },
    sol_types::{SolCall, SolValue},
    transports::{RpcError, TransportError, TransportErrorKind},
};
use chrono::{TimeZone, Utc};
use evm::native_multicall::NativeMulticallReader;
use evm_types::erc20::ERC20Mock::balanceOfCall;
use rengine_config::TraceMode;
use rengine_types::{
    relay::{
        Address, Amount, AssetId, AssetRegistry, AssetRow, ChainId, ChainPoint, CoverageScope,
        EvidenceGap, ExecutionStatus, Finality, GapKind, HoldingKey, MetadataSource, Movement,
        MovementKind, MovementSource, ObservationSource, RawUnits, RelayAction, VmKind,
    },
    Action, Timestamp,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{atomic::Ordering, Arc},
};

const CHAIN: ChainId = 8453;
const WALLET: &str = "0x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2";
const WALLET_2: &str = "0x1111111111111111111111111111111111111111";
const ROUTER: &str = "0x3fc91a3afd70395cd496c647d5a6cc9d4b2b7fad";
const POOL: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";
const LIB: &str = "0x9999999999999999999999999999999999999999";
const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
const WETH: &str = "0x4200000000000000000000000000000000000006";
const UNSUPPORTED: &str = "0xdeaddeaddeaddeaddeaddeaddeaddeaddeaddead";
const MULTICALL3: &str = "0xca11bde05977b3631167028862be2a173976ca11";
const BLOCK: u64 = 20_000_000;
const TX_HASH: &str = "0x3f2a5b1c8d9e0f7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b7c6d5e4f3a";

const TX_SUCCESS: &str = include_str!("fixtures/tx_success.json");
const RECEIPT_SUCCESS: &str = include_str!("fixtures/receipt_success.json");
const RECEIPT_OPSTACK: &str = include_str!("fixtures/receipt_opstack.json");
const TX_FAILED: &str = include_str!("fixtures/tx_failed.json");
const RECEIPT_FAILED: &str = include_str!("fixtures/receipt_failed.json");
const CALLTRACER: &str = include_str!("fixtures/calltracer_nested_revert.json");
const FLAT_TRACES: &str = include_str!("fixtures/flat_traces_nested_revert.json");

fn evm(text: &str) -> Address {
    Address::evm(text).unwrap()
}

fn alloy_addr(text: &str) -> EvmAddress {
    text.parse().unwrap()
}

fn native() -> AssetId {
    AssetId::native(CHAIN)
}

fn token(text: &str) -> AssetId {
    AssetId::token(CHAIN, evm(text))
}

fn now() -> Timestamp {
    Utc.timestamp_opt(1_700_000_000, 0).unwrap().into()
}

fn amount(text: &str, decimals: u8) -> Amount {
    Amount::parse_exact(text, decimals).unwrap()
}

fn row(id: AssetId, decimals: u16, source: MetadataSource, symbol: &str) -> AssetRow {
    AssetRow {
        id,
        decimals,
        symbol: symbol.into(),
        name: symbol.into(),
        source,
    }
}

fn registry_with_native(with_native: bool) -> AssetRegistry {
    let mut rows = vec![
        row(token(USDC), 6, MetadataSource::Currencies, "USDC"),
        row(token(WETH), 18, MetadataSource::Currencies, "WETH"),
    ];
    if with_native {
        rows.push(row(native(), 18, MetadataSource::Config, "ETH"));
    }
    AssetRegistry::build(rows, BTreeMap::from([(CHAIN, VmKind::Evm)]))
}

fn registry() -> AssetRegistry {
    registry_with_native(true)
}

fn tracked_with(registry: AssetRegistry, wallets: &[&str]) -> TrackedSet {
    TrackedSet {
        chain_id: CHAIN,
        vm: VmKind::Evm,
        wallets: wallets.iter().map(|wallet| evm(wallet)).collect(),
        assets: BTreeSet::from([native(), token(USDC), token(UNSUPPORTED)]),
        registry: Arc::new(registry),
    }
}

fn tracked() -> TrackedSet {
    tracked_with(registry(), &[WALLET])
}

fn tx(json: &str) -> Transaction {
    serde_json::from_str(json).unwrap()
}

fn receipt(json: &str) -> TransactionReceipt {
    serde_json::from_str(json).unwrap()
}

fn inputs<'a>(
    tx: &'a Transaction,
    receipt: &'a TransactionReceipt,
    trace: TraceEvidence,
) -> ExecutionInputs<'a> {
    ExecutionInputs {
        chain_id: CHAIN,
        tx,
        receipt,
        l1_fee: None,
        block_timestamp: Some(1_726_000_000),
        head: BLOCK + 10,
        finality_confirmations: 32,
        trace,
        now: now(),
    }
}

fn derive(
    tx_json: &str,
    receipt_json: &str,
    trace: TraceEvidence,
    tracked: &TrackedSet,
) -> ExecutionEvidence {
    let tx = tx(tx_json);
    let receipt = receipt(receipt_json);
    derive_execution(inputs(&tx, &receipt, trace), tracked).unwrap()
}

/// A `callTracer` root without children: the trace is "available" but has
/// no internal transfers.
fn empty_trace() -> TraceEvidence {
    TraceEvidence::CallTracer(Box::default())
}

fn by_source(evidence: &ExecutionEvidence) -> BTreeMap<String, &Movement> {
    evidence
        .movements
        .iter()
        .map(|movement| (movement.id.source.to_string(), movement))
        .collect()
}

fn internal_paths(evidence: &ExecutionEvidence) -> BTreeMap<String, Amount> {
    evidence
        .movements
        .iter()
        .filter_map(|movement| match &movement.id.source {
            MovementSource::EvmInternalCall { trace_path } => {
                Some((trace_path.to_string(), movement.delta))
            }
            _ => None,
        })
        .collect()
}

fn padded(address: &str) -> String {
    format!("0x{:0>64}", &address[2..])
}

fn resolved_chain(trace_mode: TraceMode) -> ResolvedChain {
    ResolvedChain {
        rpc_balance_poll: false,
        venue: "base".into(),
        chain_id: CHAIN,
        vm: VmKind::Evm,
        rpc_url: None,
        native_symbol: Some("ETH".into()),
        native_decimals: Some(18),
        wallets: BTreeSet::from([evm(WALLET)]),
        tokens: BTreeSet::from([token(USDC)]),
        block_time: std::time::Duration::from_secs(1),
        every_x_block: 10,
        trace_mode,
        finality_confirmations: 32,
        commitment: "finalized".into(),
        scan_token_accounts: true,
    }
}

/// A JSON-RPC error object as the node would answer it (the payload type is
/// inferred from the variant, so no `json-rpc` facade feature is needed).
fn rpc_err(code: i64, message: &str) -> TransportError {
    RpcError::ErrorResp(
        serde_json::from_value(json!({ "code": code, "message": message })).unwrap(),
    )
}

// ---------------------------------------------------------------------------
// Execution derivation
// ---------------------------------------------------------------------------

#[test]
fn success_tx_yields_log_value_and_fee_movements() {
    let evidence = derive(TX_SUCCESS, RECEIPT_SUCCESS, empty_trace(), &tracked());
    let execution = &evidence.execution;
    assert_eq!(execution.id.chain_id, CHAIN);
    assert_eq!(execution.id.tx.as_str(), TX_HASH);
    assert_eq!(execution.block, BLOCK);
    assert_eq!(execution.status, ExecutionStatus::Success);
    assert_eq!(execution.finality, Finality::Pending { confirmations: 10 });
    assert!(execution.timestamp.is_some());
    assert!(!execution.fee_included_in_movements);
    assert!(execution.order_refs.is_empty() && execution.roles.is_empty());

    // 173_040 gas × 0.1 gwei, exact.
    let fee = execution.fee.as_ref().expect("fee present");
    assert_eq!(fee.payer, evm(WALLET));
    assert_eq!(fee.asset, native());
    assert_eq!(fee.amount, amount("0.000017304", 18));
    assert_eq!(fee.amount.to_string(), "0.000017304000000000");

    let movements = by_source(&evidence);
    assert_eq!(movements.len(), 4, "{:?}", evidence.movements);

    let usdc_out = movements["log:12"];
    assert_eq!(usdc_out.wallet, evm(WALLET));
    assert_eq!(usdc_out.asset, token(USDC));
    assert_eq!(usdc_out.delta, amount("-1", 6));
    assert_eq!(usdc_out.delta.to_string(), "-1.000000");
    assert_eq!(usdc_out.kind, MovementKind::Transfer);
    assert_eq!(usdc_out.counterparty, Some(evm(POOL)));
    assert_eq!(usdc_out.block, BLOCK);
    assert!(!usdc_out.pre_baseline);

    let weth_in = movements["log:14"];
    assert_eq!(weth_in.asset, token(WETH));
    assert_eq!(weth_in.delta, amount("0.02", 18));
    assert_eq!(weth_in.counterparty, Some(evm(POOL)));

    let value = movements["call"];
    assert_eq!(value.asset, native());
    assert_eq!(value.delta, amount("-0.05", 18));
    assert_eq!(value.counterparty, Some(evm(ROUTER)));
    assert_eq!(value.kind, MovementKind::Transfer);

    let gas = movements["gas"];
    assert_eq!(gas.asset, native());
    assert_eq!(gas.delta, amount("-0.000017304", 18));
    assert_eq!(gas.kind, MovementKind::Fee);
    assert_eq!(gas.counterparty, None);

    // Every movement id is unique and filed under this execution.
    let ids: BTreeSet<_> = evidence.movements.iter().map(|m| m.id.clone()).collect();
    assert_eq!(ids.len(), 4);
    assert!(ids.iter().all(|id| id.execution == execution.id));

    // The swap event is ignored; the erc721-style Transfer to the wallet is
    // flagged, not decoded as a token movement.
    assert!(execution
        .gaps
        .iter()
        .any(|gap| matches!(gap, EvidenceGap::UnsupportedProtocol { detail } if detail.contains("log 15"))));
    assert!(!execution.gaps.contains(&EvidenceGap::TraceUnavailable));
    assert!(evidence.gaps.is_empty(), "{:?}", evidence.gaps);
}

#[test]
fn failed_tx_yields_only_the_gas_fee() {
    let evidence = derive(
        TX_FAILED,
        RECEIPT_FAILED,
        TraceEvidence::NotAttempted,
        &tracked(),
    );
    assert_eq!(evidence.execution.status, ExecutionStatus::Failed);
    assert_eq!(evidence.execution.block, BLOCK + 5);
    assert_eq!(evidence.movements.len(), 1, "{:?}", evidence.movements);
    let gas = &evidence.movements[0];
    assert_eq!(gas.id.source, MovementSource::EvmGasFee);
    assert_eq!(gas.kind, MovementKind::Fee);
    // 55_000 gas × 1 gwei, exact.
    assert_eq!(gas.delta, amount("-0.000055", 18));
    assert_eq!(gas.delta.to_string(), "-0.000055000000000000");
    assert_eq!(
        evidence.execution.fee.as_ref().unwrap().amount,
        amount("0.000055", 18)
    );
    assert!(
        !evidence
            .execution
            .gaps
            .contains(&EvidenceGap::TraceUnavailable),
        "a failed tx needs no trace"
    );
    assert!(evidence.gaps.is_empty());
}

#[test]
fn op_stack_l1_fee_is_part_of_the_execution_fee() {
    let raw: Value = serde_json::from_str(RECEIPT_OPSTACK).unwrap();
    let l1_fee = l1_fee_from_receipt_json(&raw).unwrap();
    assert_eq!(l1_fee, Some(RawUnits::parse("50000000000000").unwrap()));

    let plain: Value = serde_json::from_str(RECEIPT_SUCCESS).unwrap();
    assert_eq!(l1_fee_from_receipt_json(&plain).unwrap(), None);
    assert_eq!(
        l1_fee_from_receipt_json(&json!({ "l1Fee": null })).unwrap(),
        None
    );
    assert!(l1_fee_from_receipt_json(&json!({ "l1Fee": 12 })).is_err());
    assert!(l1_fee_from_receipt_json(&json!({ "l1Fee": "1234" })).is_err());

    let tx = tx(TX_SUCCESS);
    let receipt: TransactionReceipt = serde_json::from_value(raw).unwrap();
    let evidence = derive_execution(
        ExecutionInputs {
            l1_fee,
            ..inputs(&tx, &receipt, empty_trace())
        },
        &tracked(),
    )
    .unwrap();
    // 17_304_000_000_000 + 50_000_000_000_000 wei.
    assert_eq!(
        evidence.execution.fee.as_ref().unwrap().amount,
        amount("0.000067304", 18)
    );
    assert_eq!(
        by_source(&evidence)["gas"].delta.to_string(),
        "-0.000067304000000000"
    );
}

#[test]
fn fee_math_is_exact_and_refuses_to_truncate() {
    assert_eq!(
        execution_fee_raw(173_040, 100_000_000, None, None).unwrap(),
        RawUnits::parse("17304000000000").unwrap()
    );
    // EIP-4844 senders pay blob gas too.
    assert_eq!(
        execution_fee_raw(21_000, 10_000_000_000, Some((131_072, 1)), None)
            .unwrap()
            .digits(),
        "210000000131072"
    );
    let l1 = RawUnits::parse("50000000000000").unwrap();
    assert_eq!(
        execution_fee_raw(173_040, 100_000_000, None, Some(&l1))
            .unwrap()
            .digits(),
        "67304000000000"
    );
    // An l1Fee beyond uint256 is an error, never saturated.
    let too_big = RawUnits::parse(&"9".repeat(80)).unwrap();
    assert!(execution_fee_raw(1, 1, None, Some(&too_big)).is_err());

    assert_eq!(
        u256_to_raw(U256::MAX).digits(),
        "115792089237316195423570985008687907853269984665640564039457584007913129639935"
    );
    assert_eq!(u256_to_raw(U256::ZERO), RawUnits::ZERO);
}

#[test]
fn finality_thresholds() {
    assert_eq!(
        finality_for(100, 131, 32),
        Finality::Pending { confirmations: 31 }
    );
    assert_eq!(finality_for(100, 132, 32), Finality::Final);
    assert_eq!(
        finality_for(100, 90, 32),
        Finality::Pending { confirmations: 0 },
        "a lagging head never underflows"
    );
    assert_eq!(finality_for(5, 5, 0), Finality::Final);
}

#[test]
fn call_tracer_skips_reverted_subtrees_zero_values_and_non_moving_frames() {
    let root: CallFrame = serde_json::from_str(CALLTRACER).unwrap();
    let evidence = derive(
        TX_SUCCESS,
        RECEIPT_SUCCESS,
        TraceEvidence::CallTracer(Box::new(root)),
        &tracked(),
    );
    let paths = internal_paths(&evidence);
    // [0] refund 0.01 ETH; [3.0] 1 ETH. Not [1.0] (parent reverted), not [2]
    // (delegatecall inherits value), not [2.0] (zero), not [4] (staticcall).
    assert_eq!(
        paths,
        BTreeMap::from([
            ("0".to_string(), amount("0.01", 18)),
            ("3.0".to_string(), amount("1", 18)),
        ]),
        "{paths:?}"
    );
    let refund = &by_source(&evidence)["trace:0"];
    assert_eq!(refund.wallet, evm(WALLET));
    assert_eq!(refund.asset, native());
    assert_eq!(refund.kind, MovementKind::Transfer);
    assert_eq!(refund.counterparty, Some(evm(ROUTER)));
    // The root value is the call-value movement, never an internal call.
    assert!(by_source(&evidence).contains_key("call"));
    assert!(!evidence
        .execution
        .gaps
        .contains(&EvidenceGap::TraceUnavailable));
    assert!(evidence.gaps.is_empty());
}

#[test]
fn flat_traces_yield_the_same_paths_as_the_call_tracer() {
    let traces: Vec<LocalizedTransactionTrace> = serde_json::from_str(FLAT_TRACES).unwrap();
    let evidence = derive(
        TX_SUCCESS,
        RECEIPT_SUCCESS,
        TraceEvidence::Flat(traces),
        &tracked(),
    );
    assert_eq!(
        internal_paths(&evidence),
        BTreeMap::from([
            ("0".to_string(), amount("0.01", 18)),
            ("3.0".to_string(), amount("1", 18)),
        ])
    );
}

#[test]
fn trace_unsupported_flags_execution_and_every_tracked_wallet() {
    let set = tracked_with(registry(), &[WALLET, WALLET_2]);
    let evidence = derive(
        TX_SUCCESS,
        RECEIPT_SUCCESS,
        TraceEvidence::Unsupported {
            detail: "debug_traceTransaction: method not found".into(),
        },
        &set,
    );
    assert!(evidence
        .execution
        .gaps
        .contains(&EvidenceGap::TraceUnavailable));
    let wallet_gaps: Vec<_> = evidence
        .gaps
        .iter()
        .filter(|gap| gap.kind == GapKind::TraceUnavailable)
        .collect();
    assert_eq!(wallet_gaps.len(), 2);
    assert!(wallet_gaps
        .iter()
        .all(|gap| matches!(&gap.scope, CoverageScope::Wallet(key) if key.chain_id == CHAIN)));
    assert!(wallet_gaps[0].detail.contains("method not found"));
    // Log, value and fee movements are still derived.
    assert_eq!(evidence.movements.len(), 4);
}

#[test]
fn trace_unavailable_for_one_call_flags_only_the_execution() {
    let set = tracked_with(registry(), &[WALLET, WALLET_2]);
    let evidence = derive(
        TX_SUCCESS,
        RECEIPT_SUCCESS,
        TraceEvidence::Unavailable {
            detail: "debug_traceTransaction: historical state not available in path scheme yet"
                .into(),
        },
        &set,
    );
    assert!(evidence
        .execution
        .gaps
        .contains(&EvidenceGap::TraceUnavailable));
    let trace_gaps: Vec<_> = evidence
        .gaps
        .iter()
        .filter(|gap| gap.kind == GapKind::TraceUnavailable)
        .collect();
    assert_eq!(trace_gaps.len(), 1, "{trace_gaps:?}");
    assert_eq!(
        trace_gaps[0].scope,
        CoverageScope::Execution(evidence.execution.id.clone()),
        "a per-call failure is not a chain-wide wallet gap"
    );
    assert!(trace_gaps[0].detail.contains("path scheme"));
    assert!(!evidence
        .gaps
        .iter()
        .any(|gap| matches!(gap.scope, CoverageScope::Wallet(_))));
    assert_eq!(evidence.movements.len(), 4);
}

#[test]
fn unsupported_token_transfer_is_a_gap_never_a_zero() {
    let receipt_json = RECEIPT_SUCCESS.replace(USDC, UNSUPPORTED);
    let evidence = derive(TX_SUCCESS, &receipt_json, empty_trace(), &tracked());
    assert!(evidence
        .movements
        .iter()
        .all(|movement| movement.asset != token(UNSUPPORTED)));
    assert!(evidence
        .movements
        .iter()
        .all(|movement| !movement.delta.is_zero()));
    assert_eq!(evidence.movements.len(), 3, "weth, value and gas remain");
    assert!(evidence
        .execution
        .gaps
        .contains(&EvidenceGap::UnsupportedAsset {
            asset: token(UNSUPPORTED)
        }));
    let gap = evidence
        .gaps
        .iter()
        .find(|gap| gap.kind == GapKind::UnsupportedAsset)
        .unwrap();
    assert_eq!(gap.scope, CoverageScope::Asset(token(UNSUPPORTED)));
    assert!(gap.detail.contains("log:12"));
}

#[test]
fn native_asset_without_metadata_means_no_fee_and_a_gap() {
    let set = tracked_with(registry_with_native(false), &[WALLET]);
    let evidence = derive(TX_SUCCESS, RECEIPT_SUCCESS, empty_trace(), &set);
    assert!(
        evidence.execution.fee.is_none(),
        "no default 18 decimals for the native asset"
    );
    assert!(evidence
        .movements
        .iter()
        .all(|movement| movement.asset != native()));
    assert_eq!(evidence.movements.len(), 2, "only the two token logs");
    assert!(evidence
        .execution
        .gaps
        .contains(&EvidenceGap::UnsupportedAsset { asset: native() }));
    assert!(evidence.gaps.iter().any(|gap| {
        gap.kind == GapKind::UnsupportedAsset && gap.scope == CoverageScope::Asset(native())
    }));
}

#[test]
fn transfer_between_two_tracked_wallets_records_both_sides() {
    // Log 12 becomes wallet -> wallet_2, both tracked.
    let receipt_json = RECEIPT_SUCCESS.replacen(&padded(POOL), &padded(WALLET_2), 1);
    let set = tracked_with(registry(), &[WALLET, WALLET_2]);
    let evidence = derive(TX_SUCCESS, &receipt_json, empty_trace(), &set);
    let mut usdc: Vec<_> = evidence
        .movements
        .iter()
        .filter(|movement| movement.asset == token(USDC))
        .collect();
    usdc.sort_by(|a, b| a.wallet.cmp(&b.wallet));
    assert_eq!(usdc.len(), 2, "{usdc:?}");
    let debit = usdc
        .iter()
        .find(|m| m.wallet == evm(WALLET))
        .expect("debit side");
    let credit = usdc
        .iter()
        .find(|m| m.wallet == evm(WALLET_2))
        .expect("credit side");
    assert_eq!(debit.delta, amount("-1", 6));
    assert_eq!(debit.counterparty, Some(evm(WALLET_2)));
    assert_eq!(credit.delta, amount("1", 6));
    assert_eq!(credit.counterparty, Some(evm(WALLET)));
    // Same position, different ids: the wallet is part of the identity.
    assert_eq!(debit.id.source, credit.id.source);
    assert_ne!(debit.id, credit.id);
    assert_eq!(debit.id.wallet, debit.wallet);
    assert!(
        !evidence
            .gaps
            .iter()
            .any(|gap| gap.kind == GapKind::AccountingError),
        "{:?}",
        evidence.gaps
    );
}

#[test]
fn self_transfer_nets_to_nothing() {
    let receipt_json = RECEIPT_SUCCESS.replacen(&padded(POOL), &padded(WALLET), 1);
    let evidence = derive(TX_SUCCESS, &receipt_json, empty_trace(), &tracked());
    assert!(evidence
        .movements
        .iter()
        .all(|movement| movement.asset != token(USDC)));
    assert!(evidence.gaps.is_empty());
}

#[test]
fn transaction_and_receipt_from_different_blocks_are_rejected() {
    let tx = tx(TX_SUCCESS);
    let receipt = receipt(RECEIPT_FAILED);
    let err = derive_execution(inputs(&tx, &receipt, empty_trace()), &tracked()).unwrap_err();
    assert!(err.to_string().contains("re-fetch"), "{err}");
}

#[test]
fn transaction_and_receipt_from_different_forks_at_same_height_are_rejected() {
    let tx = tx(TX_SUCCESS);
    let mut receipt = receipt(RECEIPT_SUCCESS);
    receipt.block_hash = Some(B256::repeat_byte(0x55));
    let err = derive_execution(inputs(&tx, &receipt, empty_trace()), &tracked()).unwrap_err();
    assert!(err.to_string().contains("different block hashes"), "{err}");
}

// ---------------------------------------------------------------------------
// Balance multicall and pinned reads
// ---------------------------------------------------------------------------

fn multicall_results(values: &[Option<U256>]) -> Vec<MulticallResult> {
    values
        .iter()
        .map(|value| match value {
            Some(value) => MulticallResult {
                success: true,
                returnData: value.abi_encode().into(),
            },
            None => MulticallResult {
                success: false,
                returnData: Bytes::new(),
            },
        })
        .collect()
}

#[test]
fn multicall_plan_and_requests_follow_holdings_order() {
    let set = tracked();
    let (plan, skipped) = batch_plan(&set);
    assert!(skipped.is_empty());
    let assets: Vec<_> = plan.iter().map(|entry| entry.key.asset.clone()).collect();
    assert_eq!(assets, vec![native(), token(USDC), token(UNSUPPORTED)]);
    assert!(plan.iter().all(|entry| entry.wallet == alloy_addr(WALLET)));
    assert_eq!(plan[0].token, None);
    assert_eq!(plan[1].token, Some(alloy_addr(USDC)));

    let reader = RelayBalanceMulticall::new(alloy_addr(MULTICALL3), set, 5);
    assert_eq!(reader.config().every_x_block, 5);
    let calls = reader.requests();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|call| call.allowFailure));
    assert_eq!(calls[0].target, alloy_addr(MULTICALL3));
    assert_eq!(
        calls[0].callData.as_ref(),
        getEthBalanceCall {
            addr: alloy_addr(WALLET),
        }
        .abi_encode()
        .as_slice()
    );
    assert_eq!(calls[1].target, alloy_addr(USDC));
    assert_eq!(&calls[1].callData[..4], &balanceOfCall::SELECTOR);
    assert_eq!(calls[2].target, alloy_addr(UNSUPPORTED));
}

#[test]
fn multicall_handle_at_block_keeps_the_pinned_flag_and_never_emits_zero_for_failures() {
    let set = tracked();
    let reader = RelayBalanceMulticall::new(alloy_addr(MULTICALL3), set, 1);
    let results = multicall_results(&[
        Some(U256::from(1_500_000_000_000_000_000_u128)),
        None,
        Some(U256::from(7_u64)),
    ]);

    let actions = reader.handle_at_block(BLOCK, false, &results).unwrap();
    assert_eq!(actions.len(), 3);
    let mut checkpoints = Vec::new();
    let mut gaps = Vec::new();
    for action in actions {
        match action {
            Action::Relay(RelayAction::BalanceObserved(checkpoint)) => checkpoints.push(checkpoint),
            Action::Relay(RelayAction::CoverageGap(gap)) => gaps.push(gap),
            other => panic!("unexpected action {other:?}"),
        }
    }
    assert_eq!(checkpoints.len(), 1, "{checkpoints:?}");
    let native_checkpoint = &checkpoints[0];
    assert_eq!(
        native_checkpoint.key,
        HoldingKey {
            wallet: evm(WALLET),
            asset: native(),
        }
    );
    assert_eq!(native_checkpoint.balance, amount("1.5", 18));
    assert_eq!(
        native_checkpoint.at,
        ChainPoint {
            number: BLOCK,
            pinned: false,
            hash: None,
        }
    );
    assert_eq!(native_checkpoint.source, ObservationSource::EvmMulticall);
    // Failed sub-call → rpc gap on the holding; unsupported token → asset gap.
    assert!(gaps.iter().any(|gap| {
        gap.kind == GapKind::RpcError
            && gap.scope
                == CoverageScope::Holding(HoldingKey {
                    wallet: evm(WALLET),
                    asset: token(USDC),
                })
    }));
    assert!(gaps.iter().any(|gap| {
        gap.kind == GapKind::UnsupportedAsset
            && gap.scope == CoverageScope::Asset(token(UNSUPPORTED))
    }));

    let pinned = reader.handle_at_block(BLOCK + 1, true, &results).unwrap();
    assert!(pinned.iter().any(|action| matches!(
        action,
        Action::Relay(RelayAction::BalanceObserved(checkpoint))
            if checkpoint.at.pinned && checkpoint.at.number == BLOCK + 1
    )));

    // A result-count mismatch and the block-less entry point are errors,
    // never silent zeros.
    assert!(reader.handle_at_block(BLOCK, true, &results[..2]).is_err());
    assert!(reader.handle(&results).is_err());
}

#[test]
fn multicall_undecodable_return_data_is_a_gap() {
    let set = tracked();
    let (plan, skipped) = batch_plan(&set);
    let results = vec![
        MulticallResult {
            success: true,
            returnData: Bytes::new(),
        },
        MulticallResult {
            success: true,
            returnData: Bytes::from_static(&[1, 2, 3]),
        },
        MulticallResult {
            success: true,
            returnData: U256::from(1_u64).abi_encode().into(),
        },
    ];
    let at = ChainPoint {
        number: 1,
        pinned: true,
        hash: None,
    };
    let actions =
        decode_balance_results(&plan, &skipped, &set.registry, &at, &results, now()).unwrap();
    assert_eq!(actions.len(), 3);
    assert!(actions.iter().take(2).all(|action| matches!(
        action,
        Action::Relay(RelayAction::CoverageGap(gap)) if gap.kind == GapKind::RpcError
    )));
}

#[test]
fn checkpoints_from_pinned_reads_use_the_rpc_source() {
    let set = tracked();
    let (plan, _) = batch_plan(&set);
    let entries: Vec<&BatchEntry> = plan.iter().take(2).collect();
    let units = vec![
        RawUnits::parse("2000000000000000000").unwrap(),
        RawUnits::parse("2500000").unwrap(),
    ];
    let at = ChainPoint {
        number: 77,
        pinned: true,
        hash: None,
    };
    let checkpoints = checkpoints_from_raw(&entries, &units, &set.registry, &at, now());
    assert_eq!(checkpoints.len(), 2);
    assert_eq!(checkpoints[0].balance, amount("2", 18));
    assert_eq!(checkpoints[1].balance, amount("2.5", 6));
    assert!(checkpoints
        .iter()
        .all(|checkpoint| checkpoint.source == ObservationSource::EvmRpc && checkpoint.at == at));
}

// ---------------------------------------------------------------------------
// Activity discovery helpers
// ---------------------------------------------------------------------------

#[test]
fn page_bounds_follow_cursor_window_and_head() {
    let window = DiscoveryWindow::default();
    // No cursor, no lower bound: the most recent chunk.
    assert_eq!(
        page_bounds(None, &window, 10_000, 0, 2_000),
        Some((8_001, 10_000))
    );
    // The cursor is the last scanned block; the page continues after it.
    assert_eq!(
        page_bounds(Some(8_000), &window, 20_000, 0, 2_000),
        Some((8_001, 10_000))
    );
    // Clipped by head.
    assert_eq!(
        page_bounds(Some(9_500), &window, 10_000, 0, 2_000),
        Some((9_501, 10_000))
    );
    // Nothing new yet.
    assert_eq!(page_bounds(Some(10_000), &window, 10_000, 0, 2_000), None);
    assert_eq!(page_bounds(Some(10_500), &window, 10_000, 0, 2_000), None);
    // Explicit window.
    let bounded = DiscoveryWindow {
        from: Some(100),
        to: Some(150),
        limit: 0,
    };
    assert_eq!(
        page_bounds(None, &bounded, 10_000, 0, 2_000),
        Some((100, 150))
    );
    assert_eq!(
        page_bounds(Some(120), &bounded, 10_000, 0, 2_000),
        Some((121, 150))
    );
    assert_eq!(
        page_bounds(Some(50), &bounded, 10_000, 0, 2_000),
        Some((100, 150)),
        "the cursor never goes below window.from"
    );
    assert_eq!(
        page_bounds(None, &bounded, 120, 0, 2_000),
        Some((100, 120)),
        "window.to is clipped by head"
    );
    let ahead = DiscoveryWindow {
        from: Some(5),
        to: None,
        limit: 0,
    };
    assert_eq!(page_bounds(None, &ahead, 3, 0, 2_000), None);
    // A zero chunk is treated as one block.
    assert_eq!(page_bounds(None, &window, 10, 0, 0), Some((10, 10)));
}

#[test]
fn page_bounds_stop_at_the_finality_distance() {
    let window = DiscoveryWindow::default();
    // The last 32 blocks can still be reorganised: they are not scanned yet.
    assert_eq!(
        page_bounds(Some(9_500), &window, 10_000, 32, 2_000),
        Some((9_501, 9_968))
    );
    assert_eq!(
        page_bounds(None, &window, 10_000, 32, 2_000),
        Some((7_969, 9_968)),
        "without a cursor the most recent chunk ends at the settled head"
    );
    // A cursor at the settled head waits for the chain to move on; a
    // cursor beyond it (a lower finality setting earlier) never yields an
    // inverted page.
    assert_eq!(page_bounds(Some(9_968), &window, 10_000, 32, 2_000), None);
    assert_eq!(page_bounds(Some(9_990), &window, 10_000, 32, 2_000), None);
    // Once the head advanced past the distance the page continues.
    assert_eq!(
        page_bounds(Some(9_968), &window, 10_033, 32, 2_000),
        Some((9_969, 10_001))
    );
    // window.to is clipped by the settled head, not the head.
    let bounded = DiscoveryWindow {
        from: Some(9_900),
        to: Some(9_990),
        limit: 0,
    };
    assert_eq!(
        page_bounds(None, &bounded, 10_000, 32, 2_000),
        Some((9_900, 9_968))
    );
    // A head below the finality distance settles at block 0.
    assert_eq!(page_bounds(None, &window, 10, 32, 2_000), Some((0, 0)));
    assert_eq!(page_bounds(Some(0), &window, 10, 32, 2_000), None);
}

#[test]
fn cursor_parsing() {
    assert_eq!(parse_cursor(None).unwrap(), None);
    assert_eq!(parse_cursor(Some(" 12345 ")).unwrap(), Some(12_345));
    assert!(parse_cursor(Some("0xabc")).is_err());
    assert!(parse_cursor(Some("5VERv8NMvzbJMEkV8xnrLkEaWRtSz9Co")).is_err());
}

#[test]
fn limit_cuts_pages_at_block_boundaries() {
    let hash = B256::repeat_byte;
    let entries = vec![
        (10, 0, hash(1)),
        (10, 1, hash(2)),
        (11, 0, hash(3)),
        (12, 0, hash(4)),
        (12, 1, hash(5)),
    ];
    // Unlimited.
    assert_eq!(
        apply_limit(entries.clone(), 0, 10, 20),
        (entries.clone(), 20)
    );
    // Limit 3: block 11 fits, block 12 does not.
    let (kept, end) = apply_limit(entries.clone(), 3, 10, 20);
    assert_eq!(kept.len(), 3);
    assert_eq!(end, 11);
    // Limit 1: the first block alone exceeds it and is kept whole.
    let (kept, end) = apply_limit(entries.clone(), 1, 10, 20);
    assert_eq!(kept.len(), 2);
    assert_eq!(end, 10);
    // Limit 4: block 12 is the first block that does not fit entirely.
    let (kept, end) = apply_limit(entries, 4, 10, 20);
    assert_eq!(kept.len(), 3);
    assert_eq!(end, 11);
}

#[test]
fn limit_never_moves_the_page_end_below_its_start() {
    let hash = B256::repeat_byte;
    // A node answered with entries from before the requested range.
    let entries = vec![
        (5, 0, hash(1)),
        (5, 1, hash(2)),
        (10, 0, hash(3)),
        (12, 0, hash(4)),
    ];
    // Limit 1 would cut at block 5 — below the page start of 10 — and the
    // cursor would walk backwards; the end is clamped to the start instead
    // and everything up to it is kept.
    let (kept, end) = apply_limit(entries.clone(), 1, 10, 20);
    assert_eq!(end, 10);
    assert_eq!(kept.len(), 3, "{kept:?}");
    assert!(kept.iter().all(|(block, _, _)| *block <= 10));
    // Limit 3: block 12 is the first block that does not fit; nothing to clamp.
    let (kept, end) = apply_limit(entries, 3, 10, 20);
    assert_eq!(end, 11);
    assert_eq!(kept.len(), 3);
}

#[test]
fn rpc_error_classification() {
    // Method-level refusals: the endpoint does not have the method. Only
    // these are remembered for the process.
    for (code, message) in [
        (-32601, "Method not found"),
        (-32601, "anything"),
        (
            -32000,
            "the method debug_traceTransaction does not exist/is not available",
        ),
        (
            -32600,
            "Unsupported method: trace_filter. See available methods at https://docs.example",
        ),
        (-32000, "Method debug_traceTransaction is not supported"),
    ] {
        assert!(is_method_refused(&rpc_err(code, message)), "{message}");
        assert_eq!(
            refusal_from_message(code, message),
            Some(Refusal::Method),
            "{message}"
        );
    }
    // Declined calls: the method exists, this call was refused. Never
    // sticky — a geth path-scheme node answers the next execution just fine.
    for (code, message) in [
        (-32000, "historical state not available in path scheme yet"),
        (-32602, "trace_filter is not supported on this network"),
        (-32000, "debug_traceTransaction is disabled"),
        (-32000, "tracing is not enabled on this node"),
        (-32000, "method not whitelisted for this api key"),
        (-32000, "method not allowed"),
    ] {
        assert!(!is_method_refused(&rpc_err(code, message)), "{message}");
        assert_eq!(
            classify_refusal(&rpc_err(code, message)),
            Some(Refusal::Call),
            "{message}"
        );
    }
    // Transient failures are neither.
    for (code, message) in [
        (-32000, "execution timeout"),
        (-32000, "method handler crashed"),
        (-32000, "header not found"),
    ] {
        assert_eq!(classify_refusal(&rpc_err(code, message)), None, "{message}");
    }
    assert_eq!(
        classify_refusal(&TransportErrorKind::custom_str("connection refused")),
        None
    );
    assert!(!is_method_refused(&TransportErrorKind::custom_str(
        "the method debug_traceTransaction does not exist/is not available"
    )));

    for message in [
        "query returned more than 10000 results. Try with this block range [0x1, 0x2]",
        "Log response size exceeded. You can make eth_getLogs requests with up to a 2K block range",
        "eth_getLogs is limited to a 10,000 range",
        "query exceeds max block range 100000",
        "block range is too wide",
        "exceed maximum block range: 5000",
    ] {
        assert!(result_cap_message(message), "{message}");
    }
    for message in [
        "429 Too Many Requests",
        "rate limit exceeded",
        "execution reverted",
        "header not found",
    ] {
        assert!(!result_cap_message(message), "{message}");
    }
    assert!(is_result_cap_error(&rpc_err(
        -32005,
        "query returned more than 10000 results"
    )));
    assert!(!is_result_cap_error(&rpc_err(-32000, "header not found")));
    assert!(!is_result_cap_error(&TransportErrorKind::custom_str(
        "query returned more than 10000 results"
    )));
}

#[test]
fn native_activity_picks_the_sender_and_value_frames() {
    let traces: Vec<LocalizedTransactionTrace> = serde_json::from_str(FLAT_TRACES).unwrap();
    let found = native_activity_hashes(&traces, alloy_addr(WALLET));
    assert_eq!(found.len(), 1);
    let hash: B256 = TX_HASH.parse().unwrap();
    assert_eq!(found[&hash], (BLOCK, 7));
    // Only reached through a delegatecall carrying an inherited value.
    assert!(native_activity_hashes(&traces, alloy_addr(LIB)).is_empty());
    // Not in the trace at all.
    assert!(native_activity_hashes(&traces, alloy_addr(POOL)).is_empty());
}

/// The `trace_filter` fixture with `field` removed from every entry.
fn flat_traces_without(field: &str) -> Vec<LocalizedTransactionTrace> {
    let mut entries: Vec<Value> = serde_json::from_str(FLAT_TRACES).unwrap();
    for entry in &mut entries {
        entry.as_object_mut().unwrap().remove(field);
    }
    serde_json::from_value(Value::Array(entries)).unwrap()
}

#[test]
fn native_activity_skips_entries_without_a_block_or_hash() {
    // A pending / malformed entry has no position to page from. Recording it
    // at block 0 would pull the page end below its start and stall the
    // cursor; it is skipped like the log path skips such logs.
    let without_block = flat_traces_without("blockNumber");
    assert!(without_block.iter().all(|t| t.block_number.is_none()));
    assert!(native_activity_hashes(&without_block, alloy_addr(WALLET)).is_empty());

    let without_hash = flat_traces_without("transactionHash");
    assert!(without_hash.iter().all(|t| t.transaction_hash.is_none()));
    assert!(native_activity_hashes(&without_hash, alloy_addr(WALLET)).is_empty());

    // A missing position alone is tolerated (it only orders within a block).
    let without_position = flat_traces_without("transactionPosition");
    let found = native_activity_hashes(&without_position, alloy_addr(WALLET));
    let hash: B256 = TX_HASH.parse().unwrap();
    assert_eq!(found[&hash], (BLOCK, 0));

    // Mixed: the well-formed entries still count, the malformed one does not.
    let mut mixed: Vec<LocalizedTransactionTrace> = serde_json::from_str(FLAT_TRACES).unwrap();
    let mut stray: LocalizedTransactionTrace = mixed[0].clone();
    stray.block_number = None;
    stray.transaction_hash = Some(B256::repeat_byte(0xab));
    mixed.push(stray);
    let found = native_activity_hashes(&mixed, alloy_addr(WALLET));
    assert_eq!(found.len(), 1);
    assert_eq!(found[&hash], (BLOCK, 7));
}

// ---------------------------------------------------------------------------
// Reader state that needs no node
// ---------------------------------------------------------------------------

#[tokio::test]
async fn trace_mode_off_needs_no_rpc_and_wallet_gaps_are_reported_once_per_chain() {
    let reader = EvmRelayReader::new(
        RootProvider::new_http("http://127.0.0.1:1".parse().unwrap()),
        resolved_chain(TraceMode::Off),
        Arc::new(registry()),
    );
    assert_eq!(reader.chain_id(), CHAIN);
    assert_eq!(reader.vm(), VmKind::Evm);

    let trace = reader.fetch_trace(B256::ZERO).await;
    assert_eq!(trace, TraceEvidence::Disabled);
    let disabled = derive(TX_SUCCESS, RECEIPT_SUCCESS, trace, &tracked());
    assert!(disabled
        .gaps
        .iter()
        .all(|g| g.kind != GapKind::TraceUnavailable));
    assert!(!disabled
        .execution
        .gaps
        .contains(&EvidenceGap::TraceUnavailable));
    // An endpoint which actually lacks tracing still reports its limitation once.
    let trace = TraceEvidence::Unsupported {
        detail: "method unavailable".into(),
    };

    let set = tracked();
    let mut first = derive(TX_SUCCESS, RECEIPT_SUCCESS, trace.clone(), &set);
    reader.dedupe_trace_gaps(&mut first);
    assert!(
        first
            .gaps
            .iter()
            .any(|gap| gap.kind == GapKind::TraceUnavailable),
        "first time: the wallet gap is kept"
    );

    let mut second = derive(TX_SUCCESS, RECEIPT_SUCCESS, trace, &set);
    reader.dedupe_trace_gaps(&mut second);
    assert!(
        second
            .gaps
            .iter()
            .all(|gap| gap.kind != GapKind::TraceUnavailable),
        "later executions carry only the evidence gap"
    );
    assert!(second
        .execution
        .gaps
        .contains(&EvidenceGap::TraceUnavailable));

    // A per-call failure after that still names its execution: the
    // once-per-chain dedupe only concerns the wallet-wide gaps.
    let mut per_call = derive(
        TX_SUCCESS,
        RECEIPT_SUCCESS,
        TraceEvidence::Unavailable {
            detail: "debug_traceTransaction: historical state not available".into(),
        },
        &set,
    );
    reader.dedupe_trace_gaps(&mut per_call);
    assert!(per_call.gaps.iter().any(|gap| {
        gap.kind == GapKind::TraceUnavailable
            && gap.scope == CoverageScope::Execution(per_call.execution.id.clone())
    }));
}

#[tokio::test]
async fn only_a_missing_method_is_remembered() {
    // Nothing listens on port 1: every request fails at the transport, which
    // is a failure of that call, never a statement about the method.
    let reader = EvmRelayReader::new(
        RootProvider::new_http("http://127.0.0.1:1".parse().unwrap()),
        resolved_chain(TraceMode::Auto),
        Arc::new(registry()),
    );
    let support = &reader.rpc_support;
    for _ in 0..2 {
        let trace = reader.fetch_trace(B256::ZERO).await;
        assert!(
            matches!(&trace, TraceEvidence::Unavailable { detail }
                if detail.contains("debug_traceTransaction") && detail.contains("trace_transaction")),
            "{trace:?}"
        );
        assert!(!support.debug_trace_missing.load(Ordering::Relaxed));
        assert!(!support.trace_transaction_missing.load(Ordering::Relaxed));
    }

    // With the callTracer known to be missing, `Auto` still asks for flat
    // traces on every execution; the outcome stays per-call.
    support.debug_trace_missing.store(true, Ordering::Relaxed);
    let trace = reader.fetch_trace(B256::ZERO).await;
    assert!(
        matches!(&trace, TraceEvidence::Unavailable { detail }
            if detail.contains("debug_traceTransaction is not offered")
                && detail.contains("trace_transaction:")),
        "{trace:?}"
    );

    // Both methods missing: no execution on this chain can be traced, and
    // no request goes out any more.
    support
        .trace_transaction_missing
        .store(true, Ordering::Relaxed);
    let trace = reader.fetch_trace(B256::ZERO).await;
    assert_eq!(
        trace,
        TraceEvidence::Unsupported {
            detail: "debug_traceTransaction is not offered by this rpc; trace_transaction is \
                     not offered by this rpc"
                .into(),
        }
    );

    // `debug_trace` mode never asks for flat traces.
    let reader = EvmRelayReader::new(
        RootProvider::new_http("http://127.0.0.1:1".parse().unwrap()),
        resolved_chain(TraceMode::DebugTrace),
        Arc::new(registry()),
    );
    reader
        .rpc_support
        .debug_trace_missing
        .store(true, Ordering::Relaxed);
    assert_eq!(
        reader.fetch_trace(B256::ZERO).await,
        TraceEvidence::Unsupported {
            detail: "debug_traceTransaction is not offered by this rpc".into(),
        }
    );
}

#[test]
fn per_entry_reads_keep_the_successful_ones_aligned() {
    let set = tracked();
    let (plan, _) = batch_plan(&set);
    let entries: Vec<&BatchEntry> = plan.iter().collect();
    let reads = vec![
        Ok(RawUnits::parse("1000000000000000000").unwrap()),
        Err(anyhow::anyhow!("missing trie node")),
        Ok(RawUnits::parse("7").unwrap()),
    ];
    let round = split_reads(&entries, reads);
    assert_eq!(round.entries.len(), 2);
    assert_eq!(round.units.len(), 2);
    assert_eq!(round.entries[0].key.asset, native());
    assert_eq!(
        round.units[0],
        RawUnits::parse("1000000000000000000").unwrap()
    );
    assert_eq!(round.entries[1].key.asset, token(UNSUPPORTED));
    assert_eq!(round.units[1], RawUnits::parse("7").unwrap());
    assert_eq!(round.failed.len(), 1);
    assert_eq!(round.failed[0].0.key.asset, token(USDC));
    assert!(round.failed[0].1.to_string().contains("missing trie node"));

    // Only the successful pinned reads become pinned checkpoints; the
    // failed holding is what gets re-read at `latest`, unpinned.
    let at = ChainPoint {
        number: BLOCK,
        pinned: true,
        hash: None,
    };
    let checkpoints = checkpoints_from_raw(&round.entries, &round.units, &set.registry, &at, now());
    assert_eq!(checkpoints.len(), 1, "the unsupported token is skipped");
    assert_eq!(checkpoints[0].key.asset, native());
    assert!(checkpoints[0].at.pinned);
}
