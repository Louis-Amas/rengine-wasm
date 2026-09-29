//! `jsonParsed` account payloads.
//!
//! Only the SPL Token / Token-2022 *token account* layout is typed; every
//! other program's `parsed.info` stays a [`serde_json::Value`]. Amount fields
//! carry the raw base-unit string and the RPC's `decimals` — never
//! `uiAmount`.

use rengine_types::relay::{AmountError, RawUnits};
use serde::Deserialize;
use serde_json::Value;

pub const TOKEN_PROGRAM_ID: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
pub const TOKEN_2022_PROGRAM_ID: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
pub const ASSOCIATED_TOKEN_PROGRAM_ID: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";
pub const SYSTEM_PROGRAM_ID: &str = "11111111111111111111111111111111";
/// Both token programs, in the order `getTokenAccountsByOwner` is queried.
pub const TOKEN_PROGRAM_IDS: [&str; 2] = [TOKEN_PROGRAM_ID, TOKEN_2022_PROGRAM_ID];

pub fn is_token_program(program_id: &str) -> bool {
    TokenProgram::from_id(program_id).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TokenProgram {
    Token,
    Token2022,
}

impl TokenProgram {
    pub fn from_id(program_id: &str) -> Option<Self> {
        match program_id {
            TOKEN_PROGRAM_ID => Some(Self::Token),
            TOKEN_2022_PROGRAM_ID => Some(Self::Token2022),
            _ => None,
        }
    }

    /// `jsonParsed` program label (`spl-token` / `spl-token-2022`).
    pub fn from_parsed_label(label: &str) -> Option<Self> {
        match label {
            "spl-token" => Some(Self::Token),
            "spl-token-2022" => Some(Self::Token2022),
            _ => None,
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Token => TOKEN_PROGRAM_ID,
            Self::Token2022 => TOKEN_2022_PROGRAM_ID,
        }
    }
}

/// Account as returned by `getMultipleAccounts` / `getAccountInfo` /
/// `getTokenAccountsByOwner` with `jsonParsed` encoding.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub lamports: u64,
    /// Program that owns the account (the token program for token accounts,
    /// the system program for wallets).
    pub owner: String,
    #[serde(default)]
    pub executable: bool,
    #[serde(default)]
    pub rent_epoch: u64,
    pub data: AccountData,
    #[serde(default)]
    pub space: Option<u64>,
}

impl Account {
    /// Typed SPL token account when the node parsed `data` as a token
    /// account of either token program. `Ok(None)` for every other account
    /// (wallets, mints, unparsed data); `Err` when the node claims a token
    /// account but the payload does not fit the layout.
    pub fn token_account(&self) -> Result<Option<ParsedTokenAccount>, serde_json::Error> {
        let AccountData::Parsed(parsed) = &self.data else {
            return Ok(None);
        };
        let Some(program) = TokenProgram::from_parsed_label(&parsed.program) else {
            return Ok(None);
        };
        if parsed.parsed.kind != "account" {
            return Ok(None);
        }
        let info: TokenAccountInfo = serde_json::from_value(parsed.parsed.info.clone())?;
        Ok(Some(ParsedTokenAccount { program, info }))
    }
}

/// `data` member of a `jsonParsed` account. The node falls back to
/// `[<data>, <encoding>]` when it has no parser for the owning program.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum AccountData {
    Parsed(ParsedData),
    /// `[data, encoding]` with `encoding` one of `base58`, `base64`,
    /// `base64+zstd`.
    Encoded(String, String),
    Other(Value),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ParsedData {
    /// Parser label: `spl-token`, `spl-token-2022`, `system`, `nonce`, ...
    pub program: String,
    pub parsed: ParsedPayload,
    #[serde(default)]
    pub space: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ParsedPayload {
    /// `account` | `mint` | `multisig` for the token parsers.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub info: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedTokenAccount {
    pub program: TokenProgram,
    pub info: TokenAccountInfo,
}

/// Raw token quantity. `uiAmount` / `uiAmountString` are deliberately absent.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenAmount {
    /// Base units as a decimal string (u64 on chain).
    pub amount: String,
    /// Decimals as reported by the node — cross-check against your own
    /// metadata, never use as the source of truth.
    pub decimals: u8,
}

impl TokenAmount {
    pub fn raw(&self) -> Result<RawUnits, AmountError> {
        RawUnits::parse(&self.amount)
    }
}

/// `parsed.info` of an SPL Token / Token-2022 token account.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenAccountInfo {
    pub mint: String,
    pub owner: String,
    pub token_amount: TokenAmount,
    /// `initialized` | `frozen` | `uninitialized`.
    pub state: String,
    /// Wrapped SOL account: its lamports back the token amount.
    #[serde(default)]
    pub is_native: bool,
    /// Present on wrapped SOL accounts: lamports kept for rent, not part of
    /// the token amount.
    #[serde(default)]
    pub rent_exempt_reserve: Option<TokenAmount>,
    #[serde(default)]
    pub delegate: Option<String>,
    #[serde(default)]
    pub delegated_amount: Option<TokenAmount>,
    #[serde(default)]
    pub close_authority: Option<String>,
    /// Token-2022 extensions (empty for SPL Token accounts).
    #[serde(default)]
    pub extensions: Vec<Extension>,
}

impl TokenAccountInfo {
    pub fn is_frozen(&self) -> bool {
        self.state == "frozen"
    }

    pub fn extension_report(&self) -> ExtensionReport {
        classify_extensions(&self.extensions)
    }
}

/// One Token-2022 extension entry: `{"extension": "<name>", "state": {...}}`
/// (`state` is absent for marker extensions such as `immutableOwner`).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Extension {
    pub extension: String,
    #[serde(default)]
    pub state: Option<Value>,
}

/// Whether an extension changes what the raw `amount` means for accounting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionSupport {
    /// Raw amounts keep their plain meaning.
    Supported,
    /// Raw amounts are exact but something must be reported (e.g. withheld
    /// transfer fees sitting on the account).
    Caveat(String),
    /// Semantics this reader does not model; holdings or movements can be
    /// incomplete.
    Unsupported(String),
    /// Extension unknown to this reader.
    Unknown,
}

impl Extension {
    pub fn support(&self) -> ExtensionSupport {
        match self.extension.as_str() {
            // Ownership / authority / marker extensions: no effect on amounts.
            "immutableOwner"
            | "memoTransfer"
            | "cpiGuard"
            | "defaultAccountState"
            | "mintCloseAuthority"
            | "nonTransferable"
            | "nonTransferableAccount"
            | "metadataPointer"
            | "tokenMetadata"
            | "groupPointer"
            | "groupMemberPointer"
            | "tokenGroup"
            | "tokenGroupMember"
            | "pausableConfig"
            | "pausableAccount"
            // Interest / scaled-ui extensions only rescale the *ui* amount;
            // the raw amount we read is untouched.
            | "interestBearingConfig"
            | "scaledUiAmountConfig" => ExtensionSupport::Supported,
            "transferFeeConfig" => ExtensionSupport::Caveat(
                "transfer fees are withheld on transfer; observed movements are net of fees"
                    .to_string(),
            ),
            "transferFeeAmount" => {
                let withheld = self
                    .state
                    .as_ref()
                    .and_then(|s| s.get("withheldAmount"))
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_else(|| "unknown".to_string());
                ExtensionSupport::Caveat(format!(
                    "withheld transfer fees ({withheld} raw units) are held on the account but are not spendable; not counted in the holding"
                ))
            }
            "transferHook" | "transferHookAccount" => ExtensionSupport::Unsupported(
                "transfer hook: transfers may move additional accounts or fail off-ledger"
                    .to_string(),
            ),
            "confidentialTransferAccount"
            | "confidentialTransferMint"
            | "confidentialTransferFeeConfig"
            | "confidentialTransferFeeAmount" => ExtensionSupport::Unsupported(
                "confidential transfers: encrypted balances are not visible in `amount`"
                    .to_string(),
            ),
            "permanentDelegate" => ExtensionSupport::Unsupported(
                "permanent delegate can move tokens without the owner's signature".to_string(),
            ),
            _ => ExtensionSupport::Unknown,
        }
    }
}

/// Extension names grouped by [`ExtensionSupport`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionReport {
    pub supported: Vec<String>,
    /// `name: detail`.
    pub caveats: Vec<String>,
    /// `name: detail`.
    pub unsupported: Vec<String>,
    pub unknown: Vec<String>,
}

impl ExtensionReport {
    pub const fn is_fully_supported(&self) -> bool {
        self.caveats.is_empty() && self.unsupported.is_empty() && self.unknown.is_empty()
    }

    /// Everything that must be surfaced as a coverage caveat.
    pub fn issues(&self) -> Vec<String> {
        self.caveats
            .iter()
            .cloned()
            .chain(self.unsupported.iter().map(|u| format!("unsupported {u}")))
            .chain(
                self.unknown
                    .iter()
                    .map(|u| format!("unknown extension {u}")),
            )
            .collect()
    }
}

pub fn classify_extensions(extensions: &[Extension]) -> ExtensionReport {
    let mut report = ExtensionReport::default();
    for extension in extensions {
        match extension.support() {
            ExtensionSupport::Supported => report.supported.push(extension.extension.clone()),
            ExtensionSupport::Caveat(detail) => report
                .caveats
                .push(format!("{}: {detail}", extension.extension)),
            ExtensionSupport::Unsupported(detail) => report
                .unsupported
                .push(format!("{}: {detail}", extension.extension)),
            ExtensionSupport::Unknown => report.unknown.push(extension.extension.clone()),
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn token_program_ids_round_trip() {
        assert_eq!(
            TokenProgram::from_id(TOKEN_PROGRAM_ID),
            Some(TokenProgram::Token)
        );
        assert_eq!(
            TokenProgram::from_id(TOKEN_2022_PROGRAM_ID),
            Some(TokenProgram::Token2022)
        );
        assert_eq!(TokenProgram::from_id(SYSTEM_PROGRAM_ID), None);
        assert_eq!(TokenProgram::Token2022.id(), TOKEN_2022_PROGRAM_ID);
        assert!(is_token_program(TOKEN_PROGRAM_ID));
        assert!(!is_token_program(ASSOCIATED_TOKEN_PROGRAM_ID));
    }

    #[test]
    fn wallet_account_is_not_a_token_account() {
        let account: Account = serde_json::from_value(json!({
            "data": ["", "base64"],
            "executable": false,
            "lamports": 1_000_000_000_u64,
            "owner": SYSTEM_PROGRAM_ID,
            "rentEpoch": 18446744073709551615_u64,
            "space": 0
        }))
        .unwrap();
        assert_eq!(account.lamports, 1_000_000_000);
        assert_eq!(
            account.data,
            AccountData::Encoded(String::new(), "base64".to_string())
        );
        assert_eq!(account.token_account().unwrap(), None);
    }

    #[test]
    fn mint_account_is_not_a_token_account() {
        let account: Account = serde_json::from_value(json!({
            "data": {
                "parsed": {"info": {"decimals": 6, "supply": "1"}, "type": "mint"},
                "program": "spl-token",
                "space": 82
            },
            "executable": false,
            "lamports": 5_616_720_u64,
            "owner": TOKEN_PROGRAM_ID,
            "rentEpoch": 0
        }))
        .unwrap();
        assert_eq!(account.token_account().unwrap(), None);
    }

    #[test]
    fn ui_amount_is_never_read() {
        let amount: TokenAmount = serde_json::from_value(json!({
            "amount": "1500000",
            "decimals": 6,
            "uiAmount": 1.5,
            "uiAmountString": "1.5"
        }))
        .unwrap();
        assert_eq!(amount.amount, "1500000");
        assert_eq!(amount.raw().unwrap().digits(), "1500000");
        // A UI-only payload is not an amount.
        assert!(
            serde_json::from_value::<TokenAmount>(json!({"uiAmount": 1.5, "decimals": 6})).is_err()
        );
        assert!(TokenAmount {
            amount: "1.5".to_string(),
            decimals: 6
        }
        .raw()
        .is_err());
    }

    #[test]
    fn extension_classification() {
        let report = classify_extensions(&[
            Extension {
                extension: "immutableOwner".into(),
                state: None,
            },
            Extension {
                extension: "transferFeeAmount".into(),
                state: Some(json!({"withheldAmount": 1000})),
            },
            Extension {
                extension: "transferHookAccount".into(),
                state: Some(json!({"transferring": false})),
            },
            Extension {
                extension: "confidentialTransferAccount".into(),
                state: Some(json!({"approved": true})),
            },
            Extension {
                extension: "permanentDelegate".into(),
                state: Some(json!({"delegate": "x"})),
            },
            Extension {
                extension: "somethingNew".into(),
                state: None,
            },
            Extension {
                extension: "interestBearingConfig".into(),
                state: Some(json!({"currentRate": 500})),
            },
        ]);
        assert_eq!(
            report.supported,
            vec!["immutableOwner", "interestBearingConfig"]
        );
        assert_eq!(report.caveats.len(), 1);
        assert!(report.caveats[0].contains("1000 raw units"));
        assert_eq!(report.unsupported.len(), 3);
        assert_eq!(report.unknown, vec!["somethingNew"]);
        assert!(!report.is_fully_supported());
        assert_eq!(report.issues().len(), 5);
        assert!(classify_extensions(&[]).is_fully_supported());
    }
}
