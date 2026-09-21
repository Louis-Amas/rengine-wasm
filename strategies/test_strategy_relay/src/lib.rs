//! Exercises every `strategy_api::relay` view and reports what it saw as
//! trace lines. Used by `wasm-runtime`'s `wasm_strategy_relay_views` test;
//! it never emits execution requests.

use rengine_types::{
    relay::{ReconciliationStatus, ReconciliationStatusFilter},
    ExecutionRequest, StrategyConfiguration,
};
use strategy_api::{bindings::export, impl_guest_from_plugin, relay, trace, Plugin};

const HOLDING: &str = "1:native|0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2";
const UNKNOWN_HOLDING: &str = "1:native|0x1111111111111111111111111111111111111111";
const EXECUTION: &str = "1|0x00000000000000000000000000000000000000000000000000000000000000aa";
const ORDER: &str = "req-1";
const CURSOR: &str = "relay:test";

struct RelayProbe;

impl Plugin for RelayProbe {
    type Config = ();
    type State = ();

    fn init(_config: &Self::Config) -> StrategyConfiguration {
        StrategyConfiguration {
            triggers_keys: <_>::default(),
            cooldown: None,
        }
    }

    fn execute(
        _config: &Self::Config,
        _state: &mut Self::State,
    ) -> Result<Vec<ExecutionRequest>, String> {
        let summary = relay::summary()?;
        trace!(
            "summary executions={} movements={} orders={} wallets={} assets={} holdings={} gaps={} complete={}",
            summary.executions,
            summary.movements,
            summary.orders,
            summary.tracked_wallets,
            summary.assets,
            summary.holdings.len(),
            summary.coverage_gaps,
            summary.complete
        );

        match relay::balance(HOLDING)? {
            Some(cp) => trace!(
                "balance {HOLDING} = {} at {} pinned={}",
                cp.balance.value(),
                cp.at.number,
                cp.at.pinned
            ),
            None => trace!("balance {HOLDING} = none"),
        }
        match relay::opening_balance(HOLDING)? {
            Some(cp) => trace!(
                "opening {HOLDING} = {} at {}",
                cp.balance.value(),
                cp.at.number
            ),
            None => trace!("opening {HOLDING} = none"),
        }
        trace!(
            "balance {UNKNOWN_HOLDING} = {}",
            relay::balance(UNKNOWN_HOLDING)?.map_or("none", |_| "some")
        );
        trace!(
            "bad key = {}",
            match relay::balance("not-a-key") {
                Ok(_) => "ok".to_string(),
                Err(err) => format!("err {err}"),
            }
        );

        match relay::holding(HOLDING)? {
            Some(h) => trace!(
                "holding {HOLDING} = {} opening={} reconciliation={}",
                h.latest.value(),
                h.opening
                    .map_or("none".to_string(), |a| a.value().to_string()),
                h.reconciliation
                    .map_or("none".to_string(), |r| status_name(&r.status).to_string())
            ),
            None => trace!("holding {HOLDING} = none"),
        }
        trace!(
            "holdings all={} chain1={} chain2={}",
            relay::holdings(None, None)?.len(),
            relay::holdings(Some(1), None)?.len(),
            relay::holdings(Some(2), None)?.len()
        );

        match relay::reconciliation(HOLDING)? {
            Some(r) => trace!(
                "reconciliation {HOLDING} = {} difference={}",
                status_name(&r.status),
                r.difference.value()
            ),
            None => trace!("reconciliation {HOLDING} = none"),
        }
        trace!(
            "reconciliations all={} reconciled={} discrepancy={}",
            relay::reconciliations(None)?.len(),
            relay::reconciliations(Some(ReconciliationStatusFilter::Reconciled))?.len(),
            relay::reconciliations(Some(ReconciliationStatusFilter::Discrepancy))?.len()
        );

        let executions = relay::executions(None, None, 10)?;
        trace!(
            "executions n={} first={} first_movements={}",
            executions.len(),
            executions
                .first()
                .map_or("none".to_string(), |e| e.execution.id.to_string()),
            executions.first().map_or(0, |e| e.movements.len())
        );
        trace!(
            "executions wallet_filtered={}",
            relay::executions(
                Some(1),
                Some("0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2"),
                10
            )?
            .len()
        );
        match relay::execution(EXECUTION)? {
            Some(e) => trace!(
                "execution {EXECUTION} = {:?} movements={}",
                e.execution.status,
                e.movements.len()
            ),
            None => trace!("execution {EXECUTION} = none"),
        }

        match relay::order(ORDER)? {
            Some(o) => trace!(
                "order {ORDER} = {} executions={} missing={}",
                o.order.status,
                o.executions.len(),
                o.legs_without_chain_evidence.len()
            ),
            None => trace!("order {ORDER} = none"),
        }

        trace!("coverage n={}", relay::coverage()?.len());
        match relay::exposure() {
            Ok(view) => trace!(
                "exposure complete={} holdings={} stale={}",
                view.complete,
                view.holdings.len(),
                view.stale_chains.len()
            ),
            Err(err) => trace!("exposure err {err}"),
        }
        match relay::liquidity() {
            Ok(view) => trace!(
                "liquidity complete={} positions={}",
                view.complete,
                view.positions.len()
            ),
            Err(err) => trace!("liquidity err {err}"),
        }

        trace!(
            "internal_balance {HOLDING} = {}",
            relay::internal_balance(HOLDING)?
                .map_or("none".to_string(), |b| b.amount.value().to_string())
        );
        trace!(
            "internal_events {HOLDING} n={}",
            relay::internal_events(HOLDING, 10)?.len()
        );
        trace!("claims n={}", relay::claims()?.len());
        trace!("reservations n={}", relay::reservations()?.len());
        trace!("wallets n={}", relay::wallets()?.len());
        trace!("assets n={}", relay::assets()?.len());
        match relay::cursor(CURSOR)? {
            Some(c) => trace!("cursor {CURSOR} = {}", c.value),
            None => trace!("cursor {CURSOR} = none"),
        }

        Ok(Vec::new())
    }
}

fn status_name(status: &ReconciliationStatus) -> &'static str {
    match status {
        ReconciliationStatus::Reconciled => "reconciled",
        ReconciliationStatus::Discrepancy => "discrepancy",
        ReconciliationStatus::Unverifiable(_) => "unverifiable",
    }
}

impl_guest_from_plugin!(RelayProbe, "test_strategy_relay");

export!(RelayProbe with_types_in strategy_api::bindings);
