//! Plugin system for netanvil-rs.
//!
//! Provides multiple runtime backends for user-authored request generators
//! without requiring Rust compilation:
//!
//! - **WASM** (`wasm`): WebAssembly modules via wasmtime. Best performance
//!   for complex per-request logic. Pre-compiled, portable.
//!
//! - **Hybrid** (`hybrid`): Script defines configuration at setup time,
//!   native Rust executes the hot path. Zero per-request overhead.
//!
//! - **Rhai** (`rhai_runtime`): Scripts in a language written in Rust. Slower
//!   than Lua.
//!
//! Lua and JavaScript are in the crates `netanvil-plugin-luajit` (or
//! `netanvil-plugin-lua54`) and `netanvil-plugin-v8`.
//!
//! # Limits
//!
//! Plugins are untrusted: whoever may submit a test chooses the plugin. Every
//! runtime runs plugin code under a time limit (`watchdog`) and a memory limit
//! and gives it no access to files, the network or the environment.
//!
//! # Shared types
//!
//! The `types`, `spec` and `error` modules are public so that the script
//! runtimes in other crates can reuse them. `spec` is the only place that
//! knows what a plugin may return for each protocol.

mod allocated;
pub mod callbacks;
mod compile_cost;
pub mod error;
pub mod hybrid;
pub mod rhai_runtime;
pub mod spec;
mod stack;
pub mod types;
mod wasi;
pub mod wasm;
pub mod watchdog;

pub use error::{PluginError, Result};
pub use hybrid::{GeneratorConfig, HybridGenerator, WeightedPattern};
pub use rhai_runtime::RhaiGenerator;
pub use spec::{mentions_update_targets, OutputFields, PluginSetup, PluginSpec, SpecBuilder};
pub use types::ResponseConfig;
pub use wasm::{compile_wasm_module, WasmGenerator};
pub use watchdog::Watch;
