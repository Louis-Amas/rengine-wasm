use crate::{
    book::{OrderBook, TopBookUpdate},
    bridge::PendingOperation,
    config::MarketSpec,
    execution::ExecutionResult,
    identifiers::{BalanceKey, BookKey, VenueBookKey},
    keys::{ExecutionLabel, IndicatorKey, StorageKey},
    order::{OpenOrder, OrderInfo},
    position::PerpPosition,
    trade::Trade,
    PublicTrades,
};
use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};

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
    /// In-flight multi-step operations (cross-chain bridges, …) keyed by
    /// execution label — one operation per label at a time. Unlike
    /// `pending_transactions` (a bare per-label tx count), entries carry the
    /// full operation payload and lifecycle status, are persisted as
    /// `bridge_event` rows, and are restored across restarts. Inserted via
    /// `Action::SetPendingOperation`, cleared only by `Action::EndOperation`
    /// once funds arrived (or the operation failed before anything left the
    /// source chain). While an operation is pending the engine also holds
    /// `pending_transactions[label] >= 1` so WASM strategies can gate on the
    /// existing `pending-transactions` import without a WIT change.
    pub pending_operations: HashMap<ExecutionLabel, PendingOperation>,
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
    /// Insert (or status-update) an in-flight multi-step operation. On first
    /// insert for a label the engine reserves the expected destination amount
    /// on the `evm-pending-bridge-*` indicator and takes a
    /// `pending_transactions` hold; a re-`Set` for an existing label only
    /// replaces the payload (status transition).
    ///
    /// New variants are appended (never reordered): borsh enum tags are
    /// positional and already-compiled WASM components must keep decoding.
    SetPendingOperation(ExecutionLabel, PendingOperation),
    /// Terminal for an operation: funds arrived on the destination (or the
    /// operation failed before anything left the source). Removes the
    /// operation, releases the destination indicator reservation and the
    /// `pending_transactions` hold.
    EndOperation(ExecutionLabel),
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
    /// Appended after `None` to preserve borsh tag positions for
    /// already-compiled WASM components.
    SetPendingOperation(ExecutionLabel),
    EndOperation(ExecutionLabel),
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
            Action::SetPendingOperation(label, _) => Self::SetPendingOperation(label.clone()),
            Action::EndOperation(label) => Self::EndOperation(label.clone()),
            Action::RecordTrades(_)
            | Action::HandleExecutionResult(_)
            | Action::EndExecution(..) => Self::None,
        }
    }
}
