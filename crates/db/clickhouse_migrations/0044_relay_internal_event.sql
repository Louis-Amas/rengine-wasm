-- =======================
-- Table: relay_internal_event
-- =======================
-- Relay internal ledger events (balance_events rows,
-- RelayEvent::InternalEvent).
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_internal_event (
    recorded_at       DateTime64(9, 'UTC') NOT NULL,
    event_id          Int64 NOT NULL,
    chain_id          UInt64 NOT NULL,
    wallet            String NOT NULL,
    asset             String NOT NULL,
    delta             String NOT NULL COMMENT 'Exact fixed-scale decimal text',
    balance_after     String NOT NULL COMMENT 'Exact fixed-scale decimal text',
    context           LowCardinality(String) NOT NULL,
    request_id        String NOT NULL,
    request_id_source LowCardinality(String) NOT NULL,
    created_at        DateTime64(9, 'UTC') NOT NULL,
    semantics         LowCardinality(String) NOT NULL,
    certainty         LowCardinality(String) NOT NULL,
    payload_json      String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (chain_id, wallet, asset, event_id, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
