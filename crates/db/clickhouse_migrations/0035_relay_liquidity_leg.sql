-- =======================
-- Table: relay_liquidity_leg
-- =======================
-- One row per leg of a recorded liquidity operation. `amount` is the raw
-- integer ledger amount (Relay currency units).
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_liquidity_leg (
    recorded_at    DateTime64(9, 'UTC') NOT NULL,
    sequence       UInt64 NOT NULL,
    operation_id   String NOT NULL,
    source_id      String NOT NULL,
    operation_kind LowCardinality(String) NOT NULL,
    leg_index      UInt32 NOT NULL,
    role           LowCardinality(String) NOT NULL,
    asset          String NOT NULL,
    chain_id       UInt64 NOT NULL,
    amount         String NOT NULL COMMENT 'Raw integer text',
    correction_of  Nullable(UInt64),
    asset_decimals Nullable(UInt8),
    payload_json   String NOT NULL COMMENT 'Leg JSON'
)
ENGINE = MergeTree()
ORDER BY (asset, chain_id, sequence, leg_index)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
