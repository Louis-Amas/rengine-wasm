//! Deserializable mapping fixtures. The adapter emits
//! `InstrumentDetails::key()` ("BASE/QUOTE-mt") as the instrument on incoming
//! frames, and the engine then re-maps that through `map_instrument`. So the
//! venue-native instrument keys declared here **must** use the slash form to
//! round-trip correctly.

use rengine_types::MappingInner;

/// Default mapping used by strategy tests: venue `hyperliquid`, eth/usdc spot
/// and perp markets. The strategies hard-code this venue + pair.
pub fn eth_usdc_mapping_inner() -> MappingInner {
    let toml_str = r#"
[instrument_mapping."hyperliquid"."eth/usdc-spot"]
base = "eth"
quote = "usdc"
marketType = "spot"

[instrument_mapping."hyperliquid"."eth/usdc-perp"]
base = "eth"
quote = "usdc"
marketType = "perp"

[token_mapping."hyperliquid"]
ETH = "eth"
USDC = "usdc"
eth = "eth"
usdc = "usdc"
"#;
    toml::from_str(toml_str).expect("eth/usdc mapping parses")
}

/// Adapter-level tests use a generic `mock` venue with BTC-USD spot and
/// ETH-USDC perp — unrelated to any strategy's hard-coded venue name.
pub fn mock_mapping_inner() -> MappingInner {
    let toml_str = r#"
[instrument_mapping."mock"."BTC/USD-spot"]
base = "BTC"
quote = "USD"
marketType = "spot"

[instrument_mapping."mock"."ETH/USDC-perp"]
base = "ETH"
quote = "USDC"
marketType = "perp"

[token_mapping."mock"]
BTC = "BTC"
USD = "USD"
ETH = "ETH"
USDC = "USDC"
"#;
    toml::from_str(toml_str).expect("mock mapping parses")
}
