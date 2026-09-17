//! Relay-internal ledger of the configured `internal_accounts`:
//! `balance_events` → [`InternalEvent`], `balances` → [`InternalBalance`],
//! `app_fee_claims` → [`Claim`] (+ the payout execution, fetched on chain).
//!
//! Amounts are `NUMERIC(78,0)` text and become [`Amount`]s only through the
//! registry. An asset the registry cannot convert is reported as a gap and
//! the row is skipped — never recorded as zero. `context` labels alone do
//! not prove semantics, so every classification is `Certainty::Inferred`.

use super::{
    cursor_action, report_start, run_fetch_queue, FetchQueue, TrackerCtx,
    BALANCE_EVENT_SWEEP_LOOKBACK, MAX_PAGES_PER_TICK,
    SQL_SOURCE,
};
use crate::{
    recovery::{self, BALANCE_EVENT_CURSOR, BALANCE_EVENT_ID_OVERLAP, CLAIM_CURSOR},
    source::{BalanceEventRow, BalanceRow, ClaimRow},
};

use rengine_types::{
    relay::{
        Address, Amount, AssetId, AssetRef, AssetRegistry, Certainty, Claim, ClaimStatus,
        ConversionError, CoverageGap, CoverageScope, DiscoverySource, ExecutionId, GapKind,
        HoldingKey, InternalBalance, InternalEvent, LedgerSemantics, LegRole, RawDelta, RawUnits,
        RelayAction, RequestId, RequestIdSource, TxId, VmKind,
    },
    Timestamp,
};
use std::sync::Arc;
use tracing::{debug, info};

/// `balance_events.context` → most plausible meaning. Always paired with
/// `Certainty::Inferred` by the caller.
pub(crate) fn semantics_for(context: &str) -> LedgerSemantics {
    match context {
        "set-pending-amount" => LedgerSemantics::Reservation,
        "unset-pending-amount" | "reset-pending-amount" => LedgerSemantics::Release,
        "pay-fees" => LedgerSemantics::FeeCredit,
        "claim" => LedgerSemantics::Claim,
        "execute-transaction-request" => LedgerSemantics::SponsorDebit,
        "fast-fill-reduce-balance"
        | "fast-fill-increase-balance"
        | "balance-topup"
        | "fixed-rate-accounting"
        | "integrator-fixed-bps-accounting" => LedgerSemantics::Adjustment,
        _ => LedgerSemantics::Unknown,
    }
}

/// Request id of a `balance_events` row: the column when set, else
/// `context_data->>'requestId'` (pending-amount / sponsor flows).
pub(crate) fn request_id_of(
    column: Option<&str>,
    context_data: Option<&str>,
) -> (Option<RequestId>, RequestIdSource) {
    let column = column.map(str::trim).filter(|s| !s.is_empty());
    let context_data = context_data.map(str::trim).filter(|s| !s.is_empty());
    match (column, context_data) {
        (Some(col), Some(ctx)) if col == ctx => (Some(col.into()), RequestIdSource::Both),
        (Some(col), _) => (Some(col.into()), RequestIdSource::Column),
        (None, Some(ctx)) => (Some(ctx.into()), RequestIdSource::ContextData),
        (None, None) => (None, RequestIdSource::None),
    }
}

/// Decode `(chain_id, wallet BYTEA, currency BYTEA)` with the chain's VM.
pub(crate) fn decode_holding(
    chain_id: i64,
    wallet: &[u8],
    currency: &[u8],
    registry: &AssetRegistry,
) -> Result<HoldingKey, String> {
    let chain = u64::try_from(chain_id).map_err(|_| format!("negative chain id {chain_id}"))?;
    let vm = registry
        .vm_of_chain(chain)
        .ok_or_else(|| format!("chain {chain} is not configured (unknown vm)"))?;
    let wallet = Address::from_bytes(vm, wallet).map_err(|e| format!("wallet bytes: {e}"))?;
    let asset =
        AssetRef::from_relay_bytes(vm, currency).map_err(|e| format!("currency bytes: {e}"))?;
    Ok(HoldingKey {
        wallet,
        asset: AssetId {
            chain_id: chain,
            asset,
        },
    })
}

const fn conversion_gap_kind(err: &ConversionError) -> GapKind {
    match err {
        ConversionError::Unsupported { .. } => GapKind::UnsupportedAsset,
        ConversionError::Amount { .. } => GapKind::AccountingError,
    }
}

/// Signed `NUMERIC::text` → exact [`Amount`] at the asset's scale.
fn convert_signed(
    registry: &AssetRegistry,
    asset: &AssetId,
    text: &str,
    column: &str,
) -> Result<Amount, (GapKind, String)> {
    let raw = RawDelta::parse(text)
        .map_err(|e| (GapKind::AccountingError, format!("{column} `{text}`: {e}")))?;
    registry
        .convert_delta(asset, &raw)
        .map_err(|e| (conversion_gap_kind(&e), format!("{column} `{text}`: {e}")))
}

fn skipped_gap(
    scope: CoverageScope,
    kind: GapKind,
    what: &str,
    detail: &str,
    now: Timestamp,
) -> Box<CoverageGap> {
    Box::new(CoverageGap::new(
        scope,
        kind,
        format!("{what}: {detail}; row skipped, amount not recorded"),
        now,
    ))
}

pub(crate) fn map_balance_event(
    row: &BalanceEventRow,
    registry: &AssetRegistry,
    now: Timestamp,
) -> Result<InternalEvent, Box<CoverageGap>> {
    let what = format!("balance_events id {}", row.id);
    let key =
        decode_holding(row.chain_id, &row.wallet, &row.currency, registry).map_err(|detail| {
            skipped_gap(
                CoverageScope::Source(SQL_SOURCE.into()),
                GapKind::Other,
                &what,
                &detail,
                now,
            )
        })?;
    let convert = |text: &str, column: &str| {
        convert_signed(registry, &key.asset, text, column).map_err(|(kind, detail)| {
            skipped_gap(
                CoverageScope::Asset(key.asset.clone()),
                kind,
                &what,
                &detail,
                now,
            )
        })
    };
    let delta = convert(&row.delta, "delta")?;
    let balance_after = convert(&row.balance_after, "balance_after")?;
    let (request_id, request_id_source) =
        request_id_of(row.request_id.as_deref(), row.context_request_id.as_deref());
    Ok(InternalEvent {
        id: row.id,
        key,
        delta,
        balance_after,
        context: row.context.as_str().into(),
        request_id,
        request_id_source,
        created_at: row.created_at.into(),
        semantics: semantics_for(&row.context),
        certainty: Certainty::Inferred,
    })
}

pub(crate) fn map_balance(
    row: &BalanceRow,
    registry: &AssetRegistry,
    now: Timestamp,
) -> Result<InternalBalance, Box<CoverageGap>> {
    let what = format!(
        "balances row chain {} wallet 0x{}",
        row.chain_id,
        hex_lower(&row.wallet)
    );
    let key =
        decode_holding(row.chain_id, &row.wallet, &row.currency, registry).map_err(|detail| {
            skipped_gap(
                CoverageScope::Source(SQL_SOURCE.into()),
                GapKind::Other,
                &what,
                &detail,
                now,
            )
        })?;
    let amount =
        convert_signed(registry, &key.asset, &row.amount, "amount").map_err(|(kind, detail)| {
            skipped_gap(
                CoverageScope::Asset(key.asset.clone()),
                kind,
                &what,
                &detail,
                now,
            )
        })?;
    Ok(InternalBalance {
        key,
        amount,
        read_at: now,
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MappedClaim {
    pub(crate) claim: Option<Claim>,
    pub(crate) gaps: Vec<CoverageGap>,
}

/// `app_fee_claims` stores lowercased EVM **text** addresses (EVM-only
/// assumption at the source), so decoding uses `Address::evm` and a claim
/// row on a chain configured as SVM is reported, not decoded.
pub(crate) fn map_claim(row: &ClaimRow, registry: &AssetRegistry, now: Timestamp) -> MappedClaim {
    let what = format!("app_fee_claims {}", row.claim_id);
    let mut gaps = Vec::new();
    let source_gap = |detail: String| {
        *skipped_gap(
            CoverageScope::Source(SQL_SOURCE.into()),
            GapKind::Other,
            &what,
            &detail,
            now,
        )
    };

    let Ok(chain_id) = u64::try_from(row.chain_id) else {
        gaps.push(source_gap(format!("negative chain id {}", row.chain_id)));
        return MappedClaim { claim: None, gaps };
    };
    if registry.vm_of_chain(chain_id) == Some(VmKind::Svm) {
        gaps.push(source_gap(format!(
            "chain {chain_id} is svm but app_fee_claims addresses are lowercased evm text"
        )));
        return MappedClaim { claim: None, gaps };
    }
    let decoded = (|| -> Result<(Address, Address, AssetId, Amount), String> {
        let wallet =
            Address::evm(&row.wallet).map_err(|e| format!("wallet `{}`: {e}", row.wallet))?;
        let recipient = Address::evm(&row.recipient)
            .map_err(|e| format!("recipient `{}`: {e}", row.recipient))?;
        let asset = AssetRef::from_relay_text(VmKind::Evm, &row.currency)
            .map_err(|e| format!("currency `{}`: {e}", row.currency))?;
        let asset = AssetId { chain_id, asset };
        let raw =
            RawUnits::parse(&row.amount).map_err(|e| format!("amount `{}`: {e}", row.amount))?;
        let amount = registry
            .convert(&asset, &raw)
            .map_err(|e| format!("amount `{}`: {e}", row.amount))?;
        Ok((wallet, recipient, asset, amount))
    })();
    let (wallet, recipient, asset, amount) = match decoded {
        Ok(parts) => parts,
        Err(detail) => {
            gaps.push(source_gap(detail));
            return MappedClaim { claim: None, gaps };
        }
    };

    let tx = match row
        .tx_hash
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        Some(hash) => match TxId::evm(hash) {
            Ok(tx) => Some(tx),
            Err(err) => {
                gaps.push(CoverageGap::new(
                    CoverageScope::Source(SQL_SOURCE.into()),
                    GapKind::Other,
                    format!("{what}: unparseable payout tx hash `{hash}`: {err}; claim kept without payout link"),
                    now,
                ));
                None
            }
        },
        None => None,
    };

    MappedClaim {
        claim: Some(Claim {
            claim_id: row.claim_id.as_str().into(),
            wallet,
            recipient,
            asset,
            amount,
            tx,
            status: ClaimStatus::parse(&row.status),
            created_at: row.created_at.into(),
            source_updated_at: row.updated_at.into(),
            payout_execution: None,
        }),
        gaps,
    }
}

/// Polls the internal ledger tables for the configured internal accounts.
pub(crate) struct LedgerPoller {
    ctx: Arc<TrackerCtx>,
    after_id: i64,
    sweep_after_id: i64,
    sweep_end: Option<i64>,
    wallet_bytes: Vec<Vec<u8>>,
    evm_wallets: Vec<String>,
    queue: FetchQueue,
}

impl LedgerPoller {
    pub(crate) fn new(ctx: Arc<TrackerCtx>) -> Self {
        let wallet_bytes = ctx
            .config
            .internal_accounts
            .iter()
            .map(Address::to_bytes)
            .collect();
        let evm_wallets = ctx
            .config
            .internal_accounts
            .iter()
            .filter(|address| address.vm() == VmKind::Evm)
            .map(|address| address.as_str().to_string())
            .collect();
        let (after_id, reason) = recovery::balance_event_start(
            ctx.cursor(BALANCE_EVENT_CURSOR).as_ref(),
            BALANCE_EVENT_ID_OVERLAP,
        );
        report_start(&ctx, BALANCE_EVENT_CURSOR, &reason);
        // Claims are persisted before their payout is fetched: restored
        // claims with a tx but no observed payout are fetched again.
        let mut queue = FetchQueue::default();
        let seeded =
            queue.seed_from_claims(&ctx.state.read().relay, |chain| ctx.chain(chain).is_some());
        if seeded > 0 {
            info!(
                seeded,
                "relay claim payouts without chain evidence re-queued from restored state"
            );
        }
        Self {
            ctx,
            sweep_after_id: sweep_start(after_id),
            after_id,
            sweep_end: None,
            wallet_bytes,
            evm_wallets,
            queue,
        }
    }

    #[cfg(test)]
    pub(crate) const fn after_id(&self) -> i64 {
        self.after_id
    }

    #[cfg(test)]
    pub(crate) const fn queue(&self) -> &FetchQueue {
        &self.queue
    }

    fn reset_sweep(&mut self) {
        self.sweep_after_id = sweep_start(self.after_id);
        self.sweep_end = None;
    }

    pub(crate) async fn tick(&mut self) {
        self.poll_balance_events(false).await;
        self.poll_balance_events(true).await;
        self.poll_balances().await;
        self.poll_claims().await;
        let ctx = self.ctx.clone();
        run_fetch_queue(&ctx, &mut self.queue).await;
    }

    fn sql_gap(&self, detail: String) {
        self.ctx.gap(
            CoverageScope::Source(SQL_SOURCE.into()),
            GapKind::RpcError,
            detail,
        );
    }

    async fn poll_balance_events(&mut self, sweep: bool) {
        let ctx = self.ctx.clone();
        let page_size = ctx.page_size();
        // A separate sweep, one page per tick over the last
        // `BALANCE_EVENT_SWEEP_LOOKBACK` ids, catches commits behind the
        // high-water ID, including ones older than the restart overlap.
        if sweep && self.sweep_end.is_none() {
            self.sweep_end = Some(self.after_id);
        }
        for _ in 0..if sweep { 1 } else { MAX_PAGES_PER_TICK } {
            let after = if sweep {
                self.sweep_after_id
            } else {
                self.after_id
            };
            let rows = match ctx
                .source
                .balance_events_after(after, &self.wallet_bytes, ctx.config.sql_page_size)
                .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    self.sql_gap(format!("balance_events_after failed: {err:#}"));
                    return;
                }
            };
            let Some(last_id) = rows.last().map(|row| row.id) else {
                if sweep {
                    self.reset_sweep();
                }
                break;
            };
            let now = Timestamp::now();
            let mut events = Vec::with_capacity(rows.len());
            let mut actions = Vec::new();
            for row in &rows {
                match map_balance_event(row, &ctx.registry, now) {
                    Ok(event) => events.push(event),
                    Err(gap) => actions.push(RelayAction::CoverageGap(*gap)),
                }
            }
            debug!(
                rows = rows.len(),
                mapped = events.len(),
                last_id,
                "relay balance_events page"
            );
            if !events.is_empty() {
                actions.push(RelayAction::InternalEvents(events));
            }
            if !sweep {
                actions.push(cursor_action(BALANCE_EVENT_CURSOR, last_id.to_string()));
            }
            ctx.emit(actions);
            if sweep {
                self.sweep_after_id = last_id;
                if self.sweep_end.is_some_and(|end| last_id >= end) || rows.len() < page_size {
                    self.reset_sweep();
                }
            } else {
                self.after_id = last_id;
            }
            if rows.len() < page_size {
                break;
            }
        }
    }

    async fn poll_balances(&self) {
        let ctx = &self.ctx;
        let rows = match ctx.source.balances_for(&self.wallet_bytes).await {
            Ok(rows) => rows,
            Err(err) => {
                self.sql_gap(format!("balances_for failed: {err:#}"));
                return;
            }
        };
        let now = Timestamp::now();
        let mut baselines = Vec::with_capacity(rows.len());
        let mut actions = Vec::new();
        for row in &rows {
            match map_balance(row, &ctx.registry, now) {
                Ok(baseline) => baselines.push(baseline),
                Err(gap) => actions.push(RelayAction::CoverageGap(*gap)),
            }
        }
        if !baselines.is_empty() {
            actions.push(RelayAction::InternalBaselines(baselines));
        }
        ctx.emit(actions);
    }

    async fn poll_claims(&mut self) {
        if self.evm_wallets.is_empty() {
            return;
        }
        let ctx = self.ctx.clone();
        let rows = match ctx
            .source
            // The source returns all matching claims in one query anyway.
            // Read the full configured account set so late commits and equal
            // timestamps cannot fall permanently behind a timestamp cursor.
            .app_fee_claims_for(&self.evm_wallets, None)
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                self.sql_gap(format!("app_fee_claims_for failed: {err:#}"));
                return;
            }
        };
        if rows.is_empty() {
            return;
        }
        let now = Timestamp::now();
        let newest = rows.iter().map(|row| row.updated_at).max();
        let mut claims = Vec::with_capacity(rows.len());
        let mut actions = Vec::new();
        for row in &rows {
            let mapped = map_claim(row, &ctx.registry, now);
            actions.extend(mapped.gaps.into_iter().map(RelayAction::CoverageGap));
            if let Some(claim) = mapped.claim {
                if let Some(tx) = &claim.tx {
                    let id = ExecutionId {
                        chain_id: claim.asset.chain_id,
                        tx: tx.clone(),
                    };
                    let already_linked = ctx
                        .state
                        .read()
                        .relay
                        .internal
                        .claims
                        .get(&claim.claim_id)
                        .is_some_and(|known| known.payout_execution.is_some());
                    if !already_linked {
                        self.queue.push(
                            id,
                            DiscoverySource::RelayClaim,
                            Some(LegRole::ClaimPayout),
                            None,
                        );
                    }
                }
                claims.push(claim);
            }
        }
        if !claims.is_empty() {
            actions.push(RelayAction::ClaimsUpserted(claims));
        }
        if let Some(newest) = newest {
            // Informational only (last claim update seen): claims are always
            // re-read in full, so nothing resumes from this cursor.
            actions.push(cursor_action(
                CLAIM_CURSOR,
                recovery::format_timestamp_cursor(newest),
            ));
        }
        ctx.emit(actions);
    }
}

/// Where a balance-event sweep begins: [`BALANCE_EVENT_SWEEP_LOOKBACK`] ids
/// behind the normal cursor (exclusive lower bound, never negative).
fn sweep_start(after_id: i64) -> i64 {
    (after_id - BALANCE_EVENT_SWEEP_LOOKBACK).max(0)
}
