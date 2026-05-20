-- =======================
-- Table: l2_book
-- Full L2 orderbook snapshots. `book_json` is a JSON-serialized OrderBook
-- ({bids, asks, sequence, received_at_ms}). ZSTD compression keeps the
-- on-disk footprint reasonable; querying individual levels requires a
-- consumer-side parse (this table is for replay, not live aggregation).
-- =======================
CREATE TABLE IF NOT EXISTS l2_book (
    received_at   DateTime64(9, 'UTC') NOT NULL,
    venue         LowCardinality(String) NOT NULL,
    base          LowCardinality(String) NOT NULL,
    quote         LowCardinality(String) NOT NULL,
    market_type   LowCardinality(String) NOT NULL,
    sequence      UInt64 NOT NULL,
    book_json     String NOT NULL CODEC(ZSTD(3))
)
ENGINE = MergeTree()
ORDER BY (venue, base, quote, market_type, received_at)
PARTITION BY toYYYYMMDD(received_at)
TTL received_at + INTERVAL 7 DAY
SETTINGS index_granularity = 8192;
