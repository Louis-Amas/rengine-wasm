-- =======================
-- Table: relay_liquidity
-- =======================
-- Liquidity journal commands (RelayEvent::Liquidity): record / settle /
-- release / void / rollback-request / request-status, by journal sequence.
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_liquidity (
    recorded_at    DateTime64(9, 'UTC') NOT NULL,
    sequence       UInt64 NOT NULL,
    action         LowCardinality(String) NOT NULL,
    operation_id   String NOT NULL,
    request_id     String NOT NULL,
    source_id      String NOT NULL,
    operation_kind LowCardinality(String) NOT NULL,
    status         LowCardinality(String) NOT NULL,
    legs           UInt32 NOT NULL,
    payload_json   String NOT NULL COMMENT 'Full JournalRecord JSON'
)
ENGINE = MergeTree()
ORDER BY (sequence, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
