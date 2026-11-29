use scc::HashMap;
use smol_str::SmolStr;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    LazyLock,
};

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct CounterKey {
    pub name: SmolStr,
}

pub static COUNTERS: LazyLock<HashMap<CounterKey, AtomicU64>> = LazyLock::new(HashMap::new);

pub fn increment_counter(name: impl Into<SmolStr>) {
    let key = CounterKey { name: name.into() };

    if COUNTERS
        .read(&key, |_, val| {
            val.fetch_add(1, Ordering::Relaxed);
        })
        .is_none()
        && COUNTERS.insert(key.clone(), AtomicU64::new(1)).is_err()
    {
        let _ = COUNTERS.read(&key, |_, val| {
            val.fetch_add(1, Ordering::Relaxed);
        });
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
        if count > 0 {
            snapshots.push(CounterSnapshot {
                name: k.name.clone(),
                count,
            });
        }
    });
    snapshots
}
