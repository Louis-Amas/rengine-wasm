//! Queue introspection is scanned by the monitoring API, never by the crank.
//! Byte sizes are caller-supplied allocation estimates, not serialized sizes.
use crate::counters::set_gauge;
use once_cell::sync::Lazy;
use scc::HashMap;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};
static NEXT: AtomicU64 = AtomicU64::new(1);
static PENDING: Lazy<HashMap<u64, (&'static str, Instant, usize)>> = Lazy::new(HashMap::new);
static NAMES: Lazy<HashMap<&'static str, ()>> = Lazy::new(HashMap::new);
#[derive(Debug)]
pub struct Ticket {
    id: u64,
    pub at: Instant,
}
impl Ticket {
    pub fn new(queue: &'static str, bytes: usize) -> Arc<Self> {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let at = Instant::now();
        let _ = NAMES.insert(queue, ());
        let _ = PENDING.insert(id, (queue, at, bytes));
        Arc::new(Self { id, at })
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        PENDING.remove(&self.id);
    }
}
#[derive(Debug)]
pub struct Queued<T> {
    pub value: T,
    pub ticket: Arc<Ticket>,
}
impl<T> std::ops::Deref for Queued<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
impl<T> Queued<T> {
    pub fn new(queue: &'static str, value: T, bytes: usize) -> Self {
        Self {
            value,
            ticket: Ticket::new(queue, bytes),
        }
    }
    pub fn take(self, latency: &str) -> T {
        crate::latencies::record_latency(latency, self.ticket.at);
        self.value
    }
}
pub fn sample() {
    let mut queues = std::collections::BTreeMap::new();
    NAMES.scan(|name, _| {
        queues.insert(*name, (0u64, 0u64, 0u64));
    });
    PENDING.scan(|_, (name, at, bytes)| {
        let entry = queues.entry(*name).or_insert((0, 0, 0));
        entry.0 += 1;
        entry.1 += *bytes as u64;
        entry.2 = entry.2.max(at.elapsed().as_millis() as u64);
    });
    for (name, (count, bytes, age)) in queues {
        set_gauge(format!("queue|{name}|batches"), count);
        set_gauge(format!("queue|{name}|payload_bytes_estimate"), bytes);
        set_gauge(format!("queue|{name}|oldest_age_ms"), age);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ticket_retained_until_last_owner_and_failed_send_cleans_up() {
        let ticket = Ticket::new("queue_lifecycle_test", 123);
        let id = ticket.id;
        let other = ticket.clone();
        drop(ticket);
        assert!(PENDING.contains(&id));
        drop(other);
        assert!(!PENDING.contains(&id));
        let queued = Queued::new("queue_lifecycle_test", (), 7);
        let id = queued.ticket.id;
        drop(queued);
        assert!(!PENDING.contains(&id));
    }
}
