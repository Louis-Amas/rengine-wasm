use crate::{
    keys::{AccountId, Instrument, Symbol, Venue},
    primitive::MarketType,
};
use anyhow::{anyhow, Result};
use borsh::{BorshDeserialize, BorshSerialize};
use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{fmt, str::FromStr};

#[derive(
    Debug,
    Clone,
    Hash,
    Eq,
    PartialEq,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
    PartialOrd,
    Ord,
)]
pub struct BalanceKey {
    pub account: Account,
    pub symbol: Symbol,
}

impl FromStr for BalanceKey {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.splitn(4, '|');
        let venue = parts.next().ok_or_else(|| anyhow!("Missing venue"))?.into();
        let market_type = parts
            .next()
            .ok_or_else(|| anyhow!("Missing market type"))?
            .parse()?;

        let account_id = parts
            .next()
            .ok_or_else(|| anyhow!("Missing account_id"))?
            .into();
        let symbol = parts
            .next()
            .ok_or_else(|| anyhow!("Missing symbol"))?
            .into();

        Ok(Self {
            account: Account {
                venue,
                market_type,
                account_id,
            },
            symbol,
        })
    }
}

impl fmt::Display for BalanceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}", self.account, self.symbol)
    }
}

impl Serialize for BalanceKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Debug, Clone, Hash, Eq, PartialEq, PartialOrd, Ord)]
pub struct Account {
    pub venue: Venue,
    pub market_type: MarketType,
    pub account_id: AccountId,
}

impl FromStr for Account {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.splitn(3, '|');
        let venue = parts.next().ok_or_else(|| anyhow!("Missing venue"))?.into();
        let market_type = parts
            .next()
            .ok_or_else(|| anyhow!("Missing market_type"))?
            .parse()?;
        let account_id = parts
            .next()
            .ok_or_else(|| anyhow!("Missing account_id"))?
            .into();
        Ok(Self {
            venue,
            market_type,
            account_id,
        })
    }
}

impl fmt::Display for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}|{}", self.venue, self.market_type, self.account_id)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Debug, Clone, Hash, Eq, PartialEq, PartialOrd, Ord)]
pub struct EvmAccount {
    pub venue: Venue,
    pub account_id: AccountId,
}

impl FromStr for EvmAccount {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.splitn(2, '|');
        let venue = parts.next().ok_or_else(|| anyhow!("Missing venue"))?.into();
        let account_id = parts
            .next()
            .ok_or_else(|| anyhow!("Missing account_id"))?
            .into();
        Ok(Self { venue, account_id })
    }
}

impl fmt::Display for EvmAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}", self.venue, self.account_id)
    }
}

impl Serialize for EvmAccount {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for EvmAccount {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = <String as Deserialize>::deserialize(deserializer)?;
        Self::from_str(&s).map_err(DeError::custom)
    }
}

impl Serialize for Account {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Account {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = <String as Deserialize>::deserialize(deserializer)?;
        Self::from_str(&s).map_err(DeError::custom)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Debug, Clone, Hash, Eq, PartialEq, PartialOrd, Ord)]
pub struct BookKey {
    pub account: Account,
    pub instrument: Instrument,
}

impl FromStr for BookKey {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.splitn(4, '|');
        let venue = parts.next().ok_or_else(|| anyhow!("Missing venue"))?.into();
        let market_type = parts
            .next()
            .ok_or_else(|| anyhow!("market type"))?
            .parse()?;
        let account_id = parts
            .next()
            .ok_or_else(|| anyhow!("Missing account_id"))?
            .into();
        let instrument = parts
            .next()
            .ok_or_else(|| anyhow!("Missing instrument"))?
            .into();

        Ok(Self {
            account: Account {
                venue,
                market_type,
                account_id,
            },
            instrument,
        })
    }
}

impl fmt::Display for BookKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}", self.account, self.instrument)
    }
}

impl Serialize for BookKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for BookKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = <String as Deserialize>::deserialize(deserializer)?;
        Self::from_str(&s).map_err(DeError::custom)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Debug, Clone, Hash, Eq, PartialEq, PartialOrd, Ord)]
pub struct VenueBookKey {
    pub venue: Venue,
    pub instrument: Instrument,
}

impl FromStr for VenueBookKey {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.splitn(2, '|');
        let venue = parts.next().ok_or("Missing venue")?.into();
        let instrument = parts.next().ok_or("Missing instrument")?.into();

        Ok(Self { venue, instrument })
    }
}

impl fmt::Display for VenueBookKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}", self.venue, self.instrument)
    }
}

impl Serialize for VenueBookKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for VenueBookKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = <String as Deserialize>::deserialize(deserializer)?;
        Self::from_str(&s).map_err(DeError::custom)
    }
}
