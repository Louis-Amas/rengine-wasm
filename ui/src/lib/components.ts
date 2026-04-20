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
}

export interface TransformerInfo {
  id: string;
  enabled: boolean;
  source: string | null;
}

export interface MultiCallInfo {
  id: string;
  venue: string;
  source: string | null;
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
  return t === "evm_logs" ? "logs" : `${t}s`;
}

const STRATEGY_TEMPLATE = `use anyhow::Result;
use rengine_types::Action;
use strategy_api::{
    bindings::{exports::strategy::strategy::plugin::Guest, strategy::strategy::host::trace},
    impl_guest_from_plugin, Plugin, StrategyConfiguration,
};

struct MyStrategy;

#[derive(Default, borsh::BorshSerialize, borsh::BorshDeserialize)]
pub struct State;

impl Plugin for MyStrategy {
    type State = State;

    fn init() -> Result<(Self::State, StrategyConfiguration)> {
        trace("strategy init");
        Ok((State::default(), StrategyConfiguration::default()))
    }

    fn execute(state: Self::State) -> Result<(Self::State, Vec<Action>)> {
        trace("strategy tick");
        Ok((state, vec![]))
    }
}

impl_guest_from_plugin!(MyStrategy, "my_strategy");
strategy_api::bindings::export!(MyStrategy with_types_in strategy_api::bindings);
`;

const TRANSFORMER_TEMPLATE = STRATEGY_TEMPLATE.replace(
  /MyStrategy/g,
  "MyTransformer",
).replace("\"my_strategy\"", "\"my_transformer\"");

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
  return { files: { "src/lib.rs": src }, dependencies: ["borsh"] };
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
