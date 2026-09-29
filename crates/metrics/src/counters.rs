use once_cell::sync::Lazy;
use scc::HashMap;
use smol_str::SmolStr;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct CounterKey {
    pub name: SmolStr,
}

pub static COUNTERS: Lazy<HashMap<CounterKey, AtomicU64>> = Lazy::new(HashMap::new);

pub fn increment_counter(name: impl Into<SmolStr>) {
    add_counter(name, 1);
}

pub fn add_counter(name: impl Into<SmolStr>, count: u64) {
    let key = CounterKey { name: name.into() };
    // Entry API also preserves concurrent first increments.
    COUNTERS
        .entry(key)
        .or_insert_with(|| AtomicU64::new(0))
        .get()
        .fetch_add(count, Ordering::Relaxed);
}

/// Last-value samples share the metric table under the explicit `gauge|`
/// prefix. Query these with argMax(count, recorded_at), never sum/delta.
pub fn set_gauge(name: impl AsRef<str>, value: u64) {
    let key = CounterKey {
        name: format!("gauge|{}", name.as_ref()).into(),
    };
    if let Some(val) = COUNTERS.get(&key) {
        val.store(value, Ordering::Relaxed);
    } else {
        let _ = COUNTERS.insert(key, AtomicU64::new(value));
    }
}

#[derive(Debug)]
pub struct CounterSnapshot {
    pub name: SmolStr,
    pub count: u64,
}

pub fn get_all_counters() -> Vec<CounterSnapshot> {
    let mut snapshots = Vec::new();
    COUNTERS.scan(|k, v| {
        let count = v.load(Ordering::Relaxed);
        if count > 0 || k.name.starts_with("gauge|") {
            snapshots.push(CounterSnapshot {
                name: k.name.clone(),
                count,
            });
        }
    });
    snapshots
}
