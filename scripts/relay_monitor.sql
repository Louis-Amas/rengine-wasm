-- Run against the observer's local ClickHouse database after engine startup.
CREATE OR REPLACE VIEW observer_latency_5m AS
SELECT latency_id, sum(count) AS samples,
       round(sum(total_us) / greatest(sum(count), 1) / 1000, 3) AS mean_ms,
       round(max(max_us) / 1000, 3) AS worst_ms,
       dateDiff('second', max(recorded_at), now()) AS sample_age_seconds
FROM latency WHERE recorded_at > now() - INTERVAL 5 MINUTE
GROUP BY latency_id;

CREATE OR REPLACE VIEW observer_current AS
SELECT metric, chain_id, label, argMax(value, sampled_at) AS value,
       max(sampled_at) AS last_sample_at,
       dateDiff('second', max(sampled_at), now()) AS sample_age_seconds
FROM observer_monitor WHERE sampled_at > now() - INTERVAL 1 DAY
GROUP BY metric, chain_id, label;

CREATE OR REPLACE VIEW observer_checkpoint_freshness AS
SELECT chain_id, count() AS holdings,
       min(observed_at) AS oldest_holding_at, max(observed_at) AS newest_holding_at,
       dateDiff('millisecond', min(observed_at), now64(3)) AS worst_age_ms,
       countIf(NOT pinned) AS unpinned_holdings
FROM (
 SELECT chain_id, wallet, asset, argMax(observed_at, recorded_at) AS observed_at,
        argMax(pinned, recorded_at) AS pinned
 FROM relay_checkpoint GROUP BY chain_id, wallet, asset
) GROUP BY chain_id;

CREATE OR REPLACE VIEW observer_export_freshness AS
SELECT 'checkpoint' AS stream, maxOrNull(recorded_at) AS latest_recorded_at,
       dateDiff('second', maxOrNull(recorded_at), now()) AS age_seconds FROM relay_checkpoint
UNION ALL
SELECT 'order', maxOrNull(recorded_at), dateDiff('second', maxOrNull(recorded_at), now()) FROM relay_order
UNION ALL
SELECT 'exposure', maxOrNull(recorded_at), dateDiff('second', maxOrNull(recorded_at), now()) FROM relay_exposure
UNION ALL
SELECT 'latency', maxOrNull(recorded_at), dateDiff('second', maxOrNull(recorded_at), now()) FROM latency;
