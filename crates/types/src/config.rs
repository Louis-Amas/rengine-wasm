use crate::{
    keys::{Instrument, Symbol, Venue},
    primitive::MarketType,
    state::StateUpdateKey,
};
use anyhow::{anyhow, Result};
use arc_swap::ArcSwap;
use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

mod option_duration_serde {
    //! Serde adapter for `Option<Duration>` round-tripping via humantime
    //! strings (`"2s"`, `"5m"`), so polling-interval TOML stays readable.
    //! Inlined here because `rengine-types` can't depend on `rengine-utils`
    //! (cycle via `rengine-metrics`).
    use super::{DeError, Deserialize, Deserializer, Duration, Serializer};

    pub(super) fn serialize<S>(
        duration: &Option<Duration>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match duration {
            Some(d) => {
                let s = humantime::format_duration(*d).to_string();
                serializer.serialize_some(&s)
            }
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s: Option<String> = Option::deserialize(deserializer)?;
        s.map(|s| humantime::parse_duration(&s).map_err(DeError::custom))
            .transpose()
    }
}

/// Market specification containing contract size, precision, and trading limits.
/// This information is fetched from exchange APIs and can be used by strategies
/// to properly size orders and format prices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketSpec {
    /// The symbol this spec applies to
    pub symbol: Symbol,
    /// Number of decimal places for size/quantity
    pub size_decimals: u32,
    /// Minimum order size
    pub min_size: Decimal,
    /// Size increment (tick size for quantity)
    pub size_increment: Decimal,
    /// Number of decimal places for price
    pub price_decimals: u32,
    /// Minimum price
    pub min_price: Decimal,
    /// Price increment (tick size for price)
    pub price_increment: Decimal,
    /// Contract size (for perp markets, typically 1.0)
    pub contract_size: Decimal,
    /// Market type (spot or perp)
    pub market_type: MarketType,
    /// Maximum leverage (for perp markets)
    pub max_leverage: Option<u32>,
    /// Minimum notional value (price * size)
    pub min_notional: Option<Decimal>,
}

impl MarketSpec {
    /// Create a new `MarketSpec` with the given parameters
    pub fn new(
        symbol: Symbol,
        size_decimals: u32,
        price_decimals: u32,
        market_type: MarketType,
    ) -> Self {
        let size_increment = Decimal::new(1, size_decimals);
        let price_increment = Decimal::new(1, price_decimals);

        Self {
            symbol,
            size_decimals,
            min_size: size_increment,
            size_increment,
            price_decimals,
            min_price: price_increment,
            price_increment,
            contract_size: Decimal::ONE,
            market_type,
            max_leverage: None,
            min_notional: None,
        }
    }

    /// Round a size value to the correct precision for this market
    pub fn round_size(&self, size: Decimal) -> Decimal {
        size.round_dp(self.size_decimals)
    }

    /// Round a price value to the correct precision for this market
    pub fn round_price(&self, price: Decimal) -> Decimal {
        price.round_dp(self.price_decimals)
    }

    /// Round size down to the nearest valid increment
    pub fn floor_size(&self, size: Decimal) -> Decimal {
        (size / self.size_increment).floor() * self.size_increment
    }

    /// Round price down to the nearest valid increment
    pub fn floor_price(&self, price: Decimal) -> Decimal {
        (price / self.price_increment).floor() * self.price_increment
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstrumentDetails {
    pub base: Symbol,
    pub quote: Symbol,
    pub market_type: MarketType,
}

impl InstrumentDetails {
    pub fn key(&self) -> Instrument {
        format!("{}/{}-{}", self.base, self.quote, self.market_type).into()
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MappingInner {
    #[serde(default)]
    instrument_mapping: HashMap<Venue, HashMap<Instrument, InstrumentDetails>>,
    #[serde(default)]
    token_mapping: HashMap<Venue, HashMap<Symbol, Symbol>>,

    #[serde(skip)] // not in config files; derived at runtime
    reverse_instrument_mapping: HashMap<Venue, HashMap<Instrument, Instrument>>,
}

impl MappingInner {
    pub fn build_reverse_mapping(
        instrument_mapping: &HashMap<Venue, HashMap<Instrument, InstrumentDetails>>,
    ) -> HashMap<Venue, HashMap<Instrument, Instrument>> {
        let mut rev = HashMap::new();

        for (venue, instruments) in instrument_mapping {
            let mut inner = HashMap::new();
            for (instrument, details) in instruments {
                inner.insert(details.key(), instrument.clone());
            }
            rev.insert(venue.clone(), inner);
        }

        rev
    }

    /// True if neither the instrument nor the token map has any entry for
    /// `venue`. Used by the config loader to decide whether to discover
    /// defaults from the exchange.
    pub fn is_empty_for(&self, venue: &Venue) -> bool {
        let has_inst = self
            .instrument_mapping
            .get(venue)
            .is_some_and(|m| !m.is_empty());
        let has_tok = self.token_mapping.get(venue).is_some_and(|m| !m.is_empty());
        !has_inst && !has_tok
    }

    /// Merge `other` into `self`. Entries already present in `self` win —
    /// this lets user-provided overrides sit on top of exchange-discovered
    /// defaults.
    pub fn merge(&mut self, other: Self) {
        for (venue, instruments) in other.instrument_mapping {
            let entry = self.instrument_mapping.entry(venue).or_default();
            for (key, details) in instruments {
                entry.entry(key).or_insert(details);
            }
        }
        for (venue, tokens) in other.token_mapping {
            let entry = self.token_mapping.entry(venue).or_default();
            for (key, value) in tokens {
                entry.entry(key).or_insert(value);
            }
        }
        self.reverse_instrument_mapping = Self::build_reverse_mapping(&self.instrument_mapping);
    }

    /// For every `(base, quote)` pair referenced by an instrument on `venue`,
    /// add identity and uppercase→lower-form token aliases that aren't
    /// already present. This covers the common exchange pattern where
    /// balances come back as `USDC` while the rest of rengine carries
    /// `usdc`.
    pub fn backfill_token_aliases(&mut self) {
        let instruments = self.instrument_mapping.clone();
        for (venue, mapping) in instruments {
            let slot = self.token_mapping.entry(venue).or_default();
            for details in mapping.values() {
                for symbol in [&details.base, &details.quote] {
                    slot.entry(symbol.clone()).or_insert_with(|| symbol.clone());
                    let upper = Symbol::from(symbol.to_uppercase().as_str());
                    if &upper != symbol {
                        slot.entry(upper).or_insert_with(|| symbol.clone());
                    }
                }
            }
        }
    }

    pub const fn instrument_mapping(
        &self,
    ) -> &HashMap<Venue, HashMap<Instrument, InstrumentDetails>> {
        &self.instrument_mapping
    }

    pub const fn token_mapping(&self) -> &HashMap<Venue, HashMap<Symbol, Symbol>> {
        &self.token_mapping
    }

    /// Build an instrument+token fragment for a single venue. The main
    /// use case is an exchange's discovery code assembling the mapping it
    /// wants to publish before it's merged into the config.
    pub fn from_venue_parts(
        venue: Venue,
        instruments: HashMap<Instrument, InstrumentDetails>,
        tokens: HashMap<Symbol, Symbol>,
    ) -> Self {
        let mut instrument_mapping = HashMap::new();
        instrument_mapping.insert(venue.clone(), instruments);
        let mut token_mapping = HashMap::new();
        token_mapping.insert(venue, tokens);
        let reverse_instrument_mapping = Self::build_reverse_mapping(&instrument_mapping);
        Self {
            instrument_mapping,
            token_mapping,
            reverse_instrument_mapping,
        }
    }
}

/// Clone-able handle to the venue ↔ instrument mapping.
///
/// The inner [`MappingInner`] is wrapped in an [`ArcSwap`] so the engine
/// crank can atomically publish a new mapping at runtime — for instance when
/// a user discovers an extra Polymarket market via search and asks the
/// engine to add it. Reads are a single atomic load (no locks, no
/// contention with the trading hot path); the writer rebuilds the inner
/// `MappingInner` once and swaps the pointer.
///
/// Cloning a `Mapping` shares the same underlying `ArcSwap`, so an update
/// performed via [`Mapping::extend`] becomes visible to every clone. This is
/// the property that lets the engine push new instruments to readers /
/// `VenueConfigurator` handles already in flight without restarting them.
#[derive(Clone, Debug, Default)]
pub struct Mapping {
    inner: Arc<ArcSwap<MappingInner>>,
}

impl Mapping {
    pub fn new(mut mapping: MappingInner) -> Self {
        mapping.reverse_instrument_mapping =
            MappingInner::build_reverse_mapping(&mapping.instrument_mapping);
        Self {
            inner: Arc::new(ArcSwap::from_pointee(mapping)),
        }
    }

    /// Snapshot of the instrument map for `venue`. Returns an owned
    /// `HashMap` because we can't hand out references that outlive the
    /// `arc-swap` guard. Callers were already cloning entries out so this
    /// matches the existing access pattern.
    pub fn instruments(&self, venue: &Venue) -> Option<HashMap<Instrument, InstrumentDetails>> {
        self.inner.load().instrument_mapping.get(venue).cloned()
    }

    pub fn map_instrument(
        &self,
        venue: &Venue,
        instrument: &Instrument,
    ) -> Result<InstrumentDetails> {
        self.inner
            .load()
            .instrument_mapping
            .get(venue)
            .ok_or_else(|| anyhow!("missing venue {venue:?}"))?
            .get(instrument)
            .ok_or_else(|| anyhow!("missing instrument {instrument:?}"))
            .cloned()
    }

    /// Snapshot lookup of a venue-scoped symbol alias. Returns owned
    /// `Symbol` (cheap — `SmolStr` underneath) for the same arc-swap reason
    /// as [`Self::instruments`].
    pub fn map_symbol(&self, venue: &Venue, symbol: &Symbol) -> Result<Symbol> {
        self.inner
            .load()
            .token_mapping
            .get(venue)
            .ok_or_else(|| anyhow!("map_symbol: no mapping found for venue {venue}"))?
            .get(symbol)
            .cloned()
            .ok_or_else(|| {
                anyhow!("map_symbol: no mapping found for symbol {symbol} in venue {venue}")
            })
    }

    pub fn reverse_map_instrument(&self, venue: &Venue, key: &Instrument) -> Result<Instrument> {
        self.inner
            .load()
            .reverse_instrument_mapping
            .get(venue)
            .ok_or_else(|| anyhow!("missing venue {venue:?}"))?
            .get(key)
            .ok_or_else(|| anyhow!("missing reverse key {key:?}"))
            .cloned()
    }

    /// Atomically publish an extended mapping.
    ///
    /// Reads the current `MappingInner`, merges `extra` into a fresh copy
    /// (existing entries win, same semantics as [`MappingInner::merge`]),
    /// rebuilds the reverse-instrument index, and swaps the pointer. Hot
    /// paths see either the old or the new mapping — never a torn state —
    /// and never block.
    ///
    /// Used by the engine crank when handling a runtime "add this market"
    /// command. Not intended for high-frequency calls (every invocation
    /// clones the whole `MappingInner`); the expected cadence is a handful
    /// of times per session, driven by user clicks.
    pub fn extend(&self, extra: MappingInner) {
        let current = self.inner.load_full();
        let mut next = (*current).clone();
        next.merge(extra);
        // `merge` rebuilds the reverse map already, but be explicit for the
        // case where `extra` had no instrument entries (merge skips the
        // rebuild then).
        next.reverse_instrument_mapping =
            MappingInner::build_reverse_mapping(&next.instrument_mapping);
        self.inner.store(Arc::new(next));
    }
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct PrivateExchangePollingConfig {
    #[serde(default, with = "option_duration_serde")]
    pub fetch_open_orders_interval: Option<Duration>,
    #[serde(default, with = "option_duration_serde")]
    pub fetch_positions_interval: Option<Duration>,
    #[serde(default, with = "option_duration_serde")]
    pub fetch_balances_interval: Option<Duration>,
    #[serde(default, with = "option_duration_serde")]
    pub fetch_trades_interval: Option<Duration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicExchangePollingConfig {
    #[serde(default, with = "option_duration_serde")]
    pub fetch_book_interval: Option<Duration>,
    #[serde(default, with = "option_duration_serde")]
    pub fetch_funding_interval: Option<Duration>,
    /// How often the engine asks the reader for fresh
    /// [`MarketMetadataDb`] rows. `None` disables the poll; the venue can
    /// still refresh metadata ad-hoc via the MCP/HTTP surface.
    #[serde(default, with = "option_duration_serde")]
    pub fetch_market_metadata_interval: Option<Duration>,
}

impl Default for PublicExchangePollingConfig {
    fn default() -> Self {
        Self {
            fetch_book_interval: Default::default(),
            fetch_funding_interval: Some(Duration::from_secs(60 * 5)),
            // Default every 5 minutes. Prediction-market adapters override
            // through their own config; CEX adapters currently return
            // empty metadata so the tick is cheap.
            fetch_market_metadata_interval: Some(Duration::from_secs(60 * 5)),
        }
    }
}

#[derive(BorshSerialize, BorshDeserialize, Debug, Clone, Serialize, Deserialize)]
pub struct StrategyConfiguration {
    pub triggers_keys: HashSet<StateUpdateKey>,
    #[borsh(
        serialize_with = "crate::serialization::borsh_option_duration::serialize",
        deserialize_with = "crate::serialization::borsh_option_duration::deserialize"
    )]
    pub cooldown: Option<Duration>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_instrument_mapping_from_toml() {
        let toml_str = r#"
[instrument_mapping."hyperliquid"."eth"]
base = "eth"
quote = "usd"
marketType = "spot"

[token_mapping."hyperliquid"]
"ETH" = "eth"
"#;

        let mapping: MappingInner =
            toml::from_str(toml_str).expect("should deserialize InstrumentMapping from TOML");
        let mapping = Mapping::new(mapping);

        let details = mapping
            .map_instrument(&"hyperliquid".into(), &"eth".into())
            .expect("mapping should contain our key");

        assert_eq!(details.base.as_str(), "eth");
        assert_eq!(details.quote.as_str(), "usd");
        assert_eq!(details.market_type, MarketType::Spot);
    }
}
