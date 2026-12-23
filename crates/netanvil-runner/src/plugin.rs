//! Generator factories for plugins.

use netanvil_core::GenericGeneratorFactory;
use netanvil_http::HttpGeneratorFactory;
use netanvil_plugin::{
    compile_wasm_module, HybridGenerator, PluginError, PluginSetup, PluginSpec, WasmGenerator,
};
use netanvil_plugin_luajit::LuaJitGenerator;
use netanvil_types::{NetAnvilError, PluginConfig, PluginType, RequestGenerator, Result};

/// The generators of a plugin.
pub(crate) struct Generators<F> {
    pub(crate) factory: F,
    /// The plugin handles responses, so it needs their headers and bodies.
    pub(crate) wants_responses: bool,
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
    let setup = PluginSetup::<S>::new(targets, config).map_err(load_error)?;
    match plugin.plugin_type {
        PluginType::Lua => {
            let script = script(plugin)?;
            per_core(move || LuaJitGenerator::with_setup(&script, setup.clone()))
        }
        PluginType::Wasm => {
            let (engine, module) = compile_wasm_module(&plugin.source).map_err(load_error)?;
            per_core(move || WasmGenerator::with_setup(&engine, &module, setup.clone()))
        }
        #[cfg(feature = "v8")]
        PluginType::Js => {
            let script = script(plugin)?;
            per_core(move || netanvil_plugin_v8::V8Generator::with_setup(&script, setup.clone()))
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
) -> Result<Generators<HttpGeneratorFactory>> {
    if plugin.plugin_type != PluginType::Hybrid {
        return factory(plugin, targets, ());
    }
    netanvil_plugin_luajit::config_from_lua(&script(plugin)?)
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
    let wants_responses = create()?.wants_responses();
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
    })
}
