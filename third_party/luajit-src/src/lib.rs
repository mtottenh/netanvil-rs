//! Replaces the crate of the same name, with which `mlua` builds LuaJIT.
//!
//! The time limit of plugins relies on hooks. By default, compiled code does
//! not look at them, so an endless loop that got compiled never ends. LuaJIT
//! has an option for this, but neither `mlua` nor the original crate offer it.
//! Everything else, including the source of LuaJIT, comes from the original.

pub use original::Artifacts;

/// Compiled code checks for hooks at the start of each trace, which includes
/// every iteration of a loop.
const OPTION: &str = "-DLUAJIT_ENABLE_CHECKHOOK";

/// The part of the original interface that `mlua-sys` uses.
pub struct Build(original::Build);

impl Build {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(original::Build::new())
    }

    pub fn lua52compat(&mut self, enabled: bool) -> &mut Self {
        self.0.lua52compat(enabled);
        self
    }

    pub fn build(&mut self) -> Artifacts {
        // The makefile takes its variables from the environment. The original
        // sets some of them, but not this one.
        const FLAGS: &str = "TARGET_CFLAGS";
        let flags = std::env::var(FLAGS).unwrap_or_default();
        println!("cargo:rerun-if-env-changed={FLAGS}");
        // Build scripts have a single thread.
        std::env::set_var(FLAGS, format!("{flags} {OPTION}"));
        let artifacts = self.0.build();
        // `netanvil-plugin-luajit` needs what this defines. Without this crate,
        // for example because Cargo.lock names another version, it cannot be
        // linked. Otherwise the time limit would be lost without an error.
        cc::Build::new()
            .file(concat!(env!("CARGO_MANIFEST_DIR"), "/src/marker.c"))
            .compile("netanvil_luajit_marker");
        artifacts
    }
}
