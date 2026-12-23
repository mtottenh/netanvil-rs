//! Generator factories for plugins.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use netanvil_core::GenericGeneratorFactory;
use netanvil_http::HttpGeneratorFactory;
use netanvil_plugin::{
    compile_wasm_module, HybridGenerator, PluginError, PluginSetup, PluginSpec, WasmGenerator,
};
use netanvil_plugin_luajit::LuaJitGenerator;
use netanvil_types::{NetAnvilError, PluginConfig, PluginType, RequestGenerator, Result};

/// Remembers the first plugin that failed to load on an I/O worker.
///
/// A generator factory cannot return an error to the engine, so a test with
/// such a failure is turned into one that failed after it has ended.
#[derive(Clone, Default)]
pub(crate) struct LoadFailure(Arc<Mutex<Option<String>>>);

impl LoadFailure {
    fn set(&self, message: &str) {
        let mut first = self.0.lock().unwrap();
        first.get_or_insert_with(|| message.into());
    }

    pub(crate) fn check(&self) -> Result<()> {
        match self.0.lock().unwrap().take() {
            Some(message) => Err(NetAnvilError::Other(message)),
            None => Ok(()),
        }
    }
}

/// Whether JavaScript plugins may run in this process.
#[cfg(feature = "v8")]
static JS_ALLOWED: AtomicBool = AtomicBool::new(false);

/// Accept JavaScript plugins from now on.
///
/// The limits of plugins do not hold for a malicious script: V8 cannot
/// interrupt some of its functions, and ends the process when others need too
/// much memory. So this is for processes where whoever starts the tests also
/// owns the process. The other plugin runtimes need no such permission.
#[cfg(feature = "v8")]
pub fn allow_js_plugins() {
    JS_ALLOWED.store(true, Ordering::Relaxed);
}

/// Whether the Lua scripts of `Lua` plugins are compiled.
static LUA_JIT: AtomicBool = AtomicBool::new(false);

/// Compile Lua plugins from now on, which makes long computations faster.
///
/// Compiled code cannot be interrupted: a script with an endless loop then
/// blocks its thread for good. So this is for processes where whoever starts
/// the tests also owns the process, like
/// `allow_js_plugins`.
pub fn compile_lua_plugins() {
    LUA_JIT.store(true, Ordering::Relaxed);
}

/// Build the generator factory for a plugin, for any protocol.
///
/// One generator is created and discarded first, so that everything a script
/// does while loading has succeeded once before the test starts.
pub(crate) fn factory<S: PluginSpec>(
    plugin: &PluginConfig,
    targets: &[String],
    config: S::Config,
    failure: &LoadFailure,
) -> Result<GenericGeneratorFactory<S>> {
    let load_error = |e| load_error(plugin.plugin_type, e);
    let setup = PluginSetup::<S>::new(targets, config)
        .map_err(load_error)?
        .with_limits(plugin.limits)
        .with_lua_jit(LUA_JIT.load(Ordering::Relaxed));
    match plugin.plugin_type {
        PluginType::Lua => {
            let script = script(plugin)?;
            per_core(failure, move || {
                LuaJitGenerator::with_setup(&script, setup.clone())
            })
        }
        PluginType::Wasm => {
            let (engine, module) = compile_wasm_module(&plugin.source).map_err(load_error)?;
            per_core(failure, move || {
                WasmGenerator::with_setup(&engine, &module, setup.clone())
            })
        }
        #[cfg(feature = "v8")]
        PluginType::Js if !JS_ALLOWED.load(Ordering::Relaxed) => Err(PluginError::Init(
            "JavaScript plugins are not allowed here, because their limits cannot be \
                 enforced reliably; start the agent with --allow-js-plugins if you trust \
                 everybody who can submit tests to it"
                .into(),
        )),
        #[cfg(feature = "v8")]
        PluginType::Js => {
            let script = script(plugin)?;
            per_core(failure, move || {
                netanvil_plugin_v8::V8Generator::with_setup(&script, setup.clone())
            })
        }
        #[cfg(not(feature = "v8"))]
        PluginType::Js => Err(PluginError::Init(
            "JavaScript support is not built in; rebuild with `--features v8`".into(),
        )),
        PluginType::Hybrid => Err(PluginError::Init("hybrid plugins only support HTTP".into())),
    }
    .map_err(load_error)
}

/// Like [`factory`], with hybrid plugins, which exist only for HTTP.
pub(crate) fn http_factory(
    plugin: &PluginConfig,
    targets: &[String],
    failure: &LoadFailure,
) -> Result<HttpGeneratorFactory> {
    if plugin.plugin_type != PluginType::Hybrid {
        return factory(plugin, targets, (), failure);
    }
    netanvil_plugin_luajit::config_from_lua(&script(plugin)?, plugin.limits)
        .and_then(|config| per_core(failure, move || HybridGenerator::new(config.clone())))
        .map_err(|e| load_error(PluginType::Hybrid, e))
}

fn script(plugin: &PluginConfig) -> Result<String> {
    String::from_utf8(plugin.source.clone())
        .map_err(|_| NetAnvilError::Config("plugin source is not valid UTF-8 text".into()))
}

fn load_error(plugin_type: PluginType, e: PluginError) -> NetAnvilError {
    NetAnvilError::Config(format!("failed to load {plugin_type:?} plugin: {e}"))
}

fn per_core<G: RequestGenerator + 'static>(
    failure: &LoadFailure,
    create: impl Fn() -> netanvil_plugin::Result<G> + Send + Sync + 'static,
) -> netanvil_plugin::Result<GenericGeneratorFactory<G::Spec>> {
    create()?;
    let failure = failure.clone();
    Ok(Box::new(move |core_id| match create() {
        Ok(generator) => Box::new(generator),
        // The same code just loaded successfully, so only a script whose
        // loading is not deterministic can fail here.
        Err(e) => {
            let message =
                format!("plugin loaded once but then failed to load on core {core_id}: {e}");
            failure.set(&message);
            panic!("{message}")
        }
    }))
}
