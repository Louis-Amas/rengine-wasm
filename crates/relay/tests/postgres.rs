//! Container-backed test of [`PostgresRelaySource`] and `load_registry`
//! against a real Postgres carrying the Solver schema subset
//! (`fixtures/relay_schema.sql`) and realistic rows (`fixtures/relay_seed.sql`).
//!
//! The image defaults to `postgres:16-alpine` (testcontainers pulls it from
//! Docker Hub when it is missing locally). Override it with
//! `RELAY_TEST_PG_IMAGE=<repo>:<tag>` where Docker Hub is not reachable,
//! e.g. `RELAY_TEST_PG_IMAGE=usdm-fleet-postgres:18.3` for a stock Postgres
//! build that is already present; any image using the standard
//! `docker-entrypoint.sh` (`POSTGRES_USER` / `POSTGRES_PASSWORD` /
//! `POSTGRES_DB`) works. Docker Desktop on macOS exposes the daemon at
//! `~/.docker/run/docker.sock`; when `DOCKER_HOST` is unset and the default
//! socket is absent we point testcontainers there.
//!
//! The entrypoint starts a temporary server (unix socket only) for init,
//! then the real one, so "ready to accept connections" is logged twice; we
//! wait for the first and then retry TCP connections until they succeed.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use relay::{
    metadata::load_registry,
    source::{OrderCursor, RelaySource, TxRefRow},
    sql::PostgresRelaySource,
    ResolvedRelayConfig,
};
use rengine_config::RelayConfig;
use rengine_types::relay::{
    Address, AssetId, AssetStatus, MetadataSource, RawUnits, UnsupportedReason, VmKind,
    SOLANA_CHAIN_ID,
};
use serde_json::json;
use std::{env, path::Path, time::Duration};
use testcontainers::{
    core::{ContainerPort, WaitFor},
    runners::AsyncRunner,
    ContainerAsync, GenericImage, ImageExt,
};
use tokio::time::{sleep, Instant};
use tokio_postgres::NoTls;

/// Default image; override with `RELAY_TEST_PG_IMAGE=<repo>:<tag>`.
const DEFAULT_IMAGE: &str = "postgres:16-alpine";
const IMAGE_ENV: &str = "RELAY_TEST_PG_IMAGE";
const SCHEMA: &str = include_str!("fixtures/relay_schema.sql");
const SEED: &str = include_str!("fixtures/relay_seed.sql");

const BASE: i64 = 8453;
const SOLANA: i64 = 792_703_809;

const EVM_WALLET: &str = "0x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2";
const EVM_OTHER: &str = "0xa0cf798816d4b9b9866b5330eea46a18382f251e";
const BASE_USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
const CONFLICT_TOKEN: &str = "0xd15ea5ed0000000000000000000000000000c0de";
const SOL_WALLET: &str = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
const SOL_USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const WSOL: &str = "So11111111111111111111111111111111111111112";

const R_A0: &str = "0x00000000000000000000000000000000000000000000000000000000000000a0";
const R_A1: &str = "0x00000000000000000000000000000000000000000000000000000000000000a1";
const R_B2: &str = "0x00000000000000000000000000000000000000000000000000000000000000b2";
const R_C3: &str = "0x00000000000000000000000000000000000000000000000000000000000000c3";
const R_E5: &str = "0x00000000000000000000000000000000000000000000000000000000000000e5";

const H_DEPOSIT_A1: &str = "0x8f3c0d1a0c5b2fbb8a4d3f2e1c0b9a8f7e6d5c4b3a2918070605040302010f0e";
const H_EXEC_A1: &str = "0xe8ec0000000000000000000000000000000000000000000000000000000000a1";
const SIG_FILL_A1: &str =
    "5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW";
const SIG_DEPOSIT_B2: &str =
    "3VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQB2";
const H_FAILED_B2: &str = "0xfa11ed00aa0000000000000000000000000000000000000000000000000000b1";
const SIG_REFUND_B2: &str =
    "2VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkRF2";
const SIG_MANUAL_B2: &str =
    "4VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkMR2";
const H_FALLBACK_OUT_C3: &str =
    "0xfb0000000000000000000000000000000000000000000000000000000000c301";
const H_FALLBACK_FAILED_C3: &str =
    "0xfa11ed00bb0000000000000000000000000000000000000000000000000000c3";
const H_CLAIM_PAYOUT: &str = "0xc1a1000000000000000000000000000000000000000000000000000000000002";

fn nines() -> String {
    "9".repeat(78)
}

fn ts(text: &str) -> DateTime<Utc> {
    text.parse().expect("fixture timestamp")
}

fn evm_bytes(text: &str) -> Vec<u8> {
    Address::evm(text).expect("fixture address").to_bytes()
}

fn svm_bytes(text: &str) -> Vec<u8> {
    Address::svm(text).expect("fixture address").to_bytes()
}

fn tx_ref(
    chain_id: i64,
    hash: &str,
    status: &str,
    fee: Option<&str>,
    refund_leg: bool,
) -> TxRefRow {
    TxRefRow {
        chain_id,
        hash: hash.to_owned(),
        status: Some(status.to_owned()),
        fee: fee.map(str::to_owned),
        refund_leg,
    }
}

fn configure_docker_host() {
    if env::var_os("DOCKER_HOST").is_some() || Path::new("/var/run/docker.sock").exists() {
        return;
    }
    let Some(home) = env::var_os("HOME") else {
        return;
    };
    let candidate = Path::new(&home).join(".docker/run/docker.sock");
    if candidate.exists() {
        env::set_var("DOCKER_HOST", format!("unix://{}", candidate.display()));
    }
}

/// `(repository, tag)` of the Postgres image to run. A tag-less override
/// runs `latest`; a registry port (`host:5000/pg`) is not mistaken for a tag.
fn postgres_image() -> (String, String) {
    let spec = env::var(IMAGE_ENV).unwrap_or_else(|_| DEFAULT_IMAGE.to_owned());
    match spec.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => (repository.to_owned(), tag.to_owned()),
        _ => (spec, "latest".to_owned()),
    }
}

async fn start_postgres() -> Result<(ContainerAsync<GenericImage>, String)> {
    configure_docker_host();
    let (repository, tag) = postgres_image();
    let container = GenericImage::new(repository.clone(), tag.clone())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_USER", "relay")
        .with_env_var("POSTGRES_PASSWORD", "relay-test")
        .with_env_var("POSTGRES_DB", "relay")
        .with_startup_timeout(Duration::from_secs(120))
        .start()
        .await
        .with_context(|| {
            format!(
                "starting the postgres container {repository}:{tag} (is docker reachable? \
                 set {IMAGE_ENV}=<repo>:<tag> to run another image)"
            )
        })?;
    let host = container.get_host().await?;
    let port = container
        .get_host_port_ipv4(ContainerPort::Tcp(5432))
        .await?;
    let url = format!("postgres://relay:relay-test@{host}:{port}/relay?sslmode=disable");
    Ok((container, url))
}

/// The seed needs a writable session (the source under test is read-only),
/// and the entrypoint's init phase refuses TCP connections for a while.
async fn seed(url: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(90);
    let client = loop {
        match tokio_postgres::connect(url, NoTls).await {
            Ok((client, connection)) => {
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                break client;
            }
            Err(error) if Instant::now() < deadline => {
                eprintln!("postgres not ready yet ({error}); retrying");
                sleep(Duration::from_millis(500)).await;
            }
            Err(error) => return Err(error).context("postgres never became reachable"),
        }
    };
    client
        .batch_execute(SCHEMA)
        .await
        .context("applying fixtures/relay_schema.sql")?;
    client
        .batch_execute(SEED)
        .await
        .context("applying fixtures/relay_seed.sql")?;
    Ok(())
}

fn tracked_config() -> ResolvedRelayConfig {
    let raw: RelayConfig = toml::from_str(&format!(
        r#"
database_url = "postgres://unused@localhost/relay"
internal_accounts = ["0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2", "{SOL_WALLET}"]

[chains.base]
chain_id = 8453
vm = "evm"
block_time = "1s"
native_decimals = 18
wallets = ["0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2"]
tokens = ["0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"]

[chains.solana]
chain_id = 792703809
vm = "svm"
block_time = "1s"
rpc_url = "https://rpc.invalid"
native_symbol = "SOL"
native_decimals = 9
wallets = ["{SOL_WALLET}"]
tokens = ["{SOL_USDC}"]
"#
    ))
    .expect("test config parses");
    ResolvedRelayConfig::resolve(&raw).expect("test config resolves")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_source_reads_exact_projections_from_postgres() -> Result<()> {
    let (_container, url) = start_postgres().await?;
    seed(&url).await?;
    let source = PostgresRelaySource::connect(&url).await?;
    source.ping().await?;

    check_currencies(&source).await?;
    check_orders(&source).await?;
    check_entries(&source).await?;
    check_balance_events(&source).await?;
    check_balances(&source).await?;
    check_claims(&source).await?;
    check_registry(&source).await?;
    Ok(())
}

async fn check_currencies(source: &PostgresRelaySource) -> Result<()> {
    let rows = source.load_currencies(false).await?;
    assert_eq!(rows.len(), 7, "every currencies row, all chains: {rows:#?}");
    assert!(rows
        .iter()
        .all(|row| row.source == MetadataSource::Currencies));

    let usdc = rows
        .iter()
        .find(|row| row.chain_id == BASE && row.address == evm_bytes(BASE_USDC))
        .expect("base usdc row");
    assert_eq!(
        (usdc.symbol.as_str(), usdc.name.as_str(), usdc.decimals),
        ("USDC", "USD Coin", 6)
    );
    let sol_native = rows
        .iter()
        .find(|row| row.chain_id == SOLANA && row.address == vec![0u8; 32])
        .expect("solana native sentinel row");
    assert_eq!(
        (sol_native.symbol.as_str(), sol_native.decimals),
        ("SOL", 9)
    );
    assert_eq!(
        rows.iter()
            .find(|row| row.chain_id == SOLANA && row.address == svm_bytes(SOL_USDC))
            .map(|row| row.decimals),
        Some(6)
    );
    assert!(
        rows.iter()
            .any(|row| row.chain_id == BASE && row.address.len() == 16),
        "raw bytes are returned as stored; length validation belongs to the registry"
    );

    let with_swap = source.load_currencies(true).await?;
    assert_eq!(with_swap.len(), 10);
    let swap: Vec<_> = with_swap
        .iter()
        .filter(|row| row.source == MetadataSource::SwapCurrencies)
        .collect();
    assert_eq!(swap.len(), 3);
    assert!(swap
        .iter()
        .any(|row| row.chain_id == SOLANA && row.address == svm_bytes(WSOL) && row.decimals == 9));

    let filtered = source.load_currencies_for_chains(&[BASE], true).await?;
    assert_eq!(filtered.len(), 4 + 2, "4 currencies + 2 swap rows on Base");
    assert!(filtered.iter().all(|row| row.chain_id == BASE));
    assert!(source
        .load_currencies_for_chains(&[], true)
        .await?
        .is_empty());
    Ok(())
}

async fn check_orders(source: &PostgresRelaySource) -> Result<()> {
    let start = OrderCursor {
        updated_at: ts("2026-09-01T00:00:00Z"),
        request_id: String::new(),
    };
    let tracked = [BASE, SOLANA];

    let page = source.orders_updated_since(&start, &tracked, 10).await?;
    let ids: Vec<&str> = page.iter().map(|row| row.request_id.as_str()).collect();
    assert_eq!(
        ids,
        [R_A0, R_A1, R_B2, R_C3, R_E5],
        "chain filter drops ...d4; equal updated_at ordered by request_id"
    );

    // Keyset paging: continue from the last row of a short page.
    let first = source.orders_updated_since(&start, &tracked, 2).await?;
    assert_eq!(first.len(), 2);
    let cursor = OrderCursor {
        updated_at: first[1].updated_at,
        request_id: first[1].request_id.clone(),
    };
    let rest = source.orders_updated_since(&cursor, &tracked, 10).await?;
    let rest_ids: Vec<&str> = rest.iter().map(|row| row.request_id.as_str()).collect();
    assert_eq!(rest_ids, [R_B2, R_C3, R_E5]);

    let a0 = &page[0];
    assert_eq!(a0.status, "pending");
    assert_eq!(a0.origin_chain_id, Some(BASE));
    assert_eq!(a0.destination_chain_id, Some(1));
    assert_eq!(
        a0.user.as_deref(),
        Some("0xA0Cf798816D4b9b9866b5330EEa46a18382f251e"),
        "text is projected as stored (checksummed here); normalization is the tracker's job"
    );
    assert_eq!(a0.recipient, None);
    assert_eq!(a0.sponsor, None);
    assert_eq!(a0.fail_reason, None);
    assert!(
        a0.in_txs.is_empty() && a0.out_txs.is_empty(),
        "fill_data = {{}}"
    );
    assert_eq!(a0.failed_tx_hash, None);
    assert_eq!(a0.failed_tx_block, None);
    assert_eq!(a0.refund_chain_id, None);
    assert_eq!(a0.manual_refund_tx_hash, None);
    assert!(a0.malformed_tx_refs.is_empty());
    assert_eq!(a0.created_at, ts("2026-09-01T09:58:00Z"));
    assert_eq!(a0.updated_at, ts("2026-09-01T10:00:00Z"));

    let a1 = &page[1];
    assert_eq!(a1.status, "success");
    assert_eq!(a1.origin_chain_id, Some(BASE));
    assert_eq!(a1.destination_chain_id, Some(SOLANA));
    assert_eq!(
        a1.sponsor.as_deref(),
        Some("0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2")
    );
    assert_eq!(a1.recipient.as_deref(), Some(SOL_WALLET));
    assert_eq!(
        a1.in_txs,
        vec![tx_ref(
            BASE,
            H_DEPOSIT_A1,
            "success",
            Some("21000000000000"),
            false
        )]
    );
    assert_eq!(
        a1.out_txs,
        vec![tx_ref(SOLANA, SIG_FILL_A1, "success", Some("5000"), false)]
    );
    assert_eq!(a1.failed_tx_hash, None);
    assert!(a1.malformed_tx_refs.is_empty());

    let b2 = &page[2];
    assert_eq!(b2.status, "failure");
    assert_eq!(
        b2.fail_reason.as_deref(),
        Some("execution reverted: ERC20: transfer amount exceeds balance")
    );
    assert_eq!(
        b2.in_txs,
        vec![tx_ref(
            SOLANA,
            SIG_DEPOSIT_B2,
            "success",
            Some("5000"),
            false
        )]
    );
    assert_eq!(
        b2.out_txs,
        vec![
            tx_ref(BASE, H_FAILED_B2, "failure", Some("31000000000000"), false),
            tx_ref(SOLANA, SIG_REFUND_B2, "success", Some("5000"), true),
        ]
    );
    assert_eq!(b2.failed_tx_hash.as_deref(), Some(H_FAILED_B2));
    assert_eq!(b2.failed_tx_block, Some(35_812_345));
    assert_eq!(b2.refund_chain_id, Some(SOLANA));
    assert_eq!(b2.manual_refund_tx_hash.as_deref(), Some(SIG_MANUAL_B2));
    assert!(b2.malformed_tx_refs.is_empty());

    let c3 = &page[3];
    assert_eq!(c3.status, "fallback");
    assert_eq!(
        c3.out_txs,
        vec![tx_ref(BASE, H_FALLBACK_OUT_C3, "success", None, false)],
        "the hash-less second element is not guessed into a leg"
    );
    assert_eq!(
        c3.malformed_tx_refs,
        ["outTxs[1]: missing or empty hash"],
        "but it is described so the order is visibly incomplete"
    );
    assert_eq!(c3.failed_tx_hash.as_deref(), Some(H_FALLBACK_FAILED_C3));
    assert_eq!(
        c3.failed_tx_block, None,
        "hex-encoded block number is not a decimal integer ⇒ NULL, not a failed page"
    );
    assert_eq!(
        c3.refund_chain_id,
        Some(BASE),
        "numeric string refundChainId is accepted"
    );

    let e5 = &page[4];
    assert_eq!(e5.status, "depositing");
    assert!(
        e5.in_txs.is_empty() && e5.out_txs.is_empty(),
        "missing outTxs key ⇒ COALESCE"
    );

    let exhausted = OrderCursor {
        updated_at: ts("2026-09-01T10:20:00Z"),
        request_id: R_E5.to_owned(),
    };
    assert!(source
        .orders_updated_since(&exhausted, &tracked, 10)
        .await?
        .is_empty());
    assert!(
        source
            .orders_updated_since(&start, &[], 10)
            .await?
            .is_empty(),
        "no tracked chains ⇒ no rows, no error"
    );
    assert!(source
        .orders_updated_since(&start, &tracked, 0)
        .await
        .is_err());
    Ok(())
}

async fn check_entries(source: &PostgresRelaySource) -> Result<()> {
    let rows = source
        .order_entries(&[R_A1.to_owned(), R_B2.to_owned(), "missing".to_owned()])
        .await?;
    let summary: Vec<(&str, &str, i64, &str, i64, &str)> = rows
        .iter()
        .map(|row| {
            (
                row.request_id.as_str(),
                row.kind.as_str(),
                row.chain_id,
                row.transaction_id.as_str(),
                row.block,
                row.wallet.as_str(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (R_A1, "deposit", BASE, H_DEPOSIT_A1, 35_810_000, EVM_OTHER),
            (R_A1, "fill", SOLANA, SIG_FILL_A1, 366_000_000, SOL_WALLET),
            (R_A1, "execute", BASE, H_EXEC_A1, 35_810_001, EVM_WALLET),
            (
                R_B2,
                "deposit",
                SOLANA,
                SIG_DEPOSIT_B2,
                366_000_100,
                SOL_WALLET
            ),
        ]
    );
    assert_eq!(rows[1].updated_at, ts("2026-09-01T09:59:40Z"));
    assert!(source.order_entries(&[]).await?.is_empty());
    Ok(())
}

async fn check_balance_events(source: &PostgresRelaySource) -> Result<()> {
    let wallets = [evm_bytes(EVM_WALLET), svm_bytes(SOL_WALLET)];
    let rows = source.balance_events_after(0, &wallets, 100).await?;
    let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    assert_eq!(ids, [1, 2, 3, 5, 6], "id 4 belongs to an untracked wallet");

    let reserve = &rows[0];
    assert_eq!(reserve.chain_id, BASE);
    assert_eq!(reserve.wallet, evm_bytes(EVM_WALLET));
    assert_eq!(reserve.currency, evm_bytes(BASE_USDC));
    assert_eq!(reserve.delta, "-1500000");
    assert_eq!(reserve.balance_after, "98500000");
    assert_eq!(reserve.context, "set-pending-amount");
    assert_eq!(
        reserve.request_id, None,
        "column is NULL for pending-amount flows"
    );
    assert_eq!(reserve.context_request_id.as_deref(), Some(R_A1));
    assert_eq!(reserve.context_data, Some(json!({ "requestId": R_A1 })));
    assert_eq!(reserve.created_at, ts("2026-09-01T09:59:05Z"));

    let fee = &rows[1];
    assert_eq!(fee.context, "pay-fees");
    assert_eq!(fee.delta, "25000");
    assert_eq!(fee.request_id.as_deref(), Some(R_A1));
    assert_eq!(fee.context_request_id, None);
    assert_eq!(fee.context_data, None);

    let topup = &rows[2];
    assert_eq!(topup.chain_id, SOLANA, "INT chain_id column widened to i64");
    assert_eq!(topup.wallet, svm_bytes(SOL_WALLET));
    assert_eq!(topup.currency, vec![0u8; 32]);
    assert_eq!(
        topup.delta,
        nines(),
        "NUMERIC(78,0) round-trips as exact text"
    );
    assert_eq!(topup.balance_after, nines());
    assert_eq!(topup.context, "balance-topup");

    let release = &rows[3];
    assert_eq!(release.context, "unset-pending-amount");
    assert_eq!(release.delta, "1500000");
    assert_eq!(release.context_request_id.as_deref(), Some(R_A1));

    let sponsor = &rows[4];
    assert_eq!(sponsor.context, "execute-transaction-request");
    assert_eq!(sponsor.currency, vec![0u8; 20]);
    assert_eq!(sponsor.delta, "-42000000000000");
    assert_eq!(sponsor.balance_after, "4999958000000000000");
    assert_eq!(sponsor.context_request_id.as_deref(), Some(R_B2));
    assert_eq!(
        sponsor
            .context_data
            .as_ref()
            .and_then(|data| data["originGasFeeInNativeCurrency"].as_str()),
        Some("42000000000000")
    );

    let page = source.balance_events_after(2, &wallets, 2).await?;
    assert_eq!(page.iter().map(|row| row.id).collect::<Vec<_>>(), [3, 5]);
    assert!(source
        .balance_events_after(6, &wallets, 10)
        .await?
        .is_empty());
    assert!(source.balance_events_after(0, &[], 10).await?.is_empty());
    assert!(source.balance_events_after(0, &wallets, 0).await.is_err());
    Ok(())
}

async fn check_balances(source: &PostgresRelaySource) -> Result<()> {
    let rows = source
        .balances_for(&[evm_bytes(EVM_WALLET), svm_bytes(SOL_WALLET)])
        .await?;
    let summary: Vec<(i64, Vec<u8>, Vec<u8>, &str)> = rows
        .iter()
        .map(|row| {
            (
                row.chain_id,
                row.wallet.clone(),
                row.currency.clone(),
                row.amount.as_str(),
            )
        })
        .collect();
    let nines = nines();
    assert_eq!(
        summary,
        vec![
            (BASE, evm_bytes(EVM_WALLET), vec![0u8; 20], nines.as_str()),
            (
                BASE,
                evm_bytes(EVM_WALLET),
                evm_bytes(BASE_USDC),
                "100025000"
            ),
            (SOLANA, svm_bytes(SOL_WALLET), vec![0u8; 32], "123456789"),
        ]
    );
    assert_eq!(rows[1].updated_at, ts("2026-09-01T10:00:00Z"));
    assert!(source.balances_for(&[]).await?.is_empty());
    Ok(())
}

async fn check_claims(source: &PostgresRelaySource) -> Result<()> {
    let wallets = [EVM_WALLET.to_owned()];
    let rows = source.app_fee_claims_for(&wallets, None).await?;
    assert_eq!(
        rows.iter()
            .map(|row| row.claim_id.as_str())
            .collect::<Vec<_>>(),
        ["claim-0001", "claim-0002"],
        "ordered by updated_at; other wallets excluded"
    );
    let pending = &rows[0];
    assert_eq!(pending.wallet, EVM_WALLET);
    assert_eq!(pending.recipient, EVM_WALLET);
    assert_eq!(pending.chain_id, BASE, "INT chain_id column widened to i64");
    assert_eq!(pending.currency, BASE_USDC);
    assert_eq!(pending.amount, "25000");
    assert_eq!(pending.tx_hash, None);
    assert_eq!(pending.status, "pending");
    assert_eq!(pending.created_at, ts("2026-09-01T11:00:00Z"));
    assert_eq!(pending.updated_at, ts("2026-09-01T11:00:00Z"));

    let confirmed = &rows[1];
    assert_eq!(confirmed.recipient, EVM_OTHER);
    assert_eq!(confirmed.amount, nines());
    assert_eq!(confirmed.tx_hash.as_deref(), Some(H_CLAIM_PAYOUT));
    assert_eq!(confirmed.status, "confirmed");
    assert_eq!(confirmed.updated_at, ts("2026-09-02T12:00:00Z"));

    let newer = source
        .app_fee_claims_for(&wallets, Some(ts("2026-09-01T11:00:00Z")))
        .await?;
    assert_eq!(
        newer
            .iter()
            .map(|row| row.claim_id.as_str())
            .collect::<Vec<_>>(),
        ["claim-0002"],
        "strictly newer than the watermark"
    );
    assert!(source.app_fee_claims_for(&[], None).await?.is_empty());
    Ok(())
}

async fn check_registry(source: &PostgresRelaySource) -> Result<()> {
    let config = tracked_config();
    let registry = load_registry(source, &config).await?;

    let base_usdc = AssetId::token(8453, Address::evm(BASE_USDC)?);
    let sol_usdc = AssetId::token(SOLANA_CHAIN_ID, Address::svm(SOL_USDC)?);
    let wsol = AssetId::token(SOLANA_CHAIN_ID, Address::svm(WSOL)?);
    let conflict = AssetId::token(8453, Address::evm(CONFLICT_TOKEN)?);
    let eth_usdc = AssetId::token(
        1,
        Address::evm("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48")?,
    );

    assert_eq!(
        registry.supported_len(),
        5,
        "base USDC + ETH, solana USDC + SOL + WSOL"
    );
    assert_eq!(registry.decimals(&base_usdc)?, 6);
    assert_eq!(registry.decimals(&sol_usdc)?, 6);
    assert_eq!(registry.decimals(&wsol)?, 9);

    let eth = registry.meta(&AssetId::native(8453)).expect("base native");
    assert_eq!(eth.decimals, 18);
    assert_eq!(eth.symbol, "ETH");
    assert!(
        eth.sources.contains(&MetadataSource::Config)
            && eth.sources.contains(&MetadataSource::Currencies)
    );

    let sol = registry
        .meta(&AssetId::native(SOLANA_CHAIN_ID))
        .expect("solana native");
    assert_eq!((sol.decimals, sol.symbol.as_str()), (9, "SOL"));

    assert_eq!(
        registry.lookup(&conflict),
        AssetStatus::Unsupported(UnsupportedReason::ConflictingMetadata(vec![
            (MetadataSource::Currencies, 6),
            (MetadataSource::SwapCurrencies, 18),
        ]))
    );
    assert_eq!(
        registry.lookup(&eth_usdc),
        AssetStatus::Unsupported(UnsupportedReason::UnknownAsset),
        "rows for unconfigured chains are skipped"
    );
    assert_eq!(registry.vm_of_chain(8453), Some(VmKind::Evm));
    assert_eq!(registry.vm_of_chain(SOLANA_CHAIN_ID), Some(VmKind::Svm));

    // Exact conversions through the registry, never through floats.
    assert_eq!(
        registry
            .convert(&base_usdc, &RawUnits::parse("100025000")?)?
            .to_string(),
        "100.025000"
    );
    assert_eq!(
        registry
            .convert(
                &AssetId::native(SOLANA_CHAIN_ID),
                &RawUnits::parse("123456789")?
            )?
            .to_string(),
        "0.123456789"
    );
    assert!(
        registry
            .convert(&AssetId::native(8453), &RawUnits::parse(&nines())?)
            .is_err(),
        "a 78-digit balance does not fit an exact Amount and is rejected, never truncated"
    );
    Ok(())
}
