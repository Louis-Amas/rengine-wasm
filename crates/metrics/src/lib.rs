pub mod counters;
pub mod latencies;
pub mod operational;
pub mod queue;

/// Time an asynchronous operation, including cancellation (for example an RPC
/// timeout). Labels must be bounded: stage/chain/table, never URLs or tx IDs.
pub async fn observe<T, E: std::fmt::Display>(
    name: impl Into<String>,
    future: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    struct Timer {
        name: String,
        start: std::time::Instant,
        outcome: &'static str,
    }
    impl Drop for Timer {
        fn drop(&mut self) {
            operational::progress(&self.name, self.outcome);
            latencies::record_latency(self.name.clone(), self.start);
            counters::increment_counter(format!("{}|{}", self.name, self.outcome));
        }
    }
    let name = name.into();
    operational::progress(&name, "started");
    let mut timer = Timer {
        name,
        start: std::time::Instant::now(),
        outcome: "cancelled",
    };
    let result = future.await;
    timer.outcome = if result.is_ok() { "ok" } else { "error" };
    if let Err(error) = &result {
        let text = error.to_string().to_ascii_lowercase();
        if text.contains("429") || text.contains("rate limit") || text.contains("too many requests")
        {
            counters::increment_counter(format!("{}|rate_limited", timer.name));
        }
        if text.contains("timeout") || text.contains("timed out") {
            counters::increment_counter(format!("{}|timeout", timer.name));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        sync::Arc,
        task::{Context, Poll, Wake, Waker},
    };

    struct Noop;
    impl Wake for Noop {
        fn wake(self: Arc<Self>) {}
    }

    #[test]
    fn records_errors_cancellation_and_zero_gauges() {
        let waker = Waker::from(Arc::new(Noop));
        let mut cx = Context::from_waker(&waker);
        let mut failed = Box::pin(observe(
            "test|failed",
            std::future::ready(Err::<(), _>("error")),
        ));
        assert_eq!(failed.as_mut().poll(&mut cx), Poll::Ready(Err("error")));
        let mut cancelled = Box::pin(observe(
            "test|cancelled",
            std::future::pending::<Result<(), &str>>(),
        ));
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        drop(cancelled);
        counters::set_gauge("test|backlog", 12);
        counters::set_gauge("test|backlog", 0);
        let metrics = counters::get_all_counters();
        for (name, count) in [
            ("test|failed|error", 1),
            ("test|cancelled|cancelled", 1),
            ("gauge|test|backlog", 0),
        ] {
            assert!(
                metrics.iter().any(|m| m.name == name && m.count == count),
                "{name}"
            );
        }
    }
}
