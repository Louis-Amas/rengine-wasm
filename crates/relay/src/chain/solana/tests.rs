//! Fixture-driven tests of the pure Solana mapping functions, plus reader
//! round trips against a scripted JSON-RPC node ([`FakeNode`]). The JSON
//! payloads live in `crates/solana/tests/fixtures/` and are shared with the
//! `solana` crate's decoding tests.

use super::{
    activity::{
        apply_page, page_limit, page_request, resolve_verification, ActivityCursor, SignatureAt,
        Verification, WalkCursor,
    },
    balances::{
        build_checkpoints, classify_token_accounts, tracked_mints, unpin_drifted_holdings,
        AccountBatch, BalanceContext, DiscoveredTokenAccount, SlotSpan, TokenAccountListing,
    },
    evidence::{derive_execution, finality_for, EvidenceContext, TokenAccountRef},
    SolanaRelayReader,
};
use crate::{
    chain::{DiscoveryWindow, ExecutionEvidence, RelayChainReader, TrackedSet},
    config::ResolvedChain,
};
use chrono::{TimeZone, Utc};
use rengine_config::TraceMode;
use rengine_types::{
    relay::{
        Address, AssetId, AssetRegistry, AssetRow, BalanceCheckpoint, CoverageGap, CoverageScope,
        EvidenceGap, ExecutionStatus, Finality, GapKind, HoldingKey, MetadataSource, Movement,
        MovementKind, MovementSource, ObservationSource, TxId, VmKind, WalletKey, SOLANA_CHAIN_ID,
        WRAPPED_SOL_MINT,
    },
    Timestamp,
};
use serde_json::{json, Value};
use solana::{Account, KeyedAccount, SignatureInfo, TokenProgram, Transaction, TOKEN_PROGRAM_ID};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
};

const WALLET: &str = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const T22_MINT: &str = "2eG2VgwD1sD9qNQiKg9AYgaY935r1Gpmk4BL1Bryg1qp";
const WALLET_USDC_ATA: &str = "DvhxsPspzLgWyEzqZcdstEduhuMAsSC5SHwHDCZu8xby";
const WALLET_USDC_AUX: &str = "B6BU63dfYcVtpjnsL9EHtTHzDuF9QgFyBGCKXXcMDT5S";
const WALLET_WSOL_ATA: &str = "BqNDK5DQYvKShAZYMrueCuwdxm2b5zxP4yADJU3xp8xX";
const WALLET_T22_ACCOUNT: &str = "HzTpL88dvFjCBwqYR5yxAMQPWtDFqiMHXxXMcQzcGiTB";
const COUNTERPARTY: &str = "BP4X485GzpzG1sWGeRWGnRZM1ezmQGKL5Zxdtuu1W81w";

const TX_TWO_ACCOUNTS: &str =
    include_str!("../../../../solana/tests/fixtures/tx_transfer_two_token_accounts.json");
const TX_WRAP: &str = include_str!("../../../../solana/tests/fixtures/tx_wrap_sol.json");
const TX_CREATE_ATA: &str = include_str!("../../../../solana/tests/fixtures/tx_create_ata.json");
const TX_FAILED: &str = include_str!("../../../../solana/tests/fixtures/tx_failed.json");
const TX_VERSIONED: &str =
    include_str!("../../../../solana/tests/fixtures/tx_versioned_loaded_addresses.json");
const ACCOUNTS_BATCH: &str =
    include_str!("../../../../solana/tests/fixtures/get_multiple_accounts_batch.json");
const ACCOUNTS_T22: &str =
    include_str!("../../../../solana/tests/fixtures/accounts_token2022_extensions.json");
const SIGNATURES: &str = include_str!("../../../../solana/tests/fixtures/signatures_page.json");
const TOKEN_ACCOUNTS: &str =
    include_str!("../../../../solana/tests/fixtures/token_accounts_by_owner.json");

fn now() -> Timestamp {
    Utc.with_ymd_and_hms(2026, 9, 15, 12, 0, 0).unwrap().into()
}

fn chain(scan_token_accounts: bool) -> ResolvedChain {
    ResolvedChain {
        rpc_balance_poll: false,
        venue: "solana".to_string(),
        chain_id: SOLANA_CHAIN_ID,
        vm: VmKind::Svm,
        rpc_url: Some("https://rpc".to_string()),
        native_symbol: Some("SOL".to_string()),
        native_decimals: Some(9),
        wallets: BTreeSet::from([svm(WALLET)]),
        tokens: BTreeSet::from([token(USDC)]),
        block_time: std::time::Duration::from_secs(1),
        every_x_block: 1,
        trace_mode: TraceMode::Off,
        finality_confirmations: 32,
        commitment: "confirmed".to_string(),
        scan_token_accounts,
    }
}

fn svm(text: &str) -> Address {
    Address::svm(text).unwrap()
}

fn native() -> AssetId {
    AssetId::native(SOLANA_CHAIN_ID)
}

fn token(mint: &str) -> AssetId {
    AssetId::token(SOLANA_CHAIN_ID, svm(mint))
}

fn row(id: AssetId, decimals: u16, symbol: &str, source: MetadataSource) -> AssetRow {
    AssetRow {
        id,
        decimals,
        symbol: symbol.into(),
        name: symbol.into(),
        source,
    }
}

/// SOL (9), USDC (6), WSOL (9). The Token-2022 mint is deliberately absent.
fn registry() -> Arc<AssetRegistry> {
    Arc::new(AssetRegistry::build(
        vec![
            row(native(), 9, "SOL", MetadataSource::Config),
            row(token(USDC), 6, "USDC", MetadataSource::Currencies),
            row(
                token(WRAPPED_SOL_MINT),
                9,
                "WSOL",
                MetadataSource::Currencies,
            ),
        ],
        BTreeMap::from([(SOLANA_CHAIN_ID, VmKind::Svm)]),
    ))
}

fn tracked(registry: &Arc<AssetRegistry>) -> TrackedSet {
    TrackedSet {
        chain_id: SOLANA_CHAIN_ID,
        vm: VmKind::Svm,
        wallets: BTreeSet::from([svm(WALLET)]),
        assets: BTreeSet::from([native(), token(USDC), token(WRAPPED_SOL_MINT)]),
        registry: registry.clone(),
    }
}

fn tx(json: &str) -> Transaction {
    serde_json::from_str(json).unwrap()
}

fn tx_id(tx: &Transaction) -> TxId {
    TxId::svm(tx.signature().unwrap()).unwrap()
}

struct Derived {
    evidence: ExecutionEvidence,
    learned: BTreeMap<String, TokenAccountRef>,
}

fn derive_with(
    transaction: &Transaction,
    registry: &Arc<AssetRegistry>,
    known: &BTreeMap<String, TokenAccountRef>,
    head_slot: u64,
) -> Derived {
    let tracked = tracked(registry);
    let derived = derive_execution(
        &tx_id(transaction),
        transaction,
        &EvidenceContext {
            chain_id: SOLANA_CHAIN_ID,
            tracked: &tracked,
            registry,
            known_token_accounts: known,
            head_slot,
            finality_confirmations: 32,
            now: now(),
        },
    );
    Derived {
        evidence: derived.evidence,
        learned: derived.learned,
    }
}

fn derive(json: &str) -> Derived {
    let transaction = tx(json);
    derive_with(
        &transaction,
        &registry(),
        &BTreeMap::new(),
        transaction.slot + 100,
    )
}

fn movement<'a>(movements: &'a [Movement], source: &MovementSource) -> &'a Movement {
    movements
        .iter()
        .find(|m| &m.id.source == source)
        .unwrap_or_else(|| panic!("no movement with source {source}: {movements:#?}"))
}

fn lamports(i: u32) -> MovementSource {
    MovementSource::SvmLamports { account_index: i }
}

fn token_at(i: u32) -> MovementSource {
    MovementSource::SvmToken { account_index: i }
}

// ---------------------------------------------------------------------------
// fetch_execution mapping
// ---------------------------------------------------------------------------

#[test]
fn transfer_between_two_accounts_of_the_same_owner() {
    let Derived { evidence, learned } = derive(TX_TWO_ACCOUNTS);
    let exec = &evidence.execution;
    assert_eq!(exec.id.chain_id, SOLANA_CHAIN_ID);
    assert_eq!(exec.block, 290_100_000);
    assert_eq!(exec.status, ExecutionStatus::Success);
    assert!(exec.fee_included_in_movements);
    assert_eq!(exec.finality, Finality::Final);
    assert_eq!(
        exec.timestamp,
        Some(Utc.timestamp_opt(1_726_400_000, 0).unwrap().into())
    );
    let fee = exec.fee.as_ref().unwrap();
    assert_eq!(fee.payer, svm(WALLET));
    assert_eq!(fee.asset, native());
    assert_eq!(fee.amount.to_string(), "0.000005200");
    assert!(exec.gaps.is_empty(), "{:?}", exec.gaps);
    assert!(evidence.gaps.is_empty());

    assert_eq!(evidence.movements.len(), 3);
    let sol = movement(&evidence.movements, &lamports(0));
    assert_eq!(sol.delta.to_string(), "-0.000005200");
    assert_eq!(sol.kind, MovementKind::Transfer);
    assert_eq!(sol.asset, native());
    assert_eq!(sol.wallet, svm(WALLET));
    assert_eq!(sol.block, 290_100_000);

    let aux = movement(&evidence.movements, &token_at(1));
    assert_eq!(aux.delta.to_string(), "-2.500000");
    assert_eq!(aux.kind, MovementKind::Transfer);
    assert_eq!(aux.asset, token(USDC));
    assert_eq!(aux.counterparty, Some(svm(WALLET)), "self transfer");

    let ata = movement(&evidence.movements, &token_at(2));
    assert_eq!(ata.delta.to_string(), "2.500000");
    assert_eq!(ata.kind, MovementKind::Transfer);

    // Sum over the owner's accounts for the mint is unchanged: exact zero at
    // the asset's scale.
    let total = aux.delta.checked_add(&ata.delta).unwrap();
    assert!(total.is_zero());
    assert_eq!(total.decimals(), 6);

    assert_eq!(learned.len(), 2);
    let learned_aux = &learned[WALLET_USDC_AUX];
    assert_eq!(learned_aux.owner, svm(WALLET));
    assert_eq!(learned_aux.mint, svm(USDC));
    assert_eq!(learned_aux.program, Some(TokenProgram::Token));
    assert!(learned_aux.live);
}

#[test]
fn finality_follows_confirmations() {
    let transaction = tx(TX_TWO_ACCOUNTS);
    let registry = registry();
    let pending = derive_with(
        &transaction,
        &registry,
        &BTreeMap::new(),
        transaction.slot + 10,
    );
    assert_eq!(
        pending.evidence.execution.finality,
        Finality::Pending { confirmations: 10 }
    );
    let exact = derive_with(
        &transaction,
        &registry,
        &BTreeMap::new(),
        transaction.slot + 32,
    );
    assert_eq!(exact.evidence.execution.finality, Finality::Final);
    let behind = derive_with(
        &transaction,
        &registry,
        &BTreeMap::new(),
        transaction.slot - 5,
    );
    assert_eq!(
        behind.evidence.execution.finality,
        Finality::Pending { confirmations: 0 },
        "head behind the tx slot never underflows"
    );
    assert_eq!(finality_for(100, 100, 0), Finality::Final);
}

#[test]
fn wrap_sol_is_one_sol_and_one_wsol_movement() {
    let Derived { evidence, .. } = derive(TX_WRAP);
    assert_eq!(evidence.execution.status, ExecutionStatus::Success);
    assert_eq!(
        evidence.execution.fee.as_ref().unwrap().amount.to_string(),
        "0.000005000"
    );
    assert_eq!(evidence.movements.len(), 2, "{:#?}", evidence.movements);

    let sol = movement(&evidence.movements, &lamports(0));
    assert_eq!(sol.delta.to_string(), "-0.250005000", "x + fee");
    assert_eq!(sol.kind, MovementKind::Wrap);
    assert_eq!(sol.asset, native());
    assert_eq!(sol.counterparty, Some(svm(WALLET_WSOL_ATA)));

    let wsol = movement(&evidence.movements, &token_at(1));
    assert_eq!(wsol.delta.to_string(), "0.250000000");
    assert_eq!(wsol.kind, MovementKind::Wrap);
    assert_eq!(wsol.asset, token(WRAPPED_SOL_MINT));

    // The WSOL account's own lamports (+0.25 SOL backing) never become a
    // SOL movement.
    assert!(!evidence
        .movements
        .iter()
        .any(|m| m.id.source == lamports(1)));
    assert!(evidence.execution.gaps.is_empty());
}

#[test]
fn ata_creation_is_a_rent_reserve() {
    let Derived { evidence, learned } = derive(TX_CREATE_ATA);
    assert_eq!(evidence.movements.len(), 1, "{:#?}", evidence.movements);
    let sol = &evidence.movements[0];
    assert_eq!(sol.id.source, lamports(0));
    assert_eq!(sol.delta.to_string(), "-0.002044280", "rent + fee");
    assert_eq!(sol.kind, MovementKind::RentReserve);
    assert_eq!(sol.counterparty, Some(svm(WALLET_USDC_ATA)));
    // A token account created empty is not a token movement.
    assert!(evidence
        .movements
        .iter()
        .all(|m| !matches!(m.id.source, MovementSource::SvmToken { .. })));
    assert_eq!(learned.len(), 1);
    assert_eq!(learned[WALLET_USDC_ATA].mint, svm(USDC));
    assert!(learned[WALLET_USDC_ATA].live);
    assert!(evidence.execution.gaps.is_empty());
}

#[test]
fn failed_transaction_keeps_only_the_fee_movement() {
    let Derived { evidence, .. } = derive(TX_FAILED);
    let exec = &evidence.execution;
    assert_eq!(exec.status, ExecutionStatus::Failed);
    let fee = exec.fee.as_ref().unwrap();
    assert_eq!(fee.amount.to_string(), "0.000005000");
    assert_eq!(fee.payer, svm(WALLET));
    assert!(exec.fee_included_in_movements);
    assert_eq!(evidence.movements.len(), 1, "{:#?}", evidence.movements);
    let sol = &evidence.movements[0];
    assert_eq!(sol.id.source, lamports(0));
    assert_eq!(sol.delta.to_string(), "-0.000005000");
    assert_eq!(sol.kind, MovementKind::Transfer, "net diff; never `Fee`");
    assert!(sol.counterparty.is_none());
    assert!(exec.gaps.is_empty());
}

#[test]
fn versioned_transaction_resolves_loaded_addresses() {
    let Derived { evidence, learned } = derive(TX_VERSIONED);
    assert_eq!(evidence.movements.len(), 1, "{:#?}", evidence.movements);
    let usdc = &evidence.movements[0];
    assert_eq!(usdc.id.source, token_at(4), "index past the static keys");
    assert_eq!(usdc.delta.to_string(), "7.000000");
    assert_eq!(usdc.kind, MovementKind::Transfer);
    assert_eq!(usdc.counterparty, Some(svm(COUNTERPARTY)));
    assert_eq!(usdc.wallet, svm(WALLET));
    // The wallet's system account is not part of this transaction.
    assert!(!evidence
        .movements
        .iter()
        .any(|m| matches!(m.id.source, MovementSource::SvmLamports { .. })));
    // The fee belongs to the counterparty.
    assert_eq!(
        evidence.execution.fee.as_ref().unwrap().payer,
        svm(COUNTERPARTY)
    );
    assert!(evidence.execution.gaps.is_empty());
    assert_eq!(learned[WALLET_USDC_ATA].owner, svm(WALLET));
}

#[test]
fn missing_loaded_addresses_is_a_gap_not_a_guess() {
    let mut transaction = tx(TX_VERSIONED);
    transaction.meta.as_mut().unwrap().loaded_addresses = None;
    let Derived { evidence, .. } = derive_with(&transaction, &registry(), &BTreeMap::new(), 1);
    assert!(evidence.movements.is_empty());
    assert!(evidence
        .execution
        .gaps
        .contains(&EvidenceGap::LoadedAddressesMissing));
}

#[test]
fn unknown_mint_is_reported_and_skipped() {
    let mut transaction = tx(TX_VERSIONED);
    let meta = transaction.meta.as_mut().unwrap();
    for balance in meta
        .pre_token_balances
        .iter_mut()
        .chain(meta.post_token_balances.iter_mut())
        .flatten()
    {
        balance.mint = T22_MINT.to_string();
    }
    let Derived { evidence, .. } = derive_with(&transaction, &registry(), &BTreeMap::new(), 1);
    assert!(evidence.movements.is_empty(), "never a guessed amount");
    let asset = token(T22_MINT);
    assert!(evidence
        .execution
        .gaps
        .contains(&EvidenceGap::UnsupportedAsset {
            asset: asset.clone()
        }));
    assert_eq!(evidence.gaps.len(), 1);
    assert_eq!(evidence.gaps[0].scope, CoverageScope::Asset(asset));
    assert_eq!(evidence.gaps[0].kind, GapKind::UnsupportedAsset);
}

#[test]
fn decimals_mismatch_between_node_and_registry_is_a_conflict() {
    let mut transaction = tx(TX_VERSIONED);
    let meta = transaction.meta.as_mut().unwrap();
    for balance in meta
        .pre_token_balances
        .iter_mut()
        .chain(meta.post_token_balances.iter_mut())
        .flatten()
    {
        balance.ui_token_amount.decimals = 9;
    }
    let Derived { evidence, .. } = derive_with(&transaction, &registry(), &BTreeMap::new(), 1);
    assert!(evidence.movements.is_empty());
    assert_eq!(evidence.gaps.len(), 1);
    assert_eq!(evidence.gaps[0].kind, GapKind::MetadataConflict);
    assert_eq!(evidence.gaps[0].scope, CoverageScope::Asset(token(USDC)));
    assert!(evidence
        .execution
        .gaps
        .iter()
        .any(|g| matches!(g, EvidenceGap::Other { detail } if detail.contains("9 decimals"))));
}

#[test]
fn native_without_metadata_produces_no_fee_and_no_sol_movement() {
    let registry = Arc::new(AssetRegistry::build(
        vec![row(token(USDC), 6, "USDC", MetadataSource::Currencies)],
        BTreeMap::from([(SOLANA_CHAIN_ID, VmKind::Svm)]),
    ));
    let transaction = tx(TX_TWO_ACCOUNTS);
    let Derived { evidence, .. } = derive_with(&transaction, &registry, &BTreeMap::new(), 1);
    assert!(evidence.execution.fee.is_none());
    assert!(evidence
        .execution
        .gaps
        .contains(&EvidenceGap::UnsupportedAsset { asset: native() }));
    let sources: Vec<&MovementSource> = evidence.movements.iter().map(|m| &m.id.source).collect();
    assert_eq!(sources, [&token_at(1), &token_at(2)]);
    assert_eq!(evidence.gaps.len(), 1, "one coverage gap per asset");
}

#[test]
fn token_balance_owner_comes_from_the_cache_when_the_node_omits_it() {
    let mut transaction = tx(TX_VERSIONED);
    let meta = transaction.meta.as_mut().unwrap();
    for balance in meta
        .pre_token_balances
        .iter_mut()
        .chain(meta.post_token_balances.iter_mut())
        .flatten()
    {
        balance.owner = None;
    }
    let registry = registry();
    let without_cache = derive_with(&transaction, &registry, &BTreeMap::new(), 1);
    assert!(without_cache.evidence.movements.is_empty());
    assert!(without_cache
        .evidence
        .execution
        .gaps
        .iter()
        .any(|g| matches!(g, EvidenceGap::Other { detail } if detail.contains("no owner"))));

    let known = BTreeMap::from([(
        WALLET_USDC_ATA.to_string(),
        TokenAccountRef {
            owner: svm(WALLET),
            mint: svm(USDC),
            program: Some(TokenProgram::Token),
            live: true,
            extension_issues: vec!["transferHookAccount: transfer hook".to_string()],
        },
    )]);
    let with_cache = derive_with(&transaction, &registry, &known, 1);
    assert_eq!(with_cache.evidence.movements.len(), 1);
    assert_eq!(
        with_cache.evidence.movements[0].delta.to_string(),
        "7.000000"
    );
    assert!(with_cache
        .evidence
        .execution
        .gaps
        .iter()
        .any(|g| matches!(g, EvidenceGap::UnsupportedProtocol { detail } if detail.contains("transferHookAccount"))));
}

#[test]
fn missing_meta_is_unknown_status_with_gap() {
    let mut transaction = tx(TX_FAILED);
    transaction.meta = None;
    let Derived { evidence, .. } = derive_with(&transaction, &registry(), &BTreeMap::new(), 1);
    assert_eq!(evidence.execution.status, ExecutionStatus::Unknown);
    assert!(evidence.execution.fee.is_none());
    assert!(evidence.movements.is_empty());
    assert!(evidence
        .execution
        .gaps
        .iter()
        .any(|g| matches!(g, EvidenceGap::Other { detail } if detail.contains("meta missing"))));
}

// ---------------------------------------------------------------------------
// observe_balances mapping
// ---------------------------------------------------------------------------

fn batch_from(json: &str, slot_override: Option<u64>, pubkeys: &[&str]) -> AccountBatch {
    let body: Value = serde_json::from_str(json).unwrap();
    let accounts: Vec<Option<Account>> = serde_json::from_value(body["value"].clone()).unwrap();
    assert_eq!(accounts.len(), pubkeys.len());
    AccountBatch {
        slot: slot_override.unwrap_or_else(|| body["context"]["slot"].as_u64().unwrap()),
        accounts: pubkeys
            .iter()
            .map(|k| (*k).to_string())
            .zip(accounts)
            .collect(),
    }
}

const BATCH_KEYS: [&str; 5] = [
    WALLET,
    WALLET_USDC_ATA,
    WALLET_USDC_AUX,
    WALLET_WSOL_ATA,
    "6dKHE4b3gzAnX8HeMYtoSTaFDgsv3aTTjANyvNmjqjMD",
];

fn discovered(pubkey: &str, mint: &str) -> DiscoveredTokenAccount {
    DiscoveredTokenAccount {
        pubkey: pubkey.to_string(),
        owner: svm(WALLET),
        mint: svm(mint),
        program: TokenProgram::Token,
        extension_issues: Vec::new(),
    }
}

fn balance_ctx<'a>(
    tracked: &'a TrackedSet,
    registry: &'a AssetRegistry,
    requested_at: Option<u64>,
) -> BalanceContext<'a> {
    BalanceContext {
        chain_id: SOLANA_CHAIN_ID,
        tracked,
        registry,
        requested_at,
        now: now(),
    }
}

#[test]
fn checkpoints_use_the_returned_slot_and_sum_token_accounts() {
    let registry = registry();
    let tracked = tracked(&registry);
    assert_eq!(
        tracked_mints(&tracked, SOLANA_CHAIN_ID),
        BTreeSet::from([svm(USDC), svm(WRAPPED_SOL_MINT)])
    );
    let discovered = vec![
        discovered(WALLET_USDC_ATA, USDC),
        discovered(WALLET_USDC_AUX, USDC),
        discovered(WALLET_WSOL_ATA, WRAPPED_SOL_MINT),
        // Closed between discovery and the snapshot (null in the batch).
        discovered(BATCH_KEYS[4], USDC),
    ];
    let batches = vec![batch_from(ACCOUNTS_BATCH, None, &BATCH_KEYS)];
    let result = build_checkpoints(
        &balance_ctx(&tracked, &registry, None),
        &discovered,
        &batches,
    );
    assert!(result.gaps.is_empty(), "{:#?}", result.gaps);
    assert_eq!(result.checkpoints.len(), 3);
    for checkpoint in &result.checkpoints {
        assert_eq!(checkpoint.at.number, 290_200_000, "returned context slot");
        assert!(checkpoint.at.pinned);
        assert_eq!(checkpoint.observed_at, now());
    }
    let by_asset: BTreeMap<AssetId, _> = result
        .checkpoints
        .iter()
        .map(|c| (c.key.asset.clone(), c))
        .collect();

    let sol = by_asset[&native()];
    assert_eq!(
        sol.balance.to_string(),
        "4.999994800",
        "system account only"
    );
    assert_eq!(sol.source, ObservationSource::SolanaAccount);

    let usdc = by_asset[&token(USDC)];
    assert_eq!(
        usdc.balance.to_string(),
        "5.000000",
        "1.5 + 3.5 over two accounts"
    );
    assert_eq!(
        usdc.source,
        ObservationSource::SolanaTokenAccounts { accounts: 2 }
    );

    let wsol = by_asset[&token(WRAPPED_SOL_MINT)];
    assert_eq!(wsol.balance.to_string(), "0.350000000");
    assert_eq!(
        wsol.source,
        ObservationSource::SolanaTokenAccounts { accounts: 1 }
    );
}

#[test]
fn slot_mismatch_between_batches_or_with_the_request_is_unpinned() {
    let registry = registry();
    let tracked = tracked(&registry);
    let discovered = vec![discovered(WALLET_USDC_ATA, USDC)];

    // Requested slot differs from what the node answered.
    let batches = vec![batch_from(ACCOUNTS_BATCH, None, &BATCH_KEYS)];
    let result = build_checkpoints(
        &balance_ctx(&tracked, &registry, Some(290_199_000)),
        &discovered,
        &batches,
    );
    assert!(result.checkpoints.iter().all(|c| !c.at.pinned));
    assert!(result
        .checkpoints
        .iter()
        .all(|c| c.at.number == 290_200_000));

    // Requested slot equals the answered one.
    let result = build_checkpoints(
        &balance_ctx(&tracked, &registry, Some(290_200_000)),
        &discovered,
        &batches,
    );
    assert!(result.checkpoints.iter().all(|c| c.at.pinned));

    // Two batches at different slots.
    let batches = vec![
        batch_from(ACCOUNTS_BATCH, Some(290_200_000), &BATCH_KEYS),
        batch_from(
            ACCOUNTS_T22,
            Some(290_200_001),
            &[WALLET, WALLET_T22_ACCOUNT, WALLET_WSOL_ATA, BATCH_KEYS[4]],
        ),
    ];
    let result = build_checkpoints(
        &balance_ctx(&tracked, &registry, None),
        &discovered,
        &batches,
    );
    assert!(result.checkpoints.iter().all(|c| !c.at.pinned));
    assert_eq!(result.gaps.len(), 1);
    assert_eq!(result.gaps[0].kind, GapKind::Unpinned);
    assert_eq!(result.gaps[0].scope, CoverageScope::Source("solana".into()));
}

#[test]
fn no_token_accounts_is_an_exact_zero_holding() {
    let registry = registry();
    let tracked = tracked(&registry);
    let batches = vec![batch_from(ACCOUNTS_BATCH, None, &BATCH_KEYS)];
    let result = build_checkpoints(&balance_ctx(&tracked, &registry, None), &[], &batches);
    let usdc = result
        .checkpoints
        .iter()
        .find(|c| c.key.asset == token(USDC))
        .unwrap();
    assert_eq!(usdc.balance.to_string(), "0.000000");
    assert_eq!(
        usdc.source,
        ObservationSource::SolanaTokenAccounts { accounts: 0 }
    );
}

#[test]
fn token2022_extensions_are_reported_alongside_the_exact_balance() {
    let registry = Arc::new(AssetRegistry::build(
        vec![
            row(native(), 9, "SOL", MetadataSource::Config),
            row(token(T22_MINT), 6, "T22", MetadataSource::Currencies),
            row(
                token(WRAPPED_SOL_MINT),
                9,
                "WSOL",
                MetadataSource::Currencies,
            ),
        ],
        BTreeMap::from([(SOLANA_CHAIN_ID, VmKind::Svm)]),
    ));
    let tracked = TrackedSet {
        chain_id: SOLANA_CHAIN_ID,
        vm: VmKind::Svm,
        wallets: BTreeSet::from([svm(WALLET)]),
        assets: BTreeSet::from([native(), token(T22_MINT), token(WRAPPED_SOL_MINT)]),
        registry: registry.clone(),
    };
    let keys = [WALLET, WALLET_T22_ACCOUNT, WALLET_WSOL_ATA, BATCH_KEYS[4]];
    let batch = batch_from(ACCOUNTS_T22, None, &keys);
    let t22_account = batch.accounts[1].1.as_ref().unwrap();
    let issues = t22_account
        .token_account()
        .unwrap()
        .unwrap()
        .info
        .extension_report()
        .issues();
    assert_eq!(issues.len(), 3);
    let discovered = vec![
        DiscoveredTokenAccount {
            pubkey: WALLET_T22_ACCOUNT.to_string(),
            owner: svm(WALLET),
            mint: svm(T22_MINT),
            program: TokenProgram::Token2022,
            extension_issues: issues,
        },
        discovered(WALLET_WSOL_ATA, WRAPPED_SOL_MINT),
    ];
    let result = build_checkpoints(
        &balance_ctx(&tracked, &registry, None),
        &discovered,
        &[batch],
    );
    let t22 = result
        .checkpoints
        .iter()
        .find(|c| c.key.asset == token(T22_MINT))
        .unwrap();
    assert_eq!(
        t22.balance.to_string(),
        "123456.789012",
        "raw amount, exact"
    );
    assert_eq!(result.gaps.len(), 1);
    let gap = &result.gaps[0];
    assert_eq!(gap.kind, GapKind::Other);
    assert_eq!(gap.scope, CoverageScope::Holding(t22.key.clone()));
    assert!(gap.detail.contains("transferFeeAmount"));
    assert!(gap.detail.contains("unsupported transferHookAccount"));
    assert!(gap
        .detail
        .contains("unsupported confidentialTransferAccount"));

    // Wrapped SOL: token amount only; its 0.352 SOL of lamports stay out of
    // the SOL holding, which is the system account's 4.9999948 SOL.
    let sol = result
        .checkpoints
        .iter()
        .find(|c| c.key.asset == native())
        .unwrap();
    assert_eq!(sol.balance.to_string(), "4.999994800");
    let wsol = result
        .checkpoints
        .iter()
        .find(|c| c.key.asset == token(WRAPPED_SOL_MINT))
        .unwrap();
    assert_eq!(wsol.balance.to_string(), "0.350000000");
}

#[test]
fn unsupported_mint_or_decimal_conflict_yields_gap_not_zero() {
    let registry = registry();
    let tracked = TrackedSet {
        assets: BTreeSet::from([native(), token(T22_MINT)]),
        ..tracked(&registry)
    };
    let keys = [WALLET, WALLET_T22_ACCOUNT, WALLET_WSOL_ATA, BATCH_KEYS[4]];
    let batches = vec![batch_from(ACCOUNTS_T22, None, &keys)];
    let discovered = vec![DiscoveredTokenAccount {
        pubkey: WALLET_T22_ACCOUNT.to_string(),
        owner: svm(WALLET),
        mint: svm(T22_MINT),
        program: TokenProgram::Token2022,
        extension_issues: Vec::new(),
    }];
    let result = build_checkpoints(
        &balance_ctx(&tracked, &registry, None),
        &discovered,
        &batches,
    );
    assert_eq!(result.checkpoints.len(), 1, "only SOL");
    assert_eq!(result.checkpoints[0].key.asset, native());
    assert_eq!(result.gaps.len(), 1);
    assert_eq!(result.gaps[0].kind, GapKind::UnsupportedAsset);

    // Registry says 9 decimals, node says 6: conflict, no checkpoint.
    let conflicting = Arc::new(AssetRegistry::build(
        vec![
            row(native(), 9, "SOL", MetadataSource::Config),
            row(token(T22_MINT), 9, "T22", MetadataSource::Currencies),
        ],
        BTreeMap::from([(SOLANA_CHAIN_ID, VmKind::Svm)]),
    ));
    let result = build_checkpoints(
        &balance_ctx(&tracked, &conflicting, None),
        &discovered,
        &batches,
    );
    assert_eq!(result.checkpoints.len(), 1);
    assert_eq!(result.gaps.len(), 1);
    assert_eq!(result.gaps[0].kind, GapKind::MetadataConflict);
    assert_eq!(result.gaps[0].scope, CoverageScope::Asset(token(T22_MINT)));
}

#[test]
fn empty_snapshot_yields_nothing() {
    let registry = registry();
    let tracked = tracked(&registry);
    let result = build_checkpoints(&balance_ctx(&tracked, &registry, None), &[], &[]);
    assert!(result.checkpoints.is_empty());
    assert!(result.gaps.is_empty());
}

// ---------------------------------------------------------------------------
// discover_activity walks
// ---------------------------------------------------------------------------

fn signatures() -> Vec<SignatureInfo> {
    serde_json::from_str(SIGNATURES).unwrap()
}

fn scope() -> CoverageScope {
    CoverageScope::Wallet(WalletKey {
        chain_id: SOLANA_CHAIN_ID,
        wallet: svm(WALLET),
    })
}

fn window(from: Option<u64>, to: Option<u64>, limit: usize) -> DiscoveryWindow {
    DiscoveryWindow { from, to, limit }
}

#[test]
fn full_page_continues_with_before_and_keeps_top() {
    let page = signatures();
    let outcome = apply_page(
        &WalkCursor::default(),
        &page,
        &window(None, None, 5),
        5,
        &scope(),
        now(),
    );
    assert_eq!(outcome.txs.len(), 5);
    assert_eq!(outcome.txs[0].as_str(), page[0].signature);
    assert!(outcome.more);
    assert!(outcome.verify.is_none());
    assert!(outcome.gaps.is_empty());
    assert_eq!(
        outcome.walk.before,
        Some(SignatureAt::from(&page[4])),
        "oldest of the page"
    );
    assert_eq!(outcome.walk.top, Some(SignatureAt::from(&page[0])));
    assert!(outcome.walk.until.is_none());

    // Next page (short): the walk ends and `top` becomes `until`.
    let next = apply_page(
        &outcome.walk,
        &page[3..],
        &window(None, None, 5),
        5,
        &scope(),
        now(),
    );
    assert!(!next.more);
    assert!(next.verify.is_none(), "no until bound on the first walk");
    assert_eq!(next.walk.until, Some(SignatureAt::from(&page[0])));
    assert!(next.walk.before.is_none());
    assert!(next.walk.top.is_none());
}

#[test]
fn short_page_with_until_requires_verification() {
    let page = signatures();
    let until = SignatureAt::from(&page[4]);
    let walk = WalkCursor {
        until: Some(until.clone()),
        ..WalkCursor::default()
    };
    let outcome = apply_page(
        &walk,
        &page[..3],
        &window(None, None, 100),
        100,
        &scope(),
        now(),
    );
    assert_eq!(outcome.txs.len(), 3);
    assert!(!outcome.more);
    assert_eq!(
        outcome.verify,
        Some(Verification::AfterOldest {
            oldest: SignatureAt::from(&page[2]),
            until: until.clone(),
        })
    );
    assert_eq!(outcome.walk.until, Some(SignatureAt::from(&page[0])));

    // Probe answers with `until`: connected history, no gap.
    let verification = outcome.verify.unwrap();
    assert!(resolve_verification(&verification, &page[4..5], &scope(), now()).is_none());
    // Probe answers with something else / nothing: truncated history.
    let gap = resolve_verification(&verification, &page[3..4], &scope(), now()).unwrap();
    assert_eq!(
        gap.kind,
        GapKind::MissingHistory {
            from: page[4].slot,
            to: page[2].slot
        }
    );
    let gap = resolve_verification(&verification, &[], &scope(), now()).unwrap();
    assert!(matches!(gap.kind, GapKind::MissingHistory { .. }));
    assert!(gap.detail.contains("ends at"));

    // Empty page with until: only "no history at all" is a gap.
    let empty = apply_page(&walk, &[], &window(None, None, 100), 100, &scope(), now());
    assert!(empty.txs.is_empty());
    assert_eq!(
        empty.verify,
        Some(Verification::Newest {
            until: until.clone()
        })
    );
    assert_eq!(empty.walk.until, Some(until), "unchanged");
    let verification = empty.verify.unwrap();
    assert!(resolve_verification(&verification, &page[..1], &scope(), now()).is_none());
    assert!(resolve_verification(&verification, &[], &scope(), now()).is_some());
}

#[test]
fn empty_continuation_page_probes_after_the_previous_oldest() {
    let page = signatures();
    let until = SignatureAt::from(&page[4]);
    let before = SignatureAt::from(&page[2]);
    let walk = WalkCursor {
        until: Some(until.clone()),
        before: Some(before.clone()),
        top: Some(SignatureAt::from(&page[0])),
        closed_final: false,
        floor_slot: None,
    };
    let outcome = apply_page(&walk, &[], &window(None, None, 100), 100, &scope(), now());
    assert_eq!(outcome.page_len, 0);
    assert!(!outcome.more);
    assert_eq!(
        outcome.verify,
        Some(Verification::AfterOldest {
            oldest: before,
            until: until.clone()
        }),
        "an empty page while paging backwards is checked against `before`, not the newest"
    );
    assert_eq!(outcome.walk.until, Some(SignatureAt::from(&page[0])));
    assert!(outcome.walk.before.is_none());

    // `until` is the very next signature: connected, complete.
    let verification = outcome.verify.unwrap();
    assert!(resolve_verification(&verification, &page[4..5], &scope(), now()).is_none());
    // Nothing older although `until` should be there: truncated.
    let gap = resolve_verification(&verification, &[], &scope(), now()).unwrap();
    assert_eq!(
        gap.kind,
        GapKind::MissingHistory {
            from: until.slot,
            to: page[2].slot
        }
    );
}

#[test]
fn closed_accounts_get_one_final_walk() {
    let fresh = WalkCursor::default();
    assert!(fresh.needs_walk(false), "never walked: walk it");
    let done = WalkCursor {
        closed_final: true,
        ..WalkCursor::default()
    };
    assert!(!done.needs_walk(false), "closed and finalized: skip");
    assert!(done.needs_walk(true), "live again: walk");
    // The flag survives the cursor round trip and is omitted when false.
    let mut cursor = ActivityCursor::default();
    cursor
        .token_accounts
        .insert(WALLET_USDC_AUX.to_string(), done);
    cursor
        .token_accounts
        .insert(WALLET_USDC_ATA.to_string(), fresh);
    let text = cursor.encode();
    assert!(text.contains("\"closed_final\":true"));
    assert_eq!(text.matches("closed_final").count(), 1);
    assert_eq!(ActivityCursor::parse(Some(&text)), cursor);
}

#[test]
fn window_bounds_stop_and_skip() {
    let page = signatures();
    // Entries newer than `to` are skipped and do not become the bound;
    // entries older than `from` end the walk.
    let outcome = apply_page(
        &WalkCursor::default(),
        &page,
        &window(Some(290_299_990), Some(290_300_004), 5),
        5,
        &scope(),
        now(),
    );
    let sigs: Vec<&str> = outcome.txs.iter().map(TxId::as_str).collect();
    assert_eq!(
        sigs,
        [
            page[1].signature.as_str(),
            page[2].signature.as_str(),
            page[3].signature.as_str()
        ]
    );
    assert!(!outcome.more, "stopped by window.from");
    assert_eq!(outcome.walk.until, Some(SignatureAt::from(&page[1])));
    assert!(outcome.walk.before.is_none());
}

#[test]
fn cursor_round_trips_and_accepts_a_bare_signature() {
    let page = signatures();
    let mut cursor = ActivityCursor::default();
    cursor.owner.until = Some(SignatureAt::from(&page[0]));
    cursor.token_accounts.insert(
        WALLET_USDC_ATA.to_string(),
        WalkCursor {
            before: Some(SignatureAt::from(&page[3])),
            top: Some(SignatureAt::from(&page[1])),
            until: None,
            closed_final: false,
            floor_slot: Some(290_299_000),
        },
    );
    let text = cursor.encode();
    assert!(text.starts_with('{'));
    assert_eq!(ActivityCursor::parse(Some(&text)), cursor);
    assert_eq!(ActivityCursor::parse(None), ActivityCursor::default());
    assert_eq!(ActivityCursor::parse(Some("  ")), ActivityCursor::default());
    assert_eq!(
        ActivityCursor::parse(Some("garbage")),
        ActivityCursor::default()
    );

    let bare = ActivityCursor::parse(Some(&page[2].signature));
    assert_eq!(
        bare.owner.until.as_ref().map(|s| s.signature.as_str()),
        Some(page[2].signature.as_str())
    );
    assert!(bare.owner.before.is_none());
    assert!(WalkCursor::default().is_fresh());
    assert!(!bare.owner.is_fresh());
}

#[test]
fn page_limit_defaults_and_clamps() {
    assert_eq!(page_limit(&window(None, None, 0)), 100);
    assert_eq!(page_limit(&window(None, None, 25)), 25);
    assert_eq!(page_limit(&window(None, None, 5000)), 1000);
}

#[test]
fn page_entirely_below_the_lower_bound_still_leaves_a_bound() {
    let page = signatures();
    let from = page[0].slot + 1;
    let outcome = apply_page(
        &WalkCursor::default(),
        &page,
        &window(Some(from), None, 5),
        5,
        &scope(),
        now(),
    );
    assert!(outcome.txs.is_empty());
    assert!(!outcome.more);
    assert!(outcome.verify.is_none());
    assert_eq!(
        outcome.walk.until,
        Some(SignatureAt::from(&page[0])),
        "the newest out-of-range signature bounds the next walk"
    );
    assert_eq!(outcome.walk.floor_slot, Some(from));
    assert!(outcome.walk.before.is_none() && outcome.walk.top.is_none());
    assert_eq!(
        page_request(&outcome.walk),
        (None, Some(page[0].signature.as_str()))
    );
    let cursor = ActivityCursor {
        owner: outcome.walk.clone(),
        ..ActivityCursor::default()
    };
    let text = cursor.encode();
    assert_ne!(text, r#"{"owner":{}}"#, "never an unbounded cursor");
    assert!(text.contains("\"floor_slot\":"));
    assert_eq!(ActivityCursor::parse(Some(&text)), cursor);

    // Later ticks pass no `from`. Even if the node answered the same old
    // entries again, none is emitted and the bound stays.
    let next = apply_page(
        &outcome.walk,
        &page,
        &window(None, None, 5),
        5,
        &scope(),
        now(),
    );
    assert!(next.txs.is_empty());
    assert!(!next.more);
    assert_eq!(next.walk, outcome.walk);
}

#[test]
fn floor_bounds_continuation_pages_without_an_explicit_from() {
    let page = signatures();
    // First page of a fresh walk with an explicit lower bound: full page,
    // the walk continues and the bound is remembered.
    let first = apply_page(
        &WalkCursor::default(),
        &page[..3],
        &window(Some(290_299_990), None, 3),
        3,
        &scope(),
        now(),
    );
    assert!(first.more);
    assert_eq!(first.txs.len(), 3);
    assert_eq!(first.walk.floor_slot, Some(290_299_990));
    assert_eq!(first.walk.before, Some(SignatureAt::from(&page[2])));

    // Continuation on a later tick, without `from`: slot 290299990 is still
    // in range, slot 290299950 is below the floor and ends the walk.
    let second = apply_page(
        &first.walk,
        &page[3..],
        &window(None, None, 3),
        3,
        &scope(),
        now(),
    );
    let sigs: Vec<&str> = second.txs.iter().map(TxId::as_str).collect();
    assert_eq!(sigs, [page[3].signature.as_str()]);
    assert!(!second.more);
    assert_eq!(second.walk.until, Some(SignatureAt::from(&page[0])));
    assert_eq!(second.walk.floor_slot, Some(290_299_990));
    assert!(second.walk.before.is_none());

    // An explicit `from` on a later walk replaces the floor.
    let third = apply_page(
        &second.walk,
        &[],
        &window(Some(290_299_000), None, 3),
        3,
        &scope(),
        now(),
    );
    assert_eq!(third.walk.floor_slot, Some(290_299_000));
}

// ---------------------------------------------------------------------------
// Token-account discovery and the snapshot race
// ---------------------------------------------------------------------------

fn listing_from_fixture() -> TokenAccountListing {
    let body: Value = serde_json::from_str(TOKEN_ACCOUNTS).unwrap();
    let keyed: Vec<KeyedAccount> = serde_json::from_value(body["value"].clone()).unwrap();
    let (accounts, gaps) = classify_token_accounts(SOLANA_CHAIN_ID, &svm(WALLET), keyed, now());
    assert!(gaps.is_empty(), "{gaps:#?}");
    TokenAccountListing {
        slots: SlotSpan::single(body["context"]["slot"].as_u64().unwrap()),
        accounts,
    }
}

fn pinned_by_asset(checkpoints: &[BalanceCheckpoint]) -> BTreeMap<AssetId, bool> {
    checkpoints
        .iter()
        .map(|c| (c.key.asset.clone(), c.at.pinned))
        .collect()
}

#[test]
fn slot_span_folds_min_and_max() {
    assert_eq!(SlotSpan::of(Vec::<u64>::new()), None);
    assert_eq!(SlotSpan::of([7]), Some(SlotSpan::single(7)));
    assert_eq!(SlotSpan::of([9, 4, 6]), Some(SlotSpan { min: 4, max: 9 }));
    assert!(SlotSpan::single(4).precedes(SlotSpan::single(4)));
    assert!(SlotSpan { min: 1, max: 4 }.precedes(SlotSpan { min: 4, max: 9 }));
    assert!(!SlotSpan { min: 1, max: 5 }.precedes(SlotSpan { min: 4, max: 9 }));
}

#[test]
fn token_account_listing_keeps_only_the_wallets_parsed_accounts() {
    let body: Value = serde_json::from_str(TOKEN_ACCOUNTS).unwrap();
    let mut keyed: Vec<KeyedAccount> = serde_json::from_value(body["value"].clone()).unwrap();
    // A foreign account and a plain system account slipped into the answer.
    let mut foreign = body["value"][0].clone();
    foreign["pubkey"] = json!(COUNTERPARTY);
    foreign["account"]["data"]["parsed"]["info"]["owner"] = json!(COUNTERPARTY);
    keyed.push(serde_json::from_value(foreign).unwrap());
    let batch: Value = serde_json::from_str(ACCOUNTS_BATCH).unwrap();
    keyed.push(KeyedAccount {
        pubkey: WALLET.to_string(),
        account: serde_json::from_value(batch["value"][0].clone()).unwrap(),
    });

    let (discovered, gaps) = classify_token_accounts(SOLANA_CHAIN_ID, &svm(WALLET), keyed, now());
    let keys: Vec<&str> = discovered.iter().map(|d| d.pubkey.as_str()).collect();
    assert_eq!(keys, [WALLET_USDC_ATA, WALLET_USDC_AUX, WALLET_WSOL_ATA]);
    assert!(discovered.iter().all(|d| {
        d.owner == svm(WALLET) && d.program == TokenProgram::Token && d.extension_issues.is_empty()
    }));
    assert_eq!(discovered[0].mint, svm(USDC));
    assert_eq!(discovered[2].mint, svm(WRAPPED_SOL_MINT));
    assert_eq!(gaps.len(), 2, "{gaps:#?}");
    assert!(gaps
        .iter()
        .all(|g| g.scope == scope() && g.kind == GapKind::Other));
    assert!(gaps[0].detail.contains(&format!("owned by {COUNTERPARTY}")));
    assert!(gaps[1].detail.contains("not a parsed token account"));
}

#[test]
fn token_account_drift_around_the_snapshot_unpins_only_that_holding() {
    let registry = registry();
    let tracked = tracked(&registry);
    let ctx = balance_ctx(&tracked, &registry, None);
    let wallet = svm(WALLET);
    let before = listing_from_fixture();
    assert_eq!(before.slots, SlotSpan::single(290_199_990));
    let snapshot = SlotSpan::single(290_200_000);
    let batches = vec![batch_from(ACCOUNTS_BATCH, None, &BATCH_KEYS)];
    let build = || build_checkpoints(&ctx, &before.accounts, &batches);
    let relisted = |accounts: Vec<DiscoveredTokenAccount>| TokenAccountListing {
        slots: SlotSpan::single(290_200_002),
        accounts,
    };

    // Same set listed again after the snapshot: everything stays pinned.
    let mut result = build();
    let same = relisted(before.accounts.clone());
    let gaps = unpin_drifted_holdings(
        &ctx,
        &wallet,
        snapshot,
        &before,
        Ok(&same),
        &mut result.checkpoints,
    );
    assert!(gaps.is_empty(), "{gaps:#?}");
    assert!(result.checkpoints.iter().all(|c| c.at.pinned));

    // A USDC account appeared meanwhile: only USDC is unpinned; its exact
    // (possibly short) sum is still reported.
    let mut result = build();
    let mut accounts = before.accounts.clone();
    accounts.push(discovered(BATCH_KEYS[4], USDC));
    let grown = relisted(accounts);
    let gaps = unpin_drifted_holdings(
        &ctx,
        &wallet,
        snapshot,
        &before,
        Ok(&grown),
        &mut result.checkpoints,
    );
    assert_eq!(gaps.len(), 1, "{gaps:#?}");
    assert_eq!(gaps[0].kind, GapKind::Unpinned);
    assert_eq!(
        gaps[0].scope,
        CoverageScope::Holding(HoldingKey {
            wallet: wallet.clone(),
            asset: token(USDC),
        })
    );
    assert!(
        gaps[0]
            .detail
            .contains(&format!("added [{}], removed []", BATCH_KEYS[4])),
        "{}",
        gaps[0].detail
    );
    assert_eq!(
        pinned_by_asset(&result.checkpoints),
        BTreeMap::from([
            (native(), true),
            (token(USDC), false),
            (token(WRAPPED_SOL_MINT), true)
        ])
    );
    let usdc = result
        .checkpoints
        .iter()
        .find(|c| c.key.asset == token(USDC))
        .unwrap();
    assert_eq!(usdc.balance.to_string(), "5.000000");
    assert_eq!(usdc.at.number, 290_200_000);

    // The WSOL account vanished meanwhile: WSOL unpinned, USDC untouched.
    let mut result = build();
    let shrunk = relisted(
        before
            .accounts
            .iter()
            .filter(|a| a.mint != svm(WRAPPED_SOL_MINT))
            .cloned()
            .collect(),
    );
    let gaps = unpin_drifted_holdings(
        &ctx,
        &wallet,
        snapshot,
        &before,
        Ok(&shrunk),
        &mut result.checkpoints,
    );
    assert_eq!(gaps.len(), 1, "{gaps:#?}");
    assert!(gaps[0]
        .detail
        .contains(&format!("added [], removed [{WALLET_WSOL_ATA}]")));
    assert_eq!(
        pinned_by_asset(&result.checkpoints),
        BTreeMap::from([
            (native(), true),
            (token(USDC), true),
            (token(WRAPPED_SOL_MINT), false)
        ])
    );

    // Re-listing served from behind the snapshot: nothing can be concluded,
    // every token holding is unpinned. Native SOL never is.
    let mut result = build();
    let lagging = TokenAccountListing {
        slots: SlotSpan::single(290_199_999),
        accounts: before.accounts.clone(),
    };
    let gaps = unpin_drifted_holdings(
        &ctx,
        &wallet,
        snapshot,
        &before,
        Ok(&lagging),
        &mut result.checkpoints,
    );
    assert_eq!(gaps.len(), 2, "{gaps:#?}");
    assert!(gaps
        .iter()
        .all(|g| g.kind == GapKind::Unpinned && g.detail.contains("do not bracket")));
    assert_eq!(
        pinned_by_asset(&result.checkpoints),
        BTreeMap::from([
            (native(), true),
            (token(USDC), false),
            (token(WRAPPED_SOL_MINT), false)
        ])
    );

    // Re-listing failed: same outcome, with the error in the detail.
    let mut result = build();
    let gaps = unpin_drifted_holdings(
        &ctx,
        &wallet,
        snapshot,
        &before,
        Err("getTokenAccountsByOwner: rpc error -32005"),
        &mut result.checkpoints,
    );
    assert_eq!(gaps.len(), 2, "{gaps:#?}");
    assert!(gaps.iter().all(|g| g.detail.contains("rpc error -32005")));
    assert!(result
        .checkpoints
        .iter()
        .filter(|c| c.key.asset != native())
        .all(|c| !c.at.pinned));
}

// ---------------------------------------------------------------------------
// Reader round trips against a scripted node
// ---------------------------------------------------------------------------

type Reply = Result<Value, (i64, String)>;

/// Scripted JSON-RPC node: a plain HTTP/1.1 server on a std thread (one
/// request per connection) answering `handler(method, params)`.
struct FakeNode {
    url: String,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

impl FakeNode {
    fn start(handler: impl Fn(&str, &Value) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&calls);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let request = read_json_request(&mut stream);
                let method = request["method"].as_str().unwrap_or_default().to_string();
                let params = request["params"].clone();
                log.lock().unwrap().push((method.clone(), params.clone()));
                let body = match handler(&method, &params) {
                    Ok(result) => {
                        json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                    }
                    Err((code, message)) => json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "error": {"code": code, "message": message}
                    }),
                };
                write_json_response(&mut stream, &body.to_string());
            }
        });
        Self { url, calls }
    }

    /// Params of every call of `method`, in order.
    fn calls(&self, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, params)| params.clone())
            .collect()
    }
}

fn read_json_request(stream: &mut TcpStream) -> Value {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "client closed the connection before the headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_length: usize = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .expect("content-length header");
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "client closed the connection mid-body");
        buf.extend_from_slice(&chunk[..n]);
    }
    serde_json::from_slice(&buf[header_end..header_end + content_length]).unwrap()
}

fn write_json_response(stream: &mut TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).unwrap();
    stream.flush().unwrap();
}

/// `getSignaturesForAddress`: a fresh walk of the owner gets the fixture
/// page; walks bounded by `until`, and every other account, have nothing.
fn signatures_answer(params: &Value) -> Value {
    if params[0] == WALLET && params[1].get("until").is_none() {
        serde_json::from_str(SIGNATURES).unwrap()
    } else {
        json!([])
    }
}

/// `getTokenAccountsByOwner`: the fixture accounts for the SPL Token
/// program (plus an optional extra USDC account), none for Token-2022.
fn token_accounts_answer(params: &Value, slot: u64, extra_usdc_account: Option<&str>) -> Value {
    let body: Value = serde_json::from_str(TOKEN_ACCOUNTS).unwrap();
    let mut accounts = Vec::new();
    if params[1]["programId"] == TOKEN_PROGRAM_ID {
        accounts = body["value"].as_array().unwrap().clone();
        if let Some(pubkey) = extra_usdc_account {
            let mut account = accounts[0].clone();
            account["pubkey"] = json!(pubkey);
            accounts.push(account);
        }
    }
    json!({"context": {"apiVersion": "2.1.13", "slot": slot}, "value": accounts})
}

/// `getMultipleAccounts` at slot 290200000 from the batch fixture, in the
/// requested order (`null` for unknown pubkeys).
fn multiple_accounts_answer(params: &Value) -> Value {
    let body: Value = serde_json::from_str(ACCOUNTS_BATCH).unwrap();
    let by_key: BTreeMap<&str, &Value> = BATCH_KEYS
        .iter()
        .copied()
        .zip(body["value"].as_array().unwrap())
        .collect();
    let values: Vec<Value> = params[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| {
            by_key
                .get(key.as_str().unwrap())
                .map_or(Value::Null, |v| (*v).clone())
        })
        .collect();
    json!({"context": {"apiVersion": "2.1.13", "slot": 290_200_000_u64}, "value": values})
}

fn unexpected(method: &str) -> Reply {
    Err((-32601, format!("unexpected method {method}")))
}

#[tokio::test]
async fn owner_only_discovery_reports_the_token_account_blind_spot() {
    let node = FakeNode::start(|method, params| match method {
        "getSignaturesForAddress" => Ok(signatures_answer(params)),
        other => unexpected(other),
    });
    let reader = SolanaRelayReader::new(&node.url, chain(false), registry()).unwrap();
    let wallet = svm(WALLET);

    let first = reader
        .discover_activity(&wallet, None, &window(Some(290_299_990), None, 100))
        .await
        .unwrap();
    assert_eq!(
        first.txs.len(),
        4,
        "the slot-290299950 entry is below `from`"
    );
    assert!(!first.complete);
    assert_eq!(first.gaps.len(), 1, "{:#?}", first.gaps);
    assert_eq!(first.gaps[0].scope, scope());
    assert_eq!(first.gaps[0].kind, GapKind::Other);
    assert!(first.gaps[0].detail.contains("scan_token_accounts = false"));
    let cursor = first.next_cursor.unwrap();
    let parsed = ActivityCursor::parse(Some(&cursor));
    assert_eq!(
        parsed.owner.until.as_ref().map(|s| s.slot),
        Some(290_300_005)
    );
    assert_eq!(parsed.owner.floor_slot, Some(290_299_990));
    assert!(parsed.token_accounts.is_empty(), "no token-account walks");

    // Later ticks pass no `from`: nothing new, still not complete, the same
    // gap again (the state deduplicates it by key).
    let second = reader
        .discover_activity(&wallet, Some(&cursor), &window(None, None, 100))
        .await
        .unwrap();
    assert!(second.txs.is_empty());
    assert!(!second.complete);
    assert_eq!(second.next_cursor.as_deref(), Some(cursor.as_str()));
    assert_eq!(second.gaps.len(), 1);
    assert_eq!(second.gaps[0].key(), first.gaps[0].key());

    assert!(
        node.calls("getSignaturesForAddress")
            .iter()
            .all(|p| p[0] == WALLET),
        "only the owner was asked about"
    );
    assert!(node.calls("getTokenAccountsByOwner").is_empty());
}

#[tokio::test]
async fn token_account_scanning_walks_each_account_without_a_blind_spot() {
    let node = FakeNode::start(|method, params| match method {
        "getSignaturesForAddress" => Ok(signatures_answer(params)),
        "getTokenAccountsByOwner" => Ok(token_accounts_answer(params, 290_299_995, None)),
        other => unexpected(other),
    });
    let reader = SolanaRelayReader::new(&node.url, chain(true), registry()).unwrap();

    let page = reader
        .discover_activity(&svm(WALLET), None, &window(Some(290_299_990), None, 100))
        .await
        .unwrap();
    assert_eq!(page.txs.len(), 4);
    assert!(page.complete);
    assert!(page.gaps.is_empty(), "{:#?}", page.gaps);
    let parsed = ActivityCursor::parse(page.next_cursor.as_deref());
    let walked: BTreeSet<&str> = parsed.token_accounts.keys().map(String::as_str).collect();
    assert_eq!(
        walked,
        BTreeSet::from([WALLET_USDC_ATA, WALLET_USDC_AUX, WALLET_WSOL_ATA])
    );
    assert!(parsed
        .token_accounts
        .values()
        .all(|w| w.floor_slot == Some(290_299_990) && w.is_fresh()));
    let asked: BTreeSet<String> = node
        .calls("getSignaturesForAddress")
        .iter()
        .map(|p| p[0].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        asked,
        BTreeSet::from([
            WALLET.to_string(),
            WALLET_USDC_ATA.to_string(),
            WALLET_USDC_AUX.to_string(),
            WALLET_WSOL_ATA.to_string(),
        ])
    );
    assert_eq!(
        node.calls("getTokenAccountsByOwner").len(),
        2,
        "one per token program"
    );
}

#[tokio::test]
async fn pending_gaps_survive_a_failed_discovery() {
    let parked = || {
        CoverageGap::new(
            CoverageScope::Source("solana".into()),
            GapKind::Unpinned,
            "batches answered at different slots",
            now(),
        )
    };

    // The owner walk fails: nothing is drained.
    let node = FakeNode::start(|_, _| Err((-32005, "node is unhealthy".to_string())));
    let reader = SolanaRelayReader::new(&node.url, chain(true), registry()).unwrap();
    reader.record_gaps([parked()]);
    let err = reader
        .discover_activity(&svm(WALLET), None, &window(None, None, 100))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("-32005"), "{err:#}");
    let gaps = reader.take_gaps();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].kind, GapKind::Unpinned);
    assert!(reader.take_gaps().is_empty());

    // The token-account phase fails after a successful owner walk: still
    // nothing is drained; the next successful page carries the parked gap
    // ahead of its own.
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    let node = FakeNode::start(move |method, params| match method {
        "getSignaturesForAddress" => Ok(signatures_answer(params)),
        "getTokenAccountsByOwner" => {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                Err((-32005, "node is unhealthy".to_string()))
            } else {
                Ok(token_accounts_answer(params, 290_299_995, None))
            }
        }
        other => unexpected(other),
    });
    let reader = SolanaRelayReader::new(&node.url, chain(true), registry()).unwrap();
    reader.record_gaps([parked()]);
    assert!(reader
        .discover_activity(&svm(WALLET), None, &window(None, None, 100))
        .await
        .is_err());
    assert_eq!(reader.pending_gaps.lock().len(), 1, "still parked");
    let page = reader
        .discover_activity(&svm(WALLET), None, &window(None, None, 100))
        .await
        .unwrap();
    assert_eq!(page.gaps.len(), 1, "{:#?}", page.gaps);
    assert_eq!(page.gaps[0].kind, GapKind::Unpinned);
    assert_eq!(page.txs.len(), 5);
    assert!(page.complete);
    assert!(reader.take_gaps().is_empty(), "handed over exactly once");
}

#[tokio::test]
async fn observe_balances_relists_token_accounts_after_the_snapshot() {
    let listings = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&listings);
    let node = FakeNode::start(move |method, params| match method {
        "getTokenAccountsByOwner" => {
            // Calls 0-1 list before the snapshot; calls 2-3 after it, with a
            // USDC account that appeared meanwhile.
            let n = counter.fetch_add(1, Ordering::SeqCst);
            Ok(if n < 2 {
                token_accounts_answer(params, 290_199_990, None)
            } else {
                token_accounts_answer(params, 290_200_003, Some(BATCH_KEYS[4]))
            })
        }
        "getMultipleAccounts" => Ok(multiple_accounts_answer(params)),
        other => unexpected(other),
    });
    let reader = SolanaRelayReader::new(&node.url, chain(true), registry()).unwrap();
    let registry = registry();
    let tracked = tracked(&registry);

    let checkpoints = reader.observe_balances(&tracked, None).await.unwrap();
    assert_eq!(checkpoints.len(), 3);
    assert!(checkpoints.iter().all(|c| c.at.number == 290_200_000));
    assert_eq!(
        pinned_by_asset(&checkpoints),
        BTreeMap::from([
            (native(), true),
            (token(USDC), false),
            (token(WRAPPED_SOL_MINT), true)
        ])
    );
    let usdc = checkpoints
        .iter()
        .find(|c| c.key.asset == token(USDC))
        .unwrap();
    assert_eq!(usdc.balance.to_string(), "5.000000");
    let gaps = reader.take_gaps();
    assert_eq!(gaps.len(), 1, "{gaps:#?}");
    assert_eq!(gaps[0].kind, GapKind::Unpinned);
    assert_eq!(gaps[0].scope, CoverageScope::Holding(usdc.key.clone()));
    assert!(gaps[0].detail.contains(BATCH_KEYS[4]), "{}", gaps[0].detail);
    assert_eq!(
        node.calls("getTokenAccountsByOwner").len(),
        4,
        "two programs, before and after the snapshot"
    );
    let snapshots = node.calls("getMultipleAccounts");
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        snapshots[0][0].as_array().unwrap().len(),
        4,
        "wallet + the three token accounts listed before the snapshot"
    );
    // The re-listing also refreshed the cache.
    assert!(reader.known_token_accounts()[BATCH_KEYS[4]].live);
}

#[tokio::test]
async fn observe_balances_stays_pinned_when_both_listings_agree() {
    let node = FakeNode::start(|method, params| match method {
        "getTokenAccountsByOwner" => Ok(token_accounts_answer(params, 290_200_000, None)),
        "getMultipleAccounts" => Ok(multiple_accounts_answer(params)),
        other => unexpected(other),
    });
    let reader = SolanaRelayReader::new(&node.url, chain(true), registry()).unwrap();
    let registry = registry();
    let tracked = tracked(&registry);

    let checkpoints = reader.observe_balances(&tracked, None).await.unwrap();
    assert_eq!(checkpoints.len(), 3);
    assert!(checkpoints
        .iter()
        .all(|c| c.at.pinned && c.at.number == 290_200_000));
    assert!(reader.take_gaps().is_empty());
    assert_eq!(node.calls("getTokenAccountsByOwner").len(), 4);
}

#[test]
fn reader_construction_validates_chain_and_commitment() {
    let chain = chain(true);
    let reader = SolanaRelayReader::new("https://rpc.example", chain.clone(), registry()).unwrap();
    assert_eq!(reader.commitment(), solana::Commitment::Confirmed);
    assert!(reader.take_gaps().is_empty());
    assert!(reader.known_token_accounts().is_empty());

    let bad_commitment = ResolvedChain {
        commitment: "eventually".to_string(),
        ..chain.clone()
    };
    assert!(SolanaRelayReader::new("https://rpc.example", bad_commitment, registry()).is_err());
    let evm = ResolvedChain {
        vm: VmKind::Evm,
        ..chain.clone()
    };
    assert!(SolanaRelayReader::new("https://rpc.example", evm, registry()).is_err());
    assert!(SolanaRelayReader::new("", chain, registry()).is_err());
}
