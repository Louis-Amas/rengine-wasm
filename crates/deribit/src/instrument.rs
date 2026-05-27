//! Mapping between Deribit native instrument names and rengine canonical
//! keys.
//!
//! Deribit names look like:
//!   * perpetual future: `BTC-PERPETUAL`, `ETH_USDC-PERPETUAL`
//!   * dated future:     `BTC-27JUN25`
//!   * option:           `BTC-27JUN25-100000-C`
//!
//! rengine canonical keys are `{base}/{quote}-{market_type}`. Options carry
//! more identity than that shape allows, so we fold the expiry/strike/kind
//! into the synthetic `base` symbol — e.g. the option above becomes
//!
//!   `btc-20250627-100000-c/usd-option`
//!
//! which keeps every option uniquely keyed without adding fields to
//! [`InstrumentDetails`]. The structured strike/expiry/kind are additionally
//! surfaced (typed) through `MarketMetadataDb` by the public reader.

use chrono::{TimeZone, Utc};
use rengine_types::{InstrumentDetails, MarketType, Symbol};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

/// Call / put discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionKind {
    Call,
    Put,
}

impl OptionKind {
    /// Parse Deribit's `option_type` field (`"call"` / `"put"`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "call" | "c" => Some(Self::Call),
            "put" | "p" => Some(Self::Put),
            _ => None,
        }
    }

    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Call => "c",
            Self::Put => "p",
        }
    }
}

/// Format a strike for use inside a canonical key: integer when whole,
/// otherwise the normalized decimal (`100000`, `2500.5`).
fn strike_token(strike: rust_decimal::Decimal) -> String {
    strike.normalize().to_string()
}

/// `yyyymmdd` for the given epoch-millisecond expiry, or `unknown` when the
/// timestamp can't be represented.
fn expiry_token(expiration_ms: i64) -> String {
    match Utc.timestamp_millis_opt(expiration_ms).single() {
        Some(dt) => dt.format("%Y%m%d").to_string(),
        None => "unknown".to_string(),
    }
}

/// Build the synthetic option `base` symbol, e.g. `btc-20250627-100000-c`.
pub fn option_base(
    currency: &str,
    expiration_ms: i64,
    strike: rust_decimal::Decimal,
    kind: OptionKind,
) -> Symbol {
    format!(
        "{}-{}-{}-{}",
        currency.to_lowercase(),
        expiry_token(expiration_ms),
        strike_token(strike),
        kind.suffix()
    )
    .as_str()
    .into()
}

/// [`InstrumentDetails`] for a Deribit perpetual / dated future.
///
/// `quote_currency` is taken verbatim (lower-cased) — classic inverse
/// contracts report `USD`, the newer linear ones `USDC`.
pub fn perp_details(base_currency: &str, quote_currency: &str) -> InstrumentDetails {
    InstrumentDetails {
        base: base_currency.to_lowercase().as_str().into(),
        quote: quote_currency.to_lowercase().as_str().into(),
        market_type: MarketType::Perp,
    }
}

/// [`InstrumentDetails`] for a Deribit option.
pub fn option_details(
    base_currency: &str,
    quote_currency: &str,
    expiration_ms: i64,
    strike: rust_decimal::Decimal,
    kind: OptionKind,
) -> InstrumentDetails {
    InstrumentDetails {
        base: option_base(base_currency, expiration_ms, strike, kind),
        quote: quote_currency.to_lowercase().as_str().into(),
        market_type: MarketType::Option,
    }
}

/// A Deribit option's identity parsed back out of its native name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedOption {
    /// Expiry in epoch milliseconds (Deribit options expire 08:00 UTC).
    pub expiration_ms: i64,
    pub strike: rust_decimal::Decimal,
    pub kind: OptionKind,
}

/// Parse a Deribit option native name like `BTC-27JUN25-100000-C` into its
/// expiry / strike / kind. Returns `None` for non-option names (perps,
/// futures) or anything that doesn't match the 4-part option shape.
pub fn parse_option_name(native: &str) -> Option<ParsedOption> {
    let mut parts = native.split('-');
    let _currency = parts.next()?;
    let expiry = parts.next()?;
    let strike = parts.next()?;
    let kind = parts.next()?;
    if parts.next().is_some() {
        return None; // more than 4 segments -> not a vanilla option
    }
    let kind = OptionKind::parse(kind)?;
    let strike = rust_decimal::Decimal::from_str(strike).ok()?;
    let expiration_ms = parse_deribit_expiry(expiry)?;
    Some(ParsedOption {
        expiration_ms,
        strike,
        kind,
    })
}

/// Parse Deribit's `DDMMMYY` expiry token (`27JUN25`) to epoch millis at the
/// 08:00 UTC settlement instant.
fn parse_deribit_expiry(token: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
    ];
    // Split into <day><MON><yy>: day is the leading digits, year the trailing
    // two digits, month the three letters between.
    let bytes = token.as_bytes();
    let day_len = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if day_len == 0 || token.len() < day_len + 3 + 2 {
        return None;
    }
    let day: u32 = token[..day_len].parse().ok()?;
    let mon_str = &token[day_len..day_len + 3];
    let year_str = &token[day_len + 3..];
    let month = MONTHS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(mon_str))? as u32
        + 1;
    let year = 2000 + year_str.parse::<i32>().ok()?;
    Utc.with_ymd_and_hms(year, month, day, 8, 0, 0)
        .single()
        .map(|dt| dt.timestamp_millis())
}

/// The settlement currency for a Deribit native instrument name — the token
/// before the first `-` or `_`, lower-cased (`BTC-27JUN25-...` -> `btc`).
pub fn currency_of(instrument_name: &str) -> String {
    instrument_name
        .split(['-', '_'])
        .next()
        .unwrap_or(instrument_name)
        .to_lowercase()
}

/// Deterministic `i64` derived from a string id. Deribit order/trade ids are
/// alphanumeric strings, but [`rengine_types::Trade`] keys them as `i64`, so
/// we hash unparseable ids into a stable value.
pub fn stable_i64(s: &str) -> i64 {
    if let Ok(n) = s.parse::<i64>() {
        return n;
    }
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    // Mask to a non-negative i64 so downstream displays stay tidy.
    (hasher.finish() & (i64::MAX as u64)) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn option_canonical_key_is_unique_per_contract() {
        // 2025-06-27 00:00:00 UTC in epoch millis.
        let expiry = Utc
            .with_ymd_and_hms(2025, 6, 27, 8, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis();
        let call = option_details("BTC", "USD", expiry, dec!(100000), OptionKind::Call);
        let put = option_details("BTC", "USD", expiry, dec!(100000), OptionKind::Put);

        assert_eq!(call.key().as_str(), "btc-20250627-100000-c/usd-option");
        assert_eq!(put.key().as_str(), "btc-20250627-100000-p/usd-option");
        assert_ne!(call.key(), put.key());
    }

    #[test]
    fn perp_key_matches_canonical_shape() {
        assert_eq!(perp_details("BTC", "USD").key().as_str(), "btc/usd-perp");
        assert_eq!(perp_details("ETH", "USDC").key().as_str(), "eth/usdc-perp");
    }

    #[test]
    fn currency_extraction() {
        assert_eq!(currency_of("BTC-PERPETUAL"), "btc");
        assert_eq!(currency_of("ETH_USDC-PERPETUAL"), "eth");
        assert_eq!(currency_of("BTC-27JUN25-100000-C"), "btc");
    }

    #[test]
    fn parse_option_name_roundtrips() {
        let parsed = parse_option_name("BTC-27JUN25-100000-C").expect("parses");
        assert_eq!(parsed.strike, dec!(100000));
        assert_eq!(parsed.kind, OptionKind::Call);
        let expected = Utc
            .with_ymd_and_hms(2025, 6, 27, 8, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(parsed.expiration_ms, expected);

        // Non-options return None.
        assert!(parse_option_name("BTC-PERPETUAL").is_none());
        assert!(parse_option_name("BTC-27JUN25").is_none());
    }
}
