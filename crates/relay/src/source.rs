//! Relay `PostgreSQL` source contract.
//!
//! Rows are *decoded* (bytes, text, JSON) but **not** converted: `NUMERIC`
//! columns arrive as text and become `Amount`s only through the
//! `AssetRegistry`. Address bytes are decoded per VM by the tracker, which
//! knows the chain → VM mapping. The concrete implementation lives in
//! [`crate::sql`].

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rengine_types::relay::MetadataSource;

/// `currencies` / `swap_currencies` projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrencyRow {
    pub chain_id: i64,
    /// Raw `address BYTEA` (20 bytes EVM, 32 bytes SVM; all-zero = native).
    pub address: Vec<u8>,
    pub symbol: String,
    pub name: String,
    /// Raw `decimals SMALLINT`.
    pub decimals: i16,
    pub source: MetadataSource,
}

/// One native transaction reference projected out of
/// `processed_requests.fill_data->'inTxs' / 'outTxs'`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxRefRow {
    pub chain_id: i64,
    /// Raw hash text: `0x…` (EVM) or base58 (SVM). Never normalized here.
    pub hash: String,
    /// `AnalyticsTx.status`: `success` | `failure`.
    pub status: Option<String>,
    /// `AnalyticsTx.fee` as reported by Relay (informational; the tracker
    /// reads actual fees from the chain).
    pub fee: Option<String>,
    /// `metadata.refundLeg == "solver-to-depositor"`.
    pub refund_leg: bool,
}

/// `processed_requests` projection (no full blobs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderRow {
    pub request_id: String,
    pub status: String,
    pub origin_chain_id: Option<i64>,
    pub destination_chain_id: Option<i64>,
    /// `request_data->'data'->>'user'`.
    pub user: Option<String>,
    /// `request_data->'data'->>'recipient'`.
    pub recipient: Option<String>,
    /// `request_data->>'sponsor'`.
    pub sponsor: Option<String>,
    /// `fill_data->>'failReason'`.
    pub fail_reason: Option<String>,
    pub in_txs: Vec<TxRefRow>,
    pub out_txs: Vec<TxRefRow>,
    /// `fill_data->>'failedTxHash'` (deleted by Relay once the request
    /// succeeds; failed attempts then survive only as `out_txs` with status
    /// `failure`).
    pub failed_tx_hash: Option<String>,
    pub failed_tx_block: Option<i64>,
    /// `fill_data->>'refundChainId'`.
    pub refund_chain_id: Option<i64>,
    /// `fill_data->'manualRefundReview'->>'solverRefundTxHash'`.
    pub manual_refund_tx_hash: Option<String>,
    /// `inTxs` / `outTxs` elements that could not be decoded (missing or
    /// non-integer `chainId`, blank hash, non-object), one short description
    /// each. The tracker reports them as order-scoped coverage gaps so an
    /// order with an undecodable leg is visibly incomplete.
    pub malformed_tx_refs: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// `processed_request_entries` projection (indexed legs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderEntryRow {
    pub request_id: String,
    /// `deposit` | `fill` | `execute` (there is no `refund` kind).
    pub kind: String,
    pub chain_id: i64,
    /// Raw tx text, same encoding caveats as [`TxRefRow::hash`].
    pub transaction_id: String,
    pub block: i64,
    pub wallet: String,
    pub updated_at: DateTime<Utc>,
}

/// `balance_events` projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BalanceEventRow {
    pub id: i64,
    pub chain_id: i64,
    pub wallet: Vec<u8>,
    pub currency: Vec<u8>,
    /// `delta::text` (signed, up to 78 digits).
    pub delta: String,
    /// `balance_after::text`.
    pub balance_after: String,
    pub context: String,
    /// `request_id` column.
    pub request_id: Option<String>,
    /// `context_data->>'requestId'` (sponsor / pending-amount flows store
    /// the request id here instead of the column).
    pub context_request_id: Option<String>,
    pub context_data: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}

/// `balances` projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BalanceRow {
    pub chain_id: i64,
    pub wallet: Vec<u8>,
    pub currency: Vec<u8>,
    /// `amount::text`.
    pub amount: String,
    pub updated_at: DateTime<Utc>,
}

/// `app_fee_claims` projection. All addresses are lowercased **text** at
/// the source (EVM-only assumption in Relay).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimRow {
    pub claim_id: String,
    pub wallet: String,
    pub recipient: String,
    pub chain_id: i64,
    pub currency: String,
    /// `amount::text`.
    pub amount: String,
    pub tx_hash: Option<String>,
    /// `pending` | `confirmed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Keyset cursor over `(updated_at, request_id)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrderCursor {
    pub updated_at: DateTime<Utc>,
    pub request_id: String,
}

#[async_trait]
pub trait RelaySource: Send + Sync {
    /// `currencies` rows, plus `swap_currencies` when `include_swap`.
    async fn load_currencies(&self, include_swap: bool) -> Result<Vec<CurrencyRow>>;

    /// Orders whose `updated_at` moved past `cursor` and whose origin or
    /// destination chain is in `chain_ids`, oldest first, `limit` rows.
    async fn orders_updated_since(
        &self,
        cursor: &OrderCursor,
        chain_ids: &[i64],
        limit: i64,
    ) -> Result<Vec<OrderRow>>;

    /// Indexed legs for the given request ids.
    async fn order_entries(&self, request_ids: &[String]) -> Result<Vec<OrderEntryRow>>;

    /// `balance_events` with `id > after_id` for the given wallets (raw
    /// bytes), ascending by id, `limit` rows.
    async fn balance_events_after(
        &self,
        after_id: i64,
        wallets: &[Vec<u8>],
        limit: i64,
    ) -> Result<Vec<BalanceEventRow>>;

    /// Current `balances` rows for the given wallets.
    async fn balances_for(&self, wallets: &[Vec<u8>]) -> Result<Vec<BalanceRow>>;

    /// `app_fee_claims` for the given lowercased wallet texts, optionally
    /// only those updated after `updated_after`.
    async fn app_fee_claims_for(
        &self,
        wallets_lowercase: &[String],
        updated_after: Option<DateTime<Utc>>,
    ) -> Result<Vec<ClaimRow>>;
}
