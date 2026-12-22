//! Plugin system for netanvil-rs.
//!
//! Provides multiple runtime backends for user-authored request generators
//! without requiring Rust compilation:
//!
//! - **WASM** (`wasm`): WebAssembly modules via wasmtime. Best performance
//!   for complex per-request logic. Pre-compiled, sandboxed, portable.
//!
//! - **Rhai** (`rhai_runtime`): Rhai scripts. Pure Rust, zero unsafe,
//!   familiar syntax. Suitable for configuration; marginal for hot path.
//!
//! - **Hybrid** (`hybrid`): Script defines configuration at setup time,
//!   native Rust executes the hot path. Zero per-request overhead.
//!
//! Lua runtimes are in separate crates to allow simultaneous LuaJIT + Lua 5.4:
//! - `netanvil-plugin-luajit` — LuaJIT (~2.1μs/call)
//! - `netanvil-plugin-lua54` — Lua 5.4 (~2.9μs/call)
//!
//! # Shared types
//!
//! The `types`, `spec` and `error` modules are public so that the script
//! runtimes in other crates can reuse them. `spec` is the only place that
//! knows what a plugin may return for each protocol.

pub mod error;
pub mod hybrid;
pub mod rhai_runtime;
pub mod spec;
pub mod types;
pub mod wasm;

pub use error::{PluginError, Result};
pub use hybrid::{GeneratorConfig, HybridGenerator, WeightedPattern};
pub use rhai_runtime::RhaiGenerator;
pub use spec::{OutputFields, PluginSetup, PluginSpec, SpecBuilder};
pub use types::ResponseConfig;
pub use wasm::{compile_wasm_module, WasmGenerator};
