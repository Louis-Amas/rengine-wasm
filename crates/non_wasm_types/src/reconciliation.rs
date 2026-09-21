//! Reconcile successful HTTP snapshots without overwriting concurrent WS events.
use crate::{send_changes, ChangesTx};
use rengine_types::{Action, BookKey, OpenOrder, PerpPosition};
use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    sync::{Arc, Mutex, Weak},
};

pub struct Snapshot<K> {
    id: u64,
    changed: Arc<Mutex<HashSet<K>>>,
}

pub struct SnapshotCache<K, V> {
    values: HashMap<K, V>,
    pending: Vec<Weak<Mutex<HashSet<K>>>>,
    next_snapshot: u64,
    last_completed: u64,
}

impl<K, V> Default for SnapshotCache<K, V> {
    fn default() -> Self {
        Self {
            values: HashMap::new(),
            pending: Vec::new(),
            next_snapshot: 0,
            last_completed: 0,
        }
    }
}

impl<K: Eq + Hash + Clone, V: Clone> SnapshotCache<K, V> {
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
    pub fn get(&self, key: &K) -> Option<&V> {
        self.values.get(key)
    }
    pub fn contains_key(&self, key: &K) -> bool {
        self.values.contains_key(key)
    }
    pub fn begin(&mut self) -> Snapshot<K> {
        self.pending.retain(|p| p.strong_count() > 0);
        let changed = Arc::new(Mutex::new(HashSet::new()));
        self.pending.push(Arc::downgrade(&changed));
        self.next_snapshot += 1;
        Snapshot {
            id: self.next_snapshot,
            changed,
        }
    }
    fn touch(&mut self, key: &K) {
        self.pending.retain(|p| {
            if let Some(changed) = p.upgrade() {
                changed.lock().unwrap().insert(key.clone());
                true
            } else {
                false
            }
        });
    }
    pub fn insert(&mut self, key: K, value: V) {
        self.touch(&key);
        self.values.insert(key, value);
    }
    pub fn remove(&mut self, key: &K) {
        // Also remember terminal events for orders absent from the cache:
        // a response already in flight must not resurrect them.
        self.touch(key);
        self.values.remove(key);
    }
    pub fn reconcile(
        &mut self,
        snapshot: Snapshot<K>,
        rows: Vec<(K, V)>,
        in_scope: impl Fn(&K) -> bool,
    ) -> Vec<(K, Option<V>)> {
        if snapshot.id < self.last_completed {
            return Vec::new();
        }
        self.last_completed = snapshot.id;
        let changed = snapshot.changed.lock().unwrap().clone();
        // Drop before applying so writes invalidate other in-flight snapshots only.
        drop(snapshot);
        let present: HashSet<K> = rows.iter().map(|(k, _)| k.clone()).collect();
        let removed: Vec<K> = self
            .values
            .keys()
            .filter(|k| in_scope(k) && !present.contains(*k) && !changed.contains(*k))
            .cloned()
            .collect();
        let mut updates = Vec::new();
        for key in removed {
            self.remove(&key);
            updates.push((key, None));
        }
        for (key, value) in rows {
            if in_scope(&key) && !changed.contains(&key) {
                self.insert(key.clone(), value.clone());
                updates.push((key, Some(value)));
            }
        }
        updates
    }
}

pub type PositionCache = Arc<Mutex<SnapshotCache<BookKey, PerpPosition>>>;
pub type OrderCache = Arc<Mutex<SnapshotCache<(BookKey, String), OpenOrder>>>;
pub type OrderSnapshot = Snapshot<(BookKey, String)>;

pub fn send_order_changes(cache: &OrderCache, tx: &ChangesTx, actions: Vec<Action>) {
    let mut cache = cache.lock().unwrap();
    for action in &actions {
        match action {
            Action::SetOpenOrder(key, id, order) => {
                cache.insert((key.clone(), id.clone()), order.clone())
            }
            Action::RemoveOpenOrder(key, id) => cache.remove(&(key.clone(), id.clone())),
            Action::UpdateOpenOrder(key, id, size) => {
                let key = (key.clone(), id.clone());
                if size.is_zero() {
                    cache.remove(&key);
                } else if let Some(mut order) = cache.get(&key).cloned() {
                    order.info.size = *size;
                    cache.insert(key, order);
                } else {
                    cache.touch(&key);
                }
            }
            _ => {}
        }
    }
    send_changes(tx, actions);
}

pub fn reconcile_orders(
    cache: &OrderCache,
    tx: &ChangesTx,
    snapshot: OrderSnapshot,
    actions: Vec<Action>,
    in_scope: impl Fn(&BookKey) -> bool,
) {
    let rows = actions
        .into_iter()
        .filter_map(|a| match a {
            Action::SetOpenOrder(key, id, order) => Some(((key, id), order)),
            _ => None,
        })
        .collect();
    let mut cache = cache.lock().unwrap();
    let actions = cache
        .reconcile(snapshot, rows, |(key, _)| in_scope(key))
        .into_iter()
        .map(|((key, id), order)| match order {
            Some(order) => Action::SetOpenOrder(key, id, order),
            None => Action::RemoveOpenOrder(key, id),
        })
        .collect();
    send_changes(tx, actions);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repairs_missed_updates_and_closes_only_successful_scope() {
        let mut c = SnapshotCache::default();
        c.insert("btc", 2);
        c.insert("eth", 1);
        c.insert("other_dex", 3);
        let s = c.begin();
        let updates = c.reconcile(s, vec![("btc", 1)], |k| *k != "other_dex");
        assert!(updates.contains(&("eth", None)));
        assert_eq!(c.get(&"btc"), Some(&1));
        assert_eq!(c.get(&"other_dex"), Some(&3));
    }
    #[test]
    fn concurrent_ws_changes_and_terminal_events_win() {
        let mut c = SnapshotCache::default();
        c.insert("partial", 10);
        let s = c.begin();
        c.insert("partial", 4);
        c.remove(&"filled");
        c.insert("new", 1);
        c.reconcile(s, vec![("partial", 10), ("filled", 2)], |_| true);
        assert_eq!(c.get(&"partial"), Some(&4));
        assert_eq!(c.get(&"filled"), None);
        assert_eq!(c.get(&"new"), Some(&1));
        // A later successful snapshot is authoritative again.
        let s = c.begin();
        c.reconcile(s, vec![], |_| true);
        assert!(c.values.is_empty());
    }
    #[test]
    fn completed_snapshots_invalidate_older_requests_and_failed_requests_drop_cleanly() {
        let mut c = SnapshotCache::default();
        let old = c.begin();
        let new = c.begin();
        c.reconcile(new, vec![], |_| true);
        c.reconcile(old, vec![("a", 1)], |_| true);
        assert_eq!(c.get(&"a"), None);
        for _ in 0..100 {
            drop(c.begin());
        }
        assert!(c.pending.len() <= 1);
    }
}
