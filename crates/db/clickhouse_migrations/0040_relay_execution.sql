-- =======================
-- Table: relay_execution
-- =======================
-- Chain executions with fee and order links (RelayEvent::Execution).
-- Re-emitted on every change (provisional, final, order linked): count
-- distinct tx_id for transactions.
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_execution (
    recorded_at              DateTime64(9, 'UTC') NOT NULL,
    chain_id                 UInt64 NOT NULL,
    tx_id                    String NOT NULL,
    block                    UInt64 NOT NULL,
    block_hash               String NOT NULL,
    timestamp                Nullable(DateTime64(9, 'UTC')),
    status                   LowCardinality(String) NOT NULL,
    finality                 LowCardinality(String) NOT NULL,
    confirmations            UInt64 NOT NULL,
    fee_payer                String NOT NULL,
    fee_asset                String NOT NULL,
    fee_amount               String NOT NULL COMMENT 'Exact fixed-scale decimal text; empty when unknown',
    fee_included_in_movements Bool NOT NULL,
    order_refs               Array(String) NOT NULL,
    roles                    Array(LowCardinality(String)) NOT NULL,
    discovered_via           Array(LowCardinality(String)) NOT NULL,
    gaps                     Array(LowCardinality(String)) NOT NULL,
    payload_json             String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (chain_id, tx_id, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
