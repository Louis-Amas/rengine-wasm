-- Standardize retention: keep 2 weeks of l2_book snapshots (was 7 days).
ALTER TABLE l2_book MODIFY TTL received_at + INTERVAL 14 DAY;
