//! Typed per-struct Relay tables: `relay_records` fans every `RelayEvent`
//! out into the generic `relay_event` row plus one typed `relay_*` row per
//! struct it carries; the container test proves each table exists after the
//! migrations, accepts its row, and hands it back unchanged.
//!
//! The container test is gated behind `RELAY_CLICKHOUSE_TESTS=1` exactly
//! like `relay_event_clickhouse.rs` (docker and
//! `clickhouse/clickhouse-server:25.8-alpine`):
//!
//! ```sh
//! RELAY_CLICKHOUSE_TESTS=1 cargo test -p rengine-db --test relay_tables_clickhouse
//! ```

use anyhow::{bail, Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use rengine_config::ClickHouseConfig;
use rengine_db::Db;
use rengine_types::{
    db::{
        relay_records, Record, RelayCheckpointDb, RelayExecutionDb, RelayExposureDb,
        RelayLiquidityLegDb, RelayMovementDb, RelayOrderDb, RelayOrderLegDb, RelayReconciliationDb,
    },
    relay::{
        liquidity::{
            Command, EntryRole, JournalRecord, Leg, Operation, OperationKind, Target,
            TargetSnapshot,
        },
        Address, Amount, AssetId, AssetMetaAction, BalanceCheckpoint, Certainty, ChainPoint, Claim,
        ClaimStatus, CoverageGap, CoverageScope, Cursor, DiscoverySource, EvidenceGap, Execution,
        ExecutionFee, ExecutionId, ExecutionStatus, Finality, GapKind, HoldingKey, InternalBalance,
        InternalEvent, LedgerSemantics, LegRole, Movement, MovementId, MovementKind,
        MovementSource, ObservationSource, OrderLeg, OrderLink, RawUnits, Reconciliation,
        ReconciliationStatus, RelayEvent, RequestIdSource, TrackedWallet, TxId,
    },
    Timestamp,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    time::{Duration, Instant},
};
use testcontainers::{core::IntoContainerPort, runners::AsyncRunner, GenericImage, ImageExt};
use tokio::time::sleep;

const IMAGE: &str = "clickhouse/clickhouse-server";
const TAG: &str = "25.8-alpine";
const HTTP_PORT: u16 = 8123;
const READY_TIMEOUT: Duration = Duration::from_secs(90);
const GATE_ENV: &str = "RELAY_CLICKHOUSE_TESTS";
const USER: &str = "user";
const PASSWORD: &str = "password";
const DATABASE: &str = "rengine";

const BASE: u64 = 8453;
const WALLET: &str = "0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2";
const USER_WALLET: &str = "0x1111111111111111111111111111111111111111";
const USDC_BASE: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
const TX_A: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";
const TX_B: &str = "0x00000000000000000000000000000000000000000000000000000000000000bb";
const REQUEST: &str = "0xreq";

fn recorded_at() -> DateTime<Utc> {
    Utc.timestamp_opt(1_700_000_000, 123_456_789).unwrap()
}

fn ts(secs: i64) -> Timestamp {
    Utc.timestamp_opt(secs, 5).unwrap().into()
}

/// Exact amount from raw base units; a leading `-` negates (raw units
/// themselves are unsigned).
fn amount(raw: &str, decimals: u8) -> Amount {
    let magnitude = raw.trim_start_matches('-');
    let value = Amount::from_raw(&RawUnits::parse(magnitude).unwrap(), decimals).unwrap();
    if raw.starts_with('-') {
        value.checked_neg().unwrap()
    } else {
        value
    }
}

fn exposure_snapshots() -> Vec<RelayExposureDb> {
    use rengine_types::relay::{
        exposure::{AssetExposure, TradeExposure},
        ExposureView,
    };
    let asset = usdc();
    let net = amount("-79228162514264337593543950335", 28);
    let view = ExposureView {
        reset: None,
        complete: false,
        stale_chains: vec![1],
        expires_at: Some(ts(1_700_000_090)),
        assets: vec![AssetExposure {
            asset: asset.clone(),
            net,
        }],
        holdings: vec![TradeExposure {
            key: HoldingKey {
                asset,
                wallet: wallet(),
            },
            net,
        }],
    };
    let populated = RelayExposureDb::from_result(Ok(view), recorded_at());
    let empty = RelayExposureDb::from_result(
        Ok(ExposureView {
            reset: None,
            complete: false,
            stale_chains: vec![1, BASE],
            expires_at: None,
            assets: vec![],
            holdings: vec![],
        }),
        recorded_at() + chrono::Duration::seconds(5),
    );
    let failed = RelayExposureDb::from_result(
        Err(anyhow::anyhow!("exposure arithmetic failed")),
        recorded_at() + chrono::Duration::seconds(10),
    );
    vec![populated, empty, failed]
}

#[test]
fn exposure_snapshots_keep_exact_amounts_and_empty_or_failed_views() {
    let snapshots = exposure_snapshots();
    assert_eq!(
        snapshots[0].assets[0].net.to_string(),
        "-7.9228162514264337593543950335"
    );
    assert_eq!(snapshots[0].holdings[0].net, snapshots[0].assets[0].net);
    assert!(snapshots[1].assets.is_empty() && snapshots[1].holdings.is_empty());
    assert_eq!(snapshots[1].stale_chains, vec![1, BASE]);
    assert!(!snapshots[2].complete && snapshots[2].assets.is_empty());
    assert_eq!(snapshots[2].error, "exposure arithmetic failed");
}

fn wallet() -> Address {
    Address::evm(WALLET).unwrap()
}

fn usdc() -> AssetId {
    AssetId::token(BASE, Address::evm(USDC_BASE).unwrap())
}

fn holding() -> HoldingKey {
    HoldingKey {
        wallet: wallet(),
        asset: usdc(),
    }
}

fn checkpoint(block: u64, balance: &str) -> BalanceCheckpoint {
    BalanceCheckpoint {
        key: holding(),
        balance: amount(balance, 6),
        at: ChainPoint {
            number: block,
            pinned: true,
            hash: Some("0xblock".into()),
        },
        observed_at: ts(1_700_000_001),
        source: ObservationSource::EvmMulticall,
    }
}

fn execution() -> Execution {
    Execution {
        id: ExecutionId {
            chain_id: BASE,
            tx: TxId::evm(TX_A).unwrap(),
        },
        block: 100,
        block_hash: Some("0xblock".into()),
        timestamp: Some(ts(1_700_000_002)),
        status: ExecutionStatus::Success,
        fee: Some(ExecutionFee {
            payer: wallet(),
            asset: AssetId::native(BASE),
            amount: amount("21000000000000", 18),
        }),
        fee_included_in_movements: false,
        finality: Finality::Pending { confirmations: 3 },
        order_refs: BTreeSet::from([REQUEST.into()]),
        roles: BTreeSet::from([LegRole::Fill]),
        discovered_via: BTreeSet::from([DiscoverySource::RelayOrder, DiscoverySource::LogScan]),
        gaps: BTreeSet::from([EvidenceGap::UnsupportedProtocol {
            detail: "weird".into(),
        }]),
    }
}

fn movement() -> Movement {
    Movement {
        id: MovementId {
            execution: ExecutionId {
                chain_id: BASE,
                tx: TxId::evm(TX_A).unwrap(),
            },
            source: MovementSource::EvmLog { log_index: 7 },
            wallet: wallet(),
        },
        wallet: wallet(),
        asset: usdc(),
        delta: amount("-1500000", 6),
        kind: MovementKind::Transfer,
        counterparty: Some(Address::evm(USER_WALLET).unwrap()),
        block: 100,
        pre_baseline: false,
    }
}

fn order() -> OrderLink {
    OrderLink {
        request_id: REQUEST.into(),
        status: "success".into(),
        origin_chain_id: Some(1),
        destination_chain_id: Some(BASE),
        user: Some(Address::evm(USER_WALLET).unwrap()),
        recipient: Some(Address::evm(USER_WALLET).unwrap()),
        sponsor: None,
        legs: vec![
            OrderLeg {
                role: LegRole::Deposit,
                chain_id: 1,
                tx: TxId::evm(TX_B).unwrap(),
                block: Some(50),
                status: ExecutionStatus::Success,
            },
            OrderLeg {
                role: LegRole::Fill,
                chain_id: BASE,
                tx: TxId::evm(TX_A).unwrap(),
                block: None,
                status: ExecutionStatus::Unknown,
            },
        ],
        fail_reason: None,
        source_updated_at: ts(1_700_000_003),
    }
}

fn liquidity() -> JournalRecord {
    JournalRecord {
        sequence: 9,
        command: Command::Record {
            params: Operation {
                operation_id: "6f1a2b3c-0000-5000-8000-000000000001".into(),
                operation_kind: OperationKind::RequestHedge,
                source_id: REQUEST.into(),
                legs: vec![
                    Leg {
                        role: EntryRole::Principal,
                        asset: "usdc".into(),
                        chain_id: BASE,
                        amount: "-1500000".into(),
                        correction_of: None,
                        asset_decimals: Some(6),
                    },
                    Leg {
                        role: EntryRole::Fee,
                        asset: "usdc".into(),
                        chain_id: BASE,
                        amount: "1000".into(),
                        correction_of: Some(4),
                        asset_decimals: None,
                    },
                ],
            },
        },
    }
}

fn reconciliation() -> Reconciliation {
    Reconciliation {
        key: holding(),
        opening: checkpoint(90, "10000000"),
        observed: checkpoint(100, "8500000"),
        covered_movements: amount("-1500000", 6),
        movements_counted: 1,
        expected: amount("8500000", 6),
        difference: amount("0", 6),
        status: ReconciliationStatus::Unverifiable("trace unavailable".into()),
        caveats: vec!["gap".into()],
        computed_at: ts(1_700_000_004),
    }
}

/// One event of every kind, paired with the tables its typed rows land in.
fn fixture() -> Vec<(RelayEvent, Vec<&'static str>)> {
    vec![
        (
            RelayEvent::Liquidity(liquidity()),
            vec![
                "relay_liquidity",
                "relay_liquidity_leg",
                "relay_liquidity_leg",
            ],
        ),
        (
            RelayEvent::Liquidity(JournalRecord {
                sequence: 10,
                command: Command::Settle {
                    operation_id: "6f1a2b3c-0000-5000-8000-000000000001".into(),
                    amounts: vec!["-1499000".into(), "1000".into()],
                },
            }),
            vec!["relay_liquidity"],
        ),
        (
            RelayEvent::LiquidityTargets(TargetSnapshot {
                targets: vec![
                    Target {
                        asset: "usdc".into(),
                        chain_id: Some(BASE),
                        amount: "5000000000".into(),
                        source: "sheet".into(),
                    },
                    Target {
                        asset: "usdc".into(),
                        chain_id: None,
                        amount: "9000000000".into(),
                        source: "sheet".into(),
                    },
                ],
                observed_at: ts(1_700_000_005),
                expires_at: ts(1_700_000_905),
            }),
            vec!["relay_liquidity_target", "relay_liquidity_target"],
        ),
        (
            RelayEvent::Asset(AssetMetaAction {
                id: usdc(),
                decimals: 6,
                symbol: "USDC".into(),
                name: "USD Coin".into(),
            }),
            vec!["relay_asset"],
        ),
        (
            RelayEvent::Wallet(TrackedWallet {
                chain_id: BASE,
                wallet: wallet(),
                label: "solver".into(),
            }),
            vec!["relay_wallet"],
        ),
        (
            RelayEvent::Checkpoint(checkpoint(100, "8500000")),
            vec!["relay_checkpoint"],
        ),
        (RelayEvent::Execution(execution()), vec!["relay_execution"]),
        (RelayEvent::Movement(movement()), vec!["relay_movement"]),
        (
            RelayEvent::Order(order()),
            vec!["relay_order", "relay_order_leg", "relay_order_leg"],
        ),
        (
            RelayEvent::InternalEvent(InternalEvent {
                id: 42,
                key: holding(),
                delta: amount("-1000", 6),
                balance_after: amount("999000", 6),
                context: "set-pending-amount".into(),
                request_id: Some(REQUEST.into()),
                request_id_source: RequestIdSource::Column,
                created_at: ts(1_700_000_006),
                semantics: LedgerSemantics::Reservation,
                certainty: Certainty::Inferred,
            }),
            vec!["relay_internal_event"],
        ),
        (
            RelayEvent::InternalBaseline(InternalBalance {
                key: holding(),
                amount: amount("1000000", 6),
                read_at: ts(1_700_000_007),
            }),
            vec!["relay_internal_baseline"],
        ),
        (
            RelayEvent::Claim(Claim {
                claim_id: "claim-1".into(),
                wallet: wallet(),
                recipient: Address::evm(USER_WALLET).unwrap(),
                asset: usdc(),
                amount: amount("2000", 6),
                tx: Some(TxId::evm(TX_B).unwrap()),
                status: ClaimStatus::Other("processing".into()),
                created_at: ts(1_700_000_008),
                source_updated_at: ts(1_700_000_009),
                payout_execution: None,
            }),
            vec!["relay_claim"],
        ),
        (
            RelayEvent::Coverage(CoverageGap::new(
                CoverageScope::Holding(holding()),
                GapKind::MissingHistory { from: 10, to: 20 },
                "not read",
                ts(1_700_000_010),
            )),
            vec!["relay_coverage"],
        ),
        (
            RelayEvent::Reconciliation(reconciliation()),
            vec!["relay_reconciliation"],
        ),
        (
            RelayEvent::Cursor(Cursor {
                name: "relay:persistence".into(),
                value: "healthy".into(),
                updated_at: ts(1_700_000_011),
            }),
            vec!["relay_cursor"],
        ),
        (
            RelayEvent::MovementsInvalidated(ExecutionId {
                chain_id: BASE,
                tx: TxId::evm(TX_A).unwrap(),
            }),
            vec!["relay_invalidation"],
        ),
        (
            RelayEvent::CheckpointsInvalidated {
                chain_id: BASE,
                from_block: 99,
            },
            vec!["relay_invalidation"],
        ),
        (
            RelayEvent::CoverageResolved("gap-key".into()),
            vec!["relay_invalidation"],
        ),
    ]
}

fn typed(records: &[Record]) -> Vec<&Record> {
    records
        .iter()
        .filter(|r| !matches!(r, Record::RelayEvent(_)))
        .collect()
}

#[test]
fn every_event_yields_the_generic_row_plus_its_typed_rows() {
    for (event, tables) in fixture() {
        let records = relay_records(&event, recorded_at());
        assert!(
            matches!(records[0], Record::RelayEvent(ref r) if r.kind == event.kind()),
            "{event:?} first record is the generic row"
        );
        let kinds: Vec<&str> = typed(&records).iter().map(|r| r.kind()).collect();
        assert_eq!(kinds, tables, "{event:?}");
    }
}

#[test]
fn checkpoint_row_carries_the_exact_balance_and_chain_point() {
    let records = relay_records(
        &RelayEvent::Checkpoint(checkpoint(100, "8500000")),
        recorded_at(),
    );
    let Record::RelayCheckpoint(row) = typed(&records)[0] else {
        panic!("typed checkpoint row")
    };
    assert_eq!(row.balance, "8.500000");
    assert_eq!(row.block, 100);
    assert!(row.pinned);
    assert_eq!(row.block_hash, "0xblock");
    assert_eq!(row.source, "evm_multicall");
    assert_eq!(row.wallet, WALLET.to_lowercase());
    assert_eq!(row.asset, format!("{BASE}:{}", USDC_BASE.to_lowercase()));
    assert_eq!(row.observed_at, DateTime::<Utc>::from(ts(1_700_000_001)));
    let back: RelayEvent = serde_json::from_str(&row.payload_json).unwrap();
    assert_eq!(back, RelayEvent::Checkpoint(checkpoint(100, "8500000")));
}

#[test]
fn execution_row_flattens_enums_sets_and_fee() {
    let records = relay_records(&RelayEvent::Execution(execution()), recorded_at());
    let Record::RelayExecution(row) = typed(&records)[0] else {
        panic!("typed execution row")
    };
    assert_eq!(row.tx_id, TX_A);
    assert_eq!(row.status, "success");
    assert_eq!(row.finality, "pending");
    assert_eq!(row.confirmations, 3);
    assert_eq!(row.fee_asset, format!("{BASE}:native"));
    assert_eq!(row.fee_amount, "0.000021000000000000");
    assert_eq!(row.order_refs, vec![REQUEST.to_string()]);
    assert_eq!(row.roles, vec!["fill".to_string()]);
    assert_eq!(
        row.discovered_via,
        vec!["relay_order".to_string(), "log_scan".to_string()]
    );
    assert_eq!(row.gaps, vec!["unsupported_protocol".to_string()]);
    assert_eq!(
        row.timestamp,
        Some(DateTime::<Utc>::from(ts(1_700_000_002)))
    );
}

#[test]
fn order_rows_split_legs_out() {
    let records = relay_records(&RelayEvent::Order(order()), recorded_at());
    let rows = typed(&records);
    let Record::RelayOrder(order_row) = rows[0] else {
        panic!("order row")
    };
    assert_eq!(order_row.request_id, REQUEST);
    assert_eq!(order_row.legs, 2);
    assert_eq!(order_row.origin_chain_id, Some(1));
    assert_eq!(order_row.user, USER_WALLET);
    assert_eq!(order_row.sponsor, "");
    let Record::RelayOrderLeg(leg) = rows[2] else {
        panic!("leg row")
    };
    assert_eq!(leg.leg_index, 1);
    assert_eq!(leg.role, "fill");
    assert_eq!(leg.block, None);
    assert_eq!(leg.status, "unknown");
    assert_eq!(leg.order_status, "success");
    let back: OrderLeg = serde_json::from_str(&leg.payload_json).unwrap();
    assert_eq!(back, order().legs[1]);
}

#[test]
fn liquidity_rows_keep_raw_ledger_amounts() {
    let records = relay_records(&RelayEvent::Liquidity(liquidity()), recorded_at());
    let rows = typed(&records);
    let Record::RelayLiquidity(journal) = rows[0] else {
        panic!("journal row")
    };
    assert_eq!(journal.action, "record");
    assert_eq!(journal.operation_kind, "request_hedge");
    assert_eq!(journal.source_id, REQUEST);
    assert_eq!(journal.legs, 2);
    let Record::RelayLiquidityLeg(leg) = rows[2] else {
        panic!("leg row")
    };
    assert_eq!(leg.leg_index, 1);
    assert_eq!(leg.role, "fee");
    assert_eq!(leg.amount, "1000");
    assert_eq!(leg.correction_of, Some(4));
    assert_eq!(leg.asset_decimals, None);
}

#[test]
fn coverage_reconciliation_and_claim_rows_name_their_variants() {
    let records = relay_records(&fixture()[12].0, recorded_at());
    let Record::RelayCoverage(gap) = typed(&records)[0] else {
        panic!("coverage row")
    };
    assert_eq!(gap.scope_kind, "holding");
    assert_eq!(gap.scope, holding().to_string());
    assert_eq!(gap.kind, "missing_history");
    assert_eq!(gap.occurrences, 1);

    let records = relay_records(&RelayEvent::Reconciliation(reconciliation()), recorded_at());
    let Record::RelayReconciliation(rec) = typed(&records)[0] else {
        panic!("reconciliation row")
    };
    assert_eq!(rec.status, "unverifiable");
    assert_eq!(rec.status_reason, "trace unavailable");
    assert_eq!((rec.opening_block, rec.observed_block), (90, 100));
    assert_eq!(rec.difference, "0.000000");
    assert_eq!(rec.caveats, vec!["gap".to_string()]);

    let records = relay_records(&fixture()[11].0, recorded_at());
    let Record::RelayClaim(claim) = typed(&records)[0] else {
        panic!("claim row")
    };
    assert_eq!(claim.status, "processing");
    assert_eq!(claim.tx_id, TX_B);
    assert_eq!(claim.payout_execution, "");
}

async fn wait_until_ready(url: &str) -> Result<()> {
    let http = reqwest::Client::new();
    let started = Instant::now();
    let mut last_error = String::from("not attempted");
    while started.elapsed() < READY_TIMEOUT {
        let probe = http
            .get(format!("{url}/"))
            .query(&[("database", DATABASE), ("query", "SELECT 1")])
            .header("X-ClickHouse-User", USER)
            .header("X-ClickHouse-Key", PASSWORD)
            .send()
            .await;
        match probe {
            Ok(response) if response.status().is_success() => {
                if response.text().await.unwrap_or_default().trim() == "1" {
                    return Ok(());
                }
                last_error = "unexpected probe body".into();
            }
            Ok(response) => last_error = format!("status {}", response.status()),
            Err(err) => last_error = err.to_string(),
        }
        sleep(Duration::from_millis(500)).await;
    }
    bail!("clickhouse at {url} not ready after {READY_TIMEOUT:?}: {last_error}")
}

/// Inserts every fixture event through the production sink (migrations
/// included) and checks each typed table holds exactly the rows it should,
/// then reads a few tables back through a fresh client and compares them
/// with what was written.
///
/// Gated behind `RELAY_CLICKHOUSE_TESTS=1` (needs docker); skips otherwise.
#[tokio::test]
async fn typed_relay_rows_round_trip_through_clickhouse() -> Result<()> {
    if !env::var(GATE_ENV).is_ok_and(|value| value == "1") {
        eprintln!(
            "skipping typed_relay_rows_round_trip_through_clickhouse: \
             set {GATE_ENV}=1 to run it (needs docker and {IMAGE}:{TAG})"
        );
        return Ok(());
    }
    let container = GenericImage::new(IMAGE, TAG)
        .with_exposed_port(HTTP_PORT.tcp())
        .with_env_var("CLICKHOUSE_USER", USER)
        .with_env_var("CLICKHOUSE_PASSWORD", PASSWORD)
        .with_env_var("CLICKHOUSE_DB", DATABASE)
        .with_env_var("CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT", "1")
        .with_startup_timeout(READY_TIMEOUT)
        .start()
        .await
        .context("start clickhouse container (is docker reachable?)")?;
    let port = container.get_host_port_ipv4(HTTP_PORT.tcp()).await?;
    let url = format!("http://127.0.0.1:{port}");
    wait_until_ready(&url).await?;

    let config = ClickHouseConfig {
        url: url.clone(),
        db_name: DATABASE.to_string(),
        user: USER.to_string(),
        password: PASSWORD.to_string(),
        metrics_interval: Duration::from_secs(60),
        offload_interval: Duration::from_millis(100),
        save_public_trade: false,
        save_l2_book: false,
    };
    let mut db = Db::new(rengine_config::DbConfig {
        clickhouse: Some(config),
        ..rengine_config::DbConfig::default()
    })
    .await
    .context("local analytics + background exporter")?;

    let mut expected_rows: BTreeMap<&str, u64> = BTreeMap::new();
    let mut written = Vec::new();
    for (event, tables) in fixture() {
        *expected_rows.entry("relay_event").or_default() += 1;
        for table in tables {
            *expected_rows.entry(table).or_default() += 1;
        }
        written.extend(relay_records(&event, recorded_at()));
    }
    let snapshots = exposure_snapshots();
    expected_rows.insert("relay_exposure", snapshots.len() as u64);
    written.extend(snapshots.into_iter().map(Record::RelayExposure));
    db.record_analytics(written.clone()).await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if db.duckdb.analytics_status().await?.pending_rows == 0 {
                break Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    db.stop().await;

    let client = clickhouse::Client::default()
        .with_url(&url)
        .with_user(USER)
        .with_password(PASSWORD)
        .with_database(DATABASE);
    for (table, expected) in &expected_rows {
        let count: u64 = client
            .query(&format!("SELECT count() FROM {table}"))
            .fetch_one()
            .await
            .with_context(|| format!("count {table}"))?;
        assert_eq!(count, *expected, "{table} row count");
    }

    macro_rules! read_back {
        ($row:ty, $variant:ident, $table:literal, $order:literal) => {{
            let mut wanted: Vec<$row> = written
                .iter()
                .filter_map(|r| match r {
                    Record::$variant(v) => Some(v.clone()),
                    _ => None,
                })
                .collect();
            let mut read: Vec<$row> = client
                .query(concat!(
                    "SELECT ?fields FROM ",
                    $table,
                    " ORDER BY ",
                    $order
                ))
                .fetch_all()
                .await
                .context(concat!("read ", $table))?;
            let key = |r: &$row| serde_json::to_string(r).unwrap();
            wanted.sort_by_key(key);
            read.sort_by_key(key);
            assert_eq!(
                read, wanted,
                concat!($table, " rows round-trip byte for byte")
            );
        }};
    }
    read_back!(
        RelayCheckpointDb,
        RelayCheckpoint,
        "relay_checkpoint",
        "block"
    );
    read_back!(
        RelayExposureDb,
        RelayExposure,
        "relay_exposure",
        "recorded_at"
    );
    let latest: RelayExposureDb = client
        .query("SELECT ?fields FROM relay_exposure ORDER BY recorded_at DESC LIMIT 1")
        .fetch_one()
        .await?;
    assert!(
        latest.assets.is_empty(),
        "latest empty/error snapshot replaces earlier holdings"
    );
    assert!(!latest.error.is_empty());
    read_back!(RelayExecutionDb, RelayExecution, "relay_execution", "tx_id");
    read_back!(RelayMovementDb, RelayMovement, "relay_movement", "block");
    read_back!(RelayOrderDb, RelayOrder, "relay_order", "request_id");
    read_back!(
        RelayOrderLegDb,
        RelayOrderLeg,
        "relay_order_leg",
        "leg_index"
    );
    read_back!(
        RelayLiquidityLegDb,
        RelayLiquidityLeg,
        "relay_liquidity_leg",
        "leg_index"
    );
    read_back!(
        RelayReconciliationDb,
        RelayReconciliation,
        "relay_reconciliation",
        "recorded_at"
    );

    // Typed columns are queryable without JSON extraction.
    let net: Vec<(String, String)> = client
        .query("SELECT asset, delta FROM relay_movement WHERE wallet = ? AND kind = 'transfer'")
        .bind(WALLET.to_lowercase())
        .fetch_all()
        .await?;
    assert_eq!(
        net,
        vec![(
            format!("{BASE}:{}", USDC_BASE.to_lowercase()),
            "-1.500000".to_string()
        )]
    );
    let legs: u64 = client
        .query("SELECT count() FROM relay_order_leg WHERE request_id = ? AND role = 'fill'")
        .bind(REQUEST)
        .fetch_one()
        .await?;
    assert_eq!(legs, 1);
    Ok(())
}
