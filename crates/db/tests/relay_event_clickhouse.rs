//! `relay_event` round trip: `RelayEventDb::from_event` → `ClickHouseSink` →
//! `SELECT` → identical row, with the `amount` column text exact at every
//! supported scale.
//!
//! The container test needs docker and the
//! `clickhouse/clickhouse-server:25.8-alpine` image (the tag
//! `deploy/compose.prod.yml` runs; testcontainers pulls it when missing). It
//! is gated behind `RELAY_CLICKHOUSE_TESTS=1` and skips with a note on
//! stderr otherwise, so a plain `cargo test` never depends on docker:
//!
//! ```sh
//! RELAY_CLICKHOUSE_TESTS=1 cargo test -p rengine-db --test relay_event_clickhouse
//! ```
//!
//! The image restricts the `default` user to localhost unless credentials
//! are supplied (`Code: 194 ... REQUIRED_PASSWORD` otherwise), so the
//! container starts with `CLICKHOUSE_USER` / `CLICKHOUSE_PASSWORD` /
//! `CLICKHOUSE_DB` and the sink connects with those credentials to that
//! database, exactly like a deployment does.
//!
//! The plain unit tests below run everywhere and pin the half of the
//! contract that needs no server: `from_event` copies the fixed-scale
//! `Amount` text verbatim into `amount` and keeps it inside `payload_json`.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use rengine_config::ClickHouseConfig;
use rengine_db::ClickHouseSink;
use rengine_types::{
    db::{Record, RelayEventDb},
    relay::{
        Address, Amount, AssetId, BalanceCheckpoint, ChainPoint, ExecutionId, HoldingKey, Movement,
        MovementId, MovementKind, MovementSource, ObservationSource, RawUnits, RelayEvent, TxId,
    },
};
use std::{
    env,
    time::{Duration, Instant},
};
use testcontainers::{core::IntoContainerPort, runners::AsyncRunner, GenericImage, ImageExt};
use tokio::time::sleep;

const IMAGE: &str = "clickhouse/clickhouse-server";
const TAG: &str = "25.8-alpine";
const HTTP_PORT: u16 = 8123;
const READY_TIMEOUT: Duration = Duration::from_secs(90);
/// Set to `1` to run the container test.
const GATE_ENV: &str = "RELAY_CLICKHOUSE_TESTS";
/// Credentials and database handed to the container and to the sink.
const USER: &str = "user";
const PASSWORD: &str = "password";
const DATABASE: &str = "rengine";

const BASE: u64 = 8453;
const WALLET: &str = "0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2";
const USDC_BASE: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
const TOKEN_28: &str = "0x3333333333333333333333333333333333333333";
const TOKEN_0: &str = "0x4444444444444444444444444444444444444444";
const TX_A: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";
/// `Decimal`'s 96-bit mantissa limit: 29 digits.
const MAX_MANTISSA: &str = "79228162514264337593543950335";
const MAX_AT_28: &str = "7.9228162514264337593543950335";

fn recorded_at() -> DateTime<Utc> {
    Utc.timestamp_opt(1_700_000_000, 123_456_789).unwrap()
}

fn amount(raw: &str, decimals: u8) -> Amount {
    Amount::from_raw(&RawUnits::parse(raw).unwrap(), decimals).unwrap()
}

fn wallet() -> Address {
    Address::evm(WALLET).unwrap()
}

fn token(address: &str) -> AssetId {
    AssetId::token(BASE, Address::evm(address).unwrap())
}

fn checkpoint(asset: AssetId, block: u64, balance: Amount) -> RelayEvent {
    RelayEvent::Checkpoint(BalanceCheckpoint {
        key: HoldingKey {
            wallet: wallet(),
            asset,
        },
        balance,
        at: ChainPoint {
            number: block,
            pinned: true,
            hash: None,
        },
        observed_at: recorded_at().into(),
        source: ObservationSource::EvmMulticall,
    })
}

fn movement(asset: AssetId, delta: Amount) -> RelayEvent {
    RelayEvent::Movement(Movement {
        id: MovementId {
            execution: ExecutionId {
                chain_id: BASE,
                tx: TxId::evm(TX_A).unwrap(),
            },
            source: MovementSource::EvmLog { log_index: 7 },
            wallet: wallet(),
        },
        wallet: wallet(),
        asset,
        delta,
        kind: MovementKind::Transfer,
        counterparty: None,
        block: 100,
        pre_baseline: false,
    })
}

/// `(event, exact amount text)` across the whole supported scale range.
fn amount_cases() -> Vec<(RelayEvent, &'static str)> {
    vec![
        (checkpoint(token(TOKEN_0), 100, amount("42", 0)), "42"),
        (
            checkpoint(token(TOKEN_0), 101, amount(MAX_MANTISSA, 0)),
            MAX_MANTISSA,
        ),
        (
            checkpoint(AssetId::native(BASE), 100, amount("1", 18)),
            "0.000000000000000001",
        ),
        (
            checkpoint(AssetId::native(BASE), 101, amount(MAX_MANTISSA, 18)),
            "79228162514.264337593543950335",
        ),
        (
            checkpoint(token(TOKEN_28), 100, amount("1", 28)),
            "0.0000000000000000000000000001",
        ),
        (
            checkpoint(token(TOKEN_28), 101, amount(MAX_MANTISSA, 28)),
            MAX_AT_28,
        ),
        (movement(token(USDC_BASE), amount("1500000", 6)), "1.500000"),
        (
            movement(
                token(TOKEN_28),
                amount(MAX_MANTISSA, 28).checked_neg().unwrap(),
            ),
            "-7.9228162514264337593543950335",
        ),
    ]
}

#[test]
fn from_event_keeps_amount_text_exact() {
    for (event, expected) in amount_cases() {
        let row = RelayEventDb::from_event(&event, recorded_at());
        assert_eq!(row.amount, expected, "{event:?}");
        let (field, original) = match &event {
            RelayEvent::Checkpoint(c) => ("balance", c.balance),
            RelayEvent::Movement(m) => ("delta", m.delta),
            other => panic!("unexpected fixture {other:?}"),
        };
        assert_eq!(row.amount, original.to_string());
        assert!(
            row.payload_json
                .contains(&format!("\"{field}\":\"{expected}\"")),
            "payload keeps the same text: {}",
            row.payload_json
        );
        let back: RelayEvent = serde_json::from_str(&row.payload_json).unwrap();
        assert_eq!(back, event, "payload deserializes to the original event");
        assert_eq!(row.kind, event.kind());
        assert_eq!(row.chain_id, BASE);
        assert_eq!(row.wallet, WALLET.to_lowercase());
    }
}

#[test]
fn from_event_typed_keys_follow_the_event() {
    let row = RelayEventDb::from_event(
        &movement(token(USDC_BASE), amount("1500000", 6)),
        recorded_at(),
    );
    assert_eq!(row.tx_id, TX_A);
    assert_eq!(row.position, "log:7");
    assert_eq!(row.asset, format!("{BASE}:{}", USDC_BASE.to_lowercase()));
    assert_eq!(row.block, 100);
    assert_eq!(row.recorded_at, recorded_at());
    assert!(row.request_id.is_empty());
}

/// Ready = an authenticated `SELECT 1` on the target database succeeds. The
/// entrypoint creates the user and the database before the final server
/// starts, but probing with the real credentials proves it rather than
/// trusting `/ping`, which answers for any server state.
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
                let body = response.text().await.unwrap_or_default();
                if body.trim() == "1" {
                    return Ok(());
                }
                last_error = format!("unexpected probe body {body:?}");
            }
            Ok(response) => {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                last_error = format!("status {status}: {}", body.trim());
            }
            Err(err) => last_error = err.to_string(),
        }
        sleep(Duration::from_millis(500)).await;
    }
    bail!("clickhouse at {url} not ready after {READY_TIMEOUT:?}: {last_error}")
}

fn sort_rows(rows: &mut [RelayEventDb]) {
    rows.sort_by(|a, b| {
        (
            a.kind.as_str(),
            a.asset.as_str(),
            a.block,
            a.amount.as_str(),
        )
            .cmp(&(
                b.kind.as_str(),
                b.asset.as_str(),
                b.block,
                b.amount.as_str(),
            ))
    });
}

/// Inserts one `Record::RelayEvent` per amount case through the production
/// sink (migrations included) and reads the rows back through a fresh
/// client: `amount` text, `payload_json` and `recorded_at` (nanoseconds)
/// must all come back byte-for-byte.
///
/// Gated behind `RELAY_CLICKHOUSE_TESTS=1` (needs docker); skips otherwise.
/// See the module docs for how to run it.
#[tokio::test]
async fn relay_event_amount_text_round_trips_through_clickhouse() -> Result<()> {
    if !env::var(GATE_ENV).is_ok_and(|value| value == "1") {
        eprintln!(
            "skipping relay_event_amount_text_round_trips_through_clickhouse: \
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
        offload_interval: Duration::from_secs(60),
        save_public_trade: false,
        save_l2_book: false,
    };
    // Runs the embedded migrations, including `0033_relay_event.sql`.
    let sink = ClickHouseSink::try_new(&config)
        .await
        .context("sink + migrations")?;

    let mut written: Vec<RelayEventDb> = amount_cases()
        .iter()
        .map(|(event, _)| RelayEventDb::from_event(event, recorded_at()))
        .collect();
    let inserted = sink
        .flush(written.iter().cloned().map(Record::RelayEvent).collect())
        .await?;
    assert_eq!(inserted, written.len());

    let client = clickhouse::Client::default()
        .with_url(&url)
        .with_user(USER)
        .with_password(PASSWORD)
        .with_database(DATABASE);
    let mut read: Vec<RelayEventDb> = client
        .query("SELECT ?fields FROM relay_event")
        .fetch_all()
        .await
        .context("read relay_event back")?;

    sort_rows(&mut written);
    sort_rows(&mut read);
    assert_eq!(read, written, "rows round-trip byte for byte");
    for (event, expected) in amount_cases() {
        let wanted = RelayEventDb::from_event(&event, recorded_at());
        let row = read
            .iter()
            .find(|row| row.payload_json == wanted.payload_json)
            .unwrap_or_else(|| panic!("row for {event:?} missing"));
        assert_eq!(row.amount, expected);
        assert_eq!(row.recorded_at, recorded_at(), "nanoseconds preserved");
        let back: RelayEvent = serde_json::from_str(&row.payload_json)?;
        assert_eq!(back, event);
    }

    // The column is String: what went in is what ClickHouse hands back as
    // text, no numeric coercion anywhere.
    let raw: Vec<String> = client
        .query("SELECT amount FROM relay_event WHERE asset = ? ORDER BY amount")
        .bind(format!("{BASE}:{}", TOKEN_28.to_lowercase()))
        .fetch_all()
        .await?;
    assert_eq!(
        raw,
        vec![
            "-7.9228162514264337593543950335".to_string(),
            "0.0000000000000000000000000001".to_string(),
            MAX_AT_28.to_string(),
        ]
    );
    Ok(())
}
