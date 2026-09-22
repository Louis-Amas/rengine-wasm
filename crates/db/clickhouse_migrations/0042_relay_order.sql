-- =======================
-- Table: relay_order
-- =======================
-- Relay orders (processed_requests rows, RelayEvent::Order).
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_order (
    recorded_at          DateTime64(9, 'UTC') NOT NULL,
    request_id           String NOT NULL,
    status               LowCardinality(String) NOT NULL,
    origin_chain_id      Nullable(UInt64),
    destination_chain_id Nullable(UInt64),
    user                 String NOT NULL,
    recipient            String NOT NULL,
    sponsor              String NOT NULL,
    legs                 UInt32 NOT NULL,
    fail_reason          String NOT NULL,
    source_updated_at    DateTime64(9, 'UTC') NOT NULL,
    payload_json         String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (request_id, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
