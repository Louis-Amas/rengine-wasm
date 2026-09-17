use rengine_types::{relay::*, Timestamp};
use std::collections::BTreeSet;

fn wallet() -> Address {
    Address::evm("0x1111111111111111111111111111111111111111").unwrap()
}
fn key() -> HoldingKey {
    HoldingKey {
        wallet: wallet(),
        asset: AssetId::native(1),
    }
}
fn amount(raw: &str) -> Amount {
    Amount::from_raw(&RawUnits::parse(raw).unwrap(), 18).unwrap()
}
fn checkpoint(block: u64, raw: &str) -> RelayAction {
    RelayAction::BalanceObserved(BalanceCheckpoint {
        key: key(),
        balance: amount(raw),
        at: ChainPoint {
            number: block,
            pinned: true,
            hash: None,
        },
        observed_at: Timestamp::now(),
        source: ObservationSource::EvmRpc,
    })
}
fn execution(block: u64, status: ExecutionStatus) -> Execution {
    Execution {
        block_hash: None,
        id: ExecutionId {
            chain_id: 1,
            tx: TxId::evm(&format!("0x{:064x}", 1)).unwrap(),
        },
        block,
        timestamp: None,
        status,
        fee: None,
        fee_included_in_movements: false,
        finality: Finality::Final,
        order_refs: BTreeSet::new(),
        roles: BTreeSet::new(),
        discovered_via: BTreeSet::new(),
        gaps: BTreeSet::new(),
    }
}
fn observation(block: u64, raw: &str) -> RelayAction {
    let execution = execution(block, ExecutionStatus::Success);
    let movement = Movement {
        id: MovementId {
            execution: execution.id.clone(),
            source: MovementSource::EvmCallValue,
            wallet: wallet(),
        },
        wallet: wallet(),
        asset: AssetId::native(1),
        delta: amount(raw),
        kind: MovementKind::Transfer,
        counterparty: None,
        block,
        pre_baseline: false,
    };
    RelayAction::ExecutionObserved {
        execution,
        movements: vec![movement],
    }
}

#[test]
fn changed_payload_must_not_be_silently_ignored() {
    let mut state = RelayState::default();
    state.apply(observation(101, "100"), Timestamp::now());
    let events = state.apply(observation(101, "200"), Timestamp::now());
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RelayEvent::Coverage(_)))
            || state.executions.values().any(|e| !e.gaps.is_empty()),
        "changed amount was silently ignored; stored delta={}",
        state.movements.values().next().unwrap().delta
    );
}

#[test]
fn reorg_checkpoint_invalidation_must_survive_recovery() {
    let mut live = RelayState::default();
    let mut events = live.apply(checkpoint(100, "1000"), Timestamp::now());
    events.extend(live.apply(
        RelayAction::ReorgDetected {
            chain_id: 1,
            from_block: 100,
        },
        Timestamp::now(),
    ));
    events.extend(live.apply(checkpoint(110, "900"), Timestamp::now()));
    let mut recovered = RelayState::default();
    for event in events {
        recovered.restore_event(event);
    }
    assert_eq!(
        recovered.openings[&key()].at.number,
        live.openings[&key()].at.number,
        "orphaned opening resurrected on recovery"
    );
}

#[test]
fn missing_history_must_prevent_complete_reconciliation() {
    let mut state = RelayState::default();
    state.apply(checkpoint(100, "1000"), Timestamp::now());
    state.apply(
        RelayAction::CoverageGap(CoverageGap::new(
            CoverageScope::Wallet(WalletKey {
                chain_id: 1,
                wallet: wallet(),
            }),
            GapKind::MissingHistory { from: 101, to: 110 },
            "scan failed in reconciliation interval",
            Timestamp::now(),
        )),
        Timestamp::now(),
    );
    state.apply(checkpoint(110, "1000"), Timestamp::now());
    let rec = &state.reconciliations[&key()];
    assert_ne!(
        rec.status,
        ReconciliationStatus::Reconciled,
        "zero difference was accepted despite missing history: {:?}",
        rec.caveats
    );
}

#[test]
fn failed_reinclusion_must_not_restore_orphaned_principal() {
    let mut state = RelayState::default();
    state.apply(checkpoint(100, "1000"), Timestamp::now());
    state.apply(observation(101, "100"), Timestamp::now());
    state.apply(
        RelayAction::ReorgDetected {
            chain_id: 1,
            from_block: 101,
        },
        Timestamp::now(),
    );
    state.apply(
        RelayAction::ExecutionObserved {
            execution: execution(102, ExecutionStatus::Failed),
            movements: vec![],
        },
        Timestamp::now(),
    );
    state.apply(checkpoint(110, "1000"), Timestamp::now());
    assert_eq!(
        state.reconciliations[&key()].expected,
        amount("1000"),
        "failed canonical receipt resurrected successful orphan's principal"
    );
}

#[test]
fn same_height_replacement_uses_new_asset_and_amount() {
    let mut state = RelayState::default();
    let RelayAction::ExecutionObserved {
        mut execution,
        mut movements,
    } = observation(101, "100")
    else {
        unreachable!()
    };
    execution.block_hash = Some("old".into());
    state.apply(
        RelayAction::ExecutionObserved {
            execution: execution.clone(),
            movements: movements.clone(),
        },
        Timestamp::now(),
    );
    execution.block_hash = Some("new".into());
    movements[0].asset = AssetId::token(1, wallet());
    movements[0].delta = amount("200");
    let events = state.apply(
        RelayAction::ExecutionObserved {
            execution,
            movements,
        },
        Timestamp::now(),
    );
    assert!(events
        .iter()
        .any(|e| matches!(e, RelayEvent::MovementsInvalidated(_))));
    assert_eq!(state.movements.len(), 1);
    let stored = state.movements.values().next().unwrap();
    assert_eq!(stored.asset, AssetId::token(1, wallet()));
    assert_eq!(stored.delta, amount("200"));
}

#[test]
fn failed_reinclusion_keeps_only_the_new_gas_cost() {
    let mut state = RelayState::default();
    state.apply(checkpoint(100, "1000"), Timestamp::now());
    let RelayAction::ExecutionObserved {
        mut execution,
        mut movements,
    } = observation(101, "100")
    else {
        unreachable!()
    };
    execution.fee = Some(ExecutionFee {
        payer: wallet(),
        asset: AssetId::native(1),
        amount: amount("10"),
    });
    let mut gas = movements[0].clone();
    gas.id.source = MovementSource::EvmGasFee;
    gas.kind = MovementKind::Fee;
    gas.delta = amount("10").checked_neg().unwrap();
    movements.push(gas.clone());
    state.apply(
        RelayAction::ExecutionObserved {
            execution: execution.clone(),
            movements,
        },
        Timestamp::now(),
    );
    state.apply(
        RelayAction::ReorgDetected {
            chain_id: 1,
            from_block: 101,
        },
        Timestamp::now(),
    );
    execution.block = 102;
    execution.status = ExecutionStatus::Failed;
    execution.fee.as_mut().unwrap().amount = amount("20");
    gas.delta = amount("20").checked_neg().unwrap();
    state.apply(
        RelayAction::ExecutionObserved {
            execution,
            movements: vec![gas],
        },
        Timestamp::now(),
    );
    state.apply(checkpoint(110, "980"), Timestamp::now());
    assert_eq!(state.movements.len(), 1);
    assert_eq!(state.reconciliations[&key()].expected, amount("980"));
    assert_eq!(
        state.reconciliations[&key()].status,
        ReconciliationStatus::Reconciled
    );
}

#[test]
fn identical_replay_is_a_noop_and_changed_asset_is_a_conflict() {
    let mut state = RelayState::default();
    state.apply(observation(101, "100"), Timestamp::now());
    let events = state.apply(observation(101, "100"), Timestamp::now());
    assert!(!events
        .iter()
        .any(|e| matches!(e, RelayEvent::Movement(_) | RelayEvent::Coverage(_))));
    let RelayAction::ExecutionObserved {
        execution,
        mut movements,
    } = observation(101, "100")
    else {
        unreachable!()
    };
    movements[0].asset = AssetId::token(1, wallet());
    state.apply(
        RelayAction::ExecutionObserved {
            execution,
            movements,
        },
        Timestamp::now(),
    );
    assert_eq!(
        state.movements.values().next().unwrap().asset,
        AssetId::native(1)
    );
    assert!(state
        .coverage
        .values()
        .any(|g| g.kind == GapKind::PayloadConflict));
}

#[test]
fn gap_arriving_after_reconciliation_invalidates_it_but_preopening_gap_does_not() {
    let mut state = RelayState::default();
    state.apply(checkpoint(100, "1000"), Timestamp::now());
    state.apply(checkpoint(110, "1000"), Timestamp::now());
    for (from, to, incomplete) in [(0, 100, false), (101, 110, true)] {
        state.apply(
            RelayAction::CoverageGap(CoverageGap::new(
                CoverageScope::Wallet(WalletKey {
                    chain_id: 1,
                    wallet: wallet(),
                }),
                GapKind::MissingHistory { from, to },
                "missing range",
                Timestamp::now(),
            )),
            Timestamp::now(),
        );
        assert_eq!(
            matches!(
                state.reconciliations[&key()].status,
                ReconciliationStatus::Unverifiable(_)
            ),
            incomplete
        );
    }
}

#[test]
fn pending_execution_blocks_but_transient_source_failure_is_only_a_caveat() {
    let mut state = RelayState::default();
    state.apply(checkpoint(100, "1000"), Timestamp::now());
    let RelayAction::ExecutionObserved {
        mut execution,
        movements,
    } = observation(101, "100")
    else {
        unreachable!()
    };
    execution.finality = Finality::Pending { confirmations: 0 };
    state.apply(
        RelayAction::ExecutionObserved {
            execution,
            movements,
        },
        Timestamp::now(),
    );
    state.apply(checkpoint(110, "1100"), Timestamp::now());
    assert!(matches!(
        state.reconciliations[&key()].status,
        ReconciliationStatus::Unverifiable(_)
    ));
    state.apply(observation(101, "100"), Timestamp::now());
    assert_eq!(
        state.reconciliations[&key()].status,
        ReconciliationStatus::Reconciled
    );
    state.apply(
        RelayAction::CoverageGap(CoverageGap::new(
            CoverageScope::Source("chain:1".into()),
            GapKind::RpcError,
            "scan unavailable",
            Timestamp::now(),
        )),
        Timestamp::now(),
    );
    // A transient failure is retried by the pollers; it is reported but must
    // not pin the holding to `Unverifiable` for the rest of its life.
    let rec = &state.reconciliations[&key()];
    assert_eq!(rec.status, ReconciliationStatus::Reconciled);
    assert!(rec.caveats.iter().any(|c| c.contains("scan unavailable")));
}

#[test]
fn pending_execution_of_another_asset_does_not_block_this_holding() {
    let mut state = RelayState::default();
    state.apply(checkpoint(100, "1000"), Timestamp::now());
    let RelayAction::ExecutionObserved {
        mut execution,
        mut movements,
    } = observation(101, "100")
    else {
        unreachable!()
    };
    execution.finality = Finality::Pending { confirmations: 0 };
    movements[0].asset = AssetId::token(1, wallet());
    state.apply(
        RelayAction::ExecutionObserved {
            execution,
            movements,
        },
        Timestamp::now(),
    );
    state.apply(checkpoint(110, "1000"), Timestamp::now());
    assert_eq!(
        state.reconciliations[&key()].status,
        ReconciliationStatus::Reconciled
    );
}

#[test]
fn late_commit_gap_is_resolved_when_the_execution_arrives() {
    let mut state = RelayState::default();
    let RelayAction::ExecutionObserved { execution, .. } = observation(101, "100") else {
        unreachable!()
    };
    let gap = CoverageGap::new(
        CoverageScope::Execution(execution.id.clone()),
        GapKind::LateCommit,
        "chain does not know the transaction yet",
        Timestamp::now(),
    );
    let gap_key = gap.key();
    state.apply(RelayAction::CoverageGap(gap), Timestamp::now());
    assert!(state.coverage.contains_key(&gap_key));
    let events = state.apply(observation(101, "100"), Timestamp::now());
    assert!(!state.coverage.contains_key(&gap_key));
    assert!(events
        .iter()
        .any(|e| matches!(e, RelayEvent::CoverageResolved(k) if k.as_str() == gap_key)));
    let mut recovered = RelayState::default();
    recovered.restore_event(RelayEvent::Coverage(CoverageGap::new(
        CoverageScope::Execution(execution.id),
        GapKind::LateCommit,
        "chain does not know the transaction yet",
        Timestamp::now(),
    )));
    recovered.restore_event(RelayEvent::CoverageResolved(gap_key.clone().into()));
    assert!(!recovered.coverage.contains_key(&gap_key));
}

#[test]
fn unchanged_reconciliation_is_not_re_emitted() {
    let mut state = RelayState::default();
    state.apply(checkpoint(100, "1000"), Timestamp::now());
    state.apply(observation(101, "100"), Timestamp::now());
    state.apply(checkpoint(110, "1100"), Timestamp::now());
    let before = state.reconciliations[&key()].clone();
    // A repeat of a known gap and an identical re-observation change
    // nothing about the outcome: no reconciliation row is rewritten.
    let gap = CoverageGap::new(
        CoverageScope::Source("relay_sql".into()),
        GapKind::RpcError,
        "orders_updated_since failed",
        Timestamp::now(),
    );
    state.apply(RelayAction::CoverageGap(gap.clone()), Timestamp::now());
    let mut events = state.apply(RelayAction::CoverageGap(gap), Timestamp::now());
    events.extend(state.apply(observation(101, "100"), Timestamp::now()));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, RelayEvent::Reconciliation(_))),
        "{events:?}"
    );
    let after = &state.reconciliations[&key()];
    assert_eq!(after.status, ReconciliationStatus::Reconciled);
    assert_ne!(after.caveats, before.caveats, "the new gap is still reported");
}
