use crate::{
    impl_imports_for,
    strategy::{Strategy, StrategyImports},
    types::WasmStateWrapper,
};
use anyhow::Result;
use parking_lot::RwLock;
use rengine_types::{PublicTrade, State, VenueBookKey};
use std::{collections::HashMap, sync::Arc};
use wasmtime::{
    component::{HasSelf, Linker},
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder,
};


const MAX_WASM_MEMORY_BYTES: usize = 1 << 30;
use wasmtime_wasi::{
    p2::add_to_linker_sync, ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView,
};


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


    pub limits: StoreLimits,
}

impl_imports_for!(StrategyImports, WasmState);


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


#[derive(Debug, Clone, Default)]
pub struct FuelConfig {

    pub max_fuel: Option<u64>,

    pub epoch_interruption: bool,
}

pub struct Runtime {
    pub engine: Engine,
    pub linker: Linker<WasmState>,
    pub store: Store<WasmState>,
    fuel_config: FuelConfig,
}

impl Runtime {

    pub fn new(state: Arc<RwLock<State>>) -> Result<Self> {
        Self::new_with_fuel(state, FuelConfig::default())
    }

    pub fn new_with_fuel(state: Arc<RwLock<State>>, fuel_config: FuelConfig) -> Result<Self> {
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


    pub fn new_with_engine(
        engine: Engine,
        state: Arc<RwLock<State>>,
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


    pub fn engine(&self) -> Engine {
        self.engine.clone()
    }


    pub fn state(&self) -> Arc<RwLock<State>> {
        self.store.data().inner.state.clone()
    }


    pub fn set_aggregated_trade_flows(
        &mut self,
        trade_flows: Arc<HashMap<VenueBookKey, Vec<PublicTrade>>>,
    ) {
        let inner = &mut self.store.data_mut().inner;
        inner.aggregated_trade_flows = trade_flows;

        inner.trade_flow_encoded = None;
    }


    pub fn clear_aggregated_trade_flows(&mut self) {
        let inner = &mut self.store.data_mut().inner;
        inner.aggregated_trade_flows = Arc::new(HashMap::new());
        inner.trade_flow_encoded = None;
    }


    pub fn refuel(&mut self) -> Result<()> {
        if let Some(max_fuel) = self.fuel_config.max_fuel {
            let remaining = self.store.get_fuel().unwrap_or(0);
            if remaining < max_fuel {
                self.store.set_fuel(max_fuel)?;
            }
        }
        Ok(())
    }


    pub fn remaining_fuel(&self) -> Option<u64> {
        if self.fuel_config.max_fuel.is_some() {
            self.store.get_fuel().ok()
        } else {
            None
        }
    }


    pub fn engine_ref(&self) -> &Engine {
        &self.engine
    }
}
