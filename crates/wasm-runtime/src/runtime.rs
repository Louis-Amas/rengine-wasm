use crate::{
    impl_imports_for,
    strategy::{Strategy, StrategyImports},
    types::WasmStateWrapper,
};
use anyhow::Result;
use rengine_types::{PublicTrade, VenueBookKey};
use std::{collections::HashMap, sync::Arc};
use wasmtime::{
    component::{HasSelf, Linker},
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder,
};

/// Hard ceiling on a store's total WASM linear memory. Components are
/// operator-supplied; without this a buggy or hostile guest that calls
/// `memory.grow` in a loop would allocate until the host trader OOMs, taking
/// down live trading. 1 GiB is far above any legitimate strategy footprint
/// (strategies hold small state) yet bounds the blast radius of a runaway
/// guest. Growth past the cap traps the guest instead of the host.
const MAX_WASM_MEMORY_BYTES: usize = 1 << 30;
use wasmtime_wasi::{
    p2::add_to_linker_sync, ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView,
};

/// Execute a WASM host call safely from any thread context.
///
/// `add_to_linker_sync` routes WASI host calls through a shim that does
/// `tokio::runtime::Handle::block_on`, which panics with
/// "Cannot start a runtime from within a runtime" when the caller is itself a
/// tokio worker. Lifting the current thread out of the async pool via
/// `block_in_place` removes the worker marker so the nested `block_on` is
/// allowed. Outside a runtime (unit tests) we just call the closure directly.
pub(crate) fn in_wasm_context<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    match tokio::runtime::Handle::try_current() {
        Ok(h)
            if matches!(
                h.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            ) =>
        {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

pub struct WasmState {
    pub inner: WasmStateWrapper,
    pub wasi_ctx: WasiCtx,
    pub resource_table: ResourceTable,
    /// Per-store resource limits (linear-memory ceiling). Installed via
    /// `store.limiter(...)` so a guest cannot grow memory without bound.
    pub limits: StoreLimits,
}

impl_imports_for!(StrategyImports, WasmState);

// SAFETY: `WasmState` is only ever accessed through the single `Store` owned by
// a `Runtime`, and that `Runtime` is reached exclusively under a
// `tokio::sync::RwLock` write guard (see `StrategiesHandler` / `TransformersHandler`
// / `EvmReaderHandler`), which serializes every call into the store. There is
// therefore never concurrent aliasing of the contained `Store` state, even
// though successive executions may land on different multi-thread worker
// threads. The manual impls exist because some WASI-context members are not
// `Sync`; the external locking discipline above is what makes this sound — do
// not touch the store off the write-lock path.
unsafe impl Send for WasmState {}
unsafe impl Sync for WasmState {}

impl WasiView for WasmState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi_ctx,
            table: &mut self.resource_table,
        }
    }
}

/// Configuration for WASM execution resource limits.
#[derive(Debug, Clone, Default)]
pub struct FuelConfig {
    /// Maximum fuel units per execution (None = unlimited).
    pub max_fuel: Option<u64>,
    /// Whether to enable epoch-based interruption.
    pub epoch_interruption: bool,
}

pub struct Runtime {
    pub engine: Engine,
    pub linker: Linker<WasmState>,
    pub store: Store<WasmState>,
    fuel_config: FuelConfig,
}

impl Runtime {
    // FIXME: Known limitation is shared between runtime. The use of it should be extra careful.
    pub fn new(state: Arc<rengine_types::SharedState>) -> Result<Self> {
        Self::new_with_fuel(state, FuelConfig::default())
    }

    pub fn new_with_fuel(
        state: Arc<rengine_types::SharedState>,
        fuel_config: FuelConfig,
    ) -> Result<Self> {
        let mut config = Config::new();
        config.async_support(false);
        config.wasm_component_model(true);
        config.debug_info(false);

        if fuel_config.max_fuel.is_some() {
            config.consume_fuel(true);
        }
        if fuel_config.epoch_interruption {
            config.epoch_interruption(true);
        }

        let engine = Engine::new(&config)?;
        Self::new_with_engine(engine, state, fuel_config)
    }

    /// Build a runtime on top of an already-constructed [`Engine`]. An
    /// `Engine` is comparatively expensive (it initializes Cranelift and owns
    /// the compiled-module / cwasm code cache), and it is cheaply `Clone`-able
    /// (`Arc` inside). Sharing one avoids paying that cost — and duplicating
    /// the code cache — for every short-lived runtime (e.g. one per EVM log
    /// reader). The caller is responsible for ensuring `engine`'s `Config`
    /// matches `fuel_config` (fuel/epoch flags); the in-crate callers pass a
    /// matching pair.
    pub fn new_with_engine(
        engine: Engine,
        state: Arc<rengine_types::SharedState>,
        fuel_config: FuelConfig,
    ) -> Result<Self> {
        let mut builder = WasiCtxBuilder::new();

        let inner = WasmStateWrapper {
            state,
            logs: Default::default(),
            aggregated_trade_flows: Default::default(),
            trade_flow_encoded: None,
        };

        let wasi_ctx = builder.build();
        let resource_table = ResourceTable::new();

        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_WASM_MEMORY_BYTES)
            .build();

        let mut store = Store::new(
            &engine,
            WasmState {
                inner,
                wasi_ctx,
                resource_table,
                limits,
            },
        );
        store.limiter(|state| &mut state.limits);

        if let Some(fuel) = fuel_config.max_fuel {
            store.set_fuel(fuel)?;
        }
        if fuel_config.epoch_interruption {
            store.epoch_deadline_trap();
        }

        let mut linker: Linker<WasmState> = Linker::new(&engine);

        add_to_linker_sync(&mut linker)?;
        Strategy::add_to_linker::<_, HasSelf<_>>(&mut linker, |state: &mut _| state)?;

        Ok(Self {
            engine,
            store,
            linker,
            fuel_config,
        })
    }

    pub fn take_logs(&mut self) -> Vec<String> {
        std::mem::take(&mut self.store.data_mut().inner.logs)
    }

    /// Shared engine handle (cheap `Arc` clone). Use with [`Runtime::new_with_engine`]
    /// to stand up a sibling runtime — its own `Store`, the same compiled-code
    /// cache — for one plugin instance, so dropping that runtime reclaims the
    /// instance's linear memory without affecting other plugins.
    pub fn engine(&self) -> Engine {
        self.engine.clone()
    }

    /// The shared engine-state handle this runtime was built with, so a sibling
    /// runtime can be created over the same `State`.
    pub fn state(&self) -> Arc<rengine_types::SharedState> {
        self.store.data().inner.state.clone()
    }

    /// Set the aggregated trade flows for the current execution cycle
    pub fn set_aggregated_trade_flows(
        &mut self,
        trade_flows: Arc<HashMap<VenueBookKey, Vec<PublicTrade>>>,
    ) {
        let inner = &mut self.store.data_mut().inner;
        inner.aggregated_trade_flows = trade_flows;
        // Invalidate the memoized encode; it is rebuilt lazily on first read.
        inner.trade_flow_encoded = None;
    }

    /// Clear the aggregated trade flows after execution
    pub fn clear_aggregated_trade_flows(&mut self) {
        let inner = &mut self.store.data_mut().inner;
        inner.aggregated_trade_flows = Arc::new(HashMap::new());
        inner.trade_flow_encoded = None;
    }

    /// Refuel the store before each execution (if fuel metering is enabled).
    pub fn refuel(&mut self) -> Result<()> {
        if let Some(max_fuel) = self.fuel_config.max_fuel {
            let remaining = self.store.get_fuel().unwrap_or(0);
            if remaining < max_fuel {
                self.store.set_fuel(max_fuel)?;
            }
        }
        Ok(())
    }

    /// Get remaining fuel (returns None if fuel metering is disabled).
    pub fn remaining_fuel(&self) -> Option<u64> {
        if self.fuel_config.max_fuel.is_some() {
            self.store.get_fuel().ok()
        } else {
            None
        }
    }

    /// Get a reference to the engine (needed for epoch incrementing).
    pub fn engine_ref(&self) -> &Engine {
        &self.engine
    }
}
