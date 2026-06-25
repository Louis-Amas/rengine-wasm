use parking_lot::RwLock;
use rengine_types::{PublicTrade, State, VenueBookKey};
use std::{collections::HashMap, sync::Arc};

pub struct WasmStateWrapper {
    pub state: Arc<RwLock<State>>,
    pub logs: Vec<String>,
    /// Aggregated trade flows passed to transformers for this execution cycle.
    /// Behind an `Arc` so the per-tick map is built once and shared (cheap
    /// clone) across every transformer's own store, rather than deep-cloned
    /// into each.
    pub aggregated_trade_flows: Arc<HashMap<VenueBookKey, Vec<PublicTrade>>>,
    /// Borsh encoding of `aggregated_trade_flows`, memoized for the current
    /// execution cycle. The `trade-flow` import is unkeyed, so every
    /// transformer that reads trade flow would otherwise re-serialize the
    /// entire venue-wide map; caching it makes the per-tick cost O(1) encodes
    /// instead of O(transformers). Invalidated whenever the map is set/cleared.
    pub trade_flow_encoded: Option<Vec<u8>>,
}

#[macro_export]
macro_rules! impl_imports_for {
    ($trait_name:ident,$struct_name:ident) => {
        use std::str::FromStr;
        impl $trait_name for $struct_name {
            fn indicator(&mut self, key: String) -> Result<Vec<u8>, String> {
                let state = self.inner.state.read();

                let value = state
                    .indicators
                    .get(key.as_str())
                    .ok_or_else(|| format!("missing indicator {key}"))?;

                borsh::to_vec(value).map_err(|err| err.to_string())
            }

            fn balance(&mut self, key: String) -> Result<Vec<u8>, String> {
                let key =
                    rengine_types::BalanceKey::from_str(&key).map_err(|err| err.to_string())?;

                let state = self.inner.state.read();

                let value = state
                    .balances
                    .get(&key)
                    .ok_or_else(|| format!("missing balance key {key}"))?;

                borsh::to_vec(value).map_err(|err| err.to_string())
            }

            fn book(&mut self, key: String) -> Result<Vec<u8>, String> {
                let venue_key = rengine_types::VenueBookKey::from_str(&key)?;
                let state = self.inner.state.read();

                let book = state
                    .book
                    .get(&venue_key)
                    .ok_or_else(|| format!("missing book for venue {venue_key:?}"))?;

                borsh::to_vec(book).map_err(|err| err.to_string())
            }

            fn orderbook(&mut self, key: String) -> Result<Vec<u8>, String> {
                let venue_key = rengine_types::VenueBookKey::from_str(&key)?;
                let state = self.inner.state.read();

                let book = state
                    .orderbooks
                    .get(&venue_key)
                    .ok_or_else(|| format!("missing orderbook for venue {venue_key:?}"))?;

                borsh::to_vec(book).map_err(|err| err.to_string())
            }

            fn open_orders(&mut self, key: String) -> Result<Vec<u8>, String> {
                let key = rengine_types::BookKey::from_str(&key).map_err(|err| err.to_string())?;
                let state = self.inner.state.read();

                // FIXME: use constant map here
                let empty_venue_orders = std::collections::HashMap::new();
                let orders = state.open_orders.get(&key).unwrap_or(&empty_venue_orders);

                borsh::to_vec(orders).map_err(|err| err.to_string())
            }

            fn perp_positions(&mut self, key: String) -> Result<Vec<u8>, String> {
                let key = rengine_types::BookKey::from_str(&key).map_err(|err| err.to_string())?;

                let state = self.inner.state.read();

                let position = state
                    .positions
                    .get(&key)
                    .ok_or_else(|| format!("missing position key {key}"))?;

                // Whole `PerpPosition` struct goes across the WIT boundary as
                // opaque borsh-encoded bytes — the strategy_api side decodes
                // it as `PerpPosition`. WIT signature itself is unchanged.
                borsh::to_vec(position).map_err(|err| err.to_string())
            }

            fn spot_exposure(&mut self, key: String) -> Result<Vec<u8>, String> {
                // A malformed key is a real error (Err); a key that simply has
                // no recorded exposure yet is *flat*, so return zero rather than
                // an error. Collapsing both into Err forces strategies into an
                // `unwrap_or(0)` that can't tell "flat" from "misconfigured key"
                // — a misconfigured key then reads as 0 forever and can drive a
                // runaway taker loop.
                let key =
                    rengine_types::BalanceKey::from_str(&key).map_err(|err| err.to_string())?;

                let state = self.inner.state.read();

                let value = state.spot_exposures.get(&key).copied().unwrap_or_default();

                borsh::to_vec(&value).map_err(|err| err.to_string())
            }

            fn trade_flow(&mut self) -> Result<Vec<u8>, String> {
                // Return all aggregated trade flows as HashMap<VenueBookKey, Vec<PublicTrade>>.
                // Memoize the encode for the cycle so N transformers don't each
                // re-serialize the whole map.
                if let Some(bytes) = &self.inner.trade_flow_encoded {
                    return Ok(bytes.clone());
                }
                let bytes = borsh::to_vec(self.inner.aggregated_trade_flows.as_ref())
                    .map_err(|err| err.to_string())?;
                self.inner.trade_flow_encoded = Some(bytes.clone());
                Ok(bytes)
            }

            fn trade_flow_by_key(&mut self, key: String) -> Result<Vec<u8>, String> {
                // Serialize only the requested market's tape. A malformed key is
                // an error; a market with no trades this tick is an empty list
                // (normal), not an error.
                let key = rengine_types::VenueBookKey::from_str(&key)?;
                let empty: Vec<rengine_types::PublicTrade> = Vec::new();
                let trades = self
                    .inner
                    .aggregated_trade_flows
                    .get(&key)
                    .unwrap_or(&empty);
                borsh::to_vec(trades).map_err(|err| err.to_string())
            }

            fn market_spec(&mut self, key: String) -> Result<Vec<u8>, String> {
                let key =
                    rengine_types::VenueBookKey::from_str(&key).map_err(|err| err.to_string())?;

                let state = self.inner.state.read();

                let value = state
                    .market_specs
                    .get(&key)
                    .ok_or_else(|| format!("missing market spec for {key}"))?;

                borsh::to_vec(value).map_err(|err| err.to_string())
            }

            fn list_books(&mut self, contains: String) -> Vec<String> {
                // Normalize the needle to slug form (lower-case, whitespace ->
                // hyphen) so callers can pass "bitcoin up or down" and match a
                // "bitcoin-up-or-down-...-up-<hash>" instrument.
                let needle: String = contains
                    .trim()
                    .to_ascii_lowercase()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join("-");

                let state = self.inner.state.read();
                state
                    .book
                    .keys()
                    .map(std::string::ToString::to_string)
                    .filter(|key| needle.is_empty() || key.to_ascii_lowercase().contains(&needle))
                    .collect()
            }

            fn trace(&mut self, value: String) {
                self.inner.logs.push(value);
            }

            fn record_latency(&mut self, key: String, value: u64) {
                rengine_metrics::latencies::record_latency_nanos(key, value);
            }

            fn pending_transactions(&mut self, key: String) -> u32 {
                let state = self.inner.state.read();
                state
                    .pending_transactions
                    .get(key.as_str())
                    .copied()
                    .unwrap_or(0)
            }
        }
    };
}
