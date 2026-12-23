//! Replaces the crate of the same name, with which `mlua` builds LuaJIT.
//!
//! The time limit of plugins relies on hooks. By default, compiled code does
//! not look at them, so an endless loop that got compiled never ends. LuaJIT
//! has an option for this, but neither `mlua` nor the original crate offer it.
//!
//! The memory limit relies on LuaJIT coping with allocations that fail, which it
//! does not everywhere. `memory.c` stands between LuaJIT and its allocator and
//! takes care of that.
//!
//! Everything else, including the source of LuaJIT, comes from the original.

pub use original::Artifacts;

const OPTIONS: &str = concat!(
    // Compiled code checks for hooks at the start of each trace, which includes
    // every iteration of a loop.
    "-DLUAJIT_ENABLE_CHECKHOOK",
    // `memory.c` defines functions with the names on the left.
    " -Dlua_newstate=netanvil_original_newstate",
    " -Dlua_getallocf=netanvil_original_getallocf",
    " -Dlua_setallocf=netanvil_original_setallocf",
);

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
        // There, the options below would have no effect.
        let target = std::env::var("TARGET").unwrap();
        assert!(
            !target.contains("msvc"),
            "Lua plugins with LuaJIT cannot be built with MSVC. Use the feature `lua54`."
        );
        // The makefile takes its variables from the environment. The original
        // sets some of them, but not this one.
        const FLAGS: &str = "TARGET_CFLAGS";
        let flags = std::env::var(FLAGS).unwrap_or_default();
        println!("cargo:rerun-if-env-changed={FLAGS}");
        // Build scripts have a single thread.
        std::env::set_var(FLAGS, format!("{flags} {OPTIONS}"));
        let artifacts = self.0.build();
        // The headers with the internals of LuaJIT are only there.
        let source = artifacts.include_dir().with_file_name("build").join("src");
        const MEMORY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/memory.c");
        println!("cargo:rerun-if-changed={MEMORY}");
        cc::Build::new()
            .file(MEMORY)
            .include(source)
            .compile("netanvil_luajit_memory");
        artifacts
    }
}
