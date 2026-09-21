//! rengine Relay fleet — full end-to-end test.
//!
//! Our own fleet: two fresh anvil chains (31337 / 31338) with our own token
//! pair (RLA 18 dec, RLB 6 dec) deployed at deterministic addresses, one
//! Kafka broker with a currency snapshot, a solver simulator that performs real on-chain
//! transactions and writes the exact rows the Relay solver writes, and the
//! real engine with `[relay]` enabled. Every assertion is an exact equality
//! on amounts the test itself knows.
//!
//! What is validated end to end:
//!   1. opening balances = balances read directly from the chain;
//!   2. every scripted transaction is one execution with the right roles,
//!      even when two orders share a hash and the activity scan finds it too;
//!   3. movements are exact (token deltas, both sides of a transfer between
//!      two tracked wallets, gas fee of a failed transaction, no value
//!      movement on a revert);
//!   4. `opening + Σ movements == observed` for all 12 holdings (coverage remains incomplete with tracing off);
//!   5. a balance change nothing can observe becomes a Discrepancy of the
//!      exact amount, never hidden;
//!   6. internal ledger: reservation released, fee credit, claim linked to
//!      its real payout transaction;
//!   7. restart: same `DuckDB`, counts unchanged, new activity tracked once;
//!   8. reorg: a reverted fill is excluded and the holding reconciles again.
//!
//! A second test, `relay_fleet_replay_real_trades`, boots one anvil per real
//! chain of a ten-minute production capture (real chain ids, tokens at their
//! real addresses, real `currencies` rows) and replays the trades
//! (`fixtures/relay_trades_last_10m.jsonl`, see `trades.rs`) at the amounts
//! accumulation booked: every transaction gets the role its trade implies, is
//! linked to its request id, moves exactly that amount; per holding the net
//! equals the plan; the balance sheet closes; the solver's exposure per
//! currency equals the accumulation hedges. It prints exposure, pairs, fees.
//!
//! Requires anvil (`~/.foundry/bin` or `FOUNDRY_BIN`) and Docker
//! (`docker.redpanda.com/redpandadata/redpanda:v26.2.2`, override with `RELAY_TEST_KAFKA_IMAGE`). `DuckDB`
//! linking needs `DUCKDB_LIB_DIR`/`DUCKDB_INCLUDE_DIR` on this machine.
//!
//! ```bash
//! cargo test -p integration-tests --test relay_fleet_e2e -- --ignored --nocapture
//! ```

use relay_fleet::{harness, trades};

use alloy::{
    primitives::{Address as EvmAddress, U256},
    rpc::types::TransactionReceipt,
};
use anyhow::Result;
use harness::{
    receipt_fee, units, BalanceEventSpec, Chain, ClaimSpec, FleetEngine, FleetKafka, OrderSpec,
    Role, TxRef, CHAIN_A, CHAIN_B, VENUE_A, VENUE_B,
};
use rengine_config::TraceMode;
use rengine_types::{
    relay::{
        Address, Amount, AssetId, ClaimStatus, ExecutionId, ExecutionStatus, Finality, GapKind,
        HoldingKey, LegRole, RawUnits, ReconciliationStatus, ReservationLifecycle, TxId,
    },
    State,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::PathBuf,
    slice::from_ref,
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::sleep;

const WAIT: Duration = Duration::from_secs(90);
/// The replay of real trades queues a thousand-odd transactions at once; the
/// tracker needs longer to read, persist and finalise all of them.
const REPLAY_WAIT: Duration = Duration::from_secs(600);

#[tokio::test]
async fn configured_relay_setup_failure_fails_engine_startup() {
    let mut config = rengine_config::Config::default();
    config.relay = Some(serde_json::from_value(serde_json::json!({"kafka": {"brokers":"", "topic_prefix":"fleet.public", "group_id":"test"}})).unwrap());
    let (events, _) = tokio::sync::broadcast::channel(16);
    match rengine_core::Engine::new(config, events).await {
        Ok((mut engine, _)) => {
            engine.stop().await;
            panic!("configured Relay failure must fail engine startup");
        }
        Err(error) => {
            assert!(format!("{error:#}").contains("required Relay tracking could not start"))
        }
    }
}

fn exec_id(chain: &Chain, hash: &str) -> ExecutionId {
    ExecutionId {
        chain_id: chain.chain_id,
        tx: TxId::evm(hash).expect("tx hash"),
    }
}

fn raw(value: U256) -> RawUnits {
    RawUnits::from_be_bytes(&value.to_be_bytes::<32>())
}

/// Sum of movement deltas for one holding, exact.
fn movement_sum(state: &State, key: &HoldingKey, decimals: u8) -> Amount {
    let mut sum = Amount::zero(decimals).unwrap();
    for movement in state.relay.movements.values() {
        if &movement.holding() == key && !movement.pre_baseline {
            sum = sum.checked_add(&movement.delta).unwrap();
        }
    }
    sum
}

/// Every tracked holding of the fleet: both solver wallets × (native + every
/// tracked token) × every chain, with the decimals Relay declares.
fn all_holdings(chains: &[&Chain]) -> Vec<(HoldingKey, u8)> {
    let mut out = Vec::new();
    for chain in chains {
        for role in [Role::Solver, Role::Solver2] {
            out.push((chain.holding(role, chain.native()), 18));
            for token in &chain.tokens {
                out.push((
                    chain.holding(role, chain.asset(token.address)),
                    token.decimals,
                ));
            }
        }
    }
    out
}

async fn chain_balance(chain: &Chain, key: &HoldingKey) -> Result<U256> {
    let who: EvmAddress = key.wallet.as_str().parse()?;
    match key.asset.asset.token() {
        None => chain.native_balance(who).await,
        Some(token) => {
            let token: EvmAddress = token.as_str().parse()?;
            chain.token_balance(token, who).await
        }
    }
}

fn chain_for<'a>(chains: &[&'a Chain], asset: &AssetId) -> &'a Chain {
    chains
        .iter()
        .find(|c| c.chain_id == asset.chain_id)
        .copied()
        .expect("chain for asset")
}

// The fleet deliberately disables tracing. Numeric agreement is necessary,
// but its coverage status must remain incomplete.
fn balances_match(rec: &rengine_types::relay::Reconciliation) -> bool {
    rec.opening.at.pinned
        && rec.observed.at.pinned
        && rec.expected == rec.observed.balance
        && rec.difference.is_zero()
}

/// Wait until every holding has a pinned opening and matching balances.
async fn wait_balances_match(
    engine: &FleetEngine,
    holdings: &[(HoldingKey, u8)],
    what: &str,
) -> Result<()> {
    engine
        .wait_for(what, WAIT, |state| {
            let ok = holdings.iter().all(|(key, _)| {
                state.relay.openings.contains_key(key)
                    && state
                        .relay
                        .reconciliations
                        .get(key)
                        .is_some_and(balances_match)
            });
            ok.then_some(())
        })
        .await
}

async fn wait_executions_final(
    engine: &FleetEngine,
    ids: &[ExecutionId],
    timeout: Duration,
    what: &str,
) -> Result<()> {
    engine
        .wait_for(what, timeout, |state| {
            ids.iter()
                .all(|id| {
                    state
                        .relay
                        .executions
                        .get(id)
                        .is_some_and(|e| e.finality == Finality::Final)
                })
                .then_some(())
        })
        .await
}

/// `opening + Σ movements == observed` for every holding, with the coverage
/// status still incomplete (tracing is off).
fn check_balance_sheet(state: &State, holdings: &[(HoldingKey, u8)]) {
    let relay = &state.relay;
    for (key, decimals) in holdings {
        let opening = &relay.openings[key];
        let latest = &relay.latest[key];
        let expected = opening
            .balance
            .checked_add(&movement_sum(state, key, *decimals))
            .unwrap();
        assert_eq!(expected, latest.balance, "holding {key}");
        let rec = &relay.reconciliations[key];
        assert!(balances_match(rec), "{key}: {rec:?}");
        assert!(
            matches!(rec.status, ReconciliationStatus::Unverifiable(_)),
            "tracing is disabled: matching balances must not claim complete coverage"
        );
        assert!(rec.difference.is_zero());
    }
}

/// Independent oracle: the chain's balances equal the tracker's latest.
async fn check_chain_oracle(
    engine: &FleetEngine,
    chains: &[&Chain],
    holdings: &[(HoldingKey, u8)],
) -> Result<()> {
    for (key, _) in holdings {
        let latest = engine.state.read().relay.latest[key].clone();
        let chain = chain_for(chains, &key.asset);
        let on_chain = chain_balance(chain, key).await?;
        assert_eq!(
            latest.balance.to_raw().unwrap(),
            raw(on_chain),
            "latest {key}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs anvil + docker; run with --ignored"]
async fn relay_fleet_end_to_end() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,relay=info")),
        )
        .try_init();

    // ---- fleet up -----------------------------------------------------
    let chain_a = Chain::start(VENUE_A, CHAIN_A).await?;
    let chain_b = Chain::start(VENUE_B, CHAIN_B).await?;
    let chains = [&chain_a, &chain_b];
    let mut db = FleetKafka::start().await?;
    let tmp = TempDir::new()?;
    let duckdb_path = tmp.path().join("fleet.duckdb");

    let solver = chain_a.address(Role::Solver);
    let user = chain_a.address(Role::User);
    let recipient = chain_a.address(Role::Recipient);
    let token6_a = chain_a.token6;
    let token6_b = chain_b.token6;
    let token18_a = chain_a.token18;

    let engine =
        FleetEngine::boot(&chains, &db.brokers, &duckdb_path, TraceMode::Off, None).await?;
    let holdings = all_holdings(&chains);

    // 1. Opening balances exist for all 12 holdings and equal the chain.
    engine
        .wait_for("pinned openings for every holding", WAIT, |state| {
            holdings
                .iter()
                .all(|(key, _)| state.relay.openings.get(key).is_some_and(|c| c.at.pinned))
                .then_some(())
        })
        .await?;
    for (key, _) in &holdings {
        let opening = engine.state.read().relay.openings[key].clone();
        let chain = chain_for(&chains, &key.asset);
        let on_chain = chain_balance(chain, key).await?;
        // The opening block might be a few blocks old; balances are untouched
        // so far, so the current value must equal the opening.
        assert_eq!(
            opening.balance.to_raw().unwrap(),
            raw(on_chain),
            "opening {key} must equal the chain balance"
        );
    }
    wait_balances_match(&engine, &holdings, "initial reconciliation").await?;

    // ---- solver simulator: the scripted scenario -------------------------
    // A. solver → user 100 RLB on A (order-independent outgoing transfer).
    let r_fund = chain_a
        .send_token(token6_a, Role::Solver, Role::User, units("100", 6))
        .await?;
    // B. user → solver 5 RLB on A (deposit of req-1).
    let r_deposit = chain_a
        .send_token(token6_a, Role::User, Role::Solver, units("5", 6))
        .await?;
    // C. solver → user 4.9 RLB on B (fill of req-1 and req-3).
    let r_fill = chain_b
        .send_token(token6_b, Role::Solver, Role::User, units("4.9", 6))
        .await?;
    // D. failed fill attempt on B (reverts; gas only) + refund 5 RLB on A.
    let r_failed = chain_b
        .send_failing_token(token6_b, Role::Solver, Role::User)
        .await?;
    let r_refund = chain_a
        .send_token(token6_a, Role::Solver, Role::User, units("5", 6))
        .await?;
    // E. user → solver 0.5 ETH on A (native deposit of req-4).
    let r_eth_deposit = chain_a
        .send_native(Role::User, Role::Solver, units("0.5", 18))
        .await?;
    // F. solver → solver2 1 RLA on A (two tracked wallets).
    let r_internal = chain_a
        .send_token(token18_a, Role::Solver, Role::Solver2, units("1", 18))
        .await?;
    // G. app-fee payout: solver → recipient 1.5 RLB on B.
    let r_payout = chain_b
        .send_token(token6_b, Role::Solver, Role::Recipient, units("1.5", 6))
        .await?;

    // Relay rows exactly as the solver writes them.
    db.write_order(&OrderSpec {
        request_id: "req-1".into(),
        status: "success".into(),
        user,
        origin_chain_id: CHAIN_A,
        destination_chain_id: CHAIN_B,
        in_txs: vec![TxRef::from_receipt(CHAIN_A, &r_deposit)],
        out_txs: vec![TxRef::from_receipt(CHAIN_B, &r_fill)],
        fail_reason: None,
    })
    .await?;
    db.write_order(&OrderSpec {
        request_id: "req-2".into(),
        status: "failure".into(),
        user,
        origin_chain_id: CHAIN_A,
        destination_chain_id: CHAIN_B,
        in_txs: vec![],
        out_txs: vec![
            TxRef::from_receipt(CHAIN_B, &r_failed),
            TxRef::from_receipt(CHAIN_A, &r_refund).refund(),
        ],
        fail_reason: Some("TRANSACTION_NOT_INCLUDED".into()),
    })
    .await?;
    // req-3 shares the fill transaction with req-1.
    db.write_order(&OrderSpec {
        request_id: "req-3".into(),
        status: "success".into(),
        user,
        origin_chain_id: CHAIN_A,
        destination_chain_id: CHAIN_B,
        in_txs: vec![],
        out_txs: vec![TxRef::from_receipt(CHAIN_B, &r_fill)],
        fail_reason: None,
    })
    .await?;
    db.write_order(&OrderSpec {
        request_id: "req-4".into(),
        status: "success".into(),
        user,
        origin_chain_id: CHAIN_A,
        destination_chain_id: CHAIN_B,
        in_txs: vec![TxRef::from_receipt(CHAIN_A, &r_eth_deposit)],
        out_txs: vec![],
        fail_reason: None,
    })
    .await?;

    // Internal ledger for the solver wallet: one reservation over two rows
    // (request id only in context_data), the releases, and a fee credit.
    for (chain_id, currency, delta, after) in [
        (CHAIN_A, token6_a, "-60000000", "940000000"),
        (CHAIN_B, token6_b, "-40000000", "960000000"),
    ] {
        db.write_balance_event(&BalanceEventSpec {
            chain_id,
            wallet: solver,
            currency,
            delta,
            balance_after: after,
            context: "set-pending-amount",
            request_id: "req-1",
            request_in_context: true,
        })
        .await?;
    }
    db.write_balance_event(&BalanceEventSpec {
        chain_id: CHAIN_B,
        wallet: solver,
        currency: token6_b,
        delta: "1500000",
        balance_after: "961500000",
        context: "pay-fees",
        request_id: "req-1",
        request_in_context: false,
    })
    .await?;
    for (chain_id, currency, delta, after) in [
        (CHAIN_A, token6_a, "60000000", "1000000000"),
        (CHAIN_B, token6_b, "40000000", "1001500000"),
    ] {
        db.write_balance_event(&BalanceEventSpec {
            chain_id,
            wallet: solver,
            currency,
            delta,
            balance_after: after,
            context: "unset-pending-amount",
            request_id: "req-1",
            request_in_context: true,
        })
        .await?;
    }
    db.write_balance(CHAIN_B, solver, token6_b, "1001500000")
        .await?;
    let payout_hash = harness::tx_hash_hex(&r_payout);
    db.write_claim(&ClaimSpec {
        claim_id: "0xclaim-1",
        wallet: solver,
        recipient,
        chain_id: CHAIN_B,
        currency: token6_b,
        amount: "1500000",
        tx_hash: None,
        status: "pending",
    })
    .await?;
    db.write_claim(&ClaimSpec {
        claim_id: "0xclaim-1",
        wallet: solver,
        recipient,
        chain_id: CHAIN_B,
        currency: token6_b,
        amount: "1500000",
        tx_hash: Some(payout_hash.clone()),
        status: "confirmed",
    })
    .await?;

    // ---- assertions ------------------------------------------------------
    let ids: Vec<ExecutionId> = vec![
        exec_id(&chain_a, &harness::tx_hash_hex(&r_fund)),
        exec_id(&chain_a, &harness::tx_hash_hex(&r_deposit)),
        exec_id(&chain_b, &harness::tx_hash_hex(&r_fill)),
        exec_id(&chain_b, &harness::tx_hash_hex(&r_failed)),
        exec_id(&chain_a, &harness::tx_hash_hex(&r_refund)),
        exec_id(&chain_a, &harness::tx_hash_hex(&r_eth_deposit)),
        exec_id(&chain_a, &harness::tx_hash_hex(&r_internal)),
        exec_id(&chain_b, &payout_hash),
    ];
    wait_executions_final(&engine, &ids, WAIT, "all scripted executions final").await?;
    wait_balances_match(&engine, &holdings, "reconciliation after the scenario").await?;

    {
        let state = engine.state.read();
        let relay = &state.relay;
        // 2. Roles and dedup.
        let fill = &relay.executions[&ids[2]];
        assert!(fill.roles.contains(&LegRole::Fill), "{fill:?}");
        assert_eq!(
            fill.order_refs
                .iter()
                .map(|r| r.as_str())
                .collect::<Vec<_>>(),
            vec!["req-1", "req-3"],
            "one fill referenced by two orders is one execution"
        );
        assert!(relay.executions[&ids[3]]
            .roles
            .contains(&LegRole::FailedAttempt));
        assert_eq!(relay.executions[&ids[3]].status, ExecutionStatus::Failed);
        assert!(relay.executions[&ids[4]].roles.contains(&LegRole::Refund));
        assert!(relay.executions[&ids[1]].roles.contains(&LegRole::Deposit));
        assert!(relay.executions[&ids[5]].roles.contains(&LegRole::Deposit));
        assert!(relay.executions[&ids[0]].roles.contains(&LegRole::Unlinked));
        assert!(relay.executions[&ids[6]].roles.contains(&LegRole::Unlinked));
        assert!(relay.executions[&ids[7]]
            .roles
            .contains(&LegRole::ClaimPayout));
        assert_eq!(
            relay.executions.len(),
            ids.len(),
            "exactly the scripted executions: {:?}",
            relay.executions.keys().collect::<Vec<_>>()
        );

        // 3. Exact movements.
        let sol_a = chain_a.relay_address(Role::Solver);
        let sol2_a = chain_a.relay_address(Role::Solver2);
        let sol_b = chain_b.relay_address(Role::Solver);
        let mut by_key: BTreeMap<(ExecutionId, String, String), String> = BTreeMap::new();
        for movement in relay.movements.values() {
            by_key.insert(
                (
                    movement.id.execution.clone(),
                    movement.wallet.to_string(),
                    movement.asset.to_string(),
                ),
                movement.delta.to_raw_delta().to_string(),
            );
        }
        let want = |id: &ExecutionId, wallet: &Address, asset: &AssetId, delta: &str| {
            let got = by_key
                .get(&(id.clone(), wallet.to_string(), asset.to_string()))
                .unwrap_or_else(|| {
                    panic!("missing movement {id} {wallet} {asset}; have {by_key:#?}")
                });
            assert_eq!(got, delta, "movement {id} {wallet} {asset}");
        };
        let fee = |r: &TransactionReceipt| format!("-{}", receipt_fee(r));
        let t6a = chain_a.asset(token6_a);
        let t6b = chain_b.asset(token6_b);
        let t18a = chain_a.asset(token18_a);
        want(&ids[0], &sol_a, &t6a, "-100000000");
        want(&ids[0], &sol_a, &chain_a.native(), &fee(&r_fund));
        want(&ids[1], &sol_a, &t6a, "5000000");
        want(&ids[2], &sol_b, &t6b, "-4900000");
        want(&ids[2], &sol_b, &chain_b.native(), &fee(&r_fill));
        // Failed transaction: gas only, no token movement.
        want(&ids[3], &sol_b, &chain_b.native(), &fee(&r_failed));
        assert!(
            !by_key.contains_key(&(ids[3].clone(), sol_b.to_string(), t6b.to_string())),
            "a reverted transfer must not move tokens"
        );
        want(&ids[4], &sol_a, &t6a, "-5000000");
        want(&ids[5], &sol_a, &chain_a.native(), "500000000000000000");
        want(&ids[6], &sol_a, &t18a, "-1000000000000000000");
        want(&ids[6], &sol2_a, &t18a, "1000000000000000000");
        want(&ids[7], &sol_b, &t6b, "-1500000");
        want(&ids[7], &sol_b, &chain_b.native(), &fee(&r_payout));

        // 4. opening + Σ movements == observed, for every holding.
        check_balance_sheet(&state, &holdings);

        // 6. Internal ledger.
        let reservation = &relay.internal.reservations["req-1"];
        assert_eq!(reservation.debits.len(), 2, "one reservation, two rows");
        assert_eq!(reservation.lifecycle, ReservationLifecycle::Released);
        let credit = relay
            .internal
            .events
            .values()
            .find(|e| e.context == "pay-fees")
            .expect("fee credit");
        assert_eq!(credit.delta.to_string(), "1.500000");
        let claim = &relay.internal.claims["0xclaim-1"];
        assert_eq!(claim.status, ClaimStatus::Confirmed);
        assert_eq!(claim.payout_execution.as_ref(), Some(&ids[7]));
        assert_eq!(claim.amount.to_string(), "1.500000");
    }

    // Independent oracle: chain balances now equal the tracker's latest.
    check_chain_oracle(&engine, &chains, &holdings).await?;

    // 5. An unobservable balance change becomes an exact discrepancy.
    let eth_key = chain_a.holding(Role::Solver, chain_a.native());
    let before = chain_a.native_balance(solver).await?;
    chain_a
        .set_native_balance(solver, before + units("1", 18))
        .await?;
    engine
        .wait_for("discrepancy of exactly 1 ETH", WAIT, |state| {
            let rec = state.relay.reconciliations.get(&eth_key)?;
            (rec.status == ReconciliationStatus::Discrepancy
                && rec.difference.to_string() == "1.000000000000000000")
                .then_some(())
        })
        .await?;
    // Put it back so the rest of the test reconciles again.
    chain_a.set_native_balance(solver, before).await?;
    engine
        .wait_for("holding reconciled again", WAIT, |state| {
            balances_match(state.relay.reconciliations.get(&eth_key)?).then_some(())
        })
        .await?;

    // Zero only the trade ledger. Acknowledgment means the boundary is durable.
    engine
        .wait_for("fresh balances before ledger reset", WAIT, |state| {
            state
                .relay
                .stale_chains(rengine_types::Timestamp::now())
                .is_empty()
                .then_some(())
        })
        .await?;
    let ledger_reset = engine.api.venue_configurator.reset_relay_exposure().await?;
    assert!(engine
        .state
        .read()
        .relay
        .trade_exposure(rengine_types::Timestamp::now())?
        .assets
        .is_empty());

    // 7. Restart without double counting.
    //
    // The activity cursors are rewound by 256 blocks on restart, which on
    // these young chains reaches back before the opening checkpoints: the
    // token deployments (constructor mints) become visible as *pre-baseline*
    // evidence. That is allowed; what must not change is anything counted:
    // openings, expected balances, covered movements, and every scripted
    // execution with its roles.
    let (executions_before, covered_before, openings_before, expected_before) = {
        let state = engine.state.read();
        let covered = state
            .relay
            .movements
            .values()
            .filter(|m| !m.pre_baseline)
            .map(|m| m.id.clone())
            .collect::<BTreeSet<_>>();
        let expected: BTreeMap<HoldingKey, Amount> = state
            .relay
            .reconciliations
            .iter()
            .map(|(k, r)| (k.clone(), r.expected))
            .collect();
        (
            state.relay.executions.clone(),
            covered,
            state.relay.openings.clone(),
            expected,
        )
    };
    engine.stop().await?;
    let engine =
        FleetEngine::boot(&chains, &db.brokers, &duckdb_path, TraceMode::Off, None).await?;
    wait_balances_match(&engine, &holdings, "reconciliation after restart").await?;
    assert_eq!(
        engine.state.read().relay.exposure_reset()?,
        Some(ledger_reset)
    );
    assert!(engine
        .state
        .read()
        .relay
        .trade_exposure(rengine_types::Timestamp::now())?
        .assets
        .is_empty());
    // Give the pollers a couple of ticks to re-read their overlap windows.
    sleep(Duration::from_secs(4)).await;
    {
        let state = engine.state.read();
        for (id, before) in &executions_before {
            let after = state
                .relay
                .executions
                .get(id)
                .unwrap_or_else(|| panic!("execution {id} lost across the restart"));
            assert_eq!(
                after.roles, before.roles,
                "roles of {id} changed across the restart"
            );
            assert_eq!(
                after.order_refs, before.order_refs,
                "order refs of {id} changed"
            );
        }
        for execution in state.relay.executions.values() {
            if !executions_before.contains_key(&execution.id) {
                let movements: Vec<_> = state
                    .relay
                    .movements
                    .values()
                    .filter(|m| m.id.execution == execution.id)
                    .collect();
                assert!(
                    !movements.is_empty() && movements.iter().all(|m| m.pre_baseline),
                    "newly discovered execution {} must only carry pre-baseline evidence: {movements:?}",
                    execution.id
                );
            }
        }
        let covered_after = state
            .relay
            .movements
            .values()
            .filter(|m| !m.pre_baseline)
            .map(|m| m.id.clone())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            covered_after, covered_before,
            "covered movements must not change across a restart"
        );
        assert_eq!(
            state.relay.openings, openings_before,
            "openings must not move"
        );
        for (key, expected) in &expected_before {
            let rec = &state.relay.reconciliations[key];
            assert_eq!(&rec.expected, expected, "expected balance of {key} changed");
            assert!(balances_match(rec), "{key}: {rec:?}");
            assert!(
                matches!(rec.status, ReconciliationStatus::Unverifiable(_)),
                "tracing is disabled: matching balances must not claim complete coverage"
            );
        }
    }
    let (executions_before, movements_before) = {
        let state = engine.state.read();
        (state.relay.executions.len(), state.relay.movements.len())
    };
    // New activity after the restart is tracked exactly once.
    let r_after = chain_a
        .send_token(token6_a, Role::Solver, Role::User, units("1", 6))
        .await?;
    let after_id = exec_id(&chain_a, &harness::tx_hash_hex(&r_after));
    wait_executions_final(
        &engine,
        from_ref(&after_id),
        WAIT,
        "post-restart transfer final",
    )
    .await?;
    wait_balances_match(&engine, &holdings, "reconciled after post-restart transfer").await?;
    {
        let state = engine.state.read();
        assert_eq!(state.relay.executions.len(), executions_before + 1);
        assert_eq!(
            state.relay.movements.len(),
            movements_before + 2,
            "token delta + gas fee"
        );
    }

    // 8. Reorg: a fill that disappears is excluded and the holding reconciles.
    let snapshot = chain_b.snapshot().await?;
    let r_reorged = chain_b
        .send_token(token6_b, Role::Solver, Role::User, units("0.7", 6))
        .await?;
    db.write_order(&OrderSpec {
        request_id: "req-5".into(),
        status: "success".into(),
        user,
        origin_chain_id: CHAIN_A,
        destination_chain_id: CHAIN_B,
        in_txs: vec![],
        out_txs: vec![TxRef::from_receipt(CHAIN_B, &r_reorged)],
        fail_reason: None,
    })
    .await?;
    let reorged_id = exec_id(&chain_b, &harness::tx_hash_hex(&r_reorged));
    engine
        .wait_for("reorged-to-be fill observed", WAIT, |state| {
            state
                .relay
                .executions
                .contains_key(&reorged_id)
                .then_some(())
        })
        .await?;
    assert!(chain_b.revert(snapshot).await?, "anvil_revert");
    chain_b.mine(4).await?;
    let t6b_key = chain_b.holding(Role::Solver, chain_b.asset(token6_b));
    engine
        .wait_for(
            "reorg detected and holding reconciled without the fill",
            WAIT,
            |state| {
                let reorged = state
                    .relay
                    .executions
                    .get(&reorged_id)
                    .is_some_and(|e| e.finality == Finality::Reorged);
                let gap = state
                    .relay
                    .coverage
                    .values()
                    .any(|g| matches!(g.kind, GapKind::ReorgDetected { .. }));
                let rec = state.relay.reconciliations.get(&t6b_key)?;
                (reorged && gap && balances_match(rec)).then_some(())
            },
        )
        .await?;
    let on_chain = chain_b.token_balance(token6_b, solver).await?;
    assert_eq!(
        engine.state.read().relay.latest[&t6b_key]
            .balance
            .to_raw()
            .unwrap(),
        raw(on_chain),
        "latest RLB balance on B after the reorg"
    );

    engine.stop().await?;
    drop(db);
    Ok(())
}

/// Ten minutes of real Relay trades (`fixtures/relay_trades_last_10m.jsonl`)
/// replayed on a fleet of the **real chains**: one anvil per chain id in the
/// capture, the solver-side tokens installed at their real addresses, the real
/// `currencies` rows, and nothing from the scripted scenario above. Every
/// execution, movement, exposure and fee figure below comes from the replay
/// alone.
///
/// Asserted, exactly: every replayed transaction is one execution with the
/// role its trade implies, linked to its request id, with the performed
/// amount as net solver delta (and the receipt's fee); no other execution
/// exists; per holding, the net of all replayed movements equals the plan's
/// totals; `opening + Σ movements == observed` for every holding; the chain
/// agrees. The solver's exposure per currency id equals the accumulation
/// hedges for every hedged leg. Printed: exposure per currency, pairs, fee
/// report, per-holding totals.
///
/// `RELAY_FLEET_CHAINS=4663,5042` restricts the fleet (and the trades) to those
/// chains; `RELAY_FLEET_TRADE_LIMIT=<n>` takes the first n trades.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs anvil + docker; run with --ignored"]
async fn relay_fleet_replay_real_trades() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,relay=info")),
        )
        .try_init();

    let mut fixture = trades::load()?;
    trades::select(&mut fixture)?;
    let specs = fixture.chain_specs()?;
    println!(
        "fleet: {} chains, {} currencies, {} trades",
        specs.len(),
        fixture.currencies.len(),
        fixture.trades.len()
    );
    let mut owned = Vec::with_capacity(specs.len());
    for spec in &specs {
        owned.push(Chain::start_real(spec).await?);
    }
    let chains: Vec<&Chain> = owned.iter().collect();
    let db = FleetKafka::start().await?;
    db.insert_currencies(&fixture.currency_rows()?).await?;
    let tmp = TempDir::new()?;
    let duckdb_path = tmp.path().join("fleet-replay.duckdb");
    let engine =
        FleetEngine::boot(&chains, &db.brokers, &duckdb_path, TraceMode::Off, None).await?;
    // Automine: one block per chain so the readers see a head before any trade.
    for chain in &chains {
        chain.mine(1).await?;
    }
    let holdings = all_holdings(&chains);
    println!("tracked holdings: {}", holdings.len());

    engine
        .wait_for("pinned openings for every holding", REPLAY_WAIT, |state| {
            holdings
                .iter()
                .all(|(key, _)| state.relay.openings.get(key).is_some_and(|c| c.at.pinned))
                .then_some(())
        })
        .await?;
    engine
        .wait_for("initial reconciliation", REPLAY_WAIT, |state| {
            holdings
                .iter()
                .all(|(key, _)| {
                    state
                        .relay
                        .reconciliations
                        .get(key)
                        .is_some_and(balances_match)
                })
                .then_some(())
        })
        .await?;

    let replay = trades::replay(&chains, &db, fixture).await?;
    println!("replay: {}", replay.describe());
    println!("{}", replay.pair_table()?);
    let expected = replay.expectations(&chains)?;
    let ids: Vec<ExecutionId> = expected.iter().map(|e| e.id.clone()).collect();
    wait_executions_final(&engine, &ids, REPLAY_WAIT, "all replayed executions final").await?;
    engine
        .wait_for("reconciliation after the replay", REPLAY_WAIT, |state| {
            holdings
                .iter()
                .all(|(key, _)| {
                    state
                        .relay
                        .reconciliations
                        .get(key)
                        .is_some_and(balances_match)
                })
                .then_some(())
        })
        .await?;

    {
        let state = engine.state.read();
        let relay = &state.relay;
        let mut per_execution: BTreeMap<(ExecutionId, Address, AssetId), i128> = BTreeMap::new();
        let mut per_holding: BTreeMap<(Address, AssetId), i128> = BTreeMap::new();
        for movement in relay.movements.values() {
            if movement.pre_baseline {
                continue;
            }
            let delta: i128 = movement.delta.to_raw_delta().to_string().parse()?;
            *per_execution
                .entry((
                    movement.id.execution.clone(),
                    movement.wallet.clone(),
                    movement.asset.clone(),
                ))
                .or_default() += delta;
            *per_holding
                .entry((movement.wallet.clone(), movement.asset.clone()))
                .or_default() += delta;
        }
        for want in &expected {
            let execution = relay
                .executions
                .get(&want.id)
                .unwrap_or_else(|| panic!("replayed execution {} missing", want.id));
            assert!(
                execution.roles.contains(&want.role),
                "{}: roles {:?} lack {:?} (order {:?})",
                want.id,
                execution.roles,
                want.role,
                want.request_id
            );
            assert_eq!(execution.status, want.status, "status of {}", want.id);
            if let Some(request_id) = &want.request_id {
                assert!(
                    execution
                        .order_refs
                        .iter()
                        .any(|r| r.as_str() == request_id),
                    "{}: order refs {:?} lack {request_id}",
                    want.id,
                    execution.order_refs
                );
            }
            for ((wallet, asset), delta) in &want.solver_deltas {
                let got = per_execution
                    .get(&(want.id.clone(), wallet.clone(), asset.clone()))
                    .copied()
                    .unwrap_or(0);
                assert_eq!(
                    got, *delta,
                    "net movement of {wallet} {asset} in {} (order {:?})",
                    want.id, want.request_id
                );
            }
        }
        assert_eq!(
            relay.executions.len(),
            expected.len(),
            "exactly the replayed executions, nothing else"
        );
        let totals = replay.holding_totals(&chains)?;
        println!("{}", trades::holding_table(&chains, &totals));
        for ((wallet, asset), want) in &totals {
            let got = per_holding
                .get(&(wallet.clone(), asset.clone()))
                .copied()
                .unwrap_or(0);
            assert_eq!(got, *want, "net replayed movement of {wallet} {asset}");
        }
        for ((wallet, asset), got) in &per_holding {
            assert!(
                totals.contains_key(&(wallet.clone(), asset.clone())) || *got == 0,
                "unexpected net movement {got} of {wallet} {asset}"
            );
        }
        check_balance_sheet(&state, &holdings);
    }
    check_chain_oracle(&engine, &chains, &holdings).await?;

    // Exposure per currency id and the fee identities.
    let exposure = replay.exposure()?;
    let exposure_table = trades::Replay::exposure_table(&exposure);
    println!("{exposure_table}");
    let fees = replay.fee_report()?;
    let fee_table = fees.table(&chains);
    println!("{fee_table}");

    // Dump the engine's state after the replay for inspection:
    // `RELAY_FLEET_STATE_DIR` (default `<workspace>/target/relay-fleet-state`).
    {
        let dir = env::var("RELAY_FLEET_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/relay-fleet-state")
            });
        fs::create_dir_all(&dir)?;
        let state = engine.state.read();
        fs::write(
            dir.join("summary.json"),
            serde_json::to_vec_pretty(&state.relay.summary())?,
        )?;
        fs::write(
            dir.join("state.json"),
            serde_json::to_vec_pretty(&state.relay)?,
        )?;
        let mut report = format!("{}\n\n", replay.describe());
        report.push_str(&replay.pair_table()?);
        report.push('\n');
        report.push_str(&exposure_table);
        report.push('\n');
        report.push_str(&fee_table);
        report.push('\n');
        report.push_str(&trades::holding_table(
            &chains,
            &replay.holding_totals(&chains)?,
        ));
        fs::write(dir.join("report.txt"), report)?;
        println!("engine state after the replay written to {}", dir.display());
    }
    assert!(
        fees.hedge_recv_off.is_empty() && fees.hedge_pay_off.is_empty(),
        "accumulation hedges must equal the performed solver-side amounts: {:?} {:?}",
        fees.hedge_recv_off,
        fees.hedge_pay_off
    );

    engine.stop().await?;
    drop(db);
    Ok(())
}

/// Exercises the actual broker without chain RPC: complete bootstrap, restart
/// backlog, all partitions, retention bounds and poison-record refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker"]
async fn relay_kafka_bootstrap_restart_and_failure_boundaries() -> Result<()> {
    use relay::{
        kafka::{decode::Row, KafkaSource, Projection},
        source::BalanceRow,
    };
    use rengine_types::relay::RelayAction;
    use serde_json::json;
    let broker = FleetKafka::start().await?;
    let config = rengine_config::RelayKafkaConfig {
        brokers: broker.brokers.clone(),
        topic_prefix: "fleet.public".into(),
        group_id: "bootstrap-test".into(),
        liquidity_operations_topic: None,
        startup_timeout: Duration::from_secs(30),
        properties: Default::default(),
    };
    let source = KafkaSource::connect(&config, false, &BTreeMap::new()).await?;
    assert_eq!(source.projection.currencies()?.len(), 6);
    assert_eq!(
        source.projection.offsets.len(),
        12,
        "all partitions of all six required topics"
    );
    let cursors = source
        .snapshot_actions()?
        .into_iter()
        .map(|a| {
            let RelayAction::SetCursor(c) = a else {
                panic!()
            };
            (c.name.clone(), c)
        })
        .collect();
    drop(source);
    let wallet: EvmAddress = "0x1111111111111111111111111111111111111111".parse()?;
    let amount = "999999999999999999999999999999999999999999999999999999999999999999999999999999";
    broker
        .write_balance(CHAIN_A, wallet, EvmAddress::ZERO, amount)
        .await?;
    let source = KafkaSource::connect(&config, false, &cursors).await?;
    assert!(source.caught_up().await?);
    let balance = source
        .projection
        .rows
        .values()
        .find(|r| r.table == "balances")
        .unwrap();
    assert!(
        matches!(relay::kafka::decode::decode("balances",&balance.row)?,Row::Balance(BalanceRow{amount:a,..}) if a == amount)
    );
    let saved: BTreeMap<_, _> = source
        .snapshot_actions()?
        .into_iter()
        .map(|a| {
            let RelayAction::SetCursor(c) = a else {
                panic!()
            };
            (c.name.clone(), c)
        })
        .collect();
    let balance = balance.row.clone();
    drop(source);
    // No automatic latest/earliest fallback when an offset is outside retention.
    let mut invalid = saved.clone();
    let RelayAction::SetCursor(offset) =
        Projection::offset_action("fleet.public.balances", 0, i64::MAX)
    else {
        panic!()
    };
    invalid.insert(offset.name.clone(), offset);
    assert!(KafkaSource::connect(&config, false, &invalid)
        .await
        .is_err());
    // A poison record never replaces the last durable offset or disappears on restart.
    let key = json!({"chain_id":balance["chain_id"],"wallet":balance["wallet"],"currency":balance["currency"]});
    let mut bad = balance;
    bad["amount"] = json!(1.5);
    broker
        .publish("balances", key, json!({"op":"u","after":bad}))
        .await?;
    assert!(KafkaSource::connect(&config, false, &saved).await.is_err());
    assert!(KafkaSource::connect(&config, false, &saved).await.is_err());
    Ok(())
}
