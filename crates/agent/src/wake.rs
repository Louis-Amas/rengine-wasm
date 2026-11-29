//! One-shot, sampled wake plans. No model calls or lock waits in the crank.
use crate::{tools::TradingTools, Config};
use anyhow::{ensure, Result};
use rengine_non_wasm_types::snapshots::Snapshot;
use rengine_types::{Decimal, Instrument, VenueBookKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime};
use tokio::time::{sleep, sleep_until, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WakePlan {
    /// Any condition may wake the next decision. Empty means timer only.
    pub conditions: Vec<Condition>,
    pub after_secs: Option<u64>,
    pub note: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Condition {
    Price {
        instrument: Instrument,
        side: QuoteSide,
        op: Comparison,
        value: Decimal,
    },
    Indicator {
        name: String,
        op: Comparison,
        value: Decimal,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum QuoteSide {
    Bid,
    Ask,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Comparison {
    Gt,
    Gte,
    Lt,
    Lte,
}

impl Comparison {
    fn matches(self, actual: Decimal, threshold: Decimal) -> bool {
        match self {
            Self::Gt => actual > threshold,
            Self::Gte => actual >= threshold,
            Self::Lt => actual < threshold,
            Self::Lte => actual <= threshold,
        }
    }
}

impl WakePlan {
    pub(crate) fn validate(&self, config: &Config) -> Result<()> {
        ensure!(self.conditions.len() <= 16, "at most 16 wake conditions");
        ensure!(
            self.note.len() <= 2048,
            "wake note must be at most 2048 bytes"
        );
        if let Some(after) = self.after_secs {
            ensure!(
                (config.min_wake_secs..=config.interval_secs).contains(&after),
                "after_secs must be between min_wake_secs and interval_secs"
            );
        }
        for condition in &self.conditions {
            match condition {
                Condition::Price {
                    instrument, value, ..
                } => {
                    ensure!(
                        config.instruments.contains(instrument),
                        "wake instrument is not allowed"
                    );
                    ensure!(*value > Decimal::ZERO, "wake price must be positive");
                }
                Condition::Indicator { name, .. } => {
                    ensure!(
                        !name.is_empty() && name.len() <= 256,
                        "indicator name must contain 1–256 bytes"
                    );
                }
            }
        }
        Ok(())
    }
}

impl Condition {
    fn matched_value(&self, state: &Snapshot, config: &Config) -> Option<Decimal> {
        let (actual, op, threshold) = match self {
            Self::Price {
                instrument,
                side,
                op,
                value,
            } => {
                let key = VenueBookKey {
                    venue: config.account.venue.clone(),
                    instrument: instrument.clone(),
                };
                let book = state.orderbooks.get(&key)?;
                let now = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()?
                    .as_millis();
                let age = now.checked_sub(u128::from(book.received_at_ms))?;
                if age > u128::from(config.max_book_age_secs) * 1000 {
                    return None;
                }
                let bid = book.bids.first()?.price;
                let ask = book.asks.first()?.price;
                if bid <= Decimal::ZERO || ask < bid {
                    return None;
                }
                (
                    match side {
                        QuoteSide::Bid => bid,
                        QuoteSide::Ask => ask,
                    },
                    op,
                    value,
                )
            }
            Self::Indicator { name, op, value } => {
                (*state.indicators.get(name.as_str())?, op, value)
            }
        };
        op.matches(actual, *threshold).then_some(actual)
    }
}

/// Starts after completion. Consume a plan once; a new decision must re-arm it.
/// Conditions are levels, not crossing detectors: already-true levels also fire.
pub(crate) async fn wait_for_wake(
    tools: &TradingTools,
    shutdown: &CancellationToken,
) -> Option<Value> {
    let plan = tools.wake_plan.lock().take().unwrap_or_default();
    let instruments: Vec<_> = plan
        .conditions
        .iter()
        .filter_map(|condition| match condition {
            Condition::Price { instrument, .. } => Some(instrument.clone()),
            _ => None,
        })
        .collect();
    let indicators: Vec<_> = plan
        .conditions
        .iter()
        .filter_map(|condition| match condition {
            Condition::Indicator { name, .. } => Some(name.as_str().into()),
            _ => None,
        })
        .collect();
    let start = Instant::now();
    let deadline =
        start + Duration::from_secs(plan.after_secs.unwrap_or(tools.config.interval_secs));
    tracing::info!(plan = %json!(plan), fallback_secs = tools.config.interval_secs,
        min_wake_secs = tools.config.min_wake_secs, "embedded agent armed wake plan");
    tokio::select! {
        biased;
        () = shutdown.cancelled() => return None,
        () = sleep(Duration::from_secs(tools.config.min_wake_secs)) => {},
    }
    loop {
        if shutdown.is_cancelled() {
            return None;
        }
        if Instant::now() >= deadline {
            return Some(
                json!({"reason": if plan.after_secs.is_some() { "timer" } else { "fallback" }, "note": plan.note}),
            );
        }
        // The crank returns an owned copy; a missing reply must not delay the
        // fallback timer or cancellation. Timer-only plans need no snapshot.
        let state = if plan.conditions.is_empty() {
            None
        } else {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return None,
                () = sleep_until(deadline) => continue,
                state = tools.snapshots.read_wake(&tools.config.account, &instruments, indicators.clone()) => state,
            }
        };
        let matched = state.as_ref().and_then(|state| {
            plan.conditions
                .iter()
                .enumerate()
                .find_map(|(index, condition)| {
                    condition
                        .matched_value(state, &tools.config)
                        .map(|value| (index, value))
                })
        });
        if let Some((index, value)) = matched {
            return Some(
                json!({"reason":"condition", "condition":plan.conditions[index],
                "observed_value":value, "note":plan.note}),
            );
        }
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return None,
            () = sleep_until(deadline) => {},
            () = sleep(Duration::from_millis(tools.config.wake_poll_ms)), if !plan.conditions.is_empty() => {},
        }
    }
}
