//! Compact finalized observed history into exact recovery carries. This is a
//! local recovery format, not a target snapshot or a ClickHouse event.
use super::*;
use crate::Timestamp;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const COMPACTION_ERROR: &str = "relay:compaction:error";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldingCarry {
    pub key: HoldingKey,
    pub covered: Amount,
    pub movements_counted: u32,
    pub trade_flow: Amount,
    pub has_trade_flow: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverySnapshot {
    pub version: u32,
    pub generation: u64,
    pub through_blocks: BTreeMap<ChainId, u64>,
    pub holdings: Vec<HoldingCarry>,
    pub exposure_reset: Option<ExposureReset>,
    pub closed_orders_before: Option<Timestamp>,
    pub missing_liquidity_orders: u64,
}
impl Default for RecoverySnapshot {
    fn default() -> Self {
        Self {
            version: 1,
            generation: 0,
            through_blocks: BTreeMap::new(),
            holdings: Vec::new(),
            exposure_reset: None,
            closed_orders_before: None,
            missing_liquidity_orders: 0,
        }
    }
}

/// Only these identities are eligible for observed-ledger compaction.
pub fn recovery_key(event: &RelayEvent) -> Option<String> {
    Some(match event {
        RelayEvent::Execution(e) => format!("execution|{}", e.id),
        RelayEvent::Movement(m) => format!("movement|{}", m.id),
        RelayEvent::Order(o) => format!("order|{}", o.request_id),
        RelayEvent::Checkpoint(c) => format!("checkpoint|{}|{}", c.key, c.at.number),
        _ => return None,
    })
}

#[derive(Clone, Debug, Default)]
pub struct CompactionCandidates {
    pub exported: BTreeSet<String>,
    pub has_prunable_checkpoints: bool,
    pub old_checkpoint_blocks: BTreeMap<ChainId, u64>,
}

#[derive(Clone, Debug)]
pub struct CompactionPlan {
    pub previous_generation: u64,
    pub snapshot: RecoverySnapshot,
    /// Exact expected rows: the database revalidates both contents and export receipt.
    pub remove: Vec<RelayEvent>,
    pub remove_cursors: Vec<Cursor>,
    pub keep_checkpoints: Vec<BalanceCheckpoint>,
    pub before: Timestamp,
}

pub fn terminal_order(order: &OrderLink) -> bool {
    matches!(order.status.as_str(), "success" | "failure" | "fallback")
}

impl RelayState {
    pub fn compacted_order_replay(&self, order: &OrderLink) -> bool {
        !self.orders.contains_key(&order.request_id)
            && terminal_order(order)
            && self
                .recovery
                .closed_orders_before
                .is_some_and(|before| order.source_updated_at <= before)
            && (order.legs.is_empty()
                || order.legs.iter().any(|leg| {
                    self.recovery
                        .through_blocks
                        .get(&leg.chain_id)
                        .is_some_and(|floor| leg.block.is_none_or(|block| block <= *floor))
                }))
    }

    pub fn recovery_carry(&self, key: &HoldingKey) -> Option<&HoldingCarry> {
        self.recovery
            .holdings
            .iter()
            .find(|carry| &carry.key == key)
    }

    pub fn carried_trade_flow(
        &self,
        carry: &HoldingCarry,
        reset: &Option<ExposureReset>,
    ) -> Result<Amount> {
        if reset == &self.recovery.exposure_reset {
            return Ok(carry.trade_flow);
        }
        ensure!(
            reset
                .as_ref()
                .and_then(|r| r.through_blocks.get(&carry.key.chain_id()))
                .is_some_and(|block| *block
                    >= self
                        .recovery
                        .through_blocks
                        .get(&carry.key.chain_id())
                        .copied()
                        .unwrap_or(0)),
            "exposure reset crosses compacted history; rebuild recovery from archived evidence"
        );
        Ok(Amount::zero(carry.trade_flow.decimals())?)
    }

    pub fn plan_compaction(
        &self,
        before: Timestamp,
        margin: u64,
        candidates: &CompactionCandidates,
    ) -> Result<Option<CompactionPlan>> {
        ensure!(
            margin >= 256,
            "compaction must retain at least the 256-block recovery overlap"
        );
        ensure!(
            self.cursor(COMPACTION_ERROR).is_none(),
            "compacted ledger is untrusted; rebuild before pruning"
        );
        // The expected-inventory and internal-credit journals have different replay
        // contracts. Do not guess a compaction rule for an active journal.
        if self.internal != InternalLedger::default()
            || self.liquidity != super::liquidity::Book::default()
            || self
                .cursor("relay:liquidity:source")
                .is_some_and(|c| c.value != "disabled")
        {
            return Ok(None);
        }
        if self
            .recovery
            .closed_orders_before
            .is_some_and(|old| before < old)
        {
            return Ok(None);
        }
        let mut floors = self.recovery.through_blocks.clone();
        for (chain, old_block) in &candidates.old_checkpoint_blocks {
            let latest = self
                .latest
                .iter()
                .filter(|(key, _)| key.chain_id() == *chain)
                .map(|(_, cp)| if cp.at.pinned { cp.at.number } else { 0 })
                .min()
                .unwrap_or(0);
            let mut floor = (*old_block).min(latest.saturating_sub(margin));
            // A balance RPC can run ahead of activity discovery. Keep the
            // restart overlap behind every persisted EVM wallet scan cursor.
            for wallet in self
                .wallets
                .values()
                .filter(|wallet| wallet.chain_id == *chain && wallet.wallet.vm() == VmKind::Evm)
            {
                let scanned = self
                    .cursor(&format!("relay:activity:{chain}:{}", wallet.wallet))
                    .and_then(|cursor| cursor.value.parse::<u64>().ok())
                    .unwrap_or(0);
                floor = floor.min(scanned.saturating_sub(margin));
            }
            if floor > floors.get(chain).copied().unwrap_or(0) {
                floors.insert(*chain, floor);
            }
        }
        let mut movements_by_execution = BTreeMap::<&ExecutionId, Vec<&Movement>>::new();
        for movement in self.movements.values() {
            movements_by_execution
                .entry(&movement.id.execution)
                .or_default()
                .push(movement);
        }
        let mut orders_by_execution = BTreeMap::<ExecutionId, BTreeSet<&RequestId>>::new();
        for order in self.orders.values() {
            for leg in &order.legs {
                orders_by_execution
                    .entry(leg.execution_id())
                    .or_default()
                    .insert(&order.request_id);
            }
        }
        let blocked_executions: BTreeSet<_> = self
            .coverage
            .values()
            .filter_map(|gap| match &gap.scope {
                CoverageScope::Execution(id) => Some(id),
                _ => None,
            })
            .collect();
        let blocked_orders: BTreeSet<_> = self
            .coverage
            .values()
            .filter_map(|gap| match &gap.scope {
                CoverageScope::Order(id) => Some(id),
                _ => None,
            })
            .collect();
        let exported =
            |e: &RelayEvent| recovery_key(e).is_some_and(|key| candidates.exported.contains(&key));
        let mut ids: BTreeSet<_> = self
            .executions
            .values()
            .filter(|e| {
                e.block > 0
                    && floors.contains_key(&e.id.chain_id)
                    && e.finality == Finality::Final
                    && e.status != ExecutionStatus::Unknown
                    && e.timestamp.is_some_and(|at| at <= before)
                    && e.block <= floors.get(&e.id.chain_id).copied().unwrap_or(0)
                    && e.gaps
                        .iter()
                        .all(|g| matches!(g, EvidenceGap::FeeDoubleCountPrevented))
                    && !blocked_executions.contains(&e.id)
                    && exported(&RelayEvent::Execution((*e).clone()))
                    && movements_by_execution
                        .get(&e.id)
                        .into_iter()
                        .flatten()
                        .all(|m| {
                            self.openings.contains_key(&m.holding())
                                && self
                                    .latest
                                    .get(&m.holding())
                                    .is_some_and(|cp| cp.at.pinned && cp.at.number >= m.block)
                                && m.block == e.block
                                && exported(&RelayEvent::Movement((*m).clone()))
                        })
            })
            .map(|e| e.id.clone())
            .collect();
        // Retain connected cross-chain orders as a unit. A provisional leg or
        // unexported parent prevents removing the other legs too.
        let orders = loop {
            let orders: BTreeSet<_> = self
                .orders
                .values()
                .filter(|o| {
                    terminal_order(o)
                        && o.source_updated_at <= before
                        && o.legs.iter().all(|l| ids.contains(&l.execution_id()))
                        && !blocked_orders.contains(&o.request_id)
                        && exported(&RelayEvent::Order((*o).clone()))
                })
                .map(|o| o.request_id.clone())
                .collect();
            let old_len = ids.len();
            ids.retain(|id| {
                self.executions[id]
                    .order_refs
                    .iter()
                    .all(|request| orders.contains(request))
                    && orders_by_execution
                        .get(id)
                        .into_iter()
                        .flatten()
                        .all(|request| orders.contains(*request))
            });
            if ids.len() == old_len {
                break orders;
            }
        };
        if ids.is_empty()
            && orders.is_empty()
            && floors == self.recovery.through_blocks
            && !candidates.has_prunable_checkpoints
        {
            return Ok(None);
        }
        if floors.is_empty() && orders.is_empty() {
            return Ok(None);
        }
        let reset = self.exposure_reset()?;
        let mut carries: BTreeMap<_, _> = self
            .recovery
            .holdings
            .iter()
            .map(|c| {
                let mut carry = c.clone();
                carry.trade_flow = self.carried_trade_flow(c, &reset)?;
                if reset != self.recovery.exposure_reset {
                    carry.has_trade_flow = false;
                }
                Ok((carry.key.clone(), carry))
            })
            .collect::<Result<_>>()?;
        let mut fees_removed = BTreeSet::new();
        let mut remove = Vec::new();
        for movement in self
            .movements
            .values()
            .filter(|m| ids.contains(&m.id.execution))
        {
            let key = movement.holding();
            let execution = &self.executions[&movement.id.execution];
            let zero = Amount::zero(movement.delta.decimals())?;
            let carry = carries.entry(key.clone()).or_insert(HoldingCarry {
                key: key.clone(),
                covered: zero,
                movements_counted: 0,
                trade_flow: zero,
                has_trade_flow: false,
            });
            if movement.block > self.openings[&key].at.number && !movement.pre_baseline {
                carry.covered = carry.covered.checked_add(&movement.delta)?;
                carry.movements_counted = carry
                    .movements_counted
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("compacted movement count overflow"))?;
            }
            if execution.status == ExecutionStatus::Success
                && !execution.order_refs.is_empty()
                && execution.roles.iter().any(|r| {
                    matches!(
                        r,
                        LegRole::Deposit | LegRole::Fill | LegRole::Refund | LegRole::Execute
                    )
                })
                && movement.kind == MovementKind::Transfer
                && !reset
                    .as_ref()
                    .and_then(|r| r.through_blocks.get(&execution.id.chain_id))
                    .is_some_and(|block| execution.block <= *block)
            {
                let mut delta = movement.delta;
                if execution.fee_included_in_movements {
                    if let Some(fee) = &execution.fee {
                        if fee.payer == key.wallet
                            && fee.asset == key.asset
                            && fees_removed.insert(execution.id.clone())
                        {
                            delta = delta.checked_add(&fee.amount)?;
                        }
                    }
                }
                carry.trade_flow = carry.trade_flow.checked_add(&delta)?;
                carry.has_trade_flow = true;
            }
            remove.push(RelayEvent::Movement(movement.clone()));
        }
        remove.extend(
            ids.iter()
                .map(|id| RelayEvent::Execution(self.executions[id].clone())),
        );
        remove.extend(
            orders
                .iter()
                .map(|id| RelayEvent::Order(self.orders[id].clone())),
        );
        let missing = orders
            .iter()
            .filter(|id| {
                matches!(self.orders[*id].status.as_str(), "success" | "fallback")
                    && !self.liquidity.by_source.contains_key(id.as_str())
            })
            .count() as u64;
        let remove_cursors = self
            .cursors
            .values()
            .filter(|cursor| {
                if !cursor.name.starts_with("relay:kafka:row:") {
                    return false;
                }
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&cursor.value) else {
                    return false;
                };
                matches!(
                    value["table"].as_str(),
                    Some("processed_requests" | "processed_request_entries")
                ) && value["row"]["request_id"]
                    .as_str()
                    .is_some_and(|id| orders.contains(id))
            })
            .cloned()
            .collect();
        Ok(Some(CompactionPlan {
            previous_generation: self.recovery.generation,
            snapshot: RecoverySnapshot {
                version: 1,
                generation: self.recovery.generation + 1,
                through_blocks: floors,
                holdings: carries.into_values().collect(),
                exposure_reset: reset,
                closed_orders_before: if orders.is_empty() {
                    self.recovery.closed_orders_before
                } else {
                    Some(before)
                },
                missing_liquidity_orders: self.recovery.missing_liquidity_orders + missing,
            },
            remove,
            remove_cursors,
            keep_checkpoints: self
                .openings
                .values()
                .chain(self.latest.values())
                .cloned()
                .collect(),
            before,
        }))
    }

    /// Called only after the corresponding DuckDB transaction commits.
    pub fn install_compaction(&mut self, plan: &CompactionPlan) {
        for event in &plan.remove {
            match event {
                RelayEvent::Execution(e) => {
                    self.executions.remove(&e.id);
                }
                RelayEvent::Movement(m) => {
                    self.movements.remove(&m.id);
                }
                RelayEvent::Order(o) => {
                    self.orders.remove(&o.request_id);
                }
                _ => {}
            }
        }
        for cursor in &plan.remove_cursors {
            self.cursors.remove(&cursor.name);
        }
        self.recovery = plan.snapshot.clone();
    }

    pub(super) fn compacted_history_error(
        &mut self,
        detail: String,
        now: Timestamp,
    ) -> Vec<RelayEvent> {
        let cursor = Cursor {
            name: COMPACTION_ERROR.into(),
            value: detail.clone().into(),
            updated_at: now,
        };
        self.cursors.insert(cursor.name.clone(), cursor.clone());
        let mut events = vec![RelayEvent::Cursor(cursor)];
        events.extend(self.record_gap(CoverageGap::new(
            CoverageScope::Source("relay:compaction".into()),
            GapKind::AccountingError,
            detail,
            now,
        )));
        events.extend(self.reconcile_all(now));
        events
    }
}
