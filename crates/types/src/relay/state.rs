//! Relay accounting state: the typed working state that lives inside the
//! engine's [`crate::State`], the [`RelayAction`]s readers emit into the
//! existing `ChangesTx → Action → State` pipeline, and the [`RelayEvent`]s
//! the engine persists for recovery.
//!
//! Ownership and deduplication rules (enforced in [`RelayState::apply`]):
//!
//! * Executions are keyed by chain-native identity ([`ExecutionId`]). One
//!   transaction discovered through several orders, wallets or scans is one
//!   execution; later evidence merges into it.
//! * Movements are keyed by execution + position + wallet ([`MovementId`]):
//!   one transfer between two tracked wallets is two movements. Re-observing
//!   an execution never duplicates a movement.
//! * A fee that is already part of a net balance movement (Solana pre/post
//!   lamport diff) is never recorded as a second fee movement.
//! * The first balance checkpoint of a holding is its opening balance.
//!   Movements at or before that checkpoint are kept as evidence but flagged
//!   `pre_baseline` and never replayed onto the opening balance.
//! * Physical holdings (checkpoints, movements, executions) are kept apart
//!   from Relay-internal obligations (`InternalLedger`).
//! * Reconciliation compares independent observations with
//!   `opening + covered movements`; a difference is preserved, never written
//!   away.

use crate::{
    primitive::Timestamp,
    relay::{
        amount::{Amount, AmountError},
        asset::{base58, Address, AddressError, AssetId, ChainId, VmKind, WalletAddress},
        registry::AssetMeta,
    },
};
use borsh::{BorshDeserialize, BorshSerialize};
use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use smol_str::SmolStr;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    str::FromStr,
};

pub type RequestId = SmolStr;
pub type ClaimId = SmolStr;

/// Implements string-based serde for a type with `Display` + `FromStr`, so it
/// can be a JSON map key like the existing `BalanceKey`.
macro_rules! string_serde {
    ($ty:ty) => {
        impl Serialize for $ty {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.to_string())
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = <String as Deserialize>::deserialize(deserializer)?;
                s.parse().map_err(DeError::custom)
            }
        }
    };
}

// ---------------------------------------------------------------------------
// Identities
// ---------------------------------------------------------------------------

/// Chain-native transaction locator: a 32-byte EVM hash (lowercase `0x` hex)
/// or a 64-byte Solana signature (base58, case preserved). A Relay request id
/// is **not** a transaction locator and never becomes one of these.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, BorshSerialize, BorshDeserialize)]
pub struct TxId(SmolStr);

impl TxId {
    pub fn evm(text: &str) -> Result<Self, AddressError> {
        let trimmed = text.trim();
        let hex_part = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        let bytes =
            hex::decode(hex_part).map_err(|_| AddressError::InvalidHex(text.to_string()))?;
        if bytes.len() != 32 {
            return Err(AddressError::WrongLength {
                address: text.to_string(),
                expected: 32,
                got: bytes.len(),
            });
        }
        Ok(Self(format!("0x{}", hex::encode(bytes)).into()))
    }

    pub fn svm(text: &str) -> Result<Self, AddressError> {
        let trimmed = text.trim();
        let bytes =
            base58::decode(trimmed).map_err(|_| AddressError::InvalidBase58(text.to_string()))?;
        if bytes.len() != 64 {
            return Err(AddressError::WrongLength {
                address: text.to_string(),
                expected: 64,
                got: bytes.len(),
            });
        }
        Ok(Self(base58::encode(&bytes).into()))
    }

    pub fn parse(vm: VmKind, text: &str) -> Result<Self, AddressError> {
        match vm {
            VmKind::Evm => Self::evm(text),
            VmKind::Svm => Self::svm(text),
        }
    }

    /// Infer from canonical text (`0x…` → EVM, otherwise base58 SVM).
    pub fn infer(text: &str) -> Result<Self, AddressError> {
        let trimmed = text.trim();
        if trimmed.starts_with("0x") || trimmed.starts_with("0X") {
            Self::evm(trimmed)
        } else {
            Self::svm(trimmed).map_err(|_| AddressError::Ambiguous(text.to_string()))
        }
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for TxId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TxId({})", self.0)
    }
}

impl fmt::Display for TxId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for TxId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for TxId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <String as Deserialize>::deserialize(deserializer)?;
        Self::infer(&s).map_err(DeError::custom)
    }
}

/// `chain_id|tx`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, BorshSerialize, BorshDeserialize)]
pub struct ExecutionId {
    pub chain_id: ChainId,
    pub tx: TxId,
}

impl fmt::Display for ExecutionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}", self.chain_id, self.tx)
    }
}

impl FromStr for ExecutionId {
    type Err = KeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (chain, tx) = s
            .split_once('|')
            .ok_or_else(|| KeyParseError::Shape(s.to_string()))?;
        Ok(Self {
            chain_id: chain
                .parse()
                .map_err(|_| KeyParseError::ChainId(s.to_string()))?,
            tx: TxId::infer(tx)?,
        })
    }
}

string_serde!(ExecutionId);

/// Where inside an execution a movement comes from. Together with the
/// execution id this is the movement's unique position.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum MovementSource {
    /// ERC-20 `Transfer` log at the receipt's log index.
    EvmLog { log_index: u64 },
    /// Native value of the top-level call.
    EvmCallValue,
    /// Native value of an internal call, addressed by its trace path
    /// (`"0.2.1"`).
    EvmInternalCall { trace_path: SmolStr },
    /// Gas paid by the sender (`gas_used × effective_gas_price`, plus L1 data
    /// fee where the chain reports one).
    EvmGasFee,
    /// Solana lamport pre/post difference for an account index (fee payer's
    /// diff already includes the fee).
    SvmLamports { account_index: u32 },
    /// Solana token-balance pre/post difference for an account index.
    SvmToken { account_index: u32 },
    /// Solana fee as a standalone movement — only when lamport diffs are not
    /// recorded for the payer.
    SvmFee,
}

impl MovementSource {
    pub const fn is_fee(&self) -> bool {
        matches!(self, Self::EvmGasFee | Self::SvmFee)
    }
}

impl fmt::Display for MovementSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EvmLog { log_index } => write!(f, "log:{log_index}"),
            Self::EvmCallValue => f.write_str("call"),
            Self::EvmInternalCall { trace_path } => write!(f, "trace:{trace_path}"),
            Self::EvmGasFee => f.write_str("gas"),
            Self::SvmLamports { account_index } => write!(f, "svm-lamports:{account_index}"),
            Self::SvmToken { account_index } => write!(f, "svm-token:{account_index}"),
            Self::SvmFee => f.write_str("svm-fee"),
        }
    }
}

impl FromStr for MovementSource {
    type Err = KeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || KeyParseError::Shape(s.to_string());
        Ok(match s {
            "call" => Self::EvmCallValue,
            "gas" => Self::EvmGasFee,
            "svm-fee" => Self::SvmFee,
            other => {
                let (kind, arg) = other.split_once(':').ok_or_else(bad)?;
                match kind {
                    "log" => Self::EvmLog {
                        log_index: arg.parse().map_err(|_| bad())?,
                    },
                    "trace" => Self::EvmInternalCall {
                        trace_path: arg.into(),
                    },
                    "svm-lamports" => Self::SvmLamports {
                        account_index: arg.parse().map_err(|_| bad())?,
                    },
                    "svm-token" => Self::SvmToken {
                        account_index: arg.parse().map_err(|_| bad())?,
                    },
                    _ => return Err(bad()),
                }
            }
        })
    }
}

/// `chain_id|tx|source|wallet`: one wallet's balance change at one position
/// of one execution. The wallet is part of the identity so a transfer between
/// two tracked wallets records both sides without colliding.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, BorshSerialize, BorshDeserialize)]
pub struct MovementId {
    pub execution: ExecutionId,
    pub source: MovementSource,
    pub wallet: WalletAddress,
}

impl fmt::Display for MovementId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}|{}", self.execution, self.source, self.wallet)
    }
}

impl FromStr for MovementId {
    type Err = KeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.splitn(4, '|');
        let chain = parts
            .next()
            .ok_or_else(|| KeyParseError::Shape(s.to_string()))?;
        let tx = parts
            .next()
            .ok_or_else(|| KeyParseError::Shape(s.to_string()))?;
        let source = parts
            .next()
            .ok_or_else(|| KeyParseError::Shape(s.to_string()))?;
        let wallet = parts
            .next()
            .ok_or_else(|| KeyParseError::Shape(s.to_string()))?;
        Ok(Self {
            execution: ExecutionId {
                chain_id: chain
                    .parse()
                    .map_err(|_| KeyParseError::ChainId(s.to_string()))?,
                tx: TxId::infer(tx)?,
            },
            source: source.parse()?,
            wallet: Address::infer(wallet)?,
        })
    }
}

string_serde!(MovementId);

/// A wallet's position in one asset: `asset|wallet` where `asset` is the
/// [`AssetId`] text (`chain:native` / `chain:address`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, BorshSerialize, BorshDeserialize)]
pub struct HoldingKey {
    pub wallet: WalletAddress,
    pub asset: AssetId,
}

impl HoldingKey {
    pub const fn chain_id(&self) -> ChainId {
        self.asset.chain_id
    }
}

impl fmt::Display for HoldingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}", self.asset, self.wallet)
    }
}

impl FromStr for HoldingKey {
    type Err = KeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (asset, wallet) = s
            .split_once('|')
            .ok_or_else(|| KeyParseError::Shape(s.to_string()))?;
        Ok(Self {
            asset: asset
                .parse()
                .map_err(|_| KeyParseError::Shape(s.to_string()))?,
            wallet: Address::infer(wallet)?,
        })
    }
}

string_serde!(HoldingKey);

/// `chain_id|wallet`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, BorshSerialize, BorshDeserialize)]
pub struct WalletKey {
    pub chain_id: ChainId,
    pub wallet: WalletAddress,
}

impl fmt::Display for WalletKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}", self.chain_id, self.wallet)
    }
}

impl FromStr for WalletKey {
    type Err = KeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (chain, wallet) = s
            .split_once('|')
            .ok_or_else(|| KeyParseError::Shape(s.to_string()))?;
        Ok(Self {
            chain_id: chain
                .parse()
                .map_err(|_| KeyParseError::ChainId(s.to_string()))?,
            wallet: Address::infer(wallet)?,
        })
    }
}

string_serde!(WalletKey);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyParseError {
    #[error("malformed key `{0}`")]
    Shape(String),
    #[error("invalid chain id in `{0}`")]
    ChainId(String),
    #[error(transparent)]
    Address(#[from] AddressError),
}

// ---------------------------------------------------------------------------
// Observations and evidence
// ---------------------------------------------------------------------------

/// Explicit chain position an observation was taken at. `pinned` is false
/// when the read could not be tied to this exact block/slot (e.g. an
/// unpinned `eth_call`, or a Solana read whose context slot differs from the
/// requested one); unpinned observations never become reconciliation
/// anchors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct ChainPoint {
    /// Block number (EVM) or slot (Solana).
    pub number: u64,
    pub pinned: bool,
    pub hash: Option<SmolStr>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ObservationSource {
    /// `aggregate3` batch pinned to the trigger block.
    EvmMulticall,
    /// Direct `eth_getBalance` / `balanceOf` with an explicit block tag.
    EvmRpc,
    /// `getMultipleAccounts` on the system account.
    SolanaAccount,
    /// Sum over the owner's token accounts for the mint (`accounts` of them).
    SolanaTokenAccounts { accounts: u32 },
    /// Restored from persistence.
    Recovered,
}

/// One balance observation with its explicit chain point.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct BalanceCheckpoint {
    pub key: HoldingKey,
    pub balance: Amount,
    pub at: ChainPoint,
    pub observed_at: Timestamp,
    pub source: ObservationSource,
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Success,
    Failed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Finality {
    Pending {
        confirmations: u64,
    },
    Final,
    /// The block this execution was seen in is no longer canonical. Its
    /// movements are excluded from coverage sums until re-observed.
    Reorged,
}

/// Role an execution plays for a Relay order (one execution may play several
/// roles across orders).
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LegRole {
    Deposit,
    Fill,
    Refund,
    FailedAttempt,
    Execute,
    ClaimPayout,
    /// Activity with no Relay order link (incoming transfer, manual move).
    Unlinked,
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverySource {
    RelayOrder,
    RelayClaim,
    WalletHistory,
    LogScan,
    BlockScan,
    Manual,
}

/// Something the reader could not establish for this execution.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum EvidenceGap {
    /// Internal native transfers could not be read (no tracing endpoint).
    TraceUnavailable,
    ReceiptMissing,
    UnsupportedAsset {
        asset: AssetId,
    },
    /// Token/protocol semantics not decoded (non-standard transfer events,
    /// unknown Solana program).
    UnsupportedProtocol {
        detail: SmolStr,
    },
    InnerInstructionsMissing,
    LoadedAddressesMissing,
    /// Fee movement dropped because the fee is already inside a net
    /// balance movement.
    FeeDoubleCountPrevented,
    Other {
        detail: SmolStr,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct ExecutionFee {
    pub payer: WalletAddress,
    pub asset: AssetId,
    pub amount: Amount,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct Execution {
    pub id: ExecutionId,
    pub block: u64,
    /// Canonical inclusion identity when the chain exposes it. Old recovery
    /// rows have no hash and remain readable.
    #[serde(default)]
    pub block_hash: Option<SmolStr>,
    pub timestamp: Option<Timestamp>,
    pub status: ExecutionStatus,
    /// Actual execution cost (receipt-derived on EVM, `meta.fee` on Solana).
    /// Present for failed transactions too.
    pub fee: Option<ExecutionFee>,
    /// True when the payer's net movement already contains the fee (Solana
    /// lamport diffs). Fee-kind movements are then rejected.
    pub fee_included_in_movements: bool,
    pub finality: Finality,
    pub order_refs: BTreeSet<RequestId>,
    pub roles: BTreeSet<LegRole>,
    pub discovered_via: BTreeSet<DiscoverySource>,
    pub gaps: BTreeSet<EvidenceGap>,
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MovementKind {
    Transfer,
    Fee,
    /// Lamports locked as rent when a token account is created.
    RentReserve,
    /// Lamports returned when a token account is closed.
    RentRefund,
    /// SOL → wrapped SOL (backing lamports move onto a token account).
    Wrap,
    Unwrap,
    Unknown,
}

/// Asset-specific balance change of a tracked wallet inside one execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct Movement {
    pub id: MovementId,
    pub wallet: WalletAddress,
    pub asset: AssetId,
    /// Signed token units, exact.
    pub delta: Amount,
    pub kind: MovementKind,
    pub counterparty: Option<Address>,
    pub block: u64,
    /// Set by the state when the movement is at or before the holding's
    /// opening checkpoint: kept as evidence, excluded from coverage sums.
    pub pre_baseline: bool,
}

impl Movement {
    pub fn holding(&self) -> HoldingKey {
        HoldingKey {
            wallet: self.wallet.clone(),
            asset: self.asset.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct OrderLeg {
    pub role: LegRole,
    pub chain_id: ChainId,
    pub tx: TxId,
    pub block: Option<u64>,
    pub status: ExecutionStatus,
}

impl OrderLeg {
    pub fn execution_id(&self) -> ExecutionId {
        ExecutionId {
            chain_id: self.chain_id,
            tx: self.tx.clone(),
        }
    }
}

/// Relay order (`processed_requests` row) reduced to identity, status and
/// native transaction references. Rows are mutable at the source, so this is
/// upserted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct OrderLink {
    pub request_id: RequestId,
    /// Relay status text (`received|depositing|pending|success|failure|fallback`).
    pub status: SmolStr,
    pub origin_chain_id: Option<ChainId>,
    pub destination_chain_id: Option<ChainId>,
    pub user: Option<Address>,
    pub recipient: Option<Address>,
    /// `request_data->>'sponsor'` when the request is fee-sponsored.
    pub sponsor: Option<Address>,
    pub legs: Vec<OrderLeg>,
    pub fail_reason: Option<SmolStr>,
    pub source_updated_at: Timestamp,
}

// ---------------------------------------------------------------------------
// Internal ledger (Relay obligations, not chain holdings)
// ---------------------------------------------------------------------------

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RequestIdSource {
    /// `balance_events.request_id` column.
    Column,
    /// `balance_events.context_data->>'requestId'` (sponsor / pending flows).
    ContextData,
    Both,
    None,
}

/// What a `balance_events.context` most plausibly means. Labels alone do not
/// establish reservation/release semantics, so every classification carries
/// a [`Certainty`].
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LedgerSemantics {
    Reservation,
    Release,
    FeeCredit,
    Claim,
    SponsorDebit,
    Adjustment,
    Unknown,
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Certainty {
    Certain,
    Inferred,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct InternalEvent {
    /// `balance_events.id`.
    pub id: i64,
    pub key: HoldingKey,
    pub delta: Amount,
    pub balance_after: Amount,
    pub context: SmolStr,
    pub request_id: Option<RequestId>,
    pub request_id_source: RequestIdSource,
    pub created_at: Timestamp,
    pub semantics: LedgerSemantics,
    pub certainty: Certainty,
}

/// Snapshot of a `balances` row (internal-credit baseline).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct InternalBalance {
    pub key: HoldingKey,
    pub amount: Amount,
    pub read_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum ClaimStatus {
    Pending,
    Confirmed,
    Other(SmolStr),
}

impl ClaimStatus {
    pub fn parse(text: &str) -> Self {
        match text {
            "pending" => Self::Pending,
            "confirmed" => Self::Confirmed,
            other => Self::Other(other.into()),
        }
    }
}

/// `app_fee_claims` row. An internal app credit is distinct from its later
/// on-chain payout: the credit lives in [`InternalEvent`]s, the payout is the
/// execution referenced by `tx`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct Claim {
    pub claim_id: ClaimId,
    pub wallet: WalletAddress,
    pub recipient: Address,
    pub asset: AssetId,
    pub amount: Amount,
    pub tx: Option<TxId>,
    pub status: ClaimStatus,
    pub created_at: Timestamp,
    pub source_updated_at: Timestamp,
    /// Set once the payout transaction has been observed on chain.
    pub payout_execution: Option<ExecutionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationLifecycle {
    /// Debits seen, no release seen in the DB. Some release evidence exists
    /// only in Redis, so "open" here means "not proven released".
    OpenOrRedisOnly,
    PartiallyReleased,
    Released,
}

/// Derived (inferred) view of `set-pending-amount` / `unset-pending-amount`
/// events for one request. One reservation can debit several
/// chain/currency rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct Reservation {
    pub request_id: RequestId,
    pub debits: BTreeMap<HoldingKey, Amount>,
    pub releases: BTreeMap<HoldingKey, Amount>,
    pub lifecycle: ReservationLifecycle,
    pub certainty: Certainty,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalLedger {
    pub events: im::OrdMap<i64, InternalEvent>,
    pub baselines: im::OrdMap<HoldingKey, InternalBalance>,
    pub claims: im::OrdMap<ClaimId, Claim>,
    pub reservations: im::OrdMap<RequestId, Reservation>,
}

// ---------------------------------------------------------------------------
// Coverage and reconciliation
// ---------------------------------------------------------------------------

#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum CoverageScope {
    Wallet(WalletKey),
    Holding(HoldingKey),
    Execution(ExecutionId),
    Asset(AssetId),
    Order(RequestId),
    /// A data source as a whole (`relay_sql`, `evm:<venue>`, `solana`).
    Source(SmolStr),
}

#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum GapKind {
    /// History between these chain points was not (or could not be) read.
    MissingHistory {
        from: u64,
        to: u64,
    },
    TraceUnavailable,
    UnsupportedAsset,
    MetadataConflict,
    /// Lifecycle evidence exists only in Redis, which is not read.
    RedisOnlyEvidence,
    RpcError,
    ReorgDetected {
        from_block: u64,
    },
    /// A source row appeared/changed later than the cursor had passed it.
    LateCommit,
    ClosedAccountUnrecoverable,
    ClaimRecordMissing,
    /// Balance observation not pinned to a chain point.
    Unpinned,
    AccountingError,
    Other,
    PayloadConflict,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct CoverageGap {
    pub scope: CoverageScope,
    pub kind: GapKind,
    pub detail: SmolStr,
    pub first_seen: Timestamp,
    pub last_seen: Timestamp,
    pub occurrences: u32,
}

impl CoverageGap {
    pub fn new(
        scope: CoverageScope,
        kind: GapKind,
        detail: impl Into<SmolStr>,
        at: Timestamp,
    ) -> Self {
        Self {
            scope,
            kind,
            detail: detail.into(),
            first_seen: at,
            last_seen: at,
            occurrences: 1,
        }
    }

    /// Dedup key: scope + kind (detail is informational).
    pub fn key(&self) -> String {
        format!("{:?}|{:?}", self.scope, self.kind)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "reason")]
pub enum ReconciliationStatus {
    Reconciled,
    Discrepancy,
    Unverifiable(SmolStr),
}

/// `observed` vs `opening + covered movements` for one holding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct Reconciliation {
    pub key: HoldingKey,
    pub opening: BalanceCheckpoint,
    pub observed: BalanceCheckpoint,
    pub covered_movements: Amount,
    pub movements_counted: u32,
    pub expected: Amount,
    /// `observed - expected`; preserved as-is.
    pub difference: Amount,
    pub status: ReconciliationStatus,
    /// Coverage gaps touching this holding or wallet at computation time.
    pub caveats: Vec<SmolStr>,
    pub computed_at: Timestamp,
}

impl Reconciliation {
    /// Same result as `other`, ignoring when it was computed.
    pub fn same_outcome(&self, other: &Self) -> bool {
        self.key == other.key
            && self.opening == other.opening
            && self.observed == other.observed
            && self.covered_movements == other.covered_movements
            && self.movements_counted == other.movements_counted
            && self.expected == other.expected
            && self.difference == other.difference
            && self.status == other.status
            && self.caveats == other.caveats
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct Cursor {
    pub name: SmolStr,
    pub value: SmolStr,
    pub updated_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct TrackedWallet {
    pub chain_id: ChainId,
    pub wallet: WalletAddress,
    pub label: SmolStr,
}

impl TrackedWallet {
    pub fn key(&self) -> WalletKey {
        WalletKey {
            chain_id: self.chain_id,
            wallet: self.wallet.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Actions and events
// ---------------------------------------------------------------------------

/// Relay-specific `Action` payload. Emitted by the Relay SQL, EVM and Solana
/// readers through the existing `ChangesTx`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayAction {
    RegisterAssets(Vec<AssetMetaAction>),
    RegisterWallets(Vec<TrackedWallet>),
    BalanceObserved(BalanceCheckpoint),
    ExecutionObserved {
        execution: Execution,
        movements: Vec<Movement>,
    },
    OrderUpserted(OrderLink),
    InternalEvents(Vec<InternalEvent>),
    InternalBaselines(Vec<InternalBalance>),
    ClaimsUpserted(Vec<Claim>),
    CoverageGap(CoverageGap),
    ReorgDetected {
        chain_id: ChainId,
        from_block: u64,
    },
    SetCursor(Cursor),
    LiquidityCommand(super::liquidity::Command),
    LiquidityTargets(super::liquidity::TargetSnapshot),
    /// Poll result held only in memory. `None` marks the last snapshot unhealthy.
    RefreshTargets(Option<super::liquidity::TargetPollSnapshot>),
}

/// Borsh-friendly projection of [`AssetMeta`] for the action channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct AssetMetaAction {
    pub id: AssetId,
    pub decimals: u8,
    pub symbol: SmolStr,
    pub name: SmolStr,
}

impl From<&AssetMeta> for AssetMetaAction {
    fn from(meta: &AssetMeta) -> Self {
        Self {
            id: meta.id.clone(),
            decimals: meta.decimals,
            symbol: meta.symbol.clone(),
            name: meta.name.clone(),
        }
    }
}

/// Persisted change. Each variant maps to one recovery row; the `DuckDB`
/// repository upserts by the key documented on the payload type.
///
/// Variants differ a lot in size (a reconciliation carries two checkpoints);
/// events are short-lived so boxing would only add allocations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "payload")]
#[allow(clippy::large_enum_variant)]
pub enum RelayEvent {
    Liquidity(super::liquidity::JournalRecord),
    LiquidityTargets(super::liquidity::TargetSnapshot),
    Asset(AssetMetaAction),
    Wallet(TrackedWallet),
    Checkpoint(BalanceCheckpoint),
    Execution(Execution),
    Movement(Movement),
    Order(OrderLink),
    InternalEvent(InternalEvent),
    InternalBaseline(InternalBalance),
    Claim(Claim),
    Coverage(CoverageGap),
    Reconciliation(Reconciliation),
    Cursor(Cursor),
    /// Remove the old canonical movement set before applying fresh evidence.
    MovementsInvalidated(ExecutionId),
    /// Remove every checkpoint on the orphaned range, including historical
    /// checkpoints no longer present in the in-memory opening/latest maps.
    CheckpointsInvalidated {
        chain_id: ChainId,
        from_block: u64,
    },
    /// A transient gap (`LateCommit`, `RpcError`, `Other` on an execution)
    /// whose evidence has since arrived; carries the gap's dedup key.
    CoverageResolved(SmolStr),
}

impl RelayEvent {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Liquidity(_) => "liquidity",
            Self::LiquidityTargets(_) => "liquidity_targets",
            Self::Asset(_) => "asset",
            Self::Wallet(_) => "wallet",
            Self::Checkpoint(_) => "checkpoint",
            Self::Execution(_) => "execution",
            Self::Movement(_) => "movement",
            Self::Order(_) => "order",
            Self::InternalEvent(_) => "internal_event",
            Self::InternalBaseline(_) => "internal_baseline",
            Self::Claim(_) => "claim",
            Self::Coverage(_) => "coverage",
            Self::Reconciliation(_) => "reconciliation",
            Self::Cursor(_) => "cursor",
            Self::MovementsInvalidated(_) => "movements_invalidated",
            Self::CheckpointsInvalidated { .. } => "checkpoints_invalidated",
            Self::CoverageResolved(_) => "coverage_resolved",
        }
    }
}

/// Does a gap of this kind mean movements inside a holding's reconciliation
/// window may be missing or wrong? Only these block `Reconciled`. Transient
/// source failures (`RpcError`, `LateCommit`, `Other`) are retried by the
/// cursors and the fetch queue, and ledger-only gaps never concern chain
/// holdings: both stay visible as caveats but cannot pin every holding to
/// `Unverifiable` forever.
pub const fn gap_blocks_reconciliation(kind: &GapKind) -> bool {
    matches!(
        kind,
        GapKind::MissingHistory { .. }
            | GapKind::TraceUnavailable
            | GapKind::UnsupportedAsset
            | GapKind::MetadataConflict
            | GapKind::AccountingError
            | GapKind::PayloadConflict
    )
}

/// Caveats of one holding, split by whether they block `Reconciled`.
#[derive(Default)]
struct Caveats {
    all: Vec<SmolStr>,
    blocking: bool,
}

impl Caveats {
    fn push(&mut self, caveat: impl Into<SmolStr>, blocks: bool) {
        self.all.push(caveat.into());
        self.blocking |= blocks;
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// Working Relay state. Lives in `State.relay`; every field is plain data so
/// the HTTP `/state` snapshot and the `DuckDB` recovery path can read it
/// directly.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayState {
    /// Balances/order observation without a full wallet-accounting audit.
    #[serde(default)]
    pub tracking_only: bool,
    #[serde(skip)]
    pub tracking_executions: im::OrdMap<ChainId, im::OrdMap<u64, im::OrdSet<ExecutionId>>>,
    #[serde(skip)]
    pub tracking_checkpoints: im::OrdMap<ChainId, im::OrdMap<u64, im::OrdSet<HoldingKey>>>,
    #[serde(skip)]
    pub tracking_movements: im::OrdMap<ExecutionId, im::OrdSet<MovementId>>,
    #[serde(skip)]
    pub tracking_order_links: im::OrdMap<ExecutionId, im::OrdMap<RequestId, LegRole>>,
    #[serde(default)]
    pub recovery: super::RecoverySnapshot,
    #[serde(default)]
    pub liquidity: super::liquidity::Book,
    #[serde(default)]
    pub liquidity_targets: Option<super::liquidity::TargetSnapshot>,
    #[serde(default)]
    pub unresolved_targets: Vec<super::liquidity::UnresolvedTarget>,
    #[serde(default)]
    pub liquidity_error: Option<String>,
    /// Runtime TTL configuration; reinstalled from config after recovery.
    #[serde(default)]
    pub balance_policies: BTreeMap<ChainId, super::ChainBalancePolicy>,
    pub assets: im::OrdMap<AssetId, AssetMetaAction>,
    pub wallets: im::OrdMap<WalletKey, TrackedWallet>,
    /// First checkpoint per holding: the opening balance.
    pub openings: im::OrdMap<HoldingKey, BalanceCheckpoint>,
    /// Most recent checkpoint per holding.
    pub latest: im::OrdMap<HoldingKey, BalanceCheckpoint>,
    pub executions: im::OrdMap<ExecutionId, Execution>,
    pub movements: im::OrdMap<MovementId, Movement>,
    pub orders: im::OrdMap<RequestId, OrderLink>,
    pub internal: InternalLedger,
    /// Keyed by [`CoverageGap::key`].
    pub coverage: im::OrdMap<String, CoverageGap>,
    pub reconciliations: im::OrdMap<HoldingKey, Reconciliation>,
    pub cursors: BTreeMap<SmolStr, Cursor>,
}

impl RelayState {
    /// Startup-only rebuild of observation indexes; no audit results are published.
    pub fn enable_tracking(&mut self) {
        self.tracking_only = true;
        self.reconciliations.clear();
        self.openings.clear();
        self.tracking_executions.clear();
        self.tracking_checkpoints.clear();
        self.tracking_movements.clear();
        self.tracking_order_links.clear();
        for order in self.orders.values() {
            for leg in &order.legs {
                self.tracking_order_links
                    .entry(leg.execution_id())
                    .or_default()
                    .insert(order.request_id.clone(), leg.role);
            }
        }
        for e in self.executions.values() {
            self.tracking_executions
                .entry(e.id.chain_id)
                .or_default()
                .entry(e.block)
                .or_default()
                .insert(e.id.clone());
        }
        for cp in self.latest.values() {
            self.tracking_checkpoints
                .entry(cp.key.chain_id())
                .or_default()
                .entry(cp.at.number)
                .or_default()
                .insert(cp.key.clone());
        }
        for m in self.movements.values() {
            self.tracking_movements
                .entry(m.id.execution.clone())
                .or_default()
                .insert(m.id.clone());
        }
    }

    fn tracking_reorg(&mut self, chain_id: ChainId, from_block: u64) -> Vec<RelayEvent> {
        let mut events = self.invalidate_settlements(chain_id, from_block);
        events.push(RelayEvent::CheckpointsInvalidated {
            chain_id,
            from_block,
        });
        let ids: Vec<_> = self
            .tracking_executions
            .get(&chain_id)
            .into_iter()
            .flat_map(|blocks| blocks.range(from_block..))
            .flat_map(|(_, ids)| ids.iter().cloned())
            .collect();
        for id in ids {
            if let Some(e) = self.executions.get_mut(&id) {
                if e.finality != Finality::Reorged {
                    e.finality = Finality::Reorged;
                    events.push(RelayEvent::Execution(e.clone()));
                }
            }
        }
        if let Some(blocks) = self.tracking_checkpoints.get_mut(&chain_id) {
            let affected: Vec<_> = blocks
                .range(from_block..)
                .map(|(b, keys)| (*b, keys.clone()))
                .collect();
            for (block, keys) in affected {
                blocks.remove(&block);
                for key in keys {
                    self.latest.remove(&key);
                }
            }
        }
        events
    }

    /// Apply a reader action; returns the events to persist. Never panics on
    /// accounting errors: they become [`GapKind::AccountingError`] coverage
    /// entries and the reconciliation is marked unverifiable.
    pub fn apply(&mut self, action: RelayAction, now: Timestamp) -> Vec<RelayEvent> {
        if self.tracking_only {
            match action {
                RelayAction::BalanceObserved(mut checkpoint) => {
                    let key = checkpoint.key.clone();
                    if let Some(previous) = self.latest.get(&key) {
                        if checkpoint.at.number < previous.at.number {
                            return Vec::new();
                        }
                        if checkpoint.at.number == previous.at.number
                            && checkpoint.at.hash == previous.at.hash
                        {
                            checkpoint.observed_at = previous.observed_at;
                            if previous == &checkpoint {
                                return Vec::new();
                            }
                        }
                    }
                    let blocks = self.tracking_checkpoints.entry(key.chain_id()).or_default();
                    if let Some(old) = self.latest.get(&key) {
                        if let Some(keys) = blocks.get_mut(&old.at.number) {
                            keys.remove(&key);
                            if keys.is_empty() {
                                blocks.remove(&old.at.number);
                            }
                        }
                    }
                    blocks
                        .entry(checkpoint.at.number)
                        .or_default()
                        .insert(key.clone());
                    self.latest.insert(key, checkpoint.clone());
                    return vec![RelayEvent::Checkpoint(checkpoint)];
                }
                RelayAction::CoverageGap(gap) => return self.record_gap(gap).into_iter().collect(),
                RelayAction::ReorgDetected {
                    chain_id,
                    from_block,
                } => return self.tracking_reorg(chain_id, from_block),
                RelayAction::ExecutionObserved {
                    mut execution,
                    movements,
                } => {
                    let mut events = Vec::new();
                    let replacing = self.executions.get(&execution.id).is_some_and(|old| {
                        old.block != execution.block || old.finality == Finality::Reorged
                            || matches!((&old.block_hash, &execution.block_hash), (Some(a), Some(b)) if a != b)
                    });
                    if !replacing {
                        if let Some(old) = self.executions.get(&execution.id) {
                            let status_conflict = old.status != ExecutionStatus::Unknown
                                && execution.status != ExecutionStatus::Unknown
                                && old.status != execution.status;
                            let fee_conflict =
                                matches!((&old.fee, &execution.fee), (Some(a), Some(b)) if a != b);
                            if status_conflict || fee_conflict {
                                return self
                                    .record_gap(CoverageGap::new(
                                        CoverageScope::Execution(execution.id.clone()),
                                        GapKind::PayloadConflict,
                                        "execution changed within the same inclusion",
                                        now,
                                    ))
                                    .into_iter()
                                    .collect();
                            }
                        }
                    }
                    let mut seen = BTreeMap::new();
                    for movement in &movements {
                        let previous = seen.insert(&movement.id, movement).or_else(|| {
                            if replacing {
                                None
                            } else {
                                self.movements.get(&movement.id)
                            }
                        });
                        if let Some(previous) = previous {
                            let mut comparable = movement.clone();
                            comparable.block = previous.block;
                            comparable.pre_baseline = previous.pre_baseline;
                            if &comparable != previous {
                                return self
                                    .record_gap(CoverageGap::new(
                                        CoverageScope::Execution(execution.id.clone()),
                                        GapKind::PayloadConflict,
                                        "movement changed within the same inclusion",
                                        now,
                                    ))
                                    .into_iter()
                                    .collect();
                            }
                        }
                    }
                    if let Some(old) = self.executions.get(&execution.id).cloned() {
                        let replaced = old.block != execution.block
                            || old.finality == Finality::Reorged
                            || matches!((&old.block_hash, &execution.block_hash), (Some(a),Some(b)) if a != b);
                        if replaced {
                            if old.finality != Finality::Reorged {
                                events.extend(self.tracking_reorg(
                                    execution.id.chain_id,
                                    old.block.min(execution.block),
                                ));
                            }
                            if let Some(ids) = self.tracking_movements.remove(&execution.id) {
                                for id in ids {
                                    self.movements.remove(&id);
                                }
                            }
                            events.push(RelayEvent::MovementsInvalidated(execution.id.clone()));
                        }
                        if let Some(blocks) = self.tracking_executions.get_mut(&old.id.chain_id) {
                            if let Some(ids) = blocks.get_mut(&old.block) {
                                ids.remove(&old.id);
                                if ids.is_empty() {
                                    blocks.remove(&old.block);
                                }
                            }
                        }
                        if !replaced {
                            execution.block_hash = execution.block_hash.or(old.block_hash);
                            execution.fee = execution.fee.or(old.fee);
                        }
                        execution.timestamp = execution.timestamp.or(old.timestamp);
                        execution.order_refs.extend(old.order_refs.iter().cloned());
                        execution.roles.extend(old.roles.iter().copied());
                        execution
                            .discovered_via
                            .extend(old.discovered_via.iter().cloned());
                    }
                    self.tracking_executions
                        .entry(execution.id.chain_id)
                        .or_default()
                        .entry(execution.block)
                        .or_default()
                        .insert(execution.id.clone());
                    if let Some(links) = self.tracking_order_links.get(&execution.id) {
                        for (request, role) in links {
                            execution.order_refs.insert(request.clone());
                            execution.roles.insert(*role);
                        }
                    }
                    if !execution.order_refs.is_empty()
                        || execution.roles.iter().any(|r| *r != LegRole::Unlinked)
                    {
                        execution.roles.remove(&LegRole::Unlinked);
                    }
                    for mut movement in movements {
                        if movement.id.execution != execution.id
                            || movement.id.wallet != movement.wallet
                        {
                            execution.gaps.insert(EvidenceGap::Other { detail: "movement identity does not match its execution or wallet; dropped".into() });
                            continue;
                        }
                        movement.block = execution.block;
                        if execution.fee_included_in_movements
                            && (movement.id.source.is_fee() || movement.kind == MovementKind::Fee)
                        {
                            execution.gaps.insert(EvidenceGap::FeeDoubleCountPrevented);
                            continue;
                        }
                        self.tracking_movements
                            .entry(execution.id.clone())
                            .or_default()
                            .insert(movement.id.clone());
                        if self.movements.get(&movement.id) != Some(&movement) {
                            self.movements.insert(movement.id.clone(), movement.clone());
                            events.push(RelayEvent::Movement(movement));
                        }
                    }
                    if self.executions.get(&execution.id) != Some(&execution) {
                        self.executions
                            .insert(execution.id.clone(), execution.clone());
                        events.push(RelayEvent::Execution(execution));
                    }
                    return events;
                }
                other => return self.apply_tracking_other(other, now),
            }
        }
        self.apply_tracking_other(action, now)
    }

    fn apply_tracking_other(&mut self, action: RelayAction, now: Timestamp) -> Vec<RelayEvent> {
        match action {
            RelayAction::RefreshTargets(snapshot) => {
                let healthy = snapshot.as_ref().is_some_and(|poll| {
                    let snapshot = &poll.snapshot;
                    snapshot.validate().is_ok()
                        && snapshot.observed_at <= now
                        && now < snapshot.expires_at
                });
                if healthy {
                    let poll = snapshot.expect("validated snapshot");
                    let snapshot = poll.snapshot;
                    if self
                        .liquidity_targets
                        .as_ref()
                        .is_some_and(|old| old.observed_at > snapshot.observed_at)
                    {
                        return Vec::new();
                    }
                    self.liquidity_targets = Some(snapshot);
                    self.unresolved_targets = poll.unresolved;
                }
                self.cursors.insert(
                    "relay:targets:health".into(),
                    Cursor {
                        name: "relay:targets:health".into(),
                        value: if healthy { "healthy" } else { "failed" }.into(),
                        updated_at: now,
                    },
                );
                // No RelayEvent: neither target values nor poll health enter DuckDB/ClickHouse.
                Vec::new()
            }
            RelayAction::LiquidityCommand(command) => match (|| {
                if let super::liquidity::Command::ChainSettlement { command } = command {
                    let (next, record) = self.prepare_settlement_command(command, now)?;
                    self.liquidity = next;
                    Ok(record)
                } else {
                    self.liquidity.apply(command)
                }
            })() {
                Ok(record) => record.into_iter().map(RelayEvent::Liquidity).collect(),
                Err(error) => {
                    self.liquidity_error = Some(error.to_string());
                    self.record_gap(CoverageGap::new(
                        CoverageScope::Source("relay_liquidity".into()),
                        GapKind::AccountingError,
                        error.to_string(),
                        now,
                    ))
                    .into_iter()
                    .collect()
                }
            },
            RelayAction::LiquidityTargets(snapshot) => {
                if let Err(error) = snapshot.validate() {
                    return self
                        .record_gap(CoverageGap::new(
                            CoverageScope::Source("relay_targets".into()),
                            GapKind::AccountingError,
                            error.to_string(),
                            now,
                        ))
                        .into_iter()
                        .collect();
                }
                if self
                    .liquidity_targets
                    .as_ref()
                    .is_some_and(|old| old.observed_at >= snapshot.observed_at)
                {
                    return Vec::new();
                }
                self.liquidity_targets = Some(snapshot.clone());
                vec![RelayEvent::LiquidityTargets(snapshot)]
            }
            RelayAction::RegisterAssets(assets) => assets
                .into_iter()
                .filter_map(|meta| {
                    let changed = self.assets.get(&meta.id) != Some(&meta);
                    changed.then(|| {
                        self.assets.insert(meta.id.clone(), meta.clone());
                        RelayEvent::Asset(meta)
                    })
                })
                .collect(),
            RelayAction::RegisterWallets(wallets) => wallets
                .into_iter()
                .filter_map(|wallet| {
                    let key = wallet.key();
                    let changed = self.wallets.get(&key) != Some(&wallet);
                    changed.then(|| {
                        self.wallets.insert(key, wallet.clone());
                        RelayEvent::Wallet(wallet)
                    })
                })
                .collect(),
            RelayAction::BalanceObserved(checkpoint) => self.apply_checkpoint(checkpoint, now),
            RelayAction::ExecutionObserved {
                execution,
                movements,
            } => self.apply_execution(execution, movements, now),
            RelayAction::OrderUpserted(order) => self.apply_order(order, now),
            RelayAction::InternalEvents(events) => self.apply_internal_events(events),
            RelayAction::InternalBaselines(baselines) => baselines
                .into_iter()
                .filter_map(|baseline| {
                    let changed = self.internal.baselines.get(&baseline.key) != Some(&baseline);
                    changed.then(|| {
                        self.internal
                            .baselines
                            .insert(baseline.key.clone(), baseline.clone());
                        RelayEvent::InternalBaseline(baseline)
                    })
                })
                .collect(),
            RelayAction::ClaimsUpserted(claims) => self.apply_claims(claims),
            RelayAction::CoverageGap(gap) => {
                // A repeat of a known gap only bumps `occurrences`; the
                // caveats it contributes are already on every reconciliation.
                let is_new = !self.coverage.contains_key(&gap.key());
                let affected: Vec<_> = if is_new {
                    self.latest
                        .keys()
                        .filter(|key| match &gap.scope {
                            CoverageScope::Holding(h) => h == *key,
                            CoverageScope::Wallet(w) => {
                                w.chain_id == key.chain_id() && w.wallet == key.wallet
                            }
                            CoverageScope::Asset(a) => a == &key.asset,
                            CoverageScope::Execution(id) => id.chain_id == key.chain_id(),
                            CoverageScope::Order(id) => self.orders.get(id).is_none_or(|order| {
                                order
                                    .legs
                                    .iter()
                                    .any(|leg| leg.execution_id().chain_id == key.chain_id())
                            }),
                            CoverageScope::Source(source) => source
                                .strip_prefix("chain:")
                                .and_then(|s| s.parse::<u64>().ok())
                                .is_none_or(|chain| chain == key.chain_id()),
                        })
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                let mut events: Vec<_> = self.record_gap(gap).into_iter().collect();
                for key in affected {
                    events.extend(self.reconcile(&key, now));
                }
                events
            }
            RelayAction::ReorgDetected {
                chain_id,
                from_block,
            } => self.apply_reorg(chain_id, from_block, now),
            RelayAction::SetCursor(cursor) => {
                let changed = self.cursors.get(&cursor.name).is_none_or(|c| {
                    c.value != cursor.value
                        || (cursor.name.ends_with(":health") && cursor.updated_at > c.updated_at)
                });
                if changed {
                    let health_changed = cursor.name == "relay:persistence"
                        || cursor.name == super::COMPACTION_ERROR;
                    self.cursors.insert(cursor.name.clone(), cursor.clone());
                    let mut events = vec![RelayEvent::Cursor(cursor)];
                    if health_changed {
                        events.extend(self.reconcile_all(now));
                    }
                    events
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// Re-insert a persisted event without deriving anything. Used by the
    /// recovery path; reservations are re-derived from internal events.
    pub fn restore_event(&mut self, event: RelayEvent) {
        match event {
            RelayEvent::Liquidity(record) => {
                if let Err(error) = self.liquidity.restore(record) {
                    self.liquidity_error = Some(error.to_string());
                }
            }
            RelayEvent::LiquidityTargets(snapshot) => {
                if let Err(error) = snapshot.validate() {
                    self.liquidity_error = Some(error.to_string());
                } else {
                    self.liquidity_targets = Some(snapshot);
                }
            }
            RelayEvent::Asset(meta) => {
                self.assets.insert(meta.id.clone(), meta);
            }
            RelayEvent::Wallet(wallet) => {
                self.wallets.insert(wallet.key(), wallet);
            }
            RelayEvent::Checkpoint(checkpoint) => {
                // Same rule as the live path: the opening is the pinned
                // checkpoint with the lowest chain point, `latest` the highest.
                let key = checkpoint.key.clone();
                if checkpoint.at.pinned
                    && self
                        .openings
                        .get(&key)
                        .is_none_or(|opening| checkpoint.at.number < opening.at.number)
                {
                    self.openings.insert(key.clone(), checkpoint.clone());
                }
                if self
                    .latest
                    .get(&key)
                    .is_none_or(|latest| checkpoint.at.number >= latest.at.number)
                {
                    self.latest.insert(key, checkpoint);
                }
            }
            RelayEvent::Execution(execution) => {
                self.executions.insert(execution.id.clone(), execution);
            }
            RelayEvent::Movement(mut movement) => {
                // `pre_baseline` is a pure function of the block and the
                // holding's opening; derive it instead of trusting the row.
                movement.pre_baseline = self
                    .openings
                    .get(&movement.holding())
                    .is_some_and(|opening| movement.block <= opening.at.number);
                self.movements.insert(movement.id.clone(), movement);
            }
            RelayEvent::Order(order) => {
                self.orders.insert(order.request_id.clone(), order);
            }
            RelayEvent::InternalEvent(event) => {
                // An arithmetic failure here was already reported as a
                // coverage gap when the event was first applied; the gap row
                // is restored on its own.
                let _ = self.derive_reservation(&event);
                self.internal.events.insert(event.id, event);
            }
            RelayEvent::InternalBaseline(baseline) => {
                self.internal
                    .baselines
                    .insert(baseline.key.clone(), baseline);
            }
            RelayEvent::Claim(claim) => {
                self.internal.claims.insert(claim.claim_id.clone(), claim);
            }
            RelayEvent::Coverage(gap) => {
                self.coverage.insert(gap.key(), gap);
            }
            RelayEvent::Reconciliation(reconciliation) => {
                self.reconciliations
                    .insert(reconciliation.key.clone(), reconciliation);
            }
            RelayEvent::Cursor(cursor) => {
                self.cursors.insert(cursor.name.clone(), cursor);
            }
            RelayEvent::MovementsInvalidated(id) => {
                self.movements.retain(|key, _| key.execution != id);
            }
            RelayEvent::CheckpointsInvalidated {
                chain_id,
                from_block,
            } => {
                self.openings
                    .retain(|key, cp| key.chain_id() != chain_id || cp.at.number < from_block);
                self.latest
                    .retain(|key, cp| key.chain_id() != chain_id || cp.at.number < from_block);
            }
            RelayEvent::CoverageResolved(key) => {
                self.coverage.remove(key.as_str());
            }
        }
    }

    pub fn cursor(&self, name: &str) -> Option<&Cursor> {
        self.cursors.get(name)
    }

    pub fn is_tracked(&self, chain_id: ChainId, wallet: &WalletAddress) -> bool {
        self.wallets.contains_key(&WalletKey {
            chain_id,
            wallet: wallet.clone(),
        })
    }

    /// Movements that count toward coverage for `key` in `(from, to]`.
    fn covered_movements(&self, key: &HoldingKey, from: u64, to: u64) -> Vec<&Movement> {
        self.movements
            .values()
            .filter(|m| {
                m.wallet == key.wallet
                    && m.asset == key.asset
                    && !m.pre_baseline
                    && m.block > from
                    && m.block <= to
                    && self
                        .executions
                        .get(&m.id.execution)
                        .is_none_or(|e| e.finality != Finality::Reorged)
            })
            .collect()
    }

    /// Everything that qualifies `expected` for `key`: coverage gaps whose
    /// scope reaches the holding, provisional or incompletely decoded
    /// executions inside its window, and recovery-store health. Only the
    /// caveats that can change the movement sum block `Reconciled` (see
    /// [`gap_blocks_reconciliation`]); the rest are reported as-is.
    fn caveats_for(&self, key: &HoldingKey) -> Caveats {
        let wallet_key = WalletKey {
            chain_id: key.chain_id(),
            wallet: key.wallet.clone(),
        };
        let from = self.openings.get(key).map_or(0, |cp| cp.at.number);
        let to = self.latest.get(key).map_or(u64::MAX, |cp| cp.at.number);
        let affects_execution = |id: &ExecutionId| {
            id.chain_id == key.chain_id()
                && self.executions.get(id).is_none_or(|e| {
                    e.block > from && e.block <= to && e.finality != Finality::Reorged
                })
        };
        let mut caveats = Caveats::default();
        for gap in
            self.coverage
                .values()
                .filter(|gap| match gap.kind {
                    GapKind::MissingHistory {
                        from: start,
                        to: end,
                    } => end > from && start <= to,
                    // These describe old observations, not missing movements.
                    // Current pinning/canonicality is checked independently.
                    GapKind::Unpinned | GapKind::ReorgDetected { .. } => false,
                    _ => true,
                })
                .filter(|gap| match &gap.scope {
                    CoverageScope::Holding(h) => h == key,
                    CoverageScope::Wallet(w) => w == &wallet_key,
                    CoverageScope::Asset(a) => a == &key.asset,
                    CoverageScope::Execution(id) => affects_execution(id),
                    CoverageScope::Order(id) => self.orders.get(id).is_none_or(|o| {
                        o.legs.iter().any(|l| affects_execution(&l.execution_id()))
                    }),
                    CoverageScope::Source(source) => source
                        .strip_prefix("chain:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .is_none_or(|chain| chain == key.chain_id()),
                })
        {
            // RPC errors may contain whole JSON responses. Keep that evidence
            // once in coverage, rather than duplicating it into every balance
            // reconciliation and both analytic projections on every block.
            let detail = if gap.detail.len() > 256 {
                format!(
                    "{}… [coverage: {}]",
                    gap.detail.chars().take(256).collect::<String>(),
                    gap.key()
                )
            } else {
                gap.detail.to_string()
            };
            caveats.push(
                format!("{:?}: {}", gap.kind, detail),
                gap_blocks_reconciliation(&gap.kind),
            );
        }
        // Only executions that contribute a movement to this holding can
        // change its sum by reorging; one pending transfer of another asset
        // must not hold every holding on the chain hostage.
        let mut contributing: BTreeSet<&ExecutionId> = BTreeSet::new();
        for movement in self.movements.values() {
            if movement.wallet == key.wallet && movement.asset == key.asset {
                contributing.insert(&movement.id.execution);
            }
        }
        for execution in self
            .executions
            .values()
            .filter(|e| affects_execution(&e.id))
        {
            if execution.finality != Finality::Final && contributing.contains(&execution.id) {
                caveats.push(format!("{}: execution is provisional", execution.id), true);
            }
            for gap in &execution.gaps {
                // Undecoded evidence can hide a movement of this holding
                // only when the gap concerns its asset.
                let relevant = match gap {
                    EvidenceGap::FeeDoubleCountPrevented => false,
                    EvidenceGap::TraceUnavailable => key.asset.is_native(),
                    EvidenceGap::UnsupportedAsset { asset } => asset == &key.asset,
                    _ => true,
                };
                if relevant {
                    caveats.push(format!("{}: {gap:?}", execution.id), true);
                }
            }
        }
        if self
            .cursor("relay:persistence")
            .is_some_and(|c| c.value == "failed")
        {
            // Durability, not arithmetic: the in-memory sum is still exact.
            caveats.push("recovery store has uncommitted evidence", false);
        }
        if self.cursor(super::COMPACTION_ERROR).is_some() {
            caveats.push(
                "compacted recovery boundary crossed; archived replay required",
                true,
            );
        }
        caveats
    }

    /// Store `reconciliation` and emit it, unless it repeats the stored
    /// outcome (everything but `computed_at`): gap repeats and unrelated
    /// executions then cost no persisted row.
    fn store_reconciliation(&mut self, reconciliation: Reconciliation) -> Option<RelayEvent> {
        if self
            .reconciliations
            .get(&reconciliation.key)
            .is_some_and(|previous| previous.same_outcome(&reconciliation))
        {
            return None;
        }
        self.reconciliations
            .insert(reconciliation.key.clone(), reconciliation.clone());
        Some(RelayEvent::Reconciliation(reconciliation))
    }

    pub(super) fn reconcile_all(&mut self, now: Timestamp) -> Vec<RelayEvent> {
        if self.tracking_only {
            return Vec::new();
        }
        let keys: Vec<_> = self.latest.keys().cloned().collect();
        keys.iter()
            .flat_map(|key| self.reconcile(key, now))
            .collect()
    }

    pub(super) fn record_gap(&mut self, gap: CoverageGap) -> Option<RelayEvent> {
        let key = gap.key();
        let merged = match self.coverage.get(&key) {
            Some(existing) => CoverageGap {
                first_seen: existing.first_seen,
                occurrences: existing.occurrences.saturating_add(1),
                ..gap
            },
            None => gap,
        };
        self.coverage.insert(key, merged.clone());
        Some(RelayEvent::Coverage(merged))
    }

    /// `pre_baseline` is a pure function of a movement's block and its
    /// holding's opening; recompute it for every movement of `key` and emit
    /// the rows that changed.
    fn refresh_pre_baseline(&mut self, key: &HoldingKey) -> Vec<RelayEvent> {
        let opening_block = self.openings.get(key).map(|opening| opening.at.number);
        let mut events = Vec::new();
        for id in self.movements.keys().cloned().collect::<Vec<_>>() {
            let movement = self.movements.get_mut(&id).unwrap();
            if &movement.holding() != key {
                continue;
            }
            let flag = opening_block.is_some_and(|block| movement.block <= block);
            if movement.pre_baseline != flag {
                movement.pre_baseline = flag;
                events.push(RelayEvent::Movement(movement.clone()));
            }
        }
        events
    }

    fn reconcile(&mut self, key: &HoldingKey, now: Timestamp) -> Vec<RelayEvent> {
        if self.tracking_only {
            return Vec::new();
        }
        let Some(observed) = self.latest.get(key).cloned() else {
            return Vec::new();
        };
        let Some(opening) = self.openings.get(key).cloned() else {
            // Observations exist but none of them is a pinned anchor: say so
            // instead of staying silent.
            let zero = Amount::zero(observed.balance.decimals()).unwrap_or(observed.balance);
            let reconciliation = Reconciliation {
                key: key.clone(),
                opening: observed.clone(),
                observed,
                covered_movements: zero,
                movements_counted: 0,
                expected: zero,
                difference: zero,
                status: ReconciliationStatus::Unverifiable(
                    "no pinned opening checkpoint yet".into(),
                ),
                caveats: self.caveats_for(key).all,
                computed_at: now,
            };
            return self
                .store_reconciliation(reconciliation)
                .into_iter()
                .collect();
        };

        let mut events = Vec::new();
        let decimals = observed.balance.decimals();
        let movements = self.covered_movements(key, opening.at.number, observed.at.number);
        let carry = self.recovery_carry(key);
        let counted =
            (movements.len() as u32).saturating_add(carry.map_or(0, |c| c.movements_counted));
        let summed: Result<Amount, AmountError> =
            Amount::sum(decimals, movements.iter().map(|m| &m.delta))
                .and_then(|sum| carry.map_or(Ok(sum), |c| sum.checked_add(&c.covered)));
        let mut caveats = self.caveats_for(key);

        let reconciliation = match summed.and_then(|covered| {
            let expected = opening.balance.checked_add(&covered)?;
            let difference = observed.balance.checked_sub(&expected)?;
            Ok((covered, expected, difference))
        }) {
            Ok((covered, expected, difference)) => {
                let status = if !opening.at.pinned || !observed.at.pinned {
                    ReconciliationStatus::Unverifiable("unpinned observation".into())
                } else if !difference.is_zero() {
                    ReconciliationStatus::Discrepancy
                } else if caveats.blocking {
                    ReconciliationStatus::Unverifiable("incomplete or provisional evidence".into())
                } else {
                    ReconciliationStatus::Reconciled
                };
                Reconciliation {
                    key: key.clone(),
                    opening,
                    observed,
                    covered_movements: covered,
                    movements_counted: counted,
                    expected,
                    difference,
                    status,
                    caveats: caveats.all,
                    computed_at: now,
                }
            }
            Err(err) => {
                let detail = SmolStr::new(err.to_string());
                caveats.push(detail.clone(), true);
                events.extend(self.record_gap(CoverageGap::new(
                    CoverageScope::Holding(key.clone()),
                    GapKind::AccountingError,
                    detail.clone(),
                    now,
                )));
                let zero = Amount::zero(decimals).unwrap_or(observed.balance);
                Reconciliation {
                    key: key.clone(),
                    opening,
                    observed,
                    covered_movements: zero,
                    movements_counted: counted,
                    expected: zero,
                    difference: zero,
                    status: ReconciliationStatus::Unverifiable(detail),
                    caveats: caveats.all,
                    computed_at: now,
                }
            }
        };

        events.extend(self.store_reconciliation(reconciliation));
        events
    }

    fn apply_checkpoint(
        &mut self,
        mut checkpoint: BalanceCheckpoint,
        now: Timestamp,
    ) -> Vec<RelayEvent> {
        let key = checkpoint.key.clone();
        if self
            .recovery
            .through_blocks
            .get(&key.chain_id())
            .is_some_and(|floor| checkpoint.at.number <= *floor)
            && self.openings.get(&key).is_none_or(|cp| cp != &checkpoint)
            && self.latest.get(&key).is_none_or(|cp| cp != &checkpoint)
        {
            return self.compacted_history_error(
                format!(
                    "balance checkpoint crosses compacted history on chain {} at {}",
                    key.chain_id(),
                    checkpoint.at.number
                ),
                now,
            );
        }
        let mut events = Vec::new();

        if !checkpoint.at.pinned {
            events.extend(self.record_gap(CoverageGap::new(
                CoverageScope::Holding(key.clone()),
                GapKind::Unpinned,
                "balance observation not pinned to a chain point",
                now,
            )));
        }

        // Re-reading a stalled block must not renew its TTL.
        if let Some(previous) = self.latest.get(&key) {
            if previous.at.number == checkpoint.at.number && previous.at.hash == checkpoint.at.hash
            {
                checkpoint.observed_at = previous.observed_at;
            }
        }
        events.push(RelayEvent::Checkpoint(checkpoint.clone()));

        // The opening is the *pinned* checkpoint with the lowest chain point.
        // Unpinned observations never anchor; a later-arriving lower-block
        // pinned checkpoint re-anchors the holding (more history becomes
        // coverable) and `pre_baseline` follows the new opening. Movements at
        // or before the opening are evidence only, never replayed onto it.
        let re_anchor = checkpoint.at.pinned
            && self
                .openings
                .get(&key)
                .is_none_or(|opening| checkpoint.at.number < opening.at.number);
        if re_anchor {
            self.openings.insert(key.clone(), checkpoint.clone());
            events.extend(self.refresh_pre_baseline(&key));
        }

        let is_newer = self
            .latest
            .get(&key)
            .is_none_or(|latest| checkpoint.at.number >= latest.at.number);
        if is_newer {
            self.latest.insert(key.clone(), checkpoint);
        }
        if re_anchor || is_newer {
            events.extend(self.reconcile(&key, now));
        }
        events
    }

    fn apply_execution(
        &mut self,
        incoming: Execution,
        movements: Vec<Movement>,
        now: Timestamp,
    ) -> Vec<RelayEvent> {
        let id = incoming.id.clone();
        if !self.executions.contains_key(&id)
            && incoming.block
                <= self
                    .recovery
                    .through_blocks
                    .get(&id.chain_id)
                    .copied()
                    .unwrap_or(0)
            && self.recovery.through_blocks.contains_key(&id.chain_id)
        {
            return self.compacted_history_error(format!("execution {id} crosses compacted history at block {}; archived replay required", incoming.block), now);
        }
        let mut events = Vec::new();
        let mut touched: BTreeSet<HoldingKey> = BTreeSet::new();

        let replacing = self.executions.get(&id).is_some_and(|existing| {
            existing.block != incoming.block
                || existing.finality == Finality::Reorged
                || matches!((&existing.block_hash, &incoming.block_hash), (Some(a), Some(b)) if a != b)
        });
        if !replacing {
            if let Some(existing) = self.executions.get(&id) {
                let status_conflict = existing.status != ExecutionStatus::Unknown
                    && incoming.status != ExecutionStatus::Unknown
                    && existing.status != incoming.status;
                let fee_conflict =
                    matches!((&existing.fee, &incoming.fee), (Some(a), Some(b)) if a != b);
                if status_conflict || fee_conflict {
                    events.extend(self.record_gap(CoverageGap::new(
                        CoverageScope::Execution(id.clone()), GapKind::PayloadConflict,
                        format!("execution {id} changed within the same inclusion: original={existing:?}; incoming={incoming:?}"), now,
                    )));
                    events.extend(self.reconcile_all(now));
                    return events;
                }
            }
        }
        // Validate the entire observation before mutating any accounting leg.
        let mut seen: BTreeMap<&MovementId, &Movement> = BTreeMap::new();
        for movement in &movements {
            let existing = seen.insert(&movement.id, movement).or_else(|| {
                (!replacing)
                    .then(|| self.movements.get(&movement.id))
                    .flatten()
            });
            if let Some(existing) = existing {
                let mut comparable = movement.clone();
                comparable.block = existing.block;
                comparable.pre_baseline = existing.pre_baseline;
                if &comparable != existing {
                    events.extend(self.record_gap(CoverageGap::new(
                        CoverageScope::Execution(id.clone()),
                        GapKind::PayloadConflict,
                        format!(
                            "movement {} changed: original={existing:?}; incoming={movement:?}",
                            movement.id
                        ),
                        now,
                    )));
                    events.extend(self.reconcile_all(now));
                    return events;
                }
            }
        }
        if replacing {
            if let Some(existing) = self
                .executions
                .get(&id)
                .filter(|e| e.finality != Finality::Reorged)
            {
                events.extend(self.apply_reorg(
                    id.chain_id,
                    existing.block.min(incoming.block),
                    now,
                ));
            }
            touched.extend(
                self.movements
                    .values()
                    .filter(|m| m.id.execution == id)
                    .map(Movement::holding),
            );
            self.movements.retain(|key, _| key.execution != id);
            events.push(RelayEvent::MovementsInvalidated(id.clone()));
        }

        let mut execution = match self.executions.remove(&id) {
            Some(mut existing) => {
                existing.order_refs.extend(incoming.order_refs);
                existing.roles.extend(incoming.roles);
                existing.discovered_via.extend(incoming.discovered_via);
                existing.gaps = incoming.gaps;
                // Fresh chain evidence wins over stale fields.
                existing.block = incoming.block;
                existing.block_hash = if replacing {
                    incoming.block_hash
                } else {
                    incoming.block_hash.or(existing.block_hash)
                };
                existing.status = incoming.status;
                existing.finality = incoming.finality;
                existing.timestamp = incoming.timestamp.or(existing.timestamp);
                existing.fee = if replacing {
                    incoming.fee
                } else {
                    incoming.fee.or(existing.fee)
                };
                existing.fee_included_in_movements = incoming.fee_included_in_movements;
                existing
            }
            None => incoming,
        };
        // Link orders that already referenced this execution.
        for order in self.orders.values() {
            for leg in &order.legs {
                if leg.execution_id() == id {
                    execution.order_refs.insert(order.request_id.clone());
                    execution.roles.insert(leg.role);
                }
            }
        }
        // Link claims whose payout transaction this is (the claim row usually
        // arrives before the chain evidence).
        for id_key in self.internal.claims.keys().cloned().collect::<Vec<_>>() {
            let claim = self.internal.claims.get_mut(&id_key).unwrap();
            if claim.asset.chain_id == id.chain_id
                && claim.tx.as_ref() == Some(&id.tx)
                && claim.payout_execution.as_ref() != Some(&id)
            {
                claim.payout_execution = Some(id.clone());
                execution.roles.insert(LegRole::ClaimPayout);
                events.push(RelayEvent::Claim(claim.clone()));
            }
        }
        if execution.order_refs.is_empty() && execution.roles.is_empty() {
            execution.roles.insert(LegRole::Unlinked);
        } else {
            execution.roles.remove(&LegRole::Unlinked);
        }

        for mut movement in movements {
            if movement.id.execution != id {
                // Never accept a movement filed under another execution.
                execution.gaps.insert(EvidenceGap::Other {
                    detail: SmolStr::new(format!(
                        "movement {} filed under execution {id}; dropped",
                        movement.id
                    )),
                });
                continue;
            }
            if movement.id.wallet != movement.wallet {
                execution.gaps.insert(EvidenceGap::Other {
                    detail: SmolStr::new(format!(
                        "movement {} filed under wallet {}; dropped",
                        movement.id, movement.wallet
                    )),
                });
                continue;
            }
            if execution.fee_included_in_movements
                && (movement.id.source.is_fee() || movement.kind == MovementKind::Fee)
            {
                execution.gaps.insert(EvidenceGap::FeeDoubleCountPrevented);
                continue;
            }
            if self.movements.contains_key(&movement.id) {
                continue;
            }
            movement.block = execution.block;
            let holding = movement.holding();
            movement.pre_baseline = self
                .openings
                .get(&holding)
                .is_some_and(|opening| movement.block <= opening.at.number);
            self.movements.insert(movement.id.clone(), movement.clone());
            events.push(RelayEvent::Movement(movement));
            touched.insert(holding);
        }

        // A receipt with zero decoded movements can still carry a coverage
        // failure. Refresh chain holdings so it cannot leave a stale green
        // reconciliation behind.
        touched.extend(
            self.latest
                .keys()
                .filter(|key| key.chain_id() == id.chain_id)
                .cloned(),
        );
        // The chain now knows this transaction: earlier "not found yet" and
        // fetch-failure gaps about it are resolved, not history.
        let resolved: Vec<String> = self
            .coverage
            .iter()
            .filter(|(_, gap)| {
                matches!(&gap.scope, CoverageScope::Execution(scoped) if *scoped == id)
                    && matches!(
                        gap.kind,
                        GapKind::LateCommit | GapKind::RpcError | GapKind::Other
                    )
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in resolved {
            self.coverage.remove(&key);
            events.push(RelayEvent::CoverageResolved(key.into()));
        }
        self.executions.insert(id, execution.clone());
        events.push(RelayEvent::Execution(execution));

        // Late-arriving evidence inside an already reconciled range makes the
        // stored reconciliation stale: recompute.
        for holding in touched {
            if self.latest.contains_key(&holding) {
                events.extend(self.reconcile(&holding, now));
            }
        }
        events
    }

    fn apply_order(&mut self, incoming: OrderLink, now: Timestamp) -> Vec<RelayEvent> {
        if self.compacted_order_replay(&incoming) {
            return self.compacted_history_error(
                format!(
                    "late order {} crosses compacted history",
                    incoming.request_id
                ),
                now,
            );
        }
        if self
            .orders
            .get(&incoming.request_id)
            .is_some_and(|old| old.source_updated_at > incoming.source_updated_at)
        {
            return Vec::new();
        }
        let mut events = Vec::new();
        let request_id = incoming.request_id.clone();
        let order = match self.orders.remove(&request_id) {
            Some(mut existing) => {
                for leg in incoming.legs {
                    match existing
                        .legs
                        .iter_mut()
                        .find(|l| l.chain_id == leg.chain_id && l.tx == leg.tx)
                    {
                        Some(known) => {
                            known.role = leg.role;
                            known.block = leg.block.or(known.block);
                            known.status = leg.status;
                        }
                        None => existing.legs.push(leg),
                    }
                }
                existing.status = incoming.status;
                existing.fail_reason = incoming.fail_reason.or(existing.fail_reason);
                existing.sponsor = incoming.sponsor.or(existing.sponsor);
                existing.user = incoming.user.or(existing.user);
                existing.recipient = incoming.recipient.or(existing.recipient);
                existing.origin_chain_id = incoming.origin_chain_id.or(existing.origin_chain_id);
                existing.destination_chain_id = incoming
                    .destination_chain_id
                    .or(existing.destination_chain_id);
                existing.source_updated_at = incoming.source_updated_at;
                existing
            }
            None => incoming,
        };

        for leg in &order.legs {
            if self.tracking_only {
                self.tracking_order_links
                    .entry(leg.execution_id())
                    .or_default()
                    .insert(request_id.clone(), leg.role);
            }
            if let Some(execution) = self.executions.get_mut(&leg.execution_id()) {
                let before = (execution.order_refs.len(), execution.roles.len());
                execution.order_refs.insert(request_id.clone());
                execution.roles.insert(leg.role);
                execution.roles.remove(&LegRole::Unlinked);
                if before != (execution.order_refs.len(), execution.roles.len()) {
                    events.push(RelayEvent::Execution(execution.clone()));
                }
            }
        }

        self.orders.insert(request_id, order.clone());
        events.push(RelayEvent::Order(order));
        events
    }

    /// Fold a reservation/release event into the derived [`Reservation`].
    /// Returns the arithmetic error (scale mismatch, overflow) instead of
    /// silently keeping a stale total; the caller records it as a gap.
    fn derive_reservation(&mut self, event: &InternalEvent) -> Result<(), AmountError> {
        let Some(request_id) = event.request_id.clone() else {
            return Ok(());
        };
        let bucket = match event.semantics {
            LedgerSemantics::Reservation => 0,
            LedgerSemantics::Release => 1,
            _ => return Ok(()),
        };
        let reservation = self
            .internal
            .reservations
            .entry(request_id.clone())
            .or_insert_with(|| Reservation {
                request_id,
                debits: BTreeMap::new(),
                releases: BTreeMap::new(),
                lifecycle: ReservationLifecycle::OpenOrRedisOnly,
                certainty: Certainty::Inferred,
            });
        let target = if bucket == 0 {
            &mut reservation.debits
        } else {
            &mut reservation.releases
        };
        let magnitude = event.delta.abs()?;
        let zero = Amount::zero(magnitude.decimals())?;
        let entry = target.entry(event.key.clone()).or_insert(zero);
        *entry = entry.checked_add(&magnitude)?;

        reservation.lifecycle = if reservation.releases.is_empty() {
            ReservationLifecycle::OpenOrRedisOnly
        } else if reservation.debits.iter().all(|(key, debit)| {
            reservation
                .releases
                .get(key)
                .is_some_and(|release| release >= debit)
        }) {
            ReservationLifecycle::Released
        } else {
            ReservationLifecycle::PartiallyReleased
        };
        // The lifecycle stays `Inferred` even when individual events are
        // certain: labels alone do not prove reservation semantics.
        Ok(())
    }

    fn apply_internal_events(&mut self, incoming: Vec<InternalEvent>) -> Vec<RelayEvent> {
        let mut events = Vec::new();
        for event in incoming {
            if let Some(existing) = self.internal.events.get(&event.id) {
                if existing != &event {
                    events.extend(self.record_gap(CoverageGap::new(
                        CoverageScope::Holding(existing.key.clone()),
                        GapKind::PayloadConflict,
                        format!(
                            "balance event {} changed: original={existing:?}; incoming={event:?}",
                            event.id
                        ),
                        event.created_at,
                    )));
                    events.extend(self.reconcile_all(event.created_at));
                }
                continue;
            }
            if let Err(err) = self.derive_reservation(&event) {
                let scope = event.request_id.clone().map_or_else(
                    || CoverageScope::Holding(event.key.clone()),
                    CoverageScope::Order,
                );
                events.extend(self.record_gap(CoverageGap::new(
                    scope,
                    GapKind::AccountingError,
                    format!(
                        "balance_events {} ({}) not folded into the reservation view: {err}",
                        event.id, event.context
                    ),
                    event.created_at,
                )));
            }
            self.internal.events.insert(event.id, event.clone());
            events.push(RelayEvent::InternalEvent(event));
        }
        events
    }

    fn apply_claims(&mut self, incoming: Vec<Claim>) -> Vec<RelayEvent> {
        let mut events = Vec::new();
        for mut claim in incoming {
            if self
                .internal
                .claims
                .get(&claim.claim_id)
                .is_some_and(|old| old.source_updated_at > claim.source_updated_at)
            {
                continue;
            }
            if let Some(tx) = &claim.tx {
                let execution_id = ExecutionId {
                    chain_id: claim.asset.chain_id,
                    tx: tx.clone(),
                };
                if let Some(execution) = self.executions.get_mut(&execution_id) {
                    claim.payout_execution = Some(execution_id);
                    if execution.roles.insert(LegRole::ClaimPayout) {
                        execution.roles.remove(&LegRole::Unlinked);
                        events.push(RelayEvent::Execution(execution.clone()));
                    }
                }
            }
            if let Some(existing) = self.internal.claims.get(&claim.claim_id) {
                if existing.payout_execution.is_some() && claim.payout_execution.is_none() {
                    claim.payout_execution = existing.payout_execution.clone();
                }
                if existing == &claim {
                    continue;
                }
            }
            self.internal
                .claims
                .insert(claim.claim_id.clone(), claim.clone());
            events.push(RelayEvent::Claim(claim));
        }
        events
    }

    fn apply_reorg(
        &mut self,
        chain_id: ChainId,
        from_block: u64,
        now: Timestamp,
    ) -> Vec<RelayEvent> {
        if self
            .recovery
            .through_blocks
            .get(&chain_id)
            .is_some_and(|floor| from_block <= *floor)
        {
            return self.compacted_history_error(format!("reorg on chain {chain_id} at {from_block} crosses compacted history; archived replay required"), now);
        }
        let mut events = self.invalidate_settlements(chain_id, from_block);
        events.push(RelayEvent::CheckpointsInvalidated {
            chain_id,
            from_block,
        });
        let mut touched: BTreeSet<HoldingKey> = BTreeSet::new();
        for id in self.executions.keys().cloned().collect::<Vec<_>>() {
            let execution = self.executions.get_mut(&id).unwrap();
            if execution.id.chain_id == chain_id
                && execution.block >= from_block
                && execution.finality != Finality::Reorged
            {
                execution.finality = Finality::Reorged;
                events.push(RelayEvent::Execution(execution.clone()));
                for movement in self.movements.values() {
                    if movement.id.execution == execution.id {
                        touched.insert(movement.holding());
                    }
                }
            }
        }
        // Balance observations taken at or above the reorged block were read
        // on a block that is no longer canonical: they cannot anchor or close
        // a reconciliation any more. Drop them; the next pinned checkpoint
        // re-anchors the holding.
        let affected: Vec<HoldingKey> = self
            .openings
            .iter()
            .chain(self.latest.iter())
            .filter(|(key, checkpoint)| {
                key.chain_id() == chain_id && checkpoint.at.number >= from_block
            })
            .map(|(key, _)| key.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for key in &affected {
            if self
                .openings
                .get(key)
                .is_some_and(|opening| opening.at.number >= from_block)
            {
                self.openings.remove(key);
                events.extend(self.refresh_pre_baseline(key));
            }
            if self
                .latest
                .get(key)
                .is_some_and(|latest| latest.at.number >= from_block)
            {
                self.latest.remove(key);
            }
            if let Some(reconciliation) = self.reconciliations.get_mut(key) {
                reconciliation.status = ReconciliationStatus::Unverifiable(SmolStr::new(format!(
                    "balance observation in reorged range (>= {from_block})"
                )));
                reconciliation.computed_at = now;
                events.push(RelayEvent::Reconciliation(reconciliation.clone()));
            }
            touched.insert(key.clone());
        }
        events.extend(self.record_gap(CoverageGap::new(
            CoverageScope::Source(SmolStr::new(format!("chain:{chain_id}"))),
            GapKind::ReorgDetected { from_block },
            format!(
                "executions and balance observations at or above block {from_block} invalidated"
            ),
            now,
        )));
        for holding in touched {
            events.extend(self.reconcile(&holding, now));
        }
        events
    }

    /// Compact read-only view for reporting.
    pub fn summary(&self) -> RelaySummary {
        self.summary_at(Timestamp::now())
    }

    pub fn summary_at(&self, now: Timestamp) -> RelaySummary {
        let holdings = self
            .latest
            .iter()
            .filter(|(key, _)| self.chain_is_fresh(key.chain_id(), now))
            .map(|(key, latest)| HoldingSummary {
                key: key.clone(),
                symbol: self.assets.get(&key.asset).map(|a| a.symbol.clone()),
                opening: self.openings.get(key).map(|c| c.balance),
                latest: latest.balance,
                at: latest.at.clone(),
                reconciliation: self.reconciliations.get(key).cloned(),
            })
            .collect();
        RelaySummary {
            stale_chains: self.stale_chains(now),
            complete: !self.balance_policies.is_empty() && self.stale_chains(now).is_empty(),
            tracked_wallets: self.wallets.len(),
            assets: self.assets.len(),
            executions: self.executions.len(),
            movements: self.movements.len(),
            orders: self.orders.len(),
            internal_events: self.internal.events.len(),
            claims: self.internal.claims.len(),
            open_reservations: self
                .internal
                .reservations
                .values()
                .filter(|r| r.lifecycle != ReservationLifecycle::Released)
                .count(),
            discrepancies: self
                .reconciliations
                .values()
                .filter(|r| r.status == ReconciliationStatus::Discrepancy)
                .count(),
            unverifiable: self
                .reconciliations
                .values()
                .filter(|r| matches!(r.status, ReconciliationStatus::Unverifiable(_)))
                .count(),
            coverage_gaps: self.coverage.len(),
            holdings,
            cursors: self
                .cursors
                .values()
                .filter(|c| !c.name.starts_with("relay:kafka:row:"))
                .cloned()
                .collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct HoldingSummary {
    pub key: HoldingKey,
    pub symbol: Option<SmolStr>,
    pub opening: Option<Amount>,
    pub latest: Amount,
    pub at: ChainPoint,
    pub reconciliation: Option<Reconciliation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct RelaySummary {
    pub stale_chains: Vec<ChainId>,
    pub complete: bool,
    pub tracked_wallets: usize,
    pub assets: usize,
    pub executions: usize,
    pub movements: usize,
    pub orders: usize,
    pub internal_events: usize,
    pub claims: usize,
    pub open_reservations: usize,
    pub discrepancies: usize,
    pub unverifiable: usize,
    pub coverage_gaps: usize,
    pub holdings: Vec<HoldingSummary>,
    pub cursors: Vec<Cursor>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::amount::RawUnits;
    use chrono::{TimeZone, Utc};

    const WALLET: &str = "0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2";
    const OTHER: &str = "0x1111111111111111111111111111111111111111";
    const TX_A: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";
    const TX_B: &str = "0x00000000000000000000000000000000000000000000000000000000000000bb";
    const SIG: &str =
        "5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW";

    fn now() -> Timestamp {
        Utc.timestamp_opt(1_700_000_000, 0).unwrap().into()
    }

    fn wallet() -> WalletAddress {
        Address::evm(WALLET).unwrap()
    }

    fn eth() -> AssetId {
        AssetId::native(1)
    }

    fn holding() -> HoldingKey {
        HoldingKey {
            wallet: wallet(),
            asset: eth(),
        }
    }

    fn amt(raw: &str) -> Amount {
        Amount::from_raw(&RawUnits::parse(raw).unwrap(), 18).unwrap()
    }

    fn neg(raw: &str) -> Amount {
        amt(raw).checked_neg().unwrap()
    }

    fn exec_id(tx: &str) -> ExecutionId {
        ExecutionId {
            chain_id: 1,
            tx: TxId::evm(tx).unwrap(),
        }
    }

    fn execution(tx: &str, block: u64, status: ExecutionStatus, fee_wei: &str) -> Execution {
        Execution {
            block_hash: None,
            id: exec_id(tx),
            block,
            timestamp: Some(now()),
            status,
            fee: Some(ExecutionFee {
                payer: wallet(),
                asset: eth(),
                amount: amt(fee_wei),
            }),
            fee_included_in_movements: false,
            finality: Finality::Final,
            order_refs: BTreeSet::new(),
            roles: BTreeSet::new(),
            discovered_via: BTreeSet::from([DiscoverySource::WalletHistory]),
            gaps: BTreeSet::new(),
        }
    }

    fn movement(tx: &str, source: MovementSource, delta: Amount, kind: MovementKind) -> Movement {
        Movement {
            id: MovementId {
                execution: exec_id(tx),
                source,
                wallet: wallet(),
            },
            wallet: wallet(),
            asset: eth(),
            delta,
            kind,
            counterparty: Some(Address::evm(OTHER).unwrap()),
            block: 0,
            pre_baseline: false,
        }
    }

    fn order(request_id: &str, status: &str, legs: Vec<OrderLeg>) -> OrderLink {
        OrderLink {
            request_id: request_id.into(),
            status: status.into(),
            origin_chain_id: Some(1),
            destination_chain_id: Some(8453),
            user: Some(Address::evm(OTHER).unwrap()),
            recipient: None,
            sponsor: None,
            legs,
            fail_reason: None,
            source_updated_at: now(),
        }
    }

    fn leg(tx: &str, role: LegRole) -> OrderLeg {
        OrderLeg {
            role,
            chain_id: 1,
            tx: TxId::evm(tx).unwrap(),
            block: None,
            status: ExecutionStatus::Success,
        }
    }

    #[test]
    fn tracking_checkpoints_are_fresh_observations_without_audit_work() {
        let mut state = RelayState::default();
        state.enable_tracking();
        let first = checkpoint(100, "1000");
        assert_eq!(
            state.apply(RelayAction::BalanceObserved(first.clone()), now()),
            vec![RelayEvent::Checkpoint(first.clone())]
        );
        let mut repeated = first.clone();
        repeated.observed_at = (Utc::now()).into();
        assert!(state
            .apply(RelayAction::BalanceObserved(repeated), now())
            .is_empty());
        assert_eq!(state.latest[&holding()].observed_at, first.observed_at);
        state.apply(RelayAction::BalanceObserved(checkpoint(99, "900")), now());
        assert_eq!(state.latest[&holding()].at.number, 100);
        state.apply(RelayAction::BalanceObserved(checkpoint(101, "1200")), now());
        assert_eq!(state.latest[&holding()].balance, amt("1200"));
        assert!(state.openings.is_empty());
        assert!(state.reconciliations.is_empty());
    }

    #[test]
    fn tracking_links_deduplicates_and_rejects_conflicting_payloads() {
        let mut state = RelayState::default();
        state.enable_tracking();
        state.apply(
            RelayAction::OrderUpserted(order(
                "request",
                "success",
                vec![leg(TX_A, LegRole::Deposit)],
            )),
            now(),
        );
        let action = RelayAction::ExecutionObserved {
            execution: execution(TX_A, 101, ExecutionStatus::Success, "2"),
            movements: vec![movement(
                TX_A,
                MovementSource::EvmCallValue,
                amt("100"),
                MovementKind::Transfer,
            )],
        };
        state.apply(action.clone(), now());
        assert!(state.executions[&exec_id(TX_A)]
            .order_refs
            .contains("request"));
        assert!(state.apply(action, now()).is_empty());
        let conflict = state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 101, ExecutionStatus::Success, "2"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    amt("999"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        assert!(conflict
            .iter()
            .any(|e| matches!(e, RelayEvent::Coverage(g) if g.kind == GapKind::PayloadConflict)));
        assert_eq!(state.movements.values().next().unwrap().delta, amt("100"));
        assert_eq!(state.movements.len(), 1);
    }

    #[test]
    fn tracking_reorg_and_reinclusion_replay_preserve_other_chains() {
        let mut state = RelayState::default();
        state.enable_tracking();
        let mut history = Vec::new();
        let mut other = checkpoint(105, "300");
        other.key.asset = AssetId::native(8453);
        for action in [
            RelayAction::BalanceObserved(checkpoint(100, "1000")),
            RelayAction::BalanceObserved(other.clone()),
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 101, ExecutionStatus::Success, "2"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    amt("100"),
                    MovementKind::Transfer,
                )],
            },
            RelayAction::BalanceObserved(checkpoint(102, "1100")),
            RelayAction::ReorgDetected {
                chain_id: 1,
                from_block: 101,
            },
        ] {
            history.extend(state.apply(action, now()));
        }
        assert!(!state.latest.contains_key(&holding()));
        assert_eq!(state.latest[&other.key], other);
        assert_eq!(state.executions[&exec_id(TX_A)].finality, Finality::Reorged);
        history.extend(state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 103, ExecutionStatus::Success, "3"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    amt("200"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        ));
        history.extend(state.apply(RelayAction::BalanceObserved(checkpoint(104, "1200")), now()));
        assert_eq!(state.movements.len(), 1);
        assert_eq!(state.movements.values().next().unwrap().delta, amt("200"));
        let mut restored = RelayState::default();
        for event in history {
            restored.restore_event(event);
        }
        restored.enable_tracking();
        assert_eq!(restored, state);
    }

    /// Offline hot-state benchmark; intentionally no RPC or database setup.
    #[test]
    fn tracking_large_history_snapshot_latency() {
        let published = crate::SharedState::default();
        let mut state = crate::State::default();
        state.relay.enable_tracking();
        for n in 1..=50_000 {
            let tx = format!("0x{n:064x}");
            state.relay.apply(
                RelayAction::ExecutionObserved {
                    execution: execution(&tx, n, ExecutionStatus::Success, "1"),
                    movements: vec![movement(
                        &tx,
                        MovementSource::EvmCallValue,
                        amt("1"),
                        MovementKind::Transfer,
                    )],
                },
                now(),
            );
        }
        published.publish(state.clone());
        let held_reader = published.read();
        let mut samples = Vec::new();
        for n in 0..2_000 {
            let action = RelayAction::BalanceObserved(checkpoint(60_000 + n, "1000"));
            let started = std::time::Instant::now();
            let events = state.relay.apply(action, now());
            published.publish(state.clone());
            samples.push(started.elapsed().as_nanos());
            assert_eq!(events.len(), 1);
        }
        assert!(
            held_reader.relay.latest.is_empty(),
            "a held reader retains its immutable snapshot"
        );
        assert_eq!(published.read().relay.latest[&holding()].at.number, 61_999);
        samples.sort_unstable();
        eprintln!("offline tracking: 50k executions + 50k movements, 2000 balance updates + snapshot publish: p50={}us p90={}us p99={}us max={}us", samples[999]/1000, samples[1799]/1000, samples[1979]/1000, samples[1999]/1000);
    }

    #[test]
    fn scoped_gap_updates_match_full_reconciliation() {
        let mut base = RelayState::default();
        for chain_id in [1, 8453] {
            for owner in [wallet(), Address::evm(OTHER).unwrap()] {
                let key = HoldingKey {
                    wallet: owner,
                    asset: AssetId::native(chain_id),
                };
                for block in [100, 105] {
                    base.apply(
                        RelayAction::BalanceObserved(BalanceCheckpoint {
                            key: key.clone(),
                            ..checkpoint(block, "100")
                        }),
                        now(),
                    );
                }
            }
        }
        base.apply(
            RelayAction::OrderUpserted(order(
                "known",
                "pending",
                vec![leg(TX_A, LegRole::Deposit)],
            )),
            now(),
        );
        for scope in [
            CoverageScope::Holding(HoldingKey {
                wallet: wallet(),
                asset: eth(),
            }),
            CoverageScope::Wallet(WalletKey {
                chain_id: 1,
                wallet: wallet(),
            }),
            CoverageScope::Asset(eth()),
            CoverageScope::Execution(exec_id(TX_A)),
            CoverageScope::Order("known".into()),
            CoverageScope::Order("unknown".into()),
            CoverageScope::Source("chain:1".into()),
            CoverageScope::Source("global".into()),
        ] {
            let gap = CoverageGap::new(scope, GapKind::TraceUnavailable, "test", now());
            let mut scoped = base.clone();
            scoped.apply(RelayAction::CoverageGap(gap.clone()), now());
            let mut full = base.clone();
            full.record_gap(gap);
            full.reconcile_all(now());
            assert_eq!(scoped.reconciliations, full.reconciliations);
            assert_eq!(scoped.coverage, full.coverage);
        }
    }

    #[test]
    fn verbose_chain_gap_is_scoped_and_keeps_full_evidence_once() {
        let mut state = RelayState::default();
        for chain_id in [1, 8453] {
            state.apply(
                RelayAction::BalanceObserved(BalanceCheckpoint {
                    key: HoldingKey {
                        wallet: wallet(),
                        asset: AssetId::native(chain_id),
                    },
                    ..checkpoint(100, "100")
                }),
                now(),
            );
        }
        let detail = "response-data-🔥".repeat(1000);
        let gap = CoverageGap::new(
            CoverageScope::Source("chain:1".into()),
            GapKind::RpcError,
            detail.clone(),
            now(),
        );
        let gap_key = gap.key();
        state.apply(RelayAction::CoverageGap(gap), now());
        assert_eq!(state.coverage[&gap_key].detail, detail);
        let affected = &state.reconciliations[&holding()].caveats;
        assert_eq!(affected.len(), 1);
        assert!(affected[0].len() < 1500);
        assert!(affected[0].contains(&gap_key));
        let other = HoldingKey {
            wallet: wallet(),
            asset: AssetId::native(8453),
        };
        assert!(state.reconciliations[&other].caveats.is_empty());
    }

    #[test]
    fn identity_keys_round_trip_as_strings() {
        let id = exec_id(TX_A);
        assert_eq!(id.to_string().parse::<ExecutionId>().unwrap(), id);
        let mid = MovementId {
            execution: id,
            source: MovementSource::EvmInternalCall {
                trace_path: "0.2.1".into(),
            },
            wallet: wallet(),
        };
        assert_eq!(
            mid.to_string(),
            format!("1|{TX_A}|trace:0.2.1|{}", WALLET.to_lowercase())
        );
        assert_eq!(mid.to_string().parse::<MovementId>().unwrap(), mid);
        for source in [
            MovementSource::EvmLog { log_index: 7 },
            MovementSource::EvmCallValue,
            MovementSource::EvmGasFee,
            MovementSource::SvmLamports { account_index: 3 },
            MovementSource::SvmToken { account_index: 9 },
            MovementSource::SvmFee,
        ] {
            assert_eq!(
                source.to_string().parse::<MovementSource>().unwrap(),
                source
            );
        }
        let key = holding();
        assert_eq!(
            key.to_string(),
            format!("1:native|{}", WALLET.to_lowercase())
        );
        assert_eq!(key.to_string().parse::<HoldingKey>().unwrap(), key);
        let json = serde_json::to_string(&BTreeMap::from([(key, 1)])).unwrap();
        assert!(json.starts_with("{\"1:native|0x95dd"));

        let sig = TxId::svm(SIG).unwrap();
        assert_eq!(sig.as_str(), SIG);
        assert!(TxId::evm("0x1234").is_err());
        assert!(TxId::svm("abc").is_err());
    }

    #[test]
    fn duplicate_execution_via_two_orders_counts_once() {
        let mut state = RelayState::default();
        let exec = execution(TX_A, 100, ExecutionStatus::Success, "21000");
        let movements = vec![
            movement(
                TX_A,
                MovementSource::EvmCallValue,
                neg("1000"),
                MovementKind::Transfer,
            ),
            movement(
                TX_A,
                MovementSource::EvmGasFee,
                neg("21000"),
                MovementKind::Fee,
            ),
        ];
        // Two orders reference the same fill.
        state.apply(
            RelayAction::OrderUpserted(order("req-1", "success", vec![leg(TX_A, LegRole::Fill)])),
            now(),
        );
        state.apply(
            RelayAction::OrderUpserted(order("req-2", "success", vec![leg(TX_A, LegRole::Fill)])),
            now(),
        );
        state.apply(
            RelayAction::ExecutionObserved {
                execution: exec.clone(),
                movements: movements.clone(),
            },
            now(),
        );
        // Re-observed through wallet history.
        let events = state.apply(
            RelayAction::ExecutionObserved {
                execution: exec,
                movements,
            },
            now(),
        );
        assert_eq!(state.executions.len(), 1);
        assert_eq!(state.movements.len(), 2);
        let stored = &state.executions[&exec_id(TX_A)];
        assert_eq!(
            stored.order_refs,
            BTreeSet::from([RequestId::from("req-1"), RequestId::from("req-2")])
        );
        assert_eq!(stored.roles, BTreeSet::from([LegRole::Fill]));
        assert!(
            !events.iter().any(|e| matches!(e, RelayEvent::Movement(_))),
            "re-observation emits no new movement events"
        );
    }

    #[test]
    fn order_arriving_after_execution_links_it() {
        let mut state = RelayState::default();
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 100, ExecutionStatus::Success, "1"),
                movements: vec![],
            },
            now(),
        );
        assert_eq!(
            state.executions[&exec_id(TX_A)].roles,
            BTreeSet::from([LegRole::Unlinked])
        );
        let events = state.apply(
            RelayAction::OrderUpserted(order(
                "req-9",
                "success",
                vec![leg(TX_A, LegRole::Deposit)],
            )),
            now(),
        );
        let stored = &state.executions[&exec_id(TX_A)];
        assert_eq!(stored.roles, BTreeSet::from([LegRole::Deposit]));
        assert!(stored.order_refs.contains("req-9"));
        assert!(events.iter().any(|e| matches!(e, RelayEvent::Execution(_))));
        assert!(events.iter().any(|e| matches!(e, RelayEvent::Order(_))));
    }

    #[test]
    fn failed_transaction_keeps_only_its_fee() {
        let mut state = RelayState::default();
        state.apply(
            RelayAction::BalanceObserved(checkpoint(50, "1000000")),
            now(),
        );
        let failed = execution(TX_B, 60, ExecutionStatus::Failed, "30000");
        state.apply(
            RelayAction::ExecutionObserved {
                execution: failed,
                movements: vec![movement(
                    TX_B,
                    MovementSource::EvmGasFee,
                    neg("30000"),
                    MovementKind::Fee,
                )],
            },
            now(),
        );
        state.apply(
            RelayAction::BalanceObserved(checkpoint(70, "970000")),
            now(),
        );
        let rec = &state.reconciliations[&holding()];
        assert_eq!(rec.status, ReconciliationStatus::Reconciled);
        assert_eq!(rec.covered_movements, neg("30000"));
        assert_eq!(rec.movements_counted, 1);
        assert_eq!(
            state.executions[&exec_id(TX_B)].status,
            ExecutionStatus::Failed
        );
    }

    #[test]
    fn fee_inside_net_movement_is_not_deducted_twice() {
        let mut state = RelayState::default();
        let mut exec = execution(TX_A, 10, ExecutionStatus::Success, "5000");
        exec.fee_included_in_movements = true;
        let events = state.apply(
            RelayAction::ExecutionObserved {
                execution: exec,
                movements: vec![
                    movement(
                        TX_A,
                        MovementSource::SvmLamports { account_index: 0 },
                        neg("105000"),
                        MovementKind::Transfer,
                    ),
                    movement(TX_A, MovementSource::SvmFee, neg("5000"), MovementKind::Fee),
                ],
            },
            now(),
        );
        assert_eq!(state.movements.len(), 1, "fee movement rejected");
        let stored = &state.executions[&exec_id(TX_A)];
        assert!(stored.gaps.contains(&EvidenceGap::FeeDoubleCountPrevented));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, RelayEvent::Movement(_)))
                .count(),
            1
        );
    }

    #[test]
    fn pre_baseline_movements_are_never_replayed() {
        let mut state = RelayState::default();
        // Movement known before any checkpoint.
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 90, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    amt("500"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        // Opening balance already includes it.
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        let m = state.movements.values().next().unwrap();
        assert!(m.pre_baseline);
        // Movement discovered later but at a block before the opening.
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_B, 95, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_B,
                    MovementSource::EvmCallValue,
                    amt("400"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        state.apply(RelayAction::BalanceObserved(checkpoint(110, "1000")), now());
        let rec = &state.reconciliations[&holding()];
        assert_eq!(rec.movements_counted, 0);
        assert_eq!(rec.status, ReconciliationStatus::Reconciled);
        assert_eq!(rec.expected, amt("1000"));
    }

    fn checkpoint(block: u64, balance: &str) -> BalanceCheckpoint {
        self::checkpoint_pinned(block, balance, true)
    }

    fn checkpoint_pinned(block: u64, balance: &str, pinned: bool) -> BalanceCheckpoint {
        BalanceCheckpoint {
            key: holding(),
            balance: amt(balance),
            at: ChainPoint {
                number: block,
                pinned,
                hash: None,
            },
            observed_at: now(),
            source: ObservationSource::EvmMulticall,
        }
    }

    #[test]
    fn discrepancy_is_preserved_and_unpinned_is_unverifiable() {
        let mut state = RelayState::default();
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        // Unknown incoming transfer of 250 happened; we never saw a movement.
        state.apply(RelayAction::BalanceObserved(checkpoint(120, "1250")), now());
        let rec = &state.reconciliations[&holding()];
        assert_eq!(rec.status, ReconciliationStatus::Discrepancy);
        assert_eq!(rec.difference, amt("250"));
        assert_eq!(rec.expected, amt("1000"));
        // The opening is not rewritten to hide the gap.
        assert_eq!(state.openings[&holding()].balance, amt("1000"));

        // Late evidence for the range repairs it.
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 110, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    amt("250"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        assert_eq!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Reconciled
        );

        state.apply(
            RelayAction::BalanceObserved(checkpoint_pinned(130, "1250", false)),
            now(),
        );
        assert!(matches!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Unverifiable(_)
        ));
        assert!(state.coverage.values().any(|g| g.kind == GapKind::Unpinned));
    }

    #[test]
    fn reorg_excludes_movements_and_records_gap() {
        let mut state = RelayState::default();
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 105, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("100"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        state.apply(RelayAction::BalanceObserved(checkpoint(110, "900")), now());
        assert_eq!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Reconciled
        );
        state.apply(
            RelayAction::ReorgDetected {
                chain_id: 1,
                from_block: 105,
            },
            now(),
        );
        assert_eq!(state.executions[&exec_id(TX_A)].finality, Finality::Reorged);
        // The observation at 110 sits in the reorged range: it can no longer
        // close the reconciliation.
        assert!(matches!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Unverifiable(_)
        ));
        assert!(!state.latest.contains_key(&holding()));
        assert!(state
            .coverage
            .values()
            .any(|g| matches!(g.kind, GapKind::ReorgDetected { from_block: 105 })));
        // A canonical checkpoint arrives; the reorged movement stays excluded
        // and the difference it leaves is preserved, not written away.
        state.apply(RelayAction::BalanceObserved(checkpoint(112, "900")), now());
        let rec = &state.reconciliations[&holding()];
        assert_eq!(rec.movements_counted, 0);
        assert_eq!(rec.status, ReconciliationStatus::Discrepancy);
        assert_eq!(rec.difference, neg("100"));
        assert_eq!(
            state.openings[&holding()].at.number,
            100,
            "opening below the reorg stays"
        );
    }

    fn internal(
        id: i64,
        context: &str,
        delta: Amount,
        request: Option<&str>,
        semantics: LedgerSemantics,
    ) -> InternalEvent {
        InternalEvent {
            id,
            key: holding(),
            delta,
            balance_after: amt("0"),
            context: context.into(),
            request_id: request.map(Into::into),
            request_id_source: RequestIdSource::ContextData,
            created_at: now(),
            semantics,
            certainty: Certainty::Inferred,
        }
    }

    #[test]
    fn changed_internal_event_is_a_conflict_without_changing_reservations() {
        let mut state = RelayState::default();
        let original = internal(
            1,
            "set-pending-amount",
            neg("100"),
            Some("req"),
            LedgerSemantics::Reservation,
        );
        state.apply(RelayAction::InternalEvents(vec![original.clone()]), now());
        let mut changed = original.clone();
        changed.delta = neg("200");
        state.apply(RelayAction::InternalEvents(vec![changed]), now());
        assert_eq!(state.internal.events[&1], original);
        assert_eq!(
            state.internal.reservations["req"].debits[&holding()],
            amt("100")
        );
        assert!(state
            .coverage
            .values()
            .any(|gap| gap.kind == GapKind::PayloadConflict));
    }

    #[test]
    fn reservation_release_lifecycle_is_inferred_and_visible() {
        let mut state = RelayState::default();
        let other_key = HoldingKey {
            wallet: wallet(),
            asset: AssetId::native(10),
        };
        let mut second = internal(
            2,
            "set-pending-amount",
            neg("40"),
            Some("req-s"),
            LedgerSemantics::Reservation,
        );
        second.key = other_key.clone();
        state.apply(
            RelayAction::InternalEvents(vec![
                internal(
                    1,
                    "set-pending-amount",
                    neg("60"),
                    Some("req-s"),
                    LedgerSemantics::Reservation,
                ),
                second,
                // Duplicate id must be ignored.
                internal(
                    1,
                    "set-pending-amount",
                    neg("60"),
                    Some("req-s"),
                    LedgerSemantics::Reservation,
                ),
            ]),
            now(),
        );
        assert_eq!(state.internal.events.len(), 2);
        let reservation = &state.internal.reservations["req-s"];
        assert_eq!(
            reservation.debits.len(),
            2,
            "one reservation debits two rows"
        );
        assert_eq!(reservation.lifecycle, ReservationLifecycle::OpenOrRedisOnly);
        assert_eq!(reservation.certainty, Certainty::Inferred);

        state.apply(
            RelayAction::InternalEvents(vec![internal(
                3,
                "unset-pending-amount",
                amt("60"),
                Some("req-s"),
                LedgerSemantics::Release,
            )]),
            now(),
        );
        assert_eq!(
            state.internal.reservations["req-s"].lifecycle,
            ReservationLifecycle::PartiallyReleased
        );
        let mut release_other = internal(
            4,
            "unset-pending-amount",
            amt("40"),
            Some("req-s"),
            LedgerSemantics::Release,
        );
        release_other.key = other_key;
        state.apply(RelayAction::InternalEvents(vec![release_other]), now());
        assert_eq!(
            state.internal.reservations["req-s"].lifecycle,
            ReservationLifecycle::Released
        );
    }

    #[test]
    fn app_credit_claim_payout_are_distinct_and_linked() {
        let mut state = RelayState::default();
        let usdc = AssetId::token(
            8453,
            Address::evm("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913").unwrap(),
        );
        let credit = InternalEvent {
            id: 10,
            key: HoldingKey {
                wallet: wallet(),
                asset: usdc.clone(),
            },
            delta: Amount::from_raw(&RawUnits::parse("1000000").unwrap(), 6).unwrap(),
            balance_after: Amount::from_raw(&RawUnits::parse("1000000").unwrap(), 6).unwrap(),
            context: "pay-fees".into(),
            request_id: Some("req-fee".into()),
            request_id_source: RequestIdSource::Column,
            created_at: now(),
            semantics: LedgerSemantics::FeeCredit,
            certainty: Certainty::Inferred,
        };
        state.apply(RelayAction::InternalEvents(vec![credit]), now());

        let mut claim = Claim {
            claim_id: "0xclaim".into(),
            wallet: wallet(),
            recipient: Address::evm(OTHER).unwrap(),
            asset: usdc,
            amount: Amount::from_raw(&RawUnits::parse("1000000").unwrap(), 6).unwrap(),
            tx: None,
            status: ClaimStatus::Pending,
            created_at: now(),
            source_updated_at: now(),
            payout_execution: None,
        };
        state.apply(RelayAction::ClaimsUpserted(vec![claim.clone()]), now());
        assert_eq!(
            state.internal.claims["0xclaim"].status,
            ClaimStatus::Pending
        );

        // Payout confirmed; the payout tx is observed on chain later.
        claim.status = ClaimStatus::Confirmed;
        claim.tx = Some(TxId::evm(TX_B).unwrap());
        state.apply(RelayAction::ClaimsUpserted(vec![claim.clone()]), now());
        assert!(state.internal.claims["0xclaim"].payout_execution.is_none());

        let payout = Execution {
            id: ExecutionId {
                chain_id: 8453,
                tx: TxId::evm(TX_B).unwrap(),
            },
            ..execution(TX_B, 500, ExecutionStatus::Success, "1")
        };
        state.apply(
            RelayAction::ExecutionObserved {
                execution: payout,
                movements: vec![],
            },
            now(),
        );
        state.apply(RelayAction::ClaimsUpserted(vec![claim]), now());
        let stored = &state.internal.claims["0xclaim"];
        assert_eq!(
            stored.payout_execution,
            Some(ExecutionId {
                chain_id: 8453,
                tx: TxId::evm(TX_B).unwrap()
            })
        );
        assert!(state.executions[&stored.payout_execution.clone().unwrap()]
            .roles
            .contains(&LegRole::ClaimPayout));
        // Internal credit still exists independently of the payout.
        assert_eq!(state.internal.events.len(), 1);
    }

    #[test]
    fn restart_replays_events_without_double_counting() {
        let mut state = RelayState::default();
        let mut persisted = Vec::new();
        persisted.extend(state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now()));
        persisted.extend(state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 105, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("100"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        ));
        persisted.extend(state.apply(RelayAction::BalanceObserved(checkpoint(110, "900")), now()));
        persisted.extend(state.apply(
            RelayAction::SetCursor(Cursor {
                name: "orders".into(),
                value: "2024-01-01T00:00:00Z|req".into(),
                updated_at: now(),
            }),
            now(),
        ));

        let mut restored = RelayState::default();
        for event in persisted {
            restored.restore_event(event);
        }
        assert_eq!(restored.openings[&holding()].at.number, 100);
        assert_eq!(restored.latest[&holding()].at.number, 110);
        assert_eq!(restored.movements.len(), 1);
        assert_eq!(
            restored.cursor("orders").unwrap().value,
            "2024-01-01T00:00:00Z|req"
        );

        // The reader re-scans an overlap window after restart: same execution
        // and checkpoint again must not change balances or counts.
        restored.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 105, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("100"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        restored.apply(RelayAction::BalanceObserved(checkpoint(110, "900")), now());
        assert_eq!(restored.movements.len(), 1);
        let rec = &restored.reconciliations[&holding()];
        assert_eq!(rec.status, ReconciliationStatus::Reconciled);
        assert_eq!(rec.movements_counted, 1);
        assert_eq!(restored.openings[&holding()].balance, amt("1000"));
    }

    #[test]
    fn coverage_gaps_dedupe_by_scope_and_kind() {
        let mut state = RelayState::default();
        let gap = CoverageGap::new(
            CoverageScope::Wallet(WalletKey {
                chain_id: 1,
                wallet: wallet(),
            }),
            GapKind::TraceUnavailable,
            "debug_traceTransaction not supported",
            now(),
        );
        state.apply(RelayAction::CoverageGap(gap.clone()), now());
        state.apply(RelayAction::CoverageGap(gap), now());
        assert_eq!(state.coverage.len(), 1);
        assert_eq!(state.coverage.values().next().unwrap().occurrences, 2);
        // Gaps on the wallet show up as caveats on its reconciliations.
        state.apply(RelayAction::BalanceObserved(checkpoint(1, "1")), now());
        assert_eq!(state.reconciliations[&holding()].caveats.len(), 1);
    }

    #[test]
    fn scale_mismatch_becomes_accounting_gap_not_panic() {
        let mut state = RelayState::default();
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        let wrong_scale = Movement {
            delta: Amount::from_raw(&RawUnits::parse("1").unwrap(), 6).unwrap(),
            ..movement(
                TX_A,
                MovementSource::EvmCallValue,
                amt("1"),
                MovementKind::Transfer,
            )
        };
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 105, ExecutionStatus::Success, "1"),
                movements: vec![wrong_scale],
            },
            now(),
        );
        // The movement sits after the latest checkpoint, so nothing is summed
        // yet; the next checkpoint pulls it into the covered range.
        assert_eq!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Reconciled
        );
        state.apply(RelayAction::BalanceObserved(checkpoint(110, "1000")), now());
        let rec = &state.reconciliations[&holding()];
        assert!(matches!(rec.status, ReconciliationStatus::Unverifiable(_)));
        assert!(state
            .coverage
            .values()
            .any(|g| g.kind == GapKind::AccountingError));
    }

    #[test]
    fn unpinned_first_checkpoint_never_anchors() {
        let mut state = RelayState::default();
        state.apply(
            RelayAction::BalanceObserved(checkpoint_pinned(100, "1000", false)),
            now(),
        );
        assert!(
            state.openings.is_empty(),
            "unpinned observations never anchor"
        );
        assert!(state.latest.contains_key(&holding()));
        assert!(matches!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Unverifiable(_)
        ));
        // The first pinned checkpoint becomes the opening.
        state.apply(RelayAction::BalanceObserved(checkpoint(110, "1000")), now());
        assert_eq!(state.openings[&holding()].at.number, 110);
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 115, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("100"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        state.apply(RelayAction::BalanceObserved(checkpoint(120, "900")), now());
        let rec = &state.reconciliations[&holding()];
        assert_eq!(rec.status, ReconciliationStatus::Reconciled);
        assert_eq!(rec.movements_counted, 1);
    }

    #[test]
    fn lower_block_pinned_checkpoint_re_anchors_the_holding() {
        let mut state = RelayState::default();
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 98, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("50"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        assert!(state.movements.values().next().unwrap().pre_baseline);
        // A lagging node reports an earlier pinned observation.
        let events = state.apply(RelayAction::BalanceObserved(checkpoint(95, "1050")), now());
        assert_eq!(state.openings[&holding()].at.number, 95);
        assert!(
            !state.movements.values().next().unwrap().pre_baseline,
            "the movement is now inside the covered range"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, RelayEvent::Movement(m) if !m.pre_baseline)));
        state.apply(RelayAction::BalanceObserved(checkpoint(110, "1000")), now());
        let rec = &state.reconciliations[&holding()];
        assert_eq!(rec.status, ReconciliationStatus::Reconciled);
        assert_eq!(rec.movements_counted, 1);
        assert_eq!(rec.expected, amt("1000"));
    }

    #[test]
    fn restore_matches_live_state_for_out_of_order_checkpoints() {
        let mut live = RelayState::default();
        let mut persisted = Vec::new();
        persisted.extend(live.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now()));
        persisted.extend(live.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 98, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("50"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        ));
        persisted.extend(live.apply(RelayAction::BalanceObserved(checkpoint(95, "1050")), now()));
        persisted.extend(live.apply(
            RelayAction::BalanceObserved(checkpoint_pinned(120, "1000", false)),
            now(),
        ));
        persisted.extend(live.apply(RelayAction::BalanceObserved(checkpoint(110, "1000")), now()));

        // DuckDB replays checkpoints ordered by block; simulate that order.
        let mut checkpoints: Vec<RelayEvent> = persisted
            .iter()
            .filter(|e| matches!(e, RelayEvent::Checkpoint(_)))
            .cloned()
            .collect();
        checkpoints.sort_by_key(|e| match e {
            RelayEvent::Checkpoint(c) => c.at.number,
            _ => 0,
        });
        let mut restored = RelayState::default();
        for event in checkpoints {
            restored.restore_event(event);
        }
        for event in persisted
            .iter()
            .filter(|e| !matches!(e, RelayEvent::Checkpoint(_)))
        {
            restored.restore_event(event.clone());
        }
        assert_eq!(restored.openings, live.openings);
        assert_eq!(restored.latest, live.latest);
        assert_eq!(restored.movements, live.movements);
        assert_eq!(restored.reconciliations, live.reconciliations);
        assert_eq!(restored.openings[&holding()].at.number, 95);
        assert_eq!(restored.latest[&holding()].at.number, 120);
    }

    #[test]
    fn execution_re_observed_in_another_block_moves_its_movements() {
        let mut state = RelayState::default();
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 105, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("100"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        state.apply(RelayAction::BalanceObserved(checkpoint(110, "900")), now());
        assert_eq!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Reconciled
        );
        // Re-included after a reorg in a block outside the reconciled range.
        let events = state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 111, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("100"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        assert_eq!(state.movements.values().next().unwrap().block, 111);
        assert!(events
            .iter()
            .any(|e| matches!(e, RelayEvent::Movement(m) if m.block == 111)));
        let rec = &state.reconciliations[&holding()];
        assert!(matches!(rec.status, ReconciliationStatus::Unverifiable(_)));
        assert!(
            !state.latest.contains_key(&holding()),
            "old-fork checkpoint invalidated"
        );
    }

    #[test]
    fn finality_change_recomputes_reconciliation() {
        let mut state = RelayState::default();
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 105, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("100"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        state.apply(RelayAction::BalanceObserved(checkpoint(110, "900")), now());
        state.apply(
            RelayAction::ReorgDetected {
                chain_id: 1,
                from_block: 105,
            },
            now(),
        );
        // The observation at 110 is in the reorged range: unverifiable.
        assert!(matches!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Unverifiable(_)
        ));
        // Canonical chain re-observed: execution final again, fresh checkpoint.
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 105, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    neg("100"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        state.apply(RelayAction::BalanceObserved(checkpoint(112, "900")), now());
        let rec = &state.reconciliations[&holding()];
        assert_eq!(rec.status, ReconciliationStatus::Reconciled);
        assert_eq!(rec.movements_counted, 1);
        assert_eq!(state.executions[&exec_id(TX_A)].finality, Finality::Final);
    }

    #[test]
    fn reorg_invalidates_observations_in_its_range() {
        let mut state = RelayState::default();
        state.apply(RelayAction::BalanceObserved(checkpoint(105, "1000")), now());
        state.apply(RelayAction::BalanceObserved(checkpoint(110, "1000")), now());
        assert_eq!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Reconciled
        );
        state.apply(
            RelayAction::ReorgDetected {
                chain_id: 1,
                from_block: 104,
            },
            now(),
        );
        assert!(
            state.openings.is_empty(),
            "opening read on an orphaned block"
        );
        assert!(state.latest.is_empty());
        assert!(matches!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Unverifiable(_)
        ));
        // A pinned checkpoint on the canonical chain re-anchors.
        state.apply(RelayAction::BalanceObserved(checkpoint(112, "990")), now());
        assert_eq!(state.openings[&holding()].at.number, 112);
        assert_eq!(state.openings[&holding()].balance, amt("990"));
        assert_eq!(
            state.reconciliations[&holding()].status,
            ReconciliationStatus::Reconciled
        );
        // Observations on another chain are untouched.
        let other = HoldingKey {
            wallet: wallet(),
            asset: AssetId::native(10),
        };
        state.apply(
            RelayAction::BalanceObserved(BalanceCheckpoint {
                key: other.clone(),
                ..checkpoint(105, "5")
            }),
            now(),
        );
        state.apply(
            RelayAction::ReorgDetected {
                chain_id: 1,
                from_block: 100,
            },
            now(),
        );
        assert!(state.openings.contains_key(&other));
    }

    #[test]
    fn claim_seen_before_its_payout_is_linked_when_the_execution_arrives() {
        let mut state = RelayState::default();
        let claim = Claim {
            claim_id: "0xclaim".into(),
            wallet: wallet(),
            recipient: Address::evm(OTHER).unwrap(),
            asset: eth(),
            amount: amt("1000"),
            tx: Some(TxId::evm(TX_B).unwrap()),
            status: ClaimStatus::Confirmed,
            created_at: now(),
            source_updated_at: now(),
            payout_execution: None,
        };
        state.apply(RelayAction::ClaimsUpserted(vec![claim]), now());
        assert!(state.internal.claims["0xclaim"].payout_execution.is_none());
        let events = state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_B, 500, ExecutionStatus::Success, "1"),
                movements: vec![],
            },
            now(),
        );
        assert_eq!(
            state.internal.claims["0xclaim"].payout_execution,
            Some(exec_id(TX_B))
        );
        assert!(state.executions[&exec_id(TX_B)]
            .roles
            .contains(&LegRole::ClaimPayout));
        assert!(!state.executions[&exec_id(TX_B)]
            .roles
            .contains(&LegRole::Unlinked));
        assert!(events.iter().any(|e| matches!(e, RelayEvent::Claim(_))));
    }

    #[test]
    fn reservation_arithmetic_failure_is_a_gap_not_a_stale_total() {
        let mut state = RelayState::default();
        let mut second = internal(
            2,
            "unset-pending-amount",
            Amount::from_raw(&RawUnits::parse("60").unwrap(), 6).unwrap(),
            Some("req-x"),
            LedgerSemantics::Release,
        );
        second.key = holding();
        state.apply(
            RelayAction::InternalEvents(vec![
                internal(
                    1,
                    "set-pending-amount",
                    neg("60"),
                    Some("req-x"),
                    LedgerSemantics::Reservation,
                ),
                internal(
                    3,
                    "unset-pending-amount",
                    amt("10"),
                    Some("req-x"),
                    LedgerSemantics::Release,
                ),
                second,
            ]),
            now(),
        );
        assert_eq!(state.internal.events.len(), 3, "the row itself is kept");
        assert!(state
            .coverage
            .values()
            .any(|g| g.kind == GapKind::AccountingError
                && g.scope == CoverageScope::Order("req-x".into())));
        assert_ne!(
            state.internal.reservations["req-x"].lifecycle,
            ReservationLifecycle::Released
        );
    }

    #[test]
    fn movement_under_another_execution_is_reported_not_silently_dropped() {
        let mut state = RelayState::default();
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution(TX_A, 10, ExecutionStatus::Success, "1"),
                movements: vec![movement(
                    TX_B,
                    MovementSource::EvmCallValue,
                    amt("1"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        assert!(state.movements.is_empty());
        assert!(state.executions[&exec_id(TX_A)]
            .gaps
            .iter()
            .any(|g| matches!(g, EvidenceGap::Other { .. })));
    }

    #[test]
    fn summary_counts() {
        let mut state = RelayState::default();
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        state.apply(RelayAction::BalanceObserved(checkpoint(120, "1250")), now());
        configure_ttl(&mut state);
        let summary = state.summary_at(now());
        assert_eq!(summary.discrepancies, 1);
        assert_eq!(summary.holdings.len(), 1);
        let json = serde_json::to_string(&summary).unwrap();
        // `amt` takes raw units: 250 wei at 18 decimals.
        assert!(
            json.contains("\"difference\":\"0.000000000000000250\""),
            "{json}"
        );
    }

    fn configure_ttl(state: &mut RelayState) {
        state.balance_policies.insert(
            1,
            super::super::ChainBalancePolicy {
                ttl_ms: 3_000,
                holdings: BTreeSet::from([holding()]),
            },
        );
    }

    fn after_ms(ms: i64) -> Timestamp {
        (chrono::DateTime::<Utc>::from(now()) + chrono::TimeDelta::milliseconds(ms)).into()
    }

    fn trade_action(tx: &str, block: u64, delta: Amount) -> RelayAction {
        let mut exec = execution(tx, block, ExecutionStatus::Success, "1");
        exec.roles.insert(LegRole::Fill);
        exec.order_refs.insert("trade".into());
        RelayAction::ExecutionObserved {
            execution: exec,
            movements: vec![
                movement(
                    tx,
                    MovementSource::EvmCallValue,
                    delta,
                    MovementKind::Transfer,
                ),
                movement(tx, MovementSource::EvmGasFee, neg("1"), MovementKind::Fee),
            ],
        }
    }

    #[test]
    fn ttl_expires_at_three_blocks_without_deleting_or_refreshing_old_evidence() {
        let mut state = RelayState::default();
        configure_ttl(&mut state);
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        state.apply(trade_action(TX_A, 99, amt("10")), now());
        assert_eq!(
            state.trade_exposure(now()).unwrap().assets[0].net,
            amt("10"),
            "trade history is independent of opening inventory"
        );
        assert!(state.chain_is_fresh(1, after_ms(2999)));
        let mut repeated = checkpoint(100, "1000");
        repeated.observed_at = after_ms(2900);
        state.apply(RelayAction::BalanceObserved(repeated), after_ms(2900));
        let expired = state.trade_exposure(after_ms(3000)).unwrap();
        assert!(!expired.complete);
        assert_eq!(expired.stale_chains, vec![1]);
        assert!(expired.assets.is_empty());
        assert!(state.summary_at(after_ms(3000)).holdings.is_empty());
        assert_eq!(state.movements.len(), 2);
        assert_eq!(state.latest.len(), 1);
        assert!(state.prepare_exposure_reset(after_ms(3000)).is_err());
        let mut fresh = checkpoint(101, "1000");
        fresh.observed_at = after_ms(4000);
        state.apply(RelayAction::BalanceObserved(fresh), after_ms(4000));
        assert_eq!(
            state.trade_exposure(after_ms(4000)).unwrap().assets[0].net,
            amt("10")
        );
    }

    #[test]
    fn exposure_reset_survives_restore_excludes_late_history_and_counts_new_trades_once() {
        let mut state = RelayState::default();
        configure_ttl(&mut state);
        let mut events = state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        events.extend(state.apply(trade_action(TX_A, 100, amt("10")), now()));
        let cursor = state.prepare_exposure_reset(now()).unwrap();
        events.push(RelayEvent::Cursor(cursor));
        let mut restored = RelayState::default();
        configure_ttl(&mut restored);
        for event in events {
            restored.restore_event(event);
        }
        assert!(restored.trade_exposure(now()).unwrap().assets.is_empty());
        restored.apply(trade_action(TX_B, 99, amt("500")), now());
        assert!(
            restored.trade_exposure(now()).unwrap().assets.is_empty(),
            "late pre-reset trade stays excluded"
        );
        let new = trade_action(
            "0x00000000000000000000000000000000000000000000000000000000000000cc",
            101,
            amt("500"),
        );
        restored.apply(new.clone(), now());
        restored.apply(new, now());
        assert_eq!(
            restored.trade_exposure(now()).unwrap().assets[0].net,
            amt("500")
        );
        restored.apply(
            RelayAction::ReorgDetected {
                chain_id: 1,
                from_block: 101,
            },
            now(),
        );
        assert!(
            restored.trade_exposure(now()).unwrap().assets.is_empty(),
            "orphaned trades no longer count"
        );
    }

    #[test]
    fn exposure_excludes_treasury_transfers_and_failed_trades_and_removes_embedded_gas() {
        let mut state = RelayState::default();
        configure_ttl(&mut state);
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        let mut treasury = execution(TX_A, 99, ExecutionStatus::Success, "1");
        treasury.roles.insert(LegRole::Unlinked);
        state.apply(
            RelayAction::ExecutionObserved {
                execution: treasury,
                movements: vec![movement(
                    TX_A,
                    MovementSource::EvmCallValue,
                    amt("900"),
                    MovementKind::Transfer,
                )],
            },
            now(),
        );
        assert!(state.trade_exposure(now()).unwrap().assets.is_empty());
        let RelayAction::ExecutionObserved {
            mut execution,
            mut movements,
        } = trade_action(TX_B, 100, neg("11"))
        else {
            unreachable!()
        };
        execution.fee_included_in_movements = true;
        movements.retain(|m| m.kind != MovementKind::Fee);
        state.apply(
            RelayAction::ExecutionObserved {
                execution: execution.clone(),
                movements: movements.clone(),
            },
            now(),
        );
        assert_eq!(
            state.trade_exposure(now()).unwrap().assets[0].net,
            neg("10")
        );
        execution.status = ExecutionStatus::Failed;
        // Fresh canonical replacement in a different block.
        execution.block = 101;
        state.apply(
            RelayAction::ExecutionObserved {
                execution,
                movements: vec![],
            },
            now(),
        );
        assert!(state.trade_exposure(now()).unwrap().assets.is_empty());
    }

    #[test]
    fn missing_holding_excludes_entire_chain_and_corrupt_reset_is_an_error() {
        let mut state = RelayState::default();
        configure_ttl(&mut state);
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        state
            .balance_policies
            .get_mut(&1)
            .unwrap()
            .holdings
            .insert(HoldingKey {
                wallet: Address::evm(OTHER).unwrap(),
                asset: eth(),
            });
        assert!(!state.chain_is_fresh(1, now()));
        state.cursors.insert(
            super::super::EXPOSURE_RESET_CURSOR.into(),
            Cursor {
                name: super::super::EXPOSURE_RESET_CURSOR.into(),
                value: "broken".into(),
                updated_at: now(),
            },
        );
        assert!(state.trade_exposure(now()).is_err());
    }
    #[test]
    fn kafka_health_excludes_totals_without_erasing_checkpoints_or_ledger() {
        let mut state = RelayState::default();
        configure_ttl(&mut state);
        state.apply(RelayAction::BalanceObserved(checkpoint(100, "1000")), now());
        let before = state.latest.clone();
        for status in ["starting", "catching_up", "failed"] {
            state.apply(
                RelayAction::SetCursor(Cursor {
                    name: "relay:kafka:health".into(),
                    value: status.into(),
                    updated_at: now(),
                }),
                now(),
            );
            assert!(!state.chain_is_fresh(1, now()));
            assert!(!state.trade_exposure(now()).unwrap().complete);
            assert!(state.summary_at(now()).holdings.is_empty());
            assert_eq!(state.latest, before);
        }
        state.apply(
            RelayAction::SetCursor(Cursor {
                name: "relay:kafka:health".into(),
                value: "healthy".into(),
                updated_at: now(),
            }),
            now(),
        );
        assert!(state.chain_is_fresh(1, now()));
        assert!(!state.source_is_fresh(after_ms(15_000)));
        assert_eq!(state.latest, before);
        // A selected PostgreSQL source overrides legacy Kafka health, and
        // fails closed without discarding observed balances.
        state.apply(
            RelayAction::SetCursor(Cursor {
                name: "relay:source:health".into(),
                value: "failed".into(),
                updated_at: now(),
            }),
            now(),
        );
        assert!(!state.chain_is_fresh(1, now()));
        state.apply(
            RelayAction::SetCursor(Cursor {
                name: "relay:source:health".into(),
                value: "healthy".into(),
                updated_at: now(),
            }),
            now(),
        );
        assert!(state.chain_is_fresh(1, now()));
        assert!(!state.source_is_fresh(after_ms(15_000)));
        assert_eq!(state.latest, before);
    }
}

trait RetainPersistent<K: Ord + Clone, V: Clone> {
    fn retain(&mut self, keep: impl FnMut(&K, &V) -> bool);
}
impl<K: Ord + Clone, V: Clone> RetainPersistent<K, V> for im::OrdMap<K, V> {
    fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        let remove: Vec<_> = self
            .iter()
            .filter(|(k, v)| !keep(k, v))
            .map(|(k, _)| k.clone())
            .collect();
        for key in remove {
            self.remove(&key);
        }
    }
}
