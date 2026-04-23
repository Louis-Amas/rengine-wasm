//! Polymarket CLOB order signing and submission.
//!
//! The CLOB accepts signed orders as EIP-712 typed data. The domain
//! separator is the `Exchange` contract on Polygon; the struct shape is
//! [`Order`] below. Matching Polymarket's Python/TS SDK field-for-field is
//! what gets the signature to validate — most of the fiddliness comes from
//! price/size being fixed-point integers scaled by 1e6.
//!
//! This module is deliberately self-contained: it takes an already-parsed
//! order plus a signer and returns the JSON payload the CLOB's
//! `POST /order` endpoint expects. The async HTTP + nonce bookkeeping lives
//! in [`crate::private`].

use alloy::{
    primitives::{keccak256, Address, B256, U256},
    signers::{local::PrivateKeySigner, Signer},
    sol_types::{eip712_domain, Eip712Domain, SolStruct},
};
use anyhow::{anyhow, Result};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Polygon mainnet Exchange contract that verifies order signatures. The
/// address is canonical and versioned together with the EIP-712 domain.
/// Sourced from Polymarket's public docs.
pub const CLOB_EXCHANGE_CONTRACT: &str = "0x4bFb41d5B3570DeFd03C39a9A4D8dE6Bd8B8982E";

/// EIP-712 signer domain for the Polymarket CLOB.
pub fn exchange_domain(chain_id: u64) -> Eip712Domain {
    eip712_domain! {
        name: "Polymarket CTF Exchange",
        version: "1",
        chain_id: chain_id,
        verifying_contract: CLOB_EXCHANGE_CONTRACT
            .parse::<Address>()
            .expect("static exchange address"),
    }
}

alloy::sol! {
    /// EIP-712 representation of a CLOB limit order. Mirrors
    /// `OrderStructData` in the Polymarket Python SDK: all numeric fields
    /// are uint256 fixed-point integers scaled by 1e6 (USDC decimals).
    struct Order {
        uint256 salt;
        address maker;
        address signer;
        address taker;
        uint256 tokenId;
        uint256 makerAmount;
        uint256 takerAmount;
        uint256 expiration;
        uint256 nonce;
        uint256 feeRateBps;
        uint8 side;
        uint8 signatureType;
    }
}

/// Side constants expected by the CLOB contract.
pub const ORDER_SIDE_BUY: u8 = 0;
pub const ORDER_SIDE_SELL: u8 = 1;

/// Signature type constants from the SDK. `0` = EOA signer.
pub const SIGNATURE_TYPE_EOA: u8 = 0;

/// Human-level order parameters. The caller speaks in Decimals and gets
/// back the wire-shaped [`SignedOrder`] with scaled integers + signature.
#[derive(Debug, Clone)]
pub struct OrderParams {
    pub token_id: U256,
    pub maker: Address,
    pub signer: Address,
    pub price: Decimal,
    /// For buys: number of outcome shares the caller wants to receive.
    /// For sells: number of outcome shares the caller wants to offload.
    pub size: Decimal,
    pub side: u8,
    /// Random salt so equivalent orders don't collide on-chain.
    pub salt: U256,
    pub expiration: U256,
    pub nonce: U256,
    pub fee_rate_bps: U256,
}

/// Scale a human `Decimal` amount into a `U256` scaled by `1e6` (USDC).
fn to_u256_1e6(d: Decimal) -> Result<U256> {
    let scaled = (d * Decimal::from(1_000_000u64)).round_dp(0);
    let as_u128 = scaled
        .to_u128()
        .ok_or_else(|| anyhow!("amount out of u128 range: {d}"))?;
    Ok(U256::from(as_u128))
}

/// Build the full [`Order`] struct ready for signing.
pub fn build_order(params: &OrderParams) -> Result<Order> {
    let (maker_amount, taker_amount) = if params.side == ORDER_SIDE_BUY {
        // Buy: maker sends USDC (price * size), receives outcome tokens.
        let maker = to_u256_1e6(params.price * params.size)?;
        let taker = to_u256_1e6(params.size)?;
        (maker, taker)
    } else {
        // Sell: maker sends outcome tokens, receives USDC.
        let maker = to_u256_1e6(params.size)?;
        let taker = to_u256_1e6(params.price * params.size)?;
        (maker, taker)
    };
    Ok(Order {
        salt: params.salt,
        maker: params.maker,
        signer: params.signer,
        taker: Address::ZERO,
        tokenId: params.token_id,
        makerAmount: maker_amount,
        takerAmount: taker_amount,
        expiration: params.expiration,
        nonce: params.nonce,
        feeRateBps: params.fee_rate_bps,
        side: params.side,
        signatureType: SIGNATURE_TYPE_EOA,
    })
}

/// EIP-712 digest the signer actually signs.
pub fn order_hash(order: &Order, domain: &Eip712Domain) -> B256 {
    let struct_hash = order.eip712_hash_struct();
    keccak256(
        [
            &[0x19, 0x01][..],
            domain.hash_struct().as_slice(),
            struct_hash.as_slice(),
        ]
        .concat(),
    )
}

/// Wire-shape payload the CLOB `POST /order` endpoint accepts. The field
/// names follow the CLOB REST contract, not Rust casing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(non_snake_case)]
pub struct SignedOrder {
    pub salt: String,
    pub maker: String,
    pub signer: String,
    pub taker: String,
    pub tokenId: String,
    pub makerAmount: String,
    pub takerAmount: String,
    pub expiration: String,
    pub nonce: String,
    pub feeRateBps: String,
    pub side: u8,
    pub signatureType: u8,
    /// `0x`-prefixed hex-encoded 65-byte signature.
    pub signature: String,
}

/// Sign `order` with `signer`. The resulting [`SignedOrder`] is exactly
/// what the CLOB `POST /order` endpoint expects as the `order` field of
/// its JSON body.
pub async fn sign_order(
    order: &Order,
    domain: &Eip712Domain,
    signer: &PrivateKeySigner,
) -> Result<SignedOrder> {
    let digest = order_hash(order, domain);
    let signature = signer.sign_hash(&digest).await?;
    let sig_bytes = signature.as_bytes();
    Ok(SignedOrder {
        salt: order.salt.to_string(),
        maker: format!("{:#x}", order.maker),
        signer: format!("{:#x}", order.signer),
        taker: format!("{:#x}", order.taker),
        tokenId: order.tokenId.to_string(),
        makerAmount: order.makerAmount.to_string(),
        takerAmount: order.takerAmount.to_string(),
        expiration: order.expiration.to_string(),
        nonce: order.nonce.to_string(),
        feeRateBps: order.feeRateBps.to_string(),
        side: order.side,
        signatureType: order.signatureType,
        signature: format!("0x{}", hex::encode(sig_bytes)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn scale_usdc_amount_round_trips() {
        let scaled = to_u256_1e6(dec!(1.234567)).unwrap();
        assert_eq!(scaled, U256::from(1_234_567u64));
    }

    #[test]
    fn build_buy_order_has_usdc_as_maker_amount() {
        let p = OrderParams {
            token_id: U256::from(1u8),
            maker: Address::ZERO,
            signer: Address::ZERO,
            price: dec!(0.55),
            size: dec!(100),
            side: ORDER_SIDE_BUY,
            salt: U256::ZERO,
            expiration: U256::ZERO,
            nonce: U256::ZERO,
            fee_rate_bps: U256::ZERO,
        };
        let o = build_order(&p).unwrap();
        // 0.55 * 100 = 55 USDC; scaled to 1e6 = 55_000_000.
        assert_eq!(o.makerAmount, U256::from(55_000_000u64));
        // 100 shares scaled to 1e6 = 100_000_000.
        assert_eq!(o.takerAmount, U256::from(100_000_000u64));
    }
}
