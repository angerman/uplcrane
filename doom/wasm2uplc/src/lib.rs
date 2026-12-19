//! `wasm2uplc` — lower WebAssembly modules to `uplcrane-v2` UPLC `.flat`.
//!
//! See `module.rs` (parsing), `compile.rs` (lowering) and `helpers.rs`
//! (numeric conversion terms) for the architecture.

pub mod compile;
pub mod helpers;
pub mod module;

pub use compile::{LowerConfig, lower_module};
pub use module::{LowerError, Module, Result, parse_module};
