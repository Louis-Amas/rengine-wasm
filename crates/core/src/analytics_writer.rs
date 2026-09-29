//! Ordered background analytics writes; the crank only performs try_send.
use rengine_interfaces::db::AnalyticRepository;
use rengine_types::db::Record;
use std::sync::Arc;
use tokio::sync::mpsc::Receiver;

pub(crate) async fn run(
    repository: Arc<dyn AnalyticRepository>,
    mut rx: Receiver<rengine_metrics::queue::Queued<Vec<Record>>>,
) {
    let task = rengine_metrics::operational::Task::new("analytics_writer");
    while let Some(records) = rx.recv().await {
        let mut records = records.take("analytics|writer|queue_wait");
        // Absorb startup and block bursts in one local commit. Keep FIFO order
        // and a bounded amount of work without waiting for more input.
        for _ in 0..63 {
            if records.len() >= 20_000 {
                break;
            }
            match rx.try_recv() {
                Ok(next) => records.extend(next.take("analytics|writer|queue_wait")),
                Err(_) => break,
            }
        }
        rengine_metrics::counters::set_gauge("analytics|writer|queued_batches", rx.len() as u64);
        let count = records.len();
        if let Err(error) =
            rengine_metrics::observe("analytics|writer|commit", repository.batch_insert(records))
                .await
        {
            tracing::error!(?error, "background analytics writer failed");
            break;
        }
        task.progress();
        rengine_metrics::counters::add_counter("analytics|writer|rows_committed", count as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rengine_interfaces::db::MockAnalyticRepository;
    use rengine_types::db::IndicatorDb;

    #[tokio::test]
    async fn startup_bursts_are_coalesced_in_order() {
        let mut repository = MockAnalyticRepository::new();
        repository
            .expect_batch_insert()
            .times(1)
            .return_once(|records| {
                assert_eq!(records.len(), 64);
                for (n, record) in records.into_iter().enumerate() {
                    let Record::Indicator(record) = record else {
                        panic!("expected indicator")
                    };
                    assert_eq!(record.key.as_str(), format!("item-{n}"));
                }
                Box::pin(async { Ok(()) })
            });
        let (tx, rx) = tokio::sync::mpsc::channel(512);
        for n in 0..64 {
            tx.try_send(rengine_metrics::queue::Queued::new(
                "analytics_writer",
                vec![Record::Indicator(IndicatorDb {
                    set_at: chrono::Utc::now(),
                    key: format!("item-{n}").into(),
                    value: Default::default(),
                })],
                0,
            ))
            .unwrap();
        }
        drop(tx);
        run(Arc::new(repository), rx).await;
    }
}
