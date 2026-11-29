use chrono::{DateTime, TimeZone, Utc};
use std::{
    fmt,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub trait Clock: Send + Sync + fmt::Debug {
    fn now_utc(&self) -> DateTime<Utc>;

    fn now_ms(&self) -> u64 {
        self.now_utc().timestamp_millis().max(0) as u64
    }

    fn monotonic_ms(&self) -> u64 {
        self.now_ms()
    }
}

#[derive(Debug, Clone)]
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    pub fn shared() -> Arc<dyn Clock> {
        Arc::new(Self::new())
    }
}

impl Clock for SystemClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn monotonic_ms(&self) -> u64 {
        self.origin.elapsed().as_millis().min(u64::MAX as u128) as u64
    }
}

#[derive(Debug)]
pub struct SimulatedClock {
    now_ms: AtomicU64,
}

impl SimulatedClock {
    pub fn new(start_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
        }
    }

    pub fn shared(start_ms: u64) -> Arc<Self> {
        Arc::new(Self::new(start_ms))
    }

    pub fn advance(&self, delta: Duration) -> u64 {
        let delta_ms = delta.as_millis().min(u64::MAX as u128) as u64;
        self.advance_ms(delta_ms)
    }

    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        self.now_ms
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                Some(cur.saturating_add(delta_ms))
            })
            .unwrap_or(0)
            .saturating_add(delta_ms)
    }

    pub fn set_ms(&self, target_ms: u64) {
        self.now_ms.store(target_ms, Ordering::SeqCst);
    }
}

impl Clock for SimulatedClock {
    fn now_utc(&self) -> DateTime<Utc> {
        let ms = self.now_ms.load(Ordering::SeqCst);
        let clamped = ms.min(i64::MAX as u64) as i64;
        Utc.timestamp_millis_opt(clamped)
            .single()
            .unwrap_or_else(|| Utc.timestamp_millis_opt(0).single().unwrap())
    }

    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    fn monotonic_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

pub trait SimRng: Send + fmt::Debug {
    fn next_u64(&mut self) -> u64;

    fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    fn next_range(&mut self, upper: u64) -> u64 {
        if upper == 0 {
            0
        } else {
            self.next_u64() % upper
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub const fn state(&self) -> u64 {
        self.0
    }
}

impl SimRng for SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}
