//! Build-only tools: no guest execution, activation, arbitrary paths or manifests.
use crate::ComponentBuilderConfig;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::fs;
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BuildComponent {
    pub name: String,
    pub component_type: String,
    pub source: String,
}

pub(crate) fn templates() -> Value {
    json!({
        "transformer": include_str!("../../../transformers/ema_price/src/lib.rs"),
        "strategy": include_str!("../../../strategies/one_ask_one_bid_with_spread/src/lib.rs"),
        "note": "Adapt venue, instrument, indicator names and triggers to the snapshot. Building does NOT deploy or execute a component. Activation requires operator review."
    })
}

pub(crate) async fn build(
    config: &ComponentBuilderConfig,
    input: BuildComponent,
    stop: &CancellationToken,
) -> Result<Value> {
    ensure!(
        matches!(input.component_type.as_str(), "strategy" | "transformer"),
        "unsupported component type"
    );
    ensure!(
        !input.name.is_empty() && input.name.len() <= 64
            && input.name.starts_with(|c: char| c.is_ascii_lowercase())
            && input.name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "name must start with a lowercase letter and contain only lowercase letters, digits or underscores (max 64 bytes)"
    );
    ensure!(
        !input.source.is_empty() && input.source.len() <= 65_536,
        "source must contain 1–65536 bytes"
    );
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(300))
        .build()?;
    let build = async {
        let result: Value = client
            .post(format!("{}/build", config.url.trim_end_matches('/')))
            .json(&json!({
                "component_type": input.component_type,
                "name": input.name,
                "files": {"src/lib.rs": input.source},
                "dependencies": ["rust_decimal", "rust_decimal_macros", "serde", "borsh", "anyhow"]
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let log: String = result["build_log"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .rev()
            .take(8000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if result["success"] != true {
            return Ok(json!({"success": false, "build_log": log}));
        }
        let bytes = STANDARD.decode(
            result["wasm_base64"]
                .as_str()
                .context("builder omitted artifact")?,
        )?;
        // Names are validated above; the directory belongs to the operator, not the model.
        let directory = config.artifact_dir.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&directory).await?;
        let extension = if bytes.starts_with(b"\0asm") {
            "wasm"
        } else {
            "cwasm"
        };
        let artifact = directory.join(format!("{}.{extension}", input.name));
        fs::write(&artifact, &bytes).await?;
        fs::write(directory.join(format!("{}.rs", input.name)), &input.source).await?;
        tracing::info!(name = %input.name, bytes = bytes.len(), path = %artifact.display(), "agent component built, not activated");
        Ok(
            json!({"success": true, "artifact": artifact, "bytes": bytes.len(), "activated": false, "build_log": log}),
        )
    };
    tokio::select! {
        biased;
        () = stop.cancelled() => anyhow::bail!("decision cancelled; remote build may still finish, but no code is activated"),
        result = build => result,
    }
}
