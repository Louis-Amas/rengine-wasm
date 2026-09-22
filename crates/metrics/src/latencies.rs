use chrono::Utc;
use once_cell::sync::Lazy;
use rengine_types::db::{LatencySnapshotDb, LatencySnapshotRow};
use scc::HashMap;
use smol_str::SmolStr;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
use strum::{AsRefStr, EnumIter, EnumString, IntoEnumIterator};

/// Latency metric identifiers
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, EnumIter, EnumString, AsRefStr)]
#[strum(serialize_all = "snake_case")]
pub enum LatencyId {
    TimescaleDbFlush,
    HyperLiquidOrderPlace,
    HyperLiquidOrderCancel,
    HyperLiquidOrderModify,
    HyperliquidMarketUpdateWs,
    HandleChanges,
    HandleRequests,
    OuterCrankLoop,
    CrankLoop,
    StrategiesExecution,
    TransformersExecution,
}

#[derive(Debug)]
pub struct LatencyStat {
    pub min: AtomicU64,
    pub max: AtomicU64,
    pub total: AtomicU64,
    pub count: AtomicU64,
    // Cumulative, disjoint buckets, independent of the interval mean/reset.
    histogram: Mutex<BTreeMap<u64, u64>>,
}

impl Default for LatencyStat {
    fn default() -> Self {
        Self {
            min: AtomicU64::new(u64::MAX),
            max: <_>::default(),
            total: <_>::default(),
            count: <_>::default(),
            histogram: <_>::default(),
        }
    }
}

impl From<&LatencyStat> for LatencySnapshotDb {
    fn from(value: &LatencyStat) -> Self {
        Self {
            min: value.min.load(Ordering::Relaxed),
            max: value.max.load(Ordering::Relaxed),
            total: value.total.load(Ordering::Relaxed),
            count: value.count.load(Ordering::Relaxed),
        }
    }
}

impl From<LatencyId> for SmolStr {
    fn from(id: LatencyId) -> Self {
        Self::from(id.as_ref())
    }
}

impl LatencyStat {
    pub fn record(&self, latency_us: u64) {
        *self
            .histogram
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(bucket_upper_us(latency_us))
            .or_default() += 1;
        self.count.fetch_add(1, Ordering::Relaxed);
        self.total.fetch_add(latency_us, Ordering::Relaxed);

        let mut old_min = self.min.load(Ordering::Relaxed);
        while latency_us < old_min
            && self
                .min
                .compare_exchange(old_min, latency_us, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            old_min = self.min.load(Ordering::Relaxed);
        }

        let mut old_max = self.max.load(Ordering::Relaxed);
        while latency_us > old_max
            && self
                .max
                .compare_exchange(old_max, latency_us, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            old_max = self.max.load(Ordering::Relaxed);
        }
    }

    pub fn reset(&self) {
        self.min.store(u64::MAX, Ordering::Relaxed);
        self.max.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        self.count.store(0, Ordering::Relaxed);
    }
}

/// Round upwards with at most 3.125% bucket error (exact through 64us).
/// u128 arithmetic preserves the bound even for u64::MAX.
fn bucket_upper_us(value: u64) -> u64 {
    if value <= 64 {
        return value;
    }
    let shift = (63 - value.leading_zeros()).saturating_sub(5);
    let width = 1u128 << shift;
    (((value as u128 + width - 1) / width) * width).min(u64::MAX as u128) as u64
}

/// Process identity lets independent collectors discard baselines after restart.
pub fn histogram_generation() -> &'static str {
    static GENERATION: Lazy<String> = Lazy::new(|| {
        format!(
            "{}:{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        )
    });
    &GENERATION
}

/// Non-destructive cumulative histograms. Never reset with mean snapshots.
pub fn cumulative_histograms() -> Vec<(String, Vec<(u64, u64)>)> {
    let mut rows = Vec::new();
    LATENCIES.scan(|key, stat| {
        let buckets = stat.histogram.lock().unwrap_or_else(|e| e.into_inner());
        if !buckets.is_empty() {
            rows.push((
                key.to_string(),
                buckets.iter().map(|(k, v)| (*k, *v)).collect(),
            ));
        }
    });
    rows
}

#[cfg(test)]
mod histogram_tests {
    use super::*;

    #[test]
    fn bucket_bounds_include_zero_and_extremes() {
        for value in (0..100_000).chain([u64::MAX, u64::MAX - 1, 1 << 63]) {
            let upper = bucket_upper_us(value);
            assert!(upper >= value);
            assert!((upper as u128) * 32 <= (value as u128) * 33);
            if value <= 64 {
                assert_eq!(upper, value);
            }
        }
    }

    #[test]
    fn concurrent_recording_and_mean_reset_preserve_all_samples() {
        let stat = Arc::new(LatencyStat::default());
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let stat = stat.clone();
                scope.spawn(move || {
                    for i in 0..1000 {
                        stat.record(i);
                    }
                });
            }
        });
        stat.reset();
        let buckets = stat.histogram.lock().unwrap();
        assert_eq!(buckets.values().sum::<u64>(), 8000);
        assert_eq!(buckets[&0], 8);
    }
}

/// Static registry of all latency metrics.
pub static LATENCIES: Lazy<HashMap<SmolStr, Arc<LatencyStat>>> = Lazy::new(|| {
    let map = HashMap::new();
    for id in LatencyId::iter() {
        map.insert(SmolStr::from(id.as_ref()), Arc::new(LatencyStat::default()))
            .expect("Failed to insert initial latencies");
    }
    map
});

/// Record a latency duration since `start`.
#[inline(always)]
pub fn record_latency(id: impl Into<SmolStr>, start: Instant) {
    let latency_us = start.elapsed().as_micros() as u64;
    let key = id.into();

    // Fast path: try to get existing
    if let Some(stat) = LATENCIES.get(&key) {
        stat.record(latency_us);
    } else {
        // Slow path: insert if missing
        LATENCIES
            .entry(key)
            .or_insert_with(|| Arc::new(LatencyStat::default()))
            .get()
            .record(latency_us);
    }
}

/// Record a latency given a raw nanosecond value (converts to microseconds internally).
#[inline(always)]
pub fn record_latency_nanos(id: impl Into<SmolStr>, latency_ns: u64) {
    let latency_us = latency_ns / 1000;
    let key = id.into();

    // Fast path: try to get existing
    if let Some(stat) = LATENCIES.get(&key) {
        stat.record(latency_us);
    } else {
        // Slow path: insert if missing
        LATENCIES
            .entry(key)
            .or_insert_with(|| Arc::new(LatencyStat::default()))
            .get()
            .record(latency_us);
    }
}

/// Reset all latencies to default.
pub fn reset_all_latencies() {
    LATENCIES.scan(|_k, v| {
        v.reset();
    });
}

pub fn get_all_nonempty_stats() -> Vec<LatencySnapshotRow> {
    let now = Utc::now();
    let mut stats = Vec::new();

    LATENCIES.scan(|k, stat| {
        if stat.count.load(Ordering::Relaxed) > 0 {
            stats.push(LatencySnapshotRow {
                recorded_at: now,
                latency_id: k.to_string(),
                min_us: stat.min.load(Ordering::Relaxed),
                max_us: stat.max.load(Ordering::Relaxed),
                total_us: stat.total.load(Ordering::Relaxed),
                count: stat.count.load(Ordering::Relaxed),
            });
        }
    });

    stats
}
