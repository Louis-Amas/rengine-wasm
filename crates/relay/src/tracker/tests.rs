//! Tracker tests with CDC projections and canned chain evidence.

use super::{
    bootstrap_actions, ledger::*, orders::*, rotate_keys, run_fetch_queue, ActivityPoller,
    FetchQueue, FinalityPoller, RelayTrackerDeps, TrackerCtx, MAX_FETCHES_PER_TICK,
    MAX_REORG_REFRESH_ATTEMPTS,
};
use crate::{
    chain::{
        ActivityPage, ChainHead, DiscoveryWindow, ExecutionEvidence, RelayChainReader, TrackedSet,
    },
    config::ResolvedRelayConfig,
    recovery,
    source::{BalanceEventRow, BalanceRow, ClaimRow, OrderEntryRow, OrderRow, TxRefRow},
};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use parking_lot::Mutex;
use rengine_config::RelayConfig;
use rengine_types::{
    relay::{
        Address, Amount, AssetId, AssetRegistry, AssetRow, BalanceCheckpoint, Certainty, ChainId,
        ChainPoint, ClaimStatus, CoverageScope, Cursor, DiscoverySource, Execution, ExecutionFee,
        ExecutionId, ExecutionStatus, Finality, GapKind, HoldingKey, LedgerSemantics, LegRole,
        MetadataSource, Movement, MovementId, MovementKind, MovementSource, ObservationSource,
        OrderLeg, OrderLink, RawUnits, RelayAction, RelayEvent, RequestIdSource, TxId, VmKind,
        WalletAddress, WalletKey, SOLANA_CHAIN_ID,
    },
    Action, Timestamp,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio::sync::mpsc::unbounded_channel;

const ARBITRUM: ChainId = 42_161;
const BASE: ChainId = 8_453;
const SOLVER: &str = "0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2";
const USER: &str = "0x1111111111111111111111111111111111111111";
const USDC_ARB: &str = "0xaf88d065e77c8cC2239327C5EDb3A432268e5831";
const USDC_BASE: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
const USDC_SOL: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const UNKNOWN_TOKEN: &str = "0x2222222222222222222222222222222222222222";
const SOL_WALLET: &str = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
const TX_DEPOSIT: &str = "0x00000000000000000000000000000000000000000000000000000000000000d1";
const TX_FILL: &str = "0x00000000000000000000000000000000000000000000000000000000000000f1";
const TX_FAILED: &str = "0x00000000000000000000000000000000000000000000000000000000000000fa";
const TX_REFUND: &str = "0x00000000000000000000000000000000000000000000000000000000000000ef";
const TX_EXECUTE: &str = "0x00000000000000000000000000000000000000000000000000000000000000e1";
const TX_PAYOUT: &str = "0x00000000000000000000000000000000000000000000000000000000000000c1";
const TX_SCAN: &str = "0x00000000000000000000000000000000000000000000000000000000000000a5";
const SIG_FILL: &str =
    "5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW";

fn ts(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(secs, 0).unwrap()
}

fn now() -> Timestamp {
    Timestamp::now()
}

fn evm(text: &str) -> Address {
    Address::evm(text).unwrap()
}

fn config() -> ResolvedRelayConfig {
    let raw: RelayConfig = toml::from_str(&format!(
        r#"
kafka = {{ brokers = "localhost:9092", topic_prefix = "solver.public", group_id = "rengine" }}
metadata = {{ database_url = "postgresql://localhost/solver" }}
activity_page_size = 100

[chains.arbitrum]
chain_id = {ARBITRUM}
vm = "evm"
block_time = "1s"
wallets = ["{SOLVER}"]
tokens = ["{USDC_ARB}", "{UNKNOWN_TOKEN}"]

[chains.base]
chain_id = {BASE}
vm = "evm"
block_time = "1s"
wallets = ["{SOLVER}"]
tokens = ["{USDC_BASE}"]

[chains.solana]
chain_id = {SOLANA_CHAIN_ID}
vm = "svm"
block_time = "1s"
rpc_url = "https://rpc.invalid"
native_decimals = 9
wallets = ["{SOL_WALLET}"]
tokens = ["{USDC_SOL}"]
"#
    ))
    .unwrap();
    ResolvedRelayConfig::resolve(&raw).unwrap()
}

fn asset_row(id: AssetId, decimals: u16, symbol: &str, source: MetadataSource) -> AssetRow {
    AssetRow {
        id,
        decimals,
        symbol: symbol.into(),
        name: symbol.into(),
        source,
    }
}

fn registry(config: &ResolvedRelayConfig) -> Arc<AssetRegistry> {
    let rows = vec![
        asset_row(
            AssetId::native(ARBITRUM),
            18,
            "ETH",
            MetadataSource::Currencies,
        ),
        asset_row(
            AssetId::token(ARBITRUM, evm(USDC_ARB)),
            6,
            "USDC",
            MetadataSource::Currencies,
        ),
        asset_row(AssetId::native(BASE), 18, "ETH", MetadataSource::Currencies),
        asset_row(
            AssetId::token(BASE, evm(USDC_BASE)),
            6,
            "USDC",
            MetadataSource::Currencies,
        ),
        asset_row(
            AssetId::native(SOLANA_CHAIN_ID),
            9,
            "SOL",
            MetadataSource::Config,
        ),
        asset_row(
            AssetId::token(SOLANA_CHAIN_ID, Address::svm(USDC_SOL).unwrap()),
            6,
            "USDC",
            MetadataSource::Currencies,
        ),
    ];
    Arc::new(AssetRegistry::build(rows, config.chain_vms()))
}

fn amount(registry: &AssetRegistry, asset: &AssetId, raw: &str) -> Amount {
    registry
        .convert(asset, &RawUnits::parse(raw).unwrap())
        .unwrap()
}

// ---------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeSource;

struct FakeChain {
    chain_id: ChainId,
    vm: VmKind,
    head: u64,
    executions: BTreeMap<TxId, ExecutionEvidence>,
    activity: Vec<TxId>,
    checkpoints: Vec<BalanceCheckpoint>,
    /// Every `fetch_execution` call, in order. Shared so a test keeps a
    /// handle after the chain moved into the harness.
    fetched: Arc<Mutex<Vec<TxId>>>,
}

impl FakeChain {
    fn new(chain_id: ChainId, vm: VmKind, head: u64) -> Self {
        Self {
            chain_id,
            vm,
            head,
            executions: BTreeMap::new(),
            activity: Vec::new(),
            checkpoints: Vec::new(),
            fetched: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn fetch_log(&self) -> Arc<Mutex<Vec<TxId>>> {
        self.fetched.clone()
    }

    fn with_execution(mut self, evidence: ExecutionEvidence) -> Self {
        self.executions
            .insert(evidence.execution.id.tx.clone(), evidence);
        self
    }
}

#[async_trait]
impl RelayChainReader for FakeChain {
    fn chain_id(&self) -> ChainId {
        self.chain_id
    }

    fn vm(&self) -> VmKind {
        self.vm
    }

    async fn head(&self) -> Result<ChainHead> {
        Ok(ChainHead {
            number: self.head,
            finalized: Some(self.head.saturating_sub(64)),
            hash: None,
            timestamp: None,
        })
    }

    async fn observe_balances(
        &self,
        _tracked: &TrackedSet,
        _at: Option<u64>,
    ) -> Result<Vec<BalanceCheckpoint>> {
        Ok(self.checkpoints.clone())
    }

    async fn fetch_execution(
        &self,
        tx: &TxId,
        _tracked: &TrackedSet,
    ) -> Result<Option<ExecutionEvidence>> {
        self.fetched.lock().push(tx.clone());
        Ok(self.executions.get(tx).cloned())
    }

    async fn discover_activity(
        &self,
        _wallet: &WalletAddress,
        cursor: Option<&str>,
        window: &DiscoveryWindow,
    ) -> Result<ActivityPage> {
        let head = self.head.to_string();
        // Scanned up to head already: nothing new, cursor unchanged.
        if cursor == Some(head.as_str()) {
            return Ok(ActivityPage {
                txs: Vec::new(),
                next_cursor: Some(head),
                complete: true,
                gaps: Vec::new(),
            });
        }
        assert!(
            window.from.is_some() || cursor.is_some(),
            "first boot must pin a lower bound"
        );
        Ok(ActivityPage {
            txs: self.activity.clone(),
            next_cursor: Some(head),
            complete: true,
            gaps: Vec::new(),
        })
    }
}

struct Harness {
    ctx: Arc<TrackerCtx>,
    rx: rengine_non_wasm_types::ChangesRx,
    state: Arc<rengine_types::SharedState>,
}

fn harness(
    _source: FakeSource,
    chains: Vec<FakeChain>,
    state: Arc<rengine_types::SharedState>,
) -> Harness {
    let config = config();
    let registry = registry(&config);
    let (tx, rx) = unbounded_channel();
    let chains: BTreeMap<ChainId, Arc<dyn RelayChainReader>> = chains
        .into_iter()
        .map(|chain| (chain.chain_id, Arc::new(chain) as Arc<dyn RelayChainReader>))
        .collect();
    let ctx = Arc::new(TrackerCtx::new(RelayTrackerDeps {
        config,
        registry,
        chains,
        changes_tx: tx,
        state: state.clone(),
    }));
    Harness { ctx, rx, state }
}

impl Harness {
    /// Drain emitted actions. Panics on a non-Relay action.
    fn drain(&mut self) -> Vec<RelayAction> {
        let mut out = Vec::new();
        while let Ok(batch) = self.rx.try_recv() {
            for action in batch {
                match action {
                    Action::Relay(relay) => out.push(relay),
                    other => panic!("unexpected action {other:?}"),
                }
            }
        }
        out
    }

    /// Simulate the engine crank: apply the drained actions to the shared
    /// state and return the produced events.
    fn crank(&mut self) -> (Vec<RelayAction>, Vec<RelayEvent>) {
        let actions = self.drain();
        let mut events = Vec::new();
        let mut state = self.state.edit();
        for action in &actions {
            events.extend(state.relay.apply(action.clone(), now()));
        }
        (actions, events)
    }
}

fn gaps(actions: &[RelayAction]) -> Vec<(&CoverageScope, &GapKind)> {
    actions
        .iter()
        .filter_map(|action| match action {
            RelayAction::CoverageGap(gap) => Some((&gap.scope, &gap.kind)),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn tx_ref(chain_id: ChainId, hash: &str, status: &str, refund_leg: bool) -> TxRefRow {
    TxRefRow {
        chain_id: i64::try_from(chain_id).unwrap(),
        hash: hash.to_string(),
        status: Some(status.to_string()),
        fee: Some("21000000000000".to_string()),
        refund_leg,
    }
}

fn order_row(request_id: &str, status: &str, updated_at: DateTime<Utc>) -> OrderRow {
    OrderRow {
        request_id: request_id.to_string(),
        status: status.to_string(),
        origin_chain_id: Some(i64::try_from(ARBITRUM).unwrap()),
        destination_chain_id: Some(i64::try_from(BASE).unwrap()),
        user: Some(USER.to_string()),
        recipient: Some(USER.to_string()),
        sponsor: None,
        fail_reason: None,
        in_txs: vec![tx_ref(ARBITRUM, TX_DEPOSIT, "success", false)],
        out_txs: vec![tx_ref(BASE, TX_FILL, "success", false)],
        failed_tx_hash: None,
        failed_tx_block: None,
        refund_chain_id: None,
        manual_refund_tx_hash: None,
        malformed_tx_refs: Vec::new(),
        created_at: updated_at - ChronoDuration::minutes(5),
        updated_at,
    }
}

fn entry(request_id: &str, kind: &str, chain_id: ChainId, tx: &str, block: i64) -> OrderEntryRow {
    OrderEntryRow {
        request_id: request_id.to_string(),
        kind: kind.to_string(),
        chain_id: i64::try_from(chain_id).unwrap(),
        transaction_id: tx.to_string(),
        block,
        wallet: SOLVER.to_lowercase(),
        updated_at: ts(1_700_000_000),
    }
}

fn evidence(
    registry: &AssetRegistry,
    chain_id: ChainId,
    tx: &TxId,
    block: u64,
    status: ExecutionStatus,
    movements: Vec<(MovementSource, AssetId, &str, bool)>,
) -> ExecutionEvidence {
    let native = AssetId::native(chain_id);
    let id = ExecutionId {
        chain_id,
        tx: tx.clone(),
    };
    let movements = movements
        .into_iter()
        .map(|(source, asset, raw, negative)| {
            let magnitude = amount(registry, &asset, raw);
            let delta = if negative {
                magnitude.checked_neg().unwrap()
            } else {
                magnitude
            };
            Movement {
                id: MovementId {
                    execution: id.clone(),
                    source,
                    wallet: evm(SOLVER),
                },
                wallet: evm(SOLVER),
                asset,
                delta,
                kind: MovementKind::Transfer,
                counterparty: Some(evm(USER)),
                block,
                pre_baseline: false,
            }
        })
        .collect();
    ExecutionEvidence {
        execution: Execution {
            block_hash: None,
            id,
            block,
            timestamp: Some(now()),
            status,
            fee: Some(ExecutionFee {
                payer: evm(SOLVER),
                asset: native.clone(),
                amount: amount(registry, &native, "21000000000000"),
            }),
            fee_included_in_movements: false,
            finality: Finality::Final,
            order_refs: BTreeSet::new(),
            roles: BTreeSet::new(),
            discovered_via: BTreeSet::new(),
            gaps: BTreeSet::new(),
        },
        movements,
        gaps: Vec::new(),
    }
}

fn balance_event(
    id: i64,
    chain_id: ChainId,
    currency: Vec<u8>,
    delta: &str,
    context: &str,
    request_id: Option<&str>,
    context_request_id: Option<&str>,
) -> BalanceEventRow {
    BalanceEventRow {
        id,
        chain_id: i64::try_from(chain_id).unwrap(),
        wallet: evm(SOLVER).to_bytes(),
        currency,
        delta: delta.to_string(),
        balance_after: "5000000".to_string(),
        context: context.to_string(),
        request_id: request_id.map(str::to_string),
        context_request_id: context_request_id.map(str::to_string),
        context_data: context_request_id
            .map(|r| serde_json::json!({ "requestId": r, "route": "ARBITRUM->BASE" })),
        created_at: ts(1_700_000_000 + id),
    }
}

fn claim_row(
    claim_id: &str,
    status: &str,
    tx_hash: Option<&str>,
    updated_at: DateTime<Utc>,
) -> ClaimRow {
    ClaimRow {
        claim_id: claim_id.to_string(),
        wallet: SOLVER.to_lowercase(),
        recipient: USER.to_lowercase(),
        chain_id: i64::try_from(BASE).unwrap(),
        currency: USDC_BASE.to_lowercase(),
        amount: "1500000".to_string(),
        tx_hash: tx_hash.map(str::to_string),
        status: status.to_string(),
        created_at: updated_at - ChronoDuration::hours(1),
        updated_at,
    }
}

// ---------------------------------------------------------------------------
// Pure mapping
// ---------------------------------------------------------------------------

#[test]
fn success_order_maps_deposit_and_fill_legs_with_entry_blocks() {
    let cfg = config();
    let row = order_row("req-ok", "success", ts(1_700_000_000));
    let entries = vec![
        entry("req-ok", "deposit", ARBITRUM, TX_DEPOSIT, 250_000_000),
        entry(
            "req-ok",
            "fill",
            BASE,
            &TX_FILL.to_uppercase().replace("0X", "0x"),
            30_000_000,
        ),
        entry("req-other", "fill", BASE, TX_REFUND, 1),
    ];
    let mapped = map_order(&row, &entries, &cfg.chain_vms(), now());
    assert!(mapped.gaps.is_empty(), "{:?}", mapped.gaps);
    let link = mapped.link;
    assert_eq!(link.request_id, "req-ok");
    assert_eq!(link.status, "success");
    assert_eq!(link.origin_chain_id, Some(ARBITRUM));
    assert_eq!(link.destination_chain_id, Some(BASE));
    assert_eq!(link.user, Some(evm(USER)));
    assert_eq!(link.legs.len(), 2, "{:?}", link.legs);
    let deposit = &link.legs[0];
    assert_eq!(deposit.role, LegRole::Deposit);
    assert_eq!(deposit.chain_id, ARBITRUM);
    assert_eq!(deposit.tx, TxId::evm(TX_DEPOSIT).unwrap());
    assert_eq!(deposit.block, Some(250_000_000));
    assert_eq!(deposit.status, ExecutionStatus::Success);
    let fill = &link.legs[1];
    assert_eq!(fill.role, LegRole::Fill);
    assert_eq!(fill.chain_id, BASE);
    assert_eq!(
        fill.block,
        Some(30_000_000),
        "mixed-case entry hash matched"
    );
}

#[test]
fn failed_order_marks_failed_attempts_and_refund_legs() {
    let cfg = config();
    let mut row = order_row("req-fail", "failure", ts(1_700_000_100));
    row.fail_reason = Some("SLIPPAGE".to_string());
    row.out_txs = vec![
        tx_ref(BASE, TX_FAILED, "failure", false),
        tx_ref(ARBITRUM, TX_REFUND, "success", false),
    ];
    row.failed_tx_hash = Some(TX_FAILED.to_string());
    row.failed_tx_block = Some(30_000_100);
    let mapped = map_order(&row, &[], &cfg.chain_vms(), now());
    assert!(mapped.gaps.is_empty(), "{:?}", mapped.gaps);
    let roles: BTreeMap<String, (LegRole, Option<u64>)> = mapped
        .link
        .legs
        .iter()
        .map(|leg| (leg.tx.to_string(), (leg.role, leg.block)))
        .collect();
    assert_eq!(roles[TX_DEPOSIT], (LegRole::Deposit, None));
    assert_eq!(
        roles[TX_FAILED],
        (LegRole::FailedAttempt, Some(30_000_100)),
        "failedTxHash merges block into the failed outTx leg"
    );
    assert_eq!(
        roles[TX_REFUND],
        (LegRole::Refund, None),
        "last outTx of a failed order is the refund"
    );
    assert_eq!(mapped.link.legs.len(), 3, "duplicate hash collapsed");
    assert_eq!(mapped.link.fail_reason.as_deref(), Some("SLIPPAGE"));
}

#[test]
fn refund_leg_metadata_execute_entries_and_manual_refunds() {
    let cfg = config();
    let mut row = order_row("req-exec", "success", ts(1_700_000_200));
    row.in_txs = vec![tx_ref(ARBITRUM, TX_EXECUTE, "success", false)];
    row.out_txs = vec![
        tx_ref(BASE, TX_FILL, "success", false),
        tx_ref(BASE, TX_REFUND, "success", true),
    ];
    row.manual_refund_tx_hash = Some(TX_PAYOUT.to_string());
    row.refund_chain_id = Some(i64::try_from(ARBITRUM).unwrap());
    let entries = vec![entry(
        "req-exec",
        "execute",
        ARBITRUM,
        TX_EXECUTE,
        250_000_001,
    )];
    let mapped = map_order(&row, &entries, &cfg.chain_vms(), now());
    assert!(mapped.gaps.is_empty(), "{:?}", mapped.gaps);
    let by_tx: BTreeMap<String, LegRole> = mapped
        .link
        .legs
        .iter()
        .map(|leg| (leg.tx.to_string(), leg.role))
        .collect();
    assert_eq!(by_tx[TX_EXECUTE], LegRole::Execute);
    assert_eq!(
        by_tx[TX_FILL],
        LegRole::Fill,
        "success row: no refund by position"
    );
    assert_eq!(by_tx[TX_REFUND], LegRole::Refund, "metadata.refundLeg wins");
    assert_eq!(by_tx[TX_PAYOUT], LegRole::Refund);
    let manual = mapped
        .link
        .legs
        .iter()
        .find(|leg| leg.tx.as_str() == TX_PAYOUT)
        .unwrap();
    assert_eq!(
        manual.chain_id, ARBITRUM,
        "solverRefundTxHash lives on refundChainId"
    );
    assert_eq!(manual.status, ExecutionStatus::Unknown);
}

#[test]
fn untracked_chains_are_skipped_silently_and_bad_hashes_are_gaps() {
    let cfg = config();
    let mut row = order_row("req-mixed", "success", ts(1_700_000_300));
    row.destination_chain_id = Some(i64::try_from(SOLANA_CHAIN_ID).unwrap());
    row.recipient = Some(SOL_WALLET.to_string());
    row.in_txs = vec![
        tx_ref(ARBITRUM, TX_DEPOSIT, "success", false),
        // bvm (bare hex, untracked chain): not ours to verify.
        TxRefRow {
            chain_id: 8_253_038,
            hash: "abcdef".repeat(10),
            status: Some("success".to_string()),
            fee: None,
            refund_leg: false,
        },
    ];
    row.out_txs = vec![
        tx_ref(SOLANA_CHAIN_ID, SIG_FILL, "success", false),
        // Request id mistaken for a hash on a tracked chain: gap, not a leg.
        tx_ref(BASE, "0x9c5a1f", "success", false),
    ];
    let mapped = map_order(&row, &[], &cfg.chain_vms(), now());
    assert_eq!(mapped.link.legs.len(), 2, "{:?}", mapped.link.legs);
    assert_eq!(mapped.link.legs[1].tx, TxId::svm(SIG_FILL).unwrap());
    assert_eq!(mapped.link.legs[1].chain_id, SOLANA_CHAIN_ID);
    assert_eq!(
        mapped.link.recipient,
        Some(Address::svm(SOL_WALLET).unwrap())
    );
    assert_eq!(mapped.gaps.len(), 1);
    assert_eq!(
        mapped.gaps[0].scope,
        CoverageScope::Order("req-mixed".into())
    );
    assert!(mapped.gaps[0].detail.contains("0x9c5a1f"));
}

#[test]
fn balance_event_rows_map_to_exact_internal_events() {
    let cfg = config();
    let registry = registry(&cfg);
    let usdc = evm(USDC_ARB).to_bytes();
    let reservation = balance_event(
        1,
        ARBITRUM,
        usdc.clone(),
        "-2500000",
        "set-pending-amount",
        None,
        Some("req-pending"),
    );
    let event = map_balance_event(&reservation, &registry, now()).unwrap();
    assert_eq!(event.id, 1);
    assert_eq!(event.key.wallet, evm(SOLVER));
    assert_eq!(event.key.asset, AssetId::token(ARBITRUM, evm(USDC_ARB)));
    assert_eq!(event.delta.to_string(), "-2.500000");
    assert_eq!(event.balance_after.to_string(), "5.000000");
    assert_eq!(event.semantics, LedgerSemantics::Reservation);
    assert_eq!(event.certainty, Certainty::Inferred);
    assert_eq!(event.request_id.as_deref(), Some("req-pending"));
    assert_eq!(event.request_id_source, RequestIdSource::ContextData);

    let fee = balance_event(
        2,
        ARBITRUM,
        vec![0u8; 20],
        "1000000000000000",
        "pay-fees",
        Some("req-fee"),
        None,
    );
    let event = map_balance_event(&fee, &registry, now()).unwrap();
    assert_eq!(
        event.key.asset,
        AssetId::native(ARBITRUM),
        "zero bytes = native"
    );
    assert_eq!(event.delta.to_string(), "0.001000000000000000");
    assert_eq!(event.semantics, LedgerSemantics::FeeCredit);
    assert_eq!(event.request_id_source, RequestIdSource::Column);

    let sponsor = balance_event(
        3,
        ARBITRUM,
        usdc,
        "-7",
        "execute-transaction-request",
        Some("req-x"),
        Some("req-x"),
    );
    let event = map_balance_event(&sponsor, &registry, now()).unwrap();
    assert_eq!(event.semantics, LedgerSemantics::SponsorDebit);
    assert_eq!(event.request_id_source, RequestIdSource::Both);
    assert_eq!(event.delta.to_string(), "-0.000007");

    assert_eq!(
        semantics_for("unset-pending-amount"),
        LedgerSemantics::Release
    );
    assert_eq!(
        semantics_for("reset-pending-amount"),
        LedgerSemantics::Release
    );
    assert_eq!(semantics_for("claim"), LedgerSemantics::Claim);
    assert_eq!(semantics_for("balance-topup"), LedgerSemantics::Adjustment);
    assert_eq!(semantics_for("something-new"), LedgerSemantics::Unknown);
    assert_eq!(
        request_id_of(Some(" "), None),
        (None, RequestIdSource::None),
        "blank column is no request id"
    );
}

#[test]
fn unsupported_or_unrepresentable_ledger_amounts_become_gaps_never_zero() {
    let cfg = config();
    let registry = registry(&cfg);
    let unknown = balance_event(
        10,
        ARBITRUM,
        evm(UNKNOWN_TOKEN).to_bytes(),
        "123",
        "pay-fees",
        Some("r"),
        None,
    );
    let gap = map_balance_event(&unknown, &registry, now()).unwrap_err();
    assert_eq!(
        gap.scope,
        CoverageScope::Asset(AssetId::token(ARBITRUM, evm(UNKNOWN_TOKEN)))
    );
    assert_eq!(gap.kind, GapKind::UnsupportedAsset);
    assert!(
        gap.detail.contains("balance_events id 10"),
        "{}",
        gap.detail
    );

    let huge = balance_event(
        11,
        ARBITRUM,
        evm(USDC_ARB).to_bytes(),
        &"9".repeat(78),
        "balance-topup",
        None,
        None,
    );
    let gap = map_balance_event(&huge, &registry, now()).unwrap_err();
    assert_eq!(
        gap.kind,
        GapKind::AccountingError,
        "78 digits do not fit; reported, not truncated"
    );

    let foreign_chain = balance_event(12, 1_337, vec![0u8; 20], "1", "claim", None, None);
    let gap = map_balance_event(&foreign_chain, &registry, now()).unwrap_err();
    assert_eq!(gap.scope, CoverageScope::Source("relay_kafka".into()));
    assert_eq!(gap.kind, GapKind::Other);

    let baseline = BalanceRow {
        chain_id: i64::try_from(BASE).unwrap(),
        wallet: evm(SOLVER).to_bytes(),
        currency: evm(USDC_BASE).to_bytes(),
        amount: "1".to_string(),
        updated_at: ts(1),
    };
    let mapped = map_balance(&baseline, &registry, now()).unwrap();
    assert_eq!(mapped.amount.to_string(), "0.000001");
    assert_eq!(mapped.key.asset, AssetId::token(BASE, evm(USDC_BASE)));
}

#[test]
fn claim_rows_decode_lowercased_evm_text() {
    let cfg = config();
    let registry = registry(&cfg);
    let pending = map_claim(
        &claim_row("claim-1", "pending", None, ts(5)),
        &registry,
        now(),
    );
    assert!(pending.gaps.is_empty());
    let claim = pending.claim.unwrap();
    assert_eq!(claim.wallet, evm(SOLVER));
    assert_eq!(claim.recipient, evm(USER));
    assert_eq!(claim.asset, AssetId::token(BASE, evm(USDC_BASE)));
    assert_eq!(claim.amount.to_string(), "1.500000");
    assert_eq!(claim.tx, None);
    assert_eq!(claim.status, ClaimStatus::Pending);

    let confirmed = map_claim(
        &claim_row("claim-1", "confirmed", Some(TX_PAYOUT), ts(6)),
        &registry,
        now(),
    );
    assert_eq!(
        confirmed.claim.unwrap().tx,
        Some(TxId::evm(TX_PAYOUT).unwrap())
    );

    let bad_tx = map_claim(
        &claim_row("claim-2", "confirmed", Some("0xnothex"), ts(7)),
        &registry,
        now(),
    );
    assert_eq!(bad_tx.gaps.len(), 1);
    assert!(
        bad_tx.claim.unwrap().tx.is_none(),
        "claim kept, payout link dropped"
    );

    let mut svm_chain = claim_row("claim-3", "pending", None, ts(8));
    svm_chain.chain_id = i64::try_from(SOLANA_CHAIN_ID).unwrap();
    let mapped = map_claim(&svm_chain, &registry, now());
    assert!(mapped.claim.is_none());
    assert_eq!(mapped.gaps.len(), 1);
}

// ---------------------------------------------------------------------------
// Bootstrap
// ---------------------------------------------------------------------------

#[test]
fn bootstrap_registers_assets_wallets_and_known_coverage_limits() {
    let state = Arc::new(rengine_types::SharedState::default());
    let mut h = harness(
        FakeSource::default(),
        vec![FakeChain::new(ARBITRUM, VmKind::Evm, 1)],
        state,
    );
    let actions = bootstrap_actions(&h.ctx);
    let assets = actions.iter().find_map(|a| match a {
        RelayAction::RegisterAssets(assets) => Some(assets.len()),
        _ => None,
    });
    assert_eq!(assets, Some(6));
    let wallets = actions.iter().find_map(|a| match a {
        RelayAction::RegisterWallets(w) => Some(w.clone()),
        _ => None,
    });
    let wallets = wallets.unwrap();
    assert_eq!(wallets.len(), 3);
    assert!(wallets
        .iter()
        .any(|w| w.label == "solana" && w.chain_id == SOLANA_CHAIN_ID));

    let gap_list = gaps(&actions);
    assert!(
        gap_list.contains(&(
            &CoverageScope::Asset(AssetId::token(ARBITRUM, evm(UNKNOWN_TOKEN))),
            &GapKind::UnsupportedAsset
        )),
        "tracked token without metadata is reported, not defaulted: {gap_list:?}"
    );
    assert!(gap_list.contains(&(
        &CoverageScope::Source(format!("chain:{BASE}").into()),
        &GapKind::Other
    )));
    assert!(gap_list.contains(&(
        &CoverageScope::Source(format!("chain:{SOLANA_CHAIN_ID}").into()),
        &GapKind::Other
    )));

    h.ctx.emit(actions);
    let (_, events) = h.crank();
    assert!(events.iter().any(|e| matches!(e, RelayEvent::Asset(_))));
    assert_eq!(h.state.read().relay.wallets.len(), 3);
}

// ---------------------------------------------------------------------------
// Pollers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn activity_tick_reports_unscanned_history_and_fetches_discovered_txs() {
    let cfg = config();
    let registry = registry(&cfg);
    let scan = TxId::evm(TX_SCAN).unwrap();
    let mut arbitrum = FakeChain::new(ARBITRUM, VmKind::Evm, 250_000_500).with_execution(evidence(
        &registry,
        ARBITRUM,
        &scan,
        250_000_400,
        ExecutionStatus::Success,
        vec![(
            MovementSource::EvmCallValue,
            AssetId::native(ARBITRUM),
            "1000000000000000",
            false,
        )],
    ));
    arbitrum.activity = vec![scan.clone()];
    let state = Arc::new(rengine_types::SharedState::default());
    let mut h = harness(FakeSource::default(), vec![arbitrum], state.clone());

    let mut poller = ActivityPoller::new(h.ctx.clone(), ARBITRUM);
    poller.tick().await;
    let (actions, _) = h.crank();
    let wallet_key = WalletKey {
        chain_id: ARBITRUM,
        wallet: evm(SOLVER),
    };
    assert!(gaps(&actions).contains(&(
        &CoverageScope::Wallet(wallet_key),
        &GapKind::MissingHistory {
            from: 0,
            to: 250_000_500
        }
    )));
    {
        let relay = &state.read().relay;
        let execution = &relay.executions[&ExecutionId {
            chain_id: ARBITRUM,
            tx: scan.clone(),
        }];
        assert!(execution.discovered_via.contains(&DiscoverySource::LogScan));
        assert_eq!(execution.roles, BTreeSet::from([LegRole::Unlinked]));
        let cursor_name = recovery::activity_cursor_name(ARBITRUM, &evm(SOLVER));
        assert_eq!(relay.cursor(&cursor_name).unwrap().value, "250000500");
    }
    assert!(poller.queue().is_empty());

    // Cursor at head: the reader reports nothing new and no re-fetch happens.
    poller.tick().await;
    let (actions, _) = h.crank();
    assert!(actions.is_empty(), "{actions:?}");

    // Restart: cursor rewound by the block overlap, the same tx is
    // rediscovered and deduplicated by the state.
    let mut restarted = ActivityPoller::new(h.ctx.clone(), ARBITRUM);
    restarted.tick().await;
    h.crank();
    let relay = &state.read().relay;
    assert_eq!(relay.executions.len(), 1);
    assert_eq!(relay.movements.len(), 1);
}

#[tokio::test]
async fn finality_tick_refreshes_pending_and_flags_vanished_receipts_as_reorg() {
    let cfg = config();
    let registry = registry(&cfg);
    let fill = TxId::evm(TX_FILL).unwrap();
    let vanished = TxId::evm(TX_FAILED).unwrap();
    let mut confirmed = evidence(
        &registry,
        BASE,
        &fill,
        30_000_000,
        ExecutionStatus::Success,
        vec![],
    );
    confirmed.execution.finality = Finality::Final;
    let base = FakeChain::new(BASE, VmKind::Evm, 30_000_500).with_execution(confirmed.clone());
    let state = Arc::new(rengine_types::SharedState::default());
    {
        let mut pending = confirmed.execution.clone();
        pending.finality = Finality::Pending { confirmations: 3 };
        let mut gone = confirmed.execution.clone();
        gone.id = ExecutionId {
            chain_id: BASE,
            tx: vanished.clone(),
        };
        gone.block = 30_000_100;
        gone.finality = Finality::Pending { confirmations: 1 };
        let relay = &mut state.edit().relay;
        relay.apply(
            RelayAction::ExecutionObserved {
                execution: pending,
                movements: vec![],
            },
            now(),
        );
        relay.apply(
            RelayAction::ExecutionObserved {
                execution: gone,
                movements: vec![],
            },
            now(),
        );
    }
    let mut h = harness(FakeSource::default(), vec![base], state.clone());
    FinalityPoller::new(h.ctx.clone()).tick().await;
    let (actions, _) = h.crank();
    assert!(actions.iter().any(|a| matches!(
        a,
        RelayAction::ReorgDetected {
            chain_id: BASE,
            from_block: 30_000_100
        }
    )));
    let relay = &state.read().relay;
    assert_eq!(
        relay.executions[&ExecutionId {
            chain_id: BASE,
            tx: fill
        }]
            .finality,
        Finality::Final,
        "fresh evidence refreshes finality"
    );
    assert_eq!(
        relay.executions[&ExecutionId {
            chain_id: BASE,
            tx: vanished
        }]
            .finality,
        Finality::Reorged
    );
    assert!(relay.coverage.values().any(|g| matches!(
        g.kind,
        GapKind::ReorgDetected {
            from_block: 30_000_100
        }
    )));
}

#[tokio::test]
async fn solana_balance_tick_emits_reader_checkpoints_verbatim() {
    let cfg = config();
    let registry = registry(&cfg);
    let mut solana = FakeChain::new(SOLANA_CHAIN_ID, VmKind::Svm, 300_000_000);
    let sol = AssetId::native(SOLANA_CHAIN_ID);
    solana.checkpoints = vec![BalanceCheckpoint {
        key: HoldingKey {
            wallet: Address::svm(SOL_WALLET).unwrap(),
            asset: sol.clone(),
        },
        balance: amount(&registry, &sol, "1234567890"),
        at: ChainPoint {
            number: 300_000_000,
            pinned: true,
            hash: None,
        },
        observed_at: now(),
        source: ObservationSource::SolanaAccount,
    }];
    let state = Arc::new(rengine_types::SharedState::default());
    let mut h = harness(FakeSource::default(), vec![solana], state.clone());
    super::solana_balance_tick(&h.ctx, SOLANA_CHAIN_ID).await;
    h.crank();
    let relay = &state.read().relay;
    let opening = relay.openings.values().next().unwrap();
    assert_eq!(opening.balance.to_string(), "1.234567890");
    assert!(opening.at.pinned);
}

#[tokio::test]
async fn fetch_queue_merges_roles_and_gives_up_after_max_attempts() {
    let state = Arc::new(rengine_types::SharedState::default());
    let mut h = harness(
        FakeSource::default(),
        vec![FakeChain::new(ARBITRUM, VmKind::Evm, 1)],
        state,
    );
    let id = ExecutionId {
        chain_id: ARBITRUM,
        tx: TxId::evm(TX_DEPOSIT).unwrap(),
    };
    let mut queue = FetchQueue::default();
    queue.push(
        id.clone(),
        DiscoverySource::RelayOrder,
        Some(LegRole::Deposit),
        Some("a".into()),
    );
    queue.push(
        id.clone(),
        DiscoverySource::RelayOrder,
        Some(LegRole::Execute),
        Some("b".into()),
    );
    assert_eq!(queue.len(), 1);
    for attempt in 1..=super::MAX_FETCH_ATTEMPTS {
        run_fetch_queue(&h.ctx, &mut queue).await;
        let actions = h.drain();
        let (_, kind) = gaps(&actions)[0];
        if attempt < super::MAX_FETCH_ATTEMPTS {
            assert_eq!(*kind, GapKind::LateCommit);
            assert_eq!(queue.len(), 1);
        } else {
            assert_eq!(*kind, GapKind::Other, "final give-up is a distinct gap");
            assert!(queue.is_empty());
        }
    }
}

// ---------------------------------------------------------------------------
// Durable fetch backlog, restore seeding, finality rotation
// ---------------------------------------------------------------------------

fn numbered_tx(index: usize) -> TxId {
    TxId::evm(&format!("0x{index:064x}")).unwrap()
}

fn leg(role: LegRole, chain_id: ChainId, tx: &TxId) -> OrderLeg {
    OrderLeg {
        role,
        chain_id,
        tx: tx.clone(),
        block: None,
        status: ExecutionStatus::Success,
    }
}

fn restored_order(request_id: &str, legs: Vec<OrderLeg>) -> OrderLink {
    OrderLink {
        request_id: request_id.into(),
        status: "success".into(),
        origin_chain_id: Some(ARBITRUM),
        destination_chain_id: Some(BASE),
        user: Some(evm(USER)),
        recipient: Some(evm(USER)),
        sponsor: None,
        legs,
        fail_reason: None,
        source_updated_at: now(),
    }
}

#[test]
fn malformed_fill_data_refs_become_order_gaps() {
    let cfg = config();
    let mut row = order_row("req-mal", "success", ts(1_700_000_400));
    row.malformed_tx_refs = vec![
        "outTxs[2]: missing chainId".to_string(),
        "inTxs[1]: element is not an object".to_string(),
    ];
    let mapped = map_order(&row, &[], &cfg.chain_vms(), now());
    assert_eq!(mapped.link.legs.len(), 2, "decodable legs are unaffected");
    assert_eq!(
        mapped.gaps.len(),
        2,
        "one gap per undecodable element: {:?}",
        mapped.gaps
    );
    for gap in &mapped.gaps {
        assert_eq!(gap.scope, CoverageScope::Order("req-mal".into()));
        assert_eq!(gap.kind, GapKind::Other);
    }
    assert!(
        mapped.gaps[0].detail.contains("outTxs[2]: missing chainId"),
        "{}",
        mapped.gaps[0].detail
    );
    assert!(mapped.gaps[1]
        .detail
        .contains("inTxs[1]: element is not an object"));

    let clean = map_order(
        &order_row("req-clean", "success", ts(1_700_000_401)),
        &[],
        &cfg.chain_vms(),
        now(),
    );
    assert!(clean.gaps.is_empty());
}

#[test]
fn rotate_keys_continues_after_the_last_key_and_wraps() {
    let map: BTreeMap<u32, u32> = (1..=5).map(|key| (key, key * 10)).collect();
    assert_eq!(rotate_keys(&map, None, 2), vec![1, 2]);
    assert_eq!(rotate_keys(&map, Some(&2), 2), vec![3, 4]);
    assert_eq!(rotate_keys(&map, Some(&4), 2), vec![5, 1], "wraps around");
    assert_eq!(rotate_keys(&map, Some(&5), 3), vec![1, 2, 3]);
    assert_eq!(
        rotate_keys(&map, Some(&2), 10),
        vec![3, 4, 5, 1, 2],
        "never repeats a key"
    );
    let mut removed = map;
    removed.remove(&3);
    assert_eq!(
        rotate_keys(&removed, Some(&3), 2),
        vec![4, 5],
        "the rotation point need not exist any more"
    );
    assert!(rotate_keys(&BTreeMap::<u32, u32>::new(), Some(&1), 2).is_empty());
}

#[tokio::test]
async fn activity_cursor_is_persisted_only_after_the_page_is_fetched() {
    let cfg = config();
    let registry = registry(&cfg);
    let backlog = MAX_FETCHES_PER_TICK + 50;
    let txs: Vec<TxId> = (0..backlog).map(numbered_tx).collect();
    let mut arbitrum = FakeChain::new(ARBITRUM, VmKind::Evm, 250_000_500);
    for tx in &txs {
        arbitrum = arbitrum.with_execution(evidence(
            &registry,
            ARBITRUM,
            tx,
            250_000_400,
            ExecutionStatus::Success,
            vec![],
        ));
    }
    arbitrum.activity = txs.clone();
    let fetched = arbitrum.fetch_log();
    let state = Arc::new(rengine_types::SharedState::default());
    let mut h = harness(FakeSource::default(), vec![arbitrum], state.clone());
    let wallet = evm(SOLVER);
    let cursor_name = recovery::activity_cursor_name(ARBITRUM, &wallet);

    // Tick 1: the page holds more transactions than one tick fetches. The
    // page's cursor stays in memory; nothing is persisted.
    let mut poller = ActivityPoller::new(h.ctx.clone(), ARBITRUM);
    poller.tick().await;
    let (actions, _) = h.crank();
    assert_eq!(fetched.lock().len(), MAX_FETCHES_PER_TICK);
    assert_eq!(poller.queue().len(), 50, "the rest waits in the queue");
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, RelayAction::SetCursor(_))),
        "cursor must not be persisted while discovered txs are unfetched"
    );
    {
        let relay = &state.read().relay;
        assert!(relay.cursor(&cursor_name).is_none());
        assert_eq!(relay.executions.len(), MAX_FETCHES_PER_TICK);
    }
    let cursor = poller.wallet_cursor(&wallet).unwrap();
    assert_eq!(cursor.committed, None);
    let pending = cursor.pending.as_ref().unwrap();
    assert_eq!(pending.cursor.as_deref(), Some("250000500"));
    assert_eq!(pending.txs.len(), backlog);

    // Restart during the backlog: there is no persisted cursor, so a fresh
    // poller re-discovers the page. Executions the state already holds as
    // final are skipped without a fetch; the 50 missing ones are fetched
    // and only then is the cursor persisted.
    let mut restarted = ActivityPoller::new(h.ctx.clone(), ARBITRUM);
    assert_eq!(restarted.wallet_cursor(&wallet).unwrap().committed, None);
    restarted.tick().await;
    let (actions, _) = h.crank();
    assert_eq!(
        fetched.lock().len(),
        backlog,
        "every discovered tx fetched exactly once across the restart"
    );
    let persisted: Vec<&Cursor> = actions
        .iter()
        .filter_map(|a| match a {
            RelayAction::SetCursor(cursor) => Some(cursor),
            _ => None,
        })
        .collect();
    assert_eq!(persisted.len(), 1, "{actions:?}");
    assert_eq!(persisted[0].name, cursor_name.as_str());
    assert_eq!(persisted[0].value, "250000500");
    {
        let relay = &state.read().relay;
        assert_eq!(relay.executions.len(), backlog);
        assert_eq!(relay.cursor(&cursor_name).unwrap().value, "250000500");
    }
    assert!(restarted.queue().is_empty());
    assert_eq!(
        restarted
            .wallet_cursor(&wallet)
            .unwrap()
            .committed
            .as_deref(),
        Some("250000500")
    );
    assert!(restarted.wallet_cursor(&wallet).unwrap().pending.is_none());

    // Restart after the drain: the persisted cursor (rewound by the block
    // overlap) is the start; everything re-discovered is final already, so
    // nothing is fetched and the cursor is simply re-committed.
    let mut again = ActivityPoller::new(h.ctx.clone(), ARBITRUM);
    assert_eq!(
        again.wallet_cursor(&wallet).unwrap().committed.as_deref(),
        Some("250000244")
    );
    again.tick().await;
    h.crank();
    assert_eq!(
        fetched.lock().len(),
        backlog,
        "known-final txs are not re-fetched"
    );
    assert_eq!(
        state.read().relay.cursor(&cursor_name).unwrap().value,
        "250000500"
    );
}

#[tokio::test]
async fn finality_poller_rotates_through_a_backlog_larger_than_its_batch() {
    let cfg = config();
    let registry = registry(&cfg);
    let txs: Vec<TxId> = (1..=5).map(numbered_tx).collect();
    let mut base = FakeChain::new(BASE, VmKind::Evm, 30_000_500);
    let state = Arc::new(rengine_types::SharedState::default());
    for tx in &txs {
        let mut pending = evidence(
            &registry,
            BASE,
            tx,
            30_000_400,
            ExecutionStatus::Success,
            vec![],
        );
        pending.execution.finality = Finality::Pending { confirmations: 2 };
        state.edit().relay.apply(
            RelayAction::ExecutionObserved {
                execution: pending.execution.clone(),
                movements: vec![],
            },
            now(),
        );
        base = base.with_execution(pending);
    }
    let fetched = base.fetch_log();
    let mut h = harness(FakeSource::default(), vec![base], state.clone());

    let mut poller = FinalityPoller::with_batch(h.ctx.clone(), 2);
    for _ in 0..3 {
        poller.tick().await;
        h.crank();
    }
    let visited: Vec<TxId> = fetched.lock().clone();
    assert_eq!(
        visited,
        vec![
            txs[0].clone(),
            txs[1].clone(),
            txs[2].clone(),
            txs[3].clone(),
            txs[4].clone(),
            txs[0].clone()
        ],
        "every non-final execution is visited before the first one is revisited"
    );
}

#[tokio::test]
async fn finality_poller_stops_refreshing_vanished_reorged_executions_after_the_cap() {
    let cfg = config();
    let registry = registry(&cfg);
    let vanished = numbered_tx(1);
    let known = numbered_tx(2);
    let state = Arc::new(rengine_types::SharedState::default());
    {
        let relay = &mut state.edit().relay;
        for tx in [&vanished, &known] {
            let mut reorged = evidence(
                &registry,
                BASE,
                tx,
                30_000_100,
                ExecutionStatus::Success,
                vec![],
            )
            .execution;
            reorged.finality = Finality::Reorged;
            relay.apply(
                RelayAction::ExecutionObserved {
                    execution: reorged,
                    movements: vec![],
                },
                now(),
            );
        }
    }
    // The chain re-included `known` (still pending) and never knows `vanished`.
    let mut re_included = evidence(
        &registry,
        BASE,
        &known,
        30_000_400,
        ExecutionStatus::Success,
        vec![],
    );
    re_included.execution.finality = Finality::Pending { confirmations: 1 };
    let base = FakeChain::new(BASE, VmKind::Evm, 30_000_500).with_execution(re_included);
    let fetched = base.fetch_log();
    let mut h = harness(FakeSource::default(), vec![base], state.clone());
    let vanished_id = ExecutionId {
        chain_id: BASE,
        tx: vanished.clone(),
    };
    let known_id = ExecutionId {
        chain_id: BASE,
        tx: known.clone(),
    };

    let mut poller = FinalityPoller::new(h.ctx.clone());
    for attempt in 1..=MAX_REORG_REFRESH_ATTEMPTS {
        poller.tick().await;
        let (actions, _) = h.crank();
        assert_eq!(poller.refresh_attempts(&vanished_id), attempt);
        assert_eq!(
            poller.refresh_attempts(&known_id),
            0,
            "an execution the chain knows never accumulates attempts"
        );
        let final_gap = actions.iter().any(|action| {
            matches!(
                action,
                RelayAction::CoverageGap(gap)
                    if gap.scope == CoverageScope::Execution(vanished_id.clone())
                        && gap.detail.contains("no longer refreshed")
            )
        });
        assert_eq!(
            final_gap,
            attempt == MAX_REORG_REFRESH_ATTEMPTS,
            "attempt {attempt}: {actions:?}"
        );
    }
    let count = |tx: &TxId| fetched.lock().iter().filter(|seen| *seen == tx).count();
    assert_eq!(count(&vanished), MAX_REORG_REFRESH_ATTEMPTS as usize);

    // Past the cap the vanished execution is left alone while the known
    // one keeps being refreshed.
    poller.tick().await;
    h.crank();
    assert_eq!(count(&vanished), MAX_REORG_REFRESH_ATTEMPTS as usize);
    assert_eq!(count(&known), MAX_REORG_REFRESH_ATTEMPTS as usize + 1);
    let relay = &state.read().relay;
    assert_eq!(relay.executions[&vanished_id].finality, Finality::Reorged);
    assert_eq!(
        relay.executions[&known_id].finality,
        Finality::Pending { confirmations: 1 }
    );
    let gap = relay
        .coverage
        .values()
        .find(|gap| gap.scope == CoverageScope::Execution(vanished_id.clone()))
        .unwrap();
    assert_eq!(
        gap.kind,
        GapKind::ReorgDetected {
            from_block: 30_000_100
        }
    );
    assert!(gap.detail.contains("no longer refreshed"), "{}", gap.detail);
}

#[test]
fn registry_conversion_is_exact_for_fixture_assets() {
    let cfg = config();
    let registry = registry(&cfg);
    let usdc = AssetId::token(SOLANA_CHAIN_ID, Address::svm(USDC_SOL).unwrap());
    assert_eq!(amount(&registry, &usdc, "1").to_string(), "0.000001");
    assert_eq!(
        amount(&registry, &AssetId::native(ARBITRUM), "1").to_string(),
        "0.000000000000000001"
    );
    assert_eq!(tx_status(Some("success")), ExecutionStatus::Success);
    assert_eq!(tx_status(Some("failure")), ExecutionStatus::Failed);
    assert_eq!(tx_status(None), ExecutionStatus::Unknown);
    assert_eq!(entry_role("refund"), None, "there is no refund entry kind");
}

#[test]
fn cdc_entry_arrival_remaps_an_unchanged_parent_and_parent_arrival_joins_early_entries() {
    use crate::kafka::{
        decode::{decode, Row},
        CachedRow, Projection,
    };
    use serde_json::json;
    let state = Arc::new(rengine_types::SharedState::default());
    let h = harness(FakeSource, vec![], state);
    let mut projection = Projection::default();
    let parent = json!({"request_id":"late-entry","status":"success","origin_chain_id":ARBITRUM,"destination_chain_id":BASE,"request_data":{},"fill_data":{"inTxs":[],"outTxs":[]},"created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z"});
    let entry = json!({"request_id":"late-entry","kind":"fill","chain_id":BASE,"transaction_id":TX_FILL,"block":100,"wallet":SOLVER,"updated_at":"2020-01-01T00:00:00Z"});
    let mut queue = FetchQueue::default();
    projection.rows.insert(
        "parent".into(),
        CachedRow {
            table: "processed_requests".into(),
            row: parent.clone(),
            deleted: false,
        },
    );
    let first = super::cdc::map_change(
        &h.ctx,
        decode("processed_requests", &parent).unwrap(),
        &projection,
        &mut queue,
    )
    .unwrap();
    assert!(first
        .iter()
        .any(|a| matches!(a,RelayAction::OrderUpserted(o) if o.legs.is_empty())));
    projection.rows.insert(
        "entry".into(),
        CachedRow {
            table: "processed_request_entries".into(),
            row: entry.clone(),
            deleted: false,
        },
    );
    let later = super::cdc::map_change(
        &h.ctx,
        decode("processed_request_entries", &entry).unwrap(),
        &projection,
        &mut queue,
    )
    .unwrap();
    let RelayAction::OrderUpserted(link) = later.last().unwrap() else {
        panic!()
    };
    assert_eq!(link.legs.len(), 1);
    assert_eq!(link.legs[0].role, LegRole::Fill);
    assert_eq!(queue.len(), 1);
    let Row::Order(row) = decode("processed_requests", &parent).unwrap() else {
        panic!()
    };
    projection.rows.remove("parent");
    let early = super::cdc::map_change(
        &h.ctx,
        decode("processed_request_entries", &entry).unwrap(),
        &projection,
        &mut queue,
    )
    .unwrap();
    assert!(early.is_empty());
    let joined = super::cdc::map_change(&h.ctx, Row::Order(row), &projection, &mut queue).unwrap();
    assert_eq!(
        joined.last(),
        later.last(),
        "both topic arrival orders produce the same order"
    );
}

#[test]
fn kafka_restart_requeues_unfetched_order_legs() {
    let mut relay = rengine_types::relay::RelayState::default();
    let id = TxId::evm(TX_FILL).unwrap();
    relay.orders.insert(
        "restore".into(),
        restored_order("restore", vec![leg(LegRole::Fill, BASE, &id)]),
    );
    let mut queue = FetchQueue::default();
    assert_eq!(queue.seed_from_orders(&relay, |chain| chain == BASE), 1);
    assert_eq!(queue.len(), 1);
}

#[test]
fn compaction_bootstrap_skips_archived_orders_but_keeps_new_entry_changes() {
    let state = Arc::new(rengine_types::SharedState::default());
    {
        let mut guard = state.edit();
        guard.relay.recovery.closed_orders_before = Some(ts(1_700_100_000).into());
        guard.relay.recovery.through_blocks.insert(ARBITRUM, 1000);
        guard.relay.recovery.through_blocks.insert(BASE, 1000);
    }
    let h = harness(FakeSource, vec![], state);
    let row = order_row("archived", "success", ts(1_700_000_000));
    let mut queue = FetchQueue::default();
    assert!(super::cdc::map_order_actions(&h.ctx, &row, &[], &mut queue, true).is_empty());
    assert!(queue.items.is_empty());
    let live = super::cdc::map_order_actions(&h.ctx, &row, &[], &mut queue, false);
    assert!(live.iter().any(|a| matches!(a, RelayAction::SetCursor(c) if c.name == rengine_types::relay::COMPACTION_ERROR)));
    let mut changed = entry("archived", "fill", BASE, TX_FILL, 100);
    changed.updated_at = ts(1_700_200_000);
    let actions = super::cdc::map_order_actions(&h.ctx, &row, &[changed], &mut queue, true);
    assert!(actions.iter().any(|a| matches!(a, RelayAction::OrderUpserted(order) if order.source_updated_at == ts(1_700_200_000).into())), "new entry is not silently discarded at bootstrap");
}

#[tokio::test]
async fn postgres_snapshot_paces_source_batches_on_durable_receipts() {
    use futures::FutureExt;
    let mut h = harness(
        FakeSource,
        vec![],
        Arc::new(rengine_types::SharedState::default()),
    );
    let actions = (0..4097)
        .map(|n| super::cursor_action(format!("fixture:{n}"), "seen"))
        .collect();
    let (ack, mut receipts) = tokio::sync::watch::channel(0_u64);
    let mut ticket = 0;
    let ctx = h.ctx.clone();
    let pending = super::postgres::emit_snapshot(&ctx, actions, &mut ticket, &mut receipts);
    tokio::pin!(pending);
    for (expected_ticket, expected_actions) in [(1, 2048), (2, 2048), (3, 1)] {
        assert!(
            pending.as_mut().now_or_never().is_none(),
            "producer waits for durable receipt"
        );
        let batch = h.drain();
        assert_eq!(batch.len(), expected_actions + 1);
        assert!(
            matches!(batch.last().unwrap(), RelayAction::SetCursor(c) if c.name == crate::kafka::ACK && c.value == expected_ticket.to_string())
        );
        assert!(pending.as_mut().now_or_never().is_none());
        assert!(
            h.drain().is_empty(),
            "next chunk must not reach crank before prior commit"
        );
        ack.send_replace(expected_ticket);
    }
    pending.await.unwrap();
}
