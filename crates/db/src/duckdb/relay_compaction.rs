use anyhow::{ensure, Result};
use duckdb::{params, Connection};
use rengine_types::{
    relay::{compaction::recovery_key, *},
    Timestamp,
};

pub(super) const CREATE_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS relay_recovery_snapshot (
    singleton BOOLEAN PRIMARY KEY, payload_json VARCHAR NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_export_receipt (
    event_key VARCHAR PRIMARY KEY, required_sequence BIGINT NOT NULL
);
"#;

pub(super) fn load(conn: &Connection) -> Result<RecoverySnapshot> {
    let mut stmt =
        conn.prepare("SELECT payload_json FROM relay_recovery_snapshot WHERE singleton = true")?;
    let mut rows = stmt.query([])?;
    let snapshot = if let Some(row) = rows.next()? {
        serde_json::from_str::<RecoverySnapshot>(&row.get::<_, String>(0)?)?
    } else {
        RecoverySnapshot::default()
    };
    ensure!(
        snapshot.version == 1,
        "unsupported Relay recovery snapshot version {}",
        snapshot.version
    );
    Ok(snapshot)
}

fn watermark(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT through_sequence FROM analytics_export_progress WHERE singleton = true",
        [],
        |r| r.get(0),
    )?)
}

pub(super) fn candidates(conn: &Connection, before: Timestamp) -> Result<CompactionCandidates> {
    let through = watermark(conn)?;
    let mut result = CompactionCandidates::default();
    let mut stmt = conn.prepare("SELECT event_key FROM relay_export_receipt WHERE required_sequence > 0 AND required_sequence <= ?")?;
    for row in stmt.query_map([through], |r| r.get::<_, String>(0))? {
        result.exported.insert(row?);
    }
    let mut stmt = conn.prepare(
        "SELECT c.chain_id, max(c.block) FROM relay_checkpoint c
         JOIN relay_export_receipt r ON r.event_key = 'checkpoint|' || c.asset || '|' || c.wallet || '|' || CAST(c.block AS VARCHAR)
         WHERE c.pinned AND c.observed_at <= CAST(? AS TIMESTAMP) AND r.required_sequence > 0 AND r.required_sequence <= ? GROUP BY c.chain_id"
    )?;
    for row in stmt.query_map(
        params![
            chrono::DateTime::<chrono::Utc>::from(before).to_rfc3339(),
            through
        ],
        |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)),
    )? {
        let (chain, block) = row?;
        result.old_checkpoint_blocks.insert(chain, block);
    }
    // More than the opening and latest checkpoint for a holding: there may
    // be a backlog even when the chain boundary has not advanced.
    result.has_prunable_checkpoints = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM relay_checkpoint GROUP BY chain_id, asset, wallet HAVING count(*) > 2)", [], |r| r.get(0))?;
    Ok(result)
}

/// Exact serialized row comparison plus an export receipt protects against both
/// concurrent updates and acknowledged older versions of an unexported new row.
fn row_operation(conn: &Connection, event: &RelayEvent, delete: bool) -> Result<Option<String>> {
    let (table, predicate, values) = match event {
        RelayEvent::Execution(e) => ("relay_execution", "chain_id = CAST(? AS UBIGINT) AND tx_id = ?", vec![e.id.chain_id.to_string(), e.id.tx.to_string()]),
        RelayEvent::Movement(m) => ("relay_movement", "chain_id = CAST(? AS UBIGINT) AND tx_id = ? AND position = ? AND wallet = ?", vec![m.id.execution.chain_id.to_string(), m.id.execution.tx.to_string(), m.id.source.to_string(), m.wallet.to_string()]),
        RelayEvent::Order(o) => ("relay_order", "request_id = ?", vec![o.request_id.to_string()]),
        RelayEvent::Checkpoint(c) => ("relay_checkpoint", "chain_id = CAST(? AS UBIGINT) AND wallet = ? AND asset = ? AND block = CAST(? AS UBIGINT)", vec![c.key.chain_id().to_string(), c.key.wallet.to_string(), c.key.asset.to_string(), c.at.number.to_string()]),
        RelayEvent::Cursor(c) => ("relay_cursor", "name = ?", vec![c.name.to_string()]),
        _ => anyhow::bail!("unsupported compaction event"),
    };
    if delete {
        conn.execute(
            &format!("DELETE FROM {table} WHERE {predicate}"),
            duckdb::params_from_iter(values),
        )?;
        Ok(None)
    } else {
        let mut stmt = conn.prepare(&format!(
            "SELECT payload_json FROM {table} WHERE {predicate}"
        ))?;
        let mut rows = stmt.query(duckdb::params_from_iter(values))?;
        Ok(rows.next()?.map(|r| r.get(0)).transpose()?)
    }
}

fn exported(conn: &Connection, event: &RelayEvent, through: i64) -> Result<bool> {
    let key = recovery_key(event).ok_or_else(|| anyhow::anyhow!("unsupported compaction event"))?;
    let n: i64 = conn.query_row("SELECT count(*) FROM relay_export_receipt WHERE event_key = ? AND required_sequence > 0 AND required_sequence <= ?", params![key, through], |r| r.get(0))?;
    Ok(n == 1)
}

pub(super) fn compact(conn: &mut Connection, plan: CompactionPlan) -> Result<bool> {
    let tx = conn.transaction()?;
    let previous = load(&tx)?;
    ensure!(
        plan.snapshot.version == 1 && plan.snapshot.generation == plan.previous_generation + 1,
        "invalid recovery snapshot generation"
    );
    if previous.generation != plan.previous_generation {
        return Ok(false);
    }
    let through = watermark(&tx)?;
    for event in &plan.remove {
        if !exported(&tx, event, through)?
            || row_operation(&tx, event, false)? != Some(serde_json::to_string(event)?)
        {
            return Ok(false);
        }
    }
    // Openings/latest must not change between planning and committing. They
    // define exactly which movement deltas were folded into the snapshot.
    for cp in &plan.keep_checkpoints {
        let event = RelayEvent::Checkpoint(cp.clone());
        if row_operation(&tx, &event, false)? != Some(serde_json::to_string(&event)?) {
            return Ok(false);
        }
    }
    for cursor in &plan.remove_cursors {
        let event = RelayEvent::Cursor(cursor.clone());
        if row_operation(&tx, &event, false)? != Some(serde_json::to_string(&event)?) {
            return Ok(false);
        }
    }
    let mut remove = plan.remove;
    // Historical checkpoints are not kept in RAM. Select only exported rows,
    // then preserve the opening/latest evidence needed by recovery.
    for (chain, floor) in &plan.snapshot.through_blocks {
        let mut stmt = tx.prepare(
            "SELECT c.payload_json FROM relay_checkpoint c JOIN relay_export_receipt r
             ON r.event_key = 'checkpoint|' || c.asset || '|' || c.wallet || '|' || CAST(c.block AS VARCHAR)
             WHERE c.chain_id = ? AND c.block <= ? AND c.observed_at <= CAST(? AS TIMESTAMP)
               AND r.required_sequence > 0 AND r.required_sequence <= ? LIMIT 10000"
        )?;
        for row in stmt.query_map(
            params![
                chain,
                floor,
                chrono::DateTime::<chrono::Utc>::from(plan.before).to_rfc3339(),
                through
            ],
            |r| r.get::<_, String>(0),
        )? {
            let event: RelayEvent = serde_json::from_str(&row?)?;
            if let RelayEvent::Checkpoint(cp) = &event {
                if !plan
                    .keep_checkpoints
                    .iter()
                    .any(|keep| keep.key == cp.key && keep.at.number == cp.at.number)
                {
                    remove.push(event);
                }
            }
        }
    }
    tx.execute("INSERT INTO relay_recovery_snapshot VALUES (true, ?) ON CONFLICT (singleton) DO UPDATE SET payload_json = excluded.payload_json", [serde_json::to_string(&plan.snapshot)?])?;
    for event in &remove {
        row_operation(&tx, event, true)?;
        tx.execute(
            "DELETE FROM relay_export_receipt WHERE event_key = ?",
            [recovery_key(event).unwrap()],
        )?;
    }
    for cursor in plan.remove_cursors {
        row_operation(&tx, &RelayEvent::Cursor(cursor), true)?;
    }
    tx.commit()?;
    if let Err(error) = conn.execute_batch("CHECKPOINT") {
        tracing::warn!(%error, "Relay compaction committed; DuckDB checkpoint will retry later");
    }
    Ok(true)
}
#[cfg(test)]
mod tests {
    use super::super::DuckDb;
    use super::*;
    use chrono::{TimeZone, Utc};
    use rengine_interfaces::db::RelayRepository;
    use std::collections::{BTreeMap, BTreeSet};

    fn ts(secs: i64) -> Timestamp {
        Utc.timestamp_opt(secs, 0).unwrap().into()
    }
    fn now() -> Timestamp {
        ts(1_700_200_000)
    }
    fn old() -> Timestamp {
        ts(1_700_000_000)
    }
    fn cutoff() -> Timestamp {
        ts(1_700_100_000)
    }
    fn amount(raw: &str) -> Amount {
        Amount::from_raw(&RawUnits::parse(raw).unwrap(), 6).unwrap()
    }
    fn key() -> HoldingKey {
        HoldingKey {
            wallet: Address::evm("0x1111111111111111111111111111111111111111").unwrap(),
            asset: AssetId::native(1),
        }
    }
    fn cp(block: u64, balance: &str, at: Timestamp) -> BalanceCheckpoint {
        BalanceCheckpoint {
            key: key(),
            balance: amount(balance),
            at: ChainPoint {
                number: block,
                hash: Some(format!("block{block}").into()),
                pinned: true,
            },
            observed_at: at,
            source: ObservationSource::EvmMulticall,
        }
    }
    fn trade(n: u64, block: u64, at: Timestamp) -> (Execution, Movement, OrderLink) {
        let id = ExecutionId {
            chain_id: 1,
            tx: TxId::evm(&format!("0x{n:064x}")).unwrap(),
        };
        let request = format!("request{n}");
        let execution = Execution {
            id: id.clone(),
            block,
            block_hash: Some(format!("block{block}").into()),
            timestamp: Some(at),
            status: ExecutionStatus::Success,
            fee: None,
            fee_included_in_movements: false,
            finality: Finality::Final,
            order_refs: BTreeSet::from([request.clone().into()]),
            roles: BTreeSet::from([LegRole::Fill]),
            discovered_via: BTreeSet::from([DiscoverySource::RelayOrder]),
            gaps: BTreeSet::new(),
        };
        let movement = Movement {
            id: MovementId {
                execution: id.clone(),
                source: MovementSource::EvmLog { log_index: 0 },
                wallet: key().wallet.clone(),
            },
            wallet: key().wallet,
            asset: key().asset,
            delta: amount("10"),
            kind: MovementKind::Transfer,
            counterparty: None,
            block,
            pre_baseline: false,
        };
        let order = OrderLink {
            request_id: request.into(),
            status: "success".into(),
            origin_chain_id: Some(1),
            destination_chain_id: Some(1),
            user: None,
            recipient: None,
            sponsor: None,
            fail_reason: None,
            legs: vec![OrderLeg {
                role: LegRole::Fill,
                chain_id: 1,
                tx: id.tx,
                block: Some(block),
                status: ExecutionStatus::Success,
            }],
            source_updated_at: at,
        };
        (execution, movement, order)
    }
    fn apply_trade(state: &mut RelayState, n: u64, block: u64, at: Timestamp) -> Vec<RelayEvent> {
        let (execution, movement, order) = trade(n, block, at);
        let mut events = state.apply(RelayAction::OrderUpserted(order), now());
        events.extend(state.apply(
            RelayAction::ExecutionObserved {
                execution,
                movements: vec![movement],
            },
            now(),
        ));
        events
    }
    fn fixture() -> (RelayState, Vec<RelayEvent>) {
        let mut state = RelayState::default();
        state.balance_policies.insert(
            1,
            ChainBalancePolicy {
                ttl_ms: 60000,
                holdings: BTreeSet::from([key()]),
            },
        );
        let mut events = state.apply(RelayAction::BalanceObserved(cp(100, "100", old())), now());
        events.extend(apply_trade(&mut state, 1, 200, old()));
        events.extend(state.apply(RelayAction::BalanceObserved(cp(300, "110", old())), now()));
        events.extend(apply_trade(&mut state, 2, 900, now()));
        events.extend(state.apply(RelayAction::BalanceObserved(cp(1000, "120", now())), now()));
        for (name, value) in [
            (
                "relay:kafka:row:parent",
                r#"{"table":"processed_requests","row":{"request_id":"request1"},"deleted":false}"#,
            ),
            (
                "relay:kafka:row:entry",
                r#"{"table":"processed_request_entries","row":{"request_id":"request1"},"deleted":false}"#,
            ),
            ("relay:kafka:offset:orders:0", "123"),
        ] {
            events.extend(state.apply(
                RelayAction::SetCursor(Cursor {
                    name: name.into(),
                    value: value.into(),
                    updated_at: now(),
                }),
                now(),
            ));
        }
        (state, events)
    }
    async fn ack_all(db: &DuckDb) -> Result<()> {
        while let Some(delivery) = db.claim_analytics().await? {
            db.acknowledge_analytics(delivery.id).await?;
        }
        Ok(())
    }
    async fn prune(db: &DuckDb, state: &mut RelayState) -> Result<CompactionPlan> {
        let candidates = db.relay_compaction_candidates(cutoff()).await?;
        let plan = state
            .plan_compaction(cutoff(), 256, &candidates)?
            .expect("eligible history");
        assert!(db.compact_relay(plan.clone()).await?);
        state.install_compaction(&plan);
        Ok(plan)
    }
    async fn restore(
        db: &DuckDb,
        policies: BTreeMap<ChainId, ChainBalancePolicy>,
    ) -> Result<RelayState> {
        let mut state = RelayState {
            recovery: db.load_relay_snapshot().await?,
            balance_policies: policies,
            ..Default::default()
        };
        for event in db.load_relay_events().await? {
            state.restore_event(event);
        }
        Ok(state)
    }
    fn same_views(a: &RelayState, b: &RelayState) {
        assert_eq!(
            a.trade_exposure(now()).unwrap(),
            b.trade_exposure(now()).unwrap()
        );
        assert_eq!(a.reconciliations, b.reconciliations);
        assert_eq!(
            a.liquidity_exposure(now()).unwrap().caveats,
            b.liquidity_exposure(now()).unwrap().caveats
        );
    }

    #[tokio::test]
    async fn exported_history_compacts_and_file_restart_preserves_exact_ledger() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("relay-compact-{}.duckdb", uuid::Uuid::new_v4()));
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        let (mut state, events) = fixture();
        let mut reference = state.clone();
        db.upsert_relay_events(events).await?;
        assert!(state.trade_exposure(now())?.complete);
        assert_eq!(state.trade_exposure(now())?.holdings[0].net, amount("20"));
        ack_all(&db).await?;
        let plan = prune(&db, &mut state).await?;
        assert_eq!(plan.remove.len(), 3);
        assert_eq!(state.orders.len(), 1);
        assert_eq!(state.executions.len(), 1);
        assert_eq!(state.movements.len(), 1);
        assert_eq!(plan.remove_cursors.len(), 2);
        assert!(state.cursor("relay:kafka:offset:orders:0").is_some());
        assert!(state.cursor("relay:kafka:row:parent").is_none());
        same_views(&state, &reference);
        assert_eq!(
            db.load_relay_events()
                .await?
                .iter()
                .filter(|e| matches!(e, RelayEvent::Checkpoint(_)))
                .count(),
            2
        );
        db.shutdown().await?;
        drop(db);
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        let mut recovered = restore(&db, state.balance_policies.clone()).await?;
        same_views(&recovered, &reference);
        assert_eq!(recovered.recovery, plan.snapshot);
        // New activity and checkpoints still reconcile against the original opening.
        for state in [&mut reference, &mut recovered] {
            apply_trade(state, 3, 1100, now());
            state.apply(RelayAction::BalanceObserved(cp(1200, "130", now())), now());
        }
        same_views(&recovered, &reference);
        let reset = recovered.prepare_exposure_reset(now())?;
        for state in [&mut reference, &mut recovered] {
            state.apply(RelayAction::SetCursor(reset.clone()), now());
            apply_trade(state, 4, 1300, now());
            state.apply(RelayAction::BalanceObserved(cp(1400, "140", now())), now());
        }
        same_views(&recovered, &reference);
        assert_eq!(
            recovered.trade_exposure(now())?.holdings[0].net,
            amount("10")
        );
        db.shutdown().await?;
        drop(db);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn partial_export_and_unexported_new_version_cannot_be_pruned() -> Result<()> {
        let db = DuckDb::new(":memory:").await?;
        let (mut state, events) = fixture();
        db.upsert_relay_events(events).await?;
        assert!(db
            .relay_compaction_candidates(cutoff())
            .await?
            .exported
            .is_empty());
        let first = db.claim_analytics().await?.unwrap();
        db.acknowledge_analytics(first.id).await?;
        assert!(
            db.relay_compaction_candidates(cutoff())
                .await?
                .exported
                .is_empty(),
            "partial multi-table export is not a receipt"
        );
        ack_all(&db).await?;
        let plan = state
            .plan_compaction(
                cutoff(),
                256,
                &db.relay_compaction_candidates(cutoff()).await?,
            )?
            .unwrap();
        let mut changed = state.orders["request1"].clone();
        changed.fail_reason = Some("new evidence".into());
        db.upsert_relay_events(vec![RelayEvent::Order(changed.clone())])
            .await?;
        assert!(
            !db.compact_relay(plan.clone()).await?,
            "new unexported version protects the entire transaction"
        );
        assert_eq!(db.load_relay_snapshot().await?.generation, 0);
        assert_eq!(
            db.load_relay_events()
                .await?
                .iter()
                .filter(|e| matches!(e, RelayEvent::Order(_)))
                .count(),
            2
        );
        ack_all(&db).await?;
        assert!(
            !db.compact_relay(plan).await?,
            "stale serialized contents still cannot commit after export"
        );
        state.apply(RelayAction::OrderUpserted(changed), now());
        prune(&db, &mut state).await?;
        db.shutdown().await
    }

    #[tokio::test]
    async fn old_unresolved_cross_chain_and_legacy_rows_are_retained() -> Result<()> {
        for reason in ["pending", "active", "gap", "cross_chain", "legacy"] {
            let db = DuckDb::new(":memory:").await?;
            let (mut state, _) = fixture();
            let id = trade(1, 200, old()).0.id;
            match reason {
                "pending" => {
                    state.executions.get_mut(&id).unwrap().finality =
                        Finality::Pending { confirmations: 1 }
                }
                "active" => state.orders.get_mut("request1").unwrap().status = "pending".into(),
                "gap" => {
                    state.executions.get_mut(&id).unwrap().gaps.insert(
                        EvidenceGap::UnsupportedProtocol {
                            detail: "unknown".into(),
                        },
                    );
                }
                "cross_chain" => {
                    let mut leg = state.orders["request1"].legs[0].clone();
                    leg.chain_id = 2;
                    state.orders.get_mut("request1").unwrap().legs.push(leg);
                }
                _ => {}
            }
            let mut events: Vec<_> = state
                .openings
                .values()
                .chain(state.latest.values())
                .cloned()
                .map(RelayEvent::Checkpoint)
                .collect();
            events.push(RelayEvent::Checkpoint(cp(300, "110", old())));
            events.extend(state.orders.values().cloned().map(RelayEvent::Order));
            events.extend(
                state
                    .executions
                    .values()
                    .cloned()
                    .map(RelayEvent::Execution),
            );
            events.extend(state.movements.values().cloned().map(RelayEvent::Movement));
            db.upsert_relay_events(events).await?;
            ack_all(&db).await?;
            if reason == "legacy" {
                db.call(|c| {
                    c.execute(
                        "DELETE FROM relay_export_receipt WHERE event_key LIKE 'order|%'",
                        [],
                    )?;
                    Ok(())
                })
                .await?;
            }
            prune(&db, &mut state).await?;
            assert!(state.orders.contains_key("request1"), "{reason}");
            assert!(state.executions.contains_key(&id), "{reason}");
            assert_eq!(state.movements.len(), 2, "{reason}");
            db.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn late_evidence_and_deep_reorg_fail_closed_but_recent_reorg_matches_reference(
    ) -> Result<()> {
        let db = DuckDb::new(":memory:").await?;
        let (mut state, events) = fixture();
        let mut reference = state.clone();
        db.upsert_relay_events(events).await?;
        ack_all(&db).await?;
        prune(&db, &mut state).await?;
        let (execution, movement, order) = trade(1, 200, old());
        for action in [
            RelayAction::ExecutionObserved {
                execution,
                movements: vec![movement],
            },
            RelayAction::OrderUpserted(order),
            RelayAction::BalanceObserved(cp(250, "110", old())),
            RelayAction::ReorgDetected {
                chain_id: 1,
                from_block: 200,
            },
        ] {
            let mut broken = state.clone();
            let events = broken.apply(action, now());
            assert!(broken.trade_exposure(now()).is_err());
            assert!(events
                .iter()
                .any(|e| matches!(e, RelayEvent::Cursor(c) if c.name == COMPACTION_ERROR)));
        }
        for state in [&mut state, &mut reference] {
            state.apply(
                RelayAction::ReorgDetected {
                    chain_id: 1,
                    from_block: 900,
                },
                now(),
            );
            state.apply(RelayAction::BalanceObserved(cp(950, "110", now())), now());
        }
        same_views(&state, &reference);
        db.shutdown().await
    }

    #[tokio::test]
    async fn repeated_compaction_keeps_only_recent_orders_and_exact_carries() -> Result<()> {
        let db = DuckDb::new(":memory:").await?;
        let (mut state, events) = fixture();
        db.upsert_relay_events(events).await?;
        ack_all(&db).await?;
        prune(&db, &mut state).await?;
        state.balance_policies.get_mut(&1).unwrap().ttl_ms = 1_000_000_000;
        for n in 3..13 {
            let block = n * 1000;
            let mut events = apply_trade(&mut state, n, block, old());
            events.extend(state.apply(
                RelayAction::BalanceObserved(cp(block + 1, &(100 + n * 10).to_string(), old())),
                now(),
            ));
            events.extend(state.apply(
                RelayAction::BalanceObserved(cp(block + 1000, &(100 + n * 10).to_string(), old())),
                now(),
            ));
            db.upsert_relay_events(events).await?;
            ack_all(&db).await?;
            prune(&db, &mut state).await?;
            assert_eq!(state.orders.len(), 1, "only recent request2 is retained");
            assert_eq!(state.movements.len(), 1);
            assert_eq!(state.recovery.holdings.len(), 1);
            assert_eq!(
                state.trade_exposure(now())?.holdings[0].net,
                amount(&(n * 10).to_string())
            );
            assert_eq!(
                db.load_relay_events()
                    .await?
                    .iter()
                    .filter(|e| matches!(e, RelayEvent::Checkpoint(_)))
                    .count(),
                3,
                "opening, latest and the still-recent original checkpoint"
            );
        }
        db.shutdown().await
    }
    #[tokio::test]
    async fn embedded_fees_and_unlinked_transfers_fold_with_existing_exposure_semantics(
    ) -> Result<()> {
        let db = DuckDb::new(":memory:").await?;
        let (mut state, mut events) = fixture();
        let mut execution = trade(1, 200, old()).0;
        execution.fee_included_in_movements = true;
        execution.fee = Some(ExecutionFee {
            payer: key().wallet,
            asset: key().asset,
            amount: amount("1"),
        });
        // Same folding path used by Solana native net changes (fee embedded).
        state
            .executions
            .insert(execution.id.clone(), execution.clone());
        events.push(RelayEvent::Execution(execution));
        let (mut unlinked, mut movement, _) = trade(3, 210, old());
        unlinked.order_refs.clear();
        unlinked.roles.clear();
        movement.kind = MovementKind::Fee;
        events.extend(state.apply(
            RelayAction::ExecutionObserved {
                execution: unlinked,
                movements: vec![movement],
            },
            now(),
        ));
        let mut reference = state.clone();
        assert_eq!(
            reference.trade_exposure(now())?.holdings[0].net,
            amount("21")
        );
        db.upsert_relay_events(events).await?;
        ack_all(&db).await?;
        prune(&db, &mut state).await?;
        same_views(&state, &reference);
        // Force reconciliation to be derived again rather than reading the cached row.
        for state in [&mut state, &mut reference] {
            state.apply(RelayAction::BalanceObserved(cp(1100, "130", now())), now());
        }
        same_views(&state, &reference);
        let recovered = restore(&db, state.balance_policies.clone()).await?;
        assert_eq!(
            recovered.trade_exposure(now())?,
            reference.trade_exposure(now())?
        );
        db.shutdown().await
    }

    #[tokio::test]
    async fn activity_overlap_and_empty_terminal_orders_are_handled_conservatively() -> Result<()> {
        let db = DuckDb::new(":memory:").await?;
        let (mut state, mut events) = fixture();
        let wallet = TrackedWallet {
            chain_id: 1,
            wallet: key().wallet,
            label: "solver".into(),
        };
        events.extend(state.apply(RelayAction::RegisterWallets(vec![wallet]), now()));
        let mut empty = trade(3, 0, old()).2;
        empty.legs.clear();
        empty.status = "failure".into();
        events.extend(state.apply(RelayAction::OrderUpserted(empty), now()));
        db.upsert_relay_events(events).await?;
        ack_all(&db).await?;
        prune(&db, &mut state).await?;
        assert!(!state.orders.contains_key("request3"));
        assert!(
            state.orders.contains_key("request1"),
            "no activity cursor: keep chain history"
        );
        let events = state.apply(
            RelayAction::SetCursor(Cursor {
                name: format!("relay:activity:1:{}", key().wallet).into(),
                value: "1000".into(),
                updated_at: now(),
            }),
            now(),
        );
        db.upsert_relay_events(events).await?;
        prune(&db, &mut state).await?;
        assert!(!state.orders.contains_key("request1"));
        assert_eq!(state.recovery.through_blocks[&1], 300);
        db.shutdown().await
    }

    #[tokio::test]
    async fn unsupported_snapshot_version_is_rejected_and_generation_replay_is_noop() -> Result<()>
    {
        let db = DuckDb::new(":memory:").await?;
        let (mut state, events) = fixture();
        db.upsert_relay_events(events).await?;
        ack_all(&db).await?;
        let plan = prune(&db, &mut state).await?;
        assert!(!db.compact_relay(plan).await?);
        db.call(|conn| {
            let mut snapshot = load(conn)?;
            snapshot.version = 99;
            conn.execute(
                "UPDATE relay_recovery_snapshot SET payload_json = ?",
                [serde_json::to_string(&snapshot)?],
            )?;
            Ok(())
        })
        .await?;
        assert!(db.load_relay_snapshot().await.is_err());
        db.shutdown().await
    }

    #[tokio::test]
    async fn clickhouse_archive_survives_local_compaction_and_restart() -> Result<()> {
        if std::env::var("RELAY_CLICKHOUSE_TESTS").as_deref() != Ok("1") {
            return Ok(());
        }
        use testcontainers::{
            core::{IntoContainerPort, WaitFor},
            runners::AsyncRunner,
            GenericImage, ImageExt,
        };
        let container = GenericImage::new("clickhouse/clickhouse-server", "25.8-alpine")
            .with_exposed_port(8123.tcp())
            .with_wait_for(WaitFor::message_on_stderr("Logging errors to"))
            .with_env_var("CLICKHOUSE_USER", "user")
            .with_env_var("CLICKHOUSE_PASSWORD", "password")
            .with_env_var("CLICKHOUSE_DB", "rengine")
            .start()
            .await?;
        let port = container.get_host_port_ipv4(8123).await?;
        let cfg = rengine_config::ClickHouseConfig {
            url: format!("http://127.0.0.1:{port}"),
            db_name: "rengine".into(),
            user: "user".into(),
            password: "password".into(),
            metrics_interval: std::time::Duration::from_secs(60),
            offload_interval: std::time::Duration::from_secs(1),
            save_public_trade: false,
            save_l2_book: false,
        };
        let client = reqwest::Client::new();
        for _ in 0..100 {
            if client
                .get(format!("{}/ping", cfg.url))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let sink = crate::ClickHouseSink::try_new(&cfg).await?;
        let path =
            std::env::temp_dir().join(format!("relay-compact-ch-{}.duckdb", uuid::Uuid::new_v4()));
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        let (mut state, events) = fixture();
        let reference = state.clone();
        let expected_orders = events
            .iter()
            .filter(|e| matches!(e, RelayEvent::Order(_)))
            .count();
        let expected_movements = events
            .iter()
            .filter(|e| matches!(e, RelayEvent::Movement(_)))
            .count();
        db.upsert_relay_events(events).await?;
        assert!(state
            .plan_compaction(
                cutoff(),
                256,
                &db.relay_compaction_candidates(cutoff()).await?
            )?
            .is_none());
        while crate::offload::export_one(&db, &sink).await? {}
        assert_eq!(db.analytics_status().await?.pending_rows, 0);
        prune(&db, &mut state).await?;
        assert_eq!(state.orders.len(), 1);
        for (table, expected) in [
            ("relay_order", expected_orders),
            ("relay_movement", expected_movements),
        ] {
            let count = client
                .post(&cfg.url)
                .basic_auth("user", Some("password"))
                .query(&[("database", "rengine")])
                .body(format!("SELECT count() FROM {table}"))
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            assert_eq!(
                count.trim().parse::<usize>()?,
                expected,
                "archive remains complete in {table}"
            );
        }
        db.shutdown().await?;
        drop(db);
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        let mut recovered = restore(&db, state.balance_policies.clone()).await?;
        same_views(&reference, &recovered);
        let mut reference = reference;
        for state in [&mut reference, &mut recovered] {
            apply_trade(state, 3, 1100, now());
            state.apply(RelayAction::BalanceObserved(cp(1200, "130", now())), now());
        }
        same_views(&reference, &recovered);
        db.shutdown().await?;
        drop(db);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn abrupt_process_exit_after_compaction_recovers_without_memory_install() -> Result<()> {
        const CHILD_PATH: &str = "RENGINE_COMPACTION_CRASH_PATH";
        if let Ok(path) = std::env::var(CHILD_PATH) {
            let db = DuckDb::new(&path).await?;
            let (state, events) = fixture();
            db.upsert_relay_events(events).await?;
            ack_all(&db).await?;
            let plan = state
                .plan_compaction(
                    cutoff(),
                    256,
                    &db.relay_compaction_candidates(cutoff()).await?,
                )?
                .unwrap();
            assert!(db.compact_relay(plan).await?);
            // No install_compaction, shutdown, or Rust destructors.
            std::process::exit(77);
        }
        let path = std::env::temp_dir().join(format!(
            "relay-compact-crash-{}.duckdb",
            uuid::Uuid::new_v4()
        ));
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "duckdb::relay_compaction::tests::abrupt_process_exit_after_compaction_recovers_without_memory_install", "--nocapture"])
            .env(CHILD_PATH, &path).status()?;
        assert_eq!(status.code(), Some(77));
        let db = DuckDb::new(path.to_str().unwrap()).await?;
        let (mut reference, _) = fixture();
        let mut recovered = restore(&db, reference.balance_policies.clone()).await?;
        assert_eq!(recovered.orders.len(), 1);
        same_views(&reference, &recovered);
        for state in [&mut reference, &mut recovered] {
            apply_trade(state, 3, 1100, now());
            state.apply(RelayAction::BalanceObserved(cp(1200, "130", now())), now());
        }
        same_views(&reference, &recovered);
        db.shutdown().await?;
        drop(db);
        std::fs::remove_file(path)?;
        Ok(())
    }
}
