//! Read-only query views over [`RelayState`].
//!
//! One implementation serves every consumer: the HTTP routes in
//! `crates/api`, the WASM host imports strategies call through
//! `strategy_api::relay`, and tests. Every view is a pure function of the
//! state plus an explicit `now`; none mutates, none infers a value the state
//! does not hold (a missing holding is `None`, never a zero).

use super::{
    Address, ChainId, CoverageGap, Execution, ExecutionId, HoldingKey, HoldingSummary,
    InternalEvent, Movement, OrderLink, Reconciliation, ReconciliationStatus, RelayState,
    WalletAddress,
};
use crate::Timestamp;
use borsh::{BorshDeserialize, BorshSerialize};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, str::FromStr};

/// Executions returned when the caller gives no limit.
pub const DEFAULT_EXECUTION_LIMIT: usize = 100;
/// Hard cap on executions returned by one query.
pub const MAX_EXECUTION_LIMIT: usize = 1_000;
/// Hard cap on internal events returned by one query.
pub const MAX_INTERNAL_EVENT_LIMIT: usize = 1_000;

/// One execution with the movements of tracked wallets it produced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct ExecutionWithMovements {
    pub execution: Execution,
    pub movements: Vec<Movement>,
}

/// One Relay order link with the chain evidence its legs point at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct OrderWithExecutions {
    pub order: OrderLink,
    pub executions: Vec<Execution>,
    /// Legs whose transaction has not been observed on chain yet
    /// (`ExecutionId` string form).
    pub legs_without_chain_evidence: Vec<String>,
}

/// Coarse reconciliation status used to filter queries. The
/// `Unverifiable` variant carries a reason on [`ReconciliationStatus`]; the
/// filter ignores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationStatusFilter {
    Reconciled,
    Discrepancy,
    Unverifiable,
}

impl ReconciliationStatusFilter {
    pub const fn matches(self, status: &ReconciliationStatus) -> bool {
        matches!(
            (self, status),
            (Self::Reconciled, ReconciliationStatus::Reconciled)
                | (Self::Discrepancy, ReconciliationStatus::Discrepancy)
                | (Self::Unverifiable, ReconciliationStatus::Unverifiable(_))
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid status `{0}`; expected reconciled|discrepancy|unverifiable")]
pub struct InvalidStatusFilter(pub String);

impl FromStr for ReconciliationStatusFilter {
    type Err = InvalidStatusFilter;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "reconciled" => Ok(Self::Reconciled),
            "discrepancy" => Ok(Self::Discrepancy),
            "unverifiable" => Ok(Self::Unverifiable),
            other => Err(InvalidStatusFilter(other.to_string())),
        }
    }
}

impl fmt::Display for ReconciliationStatusFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Reconciled => "reconciled",
            Self::Discrepancy => "discrepancy",
            Self::Unverifiable => "unverifiable",
        })
    }
}

/// Parse an optional wallet filter: `None` / blank means "any wallet".
pub fn parse_wallet_filter(text: Option<&str>) -> Result<Option<WalletAddress>, String> {
    match text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => Address::infer(text)
            .map(Some)
            .map_err(|err| format!("invalid wallet `{text}`: {err}")),
        None => Ok(None),
    }
}

/// Parse an optional reconciliation status filter: `None` / blank means
/// "any status".
pub fn parse_status_filter(
    text: Option<&str>,
) -> Result<Option<ReconciliationStatusFilter>, InvalidStatusFilter> {
    match text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => text.parse().map(Some),
        None => Ok(None),
    }
}

fn holding_matches(
    key: &HoldingKey,
    chain_id: Option<ChainId>,
    wallet: Option<&WalletAddress>,
) -> bool {
    chain_id.is_none_or(|c| key.chain_id() == c) && wallet.is_none_or(|w| &key.wallet == w)
}

impl RelayState {
    /// Holdings of fresh chains, optionally restricted to one chain and/or
    /// wallet. Same rows as [`RelayState::summary_at`] `holdings`.
    pub fn holdings_view(
        &self,
        now: Timestamp,
        chain_id: Option<ChainId>,
        wallet: Option<&WalletAddress>,
    ) -> Vec<HoldingSummary> {
        self.summary_at(now)
            .holdings
            .into_iter()
            .filter(|holding| holding_matches(&holding.key, chain_id, wallet))
            .collect()
    }

    /// One holding's summary. `None` when the holding has no checkpoint or
    /// its chain is stale (a stale balance is not a balance).
    pub fn holding_view(&self, now: Timestamp, key: &HoldingKey) -> Option<HoldingSummary> {
        if !self.chain_is_fresh(key.chain_id(), now) {
            return None;
        }
        let latest = self.latest.get(key)?;
        Some(HoldingSummary {
            key: key.clone(),
            symbol: self.assets.get(&key.asset).map(|a| a.symbol.clone()),
            opening: self.openings.get(key).map(|c| c.balance),
            latest: latest.balance,
            at: latest.at.clone(),
            reconciliation: self.reconciliations.get(key).cloned(),
        })
    }

    fn movements_by_execution(&self) -> BTreeMap<&ExecutionId, Vec<&Movement>> {
        let mut by_execution: BTreeMap<&ExecutionId, Vec<&Movement>> = BTreeMap::new();
        for movement in self.movements.values() {
            by_execution
                .entry(&movement.id.execution)
                .or_default()
                .push(movement);
        }
        by_execution
    }

    /// Executions newest block first, with their movements. `wallet`
    /// matches executions with a movement of that wallet or whose fee it
    /// paid. `limit` is clamped to `1..=MAX_EXECUTION_LIMIT`.
    pub fn executions_view(
        &self,
        chain_id: Option<ChainId>,
        wallet: Option<&WalletAddress>,
        limit: usize,
    ) -> Vec<ExecutionWithMovements> {
        let limit = limit.clamp(1, MAX_EXECUTION_LIMIT);
        let by_execution = self.movements_by_execution();
        let mut selected: Vec<&Execution> = self
            .executions
            .values()
            .filter(|execution| chain_id.is_none_or(|c| execution.id.chain_id == c))
            .filter(|execution| {
                wallet.is_none_or(|w| {
                    execution.fee.as_ref().is_some_and(|fee| &fee.payer == w)
                        || by_execution
                            .get(&execution.id)
                            .is_some_and(|ms| ms.iter().any(|m| &m.wallet == w))
                })
            })
            .collect();
        selected.sort_by(|a, b| b.block.cmp(&a.block).then_with(|| a.id.cmp(&b.id)));
        selected
            .into_iter()
            .take(limit)
            .map(|execution| ExecutionWithMovements {
                execution: execution.clone(),
                movements: by_execution
                    .get(&execution.id)
                    .map(|ms| ms.iter().map(|m| (*m).clone()).collect())
                    .unwrap_or_default(),
            })
            .collect()
    }

    /// One execution with its movements.
    pub fn execution_view(&self, id: &ExecutionId) -> Option<ExecutionWithMovements> {
        let execution = self.executions.get(id)?;
        let movements = self
            .movements
            .values()
            .filter(|m| &m.id.execution == id)
            .cloned()
            .collect();
        Some(ExecutionWithMovements {
            execution: execution.clone(),
            movements,
        })
    }

    /// One order link plus the executions its legs resolve to.
    pub fn order_view(&self, request_id: &str) -> Option<OrderWithExecutions> {
        let order = self.orders.get(request_id)?;
        let executions = order
            .legs
            .iter()
            .filter_map(|leg| self.executions.get(&leg.execution_id()).cloned())
            .collect();
        let legs_without_chain_evidence = order
            .legs
            .iter()
            .filter(|leg| !self.executions.contains_key(&leg.execution_id()))
            .map(|leg| leg.execution_id().to_string())
            .collect();
        Some(OrderWithExecutions {
            order: order.clone(),
            executions,
            legs_without_chain_evidence,
        })
    }

    /// Every open coverage gap.
    pub fn coverage_view(&self) -> Vec<CoverageGap> {
        self.coverage.values().cloned().collect()
    }

    /// Reconciliations of fresh chains, optionally filtered by status.
    pub fn reconciliations_view(
        &self,
        now: Timestamp,
        status: Option<ReconciliationStatusFilter>,
    ) -> Vec<Reconciliation> {
        self.reconciliations
            .values()
            .filter(|r| self.chain_is_fresh(r.key.chain_id(), now))
            .filter(|r| status.is_none_or(|s| s.matches(&r.status)))
            .cloned()
            .collect()
    }

    /// Internal ledger events of one holding, newest id first. `limit` is
    /// clamped to `1..=MAX_INTERNAL_EVENT_LIMIT`.
    pub fn internal_events_view(&self, key: &HoldingKey, limit: usize) -> Vec<InternalEvent> {
        let limit = limit.clamp(1, MAX_INTERNAL_EVENT_LIMIT);
        self.internal
            .events
            .values()
            .rev()
            .filter(|event| &event.key == key)
            .take(limit)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_filter_round_trips() {
        for text in ["reconciled", "discrepancy", "unverifiable"] {
            let filter: ReconciliationStatusFilter = text.parse().unwrap();
            assert_eq!(filter.to_string(), text);
        }
        assert!("bogus".parse::<ReconciliationStatusFilter>().is_err());
        assert_eq!(parse_status_filter(None).unwrap(), None);
        assert_eq!(parse_status_filter(Some("  ")).unwrap(), None);
        assert_eq!(
            parse_status_filter(Some(" discrepancy ")).unwrap(),
            Some(ReconciliationStatusFilter::Discrepancy)
        );
    }

    #[test]
    fn status_filter_matches_unverifiable_reasons() {
        let filter = ReconciliationStatusFilter::Unverifiable;
        assert!(filter.matches(&ReconciliationStatus::Unverifiable("gap".into())));
        assert!(!filter.matches(&ReconciliationStatus::Reconciled));
        assert!(ReconciliationStatusFilter::Reconciled.matches(&ReconciliationStatus::Reconciled));
    }

    #[test]
    fn wallet_filter_accepts_blank_and_rejects_garbage() {
        assert_eq!(parse_wallet_filter(None).unwrap(), None);
        assert_eq!(parse_wallet_filter(Some("")).unwrap(), None);
        assert!(parse_wallet_filter(Some("not-an-address")).is_err());
        let wallet = parse_wallet_filter(Some("0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2"))
            .unwrap()
            .unwrap();
        assert_eq!(wallet.as_str().len(), 42);
    }

    #[test]
    fn empty_state_views_are_empty_not_errors() {
        let state = RelayState::default();
        let now = Timestamp::now();
        assert!(state.holdings_view(now, None, None).is_empty());
        assert!(state.executions_view(None, None, 10).is_empty());
        assert!(state.coverage_view().is_empty());
        assert!(state.reconciliations_view(now, None).is_empty());
        assert!(state.order_view("missing").is_none());
        let key: HoldingKey = "1:native|0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2"
            .parse()
            .unwrap();
        assert!(state.holding_view(now, &key).is_none());
        assert!(state.internal_events_view(&key, 10).is_empty());
    }
}
