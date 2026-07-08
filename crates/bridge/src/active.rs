//! Registry of deposit tx hashes whose destination leg is currently being
//! driven by a live monitor task.
//!
//! Both the fresh-dispatch path ([`crate::run_bridge`]) and the periodic
//! restore pass ([`crate::restore_bridge`]) converge on the same destination
//! leg; this set is what keeps them from racing each other: whoever registers
//! the deposit hash first owns the leg, and the RAII [`ActiveGuard`]
//! deregisters it when the monitor finishes or dies, so the next restore pass
//! can pick the bridge back up.

use parking_lot::Mutex;
use std::{collections::HashSet, sync::Arc};

/// Cheap-to-clone set of deposit tx hashes with an in-flight monitor.
#[derive(Clone, Debug, Default)]
pub struct ActiveBridges {
    inner: Arc<Mutex<HashSet<String>>>,
}

impl ActiveBridges {
    pub fn new() -> Self {
        Self::default()
    }

    /// Claim `tx_hash` for this monitor. Returns `None` when another monitor
    /// already owns it (the caller must then skip the destination leg). The
    /// returned guard releases the claim on drop.
    #[must_use]
    pub fn try_register(&self, tx_hash: &str) -> Option<ActiveGuard> {
        let mut set = self.inner.lock();
        set.insert(tx_hash.to_string()).then(|| ActiveGuard {
            inner: Arc::clone(&self.inner),
            tx_hash: tx_hash.to_string(),
        })
    }

    /// Whether a live monitor currently owns `tx_hash`.
    pub fn contains(&self, tx_hash: &str) -> bool {
        self.inner.lock().contains(tx_hash)
    }
}

/// RAII claim on one deposit tx hash; deregisters on drop.
#[derive(Debug)]
pub struct ActiveGuard {
    inner: Arc<Mutex<HashSet<String>>>,
    tx_hash: String,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.inner.lock().remove(&self.tx_hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_is_exclusive_and_guard_releases() {
        let active = ActiveBridges::new();
        let guard = active.try_register("0xabc").expect("first claim");
        assert!(active.contains("0xabc"));
        assert!(active.try_register("0xabc").is_none());
        drop(guard);
        assert!(!active.contains("0xabc"));
        assert!(active.try_register("0xabc").is_some());
    }

    #[test]
    fn clones_share_the_registry() {
        let active = ActiveBridges::new();
        let clone = active.clone();
        let _guard = active.try_register("0xdead").expect("claim");
        assert!(clone.try_register("0xdead").is_none());
    }
}
