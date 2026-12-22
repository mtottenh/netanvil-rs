//! Plugin system for netanvil-rs.
//!
//! Provides multiple runtime backends for user-authored request generators
//! without requiring Rust compilation:
//!
//! - **WASM** (`wasm`): WebAssembly modules via wasmtime. Best performance
//!   for complex per-request logic. Pre-compiled, sandboxed, portable.
//!
//! - **Hybrid** (`hybrid`): Script defines configuration at setup time,
//!   native Rust executes the hot path. Zero per-request overhead.
//!
//! Lua and JavaScript are in the crates `netanvil-plugin-luajit` and
//! `netanvil-plugin-v8`.
//!
//! # Shared types
//!
//! The `types`, `spec` and `error` modules are public so that the script
//! runtimes in other crates can reuse them. `spec` is the only place that
//! knows what a plugin may return for each protocol.

pub mod error;
pub mod hybrid;
pub mod spec;
pub mod types;
pub mod wasm;

pub use error::{PluginError, Result};
pub use hybrid::{GeneratorConfig, HybridGenerator, WeightedPattern};
pub use spec::{OutputFields, PluginSetup, PluginSpec, SpecBuilder};
pub use types::ResponseConfig;
pub use wasm::{compile_wasm_module, WasmGenerator};
