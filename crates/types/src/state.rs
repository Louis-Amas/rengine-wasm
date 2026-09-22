use crate::{
    book::{OrderBook, TopBookUpdate},
    config::MarketSpec,
    execution::ExecutionResult,
    identifiers::{BalanceKey, BookKey, VenueBookKey},
    keys::{ExecutionLabel, IndicatorKey, StorageKey},
    order::{OpenOrder, OrderInfo},
    position::PerpPosition,
    relay::{RelayAction, RelayState},
    trade::Trade,
    PublicTrades,
};
use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};

/// Immutable published snapshots. The engine alone owns the mutable State;
/// readers never acquire a lock that can delay the crank.
#[derive(Default)]
pub struct SharedState(arc_swap::ArcSwap<State>);

impl SharedState {
    pub fn read(&self) -> std::sync::Arc<State> {
        self.0.load_full()
    }
    pub fn publish(&self, state: State) {
        self.0.store(std::sync::Arc::new(state));
    }
    /// Startup/fixture editing only. Runtime updates go through the crank MPSC.
    /// There must be no concurrent editors; this is not a shared writer API.
    pub fn edit(&self) -> InitialStateEdit<'_> {
        InitialStateEdit {
            target: self,
            state: Some((*self.read()).clone()),
        }
    }
}
pub struct InitialStateEdit<'a> {
    target: &'a SharedState,
    state: Option<State>,
}
impl std::ops::Deref for InitialStateEdit<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        self.state.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for InitialStateEdit<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.state.as_mut().unwrap()
    }
}
impl Drop for InitialStateEdit<'_> {
    fn drop(&mut self) {
        self.target.publish(self.state.take().unwrap());
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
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
    pub pending_transactions: HashMap<ExecutionLabel, u32>,
    /// Relay tracking working state: checkpointed balances, executions and
    /// movements, order links, internal fee ledger, coverage and
    /// reconciliation. Fed by `Action::Relay`; see
    /// [`crate::relay::state`] for the ownership and dedup rules.
    pub relay: RelayState,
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
    EndExecution(ExecutionLabel, u64, u64),
    /// Relay tracking update from the Relay SQL / EVM / Solana readers.
    /// Applied by `State.relay` which returns the events to persist.
    Relay(RelayAction),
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
            | Action::EndExecution(..)
            | Action::Relay(_) => Self::None,
        }
    }
}
