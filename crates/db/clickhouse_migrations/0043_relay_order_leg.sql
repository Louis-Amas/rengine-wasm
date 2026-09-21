-- =======================
-- Table: relay_order_leg
-- =======================
-- One row per leg (deposit / fill / refund / ...) of an emitted order.
-- Append-only history: one row per emission (`recorded_at`); the latest
-- row per key is the live state (`argMax(..., recorded_at)`). Money columns
-- are exact fixed-scale decimal TEXT (Relay assets span 0-28 decimals), so
-- cast at query time. `payload_json` is the exact serde encoding.
CREATE TABLE IF NOT EXISTS relay_order_leg (
    recorded_at  DateTime64(9, 'UTC') NOT NULL,
    request_id   String NOT NULL,
    order_status LowCardinality(String) NOT NULL,
    leg_index    UInt32 NOT NULL,
    role         LowCardinality(String) NOT NULL,
    chain_id     UInt64 NOT NULL,
    tx_id        String NOT NULL,
    block        Nullable(UInt64),
    status       LowCardinality(String) NOT NULL,
    payload_json String NOT NULL COMMENT 'OrderLeg JSON'
)
ENGINE = MergeTree()
ORDER BY (request_id, recorded_at, leg_index)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
