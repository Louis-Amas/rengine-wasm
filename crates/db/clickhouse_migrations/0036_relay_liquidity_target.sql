-- =======================
-- Table: relay_liquidity_target
-- =======================
-- One row per target of a production inventory target snapshot
-- (RelayEvent::LiquidityTargets). NULL chain_id = global target.
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_liquidity_target (
    recorded_at      DateTime64(9, 'UTC') NOT NULL,
    observed_at      DateTime64(9, 'UTC') NOT NULL,
    expires_at       DateTime64(9, 'UTC') NOT NULL,
    asset            String NOT NULL,
    chain_id         Nullable(UInt64),
    amount           String NOT NULL COMMENT 'Raw integer text',
    source           LowCardinality(String) NOT NULL,
    snapshot_targets UInt32 NOT NULL,
    payload_json     String NOT NULL COMMENT 'Target JSON'
)
ENGINE = MergeTree()
ORDER BY (asset, observed_at, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
