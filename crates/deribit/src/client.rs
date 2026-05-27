//! Thin async client over the Deribit JSON-RPC v2 HTTP API.
//!
//! Public methods are plain GETs; private methods attach an `OAuth2` bearer
//! token minted via `public/auth` (`client_credentials` grant) and cached
//! until shortly before it expires.

use crate::types::{AuthResult, JsonRpcResponse};
use anyhow::{anyhow, Result};
use rengine_utils::http::RequestExt;
use reqwest::Client;
use serde::de::DeserializeOwned;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::RwLock;

pub const DERIBIT_DEFAULT_HTTP: &str = "https://www.deribit.com";

/// Refresh the access token this long before its stated expiry.
const TOKEN_REFRESH_SLACK: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct DeribitClient {
    client: Client,
    base_url: String,
    auth: Option<Arc<AuthState>>,
}

struct AuthState {
    client: Client,
    base_url: String,
    client_id: String,
    client_secret: String,
    token: RwLock<Option<CachedToken>>,
}

struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

impl DeribitClient {
    /// Public-only client (no credentials). Private calls will error.
    pub fn public(base_url: impl Into<String>) -> Self {
        Self {
            client: Client::new(),
            base_url: base_url.into(),
            auth: None,
        }
    }

    /// Authenticated client capable of both public and private calls.
    pub fn authenticated(
        base_url: impl Into<String>,
        client_id: String,
        client_secret: String,
    ) -> Self {
        let base_url = base_url.into();
        let client = Client::new();
        let auth = Arc::new(AuthState {
            client: client.clone(),
            base_url: base_url.clone(),
            client_id,
            client_secret,
            token: RwLock::new(None),
        });
        Self {
            client,
            base_url,
            auth: Some(auth),
        }
    }

    /// Call a `public/<method>` endpoint.
    pub async fn public_get<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &[(&str, String)],
    ) -> Result<T> {
        let url = format!("{}/api/v2/public/{method}", self.base_url);
        let label = format!("deribit_{method}");
        let resp: JsonRpcResponse<T> = self
            .client
            .get(url)
            .query(params)
            .send_ok(&label)
            .await?
            .json()
            .await?;
        unwrap_rpc(method, resp)
    }

    /// Call a `private/<method>` endpoint, attaching a fresh bearer token.
    pub async fn private_get<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &[(&str, String)],
    ) -> Result<T> {
        let token = self.access_token().await?;
        let url = format!("{}/api/v2/private/{method}", self.base_url);
        let label = format!("deribit_{method}");
        let resp: JsonRpcResponse<T> = self
            .client
            .get(url)
            .query(params)
            .bearer_auth(token)
            .send_ok(&label)
            .await?
            .json()
            .await?;
        unwrap_rpc(method, resp)
    }

    /// Return a valid access token, refreshing if it's missing or near expiry.
    async fn access_token(&self) -> Result<String> {
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| anyhow!("deribit: private call on a public-only client"))?;

        if let Some(token) = auth.token.read().await.as_ref() {
            if token.expires_at > Instant::now() + TOKEN_REFRESH_SLACK {
                return Ok(token.access_token.clone());
            }
        }

        let mut guard = auth.token.write().await;
        // Another task may have refreshed while we waited for the write lock.
        if let Some(token) = guard.as_ref() {
            if token.expires_at > Instant::now() + TOKEN_REFRESH_SLACK {
                return Ok(token.access_token.clone());
            }
        }

        let fetched = auth.fetch_token().await?;
        let access_token = fetched.access_token.clone();
        *guard = Some(fetched);
        Ok(access_token)
    }
}

impl AuthState {
    async fn fetch_token(&self) -> Result<CachedToken> {
        let url = format!("{}/api/v2/public/auth", self.base_url);
        let params = [
            ("grant_type", "client_credentials".to_string()),
            ("client_id", self.client_id.clone()),
            ("client_secret", self.client_secret.clone()),
        ];
        let resp: JsonRpcResponse<AuthResult> = self
            .client
            .get(url)
            .query(&params)
            .send_ok("deribit_auth")
            .await?
            .json()
            .await?;
        let result = unwrap_rpc("auth", resp)?;
        let lifetime = Duration::from_secs(u64::try_from(result.expires_in).unwrap_or(0));
        Ok(CachedToken {
            access_token: result.access_token,
            expires_at: Instant::now() + lifetime,
        })
    }
}

fn unwrap_rpc<T>(method: &str, resp: JsonRpcResponse<T>) -> Result<T> {
    if let Some(err) = resp.error {
        return Err(anyhow!(
            "deribit {method} error {}: {}",
            err.code,
            err.message
        ));
    }
    resp.result
        .ok_or_else(|| anyhow!("deribit {method}: empty result"))
}
