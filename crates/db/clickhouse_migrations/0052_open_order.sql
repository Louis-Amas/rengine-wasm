-- OpenOrder was already an analytic Record variant but had no table migration.
CREATE TABLE IF NOT EXISTS open_order (
    received_at DateTime64(9, 'UTC'),
    order_id String,
    venue String,
    base String,
    quote String,
    market_type String,
    side String,
    account_id String,
    time_in_force String,
    sent_at DateTime64(9, 'UTC')
)
ENGINE = MergeTree()
ORDER BY (venue, account_id, order_id, received_at)
PARTITION BY toYYYYMM(received_at);
