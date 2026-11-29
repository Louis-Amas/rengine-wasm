use alloy::primitives::U256;
#[cfg(feature = "providers")]
pub use alloy::providers::bindings::IMulticall3::{Call3, Result};
use rust_decimal::Decimal;
use std::str::FromStr;

pub fn u256_to_decimal(value: U256) -> Decimal {
    u256_to_decimal_with_scale(value, 18)
}


pub fn u256_to_decimal_with_scale(value: U256, scale: u32) -> Decimal {

    let target_scale = scale.min(Decimal::MAX_SCALE);
    let truncated = if scale > target_scale {
        let drop = scale - target_scale;

        value / U256::from(10u64).pow(U256::from(drop))
    } else {
        value
    };


    if let Ok(val) = i128::try_from(truncated) {
        if let Ok(d) = Decimal::try_from_i128_with_scale(val, target_scale) {
            return d;
        }
    }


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


    #[derive(Debug, PartialEq, Eq)]
    struct EvmTxRequest {
        address to;
        uint256 value;
        bytes data;
        uint64 gas_limit;
    }
}
