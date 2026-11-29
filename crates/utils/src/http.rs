use rengine_metrics::{counters::increment_counter, latencies::record_latency};
use std::{
    error::Error,
    fmt::{self, Display},
    time::Instant,
};


pub trait ResponseExt: Sized {


    #[allow(async_fn_in_trait)]
    async fn ok_status(self) -> Result<Self, NotOkResponse>;
}

impl ResponseExt for reqwest::Response {
    async fn ok_status(self) -> Result<Self, NotOkResponse> {
        let status = self.status();
        if status.is_success() {
            return Ok(self);
        }

        Err(NotOkResponse {
            url: self.url().clone(),
            status,
            body: self.text().await.unwrap_or_default(),
        })
    }
}

#[derive(Debug)]
pub struct NotOkResponse {
    url: reqwest::Url,
    status: reqwest::StatusCode,
    body: String,
}

impl Display for NotOkResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} not ok {}", self.url, self.status.as_u16())?;
        if !self.body.is_empty() {
            write!(f, ": {}", self.body)?;
        }
        Ok(())
    }
}

impl Error for NotOkResponse {}

pub trait RequestExt {


    #[allow(async_fn_in_trait)]
    async fn send_ok(self, label: &str) -> anyhow::Result<reqwest::Response>;
}

impl RequestExt for reqwest::RequestBuilder {
    async fn send_ok(self, label: &str) -> anyhow::Result<reqwest::Response> {
        let start = Instant::now();
        let res = self.send().await;

        let path = match &res {
            Ok(response) => response.url().path().to_string(),
            Err(e) => e
                .url()
                .map(|u| u.path().to_string())
                .unwrap_or_else(|| "unknown".to_string()),
        };

        record_latency(&path, start);
        increment_counter(format!("{}|call", label));

        match res {
            Ok(response) => match response.ok_status().await {
                Ok(response) => {
                    increment_counter(format!("{}|success", label));
                    Ok(response)
                }
                Err(e) => {
                    increment_counter(format!("{}|failure", label));
                    tracing::error!(?e, label, path, "HTTP request failed");
                    Err(e.into())
                }
            },
            Err(e) => {
                increment_counter(format!("{}|network_error", label));
                tracing::error!(?e, label, path, "HTTP network error");
                Err(e.into())
            }
        }
    }
}
