use alloy::primitives::U256;
#[cfg(feature = "providers")]
pub use alloy::providers::bindings::IMulticall3::{Call3, Result};
use anyhow::{bail, Context};
use rust_decimal::{prelude::ToPrimitive, Decimal, MathematicalOps};
use std::str::FromStr;

pub fn u256_to_decimal(value: U256) -> Decimal {
    u256_to_decimal_with_scale(value, 18)
}

/// Convert a `U256` to a `Decimal`, never panicking.
///
/// `U256` ranges up to 2²⁵⁶-1; `Decimal` has a 96-bit mantissa (max ≈ 7.92 × 10²⁸)
/// and supports up to 28 fractional digits. Two things can go wrong with the
/// naive conversion and used to panic:
///
/// 1. `scale > Decimal::MAX_SCALE` (28). We clamp `scale` and divide `value`
///    down accordingly so the surviving fractional digits all fit.
/// 2. The integer part still exceeds `Decimal`'s 96-bit mantissa. We saturate
///    at `Decimal::MAX` rather than panic.
///
/// Result is best-effort: precision beyond 28 significant digits is lost.
pub fn u256_to_decimal_with_scale(value: U256, scale: u32) -> Decimal {
    // Cap to Decimal's max fractional precision; drop excess low-order digits.
    let target_scale = scale.min(Decimal::MAX_SCALE);
    let truncated = if scale > target_scale {
        let drop = scale - target_scale;
        // 10^drop fits in U256 for any drop < 78 (≈ log10(2^256)).
        value / U256::from(10u64).pow(U256::from(drop))
    } else {
        value
    };

    // Fast path: fits both i128 *and* Decimal's 96-bit mantissa.
    if let Ok(val) = i128::try_from(truncated) {
        if let Ok(d) = Decimal::try_from_i128_with_scale(val, target_scale) {
            return d;
        }
    }

    // Slow path: build via string. Saturate at Decimal::MAX if it still doesn't fit.
    let s = truncated.to_string();
    let scale_usize = target_scale as usize;
    let formatted = if s.len() <= scale_usize {
        let zeros = "0".repeat(scale_usize - s.len());
        format!("0.{}{}", zeros, s)
    } else {
        let split_idx = s.len() - scale_usize;
        let (int_part, frac_part) = s.split_at(split_idx);
        if frac_part.is_empty() {
            int_part.to_string()
        } else {
            format!("{}.{}", int_part, frac_part)
        }
    };

    Decimal::from_str(&formatted).unwrap_or(Decimal::MAX)
}

/// Inverse of [`u256_to_decimal_with_scale`]: convert a human amount into
/// token base units (`amount * 10^scale`, truncated toward zero — you can
/// never send fractional wei).
///
/// Unlike the read-side conversion above, which is best-effort (state
/// ingestion must never panic), this write-side conversion is checked:
/// errors on negative amounts, on `scale` beyond `Decimal` precision, and on
/// overflow — an amount you are about to *send* must convert exactly or not
/// at all. No floats, no truncating casts.
pub fn decimal_to_u256_with_scale(amount: Decimal, scale: u32) -> anyhow::Result<U256> {
    if amount.is_sign_negative() {
        bail!("amount must be non-negative, got {amount}");
    }
    let factor = Decimal::TEN
        .checked_powu(u64::from(scale))
        .with_context(|| format!("10^{scale} exceeds Decimal range"))?;
    let scaled = amount
        .checked_mul(factor)
        .with_context(|| format!("{amount} * 10^{scale} overflows Decimal"))?
        .trunc();
    let units = scaled
        .to_u128()
        .with_context(|| format!("{scaled} does not fit in u128"))?;
    Ok(U256::from(units))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn zero_round_trips() {
        assert_eq!(u256_to_decimal_with_scale(U256::ZERO, 18), Decimal::ZERO);
        assert_eq!(u256_to_decimal_with_scale(U256::ZERO, 0), Decimal::ZERO);
    }

    #[test]
    fn decimal_to_u256_round_trips_common_amounts() {
        for (amount, scale) in [
            (dec!(1.5), 6u32),
            (dec!(0.000001), 6),
            (dec!(1234.567891), 6),
            (dec!(1.234567890123456789), 18),
            (dec!(0), 18),
        ] {
            let units = decimal_to_u256_with_scale(amount, scale).expect("to");
            let back = u256_to_decimal_with_scale(units, scale);
            assert_eq!(back.normalize(), amount.normalize(), "amount={amount}");
        }
    }

    #[test]
    fn decimal_to_u256_truncates_excess_precision() {
        // 1.2345678 at 6 decimals: the trailing 8 is sub-base-unit dust.
        let units = decimal_to_u256_with_scale(dec!(1.2345678), 6).expect("to");
        assert_eq!(units, U256::from(1_234_567u64));
        // Truncation is toward zero, never rounding up.
        let units = decimal_to_u256_with_scale(dec!(0.9999999), 6).expect("to");
        assert_eq!(units, U256::from(999_999u64));
    }

    #[test]
    fn decimal_to_u256_rejects_negative() {
        assert!(decimal_to_u256_with_scale(dec!(-1), 6).is_err());
    }

    #[test]
    fn decimal_to_u256_overflow_errors() {
        // Decimal::MAX * 10^18 cannot be represented.
        assert!(decimal_to_u256_with_scale(Decimal::MAX, 18).is_err());
    }

    #[test]
    fn small_18_decimals() {
        // 1.5 in 18-decimal fixed point = 1_500_000_000_000_000_000
        let v = U256::from(1_500_000_000_000_000_000u128);
        assert_eq!(u256_to_decimal_with_scale(v, 18), dec!(1.5));
    }

    #[test]
    fn scale_zero_passes_through_integer() {
        let v = U256::from(123_456_789u64);
        assert_eq!(u256_to_decimal_with_scale(v, 0), dec!(123456789));
    }

    #[test]
    fn i128_max_does_not_panic() {
        // i128::MAX ≈ 1.7e38, well above Decimal's 96-bit mantissa (~7.92e28).
        // Old code panicked here; new code must saturate.
        let v = U256::from(i128::MAX as u128);
        let d = u256_to_decimal_with_scale(v, 0);
        assert_eq!(d, Decimal::MAX);
    }

    #[test]
    fn just_above_decimal_96bit_limit_does_not_panic() {
        // ~8e28, just past Decimal's 96-bit max (7.92e28).
        let v = U256::from_str_radix("80000000000000000000000000000", 10).unwrap();
        let _ = u256_to_decimal_with_scale(v, 0); // must not panic
    }

    #[test]
    fn u256_max_does_not_panic() {
        // The original panic case: a wei amount near U256::MAX got fed in,
        // i128::try_from failed, but earlier code paths still panicked.
        let d = u256_to_decimal_with_scale(U256::MAX, 18);
        assert_eq!(d, Decimal::MAX);
    }

    #[test]
    fn scale_above_max_truncates_fractional_precision() {
        // scale=30 exceeds Decimal::MAX_SCALE (28). The two lowest digits of
        // the fractional part should be dropped, not panic.
        // Input represents 1.234567890123456789012345678901  at scale=30
        // → after truncating 2 digits → 1.2345678901234567890123456789 at scale=28
        let v = U256::from_str_radix("1234567890123456789012345678901", 10).unwrap();
        let d = u256_to_decimal_with_scale(v, 30);
        assert_eq!(d.scale(), 28);
    }

    #[test]
    fn one_wei_at_18_decimals() {
        // 1 wei = 1e-18
        let d = u256_to_decimal_with_scale(U256::from(1u64), 18);
        assert_eq!(d, dec!(0.000000000000000001));
    }
}

#[cfg(feature = "providers")]
pub mod erc20;

use borsh::{BorshDeserialize, BorshSerialize};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct LogSubscription {
    pub address: [u8; 20],
    pub topics: Vec<[u8; 32]>,
    #[borsh(
        serialize_with = "rengine_types::borsh_option_duration::serialize",
        deserialize_with = "rengine_types::borsh_option_duration::deserialize"
    )]
    pub timeout: Option<Duration>,
}

use alloy::sol;

sol! {
    /// `gas_limit` is an opt-out from on-chain gas estimation: any non-zero
    /// value is used verbatim as the tx's gas limit (estimation is skipped).
    /// `0` keeps the historic behaviour where the executor calls
    /// `eth_estimateGas` against the live node. Setting an explicit limit
    /// matters when a strategy submits a chain of dependent txs in one
    /// batch (e.g. approve → supply): estimation runs immediately, before
    /// the prior tx has mined, so it sees the *pre-batch* on-chain state
    /// and would revert on the dependent call (e.g. allowance still 0).
    #[derive(Debug, PartialEq, Eq)]
    struct EvmTxRequest {
        address to;
        uint256 value;
        bytes data;
        uint64 gas_limit;
    }
}

#[cfg(test)]
mod test {
    #[cfg(feature = "providers")]
    use alloy::{
        providers::bindings::IMulticall3::Call3,
        sol_types::{sol_data::Array, SolValue},
    };
    use rust_decimal::Decimal;

    #[test]
    #[cfg(feature = "providers")]
    fn serialize_alloy_struct_to_abi() {
        let call = Call3 {
            target: <_>::default(),
            callData: <_>::default(),
            allowFailure: true,
        };

        let abi = call.abi_encode();
        let decoded = Call3::abi_decode(&abi).unwrap();

        assert!(decoded.allowFailure);
    }

    #[test]
    #[cfg(feature = "providers")]
    fn serialize_vec_of_alloy_struct_to_abi() {
        use alloy::sol_types::SolType;

        let calls = vec![
            Call3 {
                target: <_>::default(),
                callData: <_>::default(),
                allowFailure: true,
            },
            Call3 {
                target: [1u8; 20].into(),
                callData: vec![0xde, 0xad, 0xbe, 0xef].into(),
                allowFailure: false,
            },
        ];

        let abi = <Array<Call3> as SolType>::abi_encode(&calls);

        let decoded: Vec<Call3> = <Array<Call3> as SolType>::abi_decode(&abi).unwrap();

        assert_eq!(decoded.len(), calls.len());
        for (original, decoded_call) in calls.iter().zip(decoded.iter()) {
            assert_eq!(original.target, decoded_call.target);
            assert_eq!(original.callData, decoded_call.callData);
            assert_eq!(original.allowFailure, decoded_call.allowFailure);
        }
    }

    #[test]
    fn test_u256_to_decimal_with_scale() {
        use crate::u256_to_decimal_with_scale;
        use alloy::primitives::U256;
        use std::str::FromStr;

        let val = U256::from(1500000000000000000u64); // 1.5 * 10^18
        let decimal = u256_to_decimal_with_scale(val, 18);
        assert_eq!(decimal, Decimal::from_str("1.5").unwrap());

        // Test case 2: Standard 18 decimals, value < 1
        let val = U256::from(500000000000000000u64); // 0.5 * 10^18
        let decimal = u256_to_decimal_with_scale(val, 18);
        assert_eq!(decimal, Decimal::from_str("0.5").unwrap());

        // Test case 3: 6 decimals (USDC like), value > 1
        let val = U256::from(1500000u64); // 1.5 * 10^6
        let decimal = u256_to_decimal_with_scale(val, 6);
        assert_eq!(decimal, Decimal::from_str("1.5").unwrap());

        // Test case 4: 6 decimals, small value
        let val = U256::from(1u64); // 0.000001
        let decimal = u256_to_decimal_with_scale(val, 6);
        assert_eq!(decimal, Decimal::from_str("0.000001").unwrap());

        // Test case 5: 0 value
        let val = U256::ZERO;
        let decimal = u256_to_decimal_with_scale(val, 18);
        assert_eq!(decimal, Decimal::ZERO);

        // Test case 6: Large value (fits in i128)
        let val = U256::from(1234567890123456789u64);
        let decimal = u256_to_decimal_with_scale(val, 18);
        assert_eq!(decimal, Decimal::from_str("1.234567890123456789").unwrap());

        // Test case 7: Very large value (exceeds i128, fallback to string parsing)
        // 2^128 is approx 3.4e38. Let's use something larger.
        // 10^40
        let val = U256::from(10u64).pow(U256::from(40));
        // With scale 18, this should be 10^22
        let decimal = u256_to_decimal_with_scale(val, 18);
        assert_eq!(
            decimal,
            Decimal::from_str("10000000000000000000000").unwrap()
        );
    }
}
