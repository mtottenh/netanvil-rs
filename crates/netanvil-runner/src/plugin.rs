//! Generator factories for plugins.

#[cfg(feature = "v8")]
use std::sync::atomic::{AtomicBool, Ordering};

use netanvil_core::GenericGeneratorFactory;
use netanvil_http::HttpGeneratorFactory;
use netanvil_plugin::{
    compile_wasm_module, HybridGenerator, PluginError, PluginSetup, PluginSpec, RhaiGenerator,
    WasmGenerator,
};
#[cfg(feature = "lua54")]
use netanvil_plugin_lua54::{config_from_lua, Lua54Generator as LuaGenerator};
#[cfg(not(feature = "lua54"))]
use netanvil_plugin_luajit::{config_from_lua, LuaJitGenerator as LuaGenerator};
use netanvil_types::target::TargetChanges;
use netanvil_types::{
    NetAnvilError, PluginConfig, PluginType, ProtocolSpec, RequestGenerator, Result,
};

/// The generators of a plugin.
pub(crate) struct Generators<F> {
    pub(crate) factory: F,
    /// The plugin handles responses, so it may need their headers.
    pub(crate) wants_responses: bool,
    /// It needs their bodies as well.
    pub(crate) wants_response_bodies: bool,
    pub(crate) target_changes: TargetChanges,
}

impl<S: ProtocolSpec + 'static> Generators<GenericGeneratorFactory<S>> {
    /// Those that are not of a plugin.
    pub(crate) fn native(factory: GenericGeneratorFactory<S>) -> Self {
        Self {
            target_changes: factory(0).target_changes(),
            wants_responses: false,
            wants_response_bodies: false,
            factory,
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
/// owns the process. Most other plugin runtimes need no such permission. Python
/// does not ask for it either, although its scripts can do even more: whoever
/// builds with it has decided that.
///
/// Fails if this build does not support JavaScript.
#[cfg(feature = "v8")]
pub fn allow_js_plugins() -> Result<()> {
    JS_ALLOWED.store(true, Ordering::Relaxed);
    Ok(())
}

#[cfg(not(feature = "v8"))]
pub fn allow_js_plugins() -> Result<()> {
    Err(load_error(PluginType::Js, no_javascript()))
}

#[cfg(not(feature = "v8"))]
fn no_javascript() -> PluginError {
    PluginError::Init("JavaScript support is not built in; rebuild with `--features v8`".into())
}

/// Build the generator factory for a plugin, for any protocol.
///
/// One generator is created and discarded first, so that everything a script
/// does while loading has succeeded once before the test starts.
pub(crate) fn factory<S: PluginSpec>(
    plugin: &PluginConfig,
    targets: &[String],
    config: S::Config,
) -> Result<Generators<GenericGeneratorFactory<S>>> {
    let load_error = |e| load_error(plugin.plugin_type, e);
    let setup = PluginSetup::<S>::new(targets, config)
        .map_err(load_error)?
        .with_limits(plugin.limits);
    match plugin.plugin_type {
        PluginType::Lua => {
            let script = script(plugin)?;
            per_core(move || LuaGenerator::with_setup(&script, setup.clone()))
        }
        PluginType::Wasm => {
            let (engine, module) = compile_wasm_module(&plugin.source).map_err(load_error)?;
            per_core(move || WasmGenerator::with_setup(&engine, &module, setup.clone()))
        }
        PluginType::Rhai => {
            let script = script(plugin)?;
            per_core(move || RhaiGenerator::with_setup(&script, setup.clone()))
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
            per_core(move || netanvil_plugin_v8::V8Generator::with_setup(&script, setup.clone()))
        }
        #[cfg(not(feature = "v8"))]
        PluginType::Js => Err(no_javascript()),
        #[cfg(feature = "python")]
        PluginType::Python => {
            let script = script(plugin)?;
            per_core(move || {
                netanvil_plugin_python::PythonGenerator::with_setup(&script, setup.clone())
            })
        }
        #[cfg(not(feature = "python"))]
        PluginType::Python => Err(PluginError::Init(
            "Python support is not built in; rebuild with `--features python`".into(),
        )),
        PluginType::Hybrid => Err(PluginError::Init("hybrid plugins only support HTTP".into())),
    }
    .map_err(load_error)
}

/// Like [`factory`], with hybrid plugins, which exist only for HTTP.
pub(crate) fn http_factory(
    plugin: &PluginConfig,
    targets: &[String],
) -> Result<Generators<HttpGeneratorFactory>> {
    if plugin.plugin_type != PluginType::Hybrid {
        return factory(plugin, targets, ());
    }
    config_from_lua(&script(plugin)?, plugin.limits)
        .and_then(|config| per_core(move || HybridGenerator::new(config.clone())))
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
    create: impl Fn() -> netanvil_plugin::Result<G> + Send + Sync + 'static,
) -> netanvil_plugin::Result<Generators<GenericGeneratorFactory<G::Spec>>> {
    let first = create()?;
    let (wants_responses, target_changes) = (first.wants_responses(), first.target_changes());
    let wants_response_bodies = first.wants_response_bodies();
    drop(first);
    let factory: GenericGeneratorFactory<G::Spec> = Box::new(move |core_id| match create() {
        Ok(generator) => Box::new(generator),
        // The same code just loaded successfully, so only a script whose
        // loading is not deterministic can fail here. The engine turns the
        // panic into an error before the test starts.
        Err(e) => panic!("plugin loaded once but then failed to load on core {core_id}: {e}"),
    });
    Ok(Generators {
        factory,
        wants_responses,
        wants_response_bodies,
        target_changes,
    })
}
