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
    ctx: &TrackerCtx,
    source: &mut PostgresSource,
    receipts: &mut watch::Receiver<u64>,
) -> Result<()> {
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
    let mut retries = interval(Duration::from_secs(1));
    retries.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = polls.tick() => {
                // A slow query/persist must not make an old snapshot look fresh.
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
                let mut actions = vec![source.window_action()?, cursor_action(MODE, "postgres")];
                for (id, row) in &snapshot {
                    if seen.get(id) != Some(row) {
                        actions.extend(map_order_actions(ctx, &row.order, &row.entries, &mut queue));
                    }
                }
                // Snapshot and recovery boundary become durable before we mark
                // this poll healthy or accept the snapshot as our diff baseline.
                durable_emit(ctx, actions, &mut ticket, receipts).await?;
                seen = snapshot;
                ctx.emit(vec![RelayAction::SetCursor(Cursor {
                    name: HEALTH.into(), value: "healthy".into(), updated_at: observed_at,
                })]);
            }
            _ = retries.tick() => run_fetch_queue(ctx, &mut queue).await,
        }
    }
}
