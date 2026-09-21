-- =======================
-- Table: relay_cursor
-- =======================
-- Source positions and health markers (RelayEvent::Cursor).
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_cursor (
    recorded_at  DateTime64(9, 'UTC') NOT NULL,
    name         String NOT NULL,
    value        String NOT NULL,
    updated_at   DateTime64(9, 'UTC') NOT NULL,
    payload_json String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (name, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
