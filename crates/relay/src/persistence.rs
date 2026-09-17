//! Ordered, retryable recovery writes. Never acknowledge a later cursor
//! while an earlier batch is missing from the durable store.

use rengine_interfaces::db::RelayRepository;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    relay::{Cursor, RelayAction, RelayEvent},
    Action, Timestamp,
};
use std::{sync::Arc, time::Duration};
use tokio::{sync::mpsc::UnboundedReceiver, time::sleep};

pub async fn persist_batches(
    repository: Arc<dyn RelayRepository>,
    mut batches: UnboundedReceiver<Vec<RelayEvent>>,
    changes: ChangesTx,
) {
    let mut reported_healthy = false;
    while let Some(batch) = batches.recv().await {
        let mut delay = Duration::from_secs(1);
        let mut failed = false;
        loop {
            match repository.upsert_relay_events(batch.clone()).await {
                Ok(()) => {
                    if !reported_healthy {
                        report_health(&changes, "healthy");
                        reported_healthy = true;
                    }
                    break;
                }
                Err(error) => {
                    tracing::error!(?error, ?delay, "relay persistence failed; retaining batch and retrying before later cursors");
                    if !failed {
                        report_health(&changes, "failed");
                        failed = true;
                        reported_healthy = false;
                    }
                    sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            }
        }
    }
}

fn report_health(changes: &ChangesTx, value: &str) {
    send_changes(
        changes,
        vec![Action::Relay(RelayAction::SetCursor(Cursor {
            name: "relay:persistence".into(),
            value: value.into(),
            updated_at: Timestamp::now(),
        }))],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use rengine_interfaces::db::MockRelayRepository;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{sync::mpsc::unbounded_channel, time::timeout};

    #[tokio::test]
    async fn failed_batch_is_retried_before_a_later_cursor() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let mut repo = MockRelayRepository::new();
        repo.expect_upsert_relay_events()
            .times(3)
            .returning(move |events| {
                let call = count.fetch_add(1, Ordering::SeqCst);
                let RelayEvent::Cursor(cursor) = &events[0] else {
                    panic!("expected cursor")
                };
                assert_eq!(
                    cursor.value.as_str(),
                    if call < 2 { "first" } else { "second" }
                );
                Box::pin(async move {
                    if call == 0 {
                        anyhow::bail!("injected write failure");
                    }
                    Ok(())
                })
            });
        let (tx, rx) = unbounded_channel();
        let (changes, mut health) = unbounded_channel();
        for value in ["first", "second"] {
            tx.send(vec![RelayEvent::Cursor(Cursor {
                name: "scan".into(),
                value: value.into(),
                updated_at: Timestamp::now(),
            })])
            .unwrap();
        }
        drop(tx);
        timeout(
            Duration::from_secs(5),
            persist_batches(Arc::new(repo), rx, changes),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        for expected in ["failed", "healthy"] {
            let batch = health.recv().await.unwrap();
            assert!(
                matches!(&batch[0], Action::Relay(RelayAction::SetCursor(c)) if c.value == expected)
            );
        }
    }
}
