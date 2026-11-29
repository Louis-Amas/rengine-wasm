use parking_lot::RwLock;
use rengine_types::{PublicTrade, State, VenueBookKey};
use std::{collections::HashMap, sync::Arc};

pub struct WasmStateWrapper {
    pub state: Arc<RwLock<State>>,
    pub logs: Vec<String>,


    pub aggregated_trade_flows: Arc<HashMap<VenueBookKey, Vec<PublicTrade>>>,


    pub trade_flow_encoded: Option<Vec<u8>>,
}

pub(crate) fn borsh_encode_sized<T: borsh::BorshSerialize>(
    value: &T,
    capacity: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(capacity);
    borsh::BorshSerialize::serialize(value, &mut buf).map_err(|err| err.to_string())?;
    Ok(buf)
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

                $crate::types::borsh_encode_sized(value, 16)
            }

            fn balance(&mut self, key: String) -> Result<Vec<u8>, String> {
                let key =
                    rengine_types::BalanceKey::from_str(&key).map_err(|err| err.to_string())?;

                let state = self.inner.state.read();

                let value = state
                    .balances
                    .get(&key)
                    .ok_or_else(|| format!("missing balance key {key}"))?;

                $crate::types::borsh_encode_sized(value, 16)
            }

            fn book(&mut self, key: String) -> Result<Vec<u8>, String> {
                let venue_key = rengine_types::VenueBookKey::from_str(&key)?;
                let state = self.inner.state.read();

                let book = state
                    .book
                    .get(&venue_key)
                    .ok_or_else(|| format!("missing book for venue {venue_key:?}"))?;

                $crate::types::borsh_encode_sized(book, 64)
            }

            fn orderbook(&mut self, key: String) -> Result<Vec<u8>, String> {
                let venue_key = rengine_types::VenueBookKey::from_str(&key)?;
                let state = self.inner.state.read();

                let book = state
                    .orderbooks
                    .get(&venue_key)
                    .ok_or_else(|| format!("missing orderbook for venue {venue_key:?}"))?;

                $crate::types::borsh_encode_sized(book, 1024)
            }

            fn open_orders(&mut self, key: String) -> Result<Vec<u8>, String> {
                let key = rengine_types::BookKey::from_str(&key).map_err(|err| err.to_string())?;
                let state = self.inner.state.read();


                let empty_venue_orders = std::collections::HashMap::new();
                let orders = state.open_orders.get(&key).unwrap_or(&empty_venue_orders);

                $crate::types::borsh_encode_sized(orders, 256)
            }

            fn perp_positions(&mut self, key: String) -> Result<Vec<u8>, String> {
                let key = rengine_types::BookKey::from_str(&key).map_err(|err| err.to_string())?;

                let state = self.inner.state.read();

                let position = state
                    .positions
                    .get(&key)
                    .ok_or_else(|| format!("missing position key {key}"))?;


                $crate::types::borsh_encode_sized(position, 64)
            }

            fn spot_exposure(&mut self, key: String) -> Result<Vec<u8>, String> {


                let key =
                    rengine_types::BalanceKey::from_str(&key).map_err(|err| err.to_string())?;

                let state = self.inner.state.read();

                let value = state.spot_exposures.get(&key).copied().unwrap_or_default();

                $crate::types::borsh_encode_sized(&value, 16)
            }

            fn trade_flow(&mut self) -> Result<Vec<u8>, String> {


                if let Some(bytes) = &self.inner.trade_flow_encoded {
                    return Ok(bytes.clone());
                }
                let bytes = borsh::to_vec(self.inner.aggregated_trade_flows.as_ref())
                    .map_err(|err| err.to_string())?;
                self.inner.trade_flow_encoded = Some(bytes.clone());
                Ok(bytes)
            }

            fn trade_flow_by_key(&mut self, key: String) -> Result<Vec<u8>, String> {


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
