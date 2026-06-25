-- Hard backstop against the inode-exhaustion incident (a single top_book
-- partition reached ~2M parts and exhausted the filesystem's inodes,
-- crash-looping ClickHouse). Bounds how many parts this high-frequency table
-- can accumulate so a merge backlog can never again fill the disk:
--   parts_to_delay_insert  — start throttling inserts (backpressure) once a
--                            partition has this many active parts.
--   parts_to_throw_insert  — reject inserts entirely beyond this; the trader
--                            logs the error and drops, but the box survives.
--   max_parts_in_total     — same ceiling across every partition of the table.
--   old_parts_lifetime     — reclaim merged-away inactive parts' inodes after
--                            2min instead of the 8min default.
-- Healthy operation sits at <10 active parts/partition, so these never fire
-- normally — they only catch a runaway. Complements the app-side offload
-- batching (offload_interval) that cut part creation ~180x.
ALTER TABLE public_trade MODIFY SETTING
    parts_to_delay_insert = 600,
    parts_to_throw_insert = 1500,
    max_parts_in_total = 30000,
    old_parts_lifetime = 120;
