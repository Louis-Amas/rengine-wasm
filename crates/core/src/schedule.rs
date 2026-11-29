use anyhow::{anyhow, ensure, Result};
use chrono::{DateTime, TimeZone, Utc};
use rengine_types::{StateUpdateKey, StrategyConfiguration};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

enum MonotonicTimer {
    Off,
    Every {
        interval: Duration,
        next: Option<Instant>,
    },
}

enum UtcTimer {
    Off,
    Every {
        interval: chrono::Duration,
        interval_nanos: i64,
        next: Option<DateTime<Utc>>,
    },
}

struct Cooldown {
    period: Duration,
    last: Option<Instant>,
}

pub(crate) struct Schedule {
    keys: HashSet<StateUpdateKey>,
    timer: MonotonicTimer,
    utc: UtcTimer,
    cooldown: Option<Cooldown>,
}

impl Schedule {
    pub(crate) fn from_config(config: StrategyConfiguration) -> Result<Self> {
        let mut timer = MonotonicTimer::Off;
        let mut utc = UtcTimer::Off;

        for key in &config.triggers_keys {
            match key {
                StateUpdateKey::Timer { interval } => {
                    ensure!(!interval.is_zero(), "timer interval must be non-zero");
                    ensure!(
                        matches!(timer, MonotonicTimer::Off),
                        "duplicate monotonic timer key in configuration"
                    );
                    timer = MonotonicTimer::Every {
                        interval: *interval,
                        next: None,
                    };
                }
                StateUpdateKey::UtcTimer { interval } => {
                    ensure!(!interval.is_zero(), "utc timer interval must be non-zero");
                    ensure!(
                        matches!(utc, UtcTimer::Off),
                        "duplicate utc timer key in configuration"
                    );
                    let interval_chrono = chrono::Duration::from_std(*interval)?;
                    let interval_nanos = interval_chrono
                        .num_nanoseconds()
                        .ok_or_else(|| anyhow!("utc timer interval too large"))?;
                    ensure!(interval_nanos > 0, "utc timer interval must be positive");
                    utc = UtcTimer::Every {
                        interval: interval_chrono,
                        interval_nanos,
                        next: None,
                    };
                }
                _ => {}
            }
        }

        Ok(Self {
            keys: config.triggers_keys,
            timer,
            utc,
            cooldown: config.cooldown.map(|period| Cooldown { period, last: None }),
        })
    }

    pub(crate) fn due(
        &mut self,
        updated_keys: &HashSet<StateUpdateKey>,
        now: Instant,
        utc_now: DateTime<Utc>,
    ) -> bool {
        if let Some(cooldown) = &self.cooldown {
            if let Some(last) = cooldown.last {
                if now < last + cooldown.period {
                    return false;
                }
            }
        }

        let mut should_run = !self.keys.is_disjoint(updated_keys);

        if let MonotonicTimer::Every { interval, next } = &mut self.timer {
            match *next {
                Some(next_exec) if now >= next_exec => {
                    should_run = true;
                    *next = Some(now + *interval);
                }
                None => {
                    *next = Some(now + *interval);
                }
                Some(_) => {}
            }
        }

        if let UtcTimer::Every {
            interval,
            interval_nanos,
            next,
        } = &mut self.utc
        {
            match *next {
                Some(next_exec) if utc_now >= next_exec => {
                    should_run = true;
                    let mut candidate = next_exec + *interval;
                    while candidate <= utc_now {
                        candidate += *interval;
                    }
                    *next = Some(candidate);
                }
                None => {
                    let now_ts = utc_now.timestamp() * 1_000_000_000
                        + i64::from(utc_now.timestamp_subsec_nanos());
                    let remainder = now_ts.rem_euclid(*interval_nanos);
                    let next_ts = now_ts - remainder + *interval_nanos;
                    let secs = next_ts.div_euclid(1_000_000_000);
                    let nanos = next_ts.rem_euclid(1_000_000_000) as u32;
                    *next = Utc.timestamp_opt(secs, nanos).single();
                }
                Some(_) => {}
            }
        }

        should_run
    }

    pub(crate) fn record_run(&mut self, now: Instant) {
        if let Some(cooldown) = &mut self.cooldown {
            cooldown.last = Some(now);
        }
    }

    pub(crate) fn interval_secs(&self) -> Option<u64> {
        match self.timer {
            MonotonicTimer::Every { interval, .. } => Some(interval.as_secs()),
            MonotonicTimer::Off => None,
        }
    }

    pub(crate) fn cooldown_secs(&self) -> Option<u64> {
        self.cooldown.as_ref().map(|c| c.period.as_secs())
    }

    pub(crate) fn trigger_count(&self) -> usize {
        self.keys.len()
    }
}
