//! Trade-only exposure and expiring public balance views. Expiry never deletes evidence.

use super::{
    Amount, AssetId, ChainId, Cursor, ExecutionStatus, Finality, HoldingKey, LegRole, MovementKind,
    RelayState,
};
use crate::Timestamp;
use anyhow::{ensure, Context, Result};
use borsh::{BorshDeserialize, BorshSerialize};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const EXPOSURE_RESET_CURSOR: &str = "relay:exposure_reset";

/// Installed from validated configuration at every boot, never inferred from persisted data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainBalancePolicy {
    pub ttl_ms: u64,
    pub holdings: BTreeSet<HoldingKey>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct ExposureReset {
    pub at: Timestamp,
    /// Inclusive chain boundaries: only executions in later blocks count.
    pub through_blocks: BTreeMap<ChainId, u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, BorshSerialize, BorshDeserialize)]
pub struct TradeExposure {
    pub key: HoldingKey,
    pub net: Amount,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, BorshSerialize, BorshDeserialize)]
pub struct AssetExposure {
    pub asset: AssetId,
    pub net: Amount,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, BorshSerialize, BorshDeserialize)]
pub struct ExposureView {
    pub reset: Option<ExposureReset>,
    pub holdings: Vec<TradeExposure>,
    pub assets: Vec<AssetExposure>,
    pub stale_chains: Vec<ChainId>,
    /// False if any configured chain is excluded. A partial sum is never a complete total.
    pub complete: bool,
    pub expires_at: Option<Timestamp>,
}

/// Target inspection includes the last snapshot for diagnosis even when it is stale.
#[derive(Clone, Debug, Serialize)]
pub struct TargetsView {
    pub enabled: bool,
    pub fresh: bool,
    pub scale_decimals: u8,
    pub last_poll_succeeded: bool,
    pub last_poll_at: Option<Timestamp>,
    pub snapshot: Option<super::liquidity::TargetSnapshot>,
    pub unresolved: Vec<super::liquidity::UnresolvedTarget>,
    pub complete: bool,
}

impl RelayState {
    pub fn targets_view(&self, now: Timestamp) -> TargetsView {
        let health = self.cursors.get("relay:targets:health");
        let succeeded = health.is_some_and(|cursor| cursor.value == "healthy");
        let fresh = succeeded
            && self
                .liquidity_targets
                .as_ref()
                .is_some_and(|snapshot| snapshot.observed_at <= now && now < snapshot.expires_at);
        TargetsView {
            enabled: health.is_some(),
            fresh,
            scale_decimals: 18,
            last_poll_succeeded: succeeded,
            last_poll_at: health.map(|cursor| cursor.updated_at),
            snapshot: self.liquidity_targets.clone(),
            unresolved: self.unresolved_targets.clone(),
            complete: fresh && self.unresolved_targets.is_empty(),
        }
    }

    pub fn liquidity_exposure(&self, now: Timestamp) -> Result<super::liquidity::Exposure> {
        ensure!(
            self.liquidity_error.is_none(),
            "liquidity accounting error: {:?}",
            self.liquidity_error
        );
        let configured = self
            .cursors
            .get("relay:liquidity:source")
            .is_some_and(|c| c.value != "disabled");
        let healthy =
            configured && self.order_source_health().is_some() && self.source_is_fresh(now);
        let targets = self.liquidity_targets.as_ref().filter(|_| {
            self.cursors
                .get("relay:targets:health")
                .is_none_or(|c| c.value == "healthy")
        });
        let mut view = self.liquidity.exposure(targets, now, healthy)?;
        if !self.unresolved_targets.is_empty() {
            view.complete = false;
            view.caveats.push(format!(
                "{} configured targets have unresolved units",
                self.unresolved_targets.len()
            ));
        }
        let missing = self
            .orders
            .values()
            .filter(|o| {
                matches!(o.status.as_str(), "success" | "fallback")
                    && !self.liquidity.by_source.contains_key(o.request_id.as_str())
            })
            .count() as u64
            + self.recovery.missing_liquidity_orders;
        if missing > 0 {
            view.complete = false;
            view.caveats.push(format!(
                "{missing} successful/fallback requests have no canonical accounting operation"
            ));
        }
        Ok(view)
    }
    fn order_source_health(&self) -> Option<&super::Cursor> {
        self.cursors
            .get("relay:source:health")
            .or_else(|| self.cursors.get("relay:kafka:health"))
    }

    /// Order source health gates usable totals when ingestion is enabled.
    /// Legacy/offline states without a stream cursor retain chain-only checks.
    pub fn source_is_fresh(&self, now: Timestamp) -> bool {
        self.order_source_health().is_none_or(|cursor| {
            let age = DateTime::<Utc>::from(now)
                .signed_duration_since(DateTime::<Utc>::from(cursor.updated_at))
                .num_milliseconds();
            cursor.value == "healthy" && (0..15_000).contains(&age)
        })
    }

    pub fn chain_is_fresh(&self, chain_id: ChainId, now: Timestamp) -> bool {
        if !self.tracking_only && !self.source_is_fresh(now) {
            return false;
        }
        let Some(policy) = self.balance_policies.get(&chain_id) else {
            return false;
        };
        let now = DateTime::<Utc>::from(now);
        !policy.holdings.is_empty()
            && policy.holdings.iter().all(|key| {
                self.latest.get(key).is_some_and(|cp| {
                    let age = now.signed_duration_since(DateTime::<Utc>::from(cp.observed_at));
                    cp.at.pinned
                        && age.num_milliseconds() >= 0
                        && (age.num_milliseconds() as u64) < policy.ttl_ms
                })
            })
    }

    pub fn stale_chains(&self, now: Timestamp) -> Vec<ChainId> {
        self.balance_policies
            .keys()
            .copied()
            .filter(|chain| !self.chain_is_fresh(*chain, now))
            .collect()
    }

    /// Earliest expiry in the currently usable view, for downstream caches.
    pub fn balances_expire_at(&self, now: Timestamp) -> Option<Timestamp> {
        self.balance_policies
            .iter()
            .filter(|(chain, _)| self.chain_is_fresh(**chain, now))
            .flat_map(|(_, policy)| {
                policy.holdings.iter().filter_map(|key| {
                    let cp = self.latest.get(key)?;
                    DateTime::<Utc>::from(cp.observed_at)
                        .checked_add_signed(chrono::TimeDelta::milliseconds(
                            i64::try_from(policy.ttl_ms).ok()?,
                        ))
                        .map(Timestamp::from)
                })
            })
            .chain(self.order_source_health().and_then(|cursor| {
                DateTime::<Utc>::from(cursor.updated_at)
                    .checked_add_signed(chrono::TimeDelta::seconds(15))
                    .map(Timestamp::from)
            }))
            .min()
    }

    pub fn exposure_reset(&self) -> Result<Option<ExposureReset>> {
        self.cursor(EXPOSURE_RESET_CURSOR)
            .map(|cursor| {
                serde_json::from_str(cursor.value.as_str())
                    .context("invalid persisted exposure reset")
            })
            .transpose()
    }

    /// Freeze one boundary per chain. Readers can later deliver old trades safely:
    /// a trade's inclusion block, not its arrival time, decides whether it counts.
    pub fn prepare_exposure_reset(&self, now: Timestamp) -> Result<Cursor> {
        ensure!(
            !self.balance_policies.is_empty(),
            "Relay tracking is not configured"
        );
        ensure!(
            self.stale_chains(now).is_empty(),
            "cannot reset exposure while a chain is stale or missing balances"
        );
        let mut through_blocks = BTreeMap::new();
        for (chain, policy) in &self.balance_policies {
            let checkpoint = policy
                .holdings
                .iter()
                .filter_map(|key| self.latest.get(key))
                .map(|cp| cp.at.number)
                .max()
                .context("missing reset checkpoint")?;
            let latest_execution = self
                .executions
                .values()
                .filter(|e| e.id.chain_id == *chain && e.finality != Finality::Reorged)
                .map(|e| e.block)
                .max()
                .unwrap_or(0);
            through_blocks.insert(*chain, checkpoint.max(latest_execution));
        }
        Ok(Cursor {
            name: EXPOSURE_RESET_CURSOR.into(),
            value: serde_json::to_string(&ExposureReset {
                at: now,
                through_blocks,
            })?
            .into(),
            updated_at: now,
        })
    }

    /// Sum canonical, successful Relay trade movements once per movement ID.
    /// Opening inventory, unlinked treasury transfers, gas and claims are excluded.
    pub fn trade_exposure(&self, now: Timestamp) -> Result<ExposureView> {
        ensure!(
            self.cursor(super::compaction::COMPACTION_ERROR).is_none(),
            "compacted recovery boundary was crossed; archived replay required"
        );
        let reset = self.exposure_reset()?;
        let fresh: BTreeSet<_> = self
            .balance_policies
            .keys()
            .copied()
            .filter(|chain| self.chain_is_fresh(*chain, now))
            .collect();
        let mut totals = BTreeMap::<HoldingKey, Amount>::new();
        for carry in &self.recovery.holdings {
            if fresh.contains(&carry.key.chain_id()) {
                let amount = self.carried_trade_flow(carry, &reset)?;
                if carry.has_trade_flow && reset == self.recovery.exposure_reset {
                    add(&mut totals, carry.key.clone(), amount)?;
                }
            }
        }
        let mut fees_removed = BTreeSet::new();
        for movement in self.movements.values() {
            let Some(execution) = self.executions.get(&movement.id.execution) else {
                continue;
            };
            if execution.status != ExecutionStatus::Success
                || execution.finality == Finality::Reorged
                || execution.order_refs.is_empty()
                || !execution.roles.iter().any(|role| {
                    matches!(
                        role,
                        LegRole::Deposit | LegRole::Fill | LegRole::Refund | LegRole::Execute
                    )
                })
                || movement.kind != MovementKind::Transfer
                || !fresh.contains(&execution.id.chain_id)
            {
                continue;
            }
            if reset
                .as_ref()
                .and_then(|r| r.through_blocks.get(&execution.id.chain_id))
                .is_some_and(|block| execution.block <= *block)
            {
                continue;
            }
            let key = movement.holding();
            let mut delta = movement.delta;
            // Solana native pre/post diffs already contain gas. Undo that debit
            // once, while leaving the persisted movement and balance reconciliation intact.
            if execution.fee_included_in_movements {
                if let Some(fee) = &execution.fee {
                    if fee.payer == key.wallet
                        && fee.asset == key.asset
                        && fees_removed.insert(execution.id.clone())
                    {
                        delta = delta.checked_add(&fee.amount)?;
                    }
                }
            }
            add(&mut totals, key, delta)?;
        }
        let mut assets = BTreeMap::new();
        for (key, net) in &totals {
            add(&mut assets, key.asset.clone(), *net)?;
        }
        let stale_chains = self.stale_chains(now);
        Ok(ExposureView {
            complete: !self.balance_policies.is_empty() && stale_chains.is_empty(),
            expires_at: self.balances_expire_at(now),
            reset,
            stale_chains,
            holdings: totals
                .into_iter()
                .map(|(key, net)| TradeExposure { key, net })
                .collect(),
            assets: assets
                .into_iter()
                .map(|(asset, net)| AssetExposure { asset, net })
                .collect(),
        })
    }
}

fn add<K: Ord>(totals: &mut BTreeMap<K, Amount>, key: K, delta: Amount) -> Result<()> {
    let total = totals.entry(key).or_insert(Amount::zero(delta.decimals())?);
    *total = total.checked_add(&delta)?;
    Ok(())
}

#[cfg(test)]
mod target_poll_tests {
    use super::*;
    use crate::relay::{
        liquidity::{Target, TargetSnapshot},
        RelayAction,
    };

    fn ts(seconds: i64) -> Timestamp {
        DateTime::from_timestamp(seconds, 0).unwrap().into()
    }

    fn snapshot(seconds: i64, amount: &str) -> super::super::liquidity::TargetPollSnapshot {
        TargetSnapshot {
            observed_at: ts(seconds),
            expires_at: ts(seconds + 90),
            targets: vec![Target {
                asset: "usdc".into(),
                chain_id: Some(1),
                amount: amount.into(),
                source: "chains.metadata.balanceConfiguration".into(),
            }],
        }
        .into()
    }

    #[test]
    fn target_polls_replace_and_remove_values_without_persistence_events() {
        let mut state = RelayState::default();
        assert!(!state.targets_view(ts(100)).enabled);
        for (time, amount) in [(100, "100"), (130, "200")] {
            let events = state.apply(
                RelayAction::RefreshTargets(Some(snapshot(time, amount))),
                ts(time),
            );
            assert!(
                events.is_empty(),
                "no target or cursor rows may reach either database"
            );
            let view = state.targets_view(ts(time));
            assert!(view.enabled && view.fresh && view.last_poll_succeeded);
            assert_eq!(view.snapshot.unwrap().targets[0].amount, amount);
        }
        let mut empty = snapshot(160, "0");
        empty.snapshot.targets.clear();
        assert!(state
            .apply(RelayAction::RefreshTargets(Some(empty)), ts(160))
            .is_empty());
        let view = state.targets_view(ts(160));
        assert!(view.fresh);
        assert!(
            view.snapshot.unwrap().targets.is_empty(),
            "deleted targets must disappear"
        );
    }

    #[test]
    fn failed_expired_and_out_of_order_polls_do_not_present_fresh_targets() {
        let mut state = RelayState::default();
        state.apply(
            RelayAction::RefreshTargets(Some(snapshot(100, "100"))),
            ts(100),
        );
        assert!(
            !state.targets_view(ts(190)).fresh,
            "expiry is enforced without another poll"
        );
        assert!(state
            .apply(RelayAction::RefreshTargets(None), ts(140))
            .is_empty());
        let failed = state.targets_view(ts(140));
        assert!(!failed.fresh && !failed.last_poll_succeeded);
        assert_eq!(
            failed.snapshot.unwrap().targets[0].amount,
            "100",
            "retain last value for diagnosis"
        );
        state.apply(
            RelayAction::RefreshTargets(Some(snapshot(150, "200"))),
            ts(150),
        );
        assert!(state.targets_view(ts(151)).fresh);
        state.apply(
            RelayAction::RefreshTargets(Some(snapshot(110, "old"))),
            ts(151),
        );
        assert!(
            !state.targets_view(ts(151)).fresh,
            "invalid amounts fail closed"
        );
        state.apply(
            RelayAction::RefreshTargets(Some(snapshot(160, "300"))),
            ts(160),
        );
        state.apply(
            RelayAction::RefreshTargets(Some(snapshot(120, "100"))),
            ts(161),
        );
        assert_eq!(
            state.targets_view(ts(161)).snapshot.unwrap().targets[0].amount,
            "300"
        );
    }
}
