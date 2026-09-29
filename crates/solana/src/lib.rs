//! Native Solana JSON-RPC reader.
//!
//! Deliberately built on `reqwest` + `serde_json` (no `solana-sdk`): the
//! engine only needs `getSlot`, `getMultipleAccounts` (with the returned
//! context slot), `getTokenAccountsByOwner` for both the SPL Token and
//! Token-2022 programs, paginated `getSignaturesForAddress`, `getTransaction`
//! with `maxSupportedTransactionVersion = 0` and `getBlockTime`.
//!
//! Amounts are surfaced as raw integer strings (`lamports`, token `amount`);
//! `uiAmount` / `uiAmountString` are never read — the typed structs simply do
//! not have those fields. Address text is preserved byte-for-byte (base58 is
//! case-sensitive). Nothing in this crate knows an asset's decimals; the
//! `decimals` reported by the RPC are exposed only so callers can
//! cross-check them against their own metadata.
//!
//! * [`rpc`] — JSON-RPC 2.0 client, commitment handling, error type.
//! * [`accounts`] — `jsonParsed` account payloads, SPL token accounts,
//!   Token-2022 extension classification.
//! * [`transactions`] — `getTransaction` (`json` encoding) payloads, account
//!   key resolution for versioned transactions, SPL token instruction
//!   decoding.

pub mod accounts;
pub mod rpc;
pub mod transactions;

pub use accounts::{
    classify_extensions, is_token_program, Account, AccountData, Extension, ExtensionReport,
    ExtensionSupport, ParsedData, ParsedPayload, ParsedTokenAccount, TokenAccountInfo, TokenAmount,
    TokenProgram, ASSOCIATED_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID, TOKEN_2022_PROGRAM_ID,
    TOKEN_PROGRAM_ID, TOKEN_PROGRAM_IDS,
};
pub use rpc::{
    decode_envelope, Commitment, KeyedAccount, OwnerTokenAccounts, RpcClient, RpcError,
    SignatureInfo, MAX_MULTIPLE_ACCOUNTS, MAX_SIGNATURES_LIMIT,
};
pub use transactions::{
    AddressTableLookup, AtaCreation, CompiledInstruction, InnerInstructions, LoadedAddresses,
    Message, MessageHeader, TokenBalance, TokenInstruction, TokenInstructionKind, Transaction,
    TransactionBody, TransactionMeta, TransactionVersion,
};
