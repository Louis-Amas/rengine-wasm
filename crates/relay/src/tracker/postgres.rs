use super::{
    cdc::{durable_emit, map_order_actions},
    cursor_action, run_fetch_queue, FetchQueue, TrackerCtx,
};
use crate::{
    kafka::ACK,
    order_source::{HEALTH, MODE},
    postgres::{ObservedOrder, PostgresSource},
};
use anyhow::Result;
use rengine_types::{
    relay::{Cursor, RelayAction},
    Timestamp,
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    time::{interval, MissedTickBehavior},
};

pub(super) async fn run(
    ctx: Arc<TrackerCtx>,
    mut source: PostgresSource,
    mut receipts: watch::Receiver<u64>,
) {
    if let Err(error) = ingest(&ctx, &mut source, &mut receipts).await {
        tracing::error!(%error, "Relay PostgreSQL ingestion stopped");
        ctx.emit(vec![cursor_action(HEALTH, "failed")]);
    }
}

async fn ingest(
    ctx: &Arc<TrackerCtx>,
    source: &mut PostgresSource,
    receipts: &mut watch::Receiver<u64>,
) -> Result<()> {
    let task = rengine_metrics::operational::Task::new("postgres_orders");
    let mut queue = FetchQueue::default();
    queue.seed_from_orders(&ctx.state.read().relay, |c| ctx.chain(c).is_some());
    let mut ticket = ctx
        .cursor(ACK)
        .map(|c| c.value.parse::<u64>())
        .transpose()?
        .unwrap_or(0);
    let mut seen: BTreeMap<String, ObservedOrder> = BTreeMap::new();
    let mut pending = Some(std::mem::take(&mut source.initial));
    let mut polls = interval(source.config.poll_interval);
    polls.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let worker = FetchWorker::start(ctx.clone());
    loop {
        tokio::select! {
            _ = polls.tick() => {
                // A slow query/persist must not make an old snapshot look fresh.
                let historical_replay = pending.is_some();
                let observed_at = if pending.is_some() { source.initial_at } else { Timestamp::now() };
                let snapshot = match pending.take() {
                    Some(initial) => Ok(initial),
                    None => source.snapshot().await,
                };
                let snapshot = match snapshot {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        ctx.emit(vec![cursor_action(HEALTH, "failed")]);
                        tracing::warn!(%error, "Relay PostgreSQL poll failed; retaining window and retrying");
                        continue;
                    }
                };
                let mut actions = vec![cursor_action(MODE, "postgres")];
                let mapping_started = std::time::Instant::now();
                let mut changed = 0u64;
                for (id, row) in &snapshot {
                    if seen.get(id) != Some(row) {
                        changed += 1;
                        let replay = historical_replay || source.replayed.contains(id);
                        if !replay {
                            let updated = row.entries.iter().map(|entry| entry.updated_at).fold(row.order.updated_at, std::cmp::max);
                            rengine_metrics::operational::age_since("relay|postgres|source_timestamp_to_observed", updated);
                        }
                        actions.extend(map_order_actions(ctx, &row.order, &row.entries, &mut queue, replay));
                    }
                }
                rengine_metrics::latencies::record_latency("relay|postgres|map_orders", mapping_started);
                rengine_metrics::counters::add_counter("relay|postgres|changed_orders", changed);
                actions.push(source.window_action()?);
                // Snapshot and recovery boundary become durable before we mark
                // this poll healthy or accept the snapshot as our diff baseline.
                rengine_metrics::observe("relay|postgres|durable_receipt", emit_snapshot(ctx, actions, &mut ticket, receipts)).await?;
                worker.enqueue(std::mem::take(&mut queue));
                // A bounded comparison cache; an eviction causes a safe replay,
                // never omission of an independently changed child entry.
                for (id, row) in snapshot { seen.insert(id, row); }
                while seen.len() > source.config.max_orders {
                    seen.pop_first();
                }
                task.progress();
                rengine_metrics::counters::set_gauge("relay|postgres|last_snapshot_started_unix_ms", chrono::DateTime::<chrono::Utc>::from(observed_at).timestamp_millis().max(0) as u64);
                ctx.emit(vec![RelayAction::SetCursor(Cursor {
                    name: HEALTH.into(), value: if source.caught_up() { "healthy" } else { "catching_up" }.into(), updated_at: observed_at,
                })]);
            }

        }
    }
}

// Pace large bootstraps at the producer, so fast crank frames cannot overflow
// the bounded persistence inbox just by replaying one large source snapshot.
// The PostgreSQL creation window is retained first; restart rereads that window.
// Only after every chunk is durable may ingestion install its diff baseline.
pub(super) async fn emit_snapshot(
    ctx: &TrackerCtx,
    actions: Vec<RelayAction>,
    ticket: &mut u64,
    receipts: &mut watch::Receiver<u64>,
) -> Result<()> {
    if actions.is_empty() {
        return durable_emit(ctx, actions, ticket, receipts).await;
    }
    let mut pending = actions.into_iter();
    loop {
        let chunk: Vec<_> = pending.by_ref().take(2048).collect();
        if chunk.is_empty() {
            break;
        }
        durable_emit(ctx, chunk, ticket, receipts).await?;
    }
    Ok(())
}

// Chain RPC latency must not block PostgreSQL polls or source-health updates.
// The worker owns its fetch queue. Its producer sends batches over MPSC;
// there is no shared queue mutex. Dropping ingestion aborts the worker.
struct FetchWorker {
    inbox: tokio::sync::mpsc::UnboundedSender<FetchQueue>,
    handle: tokio::task::JoinHandle<()>,
}
impl FetchWorker {
    fn start(ctx: Arc<TrackerCtx>) -> Self {
        let (inbox, mut pending) = tokio::sync::mpsc::unbounded_channel::<FetchQueue>();
        let handle = tokio::spawn(async move {
            let task = rengine_metrics::operational::Task::new("transaction_fetcher");
            let mut queue = FetchQueue::default();
            let mut ticks = interval(Duration::from_secs(1));
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                while let Ok(incoming) = pending.try_recv() {
                    for request in incoming.items.into_values() {
                        queue.requeue(request);
                    }
                }
                rengine_metrics::counters::set_gauge(
                    "relay|postgres|fetch_queue",
                    queue.items.len() as u64,
                );
                run_fetch_queue(&ctx, &mut queue).await;
                task.progress();
            }
        });
        Self { inbox, handle }
    }
    fn enqueue(&self, queue: FetchQueue) {
        if self.inbox.send(queue).is_err() {
            tracing::error!("Relay transaction fetch worker stopped");
        }
    }
}
impl Drop for FetchWorker {
    fn drop(&mut self) {
        self.handle.abort();
    }
}
