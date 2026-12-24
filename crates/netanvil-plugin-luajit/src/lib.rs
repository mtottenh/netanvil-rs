//! LuaJIT plugin runtime for netanvil-rs.
//!
//! Provides `LuaJitGenerator` — a `RequestGenerator` backed by LuaJIT via mlua.
//! Scripts are compiled to machine code, but remain subject to their limits (see
//! `sandbox`).
//!
//! The feature `lua54` replaces LuaJIT with the interpreter of Lua 5.4. That is
//! what `netanvil-plugin-lua54` exports.
//!
//! Also provides `config_from_lua` for the hybrid approach (Lua config → native execution).

#[cfg_attr(feature = "lua54", path = "lua54.rs")]
#[cfg_attr(not(feature = "lua54"), path = "luajit.rs")]
mod backend;
mod pattern;
mod sandbox;

use mlua::prelude::*;

use netanvil_plugin::callbacks::Callbacks;
use netanvil_plugin::error::{PluginError, Result};
use netanvil_plugin::hybrid::{GeneratorConfig, WeightedPattern};
use netanvil_plugin::spec::{
    wrong_type, Budget, OutputFields, PluginSetup, PluginSpec, SpecBuilder,
};
use netanvil_plugin::types::ResponseConfig;
use netanvil_types::PluginLimits;

use crate::sandbox::{lua_error, Sandbox};

/// A RequestGenerator backed by LuaJIT.
///
/// The Lua script must define a global function `generate(ctx)` that receives
/// a table with fields `{request_id, core_id, is_sampled, session_id}` and
/// returns a table with the fields of the protocol (see
/// [`netanvil_plugin::spec`]).
///
/// Optionally:
/// - `init(targets)` — called once with the target URL list
/// - `update_targets(targets)` — called to update targets mid-test
/// - `on_response(result)` — receives the result of each request
/// - `response_config()` — returns `{headers, body}`: what `on_response` needs
pub struct LuaJitGenerator<S: PluginSpec> {
    sandbox: Sandbox,
    /// What response data the plugin needs. `None` without `on_response`.
    responses: Option<ResponseConfig>,
    callbacks: Callbacks,
    specs: SpecBuilder<S>,
}

impl<S: PluginSpec> LuaJitGenerator<S> {
    /// Create a new LuaJitGenerator with default protocol options.
    pub fn new(script: &str, targets: &[String]) -> Result<Self> {
        Self::with_setup(script, PluginSetup::new(targets, S::Config::default())?)
    }

    /// Create a new LuaJitGenerator from Lua source code.
    pub fn with_setup(script: &str, setup: PluginSetup<S>) -> Result<Self> {
        let (sandbox, responses) = Sandbox::load(script, setup.limits(), |lua| {
            if function(lua, "generate")?.is_none() {
                return Err(PluginError::Lua("script must define generate(ctx)".into()));
            }
            if let Some(init) = function(lua, "init")? {
                call_with_targets(lua, &init, setup.targets()).map_err(lua_error("init()"))?;
            }
            read_response_config(lua)
        })?;
        Ok(Self {
            sandbox,
            responses,
            callbacks: Callbacks::default(),
            specs: SpecBuilder::new(setup),
        })
    }
}

/// A function that the script may define.
fn function(lua: &Lua, name: &'static str) -> Result<Option<LuaFunction>> {
    match lua.globals().get(name).map_err(lua_error(name))? {
        LuaValue::Nil => Ok(None),
        LuaValue::Function(function) => Ok(Some(function)),
        _ => Err(PluginError::Lua(format!("'{name}' must be a function"))),
    }
}

fn call_with_targets(lua: &Lua, function: &LuaFunction, targets: &[String]) -> LuaResult<()> {
    let targets = lua.create_sequence_from(targets.iter().map(String::as_str))?;
    function.call(targets)
}

fn read_response_config(lua: &Lua) -> Result<Option<ResponseConfig>> {
    if function(lua, "on_response")?.is_none() {
        return Ok(None);
    }
    let Some(response_config) = function(lua, "response_config")? else {
        return Ok(Some(ResponseConfig::on_response_default()));
    };
    let table: LuaTable = response_config
        .call(())
        .map_err(lua_error("response_config()"))?;
    let mut fields = LuaFields::new(&table, Budget::new(1000));
    Ok(Some(ResponseConfig {
        headers: fields.boolean("headers")?.unwrap_or(false),
        body: fields.boolean("body")?.unwrap_or(false),
    }))
}

impl<S: PluginSpec> netanvil_types::RequestGenerator for LuaJitGenerator<S> {
    type Spec = S;

    fn generate(
        &mut self,
        context: &netanvil_types::RequestContext,
    ) -> std::result::Result<S, netanvil_types::GenerateError> {
        self.callbacks.check()?;
        let args = (
            context.request_id,
            context.core_id,
            context.is_sampled,
            context.session_id,
        );
        let output = self.sandbox.call("generate()", |_| {
            let table = self
                .sandbox
                .generate()
                .call::<LuaTable>(args)
                .map_err(lua_error("generate()"))?;
            S::read(&mut LuaFields::new(&table, self.specs.budget()))
        })?;
        Ok(self.specs.build(output)?)
    }

    fn on_response(&mut self, result: &netanvil_types::ExecutionResult) {
        let Some(wanted) = self.responses else {
            return;
        };
        let call = |lua: &Lua| {
            let headers = result.response_headers.as_ref().filter(|_| wanted.headers);
            let headers = headers
                .map(|h| lua.create_table_from(h.iter().map(|(k, v)| (k.as_str(), v.as_str()))))
                .transpose()?;
            let body = result.response_body.as_ref().filter(|_| wanted.body);
            let body = body.map(|b| lua.create_string(b)).transpose()?;
            self.sandbox.on_response().call::<()>((
                result.request_id,
                result.status,
                result.timing.total.as_secs_f64() * 1000.0,
                result.bytes_sent,
                result.response_size,
                result.error.as_ref().map(|e| e.to_string()),
                headers,
                body,
            ))
        };
        self.callbacks
            .on_response(self.sandbox.limits().call_timeout(), || {
                self.sandbox.call("on_response()", |lua| {
                    call(lua).map_err(lua_error("on_response()"))
                })
            });
    }

    fn wants_responses(&self) -> bool {
        self.responses.is_some()
    }

    fn update_targets(&mut self, targets: netanvil_types::target::Targets) {
        self.specs.update_targets(targets.addrs());
        let update = self.sandbox.call("update_targets()", |lua| {
            let Some(update) = function(lua, "update_targets")? else {
                return Ok(());
            };
            call_with_targets(lua, &update, targets.names()).map_err(lua_error("update_targets()"))
        });
        self.callbacks.record(update);
    }
}

/// Reads the table a script's `generate()` returned.
struct LuaFields<'a> {
    table: &'a LuaTable,
    budget: Budget,
}

impl<'a> LuaFields<'a> {
    fn new(table: &'a LuaTable, budget: Budget) -> Self {
        Self { table, budget }
    }

    /// The field as `T`, with nil meaning absent.
    fn get<T: FromLua>(&self, key: &str, expected: &str) -> Result<Option<T>> {
        self.table
            .get::<Option<T>>(key)
            .map_err(|_| wrong_type(key, expected))
    }

    fn text(&mut self, value: LuaString) -> Result<Option<String>> {
        self.budget.take(value.as_bytes().len())?;
        Ok(value.to_str().ok().map(|s| s.to_owned()))
    }

    /// The elements of a list up to the first nil. Without metamethods, which
    /// could make it endless.
    fn list<T, E: FromLua>(
        &mut self,
        list: &LuaTable,
        mut element: impl FnMut(&mut Self, E) -> Result<Option<T>>,
    ) -> Result<Option<Vec<T>>> {
        let mut elements = Vec::new();
        loop {
            match list.raw_get::<Option<E>>(elements.len() + 1) {
                Ok(None) => return Ok(Some(elements)),
                Ok(Some(value)) => {
                    self.budget.take(0)?;
                    match element(self, value)? {
                        Some(value) => elements.push(value),
                        None => return Ok(None),
                    }
                }
                Err(_) => return Ok(None),
            }
        }
    }
}

impl OutputFields for LuaFields<'_> {
    fn string(&mut self, key: &str) -> Result<Option<String>> {
        let expected = "a UTF-8 string";
        match self.get::<LuaString>(key, expected)? {
            None => Ok(None),
            Some(value) => match self.text(value)? {
                Some(text) => Ok(Some(text)),
                None => Err(wrong_type(key, expected)),
            },
        }
    }

    fn bytes(&mut self, key: &str) -> Result<Option<Vec<u8>>> {
        let Some(value) = self.get::<LuaString>(key, "a string")? else {
            return Ok(None);
        };
        self.budget.take(value.as_bytes().len())?;
        let bytes = value.as_bytes().to_vec();
        Ok(Some(bytes))
    }

    fn boolean(&mut self, key: &str) -> Result<Option<bool>> {
        // Lua's own conversion would accept anything as a truth value.
        match self.get(key, "a boolean")? {
            None => Ok(None),
            Some(LuaValue::Boolean(b)) => Ok(Some(b)),
            Some(_) => Err(wrong_type(key, "a boolean")),
        }
    }

    fn strings(&mut self, key: &str) -> Result<Option<Vec<String>>> {
        let expected = "a list of strings";
        let Some(list) = self.get::<LuaTable>(key, expected)? else {
            return Ok(None);
        };
        match self.list(&list, Self::text)? {
            Some(strings) => Ok(Some(strings)),
            None => Err(wrong_type(key, expected)),
        }
    }

    fn pairs(&mut self, key: &str) -> Result<Option<Vec<(String, String)>>> {
        let expected = "a list of {name, value} pairs";
        let Some(list) = self.get::<LuaTable>(key, expected)? else {
            return Ok(None);
        };
        let pairs = self.list(&list, |fields, pair: LuaTable| {
            let pair = fields.list(&pair, Self::text)?;
            Ok(pair
                .and_then(|p| <[String; 2]>::try_from(p).ok())
                .map(Into::into))
        })?;
        match pairs {
            Some(pairs) => Ok(Some(pairs)),
            None => Err(wrong_type(key, expected)),
        }
    }
}

/// Parse a Lua hybrid configuration script and return a `GeneratorConfig`.
///
/// The script must define a `configure()` function returning a table with:
/// `{method, url_patterns: [{pattern, weight}], headers: [[k,v]], body_template}`.
pub fn config_from_lua(script: &str, limits: PluginLimits) -> Result<GeneratorConfig> {
    let (_, config) = Sandbox::load(script, limits, |lua| {
        let configure = function(lua, "configure")?
            .ok_or_else(|| PluginError::Lua("script must define configure()".into()))?;
        let table: LuaTable = configure.call(()).map_err(lua_error("configure()"))?;
        let mut fields = LuaFields::new(&table, Budget::new(limits.request_bytes()));

        let expected = "a list of {pattern = string, weight = number}";
        let list = fields
            .get::<LuaTable>("url_patterns", expected)?
            .ok_or_else(|| PluginError::Lua("missing url_patterns".into()))?;
        let url_patterns = fields
            .list(&list, |fields, entry: LuaTable| {
                let mut entry = LuaFields::new(&entry, fields.budget.split());
                let pattern = entry
                    .string("pattern")?
                    .ok_or_else(|| PluginError::Lua("missing pattern in url_patterns".into()))?;
                let weight = entry.get("weight", "a number")?.unwrap_or(1.0);
                fields.budget = entry.budget;
                Ok(Some(WeightedPattern { pattern, weight }))
            })?
            .ok_or_else(|| wrong_type("url_patterns", expected))?;

        Ok(GeneratorConfig {
            url_patterns,
            method: fields.string("method")?.unwrap_or_else(|| "GET".into()),
            headers: fields.pairs("headers")?.unwrap_or_default(),
            body_template: fields.string("body_template")?,
        })
    })?;
    Ok(config)
}
