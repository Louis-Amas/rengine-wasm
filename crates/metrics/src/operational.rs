//! Bounded labels only. Timestamps are wall-clock milestones; queue waits use Instant.
use crate::{
    counters::{increment_counter, set_gauge},
    latencies::{record_latency, record_latency_nanos},
};
use std::time::Instant;

pub fn progress(stage: &str, outcome: &str) {
    set_gauge(
        format!("{stage}|last_{outcome}_unix_ms"),
        chrono::Utc::now().timestamp_millis().max(0) as u64,
    );
}
pub fn age_since(stage: impl Into<smol_str::SmolStr>, at: chrono::DateTime<chrono::Utc>) {
    if let Some(ns) = (chrono::Utc::now() - at).num_nanoseconds() {
        if ns >= 0 {
            record_latency_nanos(stage, ns as u64);
        } else {
            increment_counter("monitoring|clock_skew");
        }
    }
}
/// Records synchronous sections on all exits, including errors.
pub struct Timer {
    name: String,
    start: Instant,
}
impl Timer {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            start: Instant::now(),
        }
    }
}
impl Drop for Timer {
    fn drop(&mut self) {
        record_latency(self.name.clone(), self.start);
    }
}
/// Explicit task lifecycle: drops on cancellation and unwinding too.
pub struct Task {
    name: String,
}
impl Task {
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        set_gauge(format!("task|{name}|alive"), 1);
        progress(&format!("task|{name}"), "started");
        Self { name }
    }
    pub fn progress(&self) {
        progress(&format!("task|{}", self.name), "progress");
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        set_gauge(format!("task|{}|alive", self.name), 0);
        progress(&format!("task|{}", self.name), "stopped");
    }
}
