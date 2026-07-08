//! Human-amount (`Decimal`) ⇄ base-unit (`U256`) conversion.
//!
//! All checked: no floats, no truncating casts, overflow surfaces as `Err`.
//! `to_base_units` truncates sub-base-unit precision toward zero (you can
//! never send fractional wei), `from_base_units` is exact or errors when the
//! value exceeds `Decimal`'s 96-bit mantissa.

use alloy::primitives::U256;
use anyhow::{bail, Context, Result};
use rust_decimal::{prelude::ToPrimitive, Decimal, MathematicalOps};

/// Convert a human amount into token base units (`amount * 10^decimals`,
/// truncated toward zero). Errors on negative amounts, on `decimals` beyond
/// `Decimal` precision, and on overflow.
pub(crate) fn to_base_units(amount: Decimal, decimals: u8) -> Result<U256> {
    if amount.is_sign_negative() {
        bail!("amount must be non-negative, got {amount}");
    }
    let factor = Decimal::TEN
        .checked_powu(u64::from(decimals))
        .with_context(|| format!("10^{decimals} exceeds Decimal range"))?;
    let scaled = amount
        .checked_mul(factor)
        .with_context(|| format!("{amount} * 10^{decimals} overflows Decimal"))?
        .trunc();
    let units = scaled
        .to_u128()
        .with_context(|| format!("{scaled} does not fit in u128"))?;
    Ok(U256::from(units))
}

/// Convert token base units back into a human amount. Errors when the value
/// exceeds `Decimal`'s mantissa or `decimals` exceeds its max scale.
pub(crate) fn from_base_units(value: U256, decimals: u8) -> Result<Decimal> {
    let scale = u32::from(decimals);
    if scale > Decimal::MAX_SCALE {
        bail!(
            "decimals {decimals} exceeds Decimal max scale {}",
            Decimal::MAX_SCALE
        );
    }
    let raw = i128::try_from(value)
        .map_err(|_| anyhow::anyhow!("base-unit value {value} does not fit in i128"))?;
    Decimal::try_from_i128_with_scale(raw, scale)
        .with_context(|| format!("{value} at scale {decimals} exceeds Decimal range"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn round_trips_common_amounts() {
        for (amount, decimals) in [
            (dec!(1.5), 6u8),
            (dec!(0.000001), 6),
            (dec!(1234.567891), 6),
            (dec!(1.234567890123456789), 18),
            (dec!(0), 18),
        ] {
            let units = to_base_units(amount, decimals).expect("to");
            let back = from_base_units(units, decimals).expect("from");
            assert_eq!(back.normalize(), amount.normalize(), "amount={amount}");
        }
    }

    #[test]
    fn to_base_units_truncates_excess_precision() {
        // 1.2345678 at 6 decimals: the trailing 8 is sub-base-unit dust.
        let units = to_base_units(dec!(1.2345678), 6).expect("to");
        assert_eq!(units, U256::from(1_234_567u64));
        // Truncation is toward zero, never rounding up.
        let units = to_base_units(dec!(0.9999999), 6).expect("to");
        assert_eq!(units, U256::from(999_999u64));
    }

    #[test]
    fn to_base_units_rejects_negative() {
        assert!(to_base_units(dec!(-1), 6).is_err());
    }

    #[test]
    fn to_base_units_overflow_errors() {
        // Decimal::MAX * 10^18 cannot be represented.
        assert!(to_base_units(Decimal::MAX, 18).is_err());
    }

    #[test]
    fn from_base_units_overflow_errors() {
        // > i128::MAX definitely exceeds Decimal's mantissa.
        assert!(from_base_units(U256::MAX, 6).is_err());
        // Just above the 96-bit mantissa at scale 0 must also error, not wrap.
        let above_mantissa = U256::from(2u8).pow(U256::from(96u8));
        assert!(from_base_units(above_mantissa, 0).is_err());
    }

    #[test]
    fn from_base_units_exact_small_values() {
        assert_eq!(
            from_base_units(U256::from(1u8), 6).expect("from"),
            dec!(0.000001)
        );
        assert_eq!(
            from_base_units(U256::from(1_500_000u64), 6).expect("from"),
            dec!(1.5)
        );
    }
}
