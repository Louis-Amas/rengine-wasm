//! Relay tracking domain types.
//!
//! * [`asset`] — chain/VM/address/asset identity (never merged by symbol).
//! * [`amount`] — exact base-unit ↔ token-unit conversion and checked
//!   arithmetic on [`rust_decimal::Decimal`].
//! * [`registry`] — immutable token-metadata registry loaded once per
//!   process; the only place decimals live.
//! * [`state`] — typed working state (`State.relay`), reader actions and
//!   persisted events with explicit ownership and deduplication rules.

pub mod compaction;
pub use compaction::{CompactionCandidates, CompactionPlan, RecoverySnapshot, COMPACTION_ERROR};
pub mod amount;
pub mod asset;
pub mod exposure;
pub mod liquidity;
pub mod settlement;
pub use exposure::{ChainBalancePolicy, ExposureReset, ExposureView, EXPOSURE_RESET_CURSOR};
pub mod registry;
pub mod state;
pub mod views;

pub use amount::{Amount, AmountError, RawDelta, RawUnits, MAX_DECIMALS};
pub use asset::{
    Address, AddressError, AssetId, AssetIdParseError, AssetRef, ChainId, VmKind, WalletAddress,
    EVM_NATIVE_SENTINEL, SOLANA_CHAIN_ID, SVM_NATIVE_SENTINEL, WRAPPED_SOL_MINT,
};
pub use registry::{
    AssetMeta, AssetRegistry, AssetRow, AssetStatus, ConversionError, MetadataConflict,
    MetadataSource, UnsupportedReason,
};
pub use state::{
    AssetMetaAction, BalanceCheckpoint, Certainty, ChainPoint, Claim, ClaimId, ClaimStatus,
    CoverageGap, CoverageScope, Cursor, DiscoverySource, EvidenceGap, Execution, ExecutionFee,
    ExecutionId, ExecutionStatus, Finality, GapKind, HoldingKey, HoldingSummary, InternalBalance,
    InternalEvent, InternalLedger, KeyParseError, LedgerSemantics, LegRole, Movement, MovementId,
    MovementKind, MovementSource, ObservationSource, OrderLeg, OrderLink, Reconciliation,
    ReconciliationStatus, RelayAction, RelayEvent, RelayState, RelaySummary, RequestId,
    RequestIdSource, Reservation, ReservationLifecycle, TrackedWallet, TxId, WalletKey,
};
pub use views::{
    parse_status_filter, parse_wallet_filter, ExecutionWithMovements, InvalidStatusFilter,
    OrderWithExecutions, ReconciliationStatusFilter, DEFAULT_EXECUTION_LIMIT, MAX_EXECUTION_LIMIT,
    MAX_INTERNAL_EVENT_LIMIT,
};
