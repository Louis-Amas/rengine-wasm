-- =======================
-- Table: relay_movement
-- =======================
-- Per-wallet, per-asset balance changes inside an execution
-- (RelayEvent::Movement).
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_movement (
    recorded_at  DateTime64(9, 'UTC') NOT NULL,
    chain_id     UInt64 NOT NULL,
    tx_id        String NOT NULL,
    position     String NOT NULL,
    wallet       String NOT NULL,
    asset        String NOT NULL,
    delta        String NOT NULL COMMENT 'Signed exact fixed-scale decimal text',
    kind         LowCardinality(String) NOT NULL,
    counterparty String NOT NULL,
    block        UInt64 NOT NULL,
    pre_baseline Bool NOT NULL,
    payload_json String NOT NULL
)
ENGINE = MergeTree()
ORDER BY (chain_id, wallet, asset, block, tx_id, position, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
