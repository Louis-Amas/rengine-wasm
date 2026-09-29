//! Ordered, retryable recovery writes. Never acknowledge a later cursor
//! while an earlier batch is missing from the durable store.

use rengine_interfaces::db::RelayRepository;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    db::RelayWriteBatch,
    relay::{Cursor, RelayAction, RelayEvent},
    Action, Timestamp,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc::Receiver, oneshot},
    time::sleep,
};

pub enum PersistenceRequest {
    Events(rengine_metrics::queue::Queued<RelayWriteBatch>),
    Barrier(oneshot::Sender<()>),
}
impl From<RelayWriteBatch> for PersistenceRequest {
    fn from(batch: RelayWriteBatch) -> Self {
        let bytes = batch.events.capacity() * std::mem::size_of::<RelayEvent>();
        Self::Events(rengine_metrics::queue::Queued::new(
            "relay_writer",
            batch,
            bytes,
        ))
    }
}

pub async fn persist_batches(
    repository: Arc<dyn RelayRepository>,
    mut batches: Receiver<PersistenceRequest>,
    changes: ChangesTx,
    receipts: Option<tokio::sync::watch::Sender<u64>>,
) {
    let task = rengine_metrics::operational::Task::new("relay_writer");
    let mut reported_healthy = false;
    while let Some(request) = batches.recv().await {
        let first = match request {
            PersistenceRequest::Events(batch) => batch.take("relay|persistence|queue_wait"),
            PersistenceRequest::Barrier(reply) => {
                let _ = reply.send(());
                continue;
            }
        };
        let mut barrier = None;
        let mut count = first.events.len();
        let mut batch = vec![first];
        // At production block rates hundreds of tiny crank batches can arrive
        // during one commit. Amortize transaction/staging overhead without
        // waiting for more work or changing event order. The repository keeps
        // invalidation barriers; receipts still follow the entire commit.
        for _ in 0..63 {
            if count >= 20_000 {
                break;
            }
            match batches.try_recv() {
                Ok(PersistenceRequest::Barrier(reply)) => {
                    barrier = Some(reply);
                    break;
                }
                Ok(PersistenceRequest::Events(next)) => {
                    let next = next.take("relay|persistence|queue_wait");
                    count += next.events.len();
                    batch.push(next);
                }
                Err(_) => break,
            }
        }
        let mut delay = Duration::from_secs(1);
        let mut failed = false;
        loop {
            rengine_metrics::counters::set_gauge(
                "relay|persistence|queued_batches",
                batches.len() as u64,
            );
            rengine_metrics::counters::set_gauge("relay|persistence|batch_events", count as u64);
            match rengine_metrics::observe(
                "relay|persistence|commit",
                repository.commit_relay_batches(batch.clone()),
            )
            .await
            {
                Ok(()) => {
                    task.progress();
                    rengine_metrics::counters::add_counter(
                        "relay|persistence|events_committed",
                        count as u64,
                    );
                    for event in batch.iter().flat_map(|b| &b.events) {
                        if let RelayEvent::Checkpoint(c) = event {
                            rengine_metrics::operational::age_since(
                                format!("relay|{}|observation_to_durable", c.key.chain_id()),
                                c.observed_at.into(),
                            );
                        }
                    }
                    for event in batch.iter().flat_map(|b| &b.events) {
                        if let RelayEvent::Cursor(c) = event {
                            if c.name == crate::kafka::ACK {
                                if let (Some(receipts), Ok(ticket)) =
                                    (&receipts, c.value.parse::<u64>())
                                {
                                    receipts.send_replace(ticket);
                                }
                            }
                        }
                    }
                    if !reported_healthy {
                        report_health(&changes, "healthy");
                        reported_healthy = true;
                    }
                    if let Some(reply) = barrier.take() {
                        let _ = reply.send(());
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
    use tokio::{
        sync::mpsc::{channel, unbounded_channel},
        time::timeout,
    };

    #[tokio::test]
    async fn failed_batch_is_retried_before_a_later_cursor() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let mut repo = MockRelayRepository::new();
        repo.expect_commit_relay_batches()
            .times(2)
            .returning(move |events| {
                let call = count.fetch_add(1, Ordering::SeqCst);
                let RelayEvent::Cursor(cursor) = &events[0].events[0] else {
                    panic!("expected cursor")
                };
                assert_eq!(cursor.value.as_str(), "first");
                assert!(
                    matches!(&events[1].events[0], RelayEvent::Cursor(c) if c.value == "second")
                );
                Box::pin(async move {
                    if call == 0 {
                        anyhow::bail!("injected write failure");
                    }
                    Ok(())
                })
            });
        let (tx, rx) = channel(64);
        let (changes, mut health) = unbounded_channel();
        for value in ["first", "second"] {
            tx.send(PersistenceRequest::from(RelayWriteBatch {
                recorded_at: chrono::Utc::now(),
                events: vec![RelayEvent::Cursor(Cursor {
                    name: "scan".into(),
                    value: value.into(),
                    updated_at: Timestamp::now(),
                })],
            }))
            .await
            .unwrap();
        }
        drop(tx);
        timeout(
            Duration::from_secs(5),
            persist_batches(Arc::new(repo), rx, changes, None),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        for expected in ["failed", "healthy"] {
            let batch = health.recv().await.unwrap();
            assert!(
                matches!(&batch[0], Action::Relay(RelayAction::SetCursor(c)) if c.value == expected)
            );
        }
    }
    #[tokio::test]
    async fn kafka_receipt_waits_for_the_recovery_transaction() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        let (allow, observed) = (gate.clone(), entered.clone());
        let mut repo = MockRelayRepository::new();
        repo.expect_commit_relay_batches()
            .times(1)
            .return_once(move |_| {
                Box::pin(async move {
                    observed.notify_one();
                    allow.notified().await;
                    Ok(())
                })
            });
        let (tx, rx) = channel(64);
        let (changes, _health) = unbounded_channel();
        let (receipts, mut received) = tokio::sync::watch::channel(0_u64);
        tx.send(PersistenceRequest::from(RelayWriteBatch {
            recorded_at: chrono::Utc::now(),
            events: vec![RelayEvent::Cursor(Cursor {
                name: crate::kafka::ACK.into(),
                value: "7".into(),
                updated_at: Timestamp::now(),
            })],
        }))
        .await
        .unwrap();
        let (reply, mut barrier) = oneshot::channel();
        tx.send(PersistenceRequest::Barrier(reply)).await.unwrap();
        drop(tx);
        let worker = tokio::spawn(persist_batches(Arc::new(repo), rx, changes, Some(receipts)));
        timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        assert_eq!(
            *received.borrow(),
            0,
            "must not acknowledge an in-flight write"
        );
        assert!(matches!(
            barrier.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        gate.notify_one();
        timeout(Duration::from_secs(2), received.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*received.borrow(), 7);
        timeout(Duration::from_secs(2), barrier)
            .await
            .unwrap()
            .unwrap();
        worker.await.unwrap();
    }
}
