//! Tracker tests on fakes: a `RelaySource` backed by in-memory rows and a
//! `RelayChainReader` backed by canned evidence. No live Relay DB or RPC.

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
    recovery::{self, BALANCE_EVENT_CURSOR, CLAIM_CURSOR, ORDER_CURSOR},
    source::{
        BalanceEventRow, BalanceRow, ClaimRow, CurrencyRow, OrderCursor, OrderEntryRow, OrderRow,
        RelaySource, TxRefRow,
    },
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use parking_lot::{Mutex, RwLock};
use rengine_config::RelayConfig;
use rengine_types::{
    relay::{
        Address, Amount, AssetId, AssetRegistry, AssetRow, BalanceCheckpoint, Certainty, ChainId,
        ChainPoint, Claim, ClaimStatus, CoverageScope, Cursor, DiscoverySource, Execution,
        ExecutionFee, ExecutionId, ExecutionStatus, Finality, GapKind, HoldingKey, LedgerSemantics,
        LegRole, MetadataSource, Movement, MovementId, MovementKind, MovementSource,
        ObservationSource, OrderLeg, OrderLink, RawUnits, RelayAction, RelayEvent, RequestIdSource,
        ReservationLifecycle, TxId, VmKind, WalletAddress, WalletKey, SOLANA_CHAIN_ID,
    },
    Action, State, Timestamp,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    slice,
    sync::Arc,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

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
database_url = "postgres://ro@localhost/relay"
internal_accounts = ["{SOLVER}"]
order_lookback = "24h"
recovery_overlap = "2h"
sql_page_size = 100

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
struct FakeSource {
    orders: Vec<OrderRow>,
    entries: Vec<OrderEntryRow>,
    events: Vec<BalanceEventRow>,
    balances: Vec<BalanceRow>,
    claims: Vec<ClaimRow>,
    late_events: Arc<Mutex<Vec<BalanceEventRow>>>,
    late_orders: Arc<Mutex<Vec<OrderRow>>>,
    late_claims: Arc<Mutex<Vec<ClaimRow>>>,
    fail: bool,
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl RelaySource for FakeSource {
    async fn load_currencies(&self, _include_swap: bool) -> Result<Vec<CurrencyRow>> {
        Ok(Vec::new())
    }

    async fn orders_updated_since(
        &self,
        cursor: &OrderCursor,
        chain_ids: &[i64],
        limit: i64,
    ) -> Result<Vec<OrderRow>> {
        self.calls.lock().push("orders".into());
        if self.fail {
            bail!("connection reset");
        }
        let mut rows: Vec<OrderRow> = self
            .orders
            .iter()
            .chain(self.late_orders.lock().iter())
            .filter(|row| {
                (row.updated_at, row.request_id.as_str())
                    > (cursor.updated_at, cursor.request_id.as_str())
            })
            .filter(|row| {
                row.origin_chain_id.is_some_and(|c| chain_ids.contains(&c))
                    || row
                        .destination_chain_id
                        .is_some_and(|c| chain_ids.contains(&c))
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            (a.updated_at, a.request_id.as_str()).cmp(&(b.updated_at, b.request_id.as_str()))
        });
        rows.truncate(usize::try_from(limit).unwrap());
        Ok(rows)
    }

    async fn order_entries(&self, request_ids: &[String]) -> Result<Vec<OrderEntryRow>> {
        Ok(self
            .entries
            .iter()
            .filter(|entry| request_ids.contains(&entry.request_id))
            .cloned()
            .collect())
    }

    async fn balance_events_after(
        &self,
        after_id: i64,
        wallets: &[Vec<u8>],
        limit: i64,
    ) -> Result<Vec<BalanceEventRow>> {
        self.calls.lock().push("balance_events".into());
        let mut rows: Vec<BalanceEventRow> = self
            .events
            .iter()
            .chain(self.late_events.lock().iter())
            .filter(|row| row.id > after_id && wallets.contains(&row.wallet))
            .cloned()
            .collect();
        rows.sort_by_key(|row| row.id);
        rows.truncate(usize::try_from(limit).unwrap());
        Ok(rows)
    }

    async fn balances_for(&self, wallets: &[Vec<u8>]) -> Result<Vec<BalanceRow>> {
        Ok(self
            .balances
            .iter()
            .filter(|row| wallets.contains(&row.wallet))
            .cloned()
            .collect())
    }

    async fn app_fee_claims_for(
        &self,
        wallets_lowercase: &[String],
        updated_after: Option<DateTime<Utc>>,
    ) -> Result<Vec<ClaimRow>> {
        let mut rows: Vec<ClaimRow> = self
            .claims
            .iter()
            .chain(self.late_claims.lock().iter())
            .filter(|row| wallets_lowercase.contains(&row.wallet))
            .filter(|row| updated_after.is_none_or(|after| row.updated_at > after))
            .cloned()
            .collect();
        rows.sort_by(|a, b| (a.updated_at, &a.claim_id).cmp(&(b.updated_at, &b.claim_id)));
        Ok(rows)
    }
}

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
    rx: UnboundedReceiver<Vec<Action>>,
    state: Arc<RwLock<State>>,
}

fn harness(source: FakeSource, chains: Vec<FakeChain>, state: Arc<RwLock<State>>) -> Harness {
    let config = config();
    let registry = registry(&config);
    let (tx, rx) = unbounded_channel();
    let chains: BTreeMap<ChainId, Arc<dyn RelayChainReader>> = chains
        .into_iter()
        .map(|chain| (chain.chain_id, Arc::new(chain) as Arc<dyn RelayChainReader>))
        .collect();
    let ctx = Arc::new(TrackerCtx::new(RelayTrackerDeps {
        config,
        source: Arc::new(source),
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
        let mut state = self.state.write();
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
    assert_eq!(gap.scope, CoverageScope::Source("relay_sql".into()));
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
    let state = Arc::new(RwLock::new(State::default()));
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
    assert!(gap_list.contains(&(&CoverageScope::Source("evm:base".into()), &GapKind::Other)));
    assert!(gap_list.contains(&(
        &CoverageScope::Source("solana:solana".into()),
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
async fn order_tick_emits_orders_fetches_executions_and_survives_restart() {
    let recent = Utc::now() - ChronoDuration::hours(1);
    let cfg = config();
    let registry = registry(&cfg);
    let deposit = TxId::evm(TX_DEPOSIT).unwrap();
    let fill = TxId::evm(TX_FILL).unwrap();
    let usdc_arb = AssetId::token(ARBITRUM, evm(USDC_ARB));
    let usdc_base = AssetId::token(BASE, evm(USDC_BASE));
    let arbitrum = FakeChain::new(ARBITRUM, VmKind::Evm, 250_000_500).with_execution(evidence(
        &registry,
        ARBITRUM,
        &deposit,
        250_000_000,
        ExecutionStatus::Success,
        vec![(
            MovementSource::EvmLog { log_index: 3 },
            usdc_arb.clone(),
            "100000000",
            false,
        )],
    ));
    let base = FakeChain::new(BASE, VmKind::Evm, 30_000_500).with_execution(evidence(
        &registry,
        BASE,
        &fill,
        30_000_000,
        ExecutionStatus::Success,
        vec![
            (
                MovementSource::EvmLog { log_index: 1 },
                usdc_base.clone(),
                "99900000",
                true,
            ),
            (
                MovementSource::EvmGasFee,
                AssetId::native(BASE),
                "21000000000000",
                true,
            ),
        ],
    ));
    let source = FakeSource {
        orders: vec![
            order_row("req-1", "success", recent),
            order_row("req-2", "success", recent + ChronoDuration::seconds(1)),
        ],
        entries: vec![entry("req-1", "fill", BASE, TX_FILL, 30_000_000)],
        ..FakeSource::default()
    };
    let state = Arc::new(RwLock::new(State::default()));
    let mut h = harness(source, vec![arbitrum, base], state.clone());

    let mut poller = OrderPoller::new(h.ctx.clone());
    poller.tick().await;
    let (actions, _) = h.crank();

    let orders = actions
        .iter()
        .filter_map(|a| match a {
            RelayAction::OrderUpserted(order) => Some(&order.request_id),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(orders.len(), 2);
    let observed: Vec<&Execution> = actions
        .iter()
        .filter_map(|a| match a {
            RelayAction::ExecutionObserved { execution, .. } => Some(execution),
            _ => None,
        })
        .collect();
    assert_eq!(
        observed.len(),
        2,
        "one fetch per distinct tx, not per order"
    );
    for execution in &observed {
        assert!(execution
            .discovered_via
            .contains(&DiscoverySource::RelayOrder));
        assert_eq!(
            execution.order_refs,
            BTreeSet::from(["req-1".into(), "req-2".into()]),
            "both orders referencing the tx are linked"
        );
    }
    let fill_exec = observed.iter().find(|e| e.id.chain_id == BASE).unwrap();
    assert_eq!(fill_exec.roles, BTreeSet::from([LegRole::Fill]));

    let expected_cursor = recovery::format_order_cursor(&OrderCursor {
        updated_at: recent + ChronoDuration::seconds(1),
        request_id: "req-2".to_string(),
    });
    assert_eq!(poller.cursor().request_id, "req-2");
    {
        let relay = &state.read().relay;
        assert_eq!(relay.orders.len(), 2);
        assert_eq!(relay.executions.len(), 2);
        assert_eq!(relay.movements.len(), 3);
        assert_eq!(
            relay.cursor(ORDER_CURSOR).unwrap().value,
            expected_cursor.as_str()
        );
        let fill_movement = relay
            .movements
            .values()
            .find(|m| m.asset == usdc_base)
            .unwrap();
        assert_eq!(fill_movement.delta.to_string(), "-99.900000");
    }
    assert!(poller.queue().is_empty());

    // Second tick: cursor is past every row, nothing new is emitted.
    poller.tick().await;
    assert!(h.drain().is_empty());

    // Restart: a fresh poller plans from the persisted cursor minus the
    // overlap, re-reads the same rows, and the state does not grow.
    let mut restarted = OrderPoller::new(h.ctx.clone());
    assert!(
        restarted.cursor().updated_at < recent,
        "overlap rewinds behind the rows"
    );
    restarted.tick().await;
    let (actions, _) = h.crank();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, RelayAction::SetCursor(c) if c.name == ORDER_CURSOR)),
        "overlap re-reads the orders and advances through the unchanged rows"
    );
    let relay = &state.read().relay;
    assert_eq!(relay.orders.len(), 2);
    assert_eq!(relay.executions.len(), 2);
    assert_eq!(relay.movements.len(), 3);
    assert_eq!(
        relay
            .executions
            .values()
            .filter(|e| e.roles.contains(&LegRole::Unlinked))
            .count(),
        0
    );
}

#[tokio::test]
async fn order_tick_reports_sql_errors_and_unknown_executions_as_gaps() {
    let recent = Utc::now() - ChronoDuration::hours(1);
    let state = Arc::new(RwLock::new(State::default()));
    // Chain without the referenced transactions.
    let mut h = harness(
        FakeSource {
            orders: vec![order_row("req-late", "pending", recent)],
            ..FakeSource::default()
        },
        vec![
            FakeChain::new(ARBITRUM, VmKind::Evm, 1),
            FakeChain::new(BASE, VmKind::Evm, 1),
        ],
        state.clone(),
    );
    let mut poller = OrderPoller::new(h.ctx.clone());
    poller.tick().await;
    let (actions, _) = h.crank();
    let late: Vec<_> = gaps(&actions)
        .into_iter()
        .filter(|(_, kind)| **kind == GapKind::LateCommit)
        .collect();
    assert_eq!(late.len(), 2, "{actions:?}");
    assert_eq!(poller.queue().len(), 2, "kept for retry");
    assert!(state.read().relay.executions.is_empty());

    // SQL failure: one RpcError gap on the source scope, cursor unchanged.
    let mut failing = harness(
        FakeSource {
            fail: true,
            ..FakeSource::default()
        },
        vec![],
        Arc::new(RwLock::new(State::default())),
    );
    let mut poller = OrderPoller::new(failing.ctx.clone());
    let before = poller.cursor().clone();
    poller.tick().await;
    let actions = failing.drain();
    assert_eq!(
        gaps(&actions),
        vec![(
            &CoverageScope::Source("relay_sql".into()),
            &GapKind::RpcError
        )]
    );
    assert_eq!(poller.cursor(), &before);
}

#[tokio::test]
async fn ledger_tick_emits_internal_ledger_claims_and_payouts_idempotently() {
    let cfg = config();
    let registry = registry(&cfg);
    let payout = TxId::evm(TX_PAYOUT).unwrap();
    let base = FakeChain::new(BASE, VmKind::Evm, 30_001_000).with_execution(evidence(
        &registry,
        BASE,
        &payout,
        30_000_900,
        ExecutionStatus::Success,
        vec![(
            MovementSource::EvmLog { log_index: 0 },
            AssetId::token(BASE, evm(USDC_BASE)),
            "1500000",
            true,
        )],
    ));
    let usdc = evm(USDC_ARB).to_bytes();
    let source = FakeSource {
        events: vec![
            balance_event(
                1,
                ARBITRUM,
                usdc.clone(),
                "-2500000",
                "set-pending-amount",
                None,
                Some("req-p"),
            ),
            balance_event(
                2,
                ARBITRUM,
                usdc.clone(),
                "2500000",
                "unset-pending-amount",
                None,
                Some("req-p"),
            ),
            balance_event(
                3,
                ARBITRUM,
                evm(UNKNOWN_TOKEN).to_bytes(),
                "5",
                "pay-fees",
                Some("req-u"),
                None,
            ),
            balance_event(
                4,
                BASE,
                evm(USDC_BASE).to_bytes(),
                "1500000",
                "pay-fees",
                Some("req-f"),
                None,
            ),
        ],
        balances: vec![BalanceRow {
            chain_id: i64::try_from(BASE).unwrap(),
            wallet: evm(SOLVER).to_bytes(),
            currency: evm(USDC_BASE).to_bytes(),
            amount: "1500000".to_string(),
            updated_at: ts(1),
        }],
        claims: vec![claim_row(
            "claim-1",
            "confirmed",
            Some(TX_PAYOUT),
            ts(1_700_000_500),
        )],
        ..FakeSource::default()
    };
    let state = Arc::new(RwLock::new(State::default()));
    let mut h = harness(source, vec![base], state.clone());

    let mut poller = LedgerPoller::new(h.ctx.clone());
    poller.tick().await;
    let (actions, _) = h.crank();
    assert_eq!(poller.after_id(), 4);
    let gap_list = gaps(&actions);
    assert!(gap_list.contains(&(
        &CoverageScope::Asset(AssetId::token(ARBITRUM, evm(UNKNOWN_TOKEN))),
        &GapKind::UnsupportedAsset
    )));
    {
        let relay = &state.read().relay;
        assert_eq!(
            relay.internal.events.len(),
            3,
            "unsupported row skipped, not zeroed"
        );
        let reservation = &relay.internal.reservations["req-p"];
        assert_eq!(reservation.lifecycle, ReservationLifecycle::Released);
        assert_eq!(relay.internal.baselines.len(), 1);
        let claim = &relay.internal.claims["claim-1"];
        assert_eq!(claim.amount.to_string(), "1.500000");
        assert_eq!(relay.executions.len(), 1, "payout fetched via RelayClaim");
        let execution = relay.executions.values().next().unwrap();
        assert!(execution
            .discovered_via
            .contains(&DiscoverySource::RelayClaim));
        assert!(execution.roles.contains(&LegRole::ClaimPayout));
        assert_eq!(relay.cursor(BALANCE_EVENT_CURSOR).unwrap().value, "4");
        assert_eq!(
            relay.cursor(CLAIM_CURSOR).unwrap().value,
            recovery::format_timestamp_cursor(ts(1_700_000_500)).as_str()
        );
    }

    // Second tick sees nothing new: baselines re-read but unchanged.
    poller.tick().await;
    let (_, events) = h.crank();
    assert!(
        events
            .iter()
            .all(|e| !matches!(e, RelayEvent::InternalEvent(_) | RelayEvent::Claim(_))),
        "{events:?}"
    );

    // Restart with the persisted cursors: overlap re-reads everything, the
    // state stays identical.
    let mut restarted = LedgerPoller::new(h.ctx.clone());
    assert_eq!(restarted.after_id(), 0, "id overlap saturates at zero");
    restarted.tick().await;
    h.crank();
    let relay = &state.read().relay;
    assert_eq!(relay.internal.events.len(), 3);
    assert_eq!(relay.internal.claims.len(), 1);
    assert_eq!(relay.executions.len(), 1);
    assert_eq!(relay.movements.len(), 1);
    assert!(
        relay.internal.claims["claim-1"].payout_execution.is_some(),
        "claim re-upsert links the now-known payout execution"
    );
}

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
    let state = Arc::new(RwLock::new(State::default()));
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
    let state = Arc::new(RwLock::new(State::default()));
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
        let relay = &mut state.write().relay;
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
    let state = Arc::new(RwLock::new(State::default()));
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
    let state = Arc::new(RwLock::new(State::default()));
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

fn observed_executions(actions: &[RelayAction]) -> Vec<&Execution> {
    actions
        .iter()
        .filter_map(|action| match action {
            RelayAction::ExecutionObserved { execution, .. } => Some(execution),
            _ => None,
        })
        .collect()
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
    let state = Arc::new(RwLock::new(State::default()));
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
async fn order_poller_seeds_its_queue_from_restored_legs_without_final_evidence() {
    let cfg = config();
    let registry = registry(&cfg);
    let deposit = TxId::evm(TX_DEPOSIT).unwrap();
    let fill = TxId::evm(TX_FILL).unwrap();
    let refund = TxId::evm(TX_REFUND).unwrap();
    let state = Arc::new(RwLock::new(State::default()));
    {
        let relay = &mut state.write().relay;
        relay.restore_event(RelayEvent::Order(restored_order(
            "req-restored",
            vec![
                // Final in the state: nothing to fetch.
                leg(LegRole::Deposit, ARBITRUM, &deposit),
                // Never fetched before the restart.
                leg(LegRole::Fill, BASE, &fill),
                // Reorged: not final, fetched again.
                leg(LegRole::Refund, ARBITRUM, &refund),
                // Untracked chain: not ours to verify.
                leg(LegRole::Fill, 1, &fill),
            ],
        )));
        relay.restore_event(RelayEvent::Execution(
            evidence(
                &registry,
                ARBITRUM,
                &deposit,
                250_000_000,
                ExecutionStatus::Success,
                vec![],
            )
            .execution,
        ));
        let mut reorged = evidence(
            &registry,
            ARBITRUM,
            &refund,
            250_000_010,
            ExecutionStatus::Success,
            vec![],
        )
        .execution;
        reorged.finality = Finality::Reorged;
        relay.restore_event(RelayEvent::Execution(reorged));
        // Order cursor at "now": the SQL source has nothing new to page.
        relay.restore_event(RelayEvent::Cursor(Cursor {
            name: ORDER_CURSOR.into(),
            value: recovery::format_order_cursor(&OrderCursor {
                updated_at: Utc::now(),
                request_id: String::new(),
            })
            .into(),
            updated_at: now(),
        }));
    }
    let base = FakeChain::new(BASE, VmKind::Evm, 30_000_500).with_execution(evidence(
        &registry,
        BASE,
        &fill,
        30_000_000,
        ExecutionStatus::Success,
        vec![],
    ));
    // Knows neither the deposit (must not be asked) nor the refund.
    let arbitrum = FakeChain::new(ARBITRUM, VmKind::Evm, 250_000_500);
    let arbitrum_log = arbitrum.fetch_log();
    let mut h = harness(FakeSource::default(), vec![arbitrum, base], state.clone());

    let mut poller = OrderPoller::new(h.ctx.clone());
    assert_eq!(
        poller.queue().len(),
        2,
        "fill (unknown) and refund (reorged) re-queued; final deposit and untracked chain skipped"
    );
    poller.tick().await;
    let (actions, _) = h.crank();
    let observed = observed_executions(&actions);
    assert_eq!(observed.len(), 1, "{actions:?}");
    let fill_execution = observed[0];
    assert_eq!(
        fill_execution.id,
        ExecutionId {
            chain_id: BASE,
            tx: fill.clone()
        }
    );
    assert!(fill_execution
        .discovered_via
        .contains(&DiscoverySource::RelayOrder));
    assert_eq!(fill_execution.roles, BTreeSet::from([LegRole::Fill]));
    assert_eq!(
        fill_execution.order_refs,
        BTreeSet::from(["req-restored".into()])
    );
    assert_eq!(
        arbitrum_log.lock().as_slice(),
        slice::from_ref(&refund),
        "the reorged refund is re-fetched, the final deposit is not"
    );
    let refund_id = ExecutionId {
        chain_id: ARBITRUM,
        tx: refund,
    };
    assert!(
        gaps(&actions).contains(&(&CoverageScope::Execution(refund_id), &GapKind::LateCommit)),
        "{actions:?}"
    );
    assert_eq!(poller.queue().len(), 1, "unknown refund kept for retry");
    let relay = &state.read().relay;
    assert_eq!(relay.executions.len(), 3);
    assert_eq!(
        relay.executions[&fill_execution.id].finality,
        Finality::Final
    );
}

#[tokio::test]
async fn ledger_poller_seeds_its_queue_from_restored_claims_without_payout() {
    let cfg = config();
    let registry = registry(&cfg);
    let payout = TxId::evm(TX_PAYOUT).unwrap();
    let linked_tx = TxId::evm(TX_FILL).unwrap();
    let usdc_base = AssetId::token(BASE, evm(USDC_BASE));
    let claim = |claim_id: &str, tx: Option<&TxId>, payout_execution: Option<ExecutionId>| Claim {
        claim_id: claim_id.into(),
        wallet: evm(SOLVER),
        recipient: evm(USER),
        asset: usdc_base.clone(),
        amount: amount(&registry, &usdc_base, "1500000"),
        tx: tx.cloned(),
        status: ClaimStatus::Confirmed,
        created_at: now(),
        source_updated_at: now(),
        payout_execution,
    };
    let state = Arc::new(RwLock::new(State::default()));
    {
        let relay = &mut state.write().relay;
        relay.restore_event(RelayEvent::Claim(claim(
            "claim-unpaid",
            Some(&payout),
            None,
        )));
        relay.restore_event(RelayEvent::Claim(claim(
            "claim-linked",
            Some(&linked_tx),
            Some(ExecutionId {
                chain_id: BASE,
                tx: linked_tx.clone(),
            }),
        )));
        relay.restore_event(RelayEvent::Claim(claim("claim-pending", None, None)));
    }
    let base = FakeChain::new(BASE, VmKind::Evm, 30_001_000).with_execution(evidence(
        &registry,
        BASE,
        &payout,
        30_000_900,
        ExecutionStatus::Success,
        vec![],
    ));
    let log = base.fetch_log();
    let mut h = harness(FakeSource::default(), vec![base], state.clone());

    let mut poller = LedgerPoller::new(h.ctx.clone());
    assert_eq!(
        poller.queue().len(),
        1,
        "only the claim with a payout tx and no observed payout"
    );
    poller.tick().await;
    h.crank();
    assert_eq!(log.lock().as_slice(), slice::from_ref(&payout));
    assert!(poller.queue().is_empty());
    let relay = &state.read().relay;
    let payout_id = ExecutionId {
        chain_id: BASE,
        tx: payout,
    };
    let execution = &relay.executions[&payout_id];
    assert!(execution
        .discovered_via
        .contains(&DiscoverySource::RelayClaim));
    assert!(execution.roles.contains(&LegRole::ClaimPayout));
    assert_eq!(
        relay.internal.claims["claim-unpaid"].payout_execution,
        Some(payout_id),
        "the restored claim is back-linked once its payout is observed"
    );
}

#[tokio::test]
async fn finality_poller_rotates_through_a_backlog_larger_than_its_batch() {
    let cfg = config();
    let registry = registry(&cfg);
    let txs: Vec<TxId> = (1..=5).map(numbered_tx).collect();
    let mut base = FakeChain::new(BASE, VmKind::Evm, 30_000_500);
    let state = Arc::new(RwLock::new(State::default()));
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
        state.write().relay.apply(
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
    let state = Arc::new(RwLock::new(State::default()));
    {
        let relay = &mut state.write().relay;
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

#[tokio::test]
async fn historical_sweeps_recover_late_commits_without_restart_or_cursor_regression() {
    let source = FakeSource {
        events: vec![balance_event(
            5000,
            BASE,
            evm(USDC_BASE).to_bytes(),
            "1",
            "pay-fees",
            None,
            None,
        )],
        orders: vec![order_row(
            "new",
            "success",
            Utc::now() - ChronoDuration::seconds(1),
        )],
        claims: vec![claim_row("new", "pending", None, Utc::now())],
        ..FakeSource::default()
    };
    let late_events = source.late_events.clone();
    let late_orders = source.late_orders.clone();
    let late_claims = source.late_claims.clone();
    let state = Arc::new(RwLock::new(State::default()));
    let mut h = harness(source, vec![], state.clone());
    let mut ledger = LedgerPoller::new(h.ctx.clone());
    let mut orders = OrderPoller::new(h.ctx.clone());
    ledger.tick().await;
    orders.tick().await;
    h.crank();
    let order_cursor = orders.cursor().clone();
    assert_eq!(ledger.after_id(), 5000);

    // Commits appear *after* both normal cursors passed them, well outside
    // the configured restart overlap but inside the sweep lookback.
    late_events.lock().push(balance_event(
        10,
        BASE,
        evm(USDC_BASE).to_bytes(),
        "2",
        "pay-fees",
        None,
        None,
    ));
    late_orders.lock().push(order_row(
        "late",
        "success",
        Utc::now() - ChronoDuration::hours(10),
    ));
    late_claims.lock().push(claim_row(
        "late",
        "pending",
        None,
        Utc::now() - ChronoDuration::days(10),
    ));
    ledger.tick().await;
    orders.tick().await;
    h.crank();
    assert_eq!(ledger.after_id(), 5000);
    assert_eq!(orders.cursor(), &order_cursor);
    let relay = &state.read().relay;
    assert!(relay.internal.events.contains_key(&10));
    assert!(relay.orders.contains_key("late"));
    assert!(relay.internal.claims.contains_key("late"));
}

#[tokio::test]
async fn late_commit_behind_a_sweep_is_found_on_the_next_bounded_pass() {
    let source = FakeSource {
        events: (1..=205)
            .map(|id| {
                balance_event(
                    id * 10,
                    BASE,
                    evm(USDC_BASE).to_bytes(),
                    "1",
                    "pay-fees",
                    None,
                    None,
                )
            })
            .collect(),
        ..FakeSource::default()
    };
    let late = source.late_events.clone();
    let state = Arc::new(RwLock::new(State::default()));
    let mut h = harness(source, vec![], state.clone());
    let mut ledger = LedgerPoller::new(h.ctx.clone());
    ledger.tick().await;
    h.crank();
    late.lock().push(balance_event(
        1,
        BASE,
        evm(USDC_BASE).to_bytes(),
        "2",
        "pay-fees",
        None,
        None,
    ));
    for _ in 0..3 {
        ledger.tick().await;
        h.crank();
    }
    assert!(state.read().relay.internal.events.contains_key(&1));
    assert_eq!(ledger.after_id(), 2050);
}
