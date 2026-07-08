//! Circle CCTP v2 (USDC burn/mint).
//!
//! Source leg: fast fee tier from Iris → `approve(usdc → TokenMessengerV2)`
//! → `depositForBurn`. Destination leg: poll Iris for the attestation (its
//! `decodedMessage.nonce` is the durable `transfer_id`), then
//! `MessageTransmitterV2.receiveMessage(message, attestation)` submitted by
//! the destination executor.

use crate::{
    abi::approveCall,
    amounts::{from_base_units, to_base_units},
    iris::{IrisClient, IRIS_BASE_URL},
    received_amount, BridgeCtx, DstOutcome,
};
use alloy::{
    primitives::{B256, U256},
    sol_types::{SolCall, SolValue},
};
use anyhow::{ensure, Context, Result};
use evm::executor::TxSettlement;
use evm_types::EvmTxRequest;
use rengine_config::CctpChainConfig;
use rengine_non_wasm_types::send_changes;
use rengine_types::{
    Action, BridgeProtocol, BridgeStatus, ExecutionLabel, PendingBridge, PendingOperation,
};
use tracing::{info, warn};

const BPS_DENOM: u64 = 10_000;

#[allow(unreachable_pub)]
mod sol_abi {
    alloy::sol! {
        /// `TokenMessengerV2` (CCTP v2) entrypoint on the source chain.
        function depositForBurn(
            uint256 amount,
            uint32  destinationDomain,
            bytes32 mintRecipient,
            address burnToken,
            bytes32 destinationCaller,
            uint256 maxFee,
            uint32  minFinalityThreshold
        );

        /// `MessageTransmitterV2` (CCTP v2) entrypoint on the destination chain.
        function receiveMessage(bytes message, bytes attestation);
    }
}
use sol_abi::{depositForBurnCall, receiveMessageCall};

/// `ceil(amount * bps / 10_000)` — the burn's `maxFee`, rounded up so the
/// attestation can never stall on a fee shortfall of one base unit.
pub(crate) fn max_fee_from_bps(amount: U256, bps: u64) -> U256 {
    (amount * U256::from(bps) + U256::from(BPS_DENOM - 1)) / U256::from(BPS_DENOM)
}

fn resolve<'a>(
    ctx: &'a BridgeCtx,
    pending: &PendingBridge,
) -> Result<(&'a CctpChainConfig, &'a CctpChainConfig)> {
    ensure!(
        pending.request.symbol.as_str() == "usdc",
        "CCTP only bridges usdc, got '{}'",
        pending.request.symbol
    );
    let src = ctx
        .config
        .cctp
        .get(&pending.request.src.venue)
        .with_context(|| format!("no [bridge.cctp.{}] config", pending.request.src.venue))?;
    let dst = ctx
        .config
        .cctp
        .get(&pending.request.dst.venue)
        .with_context(|| format!("no [bridge.cctp.{}] config", pending.request.dst.venue))?;
    Ok((src, dst))
}

/// Source leg: approve + `depositForBurn`, each mined via `execute_confirmed`.
/// Returns the settlement of the burn tx (the bridge's deposit tx).
pub(crate) async fn send_source(
    ctx: &BridgeCtx,
    label: &ExecutionLabel,
    pending: &PendingBridge,
) -> Result<TxSettlement> {
    let (src_cfg, dst_cfg) = resolve(ctx, pending)?;
    let amount = to_base_units(pending.request.amount, src_cfg.usdc_decimals)?;

    let iris = IrisClient::new(ctx.http.clone(), IRIS_BASE_URL);
    let bps = iris
        .fast_fee_bps(src_cfg.domain_id, dst_cfg.domain_id)
        .await
        .context("CCTP fee quote failed")?;
    let max_fee = max_fee_from_bps(amount, bps);
    info!(%label, %amount, bps, %max_fee, "CCTP burn starting");

    let approve = EvmTxRequest {
        to: src_cfg.usdc_address,
        value: U256::ZERO,
        data: approveCall {
            spender: src_cfg.token_messenger_v2,
            amount,
        }
        .abi_encode()
        .into(),
        gas_limit: 0,
    };
    ctx.src_executor
        .execute_confirmed(label.clone(), approve.abi_encode())
        .await
        .context("CCTP approve failed")?;

    let burn = EvmTxRequest {
        to: src_cfg.token_messenger_v2,
        value: U256::ZERO,
        data: depositForBurnCall {
            amount,
            destinationDomain: dst_cfg.domain_id,
            // Funds mint straight to the destination executor's account.
            mintRecipient: ctx.dst_executor.monitored_address().into_word(),
            burnToken: src_cfg.usdc_address,
            // Zero = anyone may submit receiveMessage.
            destinationCaller: B256::ZERO,
            maxFee: max_fee,
            minFinalityThreshold: src_cfg.min_finality_threshold_fast,
        }
        .abi_encode()
        .into(),
        gas_limit: 0,
    };
    ctx.src_executor
        .execute_confirmed(label.clone(), burn.abi_encode())
        .await
        .context("CCTP depositForBurn failed")
}

/// Destination leg: attestation → nonce backfill (+ `Attested` status update)
/// → `receiveMessage` on the destination executor → received amount from the
/// mint receipt.
pub(crate) async fn complete(
    ctx: &BridgeCtx,
    label: &ExecutionLabel,
    pending: &mut PendingBridge,
    src_tx_hash: &str,
) -> Result<DstOutcome> {
    let (src_cfg, dst_cfg) = resolve(ctx, pending)?;

    let iris = IrisClient::new(ctx.http.clone(), IRIS_BASE_URL);
    let attestation = iris
        .wait_for_attestation(src_cfg.domain_id, src_tx_hash)
        .await?;

    if let Some(nonce) = &attestation.nonce {
        if pending.transfer_id.as_deref() != Some(nonce.as_str()) {
            if let Err(e) = ctx
                .repo
                .set_bridge_transfer_id(
                    BridgeProtocol::Cctp,
                    src_tx_hash.to_string(),
                    nonce.clone(),
                )
                .await
            {
                warn!(%src_tx_hash, "failed to backfill CCTP nonce: {e:#}");
            }
            pending.transfer_id = Some(nonce.clone());
        }
    }
    pending.status = BridgeStatus::Attested;
    send_changes(
        &ctx.changes_tx,
        vec![Action::SetPendingOperation(
            label.clone(),
            PendingOperation::Bridge(pending.clone()),
        )],
    );

    let redeem = EvmTxRequest {
        to: dst_cfg.message_transmitter_v2,
        value: U256::ZERO,
        data: receiveMessageCall {
            message: attestation.message.into(),
            attestation: attestation.attestation.into(),
        }
        .abi_encode()
        .into(),
        gas_limit: 0,
    };
    let settlement = ctx
        .dst_executor
        .execute_confirmed(label.clone(), redeem.abi_encode())
        .await
        .context("CCTP receiveMessage failed")?;
    info!(%label, redeem_tx = %format_args!("{:#x}", settlement.tx_hash), "CCTP redeem mined");

    let recipient = ctx.dst_executor.monitored_address();
    let received = match received_amount(
        &ctx.dst_provider,
        settlement.tx_hash,
        dst_cfg.usdc_address,
        recipient,
    )
    .await
    {
        Some(units) => match from_base_units(units, dst_cfg.usdc_decimals) {
            Ok(amount) => Some(amount),
            Err(e) => {
                warn!("received amount conversion failed: {e:#}");
                None
            }
        },
        None => None,
    };

    Ok(DstOutcome {
        dst_tx_hash: format!("{:#x}", settlement.tx_hash),
        received,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, keccak256, Address};

    #[test]
    fn max_fee_rounds_up() {
        // 1 USDC at 1 bps: 1_000_000 * 1 / 10_000 = 100 exactly.
        assert_eq!(
            max_fee_from_bps(U256::from(1_000_000u64), 1),
            U256::from(100u64)
        );
        // 123 units at 14 bps: 1722 / 10_000 → ceil = 1 (floor would be 0).
        assert_eq!(max_fee_from_bps(U256::from(123u64), 14), U256::from(1u64));
        // Zero bps → zero fee.
        assert_eq!(max_fee_from_bps(U256::from(1_000_000u64), 0), U256::ZERO);
        // Exact multiples don't round up an extra unit.
        assert_eq!(max_fee_from_bps(U256::from(10_000u64), 5), U256::from(5u64));
    }

    #[test]
    fn deposit_for_burn_calldata_layout() {
        const RECIPIENT: Address = address!("0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045");
        const USDC: Address = address!("0xaf88d065e77c8cC2239327C5EDb3A432268e5831");

        let amount = U256::from(5_000_000u64); // 5 USDC
        let bps = 1u64;
        let max_fee = max_fee_from_bps(amount, bps);
        assert_eq!(max_fee, U256::from(500u64)); // explicit maxFee math

        let mint_recipient = RECIPIENT.into_word();
        // bytes32 mintRecipient is the address left-padded with 12 zero bytes.
        assert_eq!(&mint_recipient[..12], &[0u8; 12]);
        assert_eq!(&mint_recipient[12..], RECIPIENT.as_slice());

        let call = depositForBurnCall {
            amount,
            destinationDomain: 6,
            mintRecipient: mint_recipient,
            burnToken: USDC,
            destinationCaller: B256::ZERO,
            maxFee: max_fee,
            minFinalityThreshold: 1000,
        };
        let encoded = call.abi_encode();

        // Selector = keccak256 of the canonical signature, hand-computed here.
        let expected_selector =
            &keccak256("depositForBurn(uint256,uint32,bytes32,address,bytes32,uint256,uint32)")
                [..4];
        assert_eq!(&encoded[..4], expected_selector);
        assert_eq!(&encoded[..4], depositForBurnCall::SELECTOR);
        // 7 static args → 7 words after the selector.
        assert_eq!(encoded.len(), 4 + 7 * 32);
        // Word 0: amount.
        assert_eq!(U256::from_be_slice(&encoded[4..36]), amount);
        // Word 1: destinationDomain.
        assert_eq!(U256::from_be_slice(&encoded[36..68]), U256::from(6u64));
        // Word 2: mintRecipient — left-padded address, verified byte-for-byte.
        assert_eq!(&encoded[68..80], &[0u8; 12]);
        assert_eq!(&encoded[80..100], RECIPIENT.as_slice());
        // Word 3: burnToken (address, left-padded).
        assert_eq!(&encoded[112..132], USDC.as_slice());
        // Word 4: destinationCaller = zero.
        assert_eq!(&encoded[132..164], &[0u8; 32]);
        // Word 5: maxFee.
        assert_eq!(U256::from_be_slice(&encoded[164..196]), max_fee);
        // Word 6: minFinalityThreshold.
        assert_eq!(U256::from_be_slice(&encoded[196..228]), U256::from(1000u64));

        // Round-trip.
        let decoded = depositForBurnCall::abi_decode(&encoded).expect("decode");
        assert_eq!(decoded.amount, amount);
        assert_eq!(decoded.mintRecipient, mint_recipient);
        assert_eq!(decoded.maxFee, max_fee);
    }

    #[test]
    fn receive_message_calldata_round_trips() {
        let call = receiveMessageCall {
            message: vec![0xde, 0xad].into(),
            attestation: vec![0xbe, 0xef].into(),
        };
        let encoded = call.abi_encode();
        assert_eq!(&encoded[..4], receiveMessageCall::SELECTOR);
        let decoded = receiveMessageCall::abi_decode(&encoded).expect("decode");
        assert_eq!(decoded.message.as_ref(), &[0xde, 0xad]);
        assert_eq!(decoded.attestation.as_ref(), &[0xbe, 0xef]);
    }
}
