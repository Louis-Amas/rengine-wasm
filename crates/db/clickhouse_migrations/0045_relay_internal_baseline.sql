-- =======================
-- Table: relay_internal_baseline
-- =======================
-- Relay internal balance snapshots (balances rows,
-- RelayEvent::InternalBaseline).
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_internal_baseline (
    recorded_at  DateTime64(9, 'UTC') NOT NULL,
    chain_id     UInt64 NOT NULL,
    wallet       String NOT NULL,
    asset        String NOT NULL,
    amount       String NOT NULL COMMENT 'Exact fixed-scale decimal text',
    read_at      DateTime64(9, 'UTC') NOT NULL,
    payload_json String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (chain_id, wallet, asset, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
