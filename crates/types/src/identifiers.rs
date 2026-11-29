use crate::{
    keys::{AccountId, Instrument, Symbol, Venue},
    primitive::MarketType,
};
use anyhow::{anyhow, Result};
use borsh::{BorshDeserialize, BorshSerialize};
use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{fmt, marker::PhantomData, str::FromStr};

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

pub trait MarketKind: Copy + fmt::Debug + Eq + PartialEq + std::hash::Hash + Ord + PartialOrd + 'static {
    const MARKET_TYPE: MarketType;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Spot;

impl MarketKind for Spot {
    const MARKET_TYPE: MarketType = MarketType::Spot;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Perp;

impl MarketKind for Perp {
    const MARKET_TYPE: MarketType = MarketType::Perp;
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TypedAccount<M: MarketKind> {
    pub venue: Venue,
    pub account_id: AccountId,
    _market: PhantomData<M>,
}

pub type SpotAccount = TypedAccount<Spot>;
pub type PerpAccount = TypedAccount<Perp>;

impl<M: MarketKind> TypedAccount<M> {
    pub fn new(venue: impl Into<Venue>, account_id: impl Into<AccountId>) -> Self {
        Self {
            venue: venue.into(),
            account_id: account_id.into(),
            _market: PhantomData,
        }
    }

    pub fn into_account(self) -> Account {
        Account {
            venue: self.venue,
            market_type: M::MARKET_TYPE,
            account_id: self.account_id,
        }
    }

    pub fn to_account(&self) -> Account {
        Account {
            venue: self.venue.clone(),
            market_type: M::MARKET_TYPE,
            account_id: self.account_id.clone(),
        }
    }
}

impl<M: MarketKind> TryFrom<Account> for TypedAccount<M> {
    type Error = anyhow::Error;

    fn try_from(account: Account) -> Result<Self, Self::Error> {
        if account.market_type == M::MARKET_TYPE {
            Ok(Self {
                venue: account.venue,
                account_id: account.account_id,
                _market: PhantomData,
            })
        } else {
            Err(anyhow!(
                "expected {} account, got {} ({})",
                M::MARKET_TYPE,
                account.market_type,
                account
            ))
        }
    }
}

impl<M: MarketKind> From<TypedAccount<M>> for Account {
    fn from(account: TypedAccount<M>) -> Self {
        account.into_account()
    }
}

impl<M: MarketKind> fmt::Display for TypedAccount<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}|{}", self.venue, M::MARKET_TYPE, self.account_id)
    }
}

impl<M: MarketKind> Serialize for TypedAccount<M> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de, M: MarketKind> Deserialize<'de> for TypedAccount<M> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = <String as Deserialize>::deserialize(deserializer)?;
        let account = Account::from_str(&raw).map_err(DeError::custom)?;
        Self::try_from(account).map_err(DeError::custom)
    }
}
