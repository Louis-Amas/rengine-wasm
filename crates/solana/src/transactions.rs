//! `getTransaction` payloads (`json` encoding, `maxSupportedTransactionVersion
//! = 0`).
//!
//! Account indexes in `meta.preTokenBalances` / `postTokenBalances` and in
//! compiled instructions refer to the *full* key list: the static
//! `message.accountKeys` followed by `meta.loadedAddresses.writable` and then
//! `meta.loadedAddresses.readonly` (versioned transactions). Use
//! [`Transaction::account_keys`] / [`Transaction::account_key`] rather than
//! indexing `message.accountKeys` directly.

use crate::accounts::{TokenAmount, TokenProgram, ASSOCIATED_TOKEN_PROGRAM_ID};
use rengine_types::relay::asset::base58;
use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Transaction {
    pub slot: u64,
    /// Unix seconds of the block; `null` when the node has no timestamp.
    #[serde(default)]
    pub block_time: Option<i64>,
    /// `null` on some archival nodes for very old transactions.
    #[serde(default)]
    pub meta: Option<TransactionMeta>,
    pub transaction: TransactionBody,
    /// `"legacy"` or a version number (`0`). Absent on legacy-only nodes.
    #[serde(default)]
    pub version: Option<TransactionVersion>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum TransactionVersion {
    Legacy(String),
    Number(u8),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TransactionMeta {
    /// `null` on success; a `TransactionError` object otherwise.
    #[serde(default)]
    pub err: Option<Value>,
    /// Lamports charged to the fee payer (`accountKeys[0]`); charged for
    /// failed transactions too.
    pub fee: u64,
    /// Lamports per account index before / after the transaction.
    pub pre_balances: Vec<u64>,
    pub post_balances: Vec<u64>,
    #[serde(default)]
    pub pre_token_balances: Option<Vec<TokenBalance>>,
    #[serde(default)]
    pub post_token_balances: Option<Vec<TokenBalance>>,
    /// `null` when the node did not record inner instructions.
    #[serde(default)]
    pub inner_instructions: Option<Vec<InnerInstructions>>,
    /// Address-lookup-table resolutions for versioned transactions.
    #[serde(default)]
    pub loaded_addresses: Option<LoadedAddresses>,
    #[serde(default)]
    pub log_messages: Option<Vec<String>>,
    #[serde(default)]
    pub compute_units_consumed: Option<u64>,
}

impl TransactionMeta {
    pub const fn succeeded(&self) -> bool {
        self.err.is_none()
    }

    pub fn pre_token_balances(&self) -> &[TokenBalance] {
        self.pre_token_balances.as_deref().unwrap_or(&[])
    }

    pub fn post_token_balances(&self) -> &[TokenBalance] {
        self.post_token_balances.as_deref().unwrap_or(&[])
    }
}

/// `preTokenBalances[]` / `postTokenBalances[]` element.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenBalance {
    /// Index into the full account key list.
    pub account_index: u32,
    pub mint: String,
    /// Token-account owner; absent on very old nodes.
    #[serde(default)]
    pub owner: Option<String>,
    /// Token program owning the account; absent on old nodes.
    #[serde(default)]
    pub program_id: Option<String>,
    pub ui_token_amount: TokenAmount,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InnerInstructions {
    /// Index of the top-level instruction these were invoked by.
    pub index: u32,
    pub instructions: Vec<CompiledInstruction>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CompiledInstruction {
    pub program_id_index: u32,
    /// Indexes into the full account key list.
    pub accounts: Vec<u32>,
    /// Base58 instruction data (`""` for no data).
    pub data: String,
    #[serde(default)]
    pub stack_height: Option<u32>,
}

impl CompiledInstruction {
    pub fn data_bytes(&self) -> Result<Vec<u8>, base58::InvalidBase58> {
        if self.data.is_empty() {
            return Ok(Vec::new());
        }
        base58::decode(&self.data)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LoadedAddresses {
    pub writable: Vec<String>,
    pub readonly: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TransactionBody {
    pub message: Message,
    /// `signatures[0]` is the transaction id.
    pub signatures: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    /// Static keys only; see [`Transaction::account_keys`].
    pub account_keys: Vec<String>,
    pub instructions: Vec<CompiledInstruction>,
    #[serde(default)]
    pub address_table_lookups: Option<Vec<AddressTableLookup>>,
    #[serde(default)]
    pub header: Option<MessageHeader>,
    #[serde(default)]
    pub recent_blockhash: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AddressTableLookup {
    pub account_key: String,
    pub writable_indexes: Vec<u32>,
    pub readonly_indexes: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MessageHeader {
    pub num_required_signatures: u8,
    pub num_readonly_signed_accounts: u8,
    pub num_readonly_unsigned_accounts: u8,
}

/// SPL Token / Token-2022 instruction discriminators this reader
/// understands (shared by both programs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenInstructionKind {
    InitializeAccount,
    InitializeAccount2,
    InitializeAccount3,
    Transfer { amount: u64 },
    TransferChecked { amount: u64 },
    CloseAccount,
    SyncNative,
    Other(u8),
}

/// A decoded SPL token instruction with its accounts resolved to pubkeys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenInstruction {
    pub program: TokenProgram,
    pub kind: TokenInstructionKind,
    /// Account pubkeys in instruction order.
    pub accounts: Vec<String>,
    /// True when invoked via CPI (from `meta.innerInstructions`).
    pub inner: bool,
}

impl TokenInstruction {
    /// First account: the token account for init/close/sync, the source for
    /// transfers.
    pub fn target(&self) -> Option<&str> {
        self.accounts.first().map(String::as_str)
    }

    /// Destination account for transfers and closes (`None` for other
    /// kinds).
    pub fn destination(&self) -> Option<&str> {
        let index = match self.kind {
            TokenInstructionKind::Transfer { .. } | TokenInstructionKind::CloseAccount => 1,
            // source, mint, destination, authority
            TokenInstructionKind::TransferChecked { .. } => 2,
            _ => return None,
        };
        self.accounts.get(index).map(String::as_str)
    }
}

/// Associated-token-account creation (`Create` / `CreateIdempotent`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtaCreation {
    /// Funding account (pays rent).
    pub payer: String,
    /// The associated token account.
    pub account: String,
    pub owner: String,
    pub mint: String,
    pub inner: bool,
}

impl Transaction {
    /// Transaction id.
    pub fn signature(&self) -> Option<&str> {
        self.transaction.signatures.first().map(String::as_str)
    }

    /// Full key list: static keys, then loaded writable, then loaded
    /// readonly addresses.
    pub fn account_keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = self
            .transaction
            .message
            .account_keys
            .iter()
            .map(String::as_str)
            .collect();
        if let Some(loaded) = self.meta.as_ref().and_then(|m| m.loaded_addresses.as_ref()) {
            keys.extend(loaded.writable.iter().map(String::as_str));
            keys.extend(loaded.readonly.iter().map(String::as_str));
        }
        keys
    }

    pub fn account_key(&self, index: u32) -> Option<&str> {
        let index = usize::try_from(index).ok()?;
        let statics = &self.transaction.message.account_keys;
        if let Some(key) = statics.get(index) {
            return Some(key.as_str());
        }
        let loaded = self.meta.as_ref()?.loaded_addresses.as_ref()?;
        let index = index - statics.len();
        if let Some(key) = loaded.writable.get(index) {
            return Some(key.as_str());
        }
        loaded
            .readonly
            .get(index - loaded.writable.len())
            .map(String::as_str)
    }

    /// Position of `pubkey` in the full key list.
    pub fn account_index(&self, pubkey: &str) -> Option<u32> {
        self.account_keys()
            .iter()
            .position(|k| *k == pubkey)
            .and_then(|i| u32::try_from(i).ok())
    }

    /// `accountKeys[0]` pays the fee.
    pub fn fee_payer(&self) -> Option<&str> {
        self.transaction
            .message
            .account_keys
            .first()
            .map(String::as_str)
    }

    /// `None` when `meta` is missing (status unknown).
    pub fn succeeded(&self) -> Option<bool> {
        self.meta.as_ref().map(TransactionMeta::succeeded)
    }

    /// True for `version: 0` (address-table lookups possible).
    pub const fn is_versioned(&self) -> bool {
        matches!(self.version, Some(TransactionVersion::Number(_)))
    }

    /// Versioned transaction whose loaded addresses the node did not return
    /// (indexes past the static keys cannot be resolved).
    pub fn loaded_addresses_missing(&self) -> bool {
        let lookups = self
            .transaction
            .message
            .address_table_lookups
            .as_ref()
            .is_some_and(|l| !l.is_empty());
        lookups
            && self
                .meta
                .as_ref()
                .is_none_or(|m| m.loaded_addresses.is_none())
    }

    /// Top-level instructions followed by inner instructions, each tagged
    /// with whether it is inner.
    fn all_instructions(&self) -> impl Iterator<Item = (&CompiledInstruction, bool)> {
        let top = self
            .transaction
            .message
            .instructions
            .iter()
            .map(|ix| (ix, false));
        let inner = self
            .meta
            .iter()
            .filter_map(|m| m.inner_instructions.as_ref())
            .flatten()
            .flat_map(|group| group.instructions.iter().map(|ix| (ix, true)));
        top.chain(inner)
    }

    fn resolve_accounts(&self, ix: &CompiledInstruction) -> Option<Vec<String>> {
        ix.accounts
            .iter()
            .map(|i| self.account_key(*i).map(str::to_string))
            .collect()
    }

    /// Every SPL Token / Token-2022 instruction (top-level and inner) with
    /// resolvable accounts and decodable data.
    pub fn token_instructions(&self) -> Vec<TokenInstruction> {
        self.all_instructions()
            .filter_map(|(ix, inner)| {
                let program = TokenProgram::from_id(self.account_key(ix.program_id_index)?)?;
                let data = ix.data_bytes().ok()?;
                let kind = decode_token_instruction(&data)?;
                let accounts = self.resolve_accounts(ix)?;
                Some(TokenInstruction {
                    program,
                    kind,
                    accounts,
                    inner,
                })
            })
            .collect()
    }

    /// Associated token accounts created in this transaction.
    pub fn ata_creations(&self) -> Vec<AtaCreation> {
        self.all_instructions()
            .filter_map(|(ix, inner)| {
                if self.account_key(ix.program_id_index)? != ASSOCIATED_TOKEN_PROGRAM_ID {
                    return None;
                }
                let data = ix.data_bytes().ok()?;
                // `Create` (no data or `[0]`) and `CreateIdempotent` (`[1]`);
                // `RecoverNested` (`[2]`) has a different account layout.
                if !(data.is_empty() || data == [0] || data == [1]) {
                    return None;
                }
                let accounts = self.resolve_accounts(ix)?;
                if accounts.len() < 4 {
                    return None;
                }
                Some(AtaCreation {
                    payer: accounts[0].clone(),
                    account: accounts[1].clone(),
                    owner: accounts[2].clone(),
                    mint: accounts[3].clone(),
                    inner,
                })
            })
            .collect()
    }
}

fn read_u64_le(bytes: &[u8]) -> Option<u64> {
    bytes.get(..8).map(|b| {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(b);
        u64::from_le_bytes(buf)
    })
}

/// Decode the discriminator (and amount where present) of an SPL token
/// instruction. `None` for empty data.
pub fn decode_token_instruction(data: &[u8]) -> Option<TokenInstructionKind> {
    let (&tag, rest) = data.split_first()?;
    Some(match tag {
        1 => TokenInstructionKind::InitializeAccount,
        3 => TokenInstructionKind::Transfer {
            amount: read_u64_le(rest)?,
        },
        9 => TokenInstructionKind::CloseAccount,
        12 => TokenInstructionKind::TransferChecked {
            amount: read_u64_le(rest)?,
        },
        16 => TokenInstructionKind::InitializeAccount2,
        17 => TokenInstructionKind::SyncNative,
        18 => TokenInstructionKind::InitializeAccount3,
        other => TokenInstructionKind::Other(other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_token_discriminators() {
        assert_eq!(
            decode_token_instruction(&[3, 0xa0, 0x25, 0x26, 0, 0, 0, 0, 0]),
            Some(TokenInstructionKind::Transfer { amount: 2_500_000 })
        );
        assert_eq!(
            decode_token_instruction(&[12, 0xc0, 0xcf, 0x6a, 0, 0, 0, 0, 0, 6]),
            Some(TokenInstructionKind::TransferChecked { amount: 7_000_000 })
        );
        assert_eq!(
            decode_token_instruction(&[17]),
            Some(TokenInstructionKind::SyncNative)
        );
        assert_eq!(
            decode_token_instruction(&[9]),
            Some(TokenInstructionKind::CloseAccount)
        );
        assert_eq!(
            decode_token_instruction(&[18, 0, 0]),
            Some(TokenInstructionKind::InitializeAccount3)
        );
        assert_eq!(
            decode_token_instruction(&[7, 1]),
            Some(TokenInstructionKind::Other(7))
        );
        assert_eq!(decode_token_instruction(&[]), None);
        assert_eq!(
            decode_token_instruction(&[3, 1, 2]),
            None,
            "truncated amount"
        );
    }

    #[test]
    fn compiled_data_is_base58() {
        let ix = CompiledInstruction {
            program_id_index: 0,
            accounts: vec![],
            data: "3gFAscqFEt1m".to_string(),
            stack_height: None,
        };
        assert_eq!(
            ix.data_bytes().unwrap(),
            vec![3, 0xa0, 0x25, 0x26, 0, 0, 0, 0, 0]
        );
        let empty = CompiledInstruction {
            data: String::new(),
            ..ix.clone()
        };
        assert_eq!(empty.data_bytes().unwrap(), Vec::<u8>::new());
        let bad = CompiledInstruction {
            data: "0OIl".to_string(),
            ..ix
        };
        assert!(bad.data_bytes().is_err());
    }
}
