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
