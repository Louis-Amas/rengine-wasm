//! Built-in (in-process) multicall readers.
//!
//! Each submodule implements [`crate::native_multicall::NativeMulticallReader`]
//! and is registered on the [`crate::EvmReaderHandler`] at engine startup —
//! no `cargo component build` step required.

pub mod generic_allowance;
pub mod generic_balance;

pub use generic_allowance::{GenericAllowanceConfig, GenericAllowanceMulticall};
pub use generic_balance::{GenericBalanceConfig, GenericBalanceMulticall};
