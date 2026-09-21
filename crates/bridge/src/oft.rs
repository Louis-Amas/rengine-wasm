//! `LayerZero` V2 OFT (omnichain fungible token) `send`.
//!
//! Source leg: build `SendParam` (Type-3 extraOptions carrying executor
//! lzReceive gas, byte layout identical to the legacy engine), `quoteSend`
//! `eth_call` on the source-chain OFT contract, approve the OFT adapter when
//! the OFT is not the token itself, then `send{value: nativeFee}`. Delivery
//! tracking is the shared `LayerZero` scan poller.

use crate::{
    abi::approveCall, lzscan::complete_via_lzscan, BridgeCtx, DstOutcome,
};
use alloy::{
    primitives::{Address, Bytes, U256},
    providers::Provider,
    rpc::types::TransactionRequest,
    sol_types::{SolCall, SolValue},
};
use anyhow::{anyhow, ensure, Context, Result};
use evm::executor::TxSettlement;
use evm_types::EvmTxRequest;
use rengine_config::{OftChainConfig, OftTokenConfig};
use rengine_types::{ExecutionLabel, PendingBridge};
use std::time::Duration;
use tokio::time::timeout;
use tracing::info;

#[allow(unreachable_pub)]
mod sol_abi {
    alloy::sol! {
        struct SendParam {
            uint32  dstEid;
            bytes32 to;
            uint256 amountLD;
            uint256 minAmountLD;
            bytes   extraOptions;
            bytes   composeMsg;
            bytes   oftCmd;
        }

        struct MessagingFee {
            uint256 nativeFee;
            uint256 lzTokenFee;
        }

        interface IOFT {
            function quoteSend(SendParam calldata _sendParam, bool _payInLzToken)
                external view returns (MessagingFee fee);

            function send(SendParam calldata _sendParam, MessagingFee calldata _fee, address _refundAddress)
                external payable returns (bytes memory messagingReceipt, bytes memory oftReceipt);
        }
    }
}
use sol_abi::{MessagingFee, SendParam, IOFT};

const BPS_DENOM: u64 = 10_000;
/// +10% on the configured destination lzReceive gas (mirrors legacy).
const LZ_EXECUTOR_GAS_BUFFER_BPS: u128 = 1_000;
/// +5% on the quoted native fee (mirrors legacy); the refund address gets
/// any excess back.
const LZ_FEE_SURCHARGE_BPS: u64 = 500;
const QUOTE_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Type-3 options header (uint16).
const TYPE_3: u16 = 3;
/// Executor worker id.
const WORKER_ID_EXECUTOR: u8 = 1;
/// Option type for lzReceive gas.
const OPTION_TYPE_LZRECEIVE: u8 = 1;

/// `LayerZero` V2 Type-3 `extraOptions` for executor lzReceive gas.
///
/// Packed layout (identical to the legacy builder):
/// ```text
/// [0..2]   uint16  type (3)
/// [2]      uint8   workerId (1 = executor)
/// [3..5]   uint16  optionLength (17, or 33 with value)
/// [5]      uint8   optionType (1 = lzReceive)
/// [6..22]  uint128 gas
/// [22..38] uint128 value (only when > 0)
/// ```
pub(crate) fn build_extra_options_executor_lzreceive(gas: u128, value: u128) -> Bytes {
    let value = (value > 0).then_some(value);
    let option_length: u16 = if value.is_some() { 33 } else { 17 };
    let mut buf = Vec::with_capacity(38);
    buf.extend_from_slice(&TYPE_3.to_be_bytes());
    buf.push(WORKER_ID_EXECUTOR);
    buf.extend_from_slice(&option_length.to_be_bytes());
    buf.push(OPTION_TYPE_LZRECEIVE);
    buf.extend_from_slice(&gas.to_be_bytes());
    if let Some(value) = value {
        buf.extend_from_slice(&value.to_be_bytes());
    }
    Bytes::from(buf)
}

/// `amount * (10_000 - slippage_bps) / 10_000`.
pub(crate) fn min_amount_ld(amount: U256, slippage_bps: u32) -> Result<U256> {
    ensure!(
        u64::from(slippage_bps) <= BPS_DENOM,
        "slippage {slippage_bps} bps exceeds 100%"
    );
    Ok(amount * U256::from(BPS_DENOM - u64::from(slippage_bps)) / U256::from(BPS_DENOM))
}

/// Configured destination lzReceive gas with the legacy +10% buffer.
pub(crate) const fn buffered_lzreceive_gas(gas: u64) -> u128 {
    gas as u128 * (10_000 + LZ_EXECUTOR_GAS_BUFFER_BPS) / 10_000
}

fn apply_fee_surcharge(fee: U256) -> U256 {
    fee * U256::from(BPS_DENOM + LZ_FEE_SURCHARGE_BPS) / U256::from(BPS_DENOM)
}

pub(crate) fn build_send_param(
    dst_eid: u32,
    recipient: Address,
    amount_ld: U256,
    min_amount_ld: U256,
    lzreceive_gas: u128,
) -> SendParam {
    SendParam {
        dstEid: dst_eid,
        to: recipient.into_word(),
        amountLD: amount_ld,
        minAmountLD: min_amount_ld,
        extraOptions: build_extra_options_executor_lzreceive(lzreceive_gas, 0),
        composeMsg: Bytes::new(),
        oftCmd: Bytes::new(),
    }
}

struct Resolved<'a> {
    dst_chain: &'a OftChainConfig,
    src_token: &'a OftTokenConfig,
    dst_token: &'a OftTokenConfig,
}

fn resolve<'a>(ctx: &'a BridgeCtx, pending: &PendingBridge) -> Result<Resolved<'a>> {
    let src_venue = &pending.request.src.venue;
    let dst_venue = &pending.request.dst.venue;
    let symbol = &pending.request.symbol;
    let src_chain = ctx
        .config
        .oft
        .get(src_venue)
        .with_context(|| format!("no [bridge.oft.{src_venue}] config"))?;
    let dst_chain = ctx
        .config
        .oft
        .get(dst_venue)
        .with_context(|| format!("no [bridge.oft.{dst_venue}] config"))?;
    let src_token = src_chain
        .tokens
        .get(symbol)
        .with_context(|| format!("no [bridge.oft.{src_venue}.tokens.{symbol}] config"))?;
    let dst_token = dst_chain
        .tokens
        .get(symbol)
        .with_context(|| format!("no [bridge.oft.{dst_venue}.tokens.{symbol}] config"))?;
    Ok(Resolved {
        dst_chain,
        src_token,
        dst_token,
    })
}

/// `quoteSend(sendParam, false)` as an `eth_call` on the source-chain OFT
/// contract, with the legacy fee surcharge applied to the native fee.
async fn quote_send(
    ctx: &BridgeCtx,
    oft_contract: Address,
    send_param: &SendParam,
) -> Result<MessagingFee> {
    let calldata: Bytes = IOFT::quoteSendCall {
        _sendParam: send_param.clone(),
        _payInLzToken: false,
    }
    .abi_encode()
    .into();
    let call = TransactionRequest::default()
        .to(oft_contract)
        .input(calldata.into());
    let output = timeout(QUOTE_SEND_TIMEOUT, ctx.src_provider.call(call))
        .await
        .map_err(|_| {
            anyhow!(
                "OFT quoteSend timed out after {QUOTE_SEND_TIMEOUT:?} | oft_contract={oft_contract}"
            )
        })?
        .map_err(|e| anyhow!("OFT quoteSend call failed: {e} | oft_contract={oft_contract}"))?;
    let fee = IOFT::quoteSendCall::abi_decode_returns(&output).context("decode MessagingFee")?;
    Ok(MessagingFee {
        nativeFee: apply_fee_surcharge(fee.nativeFee),
        lzTokenFee: fee.lzTokenFee,
    })
}

/// Source leg: quote → (approvals) → `send{value: nativeFee}`, each mined via
/// `execute_confirmed`. Returns the settlement of the send tx.
pub(crate) async fn send_source(
    ctx: &BridgeCtx,
    label: &ExecutionLabel,
    pending: &PendingBridge,
) -> Result<TxSettlement> {
    let resolved = resolve(ctx, pending)?;
    let amount_ld = evm_types::decimal_to_u256_with_scale(
        pending.request.amount,
        u32::from(resolved.src_token.decimals),
    )?;
    let min_amount = min_amount_ld(amount_ld, pending.request.max_slippage_bps)?;

    let send_param = build_send_param(
        resolved.dst_chain.eid,
        ctx.dst_executor.monitored_address(),
        amount_ld,
        min_amount,
        buffered_lzreceive_gas(resolved.src_token.dst_lzreceive_gas),
    );
    let fee = quote_send(ctx, resolved.src_token.oft_contract, &send_param).await?;
    info!(
        %label,
        dst_eid = resolved.dst_chain.eid,
        %amount_ld,
        native_fee = %fee.nativeFee,
        "OFT send starting"
    );

    // Adapter pattern: approval only when the OFT contract is not the token
    // itself. USDT-family tokens additionally require clearing to 0 first.
    if resolved.src_token.address != resolved.src_token.oft_contract {
        let symbol = pending.request.symbol.as_str();
        if symbol == "usdt" || symbol == "usdt0" {
            let clear = EvmTxRequest {
                to: resolved.src_token.address,
                value: U256::ZERO,
                data: approveCall {
                    spender: resolved.src_token.oft_contract,
                    amount: U256::ZERO,
                }
                .abi_encode()
                .into(),
                gas_limit: 0,
            };
            ctx.src_executor
                .execute_confirmed(label.clone(), clear.abi_encode())
                .await
                .context("OFT zero-clear approve failed")?;
        }
        let approve = EvmTxRequest {
            to: resolved.src_token.address,
            value: U256::ZERO,
            data: approveCall {
                spender: resolved.src_token.oft_contract,
                amount: amount_ld,
            }
            .abi_encode()
            .into(),
            gas_limit: 0,
        };
        ctx.src_executor
            .execute_confirmed(label.clone(), approve.abi_encode())
            .await
            .context("OFT approve failed")?;
    }

    let send = EvmTxRequest {
        to: resolved.src_token.oft_contract,
        value: fee.nativeFee,
        data: IOFT::sendCall {
            _sendParam: send_param,
            _fee: fee,
            _refundAddress: ctx.src_executor.monitored_address(),
        }
        .abi_encode()
        .into(),
        gas_limit: 0,
    };
    ctx.src_executor
        .execute_confirmed(label.clone(), send.abi_encode())
        .await
        .context("OFT send failed")
}

/// Destination leg: shared `LayerZero` scan wait + received-amount decode
/// against the destination underlying token.
pub(crate) async fn complete(
    ctx: &BridgeCtx,
    pending: &mut PendingBridge,
    src_tx_hash: &str,
) -> Result<DstOutcome> {
    let (dst_token_address, dst_token_decimals) = {
        let resolved = resolve(ctx, pending)?;
        (resolved.dst_token.address, resolved.dst_token.decimals)
    };
    complete_via_lzscan(
        ctx,
        pending,
        src_tx_hash,
        dst_token_address,
        dst_token_decimals,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::{hex, primitives::address};

    #[test]
    fn extra_options_gas_only_matches_legacy_layout() {
        let gas: u128 = 200_000;
        let options = build_extra_options_executor_lzreceive(gas, 0);
        let b = options.as_ref();
        // header: uint16(3)
        assert_eq!(u16::from_be_bytes([b[0], b[1]]), 3);
        // workerId
        assert_eq!(b[2], WORKER_ID_EXECUTOR);
        // option length = 1 (optionType) + 16 (gas) = 17
        assert_eq!(u16::from_be_bytes([b[3], b[4]]), 17);
        // optionType
        assert_eq!(b[5], OPTION_TYPE_LZRECEIVE);
        // gas big-endian u128
        assert_eq!(
            u128::from_be_bytes(b[6..22].try_into().expect("16 bytes")),
            gas
        );
        // total length: 2 + 1 + 2 + 1 + 16 = 22
        assert_eq!(b.len(), 22);
        // exact bytes for gas = 200_000 (0x030d40)
        assert_eq!(
            hex::encode(b),
            "00030100110100000000000000000000000000030d40"
        );
    }

    #[test]
    fn extra_options_with_value_extends_to_33() {
        let options = build_extra_options_executor_lzreceive(200_000, 7);
        let b = options.as_ref();
        assert_eq!(u16::from_be_bytes([b[3], b[4]]), 33);
        assert_eq!(
            u128::from_be_bytes(b[22..38].try_into().expect("16 bytes")),
            7
        );
        assert_eq!(b.len(), 38);
    }

    #[test]
    fn min_amount_applies_slippage_bps() {
        let amount = U256::from(5_000_000u64);
        assert_eq!(
            min_amount_ld(amount, 100).expect("1%"),
            U256::from(4_950_000u64)
        );
        assert_eq!(min_amount_ld(amount, 0).expect("0"), amount);
        assert!(min_amount_ld(amount, 10_001).is_err());
    }

    #[test]
    fn gas_buffer_is_ten_percent() {
        assert_eq!(buffered_lzreceive_gas(200_000), 220_000);
    }

    #[test]
    fn send_calldata_round_trips() {
        let recipient = address!("0x000000000000000000000000000000000000dEaD");
        let refund = address!("0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045");
        let send_param = build_send_param(
            30110,
            recipient,
            U256::from(5_000_000u64),
            U256::from(4_900_000u64),
            200_000,
        );
        // bytes32 recipient is left-padded.
        assert_eq!(&send_param.to[..12], &[0u8; 12]);
        assert_eq!(&send_param.to[12..], recipient.as_slice());

        let fee = MessagingFee {
            nativeFee: U256::from(100_000_000_000_000u64),
            lzTokenFee: U256::ZERO,
        };
        let calldata = IOFT::sendCall {
            _sendParam: send_param,
            _fee: fee,
            _refundAddress: refund,
        }
        .abi_encode();
        let decoded = IOFT::sendCall::abi_decode(&calldata).expect("decode");
        assert_eq!(decoded._sendParam.dstEid, 30110);
        assert_eq!(
            decoded._sendParam.extraOptions,
            build_extra_options_executor_lzreceive(200_000, 0)
        );
        assert_eq!(decoded._fee.nativeFee, U256::from(100_000_000_000_000u64));
        assert_eq!(decoded._refundAddress, refund);
    }

    #[test]
    fn fee_surcharge_is_five_percent() {
        assert_eq!(
            apply_fee_surcharge(U256::from(10_000u64)),
            U256::from(10_500u64)
        );
    }
}
