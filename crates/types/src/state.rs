use crate::{
    book::{OrderBook, TopBookUpdate},
    config::MarketSpec,
    execution::ExecutionResult,
    identifiers::{BalanceKey, BookKey, VenueBookKey},
    keys::{ExecutionLock, IndicatorKey, StorageKey},
    order::{OpenOrder, OrderInfo},
    position::PerpPosition,
    trade::Trade,
    Account, PublicTrades,
};
use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReportedStatus {
    Healthy,
    Degraded,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffectiveStatus {
    Healthy,
    Degraded,
    Paused,
    Stale,
}

impl From<ReportedStatus> for EffectiveStatus {
    fn from(status: ReportedStatus) -> Self {
        match status {
            ReportedStatus::Healthy => Self::Healthy,
            ReportedStatus::Degraded => Self::Degraded,
            ReportedStatus::Paused => Self::Paused,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceHealth {
    pub status: ReportedStatus,
    pub message: String,
    pub observed_at_ms: u64,
    pub valid_until_ms: u64,
    pub account: Option<Account>,
    pub trading_enabled: bool,
}

impl ServiceHealth {
    pub fn effective_status(&self, now_ms: u64) -> EffectiveStatus {
        if now_ms >= self.valid_until_ms {
            EffectiveStatus::Stale
        } else {
            self.status.into()
        }
    }

    pub fn permits_trading(&self, now_ms: u64) -> bool {
        self.trading_enabled && self.effective_status(now_ms) == EffectiveStatus::Healthy
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub service_health: HashMap<String, ServiceHealth>,
    /// Internal queue invalidation epochs. Not part of persisted/API snapshots.
    #[serde(skip)]
    pub order_health_revisions: HashMap<Account, u64>,
    /// Active post/modify executor calls, not exchange settlement. In
    /// particular, WS-backed executors may return before orders reach a venue.
    /// Zero/absent is a cleanup barrier only for synchronous-result executors
    /// such as MOCK, and only after an account lease has blocked new dispatch.
    #[serde(default)]
    pub inflight_order_requests: HashMap<Account, u32>,
    pub indicators: HashMap<IndicatorKey, Decimal>,
    pub balances: HashMap<BalanceKey, Decimal>,
    pub book: HashMap<VenueBookKey, TopBookUpdate>,
    /// Latest L2 order book per venue/instrument. Populated from
    /// connectors via `Action::SetOrderbook`. Each entry is trimmed to the
    /// venue's configured `max_depth`.
    pub orderbooks: HashMap<VenueBookKey, OrderBook>,
    pub open_orders: HashMap<BookKey, HashMap<String, OrderInfo>>,
    pub positions: HashMap<BookKey, PerpPosition>,
    pub spot_exposures: HashMap<BalanceKey, Decimal>,
    /// Market specifications for trading instruments, keyed by `VenueBookKey`
    pub market_specs: HashMap<VenueBookKey, MarketSpec>,
    /// Arbitrary storage for strategies, keyed by `StorageKey`
    pub storage: HashMap<StorageKey, Vec<u8>>,
    /// Count of in-flight EVM transactions per execution label. Bumped when
    /// the engine dispatches an `ExecutionRequest::EvmTx` and decremented
    /// when the receipt poller emits `Action::EndExecution`. The entry is
    /// dropped when the count hits zero so strategies can use
    /// `pending_transactions.contains_key(&label)` as a guard against
    /// double-firing.
    pub pending_transactions: HashMap<ExecutionLock, u32>,
}

impl State {
    /// Called under the shared state write lock by health publishers. A pause
    /// or recovery (including recovery from expiry) invalidates queued orders.
    /// Fresh healthy heartbeats do not invalidate orders.
    pub fn set_service_health(&mut self, service: String, report: ServiceHealth, now_ms: u64) {
        let previous = self.service_health.insert(service, report.clone());
        for health in previous.iter().chain(std::iter::once(&report)) {
            if !health.permits_trading(now_ms) {
                if let Some(account) = &health.account {
                    let revision = self
                        .order_health_revisions
                        .entry(account.clone())
                        .or_default();
                    *revision = revision.saturating_add(1);
                }
            }
        }
    }

    /// No matching lease preserves existing account behavior. Expired leases
    /// remain in state and fail closed until explicitly refreshed.
    pub fn blocking_order_service(&self, account: &Account, now_ms: u64) -> Option<&str> {
        self.service_health.iter().find_map(|(name, health)| {
            (health.account.as_ref() == Some(account) && !health.permits_trading(now_ms))
                .then_some(name.as_str())
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    SetBalance(BalanceKey, Decimal),
    SetIndicator(IndicatorKey, Decimal),
    SetTopBook(VenueBookKey, TopBookUpdate),
    SetOrderbook(VenueBookKey, OrderBook),
    SetOpenOrder(BookKey, String, OpenOrder),
    RemoveOpenOrder(BookKey, String),
    UpdateOpenOrder(BookKey, String, Decimal),
    SetPerpPosition(BookKey, PerpPosition),
    SetTradeFlow(VenueBookKey, PublicTrades),
    RecordTrades(Vec<(BookKey, Trade)>),
    HandleExecutionResult(ExecutionResult),
    /// Set market specification for an instrument
    SetMarketSpec(VenueBookKey, MarketSpec),
    /// Set arbitrary storage data
    SetStorage(StorageKey, Vec<u8>),
    /// Emitted by the EVM receipt poller when a labeled transaction settles
    /// (success, revert, or timeout). The engine uses this to clear the
    /// matching entry in `State.pending_transactions`. Carries the chain id
    /// and last observed block number for telemetry.
    EndExecution(ExecutionLock, u64, u64),
}

#[derive(
    Clone,
    Debug,
    Eq,
    Hash,
    PartialEq,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
    PartialOrd,
    Ord,
)]
pub enum StateUpdateKey {
    SetBalance(BalanceKey),
    SetIndicator(IndicatorKey),
    SetTopBook(VenueBookKey),
    SetOrderbook(VenueBookKey),
    SetPerpOpenOrder(BookKey),
    RemovePerpOpenOrder(BookKey),
    UpdatePerpOpenOrder(BookKey),
    SetPerpPosition(BookKey),
    SetTradeFlow(VenueBookKey),
    SetMarketSpec(VenueBookKey),
    SetStorage(StorageKey),
    Timer {
        #[borsh(
            serialize_with = "crate::serialization::borsh_duration::serialize",
            deserialize_with = "crate::serialization::borsh_duration::deserialize"
        )]
        interval: Duration,
    },
    UtcTimer {
        #[borsh(
            serialize_with = "crate::serialization::borsh_duration::serialize",
            deserialize_with = "crate::serialization::borsh_duration::deserialize"
        )]
        interval: Duration,
    },
    None,
}

impl From<&Action> for StateUpdateKey {
    fn from(value: &Action) -> Self {
        match value {
            Action::SetBalance(key, _) => Self::SetBalance(key.clone()),
            Action::SetIndicator(key, _) => Self::SetIndicator(key.clone()),
            Action::SetTopBook(key, _) => Self::SetTopBook(key.clone()),
            Action::SetOrderbook(key, _) => Self::SetOrderbook(key.clone()),
            Action::SetOpenOrder(key, _, _) => Self::SetPerpOpenOrder(key.clone()),
            Action::RemoveOpenOrder(key, _) => Self::RemovePerpOpenOrder(key.clone()),
            Action::UpdateOpenOrder(key, _, _) => Self::UpdatePerpOpenOrder(key.clone()),
            Action::SetPerpPosition(key, _) => Self::SetPerpPosition(key.clone()),
            Action::SetTradeFlow(key, _) => Self::SetTradeFlow(key.clone()),
            Action::SetMarketSpec(key, _) => Self::SetMarketSpec(key.clone()),
            Action::SetStorage(key, _) => Self::SetStorage(key.clone()),
            Action::RecordTrades(_)
            | Action::HandleExecutionResult(_)
            | Action::EndExecution(..) => Self::None,
        }
    }
}

#[cfg(test)]
mod health_tests {
    use super::*;

    #[test]
    fn health_revisions_invalidate_pause_recovery_and_expired_renewal() {
        let account: Account = "mock-exchange|perp|demo_perp".parse().unwrap();
        let mut state = State::default();
        let mut report = ServiceHealth {
            status: ReportedStatus::Healthy,
            message: String::new(),
            observed_at_ms: 1000,
            valid_until_ms: 2000,
            account: Some(account.clone()),
            trading_enabled: true,
        };
        state.set_service_health("guard".into(), report.clone(), 1000);
        state.set_service_health("guard".into(), report.clone(), 1500);
        assert!(state.order_health_revisions.is_empty());
        report.status = ReportedStatus::Paused;
        state.set_service_health("guard".into(), report.clone(), 1500);
        let paused_revision = state.order_health_revisions[&account];
        assert!(paused_revision > 0);
        report.status = ReportedStatus::Healthy;
        state.set_service_health("guard".into(), report.clone(), 1500);
        let resumed_revision = state.order_health_revisions[&account];
        assert!(resumed_revision > paused_revision);
        report.valid_until_ms = 4000;
        state.set_service_health("guard".into(), report, 2000);
        assert!(state.order_health_revisions[&account] > resumed_revision);
        assert!(state.blocking_order_service(&account, 2000).is_none());
    }

    #[test]
    fn health_lease_expiry_and_account_scope() {
        let account: Account = "MOCK|perp|paper".parse().unwrap();
        let other: Account = "MOCK|perp|other".parse().unwrap();
        let mut state = State::default();
        assert!(state.blocking_order_service(&account, 1000).is_none());
        let mut report = ServiceHealth {
            status: ReportedStatus::Healthy,
            message: String::new(),
            observed_at_ms: 1000,
            valid_until_ms: 2000,
            account: Some(account.clone()),
            trading_enabled: true,
        };
        state
            .service_health
            .insert("supervisor".into(), report.clone());
        assert!(state.blocking_order_service(&account, 1999).is_none());
        assert_eq!(
            state.blocking_order_service(&account, 2000),
            Some("supervisor")
        );
        assert!(state.blocking_order_service(&other, 2000).is_none());
        assert_eq!(report.effective_status(2000), EffectiveStatus::Stale);
        for status in [ReportedStatus::Degraded, ReportedStatus::Paused] {
            report.status = status;
            state
                .service_health
                .insert("supervisor".into(), report.clone());
            assert!(state.blocking_order_service(&account, 1000).is_some());
        }
        report.status = ReportedStatus::Healthy;
        report.trading_enabled = false;
        state
            .service_health
            .insert("supervisor".into(), report.clone());
        assert!(state.blocking_order_service(&account, 1000).is_some());
        report.account = None;
        state.service_health.insert("supervisor".into(), report);
        assert!(state.blocking_order_service(&account, 3000).is_none());
    }

    #[test]
    fn health_state_serializes_account_keys_and_accepts_older_snapshots() {
        let mut state = State::default();
        state
            .inflight_order_requests
            .insert("MOCK|perp|paper".parse().unwrap(), 2);
        let mut json = serde_json::to_value(state).unwrap();
        assert_eq!(json["inflight_order_requests"]["MOCK|perp|paper"], 2);
        json.as_object_mut().unwrap().remove("service_health");
        json.as_object_mut()
            .unwrap()
            .remove("inflight_order_requests");
        let restored: State = serde_json::from_value(json).unwrap();
        assert!(restored.service_health.is_empty());
        assert!(restored.inflight_order_requests.is_empty());
    }
}
