use crate::{
    book::{OrderBook, TopBookUpdate},
    config::MarketSpec,
    execution::ExecutionResult,
    identifiers::{BalanceKey, BookKey, VenueBookKey},
    keys::{ExecutionLock, IndicatorKey, StorageKey},
    order::{OpenOrder, OrderActions, OrderInfo},
    position::PerpPosition,
    primitive::TimeInForce,
    trade::Trade,
    Account, PublicTrades,
};
use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fmt, time::Duration};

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

#[derive(Debug)]
pub struct EntryPermit {
    account: Account,
    health_revision: u64,
    _sealed: (),
}

impl EntryPermit {
    pub fn account(&self) -> &Account {
        &self.account
    }

    pub const fn health_revision(&self) -> u64 {
        self.health_revision
    }
}

#[derive(Debug)]
pub struct ReduceOnlyPermit {
    account: Account,
    _sealed: (),
}

impl ReduceOnlyPermit {
    pub fn account(&self) -> &Account {
        &self.account
    }
}

#[derive(Debug)]
pub enum OrderPermit {
    Entry(EntryPermit),
    ReduceOnly(ReduceOnlyPermit),
}

impl OrderPermit {
    pub fn account(&self) -> &Account {
        match self {
            Self::Entry(permit) => permit.account(),
            Self::ReduceOnly(permit) => permit.account(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermitDenied {
    StaleHealthRevision {
        account: Account,
        expected: u64,
        actual: u64,
    },
    BlockedByService {
        account: Account,
        service: String,
    },
}

impl fmt::Display for PermitDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleHealthRevision {
                account,
                expected,
                actual,
            } => write!(
                f,
                "order dispatch invalidated by health transition for {account} (expected rev {expected}, actual {actual})"
            ),
            Self::BlockedByService { account, service } => write!(
                f,
                "order dispatch blocked by service health: {service} (account {account})"
            ),
        }
    }
}

impl std::error::Error for PermitDenied {}

#[derive(Clone, Debug)]
pub struct AccountHealthTracker {
    account: Account,
    services: HashMap<String, ServiceHealth>,
    revision: u64,
}

impl AccountHealthTracker {
    pub fn new(account: Account) -> Self {
        Self {
            account,
            services: HashMap::new(),
            revision: 0,
        }
    }

    pub fn account(&self) -> &Account {
        &self.account
    }

    pub const fn revision(&self) -> u64 {
        self.revision
    }

    pub fn services(&self) -> &HashMap<String, ServiceHealth> {
        &self.services
    }

    pub fn set_service_health(
        &mut self,
        service: String,
        report: ServiceHealth,
        now_ms: u64,
    ) -> u64 {
        let previous = self.services.insert(service, report.clone());
        for health in previous.iter().chain(std::iter::once(&report)) {
            if !health.permits_trading(now_ms) {
                self.revision = self.revision.saturating_add(1);
            }
        }
        self.revision
    }

    pub fn blocking_service(&self, now_ms: u64) -> Option<&str> {
        self.services.iter().find_map(|(name, health)| {
            (!health.permits_trading(now_ms)).then_some(name.as_str())
        })
    }

    pub fn mint_entry_permit(
        &self,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<EntryPermit, PermitDenied> {
        if self.revision != expected_revision {
            return Err(PermitDenied::StaleHealthRevision {
                account: self.account.clone(),
                expected: expected_revision,
                actual: self.revision,
            });
        }
        if let Some(service) = self.blocking_service(now_ms) {
            return Err(PermitDenied::BlockedByService {
                account: self.account.clone(),
                service: service.to_owned(),
            });
        }
        Ok(EntryPermit {
            account: self.account.clone(),
            health_revision: self.revision,
            _sealed: (),
        })
    }

    pub fn mint_order_permit(
        &self,
        actions: &OrderActions,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<OrderPermit, PermitDenied> {
        match actions {
            OrderActions::BulkCancel((account, ..)) => {
                Ok(OrderPermit::ReduceOnly(State::mint_reduce_only_permit(account)))
            }
            OrderActions::BulkPost((account, orders, _)) => {
                if !orders.is_empty()
                    && orders
                        .iter()
                        .all(|(_, info)| info.tif == TimeInForce::ReduceOnly)
                {
                    Ok(OrderPermit::ReduceOnly(State::mint_reduce_only_permit(account)))
                } else {
                    self.mint_entry_permit(expected_revision, now_ms)
                        .map(OrderPermit::Entry)
                }
            }
            OrderActions::BulkModify(..) => self
                .mint_entry_permit(expected_revision, now_ms)
                .map(OrderPermit::Entry),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub service_health: HashMap<String, ServiceHealth>,

    #[serde(skip)]
    pub order_health_revisions: HashMap<Account, u64>,


    #[serde(default)]
    pub inflight_order_requests: HashMap<Account, u32>,
    pub indicators: HashMap<IndicatorKey, Decimal>,
    pub balances: HashMap<BalanceKey, Decimal>,
    pub book: HashMap<VenueBookKey, TopBookUpdate>,


    pub orderbooks: HashMap<VenueBookKey, OrderBook>,
    pub open_orders: HashMap<BookKey, HashMap<String, OrderInfo>>,
    pub positions: HashMap<BookKey, PerpPosition>,
    pub spot_exposures: HashMap<BalanceKey, Decimal>,

    pub market_specs: HashMap<VenueBookKey, MarketSpec>,

    pub storage: HashMap<StorageKey, Vec<u8>>,


    pub pending_transactions: HashMap<ExecutionLock, u32>,
}

impl State {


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


    pub fn blocking_order_service(&self, account: &Account, now_ms: u64) -> Option<&str> {
        self.service_health.iter().find_map(|(name, health)| {
            (health.account.as_ref() == Some(account) && !health.permits_trading(now_ms))
                .then_some(name.as_str())
        })
    }

    pub fn mint_entry_permit(
        &self,
        account: &Account,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<EntryPermit, PermitDenied> {
        let actual_revision = self
            .order_health_revisions
            .get(account)
            .copied()
            .unwrap_or(0);
        if actual_revision != expected_revision {
            return Err(PermitDenied::StaleHealthRevision {
                account: account.clone(),
                expected: expected_revision,
                actual: actual_revision,
            });
        }
        if let Some(service) = self.blocking_order_service(account, now_ms) {
            return Err(PermitDenied::BlockedByService {
                account: account.clone(),
                service: service.to_owned(),
            });
        }
        Ok(EntryPermit {
            account: account.clone(),
            health_revision: actual_revision,
            _sealed: (),
        })
    }

    pub fn mint_reduce_only_permit(account: &Account) -> ReduceOnlyPermit {
        ReduceOnlyPermit {
            account: account.clone(),
            _sealed: (),
        }
    }

    pub fn mint_order_permit(
        &self,
        actions: &OrderActions,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<OrderPermit, PermitDenied> {
        match actions {
            OrderActions::BulkCancel((account, ..)) => {
                Ok(OrderPermit::ReduceOnly(Self::mint_reduce_only_permit(account)))
            }
            OrderActions::BulkPost((account, orders, _)) => {
                if !orders.is_empty()
                    && orders
                        .iter()
                        .all(|(_, info)| info.tif == TimeInForce::ReduceOnly)
                {
                    Ok(OrderPermit::ReduceOnly(Self::mint_reduce_only_permit(account)))
                } else {
                    self.mint_entry_permit(account, expected_revision, now_ms)
                        .map(OrderPermit::Entry)
                }
            }
            OrderActions::BulkModify((account, ..)) => self
                .mint_entry_permit(account, expected_revision, now_ms)
                .map(OrderPermit::Entry),
        }
    }

    pub fn assert_invariants(&self) {
        for (lock, &count) in &self.pending_transactions {
            assert!(count > 0, "zero-count pending_transactions entry for {lock:?}");
        }
        for (account, &count) in &self.inflight_order_requests {
            assert!(count > 0, "zero-count inflight_order_requests entry for {account:?}");
        }
        for (key, top) in &self.book {
            if top.top_bid.price > Decimal::ZERO && top.top_ask.price > Decimal::ZERO {
                assert!(
                    top.top_bid.price <= top.top_ask.price,
                    "crossed top book for {key:?}: bid {} > ask {}",
                    top.top_bid.price,
                    top.top_ask.price
                );
            }
        }
        for (key, pos) in &self.positions {
            if !pos.size.is_zero() {
                assert!(
                    pos.entry_price > Decimal::ZERO,
                    "nonzero perp position for {key:?} has non-positive entry_price {}",
                    pos.entry_price
                );
            }
        }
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

    SetMarketSpec(VenueBookKey, MarketSpec),

    SetStorage(StorageKey, Vec<u8>),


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
