//! Exact monetary amounts for Relay accounting.
//!
//! Three layers, each with a single job:
//!
//! * [`RawUnits`] / [`RawDelta`] — integers in base units exactly as decoded
//!   from an RPC or SQL boundary (`uint256`, lamports, `NUMERIC(78,0)` read
//!   as text). Arbitrary size, digits only. They carry **no** decimals.
//! * [`Amount`] — a token-unit quantity backed by [`rust_decimal::Decimal`]
//!   whose scale is *exactly* the asset's decimals. Built only through
//!   fallible, exact conversions. Arithmetic is checked for overflow **and**
//!   precision loss and refuses to mix scales.
//! * [`crate::relay::AssetRegistry`] — the one place that knows an asset's
//!   decimals and turns raw units into [`Amount`]s.
//!
//! Nothing in here rounds, truncates, saturates or touches floating point.
//! `Decimal` holds 96 bits of mantissa (≈ 7.9 × 10²⁸) with up to 28 fractional
//! digits; anything that does not fit is rejected with an explicit error
//! instead of being approximated. Compare with
//! `evm_types::u256_to_decimal_with_scale`, which deliberately truncates and
//! saturates and must not be used on the Relay path.

use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use smol_str::SmolStr;
use std::{
    cmp::Ordering,
    fmt,
    io::{self, Read, Write},
    str::FromStr,
};

/// Largest token `decimals` an [`Amount`] can represent exactly
/// (`Decimal::MAX_SCALE`). Assets above this are unsupported, never scaled.
pub const MAX_DECIMALS: u8 = 28;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum AmountError {
    #[error("invalid raw base-unit integer `{0}`")]
    InvalidRaw(String),
    #[error("{0} decimals exceed the supported maximum of 28")]
    DecimalsOutOfRange(u16),
    #[error("raw amount {raw} with {decimals} decimals is not exactly representable")]
    Unrepresentable { raw: String, decimals: u8 },
    #[error("value `{value}` has more fractional digits than the asset's {decimals} decimals")]
    TooPrecise { value: String, decimals: u8 },
    #[error("invalid decimal text `{0}`")]
    InvalidDecimal(String),
    #[error("scale mismatch: {left} vs {right} decimals")]
    ScaleMismatch { left: u8, right: u8 },
    #[error("arithmetic overflow")]
    Overflow,
    #[error("amount `{0}` is negative where an unsigned quantity is required")]
    Negative(String),
}

// ---------------------------------------------------------------------------
// Raw base units
// ---------------------------------------------------------------------------

/// Unsigned integer in base units. Canonical: ASCII digits, no sign, no
/// leading zeros (`"0"` for zero). Arbitrary magnitude — a 78-digit
/// `NUMERIC(78,0)` or a full `uint256` fits.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RawUnits(SmolStr);

impl RawUnits {
    pub const ZERO: Self = Self(SmolStr::new_static("0"));

    /// Parse a decimal digit string. Leading zeros are dropped; anything
    /// other than digits (sign, point, exponent, whitespace inside) fails.
    pub fn parse(text: &str) -> Result<Self, AmountError> {
        let trimmed = text.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(AmountError::InvalidRaw(text.to_string()));
        }
        let stripped = trimmed.trim_start_matches('0');
        Ok(Self(if stripped.is_empty() {
            SmolStr::new_static("0")
        } else {
            SmolStr::new(stripped)
        }))
    }

    pub fn from_u128(value: u128) -> Self {
        Self(SmolStr::new(value.to_string()))
    }

    /// Big-endian unsigned bytes (e.g. a `uint256` word) to decimal digits.
    pub fn from_be_bytes(bytes: &[u8]) -> Self {
        // Base-2^8 → base-10^9 limbs, little-endian.
        let mut limbs: Vec<u64> = Vec::new();
        for &byte in bytes {
            let mut carry = u64::from(byte);
            for limb in &mut limbs {
                let v = *limb * 256 + carry;
                *limb = v % 1_000_000_000;
                carry = v / 1_000_000_000;
            }
            while carry > 0 {
                limbs.push(carry % 1_000_000_000);
                carry /= 1_000_000_000;
            }
        }
        let Some((most, rest)) = limbs.split_last() else {
            return Self::ZERO;
        };
        let mut out = most.to_string();
        for limb in rest.iter().rev() {
            out.push_str(&format!("{limb:09}"));
        }
        Self(SmolStr::new(out))
    }

    /// `0x`-prefixed big-endian hex (any length, any case) to decimal digits.
    pub fn parse_hex(text: &str) -> Result<Self, AmountError> {
        let trimmed = text.trim();
        let digits = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .ok_or_else(|| AmountError::InvalidRaw(text.to_string()))?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AmountError::InvalidRaw(text.to_string()));
        }
        let padded = if digits.len() % 2 == 1 {
            format!("0{digits}")
        } else {
            digits.to_string()
        };
        let bytes = hex::decode(padded).map_err(|_| AmountError::InvalidRaw(text.to_string()))?;
        Ok(Self::from_be_bytes(&bytes))
    }

    pub fn digits(&self) -> &str {
        self.0.as_str()
    }

    pub fn is_zero(&self) -> bool {
        self.0 == "0"
    }

    /// Exact `u128` if it fits.
    pub fn to_u128(&self) -> Option<u128> {
        self.0.parse().ok()
    }
}

impl fmt::Debug for RawUnits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RawUnits({})", self.0)
    }
}

impl fmt::Display for RawUnits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialOrd for RawUnits {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RawUnits {
    fn cmp(&self, other: &Self) -> Ordering {
        // Canonical form has no leading zeros, so longer is larger.
        self.0
            .len()
            .cmp(&other.0.len())
            .then_with(|| self.0.as_str().cmp(other.0.as_str()))
    }
}

impl FromStr for RawUnits {
    type Err = AmountError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for RawUnits {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RawUnits {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <String as Deserialize>::deserialize(deserializer)?;
        Self::parse(&s).map_err(DeError::custom)
    }
}

impl BorshSerialize for RawUnits {
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        BorshSerialize::serialize(self.0.as_str(), writer)
    }
}

impl BorshDeserialize for RawUnits {
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        let s = String::deserialize_reader(reader)?;
        Self::parse(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }
}

/// Signed base-unit integer (a `balance_events.delta`, a pre/post
/// difference). Zero is never negative.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, BorshSerialize, BorshDeserialize,
)]
pub struct RawDelta {
    pub negative: bool,
    pub magnitude: RawUnits,
}

impl RawDelta {
    pub const fn positive(magnitude: RawUnits) -> Self {
        Self {
            negative: false,
            magnitude,
        }
    }

    pub fn negative(magnitude: RawUnits) -> Self {
        let negative = !magnitude.is_zero();
        Self {
            negative,
            magnitude,
        }
    }

    /// Parse `-123`, `+123` or `123`.
    pub fn parse(text: &str) -> Result<Self, AmountError> {
        let trimmed = text.trim();
        if let Some(rest) = trimmed.strip_prefix('-') {
            Ok(Self::negative(RawUnits::parse(rest)?))
        } else if let Some(rest) = trimmed.strip_prefix('+') {
            Ok(Self::positive(RawUnits::parse(rest)?))
        } else {
            Ok(Self::positive(RawUnits::parse(trimmed)?))
        }
    }

    pub fn from_i128(value: i128) -> Self {
        Self {
            negative: value < 0,
            magnitude: RawUnits::from_u128(value.unsigned_abs()),
        }
    }

    pub fn is_zero(&self) -> bool {
        self.magnitude.is_zero()
    }
}

impl fmt::Display for RawDelta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.negative {
            f.write_str("-")?;
        }
        fmt::Display::fmt(&self.magnitude, f)
    }
}

impl FromStr for RawDelta {
    type Err = AmountError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

// ---------------------------------------------------------------------------
// Amount
// ---------------------------------------------------------------------------

/// Exact token-unit amount.
///
/// Invariant: `value.scale()` equals the asset's decimals (≤ 28) and the
/// mantissa fits `Decimal`'s 96 bits. Every constructor enforces it and every
/// operation preserves it or fails. `Display`/serde use the fixed-scale
/// decimal text (`"1.500000"` for 1.5 USDC), which round-trips exactly and
/// keeps the scale.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Amount {
    value: Decimal,
}

fn check_decimals(decimals: u8) -> Result<u32, AmountError> {
    if decimals > MAX_DECIMALS {
        return Err(AmountError::DecimalsOutOfRange(u16::from(decimals)));
    }
    Ok(u32::from(decimals))
}

const fn pow10(exp: u32) -> Option<i128> {
    10_i128.checked_pow(exp)
}

impl Amount {
    /// Zero at the given scale.
    pub fn zero(decimals: u8) -> Result<Self, AmountError> {
        let scale = check_decimals(decimals)?;
        Decimal::try_from_i128_with_scale(0, scale)
            .map(|value| Self { value })
            .map_err(|_| AmountError::DecimalsOutOfRange(u16::from(decimals)))
    }

    /// Exact conversion from base units. Fails (never rounds) if the value
    /// needs more than `Decimal`'s 96-bit mantissa or `decimals > 28`.
    pub fn from_raw(raw: &RawUnits, decimals: u8) -> Result<Self, AmountError> {
        let scale = check_decimals(decimals)?;
        let unrepresentable = || AmountError::Unrepresentable {
            raw: raw.to_string(),
            decimals,
        };
        let mantissa: i128 = raw.digits().parse().map_err(|_| unrepresentable())?;
        let value =
            Decimal::try_from_i128_with_scale(mantissa, scale).map_err(|_| unrepresentable())?;
        let amount = Self { value };
        debug_assert_eq!(amount.to_raw_delta().magnitude, *raw);
        Ok(amount)
    }

    /// Exact signed conversion from base units.
    pub fn from_raw_delta(delta: &RawDelta, decimals: u8) -> Result<Self, AmountError> {
        let magnitude = Self::from_raw(&delta.magnitude, decimals)?;
        if delta.negative {
            magnitude.checked_neg()
        } else {
            Ok(magnitude)
        }
    }

    /// Bring an arbitrary `Decimal` to the asset's scale without loss:
    /// extra fractional digits must be zero, scaling up must not overflow.
    pub fn from_decimal(value: Decimal, decimals: u8) -> Result<Self, AmountError> {
        let target = check_decimals(decimals)?;
        let scale = value.scale();
        let mantissa = value.mantissa();
        let rescaled = if scale == target {
            mantissa
        } else if scale < target {
            let factor = pow10(target - scale).ok_or(AmountError::Overflow)?;
            mantissa.checked_mul(factor).ok_or(AmountError::Overflow)?
        } else {
            let factor = pow10(scale - target).ok_or(AmountError::Overflow)?;
            if mantissa % factor != 0 {
                return Err(AmountError::TooPrecise {
                    value: value.to_string(),
                    decimals,
                });
            }
            mantissa / factor
        };
        Decimal::try_from_i128_with_scale(rescaled, target)
            .map(|value| Self { value })
            .map_err(|_| AmountError::Overflow)
    }

    /// Parse decimal text (`"1.5"`, `"-0.25"`) exactly at the asset's scale.
    pub fn parse_exact(text: &str, decimals: u8) -> Result<Self, AmountError> {
        let value = Decimal::from_str_exact(text.trim())
            .map_err(|_| AmountError::InvalidDecimal(text.to_string()))?;
        Self::from_decimal(value, decimals)
    }

    /// The asset decimals this amount is scaled to.
    pub const fn decimals(&self) -> u8 {
        // Invariant: scale ≤ 28, so the narrowing is lossless.
        self.value.scale() as u8
    }

    pub const fn value(&self) -> Decimal {
        self.value
    }

    pub const fn mantissa(&self) -> i128 {
        self.value.mantissa()
    }

    /// Exact base units with sign.
    pub fn to_raw_delta(&self) -> RawDelta {
        RawDelta::from_i128(self.value.mantissa())
    }

    /// Exact unsigned base units; fails for negative amounts.
    pub fn to_raw(&self) -> Result<RawUnits, AmountError> {
        if self.is_negative() {
            return Err(AmountError::Negative(self.to_string()));
        }
        Ok(self.to_raw_delta().magnitude)
    }

    const fn same_scale(&self, other: &Self) -> Result<u32, AmountError> {
        if self.value.scale() != other.value.scale() {
            return Err(AmountError::ScaleMismatch {
                left: self.decimals(),
                right: other.decimals(),
            });
        }
        Ok(self.value.scale())
    }

    fn from_mantissa(mantissa: i128, scale: u32) -> Result<Self, AmountError> {
        Decimal::try_from_i128_with_scale(mantissa, scale)
            .map(|value| Self { value })
            .map_err(|_| AmountError::Overflow)
    }

    /// Exact addition. Refuses different scales; fails on overflow of the
    /// 96-bit mantissa instead of letting `Decimal` rescale and round.
    pub fn checked_add(&self, other: &Self) -> Result<Self, AmountError> {
        let scale = self.same_scale(other)?;
        let sum = self
            .value
            .mantissa()
            .checked_add(other.value.mantissa())
            .ok_or(AmountError::Overflow)?;
        Self::from_mantissa(sum, scale)
    }

    /// Exact subtraction; see [`Self::checked_add`].
    pub fn checked_sub(&self, other: &Self) -> Result<Self, AmountError> {
        let scale = self.same_scale(other)?;
        let diff = self
            .value
            .mantissa()
            .checked_sub(other.value.mantissa())
            .ok_or(AmountError::Overflow)?;
        Self::from_mantissa(diff, scale)
    }

    pub fn checked_neg(&self) -> Result<Self, AmountError> {
        let neg = self
            .value
            .mantissa()
            .checked_neg()
            .ok_or(AmountError::Overflow)?;
        Self::from_mantissa(neg, self.value.scale())
    }

    pub fn abs(&self) -> Result<Self, AmountError> {
        if self.is_negative() {
            self.checked_neg()
        } else {
            Ok(*self)
        }
    }

    /// Exact sum of amounts that must all share `decimals`.
    pub fn sum<'a, I>(decimals: u8, amounts: I) -> Result<Self, AmountError>
    where
        I: IntoIterator<Item = &'a Self>,
    {
        let mut acc = Self::zero(decimals)?;
        for amount in amounts {
            acc = acc.checked_add(amount)?;
        }
        Ok(acc)
    }

    pub const fn is_zero(&self) -> bool {
        self.value.is_zero()
    }

    pub const fn is_negative(&self) -> bool {
        self.value.is_sign_negative() && !self.value.is_zero()
    }

    pub const fn is_positive(&self) -> bool {
        self.value.is_sign_positive() && !self.value.is_zero()
    }
}

impl fmt::Debug for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Amount({})", self.value)
    }
}

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `Decimal` prints at its scale, so trailing zeros are kept and the
        // asset decimals survive a text round trip.
        fmt::Display::fmt(&self.value, f)
    }
}

impl FromStr for Amount {
    type Err = AmountError;

    /// Parse the fixed-scale text produced by `Display`. The number of
    /// fractional digits in the text *is* the scale, so only feed this values
    /// this type produced (persisted rows, API payloads).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let value = Decimal::from_str_exact(s.trim())
            .map_err(|_| AmountError::InvalidDecimal(s.to_string()))?;
        let decimals = u8::try_from(value.scale())
            .map_err(|_| AmountError::DecimalsOutOfRange(value.scale() as u16))?;
        Self::from_decimal(value, decimals)
    }
}

impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <String as Deserialize>::deserialize(deserializer)?;
        Self::from_str(&s).map_err(DeError::custom)
    }
}

impl BorshSerialize for Amount {
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        BorshSerialize::serialize(&self.value, writer)
    }
}

impl BorshDeserialize for Amount {
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        let value = Decimal::deserialize_reader(reader)?;
        let decimals = u8::try_from(value.scale())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "amount scale"))?;
        Self::from_decimal(value, decimals)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(s: &str) -> RawUnits {
        RawUnits::parse(s).unwrap()
    }

    /// `Decimal::MAX` mantissa: 2^96 - 1.
    const MAX_MANTISSA: &str = "79228162514264337593543950335";

    #[test]
    fn raw_units_canonical_form() {
        assert_eq!(raw("000123").digits(), "123");
        assert_eq!(raw("0").digits(), "0");
        assert_eq!(raw("0000").digits(), "0");
        assert!(RawUnits::parse("").is_err());
        assert!(RawUnits::parse("-1").is_err());
        assert!(RawUnits::parse("1.0").is_err());
        assert!(RawUnits::parse("1e18").is_err());
        assert!(RawUnits::parse("12 3").is_err());
        assert_eq!(
            RawUnits::from_u128(u128::MAX).digits(),
            u128::MAX.to_string()
        );
    }

    #[test]
    fn raw_units_order_is_numeric() {
        assert!(raw("9") < raw("10"));
        assert!(raw("100") > raw("99"));
        assert_eq!(raw("7").cmp(&raw("07")), Ordering::Equal);
    }

    #[test]
    fn raw_units_from_hex_and_bytes() {
        assert_eq!(
            RawUnits::parse_hex("0x0de0b6b3a7640000").unwrap().digits(),
            "1000000000000000000"
        );
        assert_eq!(RawUnits::parse_hex("0x0").unwrap().digits(), "0");
        assert_eq!(RawUnits::parse_hex("0xf").unwrap().digits(), "15");
        // uint256 max.
        let max = RawUnits::from_be_bytes(&[0xff; 32]);
        assert_eq!(
            max.digits(),
            "115792089237316195423570985008687907853269984665640564039457584007913129639935"
        );
        assert_eq!(RawUnits::from_be_bytes(&[]).digits(), "0");
        assert_eq!(RawUnits::from_be_bytes(&[0, 0, 1, 0]).digits(), "256");
        assert!(RawUnits::parse_hex("de0b").is_err(), "prefix required");
        assert!(RawUnits::parse_hex("0xzz").is_err());
    }

    #[test]
    fn raw_delta_parse_and_zero_sign() {
        assert_eq!(
            RawDelta::parse("-5").unwrap(),
            RawDelta {
                negative: true,
                magnitude: raw("5")
            }
        );
        assert_eq!(RawDelta::parse("+5").unwrap(), RawDelta::positive(raw("5")));
        assert!(!RawDelta::parse("-0").unwrap().negative, "zero is unsigned");
        assert_eq!(RawDelta::from_i128(-7).to_string(), "-7");
        assert_eq!(
            RawDelta::from_i128(i128::MIN).magnitude.digits(),
            "170141183460469231731687303715884105728"
        );
    }

    #[test]
    fn from_raw_is_exact_and_keeps_scale() {
        let a = Amount::from_raw(&raw("1500000"), 6).unwrap();
        assert_eq!(a.to_string(), "1.500000");
        assert_eq!(a.decimals(), 6);
        assert_eq!(a.to_raw().unwrap(), raw("1500000"));

        let wei = Amount::from_raw(&raw("1"), 18).unwrap();
        assert_eq!(wei.to_string(), "0.000000000000000001");

        let zero = Amount::from_raw(&raw("0"), 9).unwrap();
        assert_eq!(zero.to_string(), "0.000000000");
        assert!(zero.is_zero());

        let integer = Amount::from_raw(&raw("42"), 0).unwrap();
        assert_eq!(integer.to_string(), "42");
    }

    #[test]
    fn from_raw_rejects_instead_of_saturating() {
        // Full uint256 range at 18 decimals: the legacy helper saturates to
        // Decimal::MAX; the Relay path must refuse.
        let max_u256 = RawUnits::from_be_bytes(&[0xff; 32]);
        assert!(matches!(
            Amount::from_raw(&max_u256, 18),
            Err(AmountError::Unrepresentable { .. })
        ));
        // 78-digit NUMERIC(78,0) value.
        let big = raw(&"9".repeat(78));
        assert!(matches!(
            Amount::from_raw(&big, 0),
            Err(AmountError::Unrepresentable { .. })
        ));
    }

    #[test]
    fn mantissa_boundary_is_exact() {
        let max = Amount::from_raw(&raw(MAX_MANTISSA), 0).unwrap();
        assert_eq!(max.to_raw().unwrap(), raw(MAX_MANTISSA));
        let over = raw("79228162514264337593543950336");
        assert!(matches!(
            Amount::from_raw(&over, 0),
            Err(AmountError::Unrepresentable { .. })
        ));
        // Same boundary applies at scale 18: the mantissa, not the integer
        // part, is what must fit.
        assert!(Amount::from_raw(&raw(MAX_MANTISSA), 18).is_ok());
        assert!(Amount::from_raw(&over, 18).is_err());
    }

    #[test]
    fn decimals_above_28_are_unsupported() {
        assert_eq!(
            Amount::from_raw(&raw("1"), 29),
            Err(AmountError::DecimalsOutOfRange(29))
        );
        assert!(Amount::from_raw(&raw("1"), 28).is_ok());
        assert_eq!(Amount::zero(200), Err(AmountError::DecimalsOutOfRange(200)));
    }

    #[test]
    fn from_decimal_rescales_only_without_loss() {
        let a = Amount::from_decimal(Decimal::from_str("1.5").unwrap(), 6).unwrap();
        assert_eq!(a.to_string(), "1.500000");
        let b = Amount::from_decimal(Decimal::from_str("1.5000000").unwrap(), 6).unwrap();
        assert_eq!(b.to_string(), "1.500000");
        assert!(matches!(
            Amount::from_decimal(Decimal::from_str("1.1234567").unwrap(), 6),
            Err(AmountError::TooPrecise { .. })
        ));
        // Scaling up past 96 bits overflows explicitly.
        let huge = Decimal::from_str(MAX_MANTISSA).unwrap();
        assert_eq!(Amount::from_decimal(huge, 1), Err(AmountError::Overflow));
    }

    #[test]
    fn parse_exact_and_text_round_trip() {
        let a = Amount::parse_exact("0.25", 8).unwrap();
        assert_eq!(a.to_string(), "0.25000000");
        assert_eq!(Amount::from_str("0.25000000").unwrap(), a);
        assert_eq!(Amount::from_str("0.25000000").unwrap().decimals(), 8);
        assert!(
            Amount::parse_exact("1e5", 6).is_err(),
            "no scientific notation"
        );
        assert!(Amount::parse_exact("abc", 6).is_err());
        assert!(matches!(
            Amount::parse_exact("0.1234567890123456789012345678901", 28),
            Err(AmountError::InvalidDecimal(_) | AmountError::TooPrecise { .. })
        ));
        let neg = Amount::parse_exact("-3.5", 1).unwrap();
        assert!(neg.is_negative());
        assert_eq!(neg.to_raw_delta().to_string(), "-35");
        assert!(matches!(neg.to_raw(), Err(AmountError::Negative(_))));
    }

    #[test]
    fn checked_arithmetic_guards_scale_overflow_and_precision() {
        let a = Amount::from_raw(&raw("1500000"), 6).unwrap();
        let b = Amount::from_raw(&raw("2500000"), 6).unwrap();
        assert_eq!(a.checked_add(&b).unwrap().to_string(), "4.000000");
        assert_eq!(a.checked_sub(&b).unwrap().to_string(), "-1.000000");

        let other_scale = Amount::from_raw(&raw("1"), 18).unwrap();
        assert_eq!(
            a.checked_add(&other_scale),
            Err(AmountError::ScaleMismatch { left: 6, right: 18 })
        );

        // Decimal itself would silently rescale here; we must overflow.
        let max = Amount::from_raw(&raw(MAX_MANTISSA), 6).unwrap();
        let one = Amount::from_raw(&raw("1"), 6).unwrap();
        assert_eq!(max.checked_add(&one), Err(AmountError::Overflow));
        let min = max.checked_neg().unwrap();
        assert_eq!(min.checked_sub(&one), Err(AmountError::Overflow));

        // Sanity: a large sum of 18-decimal values stays exact.
        let items: Vec<Amount> = (1..=1000)
            .map(|i| Amount::from_raw(&RawUnits::from_u128(i), 18).unwrap())
            .collect();
        let total = Amount::sum(18, &items).unwrap();
        assert_eq!(total.to_raw().unwrap(), raw("500500"));
        assert!(matches!(
            Amount::sum(6, &items),
            Err(AmountError::ScaleMismatch { .. })
        ));
    }

    #[test]
    fn serde_keeps_fixed_scale() {
        let a = Amount::from_raw(&raw("1500000"), 6).unwrap();
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(json, "\"1.500000\"");
        let back: Amount = serde_json::from_str(&json).unwrap();
        assert_eq!(back, a);
        assert_eq!(back.decimals(), 6);
        assert!(
            serde_json::from_str::<Amount>("1.5").is_err(),
            "numbers are rejected"
        );
    }

    #[test]
    fn borsh_round_trip_keeps_scale() {
        let a = Amount::from_raw(&raw("123456789"), 9).unwrap();
        let bytes = borsh::to_vec(&a).unwrap();
        let back: Amount = borsh::from_slice(&bytes).unwrap();
        assert_eq!(back, a);
        assert_eq!(back.decimals(), 9);

        let r = raw("340282366920938463463374607431768211456");
        let bytes = borsh::to_vec(&r).unwrap();
        assert_eq!(borsh::from_slice::<RawUnits>(&bytes).unwrap(), r);
    }
}
