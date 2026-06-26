-- Standardize retention: keep 2 weeks of top_book history (was 30 days).
ALTER TABLE top_book MODIFY TTL received_at + INTERVAL 14 DAY;
