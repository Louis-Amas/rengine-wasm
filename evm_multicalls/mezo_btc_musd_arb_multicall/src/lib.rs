//! **Mezo BTC/MUSD arb multicall** — every N blocks, reads the Aerodrome-style
//! Concentrated-Liquidity Pool (`CLPool`) for BTC/MUSD on Mezo and cross-checks
//! its mid-price against the Hyperliquid spot and perp BTC/USDC books that the
//! host already streams in.
//!
//! Published indicators (all `rust_decimal::Decimal`, prefixed by
//! `indicator_prefix`):
//!
//! Pool side (on-chain, atomic except where noted):
//! - `:pool_price`        — MUSD per BTC, derived from `slot0.sqrtPriceX96`
//! - `:pool_tick`         — `slot0.tick`
//! - `:pool_liquidity`    — `liquidity()` (raw L, not a token amount)
//! - `:pool_btc_reserve`  — BTC token balance held by the pool (human units)
//! - `:pool_musd_reserve` — MUSD token balance held by the pool (human units)
//! - `:pool_tvl_musd`     — `musd_reserve + btc_reserve * pool_price`
//!
//! Hyperliquid side (mirrored from the host books — zero if no book yet):
//! - `:hl_spot_bid` / `:hl_spot_ask` / `:hl_spot_mid`
//! - `:hl_perp_bid` / `:hl_perp_ask` / `:hl_perp_mid`
//! - `:hl_perp_spot_basis_bps` — `(perp_mid - spot_mid) / spot_mid * 10_000`
//!
//! Arbitrage edges (already fee-adjusted for the pool side using `cfg.fee`):
//! - `:edge_sell_mezo_buy_hl_spot_bps` — sell BTC into the pool, buy on HL spot
//! - `:edge_buy_mezo_sell_hl_spot_bps` — buy BTC from the pool, sell on HL spot
//! - `:edge_sell_mezo_buy_hl_perp_bps`
//! - `:edge_buy_mezo_sell_hl_perp_bps`
//!
//! A positive `edge_*_bps` means the cycle clears even after paying the pool
//! fee (`cfg.fee` in 1e6 units, e.g. `3000` = 0.3%). Strategies should layer
//! HL taker fees + gas on top before firing.
//!
//! ## Example config
//!
//! ```toml
//! pool             = "0x9CBc1537d255768b431488305b1C7EFc2ac95022"
//! btc_token        = "0x7b7C000000000000000000000000000000000000"
//! musd_token       = "0xdD468A1DDc392dcdbEf6db6e34E89AA338F9F186"
//! btc_decimals     = 18
//! musd_decimals    = 18
//! fee              = 3000                              # CLPool fee, 1e6 units
//! hl_spot_book_key = "hyperliquid|btc/usdc-spot"
//! hl_perp_book_key = "hyperliquid|btc/usdc-perp"
//! indicator_prefix = "mezo-btc-arb"
//! every_x_block    = 1
//! ```

use alloy::{
    primitives::{Address, U256},
    sol,
    sol_types::{SolCall, SolValue},
};
use anyhow::Result;
use evm_multicall_api::{
    bindings::export, get_book, impl_guest_from_multi_callplugin, Call3, MulticallPlugin,
    MulticallResult,
};
use evm_types::{erc20::ERC20Mock::balanceOfCall, u256_to_decimal_with_scale};
use rengine_types::{evm::MulticallPluginConfig, Action, Decimal, TopBookUpdate};
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::str::FromStr;

sol! {
    /// Aerodrome / Velodrome / Slipstream CLPool — same selectors as Uniswap V3
    /// for `slot0` and `liquidity`, but `slot0` has 6 fields (no `feeProtocol`)
    /// because fees route through the gauge contract instead of the pool.
    function slot0() external view returns (
        uint160 sqrtPriceX96,
        int24 tick,
        uint16 observationIndex,
        uint16 observationCardinality,
        uint16 observationCardinalityNext,
        bool unlocked
    );

    function liquidity() external view returns (uint128);
}

struct MezoBtcMusdArbMulticall;

#[derive(Default, borsh::BorshSerialize, borsh::BorshDeserialize)]
pub struct State {}

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    pub pool: String,
    pub btc_token: String,
    pub musd_token: String,
    #[serde(default = "default_18")]
    pub btc_decimals: u32,
    #[serde(default = "default_18")]
    pub musd_decimals: u32,
    /// CLPool swap fee in 1e6 units (e.g. `3000` = 0.3%). Subtracted from the
    /// pool side of every arbitrage edge so the indicator is the *net* edge
    /// after a single pool swap.
    #[serde(default = "default_fee")]
    pub fee: u32,
    #[serde(default = "default_spot_key")]
    pub hl_spot_book_key: String,
    #[serde(default = "default_perp_key")]
    pub hl_perp_book_key: String,
    #[serde(default = "default_prefix")]
    pub indicator_prefix: String,
    #[serde(default = "default_every_x_block")]
    pub every_x_block: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pool: String::new(),
            btc_token: String::new(),
            musd_token: String::new(),
            btc_decimals: default_18(),
            musd_decimals: default_18(),
            fee: default_fee(),
            hl_spot_book_key: default_spot_key(),
            hl_perp_book_key: default_perp_key(),
            indicator_prefix: default_prefix(),
            every_x_block: default_every_x_block(),
        }
    }
}

const fn default_18() -> u32 {
    18
}
const fn default_fee() -> u32 {
    3000
}
fn default_spot_key() -> String {
    // HL spot lists BTC under `ubtc` (their wrapped/native-BTC spot symbol),
    // not `btc`. Verified against the live `/indicators` book dump.
    "hyperliquid|ubtc/usdc-spot".to_string()
}
fn default_perp_key() -> String {
    "hyperliquid|btc/usdc-perp".to_string()
}
fn default_prefix() -> String {
    "mezo-btc-arb".to_string()
}
const fn default_every_x_block() -> u64 {
    1
}

fn parse_address(s: &str, field: &str) -> Address {
    Address::from_str(s)
        .unwrap_or_else(|_| panic!("mezo_btc_musd_arb_multicall: invalid {field} `{s}`"))
}

/// Convert `sqrtPriceX96` to `Decimal` without overflowing `U256`.
///
/// `sqrtPriceX96` can be up to 2¹⁶⁰, so we never form `sqrtPriceX96²` in
/// `U256` (would need ≥320 bits). We split into integer/fractional parts of
/// `sqrtPrice = sqrtPriceX96 / 2⁹⁶`. `int_part = sqrtPriceX96 >> 96` always
/// fits in `u128` because realistic prices keep the sqrt below 2⁶⁴. The
/// fractional part is rescaled to 28 fractional digits (Decimal's max).
fn sqrt_price_x96_to_decimal(x: U256) -> Decimal {
    let q96 = U256::from(1u128) << 96;
    let int_u256 = x >> 96;
    let int_dec = u256_to_decimal_with_scale(int_u256, 0);
    let frac_x96 = x & (q96 - U256::from(1u128));
    // frac * 10^28 / 2^96 — numerator stays under 2^(96+93) = 2^189, safe in U256.
    let scale = U256::from(10u128).pow(U256::from(28u128));
    let frac_scaled = frac_x96 * scale / q96;
    let frac_dec = u256_to_decimal_with_scale(frac_scaled, 28);
    int_dec + frac_dec
}

/// Multiply `value` by `10^diff` where `diff` may be negative.
fn apply_decimal_diff(value: Decimal, diff: i32) -> Decimal {
    if diff == 0 {
        value
    } else if diff > 0 {
        value * Decimal::from(10u128.pow(diff as u32))
    } else {
        value / Decimal::from(10u128.pow(diff.unsigned_abs()))
    }
}

/// Spread between two prices in basis points: `(numer - denom) / denom * 10_000`.
fn bps(numer: Decimal, denom: Decimal) -> Decimal {
    if denom.is_zero() {
        Decimal::ZERO
    } else {
        (numer - denom) / denom * dec!(10000)
    }
}

fn mid(book: &TopBookUpdate) -> Decimal {
    (book.top_bid.price + book.top_ask.price) / dec!(2)
}

impl MulticallPlugin for MezoBtcMusdArbMulticall {
    type Config = Config;
    type State = State;

    fn config(cfg: &Config) -> MulticallPluginConfig {
        MulticallPluginConfig {
            every_x_block: cfg.every_x_block,
        }
    }

    fn requests(cfg: &Config) -> Vec<Call3> {
        let pool = parse_address(&cfg.pool, "pool");
        let btc = parse_address(&cfg.btc_token, "btc_token");
        let musd = parse_address(&cfg.musd_token, "musd_token");

        let balance_of_pool = balanceOfCall { account: pool }.abi_encode();

        vec![
            Call3 {
                target: pool,
                allowFailure: false,
                callData: slot0Call {}.abi_encode().into(),
            },
            Call3 {
                target: pool,
                allowFailure: false,
                callData: liquidityCall {}.abi_encode().into(),
            },
            Call3 {
                target: btc,
                allowFailure: false,
                callData: balance_of_pool.clone().into(),
            },
            Call3 {
                target: musd,
                allowFailure: false,
                callData: balance_of_pool.into(),
            },
        ]
    }

    fn handle(
        cfg: &Config,
        state: Self::State,
        results: Vec<MulticallResult>,
    ) -> Result<(Self::State, Vec<Action>), String> {
        if results.len() < 4 {
            return Err(format!("expected 4 results, got {}", results.len()));
        }

        let slot0 = slot0Call::abi_decode_returns(&results[0].returnData)
            .map_err(|err| err.to_string())?;
        let liquidity_raw = U256::from(
            u128::abi_decode(&results[1].returnData).map_err(|err| err.to_string())?,
        );
        let btc_reserve_atomic =
            U256::abi_decode(&results[2].returnData).map_err(|err| err.to_string())?;
        let musd_reserve_atomic =
            U256::abi_decode(&results[3].returnData).map_err(|err| err.to_string())?;

        let sqrt_price = sqrt_price_x96_to_decimal(U256::from(slot0.sqrtPriceX96));
        let atomic_price = sqrt_price * sqrt_price;
        let pool_price = apply_decimal_diff(
            atomic_price,
            i32::try_from(cfg.btc_decimals).unwrap_or(18)
                - i32::try_from(cfg.musd_decimals).unwrap_or(18),
        );

        // `slot0.tick` is `int24` — always fits in `i32`, so the TryFrom
        // can't actually fail; `unwrap_or_default` keeps the lint set happy.
        let tick_i32 = i32::try_from(slot0.tick).unwrap_or_default();
        let tick = Decimal::from(i64::from(tick_i32));
        let liquidity = u256_to_decimal_with_scale(liquidity_raw, 0);
        let btc_reserve = u256_to_decimal_with_scale(btc_reserve_atomic, cfg.btc_decimals);
        let musd_reserve = u256_to_decimal_with_scale(musd_reserve_atomic, cfg.musd_decimals);
        let tvl_musd = musd_reserve + btc_reserve * pool_price;

        let prefix = &cfg.indicator_prefix;
        let mut actions = vec![
            Action::SetIndicator(format!("{prefix}:pool_price").into(), pool_price),
            Action::SetIndicator(format!("{prefix}:pool_tick").into(), tick),
            Action::SetIndicator(format!("{prefix}:pool_liquidity").into(), liquidity),
            Action::SetIndicator(format!("{prefix}:pool_btc_reserve").into(), btc_reserve),
            Action::SetIndicator(format!("{prefix}:pool_musd_reserve").into(), musd_reserve),
            Action::SetIndicator(format!("{prefix}:pool_tvl_musd").into(), tvl_musd),
        ];

        // Pool fee in bps. fee is parts per million; bps = ppm / 100.
        let fee_bps = Decimal::from(cfg.fee) / dec!(100);

        let spot = get_book(&cfg.hl_spot_book_key).ok();
        let perp = get_book(&cfg.hl_perp_book_key).ok();

        if let Some(ref spot) = spot {
            let spot_bid = spot.top_bid.price;
            let spot_ask = spot.top_ask.price;
            actions.extend([
                Action::SetIndicator(format!("{prefix}:hl_spot_bid").into(), spot_bid),
                Action::SetIndicator(format!("{prefix}:hl_spot_ask").into(), spot_ask),
                Action::SetIndicator(format!("{prefix}:hl_spot_mid").into(), mid(spot)),
                Action::SetIndicator(
                    format!("{prefix}:edge_sell_mezo_buy_hl_spot_bps").into(),
                    bps(pool_price, spot_ask) - fee_bps,
                ),
                Action::SetIndicator(
                    format!("{prefix}:edge_buy_mezo_sell_hl_spot_bps").into(),
                    bps(spot_bid, pool_price) - fee_bps,
                ),
            ]);
        }

        if let Some(ref perp) = perp {
            let perp_bid = perp.top_bid.price;
            let perp_ask = perp.top_ask.price;
            actions.extend([
                Action::SetIndicator(format!("{prefix}:hl_perp_bid").into(), perp_bid),
                Action::SetIndicator(format!("{prefix}:hl_perp_ask").into(), perp_ask),
                Action::SetIndicator(format!("{prefix}:hl_perp_mid").into(), mid(perp)),
                Action::SetIndicator(
                    format!("{prefix}:edge_sell_mezo_buy_hl_perp_bps").into(),
                    bps(pool_price, perp_ask) - fee_bps,
                ),
                Action::SetIndicator(
                    format!("{prefix}:edge_buy_mezo_sell_hl_perp_bps").into(),
                    bps(perp_bid, pool_price) - fee_bps,
                ),
            ]);
        }

        if let (Some(spot), Some(perp)) = (spot.as_ref(), perp.as_ref()) {
            actions.push(Action::SetIndicator(
                format!("{prefix}:hl_perp_spot_basis_bps").into(),
                bps(mid(perp), mid(spot)),
            ));
        }

        Ok((state, actions))
    }
}

impl_guest_from_multi_callplugin!(MezoBtcMusdArbMulticall);

export!(MezoBtcMusdArbMulticall with_types_in evm_multicall_api::bindings);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqrt_price_matches_live_pool() {
        // Live slot0 read from pool 0x9CBc…5022 on Mezo at block 9_277_956:
        //   sqrtPriceX96 = 21_410_821_431_997_118_464_182_921_629_259
        //   tick         = 111_991
        // Both tokens are 18-decimals, so atomic price == human price.
        let sqrt_x96 = U256::from_str_radix("21410821431997118464182921629259", 10).unwrap();
        let sqrt = sqrt_price_x96_to_decimal(sqrt_x96);
        let price = sqrt * sqrt;
        // Expected ≈ 73031.04 (see chat-side computation).
        assert!(price > dec!(73000), "price {price} below 73000");
        assert!(price < dec!(73100), "price {price} above 73100");
    }

    #[test]
    fn bps_basic() {
        assert_eq!(bps(dec!(101), dec!(100)), dec!(100));
        assert_eq!(bps(dec!(99), dec!(100)), dec!(-100));
        assert_eq!(bps(dec!(100), dec!(0)), Decimal::ZERO);
    }

    #[test]
    fn apply_decimal_diff_matches_decimals_offset() {
        assert_eq!(apply_decimal_diff(dec!(1), 3), dec!(1000));
        assert_eq!(apply_decimal_diff(dec!(1), -3), dec!(0.001));
        assert_eq!(apply_decimal_diff(dec!(1.5), 0), dec!(1.5));
    }
}
