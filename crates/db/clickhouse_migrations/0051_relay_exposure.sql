-- Calculated observed trade flow, using the same Rust view as GET /relay/exposure.
-- Each row replaces the whole view, including empty and partial snapshots.
-- Target configuration is deliberately absent. Amounts are token-unit decimal text.
CREATE TABLE IF NOT EXISTS relay_exposure (
    recorded_at DateTime64(9, 'UTC') NOT NULL,
    complete Bool NOT NULL,
    expires_at Nullable(DateTime64(9, 'UTC')),
    stale_chains Array(UInt64),
    assets Array(Tuple(UInt64, String, String)),
    holdings Array(Tuple(UInt64, String, String, String)),
    reset_json String,
    error String
)
ENGINE = MergeTree()
ORDER BY recorded_at
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
