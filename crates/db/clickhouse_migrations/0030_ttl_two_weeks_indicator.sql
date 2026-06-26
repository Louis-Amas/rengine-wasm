-- Standardize retention: keep 2 weeks of indicator history.
-- The table previously had no TTL and accumulated indefinitely; cap it at
-- 14 days to match l2_book and top_book. ClickHouse drops whole parts once
-- every row in them is past the TTL, so old partitions are reclaimed lazily.
ALTER TABLE indicator MODIFY TTL set_at + INTERVAL 14 DAY;
