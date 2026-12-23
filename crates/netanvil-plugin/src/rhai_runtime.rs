//! Rhai plugin runtime.
//!
//! Rhai is a Rust-native scripting language designed for embedding. It has
//! zero unsafe code and a familiar syntax. Performance is lower than LuaJIT
//! but it has excellent Rust integration.
//!
//! # Instance-per-core
//!
//! Each `RhaiGenerator` owns its own `Engine` and `AST`. The Rhai Engine is
//! not the same as wasmtime's Engine — it includes the interpreter state.

use rhai::{Dynamic, Engine, Map, Scope, AST};

use crate::error::{PluginError, Result};
use crate::spec::{wrong_type, OutputFields, PluginSetup, PluginSpec, SpecBuilder};
use crate::types::PluginRequestContext;

/// A RequestGenerator backed by a Rhai script.
///
/// The Rhai script must define a function `generate(ctx)` that receives an
/// object map with `{request_id, core_id, is_sampled, session_id}` and
/// returns an object map with the fields of the protocol (see `spec`).
pub struct RhaiGenerator<S: PluginSpec> {
    engine: Engine,
    ast: AST,
    scope: Scope<'static>,
    has_on_response: bool,
    specs: SpecBuilder<S>,
}

impl<S: PluginSpec> RhaiGenerator<S> {
    /// Create a new RhaiGenerator with default protocol options.
    pub fn new(script: &str, targets: &[String]) -> Result<Self> {
        Self::with_setup(script, PluginSetup::new(targets, S::Config::default())?)
    }

    /// Create a new RhaiGenerator from Rhai source code.
    pub fn with_setup(script: &str, setup: PluginSetup<S>) -> Result<Self> {
        let engine = Engine::new();

        let ast = engine
            .compile(script)
            .map_err(|e| PluginError::Rhai(format!("compile: {e}")))?;

        let mut scope = Scope::new();

        // Set targets as a global variable accessible from the script
        let targets_array: rhai::Array = setup
            .targets()
            .iter()
            .map(|s| Dynamic::from(s.clone()))
            .collect();
        scope.push("targets", targets_array);
        scope.push("counter", 0_i64);

        // Run the script once to define functions and initialize state
        engine
            .run_ast_with_scope(&mut scope, &ast)
            .map_err(|e| PluginError::Rhai(format!("init: {e}")))?;

        if !ast
            .iter_functions()
            .any(|f| f.name == "generate" && f.params.len() == 1)
        {
            return Err(PluginError::Rhai("script must define generate(ctx)".into()));
        }
        let has_on_response = ast.iter_functions().any(|f| f.name == "on_response");

        Ok(Self {
            engine,
            ast,
            scope,
            has_on_response,
            specs: SpecBuilder::new(setup),
        })
    }

    fn ctx_to_map(&self, ctx: &PluginRequestContext) -> Map {
        let mut map = Map::new();
        map.insert("request_id".into(), Dynamic::from(ctx.request_id as i64));
        map.insert("core_id".into(), Dynamic::from(ctx.core_id as i64));
        map.insert("is_sampled".into(), Dynamic::from(ctx.is_sampled));
        match ctx.session_id {
            Some(id) => map.insert("session_id".into(), Dynamic::from(id as i64)),
            None => map.insert("session_id".into(), Dynamic::UNIT),
        };
        map
    }
}

impl<S: PluginSpec> netanvil_types::RequestGenerator for RhaiGenerator<S> {
    type Spec = S;

    fn generate(
        &mut self,
        context: &netanvil_types::RequestContext,
    ) -> std::result::Result<S, netanvil_types::GenerateError> {
        let plugin_ctx = PluginRequestContext::from(context);
        let ctx_map = self.ctx_to_map(&plugin_ctx);

        let result = self
            .engine
            .call_fn::<Dynamic>(&mut self.scope, &self.ast, "generate", (ctx_map,))
            .map_err(|e| PluginError::Rhai(format!("generate(): {e}")))
            .and_then(|value| {
                let mut map = value.try_cast::<Map>().ok_or_else(|| {
                    PluginError::InvalidResponse("generate() must return an object map".into())
                })?;
                self.specs.from_fields(&mut map)
            });
        Ok(result?)
    }

    fn on_response(&mut self, result: &netanvil_types::ExecutionResult) {
        if !self.has_on_response {
            return;
        }
        let mut map = Map::new();
        map.insert("request_id".into(), Dynamic::from(result.request_id as i64));
        map.insert(
            "status".into(),
            result
                .status
                .map(|s| Dynamic::from(s as i64))
                .unwrap_or(Dynamic::UNIT),
        );
        map.insert(
            "latency_ms".into(),
            Dynamic::from(result.timing.total.as_secs_f64() * 1000.0),
        );
        map.insert("bytes_sent".into(), Dynamic::from(result.bytes_sent as i64));
        map.insert(
            "response_size".into(),
            Dynamic::from(result.response_size as i64),
        );
        if let Some(ref err) = result.error {
            map.insert("error".into(), Dynamic::from(err.to_string()));
        }
        let _ = self
            .engine
            .call_fn::<()>(&mut self.scope, &self.ast, "on_response", (map,));
    }

    fn wants_responses(&self) -> bool {
        self.has_on_response
    }

    fn update_targets(&mut self, targets: netanvil_types::target::Targets) {
        self.specs.update_targets(targets.addrs());
        let targets = targets.names();
        let targets_array: rhai::Array = targets.iter().map(|s| Dynamic::from(s.clone())).collect();
        self.scope.set_value("targets", targets_array);
    }
}

/// A value that is present and not `()`.
fn field<'a>(map: &'a Map, key: &str) -> Option<&'a Dynamic> {
    map.get(key).filter(|v| !v.is_unit())
}

impl OutputFields for Map {
    fn string(&mut self, key: &str) -> Result<Option<String>> {
        field(self, key)
            .map(|v| v.clone().into_string())
            .transpose()
            .map_err(|_| wrong_type(key, "a string"))
    }

    fn bytes(&mut self, key: &str) -> Result<Option<Vec<u8>>> {
        match field(self, key) {
            Some(v) if v.is_blob() => Ok(v.clone().into_blob().ok()),
            _ => match self.string(key) {
                Ok(s) => Ok(s.map(String::into_bytes)),
                Err(_) => Err(wrong_type(key, "a string or blob")),
            },
        }
    }

    fn boolean(&mut self, key: &str) -> Result<Option<bool>> {
        field(self, key)
            .map(Dynamic::as_bool)
            .transpose()
            .map_err(|_| wrong_type(key, "a boolean"))
    }

    fn strings(&mut self, key: &str) -> Result<Option<Vec<String>>> {
        field(self, key)
            .map(|v| string_array(v.clone()))
            .transpose()
            .map_err(|_| wrong_type(key, "an array of strings"))
    }

    fn pairs(&mut self, key: &str) -> Result<Option<Vec<(String, String)>>> {
        let pairs = |v: Dynamic| {
            v.into_array()?
                .into_iter()
                .map(|pair| match <[String; 2]>::try_from(string_array(pair)?) {
                    Ok([name, value]) => Ok((name, value)),
                    Err(_) => Err("not a pair"),
                })
                .collect::<std::result::Result<Vec<_>, &'static str>>()
        };
        field(self, key)
            .map(|v| pairs(v.clone()))
            .transpose()
            .map_err(|_| wrong_type(key, "an array of [name, value] arrays"))
    }
}

fn string_array(value: Dynamic) -> std::result::Result<Vec<String>, &'static str> {
    value
        .into_array()?
        .into_iter()
        .map(Dynamic::into_string)
        .collect()
}
