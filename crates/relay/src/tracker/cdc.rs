use super::{
    cursor_action, gap_action, ledger, orders, run_fetch_queue, FetchQueue, TrackerCtx, CDC_SOURCE,
};
use crate::kafka::{
    decode::{decode, Row},
    KafkaSource, Projection, ACK, HEALTH,
};
use anyhow::{Context, Result};
use rengine_types::{
    relay::{Address, CoverageScope, DiscoverySource, ExecutionId, GapKind, LegRole, RelayAction},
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

async fn durable_emit(
    ctx: &TrackerCtx,
    mut actions: Vec<RelayAction>,
    ticket: &mut u64,
    receipts: &mut watch::Receiver<u64>,
) -> Result<()> {
    // Validate the whole accounting batch in source order before its offsets
    // can be acknowledged. Bootstrap may contain record + settle together.
    let mut book = ctx.state.read().relay.liquidity.clone();
    for action in &actions {
        if let RelayAction::LiquidityCommand(command) = action {
            book.apply(command.clone())?;
        }
    }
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
    queue.seed_from_claims(&ctx.state.read().relay, |c| ctx.chain(c).is_some());
    // Ticket numbers must differ from the recovered cursor even if the first
    // process died immediately after that cursor was written.
    let mut ticket = ctx
        .cursor(ACK)
        .map(|c| c.value.parse::<u64>())
        .transpose()?
        .unwrap_or(0);
    let currencies = source.projection.currencies()?;
    let mut actions = source.snapshot_actions()?;
    for cached in source.projection.rows.values() {
        actions.extend(map_change(
            ctx,
            decode(&cached.table, &cached.row)?,
            &source.projection,
            &mut queue,
        )?);
    }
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
                    if matches!(row, Row::Currency(_)) {
                        anyhow::ensure!(source.projection.currencies()? == currencies, "asset metadata changed; restart Relay to rebuild the immutable registry");
                    }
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
    let now = Timestamp::now();
    let mut actions = Vec::new();
    match row {
        Row::Liquidity(command) => {
            actions.push(RelayAction::LiquidityCommand(command));
        }
        Row::Order(row) => {
            if ctx.config.kafka.liquidity_operations_topic.is_some() {
                actions.push(RelayAction::LiquidityCommand(
                    rengine_types::relay::liquidity::Command::RequestStatus {
                        request_id: row.request_id.clone(),
                        status: row.status.clone(),
                        updated_at: row.updated_at.into(),
                    },
                ));
            }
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
            let mapped = orders::map_order(&row, &entries, &ctx.config.chain_vms(), now);
            for leg in &mapped.link.legs {
                queue.push(
                    leg.execution_id(),
                    DiscoverySource::RelayOrder,
                    Some(leg.role),
                    Some(mapped.link.request_id.clone()),
                );
            }
            actions.extend(mapped.gaps.into_iter().map(RelayAction::CoverageGap));
            actions.push(RelayAction::OrderUpserted(mapped.link));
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
        Row::Event(row) if tracked_bytes(ctx, &row.wallet, row.chain_id) => {
            actions.push(match ledger::map_balance_event(&row, &ctx.registry, now) {
                Ok(event) => RelayAction::InternalEvents(vec![event]),
                Err(gap) => RelayAction::CoverageGap(*gap),
            });
        }
        Row::Balance(row) if tracked_bytes(ctx, &row.wallet, row.chain_id) => {
            actions.push(match ledger::map_balance(&row, &ctx.registry, now) {
                Ok(balance) => RelayAction::InternalBaselines(vec![balance]),
                Err(gap) => RelayAction::CoverageGap(*gap),
            });
        }
        Row::Claim(row)
            if ctx
                .config
                .internal_accounts
                .iter()
                .any(|a| a.as_str().eq_ignore_ascii_case(&row.wallet))
                && u64::try_from(row.chain_id).is_ok_and(|id| ctx.chain(id).is_some()) =>
        {
            let mapped = ledger::map_claim(&row, &ctx.registry, now);
            actions.extend(mapped.gaps.into_iter().map(RelayAction::CoverageGap));
            if let Some(claim) = mapped.claim {
                if let Some(tx) = &claim.tx {
                    queue.push(
                        ExecutionId {
                            chain_id: claim.asset.chain_id,
                            tx: tx.clone(),
                        },
                        DiscoverySource::RelayClaim,
                        Some(LegRole::ClaimPayout),
                        None,
                    );
                }
                actions.push(RelayAction::ClaimsUpserted(vec![claim]));
            }
        }
        _ => {}
    }
    Ok(actions)
}
fn tracked_bytes(ctx: &TrackerCtx, bytes: &[u8], chain: i64) -> bool {
    u64::try_from(chain)
        .ok()
        .and_then(|id| ctx.chain(id))
        .and_then(|c| Address::from_bytes(c.vm, bytes).ok())
        .is_some_and(|a| ctx.config.internal_accounts.contains(&a))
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
