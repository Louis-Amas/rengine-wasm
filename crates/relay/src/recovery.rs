//! Recovery planning: restore `RelayState` from the `DuckDB` event store and
//! derive the overlap windows every poller re-reads after a restart.
//! Persisted cursors are treated as hints, never as proof of completeness:
//! every start position is rewound by an explicit overlap and the state's
//! dedup rules make the re-read harmless.
//!
//! Cursor names (`RelayState.cursors`):
//!
//! | name                                   | value                                   |
//! |----------------------------------------|-----------------------------------------|
//! | `relay:orders`                         | `<rfc3339 nanos updated_at>\|<request_id>` |
//! | `relay:balance_events`                 | last `balance_events.id` read           |
//! | `relay:claims`                         | rfc3339 of the newest `updated_at` read |
//! | `relay:activity:<chain_id>:<wallet>`   | reader cursor (EVM block / SVM signature) |

use crate::source::OrderCursor;
use anyhow::Result;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use parking_lot::RwLock;
use rengine_interfaces::db::RelayRepository;
use rengine_types::{
    relay::{ChainId, Cursor, RelayEvent, RelayState, VmKind, WalletAddress},
    State,
};
use std::time::Duration;

pub const ORDER_CURSOR: &str = "relay:orders";
pub const BALANCE_EVENT_CURSOR: &str = "relay:balance_events";
pub const CLAIM_CURSOR: &str = "relay:claims";

/// `balance_events.id` is a `BIGSERIAL`: ids do not map to time, so the
/// recovery overlap for that poller is expressed in rows. Late commits with
/// an id below `cursor - overlap` are not re-read (documented gap).
pub const BALANCE_EVENT_ID_OVERLAP: i64 = 1_000;

/// EVM activity cursors are block numbers; rewind this many blocks after a
/// restart. Solana cursors are signatures and cannot be rewound.
pub const ACTIVITY_OVERLAP_BLOCKS: u64 = 256;

pub fn activity_cursor_name(chain_id: ChainId, wallet: &WalletAddress) -> String {
    format!("relay:activity:{chain_id}:{wallet}")
}

/// Why a poller starts where it starts. Logged once at boot; an
/// [`StartReason::Unparseable`] cursor is also reported as a coverage gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartReason {
    /// No persisted cursor.
    FirstBoot,
    /// Persisted cursor found and rewound by the recovery overlap.
    Resumed { persisted: String },
    /// Persisted cursor could not be parsed; treated like a first boot.
    Unparseable { persisted: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderStart {
    pub cursor: OrderCursor,
    pub reason: StartReason,
}

/// `<rfc3339 with nanoseconds, UTC>|<request_id>`. Nanosecond precision
/// keeps the `timestamptz` (microseconds) exact across the round trip.
pub fn format_order_cursor(cursor: &OrderCursor) -> String {
    format!(
        "{}|{}",
        cursor
            .updated_at
            .to_rfc3339_opts(SecondsFormat::Nanos, true),
        cursor.request_id
    )
}

pub fn parse_order_cursor(text: &str) -> Option<OrderCursor> {
    let (timestamp, request_id) = text.split_once('|')?;
    let updated_at = DateTime::parse_from_rfc3339(timestamp)
        .ok()?
        .with_timezone(&Utc);
    Some(OrderCursor {
        updated_at,
        request_id: request_id.to_string(),
    })
}

pub fn format_timestamp_cursor(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

pub fn parse_timestamp_cursor(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// `at - by`, saturating at the minimum representable instant.
pub fn rewind(at: DateTime<Utc>, by: Duration) -> DateTime<Utc> {
    let delta = TimeDelta::from_std(by).unwrap_or(TimeDelta::MAX);
    at.checked_sub_signed(delta)
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// Where the order poller starts. First boot: `now - lookback`. Restart:
/// persisted `updated_at - overlap` with an empty request id so every row
/// at that instant is re-read (`(updated_at, request_id) > ($1, '')`).
pub fn order_start(
    persisted: Option<&Cursor>,
    now: DateTime<Utc>,
    lookback: Duration,
    overlap: Duration,
) -> OrderStart {
    let first_boot = |reason: StartReason| OrderStart {
        cursor: OrderCursor {
            updated_at: rewind(now, lookback),
            request_id: String::new(),
        },
        reason,
    };
    let Some(cursor) = persisted else {
        return first_boot(StartReason::FirstBoot);
    };
    match parse_order_cursor(cursor.value.as_str()) {
        Some(parsed) => OrderStart {
            cursor: OrderCursor {
                updated_at: rewind(parsed.updated_at, overlap),
                request_id: String::new(),
            },
            reason: StartReason::Resumed {
                persisted: cursor.value.to_string(),
            },
        },
        None => first_boot(StartReason::Unparseable {
            persisted: cursor.value.to_string(),
        }),
    }
}

/// `balance_events.id` to resume after (exclusive). First boot: `0` (the
/// whole ledger of the configured internal accounts). Restart: persisted id
/// minus `overlap_rows`, saturating at `0`.
pub fn balance_event_start(persisted: Option<&Cursor>, overlap_rows: i64) -> (i64, StartReason) {
    let Some(cursor) = persisted else {
        return (0, StartReason::FirstBoot);
    };
    match cursor.value.trim().parse::<i64>() {
        Ok(id) => (
            id.saturating_sub(overlap_rows).max(0),
            StartReason::Resumed {
                persisted: cursor.value.to_string(),
            },
        ),
        Err(_) => (
            0,
            StartReason::Unparseable {
                persisted: cursor.value.to_string(),
            },
        ),
    }
}

/// `updated_after` filter for `app_fee_claims`. First boot: `None` (all
/// claims of the internal accounts). Restart: persisted instant minus the
/// overlap, so claims that changed shortly before the shutdown are re-read.
pub fn claim_start(
    persisted: Option<&Cursor>,
    overlap: Duration,
) -> (Option<DateTime<Utc>>, StartReason) {
    let Some(cursor) = persisted else {
        return (None, StartReason::FirstBoot);
    };
    match parse_timestamp_cursor(cursor.value.as_str()) {
        Some(at) => (
            Some(rewind(at, overlap)),
            StartReason::Resumed {
                persisted: cursor.value.to_string(),
            },
        ),
        None => (
            None,
            StartReason::Unparseable {
                persisted: cursor.value.to_string(),
            },
        ),
    }
}

/// Reader cursor to resume activity discovery from. EVM cursors are block
/// numbers and are rewound by `overlap_blocks`; Solana cursors are opaque
/// signatures and are passed through unchanged (the reader's `until`
/// semantics make a rewind impossible — dedup covers re-reads instead).
pub fn activity_start(
    persisted: Option<&Cursor>,
    vm: VmKind,
    overlap_blocks: u64,
) -> (Option<String>, StartReason) {
    let Some(cursor) = persisted else {
        return (None, StartReason::FirstBoot);
    };
    let resumed = StartReason::Resumed {
        persisted: cursor.value.to_string(),
    };
    match vm {
        VmKind::Evm => match cursor.value.trim().parse::<u64>() {
            Ok(block) => (
                Some(block.saturating_sub(overlap_blocks).to_string()),
                resumed,
            ),
            Err(_) => (
                None,
                StartReason::Unparseable {
                    persisted: cursor.value.to_string(),
                },
            ),
        },
        VmKind::Svm => (Some(cursor.value.to_string()), resumed),
    }
}

/// Counts of what a restore put back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub events: usize,
    pub executions: usize,
    pub movements: usize,
    pub orders: usize,
    pub cursors: usize,
}

/// Replay persisted events into a `RelayState` without deriving anything
/// (`RelayState::restore_event`). Pure; used by [`restore_from_repository`].
pub fn restore_events(relay: &mut RelayState, events: Vec<RelayEvent>) -> RestoreReport {
    let count = events.len();
    for event in events {
        relay.restore_event(event);
    }
    RestoreReport {
        events: count,
        executions: relay.executions.len(),
        movements: relay.movements.len(),
        orders: relay.orders.len(),
        cursors: relay.cursors.len(),
    }
}

/// Load every persisted event from the repository and replay it into
/// `state.relay`. The write lock is only taken after the load completed.
pub async fn restore_from_repository(
    repo: &dyn RelayRepository,
    state: &RwLock<State>,
) -> Result<RestoreReport> {
    let events = repo.load_relay_events().await?;
    let mut guard = state.write();
    Ok(restore_events(&mut guard.relay, events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rengine_types::Timestamp;

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, nanos).unwrap()
    }

    fn cursor(name: &str, value: &str) -> Cursor {
        Cursor {
            name: name.into(),
            value: value.into(),
            updated_at: Timestamp::now(),
        }
    }

    #[tokio::test]
    async fn failed_restore_leaves_existing_ledger_untouched() {
        let mut repo = rengine_interfaces::db::MockRelayRepository::new();
        repo.expect_load_relay_events()
            .return_once(|| Box::pin(async { anyhow::bail!("corrupt recovery store") }));
        let mut initial = State::default();
        initial
            .relay
            .cursors
            .insert("sentinel".into(), cursor("sentinel", "keep"));
        let state = RwLock::new(initial.clone());
        assert!(restore_from_repository(&repo, &state).await.is_err());
        assert_eq!(state.read().relay, initial.relay);
    }

    #[test]
    fn order_cursor_round_trips_microseconds_and_request_id() {
        let original = OrderCursor {
            updated_at: at(1_700_000_000, 123_456_000),
            request_id: "0xabc|with|pipes".to_string(),
        };
        let text = format_order_cursor(&original);
        assert_eq!(text, "2023-11-14T22:13:20.123456000Z|0xabc|with|pipes");
        assert_eq!(parse_order_cursor(&text).unwrap(), original);
        assert!(parse_order_cursor("garbage").is_none());
        assert!(parse_order_cursor("not-a-date|req").is_none());
    }

    #[test]
    fn order_start_first_boot_uses_lookback() {
        let now = at(1_700_000_000, 0);
        let start = order_start(
            None,
            now,
            Duration::from_secs(86_400),
            Duration::from_secs(7_200),
        );
        assert_eq!(start.reason, StartReason::FirstBoot);
        assert_eq!(start.cursor.updated_at, at(1_700_000_000 - 86_400, 0));
        assert_eq!(start.cursor.request_id, "");
    }

    #[test]
    fn order_start_rewinds_persisted_cursor_by_overlap() {
        let persisted = cursor(ORDER_CURSOR, "2023-11-14T22:13:20.000000000Z|req-42");
        let start = order_start(
            Some(&persisted),
            at(1_800_000_000, 0),
            Duration::from_secs(86_400),
            Duration::from_secs(7_200),
        );
        assert_eq!(start.cursor.updated_at, at(1_700_000_000 - 7_200, 0));
        assert_eq!(
            start.cursor.request_id, "",
            "request id reset so rows at the rewound instant are re-read"
        );
        assert_eq!(
            start.reason,
            StartReason::Resumed {
                persisted: "2023-11-14T22:13:20.000000000Z|req-42".to_string()
            }
        );
    }

    #[test]
    fn order_start_unparseable_cursor_falls_back_to_lookback_and_says_so() {
        let persisted = cursor(ORDER_CURSOR, "yesterday");
        let start = order_start(
            Some(&persisted),
            at(1_700_000_000, 0),
            Duration::from_secs(3_600),
            Duration::from_secs(60),
        );
        assert_eq!(start.cursor.updated_at, at(1_700_000_000 - 3_600, 0));
        assert_eq!(
            start.reason,
            StartReason::Unparseable {
                persisted: "yesterday".to_string()
            }
        );
    }

    #[test]
    fn balance_event_start_overlaps_rows_and_saturates() {
        assert_eq!(
            balance_event_start(None, 1_000),
            (0, StartReason::FirstBoot)
        );
        let (id, reason) = balance_event_start(Some(&cursor(BALANCE_EVENT_CURSOR, "5000")), 1_000);
        assert_eq!(id, 4_000);
        assert_eq!(
            reason,
            StartReason::Resumed {
                persisted: "5000".to_string()
            }
        );
        let (id, _) = balance_event_start(Some(&cursor(BALANCE_EVENT_CURSOR, "10")), 1_000);
        assert_eq!(id, 0, "never negative");
        let (id, reason) = balance_event_start(Some(&cursor(BALANCE_EVENT_CURSOR, "x")), 1_000);
        assert_eq!(id, 0);
        assert!(matches!(reason, StartReason::Unparseable { .. }));
    }

    #[test]
    fn claim_start_rewinds_timestamp() {
        assert_eq!(
            claim_start(None, Duration::from_secs(60)),
            (None, StartReason::FirstBoot)
        );
        let persisted = cursor(
            CLAIM_CURSOR,
            &format_timestamp_cursor(at(1_700_000_000, 5_000)),
        );
        let (after, reason) = claim_start(Some(&persisted), Duration::from_secs(7_200));
        assert_eq!(after, Some(at(1_700_000_000 - 7_200, 5_000)));
        assert!(matches!(reason, StartReason::Resumed { .. }));
        let (after, reason) = claim_start(Some(&cursor(CLAIM_CURSOR, "?")), Duration::from_secs(1));
        assert_eq!(after, None);
        assert!(matches!(reason, StartReason::Unparseable { .. }));
    }

    #[test]
    fn activity_start_rewinds_evm_blocks_and_keeps_svm_signatures() {
        let evm = cursor("relay:activity:1:0xabc", "20000");
        assert_eq!(
            activity_start(Some(&evm), VmKind::Evm, 256),
            (
                Some("19744".to_string()),
                StartReason::Resumed {
                    persisted: "20000".to_string()
                }
            )
        );
        let low = cursor("relay:activity:1:0xabc", "100");
        assert_eq!(
            activity_start(Some(&low), VmKind::Evm, 256).0,
            Some("0".to_string())
        );
        let sig = "5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW";
        let svm = cursor("relay:activity:792703809:D", sig);
        assert_eq!(
            activity_start(Some(&svm), VmKind::Svm, 256).0,
            Some(sig.to_string())
        );
        assert_eq!(
            activity_start(None, VmKind::Evm, 256),
            (None, StartReason::FirstBoot)
        );
        let bad = cursor("relay:activity:1:0xabc", "latest");
        let (start, reason) = activity_start(Some(&bad), VmKind::Evm, 256);
        assert_eq!(start, None);
        assert!(matches!(reason, StartReason::Unparseable { .. }));
    }

    #[test]
    fn rewind_saturates_at_min_instant() {
        let min = rewind(at(0, 0), Duration::from_secs(u64::MAX));
        assert_eq!(min, DateTime::<Utc>::MIN_UTC);
    }

    #[test]
    fn restore_events_reports_counts() {
        let mut relay = RelayState::default();
        let report = restore_events(
            &mut relay,
            vec![
                RelayEvent::Cursor(cursor(ORDER_CURSOR, "2023-11-14T22:13:20Z|r")),
                RelayEvent::Cursor(cursor(BALANCE_EVENT_CURSOR, "77")),
            ],
        );
        assert_eq!(report.events, 2);
        assert_eq!(report.cursors, 2);
        assert_eq!(relay.cursor(BALANCE_EVENT_CURSOR).unwrap().value, "77");
    }
}
