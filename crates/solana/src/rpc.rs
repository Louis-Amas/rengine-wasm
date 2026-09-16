//! JSON-RPC 2.0 client for a Solana node.
//!
//! One HTTP `POST` per call, a monotonically increasing request id that is
//! checked against the response, and the configured [`Commitment`] added to
//! every request that accepts one. Results are returned as raw
//! [`serde_json::Value`]s by [`RpcClient::call`] and decoded by the typed
//! helpers, so a `null` result (unknown transaction, missing block time) is
//! distinguishable from a missing `result` member.

use crate::{
    accounts::{Account, TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID},
    transactions::Transaction,
};
use serde::{
    de::{DeserializeOwned, Error as DeError},
    Deserialize, Serialize,
};
use serde_json::{json, Value};
use std::{
    fmt,
    str::FromStr,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// `getMultipleAccounts` accepts at most this many pubkeys per call.
pub const MAX_MULTIPLE_ACCOUNTS: usize = 100;
/// `getSignaturesForAddress` accepts at most this many results per call.
pub const MAX_SIGNATURES_LIMIT: usize = 1000;

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Solana commitment level. Balance and transaction reads use the same
/// commitment so a checkpoint and the executions it covers agree on what
/// "happened".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Commitment {
    Processed,
    Confirmed,
    #[default]
    Finalized,
}

impl Commitment {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Processed => "processed",
            Self::Confirmed => "confirmed",
            Self::Finalized => "finalized",
        }
    }

    /// `getTransaction` / `getSignaturesForAddress` reject `processed`; the
    /// closest supported level is `confirmed`.
    pub const fn for_history(self) -> Self {
        match self {
            Self::Processed => Self::Confirmed,
            other => other,
        }
    }
}

impl fmt::Display for Commitment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Commitment {
    type Err = RpcError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "processed" => Ok(Self::Processed),
            "confirmed" => Ok(Self::Confirmed),
            "finalized" => Ok(Self::Finalized),
            other => Err(RpcError::InvalidArgument(format!(
                "unknown commitment `{other}` (expected processed|confirmed|finalized)"
            ))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("http transport error calling `{method}`: {source}")]
    Transport {
        method: &'static str,
        #[source]
        source: reqwest::Error,
    },
    #[error("`{method}` returned rpc error {code}: {message}")]
    Rpc {
        method: &'static str,
        code: i64,
        message: String,
        data: Option<Value>,
    },
    #[error("cannot decode `{method}` response: {source}")]
    Decode {
        method: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("`{method}` response carries neither `result` nor `error`")]
    MissingResult { method: &'static str },
    #[error("`{method}` response id {got} does not match request id {expected}")]
    IdMismatch {
        method: &'static str,
        expected: u64,
        got: Value,
    },
}

impl RpcError {
    pub const fn rpc_code(&self) -> Option<i64> {
        match self {
            Self::Rpc { code, .. } => Some(*code),
            _ => None,
        }
    }

    /// Node-side history limits rather than transient failures:
    /// `-32004` block not available, `-32007` / `-32009` slot skipped or
    /// missing in long-term storage, `-32011` transaction history not
    /// available from this node.
    pub const fn is_history_unavailable(&self) -> bool {
        matches!(self.rpc_code(), Some(-32004 | -32007 | -32009 | -32011))
    }
}

#[derive(Debug, Deserialize)]
struct RpcErrorBody {
    code: i64,
    message: String,
    #[serde(default)]
    data: Option<Value>,
}

/// Decode a JSON-RPC 2.0 response body. `Ok(Value::Null)` is a legitimate
/// `null` result (e.g. `getTransaction` for an unknown signature).
pub fn decode_envelope(
    method: &'static str,
    expected_id: u64,
    body: &str,
) -> Result<Value, RpcError> {
    let mut envelope: serde_json::Map<String, Value> =
        serde_json::from_str(body).map_err(|source| RpcError::Decode { method, source })?;
    if let Some(id) = envelope.get("id") {
        // Nodes echo the numeric id; some proxies stringify it.
        let matches = id.as_u64() == Some(expected_id)
            || id.as_str() == Some(expected_id.to_string().as_str());
        if !matches {
            return Err(RpcError::IdMismatch {
                method,
                expected: expected_id,
                got: id.clone(),
            });
        }
    }
    if let Some(error) = envelope.remove("error").filter(|e| !e.is_null()) {
        let body: RpcErrorBody =
            serde_json::from_value(error).map_err(|source| RpcError::Decode { method, source })?;
        return Err(RpcError::Rpc {
            method,
            code: body.code,
            message: body.message,
            data: body.data,
        });
    }
    envelope
        .remove("result")
        .ok_or(RpcError::MissingResult { method })
}

#[derive(Debug, Deserialize)]
struct WithContext<T> {
    context: Context,
    value: T,
}

#[derive(Debug, Deserialize)]
struct Context {
    slot: u64,
}

/// `getTokenAccountsByOwner` / `getProgramAccounts` element.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KeyedAccount {
    pub pubkey: String,
    pub account: Account,
}

/// Token accounts of one owner under both token programs, with the context
/// slots the per-program answers were served at (see
/// [`RpcClient::list_token_accounts_by_owner`]). Callers that snapshot the
/// listed accounts afterwards need the slots to tell whether a listing can
/// have missed an account created or closed around the snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerTokenAccounts {
    /// Lowest context slot among the per-program answers.
    pub min_slot: u64,
    /// Highest context slot among the per-program answers.
    pub max_slot: u64,
    /// SPL Token accounts first, then Token-2022 accounts.
    pub accounts: Vec<KeyedAccount>,
}

/// `getSignaturesForAddress` element (newest first in a page).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SignatureInfo {
    pub signature: String,
    pub slot: u64,
    /// Transaction error (`null` for successful transactions).
    #[serde(default)]
    pub err: Option<Value>,
    #[serde(default)]
    pub memo: Option<String>,
    #[serde(default)]
    pub block_time: Option<i64>,
    /// `processed` | `confirmed` | `finalized`.
    #[serde(default)]
    pub confirmation_status: Option<String>,
}

impl SignatureInfo {
    pub const fn succeeded(&self) -> bool {
        self.err.is_none()
    }
}

/// Thin JSON-RPC client. Cheap to share behind an `Arc`; every method takes
/// `&self`.
#[derive(Debug)]
pub struct RpcClient {
    http: reqwest::Client,
    url: String,
    commitment: Commitment,
    next_id: AtomicU64,
}

impl RpcClient {
    /// Build a client with a 30s request timeout. Fails on an empty or
    /// non-HTTP(S) URL.
    pub fn new(url: &str, commitment: Commitment) -> Result<Self, RpcError> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return Err(RpcError::InvalidArgument("empty rpc url".to_string()));
        }
        let parsed = reqwest::Url::parse(trimmed)
            .map_err(|e| RpcError::InvalidArgument(format!("rpc url `{trimmed}`: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(RpcError::InvalidArgument(format!(
                "rpc url `{trimmed}` must use http or https"
            )));
        }
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|source| RpcError::Transport {
                method: "client",
                source,
            })?;
        Ok(Self::with_client(http, trimmed.to_string(), commitment))
    }

    pub const fn with_client(http: reqwest::Client, url: String, commitment: Commitment) -> Self {
        Self {
            http,
            url,
            commitment,
            next_id: AtomicU64::new(1),
        }
    }

    pub const fn commitment(&self) -> Commitment {
        self.commitment
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Raw call: `params` is the JSON-RPC `params` array. Returns the
    /// `result` member (possibly `Value::Null`).
    pub async fn call(&self, method: &'static str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let transport = |source| RpcError::Transport { method, source };
        let response = self
            .http
            .post(&self.url)
            .json(&request)
            .send()
            .await
            .map_err(transport)?
            .error_for_status()
            .map_err(transport)?;
        let body = response.text().await.map_err(transport)?;
        decode_envelope(method, id, &body)
    }

    fn typed<T: DeserializeOwned>(method: &'static str, value: Value) -> Result<T, RpcError> {
        serde_json::from_value(value).map_err(|source| RpcError::Decode { method, source })
    }

    /// Current slot at the configured commitment.
    pub async fn get_slot(&self) -> Result<u64, RpcError> {
        self.get_slot_at(self.commitment).await
    }

    /// Current slot at an explicit commitment.
    pub async fn get_slot_at(&self, commitment: Commitment) -> Result<u64, RpcError> {
        const METHOD: &str = "getSlot";
        let value = self
            .call(METHOD, json!([{ "commitment": commitment.as_str() }]))
            .await?;
        Self::typed(METHOD, value)
    }

    /// `getMultipleAccounts` with `jsonParsed` encoding. Returns the context
    /// slot the node answered at together with one entry per requested
    /// pubkey (`None` = account does not exist at that slot). At most
    /// [`MAX_MULTIPLE_ACCOUNTS`] pubkeys per call; callers batch.
    pub async fn get_multiple_accounts(
        &self,
        pubkeys: &[&str],
    ) -> Result<(u64, Vec<Option<Account>>), RpcError> {
        const METHOD: &str = "getMultipleAccounts";
        if pubkeys.is_empty() {
            return Err(RpcError::InvalidArgument(
                "getMultipleAccounts needs at least one pubkey".to_string(),
            ));
        }
        if pubkeys.len() > MAX_MULTIPLE_ACCOUNTS {
            return Err(RpcError::InvalidArgument(format!(
                "getMultipleAccounts accepts at most {MAX_MULTIPLE_ACCOUNTS} pubkeys, got {}",
                pubkeys.len()
            )));
        }
        let value = self
            .call(
                METHOD,
                json!([
                    pubkeys,
                    { "encoding": "jsonParsed", "commitment": self.commitment.as_str() }
                ]),
            )
            .await?;
        let decoded: WithContext<Vec<Option<Account>>> = Self::typed(METHOD, value)?;
        if decoded.value.len() != pubkeys.len() {
            return Err(RpcError::Decode {
                method: METHOD,
                source: DeError::custom(format!(
                    "expected {} accounts, node returned {}",
                    pubkeys.len(),
                    decoded.value.len()
                )),
            });
        }
        Ok((decoded.context.slot, decoded.value))
    }

    /// `getTokenAccountsByOwner` for one token program (`jsonParsed`).
    pub async fn get_token_accounts_by_owner(
        &self,
        owner: &str,
        program_id: &str,
    ) -> Result<(u64, Vec<KeyedAccount>), RpcError> {
        const METHOD: &str = "getTokenAccountsByOwner";
        let value = self
            .call(
                METHOD,
                json!([
                    owner,
                    { "programId": program_id },
                    { "encoding": "jsonParsed", "commitment": self.commitment.as_str() }
                ]),
            )
            .await?;
        let decoded: WithContext<Vec<KeyedAccount>> = Self::typed(METHOD, value)?;
        Ok((decoded.context.slot, decoded.value))
    }

    /// Token accounts of `owner` under both the SPL Token and the Token-2022
    /// program, keeping the context slot of each answer. The two calls may
    /// answer at different slots; use [`Self::get_multiple_accounts`] on the
    /// returned pubkeys for a single-slot balance snapshot and compare that
    /// snapshot's slot with `min_slot` / `max_slot`.
    pub async fn list_token_accounts_by_owner(
        &self,
        owner: &str,
    ) -> Result<OwnerTokenAccounts, RpcError> {
        let (token_slot, mut accounts) = self
            .get_token_accounts_by_owner(owner, TOKEN_PROGRAM_ID)
            .await?;
        let (token_2022_slot, more) = self
            .get_token_accounts_by_owner(owner, TOKEN_2022_PROGRAM_ID)
            .await?;
        accounts.extend(more);
        Ok(OwnerTokenAccounts {
            min_slot: token_slot.min(token_2022_slot),
            max_slot: token_slot.max(token_2022_slot),
            accounts,
        })
    }

    /// [`Self::list_token_accounts_by_owner`] without the slots. Only for
    /// callers that do not snapshot the listed accounts afterwards.
    pub async fn get_all_token_accounts_by_owner(
        &self,
        owner: &str,
    ) -> Result<Vec<KeyedAccount>, RpcError> {
        Ok(self.list_token_accounts_by_owner(owner).await?.accounts)
    }

    /// One page of `getSignaturesForAddress`, newest first. `before` starts
    /// the backwards walk *after* that signature; `until` stops it *before*
    /// that signature. `limit` is clamped to `1..=1000`.
    pub async fn get_signatures_for_address(
        &self,
        address: &str,
        before: Option<&str>,
        until: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SignatureInfo>, RpcError> {
        const METHOD: &str = "getSignaturesForAddress";
        let limit = limit.clamp(1, MAX_SIGNATURES_LIMIT);
        let mut config = json!({
            "limit": limit,
            "commitment": self.commitment.for_history().as_str(),
        });
        if let Some(before) = before {
            config["before"] = Value::String(before.to_string());
        }
        if let Some(until) = until {
            config["until"] = Value::String(until.to_string());
        }
        let value = self.call(METHOD, json!([address, config])).await?;
        Self::typed(METHOD, value)
    }

    /// `getTransaction` with `json` encoding and
    /// `maxSupportedTransactionVersion: 0`. `Ok(None)` when the node does not
    /// know the signature.
    pub async fn get_transaction(&self, signature: &str) -> Result<Option<Transaction>, RpcError> {
        const METHOD: &str = "getTransaction";
        let value = self
            .call(
                METHOD,
                json!([
                    signature,
                    {
                        "encoding": "json",
                        "commitment": self.commitment.for_history().as_str(),
                        "maxSupportedTransactionVersion": 0
                    }
                ]),
            )
            .await?;
        if value.is_null() {
            return Ok(None);
        }
        Self::typed(METHOD, value).map(Some)
    }

    /// Unix time of a slot's block; `Ok(None)` when the node has no timestamp
    /// for it.
    pub async fn get_block_time(&self, slot: u64) -> Result<Option<i64>, RpcError> {
        const METHOD: &str = "getBlockTime";
        let value = self.call(METHOD, json!([slot])).await?;
        if value.is_null() {
            return Ok(None);
        }
        Self::typed(METHOD, value).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commitment_text_round_trip() {
        for c in [
            Commitment::Processed,
            Commitment::Confirmed,
            Commitment::Finalized,
        ] {
            assert_eq!(c.as_str().parse::<Commitment>().unwrap(), c);
        }
        assert!("final".parse::<Commitment>().is_err());
        assert_eq!(Commitment::Processed.for_history(), Commitment::Confirmed);
        assert_eq!(Commitment::Finalized.for_history(), Commitment::Finalized);
        assert_eq!(Commitment::default(), Commitment::Finalized);
    }

    #[test]
    fn envelope_result_error_and_null() {
        let ok = decode_envelope(
            "getSlot",
            7,
            r#"{"jsonrpc":"2.0","result":290000000,"id":7}"#,
        )
        .unwrap();
        assert_eq!(ok, json!(290_000_000));

        let null = decode_envelope(
            "getTransaction",
            8,
            r#"{"jsonrpc":"2.0","result":null,"id":8}"#,
        )
        .unwrap();
        assert!(null.is_null(), "null result is a value, not an error");

        let err = decode_envelope(
            "getTransaction",
            9,
            r#"{"jsonrpc":"2.0","error":{"code":-32011,"message":"Transaction history is not available from this node"},"id":9}"#,
        )
        .unwrap_err();
        assert!(matches!(err, RpcError::Rpc { code: -32011, .. }));
        assert!(err.is_history_unavailable());

        let mismatch =
            decode_envelope("getSlot", 1, r#"{"jsonrpc":"2.0","result":1,"id":2}"#).unwrap_err();
        assert!(matches!(mismatch, RpcError::IdMismatch { expected: 1, .. }));
        let stringified =
            decode_envelope("getSlot", 1, r#"{"jsonrpc":"2.0","result":1,"id":"1"}"#).unwrap();
        assert_eq!(stringified, json!(1));

        let missing = decode_envelope("getSlot", 1, r#"{"jsonrpc":"2.0","id":1}"#).unwrap_err();
        assert!(matches!(missing, RpcError::MissingResult { .. }));

        let garbage = decode_envelope("getSlot", 1, "not json").unwrap_err();
        assert!(matches!(garbage, RpcError::Decode { .. }));
    }

    #[test]
    fn client_validates_url() {
        assert!(RpcClient::new("", Commitment::Finalized).is_err());
        assert!(RpcClient::new("ftp://rpc", Commitment::Finalized).is_err());
        assert!(RpcClient::new("not a url", Commitment::Finalized).is_err());
        let client = RpcClient::new(
            " https://api.mainnet-beta.solana.com ",
            Commitment::Confirmed,
        )
        .unwrap();
        assert_eq!(client.url(), "https://api.mainnet-beta.solana.com");
        assert_eq!(client.commitment(), Commitment::Confirmed);
    }
}
