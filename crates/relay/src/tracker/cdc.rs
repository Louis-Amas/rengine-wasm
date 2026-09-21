use super::{
    cursor_action, gap_action, orders, run_fetch_queue, FetchQueue, TrackerCtx, CDC_SOURCE,
};
use crate::kafka::{
    decode::{decode, Row},
    KafkaSource, Projection, ACK, HEALTH,
};
use anyhow::{Context, Result};
use rengine_types::{
    relay::{CoverageScope, DiscoverySource, GapKind, RelayAction},
    Timestamp,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    time::{interval, timeout, MissedTickBehavior},
};

pub(super) async fn run(
    ctx: Arc<TrackerCtx>,
    mut source: KafkaSource,
    mut receipts: watch::Receiver<u64>,
) {
    if let Err(error) = ingest(&ctx, &mut source, &mut receipts).await {
        tracing::error!(error = %error, "Relay Kafka ingestion stopped; offsets retained for replay");
        ctx.emit(vec![
            cursor_action(HEALTH, "failed"),
            gap_action(
                CoverageScope::Source(CDC_SOURCE.into()),
                GapKind::Other,
                format!("Kafka ingestion stopped: {error:#}"),
            ),
        ]);
    }
}

pub(super) async fn durable_emit(
    ctx: &TrackerCtx,
    mut actions: Vec<RelayAction>,
    ticket: &mut u64,
    receipts: &mut watch::Receiver<u64>,
) -> Result<()> {
    *ticket += 1;
    actions.push(cursor_action(ACK, ticket.to_string()));
    ctx.emit(actions);
    while *receipts.borrow_and_update() < *ticket {
        receipts
            .changed()
            .await
            .context("Relay persistence receipt channel closed")?;
    }
    Ok(())
}

async fn ingest(
    ctx: &TrackerCtx,
    source: &mut KafkaSource,
    receipts: &mut watch::Receiver<u64>,
) -> Result<()> {
    let mut queue = FetchQueue::default();
    queue.seed_from_orders(&ctx.state.read().relay, |c| ctx.chain(c).is_some());
    // Ticket numbers must differ from the recovered cursor even if the first
    // process died immediately after that cursor was written.
    let mut ticket = ctx
        .cursor(ACK)
        .map(|c| c.value.parse::<u64>())
        .transpose()?
        .unwrap_or(0);
    let mut actions = source.snapshot_actions()?;
    for cached in source.projection.rows.values() {
        actions.extend(map_change(
            ctx,
            decode(&cached.table, &cached.row)?,
            &source.projection,
            &mut queue,
        )?);
    }
    actions.push(cursor_action(crate::order_source::MODE, "kafka"));
    actions.push(cursor_action(HEALTH, "catching_up"));
    durable_emit(ctx, actions, &mut ticket, receipts).await?;
    let mut retries = interval(Duration::from_secs(1));
    retries.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut health = interval(Duration::from_secs(5));
    health.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            record = source.recv() => {
                let record = match record {
                    Ok(record) => record,
                    Err(error) if transient(&error) => {
                        ctx.emit(vec![cursor_action(HEALTH,"failed")]);
                        tracing::warn!(%error,"Kafka disconnected; waiting for reconnect");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    Err(error) => return Err(error.context("Kafka receive failed")),
                };
                let (changed, mut actions) = source.projection.apply(record)?;
                if let Some(row) = changed {
                    actions.extend(map_change(ctx,row,&source.projection,&mut queue)?);
                }
                durable_emit(ctx,actions,&mut ticket,receipts).await?;
            }
            _ = retries.tick() => run_fetch_queue(ctx,&mut queue).await,
            _ = health.tick() => {
                // A bounded broker round trip proves connectivity and progress.
                // Failure expires usable data even if chain RPCs still work.
                match timeout(Duration::from_secs(8),source.caught_up()).await {
                    Ok(Ok(caught_up)) => ctx.emit(vec![cursor_action(HEALTH,if caught_up {"healthy"} else {"catching_up"})]),
                    Ok(Err(error)) if transient(&error) => {
                        ctx.emit(vec![cursor_action(HEALTH,"failed")]);
                        tracing::warn!(%error,"Kafka probe failed; retrying");
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(_) => {
                        ctx.emit(vec![cursor_action(HEALTH,"failed")]);
                        tracing::warn!("Kafka health check timed out; retrying");
                    }
                }
            }
        }
    }
}

pub(super) fn map_change(
    ctx: &TrackerCtx,
    row: Row,
    projection: &Projection,
    queue: &mut FetchQueue,
) -> Result<Vec<RelayAction>> {
    let mut actions = Vec::new();
    match row {
        Row::Order(row) => {
            // Entries are independently keyed/partitioned. Every entry change
            // remaps its parent, even when the parent's timestamp is unchanged.
            let entries = projection
                .rows
                .values()
                .filter(|r| {
                    r.table == "processed_request_entries"
                        && r.row["request_id"].as_str() == Some(&row.request_id)
                })
                .map(|r| match decode(&r.table, &r.row)? {
                    Row::Entry(e) => Ok(e),
                    _ => unreachable!(),
                })
                .collect::<Result<Vec<_>>>()?;
            actions.extend(map_order_actions(ctx, &row, &entries, queue));
        }
        Row::Entry(entry) => {
            if let Some(parent) = projection.rows.values().find(|r| {
                r.table == "processed_requests"
                    && r.row["request_id"].as_str() == Some(&entry.request_id)
            }) {
                actions.extend(map_change(
                    ctx,
                    decode(&parent.table, &parent.row)?,
                    projection,
                    queue,
                )?);
            }
        }
    }
    Ok(actions)
}

pub(super) fn map_order_actions(
    ctx: &TrackerCtx,
    row: &crate::source::OrderRow,
    entries: &[crate::source::OrderEntryRow],
    queue: &mut FetchQueue,
) -> Vec<RelayAction> {
    let mapped = orders::map_order(row, entries, &ctx.config.chain_vms(), Timestamp::now());
    for leg in &mapped.link.legs {
        queue.push(
            leg.execution_id(),
            DiscoverySource::RelayOrder,
            Some(leg.role),
            Some(mapped.link.request_id.clone()),
        );
    }
    let mut actions: Vec<_> = mapped
        .gaps
        .into_iter()
        .map(RelayAction::CoverageGap)
        .collect();
    actions.push(RelayAction::OrderUpserted(mapped.link));
    actions
}

fn transient(error: &anyhow::Error) -> bool {
    use rdkafka::error::{KafkaError, RDKafkaErrorCode as Code};
    matches!(
        error
            .downcast_ref::<KafkaError>()
            .and_then(KafkaError::rdkafka_error_code),
        Some(
            Code::BrokerTransportFailure
                | Code::AllBrokersDown
                | Code::OperationTimedOut
                | Code::RequestTimedOut
                | Code::NetworkException
                | Code::Resolve
                | Code::LeaderNotAvailable
                | Code::NotLeaderForPartition
        )
    )
}
