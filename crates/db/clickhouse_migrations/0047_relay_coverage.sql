-- =======================
-- Table: relay_coverage
-- =======================
-- Coverage gaps (RelayEvent::Coverage); gap_key is the dedup key.
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_coverage (
    recorded_at  DateTime64(9, 'UTC') NOT NULL,
    gap_key      String NOT NULL,
    scope_kind   LowCardinality(String) NOT NULL,
    scope        String NOT NULL,
    kind         LowCardinality(String) NOT NULL,
    detail       String NOT NULL,
    first_seen   DateTime64(9, 'UTC') NOT NULL,
    last_seen    DateTime64(9, 'UTC') NOT NULL,
    occurrences  UInt32 NOT NULL,
    payload_json String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (scope_kind, scope, kind, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
