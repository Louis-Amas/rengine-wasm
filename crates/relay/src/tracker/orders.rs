//! `processed_requests` + `processed_request_entries` → [`OrderLink`] legs
//! and the executions to verify on chain.
//!
//! Leg roles (only legs on a tracked chain are kept):
//!
//! * `inTxs[]` → `Deposit`, or `Execute` when the indexed entry for that
//!   transaction says `execute`;
//! * `outTxs[]` → `Fill`; `Refund` when `metadata.refundLeg` is set or the
//!   row status is `failure` / `fallback` and this is the last out tx (the
//!   canonical Relay refund rule — there is no refund table);
//! * any tx with `status == "failure"`, `fill_data.failedTxHash` → `FailedAttempt`;
//! * `manualRefundReview.solverRefundTxHash` → `Refund` on `refundChainId`
//!   (falling back to the origin chain);
//! * indexed entries not referenced by `fill_data` → role from their `kind`.
//!
//! Hashes are parsed with the chain's VM convention (`TxId::parse`); a hash
//! that does not parse is skipped **and** reported as an `Order` gap, as is
//! every `inTxs` / `outTxs` element the SQL layer could not decode
//! (`OrderRow::malformed_tx_refs`), so an order with an undecodable leg is
//! visibly incomplete. A request id is never treated as a transaction
//! locator.

use super::{
    cursor_action, report_start, run_fetch_queue, FetchQueue, TrackerCtx, MAX_PAGES_PER_TICK,
    ORDER_SWEEP_LOOKBACK, SQL_SOURCE,
};
use chrono::Utc;
use crate::{
    recovery::{self, ORDER_CURSOR},
    source::{OrderCursor, OrderEntryRow, OrderRow},
};
use rengine_types::{
    relay::{
        Address, ChainId, CoverageGap, CoverageScope, DiscoverySource, ExecutionStatus, GapKind,
        LegRole, OrderLeg, OrderLink, RelayAction, TxId, VmKind,
    },
    Timestamp,
};
use std::{collections::BTreeMap, sync::Arc};
use tracing::{debug, info};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MappedOrder {
    pub(crate) link: OrderLink,
    pub(crate) gaps: Vec<CoverageGap>,
}

/// A transaction referenced twice keeps the most specific role.
const fn role_rank(role: LegRole) -> u8 {
    match role {
        LegRole::FailedAttempt => 5,
        LegRole::Refund => 4,
        LegRole::Execute => 3,
        LegRole::Fill | LegRole::Deposit => 2,
        LegRole::ClaimPayout => 1,
        LegRole::Unlinked => 0,
    }
}

/// `AnalyticsTx.status` → execution status (`Unknown` until the chain says).
pub(crate) fn tx_status(text: Option<&str>) -> ExecutionStatus {
    match text {
        Some("success") => ExecutionStatus::Success,
        Some("failure") => ExecutionStatus::Failed,
        _ => ExecutionStatus::Unknown,
    }
}

/// `processed_request_entries.kind` → role. There is no `refund` kind.
pub(crate) fn entry_role(kind: &str) -> Option<LegRole> {
    match kind {
        "deposit" => Some(LegRole::Deposit),
        "fill" => Some(LegRole::Fill),
        "execute" => Some(LegRole::Execute),
        _ => None,
    }
}

pub(crate) fn to_chain_id(raw: Option<i64>) -> Option<ChainId> {
    raw.and_then(|c| u64::try_from(c).ok())
}

/// Parse an address text with the VM of `chain` when that chain is tracked;
/// otherwise infer from the canonical text shape. Informational fields only,
/// so a failure yields `None` rather than a gap.
pub(crate) fn parse_address(
    chain: Option<i64>,
    text: Option<&str>,
    chain_vms: &BTreeMap<ChainId, VmKind>,
) -> Option<Address> {
    let text = text?.trim();
    if text.is_empty() {
        return None;
    }
    match to_chain_id(chain).and_then(|c| chain_vms.get(&c)) {
        Some(vm) => Address::parse(*vm, text).ok(),
        None => Address::infer(text).ok(),
    }
}

struct ParsedEntry {
    chain_id: ChainId,
    tx: TxId,
    kind: String,
    block: Option<u64>,
}

struct LegBuilder<'a> {
    request_id: &'a str,
    chain_vms: &'a BTreeMap<ChainId, VmKind>,
    now: Timestamp,
    legs: Vec<OrderLeg>,
    gaps: Vec<CoverageGap>,
}

impl<'a> LegBuilder<'a> {
    const fn new(
        request_id: &'a str,
        chain_vms: &'a BTreeMap<ChainId, VmKind>,
        now: Timestamp,
    ) -> Self {
        Self {
            request_id,
            chain_vms,
            now,
            legs: Vec::new(),
            gaps: Vec::new(),
        }
    }

    fn order_gap(&mut self, detail: String) {
        self.gaps.push(CoverageGap::new(
            CoverageScope::Order(self.request_id.into()),
            GapKind::Other,
            detail,
            self.now,
        ));
    }

    /// `(chain, tx)` for a tracked chain. Untracked chains are skipped
    /// silently (they are not ours to verify); unparseable hashes are a gap.
    fn locate(&mut self, chain_id: i64, hash: &str) -> Option<(ChainId, TxId)> {
        let chain = to_chain_id(Some(chain_id))?;
        let vm = *self.chain_vms.get(&chain)?;
        match TxId::parse(vm, hash) {
            Ok(tx) => Some((chain, tx)),
            Err(err) => {
                self.order_gap(format!(
                    "unparseable {vm} tx hash `{hash}` on chain {chain}: {err}; leg skipped"
                ));
                None
            }
        }
    }

    fn push(
        &mut self,
        chain_id: i64,
        hash: &str,
        role: LegRole,
        status: ExecutionStatus,
        block: Option<u64>,
    ) {
        if let Some((chain, tx)) = self.locate(chain_id, hash) {
            self.push_located(chain, tx, role, status, block);
        }
    }

    fn push_located(
        &mut self,
        chain_id: ChainId,
        tx: TxId,
        role: LegRole,
        status: ExecutionStatus,
        block: Option<u64>,
    ) {
        if let Some(existing) = self
            .legs
            .iter_mut()
            .find(|leg| leg.chain_id == chain_id && leg.tx == tx)
        {
            if role_rank(role) > role_rank(existing.role) {
                existing.role = role;
            }
            if existing.status == ExecutionStatus::Unknown {
                existing.status = status;
            }
            existing.block = existing.block.or(block);
            return;
        }
        self.legs.push(OrderLeg {
            role,
            chain_id,
            tx,
            block,
            status,
        });
    }
}

/// Reduce one `processed_requests` row (+ its indexed entries) to an
/// [`OrderLink`]. Pure; see the module docs for the leg rules.
pub(crate) fn map_order(
    row: &OrderRow,
    entries: &[OrderEntryRow],
    chain_vms: &BTreeMap<ChainId, VmKind>,
    now: Timestamp,
) -> MappedOrder {
    let mut builder = LegBuilder::new(&row.request_id, chain_vms, now);

    let parsed_entries: Vec<ParsedEntry> = entries
        .iter()
        .filter(|entry| entry.request_id == row.request_id)
        .filter_map(|entry| {
            builder
                .locate(entry.chain_id, &entry.transaction_id)
                .map(|(chain_id, tx)| ParsedEntry {
                    chain_id,
                    tx,
                    kind: entry.kind.clone(),
                    block: u64::try_from(entry.block).ok(),
                })
        })
        .collect();
    let entry_for = |chain_id: ChainId, tx: &TxId| {
        parsed_entries
            .iter()
            .find(|entry| entry.chain_id == chain_id && &entry.tx == tx)
    };

    let row_failed = matches!(row.status.as_str(), "failure" | "fallback");

    for tx in &row.in_txs {
        let Some((chain_id, tx_id)) = builder.locate(tx.chain_id, &tx.hash) else {
            continue;
        };
        let entry = entry_for(chain_id, &tx_id);
        let status = tx_status(tx.status.as_deref());
        let role = if status == ExecutionStatus::Failed {
            LegRole::FailedAttempt
        } else if entry.is_some_and(|e| e.kind == "execute") {
            LegRole::Execute
        } else {
            LegRole::Deposit
        };
        builder.push_located(chain_id, tx_id, role, status, entry.and_then(|e| e.block));
    }

    let last_out = row.out_txs.len().checked_sub(1);
    for (index, tx) in row.out_txs.iter().enumerate() {
        let Some((chain_id, tx_id)) = builder.locate(tx.chain_id, &tx.hash) else {
            continue;
        };
        let status = tx_status(tx.status.as_deref());
        let role = if status == ExecutionStatus::Failed {
            LegRole::FailedAttempt
        } else if tx.refund_leg || (row_failed && Some(index) == last_out) {
            LegRole::Refund
        } else {
            LegRole::Fill
        };
        let block = entry_for(chain_id, &tx_id).and_then(|e| e.block);
        builder.push_located(chain_id, tx_id, role, status, block);
    }

    if let Some(hash) = row
        .failed_tx_hash
        .as_deref()
        .filter(|h| !h.trim().is_empty())
    {
        match row.destination_chain_id {
            Some(chain) => builder.push(
                chain,
                hash,
                LegRole::FailedAttempt,
                ExecutionStatus::Failed,
                row.failed_tx_block.and_then(|b| u64::try_from(b).ok()),
            ),
            None => builder.order_gap(format!(
                "failedTxHash `{hash}` without destination chain id; leg skipped"
            )),
        }
    }

    if let Some(hash) = row
        .manual_refund_tx_hash
        .as_deref()
        .filter(|h| !h.trim().is_empty())
    {
        match row.refund_chain_id.or(row.origin_chain_id) {
            Some(chain) => {
                builder.push(chain, hash, LegRole::Refund, ExecutionStatus::Unknown, None)
            }
            None => builder.order_gap(format!(
                "solverRefundTxHash `{hash}` without refund/origin chain id; leg skipped"
            )),
        }
    }

    for entry in &parsed_entries {
        match entry_role(&entry.kind) {
            Some(role) => builder.push_located(
                entry.chain_id,
                entry.tx.clone(),
                role,
                ExecutionStatus::Unknown,
                entry.block,
            ),
            None => builder.order_gap(format!(
                "entry kind `{}` for tx {} on chain {} not understood; leg skipped",
                entry.kind, entry.tx, entry.chain_id
            )),
        }
    }

    // Elements of `fill_data.inTxs/outTxs` the SQL layer could not decode:
    // there may be a leg here that nothing above could see.
    for malformed in &row.malformed_tx_refs {
        builder.order_gap(format!(
            "undecodable fill_data tx ref ({malformed}); leg skipped"
        ));
    }

    let link = OrderLink {
        request_id: row.request_id.as_str().into(),
        status: row.status.as_str().into(),
        origin_chain_id: to_chain_id(row.origin_chain_id),
        destination_chain_id: to_chain_id(row.destination_chain_id),
        user: parse_address(row.origin_chain_id, row.user.as_deref(), chain_vms),
        recipient: parse_address(
            row.destination_chain_id,
            row.recipient.as_deref(),
            chain_vms,
        ),
        sponsor: parse_address(row.origin_chain_id, row.sponsor.as_deref(), chain_vms),
        legs: builder.legs,
        fail_reason: row.fail_reason.as_deref().map(Into::into),
        source_updated_at: row.updated_at.into(),
    };
    MappedOrder {
        link,
        gaps: builder.gaps,
    }
}

/// Keyset-paged poll of `processed_requests`.
pub(crate) struct OrderPoller {
    ctx: Arc<TrackerCtx>,
    cursor: OrderCursor,
    sweep_cursor: OrderCursor,
    sweep_end: Option<OrderCursor>,
    chain_ids: Vec<i64>,
    chain_vms: BTreeMap<ChainId, VmKind>,
    queue: FetchQueue,
}

impl OrderPoller {
    pub(crate) fn new(ctx: Arc<TrackerCtx>) -> Self {
        let persisted = ctx.cursor(ORDER_CURSOR);
        let start = recovery::order_start(
            persisted.as_ref(),
            Utc::now(),
            ctx.config.order_lookback,
            ctx.config.recovery_overlap,
        );
        report_start(&ctx, ORDER_CURSOR, &start.reason);
        let chain_vms = ctx.config.chain_vms();
        // The cursor is persisted per page before the legs are fetched:
        // whatever the restored state links but does not hold as `Final`
        // is fetched again.
        let mut queue = FetchQueue::default();
        let seeded = queue.seed_from_orders(&ctx.state.read().relay, |chain| {
            chain_vms.contains_key(&chain)
        });
        if seeded > 0 {
            info!(
                seeded,
                "relay order legs without final chain evidence re-queued from restored state"
            );
        }
        Self {
            chain_ids: ctx.config.chain_ids(),
            chain_vms,
            ctx,
            sweep_cursor: sweep_start(&start.cursor),
            cursor: start.cursor,
            sweep_end: None,
            queue,
        }
    }

    #[cfg(test)]
    pub(crate) const fn cursor(&self) -> &OrderCursor {
        &self.cursor
    }

    #[cfg(test)]
    pub(crate) const fn queue(&self) -> &FetchQueue {
        &self.queue
    }

    pub(crate) async fn tick(&mut self) {
        if self.poll_orders(false).await {
            self.poll_orders(true).await;
        }
        let ctx = self.ctx.clone();
        run_fetch_queue(&ctx, &mut self.queue).await;
    }

    async fn poll_orders(&mut self, sweep: bool) -> bool {
        let ctx = self.ctx.clone();
        let page_size = ctx.page_size();
        if sweep && self.sweep_end.is_none() {
            self.sweep_end = Some(self.cursor.clone());
        }
        for _ in 0..if sweep { 1 } else { MAX_PAGES_PER_TICK } {
            let cursor = if sweep {
                &self.sweep_cursor
            } else {
                &self.cursor
            };
            let rows = match ctx
                .source
                .orders_updated_since(cursor, &self.chain_ids, ctx.config.sql_page_size)
                .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    ctx.gap(
                        CoverageScope::Source(SQL_SOURCE.into()),
                        GapKind::RpcError,
                        format!("orders_updated_since failed: {err:#}"),
                    );
                    return false;
                }
            };
            let Some(last) = rows.last() else {
                if sweep {
                    self.reset_sweep();
                }
                break;
            };
            let next_cursor = OrderCursor {
                updated_at: last.updated_at,
                request_id: last.request_id.clone(),
            };
            let ids: Vec<String> = rows.iter().map(|r| r.request_id.clone()).collect();
            let entries = match ctx.source.order_entries(&ids).await {
                Ok(entries) => entries,
                Err(err) => {
                    ctx.gap(
                        CoverageScope::Source(SQL_SOURCE.into()),
                        GapKind::RpcError,
                        format!("order_entries failed: {err:#}"),
                    );
                    return false;
                }
            };

            let now = Timestamp::now();
            let mut actions = Vec::with_capacity(rows.len() + 1);
            for row in &rows {
                let mapped = map_order(row, &entries, &self.chain_vms, now);
                actions.extend(mapped.gaps.into_iter().map(RelayAction::CoverageGap));
                let relay = ctx.state.read();
                for leg in &mapped.link.legs {
                    // The sweep is after rows the cursor missed; legs the
                    // state already holds (final or being verified by the
                    // finality poller) are not fetched again for it.
                    if sweep && relay.relay.executions.contains_key(&leg.execution_id()) {
                        continue;
                    }
                    self.queue.push(
                        leg.execution_id(),
                        DiscoverySource::RelayOrder,
                        Some(leg.role),
                        Some(mapped.link.request_id.clone()),
                    );
                }
                let unchanged = relay.relay.orders.get(&mapped.link.request_id) == Some(&mapped.link);
                drop(relay);
                if !unchanged {
                    actions.push(RelayAction::OrderUpserted(mapped.link));
                }
            }
            if !sweep {
                actions.push(cursor_action(
                    ORDER_CURSOR,
                    recovery::format_order_cursor(&next_cursor),
                ));
            }
            debug!(
                rows = rows.len(),
                cursor = %recovery::format_order_cursor(&next_cursor),
                queued = self.queue.len(),
                "relay orders page"
            );
            ctx.emit(actions);
            if sweep {
                let completed = self
                    .sweep_end
                    .as_ref()
                    .is_some_and(|end| &next_cursor >= end);
                self.sweep_cursor = next_cursor;
                if completed || rows.len() < page_size {
                    self.reset_sweep();
                }
            } else {
                self.cursor = next_cursor;
            }
            if rows.len() < page_size {
                break;
            }
        }
        true
    }

    fn reset_sweep(&mut self) {
        self.sweep_cursor = sweep_start(&self.cursor);
        self.sweep_end = None;
    }
}

/// Where a history sweep begins: [`ORDER_SWEEP_LOOKBACK`] behind the normal
/// cursor, from the first request id at that instant.
fn sweep_start(cursor: &OrderCursor) -> OrderCursor {
    OrderCursor {
        updated_at: recovery::rewind(cursor.updated_at, ORDER_SWEEP_LOOKBACK),
        request_id: String::new(),
    }
}
