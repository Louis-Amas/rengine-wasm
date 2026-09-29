-- =======================
-- Table: relay_invalidation
-- =======================
-- Evidence removals: movements_invalidated / checkpoints_invalidated /
-- coverage_resolved. Earlier movement / checkpoint / coverage rows stay as
-- history; join on these to know what the tracker no longer counts.
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_invalidation (
    recorded_at  DateTime64(9, 'UTC') NOT NULL,
    kind         LowCardinality(String) NOT NULL,
    chain_id     UInt64 NOT NULL,
    tx_id        String NOT NULL,
    from_block   UInt64 NOT NULL,
    gap_key      String NOT NULL,
    payload_json String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (kind, chain_id, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
