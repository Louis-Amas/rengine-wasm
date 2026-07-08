//! Cross-chain bridge domain types.
//!
//! A bridge moves the engine's own inventory between EVM chains. Strategies
//! (or the manual HTTP endpoint) emit an [`crate::ExecutionRequest::Bridge`]
//! carrying a [`BridgeRequest`]; the engine resolves protocol contracts from
//! `[bridge]` config, tracks the operation in
//! `State::pending_operations`, and reserves the in-flight amount on the
//! destination via the `evm-pending-bridge-*` indicator so strategies can
//! compute `effective_balance = balance + pending_in` and not double-fire.
//!
//! Addresses are lowercase `0x…` hex strings: these types cross the WASM
//! boundary (borsh) and `rengine-types` deliberately has no alloy dependency.

use crate::{
    identifiers::EvmAccount,
    keys::{IndicatorKey, Symbol},
    primitive::Timestamp,
};
use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// Bridge protocols the engine can execute. Mirrors the set the legacy
/// engine actually used for inventory rebalancing (M0-specific protocols
/// excluded).
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BridgeProtocol {
    /// Circle CCTP v2 burn/mint (USDC only).
    Cctp,
    /// Stargate v2 over `LayerZero`.
    Stargate,
    /// `LayerZero` OFT (omnichain fungible token) `send`.
    Oft,
}

impl BridgeProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cctp => "cctp",
            Self::Stargate => "stargate",
            Self::Oft => "oft",
        }
    }
}

impl fmt::Display for BridgeProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BridgeProtocol {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "cctp" => Ok(Self::Cctp),
            "stargate" => Ok(Self::Stargate),
            "oft" => Ok(Self::Oft),
            other => Err(anyhow::anyhow!("unknown bridge protocol: {other}")),
        }
    }
}

/// What the caller asks for. Protocol contracts and token addresses are
/// resolved engine-side from `[bridge]` config — strategies never carry
/// addresses, only the venue/token vocabulary they already use.
#[derive(
    Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize,
)]
pub struct BridgeRequest {
    pub protocol: BridgeProtocol,
    /// Source-chain account; picks the executor whose funds leave.
    pub src: EvmAccount,
    /// Destination-chain account; picks where funds arrive (and, for CCTP,
    /// the executor that submits the redeem).
    pub dst: EvmAccount,
    /// Lowercase token key, e.g. `usdc`.
    pub symbol: Symbol,
    /// Amount in human units (converted with the configured token decimals).
    pub amount: Decimal,
    /// Slippage tolerance applied to the destination min-amount, in basis
    /// points.
    pub max_slippage_bps: u32,
}

/// Where an in-flight bridge currently is in its lifecycle. Completion is
/// not a status: completed (or terminally failed-before-send) operations are
/// removed from `State::pending_operations` via `Action::EndOperation`.
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BridgeStatus {
    /// Source txs handed to the executor, not yet mined.
    Submitted,
    /// Source tx mined; waiting on the cross-chain leg (attestation /
    /// `LayerZero` delivery).
    SourceConfirmed,
    /// CCTP only: attestation fetched, redeem in flight on the destination.
    Attested,
}

/// A bridge the engine has dispatched and whose funds have not yet arrived
/// on the destination chain. Durable: deposits are persisted as
/// `bridge_event` rows, and on restart pending operations are rebuilt from
/// them and driven to completion by restore tasks.
#[derive(
    Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize,
)]
pub struct PendingBridge {
    pub request: BridgeRequest,
    /// Quoted amount expected on the destination, human units. This is the
    /// amount reserved on the destination's `evm-pending-bridge-*` indicator
    /// while the bridge is in flight.
    pub expected_amount_out: Decimal,
    pub status: BridgeStatus,
    /// Source-chain transaction hash (`0x…`), set once mined.
    pub src_tx_hash: Option<String>,
    /// Durable cross-chain correlation id: CCTP nonce / `LayerZero` guid.
    pub transfer_id: Option<String>,
    /// `evm-pending-bridge-*` indicator the engine reserved
    /// `expected_amount_out` on when the operation was inserted. Resolved
    /// once at dispatch/restore (it needs executor + bridge config) and kept
    /// immutable across status updates so the release on `EndOperation` is
    /// always balanced. `None` when resolution failed — then nothing was
    /// reserved and nothing is released.
    pub dst_indicator_key: Option<IndicatorKey>,
    pub started_at: Timestamp,
}

/// An in-flight multi-step operation keyed by `ExecutionLabel` in
/// `State::pending_operations`. An enum (not a struct) so non-bridge
/// operations — CEX withdrawals, mint/redeem flows — can be added without
/// reshaping state.
#[derive(
    Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize,
)]
pub enum PendingOperation {
    Bridge(PendingBridge),
}

impl PendingOperation {
    /// Amount reserved on the destination indicator while this operation is
    /// in flight, together with the account it lands on.
    pub const fn bridge(&self) -> &PendingBridge {
        match self {
            Self::Bridge(b) => b,
        }
    }
}

/// Indicator key on which the in-flight destination amount is reserved.
/// Mirrors the generic balance multicall's
/// `evm-balance-{chain_id}-{account}-{token}` shape so strategies can pair
/// the two: `effective = evm-balance-… + evm-pending-bridge-…`.
pub fn pending_bridge_indicator_key(
    chain_id: u64,
    account: &str,
    token: &str,
) -> IndicatorKey {
    format!("evm-pending-bridge-{chain_id}-{account}-{token}").into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_request() -> BridgeRequest {
        BridgeRequest {
            protocol: BridgeProtocol::Cctp,
            src: EvmAccount {
                venue: "arbitrum".into(),
                account_id: "default".into(),
            },
            dst: EvmAccount {
                venue: "base".into(),
                account_id: "default".into(),
            },
            symbol: "usdc".into(),
            amount: Decimal::new(1_000_000, 2),
            max_slippage_bps: 30,
        }
    }

    #[test]
    fn bridge_request_borsh_round_trip() {
        let req = sample_request();
        let bytes = borsh::to_vec(&req).expect("serialize");
        let back: BridgeRequest = borsh::from_slice(&bytes).expect("deserialize");
        assert_eq!(req, back);
    }

    #[test]
    fn pending_operation_borsh_round_trip() {
        let op = PendingOperation::Bridge(PendingBridge {
            request: sample_request(),
            expected_amount_out: Decimal::new(999_000, 2),
            status: BridgeStatus::SourceConfirmed,
            src_tx_hash: Some("0xabc".to_string()),
            transfer_id: None,
            dst_indicator_key: Some("evm-pending-bridge-8453-0xdead-0xbeef".into()),
            started_at: Timestamp::now(),
        });
        let bytes = borsh::to_vec(&op).expect("serialize");
        let back: PendingOperation = borsh::from_slice(&bytes).expect("deserialize");
        assert_eq!(op, back);
    }

    #[test]
    fn protocol_string_round_trip() {
        for p in [
            BridgeProtocol::Cctp,
            BridgeProtocol::Stargate,
            BridgeProtocol::Oft,
        ] {
            assert_eq!(p.as_str().parse::<BridgeProtocol>().unwrap(), p);
        }
    }

    #[test]
    fn indicator_key_shape_matches_balance_keys() {
        let key = pending_bridge_indicator_key(8453, "0xdead", "0xbeef");
        assert_eq!(key.as_str(), "evm-pending-bridge-8453-0xdead-0xbeef");
    }
}
