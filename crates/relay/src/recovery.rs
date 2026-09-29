//! Local ledger recovery and chain activity overlap. Kafka offsets are recovered exactly.
use anyhow::Result;
use rengine_interfaces::db::RelayRepository;
use rengine_types::relay::{ChainId, Cursor, RelayEvent, RelayState, VmKind, WalletAddress};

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
    state: &rengine_types::SharedState,
) -> Result<RestoreReport> {
    let snapshot = repo.load_relay_snapshot().await?;
    anyhow::ensure!(
        snapshot.version == 1,
        "unsupported Relay recovery snapshot version {}",
        snapshot.version
    );
    let events = repo.load_relay_events().await?;
    let mut guard = state.edit();
    guard.relay.recovery = snapshot;
    Ok(restore_events(&mut guard.relay, events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rengine_types::Timestamp;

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
        repo.expect_load_relay_snapshot()
            .return_once(|| Box::pin(async { Ok(Default::default()) }));
        repo.expect_load_relay_events()
            .return_once(|| Box::pin(async { anyhow::bail!("corrupt recovery store") }));
        let mut initial = rengine_types::State::default();
        initial
            .relay
            .cursors
            .insert("sentinel".into(), cursor("sentinel", "keep"));
        let state = rengine_types::SharedState::default();
        state.publish(initial.clone());
        assert!(restore_from_repository(&repo, &state).await.is_err());
        assert_eq!(state.read().relay, initial.relay);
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
    fn restore_events_reports_counts() {
        let mut relay = RelayState::default();
        let report = restore_events(
            &mut relay,
            vec![
                RelayEvent::Cursor(cursor("legacy_orders", "2023-11-14T22:13:20Z|r")),
                RelayEvent::Cursor(cursor("legacy_events", "77")),
            ],
        );
        assert_eq!(report.events, 2);
        assert_eq!(report.cursors, 2);
        assert_eq!(relay.cursor("legacy_events").unwrap().value, "77");
    }
}
