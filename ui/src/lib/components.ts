// WASM component management — shapes shared between the editor page, the
// listing page, and the proxy API routes.
//
// `source` on disk is always a JSON blob `{files: {...}, dependencies: [...]}`
// persisted in the DuckDB `source` column. `null` means the component was
// registered by uploading raw .cwasm bytes (no source available to reopen).

export type ComponentType =
  | "strategy"
  | "transformer"
  | "multicall"
  | "evm_logs";

export interface ComponentSource {
  files: Record<string, string>;
  dependencies: string[];
}

export interface StrategyInfo {
  id: string;
  enabled: boolean;
  source: string | null;
  /// TOML config the plugin was last initialised with. Empty string when
  /// the operator has never set one. Surfaced in the editor as a
  /// `config.toml` tab that hot-reloads without rebuilding the wasm.
  config_toml?: string;
}

export interface TransformerInfo {
  id: string;
  enabled: boolean;
  source: string | null;
  /// TOML config the plugin was last initialised with. Empty string when the
  /// operator has never set one. Surfaced in the editor as a `config.toml`
  /// tab so it can be hot-reloaded without rebuilding the wasm.
  config_toml?: string;
}

export interface MultiCallInfo {
  id: string;
  venue: string;
  source: string | null;
  /// TOML config the multicall was last `init`-ed with. Empty string when the
  /// operator hasn't set one yet. Surfaced in the editor as a `config.toml`
  /// tab so it can be hot-reloaded without rebuilding the wasm.
  config_toml?: string;
}

export interface EvmLogInfo {
  id: string;
  venue: string;
  source: string | null;
}

export interface DeployResponse {
  success: boolean;
  build_log?: string;
  error?: string;
}

export interface BuildResponse {
  success: boolean;
  wasm_base64?: string;
  build_log: string;
}

export interface TestResponse {
  success: boolean;
  result?: {
    logs: string[];
    requests: unknown[];
  };
  build_log?: string;
  error?: string;
}

export function decodeSource(raw: string | null): ComponentSource {
  if (!raw) return { files: {}, dependencies: [] };
  try {
    const parsed = JSON.parse(raw);
    return {
      files: parsed.files ?? {},
      dependencies: parsed.dependencies ?? [],
    };
  } catch {
    return { files: {}, dependencies: [] };
  }
}

export function apiType(t: ComponentType): string {
  switch (t) {
    case "strategy":
      return "strategies";
    case "transformer":
      return "transformers";
    case "multicall":
      return "multicalls";
    case "evm_logs":
      return "logs";
  }
}

const STRATEGY_TEMPLATE = `use anyhow::Result;
use borsh::{BorshDeserialize, BorshSerialize};
use rengine_types::{ExecutionRequest, StrategyConfiguration};
use strategy_api::{bindings::export, impl_guest_from_plugin, Plugin};

struct MyStrategy;

#[derive(Default, BorshSerialize, BorshDeserialize)]
pub struct State;

impl Plugin for MyStrategy {
    type Config = ();
    type State = State;

    fn init(_config: &Self::Config) -> StrategyConfiguration {
        StrategyConfiguration {
            triggers_keys: <_>::default(),
            cooldown: None,
        }
    }

    fn execute(
        _config: &Self::Config,
        state: Self::State,
    ) -> Result<(Self::State, Vec<ExecutionRequest>), String> {
        Ok((state, vec![]))
    }
}

impl_guest_from_plugin!(MyStrategy, "my_strategy");
export!(MyStrategy with_types_in strategy_api::bindings);
`;

// Mirrors the shape of the \`market_features\` / \`market_features_ema\`
// transformers: TOML-driven market list, per-market state, trade-flow
// subscription, and indicator emission via \`SetIndicator\`. Uses only deps
// available to UI-deployed components (no \`rengine-macros\` — its
// \`ToIndicators\` derive isn't whitelisted by wasm-builder).
const TRANSFORMER_TEMPLATE = `//! Transformer starter — subscribes to trade flow for every configured
//! market and emits a cumulative volume indicator \`my_{market_id}_volume\`.
//!
//! Config (TOML):
//!
//! \`\`\`toml
//! markets = ["hyperliquid|eth/usd-perp"]
//! \`\`\`

use anyhow::Result;
use borsh::{BorshDeserialize, BorshSerialize};
use rengine_types::{
    ExecutionRequest, IndicatorKey, StateUpdateKey, StrategyConfiguration, VenueBookKey,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::collections::HashSet;
use strategy_api::{bindings::export, get_trade_flow, impl_guest_from_plugin, Plugin};

struct MyTransformer;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub markets: Vec<String>,
}

#[derive(Default, BorshSerialize, BorshDeserialize)]
pub struct State {
    pub volumes: Vec<Decimal>,
}

/// Flatten a canonical instrument ("venue|base/quote-market_type") into a
/// token safe to use inside an indicator key.
fn market_id(instrument: &str) -> String {
    instrument.replace(|c| "|/-".contains(c), "_")
}

impl Plugin for MyTransformer {
    type Config = Config;
    type State = State;

    fn init(config: &Self::Config) -> StrategyConfiguration {
        let mut keys = HashSet::new();
        for instrument in &config.markets {
            if let Ok(key) = instrument.parse::<VenueBookKey>() {
                keys.insert(StateUpdateKey::SetTradeFlow(key));
            }
        }
        StrategyConfiguration { triggers_keys: keys, cooldown: None }
    }

    fn execute(
        config: &Self::Config,
        mut state: Self::State,
    ) -> Result<(Self::State, Vec<ExecutionRequest>), String> {
        if state.volumes.len() != config.markets.len() {
            state.volumes.resize(config.markets.len(), dec!(0));
        }

        let all_trades = get_trade_flow().unwrap_or_default();
        let mut requests = Vec::new();

        for (idx, instrument) in config.markets.iter().enumerate() {
            let Ok(key) = instrument.parse::<VenueBookKey>() else { continue };
            if let Some(trades) = all_trades.get(&key) {
                for t in trades {
                    state.volumes[idx] += t.size * t.price;
                }
            }
            let name = format!("my_{}_volume", market_id(instrument));
            requests.push(ExecutionRequest::SetIndicator(
                IndicatorKey::from(name),
                state.volumes[idx],
            ));
        }

        Ok((state, requests))
    }
}

impl_guest_from_plugin!(MyTransformer, "my_transformer");
export!(MyTransformer with_types_in strategy_api::bindings);
`;

const MULTICALL_TEMPLATE = `use alloy::{primitives::Address, sol_types::SolCall};
use evm_multicall_api::{
    bindings::exports::multicall::multicall::plugin::Guest, impl_guest_from_multi_callplugin,
    MulticallPlugin, MulticallPluginConfig,
};
use evm_types::Call3;
use rengine_types::Action;

struct MyMulticall;

#[derive(Default, borsh::BorshSerialize, borsh::BorshDeserialize)]
pub struct State {}

impl MulticallPlugin for MyMulticall {
    type State = State;

    fn config() -> MulticallPluginConfig {
        MulticallPluginConfig::default()
    }

    fn init() -> Result<Self::State, String> {
        Ok(State::default())
    }

    fn requests() -> Vec<Call3> {
        vec![]
    }

    fn handle(state: Self::State, _results: Vec<Vec<u8>>) -> Result<(Self::State, Vec<Action>), String> {
        Ok((state, vec![]))
    }
}

impl_guest_from_multi_callplugin!(MyMulticall);
evm_multicall_api::bindings::export!(MyMulticall with_types_in evm_multicall_api::bindings);
`;

const EVM_LOGS_TEMPLATE = `use borsh::{BorshDeserialize, BorshSerialize};
use evm_logs_api::{
    bindings::{exports::evm_logs::evm_logs::plugin::Guest, evm_logs::evm_logs::host::Log},
    impl_guest_from_evm_logs_plugin, EvmLogsPlugin, LogSubscription,
};
use rengine_types::Action;

struct MyLogsPlugin;

#[derive(Default, BorshSerialize, BorshDeserialize)]
struct State;

impl EvmLogsPlugin for MyLogsPlugin {
    type State = State;

    fn init() -> (Self::State, LogSubscription) {
        (State::default(), LogSubscription::default())
    }

    fn handle_log(state: Self::State, _log: Log) -> (Self::State, Vec<Action>) {
        (state, vec![])
    }
}

impl_guest_from_evm_logs_plugin!(MyLogsPlugin);
evm_logs_api::bindings::export!(MyLogsPlugin with_types_in evm_logs_api::bindings);
`;

export function templateFor(type: ComponentType): ComponentSource {
  const src = (() => {
    switch (type) {
      case "strategy":
        return STRATEGY_TEMPLATE;
      case "transformer":
        return TRANSFORMER_TEMPLATE;
      case "multicall":
        return MULTICALL_TEMPLATE;
      case "evm_logs":
        return EVM_LOGS_TEMPLATE;
    }
  })();
  // `borsh`, `rust_decimal`, `rust_decimal_macros`, and `anyhow` are
  // auto-wired by the wasm-builder for strategy/transformer; only extras the
  // template actually imports need listing here.
  const dependencies = type === "transformer" ? ["serde"] : [];
  return { files: { "src/lib.rs": src }, dependencies };
}

export function componentTypeLabel(type: ComponentType): string {
  switch (type) {
    case "strategy":
      return "Strategy";
    case "transformer":
      return "Transformer";
    case "multicall":
      return "Multicall";
    case "evm_logs":
      return "EVM Logs";
  }
}

export function componentTypeLabelPlural(type: ComponentType): string {
  switch (type) {
    case "strategy":
      return "Strategies";
    case "transformer":
      return "Transformers";
    case "multicall":
      return "Multicalls";
    case "evm_logs":
      return "EVM Logs";
  }
}
