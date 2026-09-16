//! Every SQL statement the Relay Postgres source executes.
//!
//! All statements are fixed, parameterized projections: no string
//! interpolation anywhere in the crate, no `SELECT *`, no whole JSON blobs.
//! `NUMERIC(78,0)` columns are always read as `::text` so the exact digits
//! reach `RawUnits` / `RawDelta`; conversion to token units happens only in
//! the `AssetRegistry`. The column lists in the doc comments are positional:
//! the row mappers in [`crate::sql`] read by index, in this order.
//!
//! Relay stores addresses as raw bytes (`BYTEA`; 20 bytes = EVM, 32 bytes =
//! SVM, all-zero = native sentinel) in `currencies`, `swap_currencies`,
//! `balances`, `balance_events` and `processed_requests.wallet`; as
//! lowercased text in `app_fee_claims`; and as mixed raw text in
//! `processed_request_entries`. Chain ids are `BIGINT` in most tables but
//! still `INT` in `balance_events` and `app_fee_claims` (created after the
//! widening migration); the mappers accept both widths.
//!
//! Parameters carry explicit casts (`$1::bigint[]`, `$2::bytea[]`, ...) so the
//! server never has to infer their types from context.

/// Session setup executed once per connection: the tracker only reads, so
/// refuse writes even if the role would allow them.
pub const SESSION_READ_ONLY: &str = "SET default_transaction_read_only = on";

/// Liveness probe.
pub const PING: &str = "SELECT 1";

/// `currencies` metadata for every chain (filtering to configured chains
/// happens in `metadata::load_registry`, whose input trait carries no chain
/// list).
///
/// Columns:
/// 0. `chain_id BIGINT` — Relay chain id (Solana = `792703809`).
/// 1. `address BYTEA` — raw address bytes; all-zero = native sentinel.
/// 2. `symbol TEXT` — display only, never an identity.
/// 3. `name TEXT`.
/// 4. `decimals SMALLINT` — raw; validated by the registry (`<= 28`).
pub const CURRENCIES: &str = "\
SELECT chain_id, address, symbol, name, decimals
FROM currencies
ORDER BY chain_id, address";

/// Same projection as [`CURRENCIES`] restricted to `$1::bigint[]` chain ids.
pub const CURRENCIES_FOR_CHAINS: &str = "\
SELECT chain_id, address, symbol, name, decimals
FROM currencies
WHERE chain_id = ANY($1::bigint[])
ORDER BY chain_id, address";

/// `swap_currencies` metadata for every chain. Same columns as
/// [`CURRENCIES`].
pub const SWAP_CURRENCIES: &str = "\
SELECT chain_id, address, symbol, name, decimals
FROM swap_currencies
ORDER BY chain_id, address";

/// Same projection as [`SWAP_CURRENCIES`] restricted to `$1::bigint[]`
/// chain ids.
pub const SWAP_CURRENCIES_FOR_CHAINS: &str = "\
SELECT chain_id, address, symbol, name, decimals
FROM swap_currencies
WHERE chain_id = ANY($1::bigint[])
ORDER BY chain_id, address";

/// Keyset page of `processed_requests` touching the tracked chains, ordered
/// by `(updated_at, request_id)`.
///
/// Parameters: `$1::timestamptz` cursor `updated_at`, `$2::text` cursor
/// `request_id`, `$3::bigint[]` tracked chain ids, `$4::bigint` page size.
///
/// Columns:
/// 0. `request_id TEXT` — Relay request id (never a tx locator).
/// 1. `status::text` — `received|pending|success|failure|fallback|depositing`.
/// 2. `origin_chain_id BIGINT NULL`.
/// 3. `destination_chain_id BIGINT NULL`.
/// 4. `request_data->'data'->>'user'` — depositor address text.
/// 5. `request_data->'data'->>'recipient'` — recipient address text.
/// 6. `request_data->>'sponsor'` — sponsor wallet text.
/// 7. `fill_data->>'failReason'`.
/// 8. `COALESCE(fill_data->'inTxs', '[]')` — array of `AnalyticsTx`;
///    projected in Rust to `{chainId, hash, status, fee, metadata.refundLeg}`.
/// 9. `COALESCE(fill_data->'outTxs', '[]')` — same shape (refunds are the
///    `outTxs` of `failure|fallback` rows; there is no refund table).
/// 10. `fill_data->>'failedTxHash'` — deleted by Relay once the request
///     succeeds.
/// 11. `failedTxBlockNumber` as `BIGINT`, only when it is a plain decimal
///     integer (Relay occasionally stores other encodings; those become
///     `NULL` instead of failing the page).
/// 12. `refundChainId` as `BIGINT`, same guard.
/// 13. `fill_data->'manualRefundReview'->>'solverRefundTxHash'`.
/// 14. `created_at TIMESTAMPTZ`.
/// 15. `updated_at TIMESTAMPTZ`.
///
/// Operational note: Relay indexes `processed_requests` on `created_at`
/// and `(origin|destination_chain_id, created_at)` but **not** on
/// `updated_at`, so this keyset scan is a filtered sort on the server.
pub const ORDERS_UPDATED_SINCE: &str = "\
SELECT request_id,
       status::text,
       origin_chain_id,
       destination_chain_id,
       request_data->'data'->>'user',
       request_data->'data'->>'recipient',
       request_data->>'sponsor',
       fill_data->>'failReason',
       COALESCE(fill_data->'inTxs', '[]'::jsonb),
       COALESCE(fill_data->'outTxs', '[]'::jsonb),
       fill_data->>'failedTxHash',
       CASE WHEN fill_data->>'failedTxBlockNumber' ~ '^[0-9]{1,18}$'
            THEN (fill_data->>'failedTxBlockNumber')::bigint END,
       CASE WHEN fill_data->>'refundChainId' ~ '^[0-9]{1,18}$'
            THEN (fill_data->>'refundChainId')::bigint END,
       fill_data->'manualRefundReview'->>'solverRefundTxHash',
       created_at,
       updated_at
FROM processed_requests
WHERE (updated_at, request_id) > ($1::timestamptz, $2::text)
  AND (origin_chain_id = ANY($3::bigint[]) OR destination_chain_id = ANY($3::bigint[]))
ORDER BY updated_at, request_id
LIMIT $4::bigint";

/// Indexed legs for `$1::text[]` request ids.
///
/// Columns:
/// 0. `request_id TEXT`.
/// 1. `kind::text` — `deposit|fill|execute` (no `refund` kind exists).
/// 2. `chain_id BIGINT`.
/// 3. `transaction_id TEXT` — raw hash text, encoding depends on the chain.
/// 4. `block INT`.
/// 5. `wallet TEXT`.
/// 6. `updated_at TIMESTAMPTZ`.
pub const ORDER_ENTRIES: &str = "\
SELECT request_id, kind::text, chain_id, transaction_id, block, wallet, updated_at
FROM processed_request_entries
WHERE request_id = ANY($1::text[])
ORDER BY request_id, updated_at, transaction_id";

/// `balance_events` after `$1::bigint` (exclusive) for `$2::bytea[]` wallets,
/// ascending by id, at most `$3::bigint` rows.
///
/// Columns:
/// 0. `id BIGINT` — `BIGSERIAL`, the fee-poll cursor.
/// 1. `chain_id INT`.
/// 2. `wallet BYTEA`.
/// 3. `currency BYTEA` — all-zero = native.
/// 4. `delta::text` — signed base units, up to 78 digits.
/// 5. `balance_after::text`.
/// 6. `context TEXT` — `set-pending-amount`, `pay-fees`, `claim`, ...;
///    labels alone do not prove semantics.
/// 7. `request_id TEXT NULL` — set for `pay-fees` / `claim` style rows.
/// 8. `context_data->>'requestId'` — where pending-amount and sponsor flows
///    keep the request id instead of the column.
/// 9. `context_data JSONB NULL` — full context (`route`,
///    `originGasFeeInNativeCurrency`, ...); small by construction.
/// 10. `created_at TIMESTAMPTZ`.
pub const BALANCE_EVENTS_AFTER: &str = "\
SELECT id, chain_id, wallet, currency, delta::text, balance_after::text, context,
       request_id, context_data->>'requestId', context_data, created_at
FROM balance_events
WHERE id > $1::bigint AND wallet = ANY($2::bytea[])
ORDER BY id
LIMIT $3::bigint";

/// Current `balances` rows for `$1::bytea[]` wallets.
///
/// Columns:
/// 0. `chain_id BIGINT`.
/// 1. `wallet BYTEA`.
/// 2. `currency BYTEA` — all-zero = native.
/// 3. `amount::text` — base units, up to 78 digits.
/// 4. `updated_at TIMESTAMPTZ`.
pub const BALANCES_FOR: &str = "\
SELECT chain_id, wallet, currency, amount::text, updated_at
FROM balances
WHERE wallet = ANY($1::bytea[])
ORDER BY chain_id, wallet, currency";

/// `app_fee_claims` for `$1::text[]` lowercased wallet texts, optionally only
/// rows with `updated_at > $2::timestamptz` (`NULL` = all), ordered by
/// `(updated_at, claim_id)`.
///
/// Columns:
/// 0. `claim_id TEXT`.
/// 1. `wallet TEXT` — lowercased (Relay's EVM-only assumption).
/// 2. `recipient TEXT` — lowercased.
/// 3. `chain_id INT`.
/// 4. `currency TEXT` — lowercased; zero address = native.
/// 5. `amount::text` — base units.
/// 6. `tx_hash TEXT NULL` — payout tx once `confirmed`.
/// 7. `status TEXT` — `pending|confirmed`.
/// 8. `created_at TIMESTAMPTZ`.
/// 9. `updated_at TIMESTAMPTZ`.
pub const APP_FEE_CLAIMS_FOR: &str = "\
SELECT claim_id, wallet, recipient, chain_id, currency, amount::text, tx_hash, status,
       created_at, updated_at
FROM app_fee_claims
WHERE wallet = ANY($1::text[])
  AND ($2::timestamptz IS NULL OR updated_at > $2::timestamptz)
ORDER BY updated_at, claim_id";

#[cfg(test)]
mod tests {
    use super::*;

    /// Highest `$n` placeholder in a statement.
    fn parameter_count(sql: &str) -> usize {
        sql.split('$')
            .skip(1)
            .filter_map(|rest| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse::<usize>().ok()
            })
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn statements_are_narrow_projections_with_the_documented_parameters() {
        let all = [
            (CURRENCIES, 0),
            (CURRENCIES_FOR_CHAINS, 1),
            (SWAP_CURRENCIES, 0),
            (SWAP_CURRENCIES_FOR_CHAINS, 1),
            (ORDERS_UPDATED_SINCE, 4),
            (ORDER_ENTRIES, 1),
            (BALANCE_EVENTS_AFTER, 3),
            (BALANCES_FOR, 1),
            (APP_FEE_CLAIMS_FOR, 2),
        ];
        for (sql, expected) in all {
            assert_eq!(parameter_count(sql), expected, "{sql}");
            assert!(!sql.contains('*'), "no `SELECT *`: {sql}");
            assert!(sql.starts_with("SELECT "), "{sql}");
        }
    }

    #[test]
    fn numeric_columns_are_always_read_as_text() {
        for (sql, columns) in [
            (
                BALANCE_EVENTS_AFTER,
                &["delta::text", "balance_after::text"][..],
            ),
            (BALANCES_FOR, &["amount::text"]),
            (APP_FEE_CLAIMS_FOR, &["amount::text"]),
        ] {
            for column in columns {
                assert!(sql.contains(column), "{column} missing in {sql}");
            }
        }
    }

    #[test]
    fn order_page_never_fetches_whole_blobs() {
        assert!(!ORDERS_UPDATED_SINCE.contains("request_data,"));
        assert!(!ORDERS_UPDATED_SINCE.contains("fill_data,"));
        assert!(ORDERS_UPDATED_SINCE.contains("COALESCE(fill_data->'inTxs', '[]'::jsonb)"));
        assert!(ORDERS_UPDATED_SINCE.contains("COALESCE(fill_data->'outTxs', '[]'::jsonb)"));
    }
}
