use crate::{keys::Instrument, primitive::Side};
use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use smol_str::SmolStr;
use std::{
    fmt,
    io::{self, Read, Write},
    ops::{Add, Deref},
    str::FromStr,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    NonPositiveDecimal(Decimal),
    NegativeDecimal(Decimal),
    InvalidBasisPoints(i64),
    EmptyInstrument,
    InvalidInstrumentWhitespace(String),
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonPositiveDecimal(v) => write!(f, "expected strictly positive decimal, got {v}"),
            Self::NegativeDecimal(v) => write!(f, "expected non-negative decimal, got {v}"),
            Self::InvalidBasisPoints(v) => {
                write!(f, "basis points {v} out of allowed bounds")
            }
            Self::EmptyInstrument => write!(f, "instrument cannot be empty"),
            Self::InvalidInstrumentWhitespace(v) => {
                write!(f, "instrument contains invalid internal whitespace: `{v}`")
            }
        }
    }
}

impl std::error::Error for ValidationError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PositiveDecimal(Decimal);

impl PositiveDecimal {
    pub const ONE: Self = Self(Decimal::ONE);

    pub fn new(value: Decimal) -> Result<Self, ValidationError> {
        if value > Decimal::ZERO {
            Ok(Self(value))
        } else {
            Err(ValidationError::NonPositiveDecimal(value))
        }
    }

    pub const fn get(self) -> Decimal {
        self.0
    }

    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        self.0.checked_add(rhs.0).and_then(|v| Self::new(v).ok())
    }

    pub fn checked_sub(self, rhs: Self) -> Option<NonNegativeDecimal> {
        self.0
            .checked_sub(rhs.0)
            .and_then(|v| NonNegativeDecimal::new(v).ok())
    }

    pub fn checked_mul(self, rhs: Self) -> Option<Self> {
        self.0.checked_mul(rhs.0).and_then(|v| Self::new(v).ok())
    }

    pub fn as_non_negative(self) -> NonNegativeDecimal {
        NonNegativeDecimal(self.0)
    }
}

impl fmt::Display for PositiveDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<PositiveDecimal> for Decimal {
    fn from(value: PositiveDecimal) -> Self {
        value.0
    }
}

impl TryFrom<Decimal> for PositiveDecimal {
    type Error = ValidationError;

    fn try_from(value: Decimal) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl FromStr for PositiveDecimal {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parsed = Decimal::from_str(s)?;
        Ok(Self::new(parsed)?)
    }
}

impl Serialize for PositiveDecimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        <Decimal as Serialize>::serialize(&self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for PositiveDecimal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <Decimal as Deserialize>::deserialize(deserializer)?;
        Self::new(value).map_err(DeError::custom)
    }
}

impl BorshSerialize for PositiveDecimal {
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        BorshSerialize::serialize(&self.0, writer)
    }
}

impl BorshDeserialize for PositiveDecimal {
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        let value = Decimal::deserialize_reader(reader)?;
        Self::new(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NonNegativeDecimal(Decimal);

impl NonNegativeDecimal {
    pub const ZERO: Self = Self(Decimal::ZERO);

    pub fn new(value: Decimal) -> Result<Self, ValidationError> {
        if value >= Decimal::ZERO {
            Ok(Self(value))
        } else {
            Err(ValidationError::NegativeDecimal(value))
        }
    }

    pub const fn get(self) -> Decimal {
        self.0
    }

    pub fn is_zero(self) -> bool {
        self.0.is_zero()
    }

    pub fn as_positive(self) -> Option<PositiveDecimal> {
        PositiveDecimal::new(self.0).ok()
    }

    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        self.0.checked_sub(rhs.0).and_then(|v| Self::new(v).ok())
    }

    pub fn saturating_sub(self, rhs: Self) -> Self {
        let diff = self.0 - rhs.0;
        if diff.is_sign_negative() {
            Self::ZERO
        } else {
            Self(diff)
        }
    }
}

impl Add for NonNegativeDecimal {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0 + rhs.0)
    }
}

impl fmt::Display for NonNegativeDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<PositiveDecimal> for NonNegativeDecimal {
    fn from(value: PositiveDecimal) -> Self {
        Self(value.0)
    }
}

impl From<NonNegativeDecimal> for Decimal {
    fn from(value: NonNegativeDecimal) -> Self {
        value.0
    }
}

impl TryFrom<Decimal> for NonNegativeDecimal {
    type Error = ValidationError;

    fn try_from(value: Decimal) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl FromStr for NonNegativeDecimal {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parsed = Decimal::from_str(s)?;
        Ok(Self::new(parsed)?)
    }
}

impl Serialize for NonNegativeDecimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        <Decimal as Serialize>::serialize(&self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for NonNegativeDecimal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <Decimal as Deserialize>::deserialize(deserializer)?;
        Self::new(value).map_err(DeError::custom)
    }
}

impl BorshSerialize for NonNegativeDecimal {
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        BorshSerialize::serialize(&self.0, writer)
    }
}

impl BorshDeserialize for NonNegativeDecimal {
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        let value = Decimal::deserialize_reader(reader)?;
        Self::new(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    BorshSerialize, BorshDeserialize,
)]
#[serde(transparent)]
pub struct SignedQty(Decimal);

impl SignedQty {
    pub const ZERO: Self = Self(Decimal::ZERO);

    pub const fn new(value: Decimal) -> Self {
        Self(value)
    }

    pub fn from_side_and_qty(side: Side, qty: PositiveDecimal) -> Self {
        match side {
            Side::Bid => Self(qty.get()),
            Side::Ask => Self(-qty.get()),
        }
    }

    pub const fn get(self) -> Decimal {
        self.0
    }

    pub fn is_flat(self) -> bool {
        self.0.is_zero()
    }

    pub fn abs(self) -> NonNegativeDecimal {
        NonNegativeDecimal(self.0.abs())
    }

    pub fn side(self) -> Option<Side> {
        if self.0 > Decimal::ZERO {
            Some(Side::Bid)
        } else if self.0 < Decimal::ZERO {
            Some(Side::Ask)
        } else {
            None
        }
    }

    pub fn reduces(self, delta: Self) -> bool {
        if self.is_flat() || delta.is_flat() {
            return false;
        }
        let next = self.0 + delta.0;
        next.is_zero()
            || (self.0.is_sign_positive() == next.is_sign_positive()
                && next.abs() < self.0.abs())
    }
}

impl Add for SignedQty {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0 + rhs.0)
    }
}

impl fmt::Display for SignedQty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<Decimal> for SignedQty {
    fn from(value: Decimal) -> Self {
        Self(value)
    }
}

impl From<SignedQty> for Decimal {
    fn from(value: SignedQty) -> Self {
        value.0
    }
}

const MAX_ABS_BPS: i64 = 1_000_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BasisPoints(i64);

impl BasisPoints {
    pub const ZERO: Self = Self(0);

    pub fn new(bps: i64) -> Result<Self, ValidationError> {
        if (-MAX_ABS_BPS..=MAX_ABS_BPS).contains(&bps) {
            Ok(Self(bps))
        } else {
            Err(ValidationError::InvalidBasisPoints(bps))
        }
    }

    pub fn from_decimal_bps(value: Decimal) -> Result<Self, ValidationError> {
        let rounded = value.trunc();
        if rounded != value {
            return Err(ValidationError::InvalidBasisPoints(i64::MAX));
        }
        let raw = i64::try_from(rounded).map_err(|_| ValidationError::InvalidBasisPoints(i64::MAX))?;
        Self::new(raw)
    }

    pub const fn as_i64(self) -> i64 {
        self.0
    }

    pub fn as_decimal(self) -> Decimal {
        Decimal::from(self.0)
    }

    pub fn to_ratio(self) -> Decimal {
        Decimal::from(self.0) / Decimal::from(10_000)
    }

    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    pub const fn is_non_negative(self) -> bool {
        self.0 >= 0
    }
}

impl fmt::Display for BasisPoints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}bps", self.0)
    }
}

impl Serialize for BasisPoints {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        <i64 as Serialize>::serialize(&self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for BasisPoints {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <Decimal as Deserialize>::deserialize(deserializer)?;
        Self::from_decimal_bps(value).map_err(DeError::custom)
    }
}

impl BorshSerialize for BasisPoints {
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        BorshSerialize::serialize(&self.0, writer)
    }
}

impl BorshDeserialize for BasisPoints {
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        let raw = i64::deserialize_reader(reader)?;
        Self::new(raw).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CanonicalInstrument(SmolStr);

impl CanonicalInstrument {
    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ValidationError::EmptyInstrument);
        }
        if trimmed.chars().any(char::is_whitespace) {
            return Err(ValidationError::InvalidInstrumentWhitespace(
                trimmed.to_owned(),
            ));
        }
        Ok(Self(SmolStr::from(trimmed.to_ascii_lowercase())))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn into_smol_str(self) -> SmolStr {
        self.0
    }

    pub fn to_smol_str(&self) -> SmolStr {
        self.0.clone()
    }
}

impl Deref for CanonicalInstrument {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.0.as_str()
    }
}

impl AsRef<str> for CanonicalInstrument {
    fn as_ref(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for CanonicalInstrument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.as_str())
    }
}

impl FromStr for CanonicalInstrument {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<&str> for CanonicalInstrument {
    type Error = ValidationError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<String> for CanonicalInstrument {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl TryFrom<SmolStr> for CanonicalInstrument {
    type Error = ValidationError;

    fn try_from(value: SmolStr) -> Result<Self, Self::Error> {
        Self::parse(value.as_str())
    }
}

impl From<CanonicalInstrument> for SmolStr {
    fn from(value: CanonicalInstrument) -> Self {
        value.0
    }
}

impl From<CanonicalInstrument> for Instrument {
    fn from(value: CanonicalInstrument) -> Self {
        Instrument::from(value.0)
    }
}

impl TryFrom<Instrument> for CanonicalInstrument {
    type Error = ValidationError;

    fn try_from(value: Instrument) -> Result<Self, Self::Error> {
        Self::parse(value.as_str())
    }
}

impl PartialEq<Instrument> for CanonicalInstrument {
    fn eq(&self, other: &Instrument) -> bool {
        self.0.as_str().eq_ignore_ascii_case(other.as_str().trim())
    }
}

impl PartialEq<str> for CanonicalInstrument {
    fn eq(&self, other: &str) -> bool {
        self.0.as_str().eq_ignore_ascii_case(other.trim())
    }
}

impl PartialEq<&str> for CanonicalInstrument {
    fn eq(&self, other: &&str) -> bool {
        self.0.as_str().eq_ignore_ascii_case(other.trim())
    }
}

impl PartialEq<SmolStr> for CanonicalInstrument {
    fn eq(&self, other: &SmolStr) -> bool {
        self.0.as_str().eq_ignore_ascii_case(other.trim())
    }
}

impl Serialize for CanonicalInstrument {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for CanonicalInstrument {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = <String as Deserialize>::deserialize(deserializer)?;
        Self::parse(&raw).map_err(DeError::custom)
    }
}

impl BorshSerialize for CanonicalInstrument {
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        BorshSerialize::serialize(&self.0, writer)
    }
}

impl BorshDeserialize for CanonicalInstrument {
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        let raw = SmolStr::deserialize_reader(reader)?;
        Self::parse(raw.as_str()).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}
