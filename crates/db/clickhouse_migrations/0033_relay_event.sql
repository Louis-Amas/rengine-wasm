-- =======================
-- Table: relay_event
-- =======================
-- Append-only analytic copy of Relay tracking events (checkpoints,
-- executions, movements, order links, internal fee ledger, coverage gaps,
-- reconciliations, cursors). DuckDB stays the recovery store; this table is
-- for querying history.
--
-- `amount` is exact fixed-scale decimal TEXT: Relay assets range from 0 to
-- 28 decimals and raw values can exceed what Decimal(38,18) holds, so no
-- numeric column type is used for money here. Cast at query time.
CREATE TABLE IF NOT EXISTS relay_event (
    recorded_at  DateTime64(9, 'UTC') NOT NULL,
    kind         LowCardinality(String) NOT NULL,
    chain_id     UInt64 NOT NULL,
    wallet       String NOT NULL,
    asset        String NOT NULL,
    tx_id        String NOT NULL,
    position     String NOT NULL,
    request_id   String NOT NULL,
    block        UInt64 NOT NULL,
    amount       String NOT NULL COMMENT 'Exact fixed-scale decimal text; empty when not applicable',
    payload_json String NOT NULL COMMENT 'Full RelayEvent JSON'
)
ENGINE = MergeTree()
ORDER BY (kind, chain_id, wallet, asset, recorded_at)
PARTITION BY toYYYYMM(recorded_at)
SETTINGS parts_to_delay_insert = 600,
         parts_to_throw_insert = 1500,
         max_parts_in_total = 30000,
         old_parts_lifetime = 120;
