use crate::{
    keys::{Instrument, Symbol, Venue},
    primitive::MarketType,
    state::StateUpdateKey,
};
use anyhow::{anyhow, Result};
use arc_swap::ArcSwap;
use borsh::{BorshDeserialize, BorshSerialize};
use rengine_serde_utils::option_duration_serde;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};


#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketSpec {

    pub symbol: Symbol,

    pub size_decimals: u32,

    pub min_size: Decimal,

    pub size_increment: Decimal,

    pub price_decimals: u32,

    pub min_price: Decimal,

    pub price_increment: Decimal,

    pub contract_size: Decimal,

    pub market_type: MarketType,

    pub max_leverage: Option<u32>,

    pub min_notional: Option<Decimal>,
}

impl MarketSpec {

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


    pub fn round_size(&self, size: Decimal) -> Decimal {
        size.round_dp(self.size_decimals)
    }


    pub fn round_price(&self, price: Decimal) -> Decimal {
        price.round_dp(self.price_decimals)
    }


    pub fn floor_size(&self, size: Decimal) -> Decimal {
        (size / self.size_increment).floor() * self.size_increment
    }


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

    #[serde(skip)]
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
                let exact = details.key();
                let lower = Instrument::new(exact.as_str().to_ascii_lowercase());
                inner.insert(exact, instrument.clone());
                inner.entry(lower).or_insert_with(|| instrument.clone());
            }
            rev.insert(venue.clone(), inner);
        }

        rev
    }


    pub fn is_empty_for(&self, venue: &Venue) -> bool {
        let has_inst = self
            .instrument_mapping
            .get(venue)
            .is_some_and(|m| !m.is_empty());
        let has_tok = self.token_mapping.get(venue).is_some_and(|m| !m.is_empty());
        !has_inst && !has_tok
    }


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


    pub fn extend(&self, extra: MappingInner) {
        let current = self.inner.load_full();
        let mut next = (*current).clone();
        next.merge(extra);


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


    #[serde(default, with = "option_duration_serde")]
    pub fetch_market_metadata_interval: Option<Duration>,
}

impl Default for PublicExchangePollingConfig {
    fn default() -> Self {
        Self {
            fetch_book_interval: Default::default(),
            fetch_funding_interval: Some(Duration::from_secs(60 * 5)),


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
