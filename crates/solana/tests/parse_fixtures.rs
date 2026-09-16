//! Typed decoding of hand-written, realistic RPC payloads. These fixtures are
//! shared with the `relay` crate's Solana adapter tests.

use serde_json::Value;
use solana::{
    decode_envelope, Account, AccountData, KeyedAccount, SignatureInfo, TokenInstructionKind,
    TokenProgram, Transaction, TransactionVersion, ASSOCIATED_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID,
    TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID,
};
use std::fs;

const WALLET: &str = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const WSOL: &str = "So11111111111111111111111111111111111111112";
const WALLET_USDC_ATA: &str = "DvhxsPspzLgWyEzqZcdstEduhuMAsSC5SHwHDCZu8xby";
const WALLET_USDC_AUX: &str = "B6BU63dfYcVtpjnsL9EHtTHzDuF9QgFyBGCKXXcMDT5S";
const WALLET_WSOL_ATA: &str = "BqNDK5DQYvKShAZYMrueCuwdxm2b5zxP4yADJU3xp8xX";
const COUNTERPARTY_USDC_ATA: &str = "56qwUVfhCC8ZAtcPFSVU5usDVdE89odxh7xU5crHXx7a";

fn tx(name: &str) -> Transaction {
    let path = format!("{}/tests/fixtures/{name}.json", env!("CARGO_MANIFEST_DIR"));
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}.json", env!("CARGO_MANIFEST_DIR"));
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn legacy_transfer_between_two_accounts_of_one_owner() {
    let tx = tx("tx_transfer_two_token_accounts");
    assert_eq!(tx.slot, 290_100_000);
    assert_eq!(tx.block_time, Some(1_726_400_000));
    assert_eq!(
        tx.version,
        Some(TransactionVersion::Legacy("legacy".into()))
    );
    assert!(!tx.is_versioned());
    assert_eq!(tx.fee_payer(), Some(WALLET));
    assert_eq!(tx.succeeded(), Some(true));
    let meta = tx.meta.as_ref().unwrap();
    assert_eq!(meta.fee, 5200);
    assert_eq!(meta.pre_balances[0] - meta.post_balances[0], 5200);
    // Raw strings only; the `uiAmount` fields in the fixture are ignored.
    let pre: Vec<&str> = meta
        .pre_token_balances()
        .iter()
        .map(|b| b.ui_token_amount.amount.as_str())
        .collect();
    assert_eq!(pre, ["4000000", "1000000"]);
    let post: Vec<&str> = meta
        .post_token_balances()
        .iter()
        .map(|b| b.ui_token_amount.amount.as_str())
        .collect();
    assert_eq!(post, ["1500000", "3500000"]);
    assert!(meta
        .post_token_balances()
        .iter()
        .all(|b| b.owner.as_deref() == Some(WALLET) && b.mint == USDC));

    let ixs = tx.token_instructions();
    assert_eq!(ixs.len(), 1);
    assert_eq!(ixs[0].program, TokenProgram::Token);
    assert_eq!(
        ixs[0].kind,
        TokenInstructionKind::Transfer { amount: 2_500_000 }
    );
    assert_eq!(ixs[0].target(), Some(WALLET_USDC_AUX));
    assert_eq!(ixs[0].destination(), Some(WALLET_USDC_ATA));
    assert!(!ixs[0].inner);
    assert!(tx.ata_creations().is_empty());
}

#[test]
fn wrap_sol_has_system_transfer_and_sync_native() {
    let tx = tx("tx_wrap_sol");
    let meta = tx.meta.as_ref().unwrap();
    assert_eq!(meta.fee, 5000);
    assert_eq!(tx.account_index(WALLET), Some(0));
    assert_eq!(tx.account_index(WALLET_WSOL_ATA), Some(1));
    assert_eq!(
        meta.pre_balances[0] - meta.post_balances[0],
        250_000_000 + 5000
    );
    assert_eq!(meta.post_balances[1] - meta.pre_balances[1], 250_000_000);
    let wsol = &meta.post_token_balances()[0];
    assert_eq!(wsol.mint, WSOL);
    assert_eq!(wsol.ui_token_amount.amount, "350000000");
    assert_eq!(wsol.ui_token_amount.decimals, 9);
    let ixs = tx.token_instructions();
    assert_eq!(ixs.len(), 1);
    assert_eq!(ixs[0].kind, TokenInstructionKind::SyncNative);
    assert_eq!(ixs[0].target(), Some(WALLET_WSOL_ATA));
    assert_eq!(tx.account_key(2), Some(SYSTEM_PROGRAM_ID));
}

#[test]
fn ata_creation_decodes_inner_instructions() {
    let tx = tx("tx_create_ata");
    let meta = tx.meta.as_ref().unwrap();
    assert!(meta.pre_token_balances().is_empty());
    assert_eq!(meta.post_token_balances().len(), 1);
    assert_eq!(meta.pre_balances[1], 0);
    assert_eq!(meta.post_balances[1], 2_039_280);
    let creations = tx.ata_creations();
    assert_eq!(creations.len(), 1);
    assert_eq!(creations[0].payer, WALLET);
    assert_eq!(creations[0].account, WALLET_USDC_ATA);
    assert_eq!(creations[0].owner, WALLET);
    assert_eq!(creations[0].mint, USDC);
    assert!(!creations[0].inner);
    assert_eq!(tx.account_key(5), Some(ASSOCIATED_TOKEN_PROGRAM_ID));

    let ixs = tx.token_instructions();
    let kinds: Vec<TokenInstructionKind> = ixs.iter().map(|ix| ix.kind).collect();
    assert_eq!(
        kinds,
        [
            TokenInstructionKind::Other(22),
            TokenInstructionKind::InitializeAccount3
        ]
    );
    assert!(ixs.iter().all(|ix| ix.inner));
    assert_eq!(ixs[1].target(), Some(WALLET_USDC_ATA));
}

#[test]
fn failed_transaction_keeps_fee_and_error() {
    let tx = tx("tx_failed");
    assert_eq!(tx.succeeded(), Some(false));
    let meta = tx.meta.as_ref().unwrap();
    assert_eq!(meta.fee, 5000);
    assert_eq!(meta.pre_balances[0] - meta.post_balances[0], 5000);
    assert_eq!(
        meta.err,
        Some(serde_json::json!({"InstructionError": [0, {"Custom": 1}]}))
    );
    assert_eq!(meta.pre_token_balances(), meta.post_token_balances());
    let ixs = tx.token_instructions();
    assert_eq!(
        ixs[0].kind,
        TokenInstructionKind::Transfer { amount: 7_000_000 }
    );
    assert_eq!(ixs[0].destination(), Some(COUNTERPARTY_USDC_ATA));
}

#[test]
fn versioned_transaction_appends_loaded_addresses() {
    let tx = tx("tx_versioned_loaded_addresses");
    assert_eq!(tx.version, Some(TransactionVersion::Number(0)));
    assert!(tx.is_versioned());
    assert!(!tx.loaded_addresses_missing());
    let keys = tx.account_keys();
    assert_eq!(keys.len(), 6);
    assert_eq!(keys[3], TOKEN_PROGRAM_ID);
    assert_eq!(keys[4], WALLET_USDC_ATA, "loaded writable follows statics");
    assert_eq!(keys[5], USDC, "loaded readonly follows writable");
    assert_eq!(tx.account_key(4), Some(WALLET_USDC_ATA));
    assert_eq!(tx.account_key(5), Some(USDC));
    assert_eq!(tx.account_key(6), None);
    assert_eq!(
        tx.account_index(WALLET),
        None,
        "wallet is not an account of this tx"
    );

    let ixs = tx.token_instructions();
    assert_eq!(ixs.len(), 1);
    assert_eq!(
        ixs[0].kind,
        TokenInstructionKind::TransferChecked { amount: 7_000_000 }
    );
    assert_eq!(ixs[0].target(), Some(COUNTERPARTY_USDC_ATA));
    assert_eq!(ixs[0].destination(), Some(WALLET_USDC_ATA));

    // Without `loadedAddresses` the lookup indexes cannot be resolved.
    let mut stripped = tx.clone();
    stripped.meta.as_mut().unwrap().loaded_addresses = None;
    assert!(stripped.loaded_addresses_missing());
    assert_eq!(stripped.account_key(4), None);
    assert!(stripped.token_instructions().is_empty());
}

#[test]
fn multiple_accounts_response_with_context_slot() {
    let body = format!(
        r#"{{"jsonrpc":"2.0","result":{},"id":3}}"#,
        fixture("get_multiple_accounts_batch")
    );
    let result = decode_envelope("getMultipleAccounts", 3, &body).unwrap();
    assert_eq!(result["context"]["slot"], Value::from(290_200_000_u64));
    let accounts: Vec<Option<Account>> = serde_json::from_value(result["value"].clone()).unwrap();
    assert_eq!(accounts.len(), 5);
    let wallet = accounts[0].as_ref().unwrap();
    assert_eq!(wallet.lamports, 4_999_994_800);
    assert_eq!(wallet.owner, SYSTEM_PROGRAM_ID);
    assert_eq!(wallet.rent_epoch, u64::MAX);
    assert!(matches!(wallet.data, AccountData::Encoded(..)));
    assert_eq!(wallet.token_account().unwrap(), None);

    let ata = accounts[1]
        .as_ref()
        .unwrap()
        .token_account()
        .unwrap()
        .unwrap();
    assert_eq!(ata.program, TokenProgram::Token);
    assert_eq!(ata.info.mint, USDC);
    assert_eq!(ata.info.owner, WALLET);
    assert_eq!(ata.info.token_amount.amount, "1500000");
    assert_eq!(ata.info.token_amount.decimals, 6);
    assert!(!ata.info.is_native);
    assert!(ata.info.extension_report().is_fully_supported());

    let wsol = accounts[3].as_ref().unwrap();
    let wsol_info = wsol.token_account().unwrap().unwrap().info;
    assert!(wsol_info.is_native);
    assert_eq!(wsol_info.mint, WSOL);
    assert_eq!(wsol_info.token_amount.amount, "350000000");
    assert_eq!(
        wsol_info.rent_exempt_reserve.as_ref().unwrap().amount,
        "2039280"
    );
    // Backing lamports = token amount + rent reserve; they live on the token
    // account, not on the wallet.
    assert_eq!(wsol.lamports, 350_000_000 + 2_039_280);

    assert!(accounts[4].is_none(), "closed account is null");
}

#[test]
fn token2022_extensions_are_classified() {
    let body: Value = serde_json::from_str(&fixture("accounts_token2022_extensions")).unwrap();
    let accounts: Vec<Option<Account>> = serde_json::from_value(body["value"].clone()).unwrap();
    let t22 = accounts[1].as_ref().unwrap();
    assert_eq!(t22.owner, TOKEN_2022_PROGRAM_ID);
    let parsed = t22.token_account().unwrap().unwrap();
    assert_eq!(parsed.program, TokenProgram::Token2022);
    assert_eq!(parsed.info.token_amount.amount, "123456789012");
    assert_eq!(parsed.info.extensions.len(), 6);
    let report = parsed.info.extension_report();
    assert_eq!(
        report.supported,
        ["immutableOwner", "memoTransfer", "cpiGuard"]
    );
    assert_eq!(report.caveats.len(), 1);
    assert!(
        report.caveats[0].starts_with("transferFeeAmount: withheld transfer fees (1000 raw units)")
    );
    assert_eq!(report.unsupported.len(), 2);
    assert!(report.unsupported[0].starts_with("transferHookAccount:"));
    assert!(report.unsupported[1].starts_with("confidentialTransferAccount:"));
    assert!(report.unknown.is_empty());
    assert!(!report.is_fully_supported());
}

#[test]
fn token_accounts_by_owner_are_keyed() {
    let body: Value = serde_json::from_str(&fixture("token_accounts_by_owner")).unwrap();
    assert_eq!(body["context"]["slot"], Value::from(290_199_990_u64));
    let accounts: Vec<KeyedAccount> = serde_json::from_value(body["value"].clone()).unwrap();
    let keys: Vec<&str> = accounts.iter().map(|a| a.pubkey.as_str()).collect();
    assert_eq!(keys, [WALLET_USDC_ATA, WALLET_USDC_AUX, WALLET_WSOL_ATA]);
    for keyed in &accounts {
        let info = keyed.account.token_account().unwrap().unwrap().info;
        assert_eq!(info.owner, WALLET);
    }
}

#[test]
fn signatures_page_is_newest_first() {
    let page: Vec<SignatureInfo> = serde_json::from_str(&fixture("signatures_page")).unwrap();
    assert_eq!(page.len(), 5);
    assert!(page.windows(2).all(|w| w[0].slot >= w[1].slot));
    assert!(page[0].succeeded());
    assert!(!page[2].succeeded());
    assert_eq!(page[3].memo.as_deref(), Some("[32] relay refund"));
    assert_eq!(page[0].confirmation_status.as_deref(), Some("finalized"));
    assert_eq!(page[4].block_time, Some(1_726_401_950));
}
