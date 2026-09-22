-- =======================
-- Table: relay_checkpoint
-- =======================
-- Balance observations at an explicit chain point (RelayEvent::Checkpoint).
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_checkpoint (
    recorded_at  DateTime64(9, 'UTC') NOT NULL,
    chain_id     UInt64 NOT NULL,
    wallet       String NOT NULL,
    asset        String NOT NULL,
    block        UInt64 NOT NULL,
    balance      String NOT NULL COMMENT 'Exact fixed-scale decimal text',
    pinned       Bool NOT NULL,
    block_hash   String NOT NULL,
    observed_at  DateTime64(9, 'UTC') NOT NULL,
    source       LowCardinality(String) NOT NULL,
    payload_json String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (chain_id, wallet, asset, block, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
