//! Indicator-only intraday hypothesis, not a validated trading edge.
//! 49 five-minute observations: 30m momentum, 1h/4h means, 4h efficiency.
//! Bounded state/loops; no orders. Restart/feed gaps require a fresh four-hour warmup.
const STEP_MS: u64 = 300_000;

#[derive(Clone, Copy, Default)]
struct Sample {
    at: u64,
    mid: f64,
}

struct Window {
    samples: [Sample; 49],
    len: usize,
    previous_trend: i8,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            samples: [Sample::default(); 49],
            len: 0,
            previous_trend: 0,
        }
    }
}

#[derive(Default, Debug)]
struct Metrics {
    asof: u64,
    ready: bool,
    horizon_ms: u64,
    momentum_bps: f64,
    trend_gap_bps: f64,
    efficiency: f64,
    volatility_bps: f64,
    spread_bps: f64,
    stop_bps: f64,
    trend: i8,
    direction: i8,
}

impl Window {
    fn update(&mut self, at: u64, bid: f64, ask: f64) -> Option<Metrics> {
        if self.len > 0 {
            let previous = self.samples[self.len - 1].at;
            if at <= previous || at / STEP_MS == previous / STEP_MS {
                return None;
            }
            if at / STEP_MS != previous / STEP_MS + 1 || at - previous > STEP_MS + 60_000 {
                *self = Self::default();
            }
        }
        if !bid.is_finite() || !ask.is_finite() || bid <= 0.0 || ask < bid {
            *self = Self::default();
            return Some(Metrics {
                asof: at,
                ..Metrics::default()
            });
        }
        let mid = bid + (ask - bid) / 2.0;
        if self.len == 49 {
            self.samples.rotate_left(1);
            self.len -= 1;
        }
        self.samples[self.len] = Sample { at, mid };
        self.len += 1;
        let mut result = Metrics {
            asof: at,
            horizon_ms: at - self.samples[0].at,
            spread_bps: (ask - bid) / mid * 10_000.0,
            ..Metrics::default()
        };
        result.ready = self.len == 49 && (14_340_000..=14_460_000).contains(&result.horizon_ms);
        if !result.ready {
            self.previous_trend = 0;
            return Some(result);
        }
        let mean = |start: usize, end: usize| {
            self.samples[start..end].iter().map(|s| s.mid).sum::<f64>() / (end - start) as f64
        };
        let fast = mean(37, 49); // most recent hour
        let slow = mean(1, 49); // most recent four hours
        let recent = mean(25, 49);
        let earlier = mean(1, 25);
        result.trend_gap_bps = (fast / slow - 1.0) * 10_000.0;
        result.momentum_bps = (mid / self.samples[42].mid - 1.0) * 10_000.0;
        // Index 42 is 30 minutes before index 48 (six intervals).
        let path: f64 = self
            .samples
            .windows(2)
            .map(|s| (s[1].mid - s[0].mid).abs())
            .sum();
        result.efficiency = if path > 0.0 {
            (mid - self.samples[0].mid).abs() / path
        } else {
            0.0
        };
        result.volatility_bps = (self
            .samples
            .windows(2)
            .map(|s| ((s[1].mid / s[0].mid - 1.0) * 10_000.0).powi(2))
            .sum::<f64>()
            / 48.0)
            .sqrt();
        // Frozen trial assumptions, not calibrated fees or proven optimal risk distances.
        result.stop_bps = 75.0_f64.max(6.0 * result.volatility_bps).min(250.0);
        let raw_trend = if result.trend_gap_bps >= 10.0 && recent > earlier && mid > slow {
            1
        } else if result.trend_gap_bps <= -10.0 && recent < earlier && mid < slow {
            -1
        } else {
            0
        };
        // Two successive five-minute observations must agree; a neutral entry signal
        // is NOT an instruction to exit an existing trend position.
        if raw_trend == self.previous_trend {
            result.trend = raw_trend;
        }
        self.previous_trend = raw_trend;
        if result.trend != 0
            && result.spread_bps <= 5.0
            && result.efficiency >= 0.30
            && result.stop_bps <= 250.0
            && f64::from(result.trend) * result.momentum_bps
                >= 20.0_f64.max(2.0 * result.spread_bps + 1.0)
        {
            result.direction = result.trend;
        }
        Some(result)
    }
}

#[cfg(not(test))]
mod component {
    use super::Window;
    use rengine_types::{Decimal, ExecutionRequest, StateUpdateKey, StrategyConfiguration};
    use serde::Deserialize;
    use std::{collections::HashSet, str::FromStr, time::Duration};
    use strategy_api::{export, get_orderbook, impl_guest_from_plugin, Plugin};

    struct DirectionalMomentum;
    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Config {
        market: String,
    }
    #[derive(Default)]
    pub struct State {
        window: Window,
    }

    impl Plugin for DirectionalMomentum {
        type Config = Config;
        type State = State;
        fn init(_: &Config) -> StrategyConfiguration {
            StrategyConfiguration {
                triggers_keys: HashSet::from([StateUpdateKey::UtcTimer {
                    interval: Duration::from_secs(10),
                }]),
                cooldown: None,
            }
        }
        fn execute(config: &Config, state: &mut State) -> Result<Vec<ExecutionRequest>, String> {
            let mut out = Vec::with_capacity(12);
            let market = &config.market;
            if market.is_empty()
                || market.len() > 16
                || !market.bytes().all(|c| c.is_ascii_lowercase())
            {
                return Err("market must be a lowercase base symbol".into());
            }
            // Each deployment owns exactly one rolling window. Adding another
            // instance never changes this instance's state or indicator keys.
            let Ok(book) = get_orderbook(&format!("mock-exchange|{market}/usdc-perp")) else {
                return Ok(out);
            };
            let Some(bid) = book.bids.first() else {
                return Ok(out);
            };
            let Some(ask) = book.asks.first() else {
                return Ok(out);
            };
            let bid = bid
                .price
                .to_string()
                .parse::<f64>()
                .map_err(|e| e.to_string())?;
            let ask = ask
                .price
                .to_string()
                .parse::<f64>()
                .map_err(|e| e.to_string())?;
            if let Some(m) = state.window.update(book.received_at_ms, bid, ask) {
                for (field, value) in [
                    ("version", 2.0),
                    ("asof_ms", m.asof as f64),
                    ("ready", if m.ready { 1.0 } else { 0.0 }),
                    ("horizon_ms", m.horizon_ms as f64),
                    ("momentum_bps", m.momentum_bps),
                    ("trend_gap_bps", m.trend_gap_bps),
                    ("efficiency", m.efficiency),
                    ("volatility_bps", m.volatility_bps),
                    ("spread_bps", m.spread_bps),
                    ("stop_bps", m.stop_bps),
                    ("trend", f64::from(m.trend)),
                    ("direction", f64::from(m.direction)),
                ] {
                    let value =
                        Decimal::from_str(&format!("{value:.8}")).map_err(|e| e.to_string())?;
                    out.push(ExecutionRequest::SetIndicator(
                        format!("dm_{market}_{field}").into(),
                        value,
                    ));
                }
            }
            Ok(out)
        }
    }
    impl_guest_from_plugin!(DirectionalMomentum, "directional_momentum");
    export!(DirectionalMomentum with_types_in strategy_api::bindings);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn trend(step: f64, spread: f64) -> (Window, Metrics) {
        let mut w = Window::default();
        let mut result = Metrics::default();
        for i in 0..50 {
            let mid = 100.0 + i as f64 * step;
            result = w
                .update(1_000 + i * STEP_MS, mid - spread / 2.0, mid + spread / 2.0)
                .unwrap();
            if i < 48 {
                assert!(!result.ready);
            }
            if i == 48 {
                assert!(result.ready);
                assert_eq!(result.trend, 0);
            }
        }
        (w, result)
    }
    #[test]
    fn multi_hour_contract_filters_costs_and_confirms_trends() {
        let (_, up) = trend(0.1, 0.01);
        assert!(up.ready);
        assert_eq!(up.horizon_ms, 14_400_000);
        assert!((up.momentum_bps - (104.9 / 104.3 - 1.0) * 10_000.0).abs() < 1e-8);
        assert!((up.trend_gap_bps - (104.35 / 102.55 - 1.0) * 10_000.0).abs() < 1e-8);
        assert_eq!(up.trend, 1);
        assert_eq!(up.direction, 1);
        assert_eq!(trend(-0.07, 0.01).1.direction, -1);
        assert_eq!(trend(0.001, 0.01).1.direction, 0);
        assert_eq!(trend(0.1, 0.1).1.direction, 0);
        assert_eq!(trend(0.0, 0.01).1.efficiency, 0.0);
    }
    #[test]
    fn fading_momentum_does_not_invalidate_an_established_trend() {
        let (mut w, _) = trend(0.1, 0.01);
        let mut result = Metrics::default();
        for i in 50..57 {
            result = w.update(1_000 + i * STEP_MS, 104.895, 104.905).unwrap();
        }
        assert_eq!(result.momentum_bps, 0.0);
        assert_eq!(result.direction, 0); // no NEW entry
        assert_eq!(result.trend, 1); // existing long need not exit
    }
    #[test]
    fn missing_buckets_invalid_books_and_duplicate_updates_do_not_create_signals() {
        let (mut w, _) = trend(0.1, 0.01);
        assert!(w.update(1_001 + 49 * STEP_MS, 200.0, 200.01).is_none());
        assert!(w.update(1_000 + 48 * STEP_MS, 200.0, 200.01).is_none());
        let reset = w.update(1_000 + 51 * STEP_MS, 105.0, 105.01).unwrap();
        assert!(!reset.ready);
        assert_eq!(reset.direction, 0);
        assert!(!w.update(1_000 + 52 * STEP_MS, 106.0, 105.0).unwrap().ready);
        assert!(!w.update(1_000 + 53 * STEP_MS, 105.0, 105.01).unwrap().ready);
        let mut chop = Window::default();
        for i in 0..60 {
            let mid = if i % 2 == 0 { 100.0 } else { 101.0 };
            assert_eq!(
                chop.update(1_000 + i * STEP_MS, mid - 0.005, mid + 0.005)
                    .unwrap()
                    .direction,
                0
            );
        }
    }
}
