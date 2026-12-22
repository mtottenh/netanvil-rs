//! Lua 5.4 plugin runtime for netanvil-rs.
//!
//! Provides `Lua54Generator` — a `RequestGenerator` backed by Lua 5.4 via mlua.
//! Lua 5.4 is slower than LuaJIT (~2.9μs vs ~2.1μs) but more portable and
//! supports modern Lua features (integers, utf8, generational GC).
//!
//! Also provides `config_from_lua` for the hybrid approach (Lua config → native execution).

use mlua::prelude::*;

use netanvil_plugin::error::{PluginError, Result};
use netanvil_plugin::hybrid::{GeneratorConfig, WeightedPattern};
use netanvil_plugin::spec::{wrong_type, OutputFields, PluginSetup, PluginSpec, SpecBuilder};
use netanvil_plugin::types::{PluginRequestContext, ResponseConfig};

/// A RequestGenerator backed by Lua 5.4.
///
/// Same API as `LuaJitGenerator` but links against PUC Lua 5.4.
pub struct Lua54Generator<S: PluginSpec> {
    lua: Lua,
    /// Persistent context table — reused every call to avoid GC allocation.
    ctx_table: LuaTable,
    /// Persistent result table — reused every on_response call.
    result_table: Option<LuaTable>,
    /// Persistent headers sub-table inside result_table.
    headers_table: Option<LuaTable>,
    /// Whether the script defines an `on_response(result)` function.
    has_on_response: bool,
    /// What response data the plugin needs.
    response_cfg: ResponseConfig,
    specs: SpecBuilder<S>,
}

impl<S: PluginSpec> Lua54Generator<S> {
    /// Create a new Lua54Generator with default protocol options.
    pub fn new(script: &str, targets: &[String]) -> Result<Self> {
        Self::with_setup(script, PluginSetup::new(targets, S::Config::default())?)
    }

    /// Create a new Lua54Generator from Lua source code.
    pub fn with_setup(script: &str, setup: PluginSetup<S>) -> Result<Self> {
        let lua = Lua::new();

        lua.load(script)
            .exec()
            .map_err(|e| PluginError::Lua(format!("script load: {e}")))?;

        let globals = lua.globals();
        globals
            .get::<LuaFunction>("generate")
            .map_err(|_| PluginError::Lua("script must define generate(ctx)".into()))?;
        if let Ok(init_fn) = globals.get::<LuaFunction>("init") {
            let targets_table = lua
                .create_sequence_from(setup.targets().iter().map(|s| s.as_str()))
                .map_err(|e| PluginError::Lua(format!("create targets table: {e}")))?;
            init_fn
                .call::<()>(targets_table)
                .map_err(|e| PluginError::Lua(format!("init() call: {e}")))?;
        }

        // Pre-allocate the context table once — mutated per call instead of reallocated.
        let ctx_table = lua
            .create_table()
            .map_err(|e| PluginError::Lua(format!("create ctx table: {e}")))?;
        ctx_table
            .set("request_id", 0u64)
            .map_err(|e| PluginError::Lua(format!("init ctx table: {e}")))?;
        ctx_table
            .set("core_id", 0usize)
            .map_err(|e| PluginError::Lua(format!("init ctx table: {e}")))?;
        ctx_table
            .set("is_sampled", false)
            .map_err(|e| PluginError::Lua(format!("init ctx table: {e}")))?;
        ctx_table
            .set("session_id", LuaNil)
            .map_err(|e| PluginError::Lua(format!("init ctx table: {e}")))?;

        let has_on_response = lua.globals().get::<LuaFunction>("on_response").is_ok();

        let response_cfg = if has_on_response {
            if let Ok(config_fn) = lua.globals().get::<LuaFunction>("response_config") {
                if let Ok(table) = config_fn.call::<LuaTable>(()) {
                    ResponseConfig {
                        headers: table.get("headers").unwrap_or(false),
                        body: table.get("body").unwrap_or(false),
                    }
                } else {
                    ResponseConfig::on_response_default()
                }
            } else {
                ResponseConfig::on_response_default()
            }
        } else {
            ResponseConfig::default()
        };

        let (result_table, headers_table) = if has_on_response {
            let rt = lua
                .create_table()
                .map_err(|e| PluginError::Lua(format!("create result table: {e}")))?;
            rt.set("request_id", 0u64)
                .map_err(|e| PluginError::Lua(format!("init result table: {e}")))?;
            rt.set("status", LuaNil)
                .map_err(|e| PluginError::Lua(format!("init result table: {e}")))?;
            rt.set("latency_ms", 0.0)
                .map_err(|e| PluginError::Lua(format!("init result table: {e}")))?;
            rt.set("bytes_sent", 0u64)
                .map_err(|e| PluginError::Lua(format!("init result table: {e}")))?;
            rt.set("response_size", 0u64)
                .map_err(|e| PluginError::Lua(format!("init result table: {e}")))?;
            let ht = if response_cfg.headers {
                let ht = lua
                    .create_table()
                    .map_err(|e| PluginError::Lua(format!("create headers table: {e}")))?;
                rt.set("headers", ht.clone())
                    .map_err(|e| PluginError::Lua(format!("set headers table: {e}")))?;
                Some(ht)
            } else {
                None
            };
            (Some(rt), ht)
        } else {
            (None, None)
        };

        Ok(Self {
            lua,
            ctx_table,
            result_table,
            headers_table,
            has_on_response,
            response_cfg,
            specs: SpecBuilder::new(setup),
        })
    }

    fn update_result_table(&self, result: &netanvil_types::ExecutionResult) {
        let Some(ref rt) = self.result_table else {
            return;
        };
        rt.set("request_id", result.request_id)
            .expect("result table set");
        rt.set("status", result.status).expect("result table set");
        rt.set("latency_ms", result.timing.total.as_secs_f64() * 1000.0)
            .expect("result table set");
        rt.set("bytes_sent", result.bytes_sent)
            .expect("result table set");
        rt.set("response_size", result.response_size)
            .expect("result table set");
        match &result.error {
            Some(err) => rt.set("error", err.to_string()).expect("set error"),
            None => rt.set("error", LuaNil).expect("clear error"),
        }
        if self.response_cfg.headers {
            if let Some(ref ht) = self.headers_table {
                let keys: Vec<String> = ht
                    .pairs::<String, LuaValue>()
                    .filter_map(|r| r.ok().map(|(k, _)| k))
                    .collect();
                for key in keys {
                    let _ = ht.set(key, LuaNil);
                }
                if let Some(ref headers) = result.response_headers {
                    for (k, v) in headers {
                        let _ = ht.set(k.as_str(), v.as_str());
                    }
                }
            }
        }
        if self.response_cfg.body {
            if let Some(ref body) = result.response_body {
                if let Ok(s) = self.lua.create_string(body.as_ref()) {
                    let _ = rt.set("body", s);
                }
            } else {
                let _ = rt.set("body", LuaNil);
            }
        }
    }

    /// Update the persistent context table with new values (no allocation).
    fn update_ctx_table(&self, ctx: &PluginRequestContext) {
        self.ctx_table
            .set("request_id", ctx.request_id)
            .expect("ctx table set failed");
        self.ctx_table
            .set("core_id", ctx.core_id)
            .expect("ctx table set failed");
        self.ctx_table
            .set("is_sampled", ctx.is_sampled)
            .expect("ctx table set failed");
        match ctx.session_id {
            Some(id) => self.ctx_table.set("session_id", id),
            None => self.ctx_table.set("session_id", LuaNil),
        }
        .expect("ctx table set failed");
    }
}

impl<S: PluginSpec> netanvil_types::RequestGenerator for Lua54Generator<S> {
    type Spec = S;

    fn generate(
        &mut self,
        context: &netanvil_types::RequestContext,
    ) -> std::result::Result<S, netanvil_types::GenerateError> {
        let plugin_ctx = PluginRequestContext::from(context);

        // Reuse persistent table — avoids GC allocation per call.
        self.update_ctx_table(&plugin_ctx);

        let result = self
            .lua
            .globals()
            .get::<LuaFunction>("generate")
            .and_then(|generate| generate.call::<LuaTable>(self.ctx_table.clone()))
            .map_err(|e| PluginError::Lua(format!("generate(): {e}")))
            .and_then(|table| self.specs.from_fields(&mut LuaFields(&table)));
        Ok(result?)
    }

    fn on_response(&mut self, result: &netanvil_types::ExecutionResult) {
        if !self.has_on_response {
            return;
        }
        self.update_result_table(result);
        if let Ok(on_resp) = self.lua.globals().get::<LuaFunction>("on_response") {
            if let Some(ref rt) = self.result_table {
                let _ = on_resp.call::<()>(rt.clone());
            }
        }
    }

    fn wants_responses(&self) -> bool {
        self.has_on_response
    }

    fn update_targets(&mut self, targets: netanvil_types::target::Targets) {
        self.specs.update_targets(targets.addrs());
        let targets = targets.names();
        if let Ok(update_fn) = self.lua.globals().get::<LuaFunction>("update_targets") {
            if let Ok(table) = self
                .lua
                .create_sequence_from(targets.iter().map(|s| s.as_str()))
            {
                let _ = update_fn.call::<()>(table);
            }
        }
    }
}

/// Reads the table a script's `generate()` returned.
struct LuaFields<'a>(&'a LuaTable);

impl LuaFields<'_> {
    /// The field as `T`, with nil meaning absent.
    fn get<T: FromLua>(&self, key: &str, expected: &str) -> Result<Option<T>> {
        self.0
            .get::<Option<T>>(key)
            .map_err(|_| wrong_type(key, expected))
    }
}

impl OutputFields for LuaFields<'_> {
    fn string(&mut self, key: &str) -> Result<Option<String>> {
        self.get(key, "a UTF-8 string")
    }

    fn bytes(&mut self, key: &str) -> Result<Option<Vec<u8>>> {
        let bytes = self.get::<LuaString>(key, "a string")?;
        Ok(bytes.map(|s| s.as_bytes().to_vec()))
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
        self.get(key, "a list of strings")
    }

    fn pairs(&mut self, key: &str) -> Result<Option<Vec<(String, String)>>> {
        let expected = "a list of {name, value} pairs";
        let Some(list) = self.get::<Vec<Vec<String>>>(key, expected)? else {
            return Ok(None);
        };
        list.into_iter()
            .map(|pair| match <[String; 2]>::try_from(pair) {
                Ok([name, value]) => Ok((name, value)),
                Err(_) => Err(wrong_type(key, expected)),
            })
            .collect::<Result<_>>()
            .map(Some)
    }
}

/// Parse a Lua hybrid configuration script and return a `GeneratorConfig`.
///
/// Same as `netanvil_plugin_luajit::config_from_lua` but uses Lua 5.4 interpreter.
pub fn config_from_lua(script: &str) -> Result<GeneratorConfig> {
    let lua = Lua::new();
    lua.load(script)
        .exec()
        .map_err(|e| PluginError::Lua(format!("load: {e}")))?;

    let configure_fn: LuaFunction = lua
        .globals()
        .get("configure")
        .map_err(|e| PluginError::Lua(format!("missing configure(): {e}")))?;

    let table: LuaTable = configure_fn
        .call(())
        .map_err(|e| PluginError::Lua(format!("configure() call: {e}")))?;

    let mut fields = LuaFields(&table);
    let method = fields.string("method")?.unwrap_or_else(|| "GET".into());
    let headers = fields.pairs("headers")?.unwrap_or_default();
    let body_template = fields.string("body_template")?;

    let url_patterns: Vec<WeightedPattern> = {
        let patterns_table: LuaTable = table
            .get("url_patterns")
            .map_err(|e| PluginError::Lua(format!("missing url_patterns: {e}")))?;
        let mut patterns = Vec::new();
        for entry in patterns_table.sequence_values::<LuaTable>() {
            let entry = entry.map_err(|e| PluginError::Lua(format!("url_patterns entry: {e}")))?;
            let pattern: String = entry
                .get("pattern")
                .map_err(|e| PluginError::Lua(format!("missing pattern: {e}")))?;
            let weight: f64 = entry
                .get::<Option<f64>>("weight")
                .map_err(|_| wrong_type("weight", "a number"))?
                .unwrap_or(1.0);
            patterns.push(WeightedPattern { pattern, weight });
        }
        patterns
    };

    Ok(GeneratorConfig {
        url_patterns,
        method,
        headers,
        body_template,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::{GenerateError, RequestContext, RequestGenerator, UdpRequestSpec};

    fn generate(body: &str) -> std::result::Result<UdpRequestSpec, GenerateError> {
        let now = std::time::Instant::now();
        let ctx = RequestContext {
            request_id: 1,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        };
        let script = format!("function generate(ctx) {body} end");
        Lua54Generator::new(&script, &["127.0.0.1:1".into()])
            .unwrap()
            .generate(&ctx)
    }

    #[test]
    fn targets_and_failures() {
        assert_eq!(generate("return {payload = 'x'}").unwrap().target.port(), 1);
        let own = generate("return {payload = 'x', target = '127.0.0.9:9'}").unwrap();
        assert_eq!(own.target.to_string(), "127.0.0.9:9");
        assert!(generate("error('boom')").is_err());
        assert!(Lua54Generator::<UdpRequestSpec>::new("x = 1", &[]).is_err());
    }
}
