//! Tolerant `rust_decimal` deserialisation.
//!
//! The workspace builds `rust_decimal` with the `serde-str` feature, so its
//! derived `Deserialize` expects a JSON *string*. Deribit, however, reports
//! prices, sizes and strikes as JSON *numbers*. These helpers accept either
//! form and route through the value's textual representation so we never keep
//! a money value in an `f64` field of our own.

use rust_decimal::Decimal;
use serde::de::Error;
use serde::{Deserialize, Deserializer};
use std::str::FromStr;

fn value_to_decimal(value: &serde_json::Value) -> Option<Decimal> {
    match value {
        serde_json::Value::String(s) => Decimal::from_str(s)
            .ok()
            .or_else(|| Decimal::from_scientific(s).ok()),
        serde_json::Value::Number(n) => Decimal::from_str(&n.to_string()).ok(),
        _ => None,
    }
}

/// Deserialize a required `Decimal` from a JSON number or string.
pub(crate) fn decimal<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    value_to_decimal(&value).ok_or_else(|| Error::custom(format!("invalid decimal: {value}")))
}

/// Deserialize an optional `Decimal`. `null`, a missing field, or an
/// unparseable value all collapse to `None`.
pub(crate) mod option {
    use super::{value_to_decimal, Decimal, Deserialize, Deserializer};

    pub(crate) fn deserialize<'de, D>(deserializer: D) -> Result<Option<Decimal>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(value_to_decimal(&value))
    }
}
