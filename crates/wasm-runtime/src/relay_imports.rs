//! Host side of the `relay-*` strategy imports.
//!
//! Each function reads `State.relay` under the caller's read guard and
//! returns the borsh encoding the guest (`strategy_api::relay`) decodes.
//! Conventions shared by every import:
//!
//! * a malformed key is `Err` (the strategy is misconfigured);
//! * an unknown key is `Ok(None)` encoded — never a zero, never an error —
//!   so a strategy can tell "not tracked" from "misconfigured";
//! * views that depend on freshness take `now = Timestamp::now()` and
//!   exclude stale chains exactly as the HTTP routes do.
//!
//! This module is `pub` only because `impl_imports_for!` is exported and
//! must reach it through `$crate`; it is not a public API.

use borsh::BorshSerialize;
use rengine_types::{
    relay::{parse_status_filter, parse_wallet_filter, ExecutionId, HoldingKey, RelayState},
    State, Timestamp,
};

fn encode<T: BorshSerialize>(value: &T) -> Result<Vec<u8>, String> {
    borsh::to_vec(value).map_err(|err| err.to_string())
}

fn holding_key(key: &str) -> Result<HoldingKey, String> {
    key.parse()
        .map_err(|err| format!("invalid relay holding key `{key}`: {err}"))
}

fn execution_id(id: &str) -> Result<ExecutionId, String> {
    id.parse()
        .map_err(|err| format!("invalid relay execution id `{id}`: {err}"))
}

fn relay(state: &State) -> &RelayState {
    &state.relay
}

pub fn summary(state: &State) -> Result<Vec<u8>, String> {
    encode(&relay(state).summary_at(Timestamp::now()))
}

pub fn holdings(
    state: &State,
    chain_id: Option<u64>,
    wallet: Option<&str>,
) -> Result<Vec<u8>, String> {
    let wallet = parse_wallet_filter(wallet)?;
    encode(&relay(state).holdings_view(Timestamp::now(), chain_id, wallet.as_ref()))
}

pub fn holding(state: &State, key: &str) -> Result<Vec<u8>, String> {
    let key = holding_key(key)?;
    encode(&relay(state).holding_view(Timestamp::now(), &key))
}

pub fn balance(state: &State, key: &str) -> Result<Vec<u8>, String> {
    let key = holding_key(key)?;
    encode(&relay(state).latest.get(&key))
}

pub fn opening_balance(state: &State, key: &str) -> Result<Vec<u8>, String> {
    let key = holding_key(key)?;
    encode(&relay(state).openings.get(&key))
}

pub fn reconciliation(state: &State, key: &str) -> Result<Vec<u8>, String> {
    let key = holding_key(key)?;
    encode(&relay(state).reconciliations.get(&key))
}

pub fn reconciliations(state: &State, status: Option<&str>) -> Result<Vec<u8>, String> {
    let status = parse_status_filter(status).map_err(|err| err.to_string())?;
    encode(&relay(state).reconciliations_view(Timestamp::now(), status))
}

pub fn executions(
    state: &State,
    chain_id: Option<u64>,
    wallet: Option<&str>,
    limit: u32,
) -> Result<Vec<u8>, String> {
    let wallet = parse_wallet_filter(wallet)?;
    encode(&relay(state).executions_view(chain_id, wallet.as_ref(), limit as usize))
}

pub fn execution(state: &State, id: &str) -> Result<Vec<u8>, String> {
    let id = execution_id(id)?;
    encode(&relay(state).execution_view(&id))
}

pub fn order(state: &State, request_id: &str) -> Result<Vec<u8>, String> {
    encode(&relay(state).order_view(request_id.trim()))
}

pub fn coverage(state: &State) -> Result<Vec<u8>, String> {
    encode(&relay(state).coverage_view())
}

pub fn exposure(state: &State) -> Result<Vec<u8>, String> {
    let view = relay(state)
        .trade_exposure(Timestamp::now())
        .map_err(|err| err.to_string())?;
    encode(&view)
}

pub fn liquidity(state: &State) -> Result<Vec<u8>, String> {
    let view = relay(state)
        .liquidity_exposure(Timestamp::now())
        .map_err(|err| err.to_string())?;
    encode(&view)
}

pub fn internal_balance(state: &State, key: &str) -> Result<Vec<u8>, String> {
    let key = holding_key(key)?;
    encode(&relay(state).internal.baselines.get(&key))
}

pub fn internal_events(state: &State, key: &str, limit: u32) -> Result<Vec<u8>, String> {
    let key = holding_key(key)?;
    encode(&relay(state).internal_events_view(&key, limit as usize))
}

pub fn claims(state: &State) -> Result<Vec<u8>, String> {
    encode(&relay(state).internal.claims.values().collect::<Vec<_>>())
}

pub fn reservations(state: &State) -> Result<Vec<u8>, String> {
    encode(
        &relay(state)
            .internal
            .reservations
            .values()
            .collect::<Vec<_>>(),
    )
}

pub fn wallets(state: &State) -> Result<Vec<u8>, String> {
    encode(&relay(state).wallets.values().collect::<Vec<_>>())
}

pub fn assets(state: &State) -> Result<Vec<u8>, String> {
    encode(&relay(state).assets.values().collect::<Vec<_>>())
}

pub fn cursor(state: &State, name: &str) -> Result<Vec<u8>, String> {
    encode(&relay(state).cursor(name.trim()))
}
