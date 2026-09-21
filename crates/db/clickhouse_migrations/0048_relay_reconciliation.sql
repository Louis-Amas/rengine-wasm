-- =======================
-- Table: relay_reconciliation
-- =======================
-- Observed vs expected per holding (RelayEvent::Reconciliation).
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_reconciliation (
    recorded_at       DateTime64(9, 'UTC') NOT NULL,
    chain_id          UInt64 NOT NULL,
    wallet            String NOT NULL,
    asset             String NOT NULL,
    status            LowCardinality(String) NOT NULL,
    status_reason     String NOT NULL,
    opening_block     UInt64 NOT NULL,
    opening_balance   String NOT NULL COMMENT 'Exact fixed-scale decimal text',
    observed_block    UInt64 NOT NULL,
    observed_balance  String NOT NULL COMMENT 'Exact fixed-scale decimal text',
    covered_movements String NOT NULL COMMENT 'Exact fixed-scale decimal text',
    movements_counted UInt32 NOT NULL,
    expected          String NOT NULL COMMENT 'Exact fixed-scale decimal text',
    difference        String NOT NULL COMMENT 'observed - expected, exact text',
    caveats           Array(String) NOT NULL,
    computed_at       DateTime64(9, 'UTC') NOT NULL,
    payload_json      String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (chain_id, wallet, asset, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
