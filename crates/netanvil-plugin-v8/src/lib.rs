//! V8 JavaScript plugin runtime for netanvil-rs.
//!
//! Provides `V8Generator` — a `RequestGenerator` backed by V8 via rusty_v8.
//! Requires the `v8` feature flag on consumer crates due to V8's large binary
//! size and compile time.
//!
//! ## Isolate lifecycle
//!
//! V8 isolates are single-threaded, matching the `!Send` thread-per-core model.
//! A **thread-local isolate** is created once per thread and shared by all
//! generators on that thread via separate `v8::Context`s. This avoids V8
//! isolate dispose-then-create lifecycle issues and retains full JIT.
//!
//! ## Script interface
//!
//! The JS script must define a global function `generate(ctx)` that receives
//! an object with fields `{request_id, core_id, is_sampled, session_id}` and
//! returns an object with the fields of the protocol (see
//! [`netanvil_plugin::spec`]).
//!
//! Optionally:
//! - `init(targets)` — called once at startup with the target URL array
//! - `on_response(result)` — called with each completed request result
//! - `response_config()` — returns `{headers, body}` flags for on_response data
//! - `update_targets(targets)` — called to update targets mid-test

use std::cell::RefCell;
use std::sync::Once;

use netanvil_plugin::error::{PluginError, Result};
use netanvil_plugin::spec::{wrong_type, OutputFields, PluginSetup, PluginSpec, SpecBuilder};
use netanvil_plugin::types::{PluginRequestContext, ResponseConfig};

// ---------------------------------------------------------------------------
// V8 platform initialization (once per process) + thread-local isolate.
// ---------------------------------------------------------------------------

static V8_INIT: Once = Once::new();

fn ensure_v8_initialized() {
    V8_INIT.call_once(|| {
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

thread_local! {
    /// One V8 isolate per thread. Created on first use, lives until thread exit.
    /// All `V8Generator`s on this thread share the isolate via separate Contexts.
    static V8_ISOLATE: RefCell<Option<v8::OwnedIsolate>> = RefCell::new(None);
}

/// Run a closure with the thread-local V8 isolate, creating it on first use.
fn with_isolate<R>(f: impl FnOnce(&mut v8::OwnedIsolate) -> R) -> R {
    ensure_v8_initialized();
    V8_ISOLATE.with(|cell| {
        let mut opt = cell.borrow_mut();
        if opt.is_none() {
            *opt = Some(v8::Isolate::new(v8::CreateParams::default()));
        }
        f(opt.as_mut().unwrap())
    })
}

// ---------------------------------------------------------------------------
// V8 helpers — all use the v147 PinScope / scope!() API.
// ---------------------------------------------------------------------------

fn v8_string<'s>(scope: &mut v8::PinScope<'s, '_>, s: &str) -> v8::Local<'s, v8::String> {
    v8::String::new(scope, s).expect("v8::String::new failed")
}

fn get_function(
    scope: &mut v8::PinScope<'_, '_>,
    global: &v8::Object,
    name: &str,
) -> Option<v8::Global<v8::Function>> {
    let key = v8_string(scope, name);
    let val = global.get(scope, key.into())?;
    let func = v8::Local::<v8::Function>::try_from(val).ok()?;
    Some(v8::Global::new(scope, func))
}

fn get_bool_property(
    scope: &mut v8::PinScope<'_, '_>,
    obj: &v8::Object,
    key: &str,
) -> Option<bool> {
    let k = v8_string(scope, key);
    let val = obj.get(scope, k.into())?;
    if val.is_undefined() || val.is_null() {
        return None;
    }
    Some(val.boolean_value(scope))
}

fn set_string_property(scope: &mut v8::PinScope<'_, '_>, obj: &v8::Object, key: &str, value: &str) {
    let k = v8_string(scope, key);
    let v = v8_string(scope, value);
    obj.set(scope, k.into(), v.into());
}

fn set_number_property(scope: &mut v8::PinScope<'_, '_>, obj: &v8::Object, key: &str, value: f64) {
    let k = v8_string(scope, key);
    let v = v8::Number::new(scope, value);
    obj.set(scope, k.into(), v.into());
}

fn set_bool_property(scope: &mut v8::PinScope<'_, '_>, obj: &v8::Object, key: &str, value: bool) {
    let k = v8_string(scope, key);
    let v = v8::Boolean::new(scope, value);
    obj.set(scope, k.into(), v.into());
}

fn set_null_property(scope: &mut v8::PinScope<'_, '_>, obj: &v8::Object, key: &str) {
    let k = v8_string(scope, key);
    let v = v8::null(scope);
    obj.set(scope, k.into(), v.into());
}

// ---------------------------------------------------------------------------
// V8Generator.
// ---------------------------------------------------------------------------

/// A RequestGenerator backed by V8 (rusty_v8).
///
/// Uses a **thread-local isolate** shared by all generators on the same thread.
/// Each generator gets its own `v8::Context` for script isolation. This matches
/// the thread-per-core model (one isolate per I/O worker, never shared across
/// cores).
///
/// `Global` handles are safe to auto-drop because the thread-local isolate
/// outlives the generator.
pub struct V8Generator<S: PluginSpec> {
    /// V8 context — isolates this generator's script state.
    context: v8::Global<v8::Context>,
    /// Persistent context object — reused every call to avoid GC allocation.
    ctx_object: v8::Global<v8::Object>,
    /// Cached `generate` function handle.
    generate_fn: v8::Global<v8::Function>,
    /// Cached `on_response` function handle (if script defines it).
    on_response_fn: Option<v8::Global<v8::Function>>,
    /// Cached `update_targets` function handle (if script defines it).
    update_targets_fn: Option<v8::Global<v8::Function>>,
    /// Persistent result object — reused every on_response call.
    result_object: Option<v8::Global<v8::Object>>,
    /// Persistent headers object inside result_object.
    headers_object: Option<v8::Global<v8::Object>>,
    /// Whether the script defines an `on_response(result)` function.
    has_on_response: bool,
    /// What response data the plugin needs.
    response_cfg: ResponseConfig,
    specs: SpecBuilder<S>,
}

impl<S: PluginSpec> V8Generator<S> {
    /// Create a new V8Generator with default protocol options.
    pub fn new(script: &str, targets: &[String]) -> Result<Self> {
        Self::with_setup(script, PluginSetup::new(targets, S::Config::default())?)
    }

    /// Create a new V8Generator from JavaScript source code.
    pub fn with_setup(script: &str, setup: PluginSetup<S>) -> Result<Self> {
        with_isolate(|isolate| {
            v8::scope!(let scope, isolate);

            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);

            // Compile and run the script.
            let source = v8_string(scope, script);
            let script_obj = v8::Script::compile(scope, source, None)
                .ok_or_else(|| PluginError::V8("script compilation failed".into()))?;
            script_obj
                .run(scope)
                .ok_or_else(|| PluginError::V8("script execution failed".into()))?;

            let global = context.global(scope);

            // Extract the required generate() function.
            let generate_fn = get_function(scope, &*global, "generate")
                .ok_or_else(|| PluginError::V8("script must define generate()".into()))?;

            // Optional functions.
            let init_fn = get_function(scope, &*global, "init");
            let on_response_fn = get_function(scope, &*global, "on_response");
            let update_targets_fn = get_function(scope, &*global, "update_targets");
            let response_config_fn = get_function(scope, &*global, "response_config");

            let has_on_response = on_response_fn.is_some();

            // Call init(targets) if defined.
            if let Some(ref init_fn) = init_fn {
                let targets = setup.targets();
                let targets_array = v8::Array::new(scope, targets.len() as i32);
                for (i, target) in targets.iter().enumerate() {
                    let val = v8_string(scope, target);
                    targets_array.set_index(scope, i as u32, val.into());
                }
                let init_local = init_fn.open(scope);
                let undefined = v8::undefined(&**scope);
                init_local
                    .call(scope, undefined.into(), &[targets_array.into()])
                    .ok_or_else(|| PluginError::V8("init() threw an exception".into()))?;
            }

            // Detect response_config().
            let response_cfg = if has_on_response {
                if let Some(ref config_fn) = response_config_fn {
                    let config_local = config_fn.open(scope);
                    let undefined = v8::undefined(&**scope);
                    if let Some(result) = config_local.call(scope, undefined.into(), &[]) {
                        if let Ok(obj) = v8::Local::<v8::Object>::try_from(result) {
                            ResponseConfig {
                                headers: get_bool_property(scope, &*obj, "headers")
                                    .unwrap_or(false),
                                body: get_bool_property(scope, &*obj, "body").unwrap_or(false),
                            }
                        } else {
                            ResponseConfig::on_response_default()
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

            // Pre-allocate persistent context object.
            let ctx_obj = v8::Object::new(scope);
            set_number_property(scope, &*ctx_obj, "request_id", 0.0);
            set_number_property(scope, &*ctx_obj, "core_id", 0.0);
            set_bool_property(scope, &*ctx_obj, "is_sampled", false);
            set_null_property(scope, &*ctx_obj, "session_id");
            let ctx_object = v8::Global::new(scope, ctx_obj);

            // Pre-allocate persistent result object (for on_response).
            let (result_object, headers_object) = if has_on_response {
                let rt = v8::Object::new(scope);
                set_number_property(scope, &*rt, "request_id", 0.0);
                set_null_property(scope, &*rt, "status");
                set_number_property(scope, &*rt, "latency_ms", 0.0);
                set_number_property(scope, &*rt, "bytes_sent", 0.0);
                set_number_property(scope, &*rt, "response_size", 0.0);
                set_null_property(scope, &*rt, "error");

                let ht = if response_cfg.headers {
                    let ht = v8::Object::new(scope);
                    let k = v8_string(scope, "headers");
                    rt.set(scope, k.into(), ht.into());
                    Some(v8::Global::new(scope, ht))
                } else {
                    None
                };

                (Some(v8::Global::new(scope, rt)), ht)
            } else {
                (None, None)
            };

            let context = v8::Global::new(scope, context);

            Ok(Self {
                context,
                ctx_object,
                generate_fn,
                on_response_fn,
                update_targets_fn,
                result_object,
                headers_object,
                has_on_response,
                response_cfg,
                specs: SpecBuilder::new(setup),
            })
        })
    }
}

impl<S: PluginSpec> netanvil_types::RequestGenerator for V8Generator<S> {
    type Spec = S;

    fn generate(
        &mut self,
        context: &netanvil_types::RequestContext,
    ) -> std::result::Result<S, netanvil_types::GenerateError> {
        let plugin_ctx = PluginRequestContext::from(context);

        let result = with_isolate(|isolate| {
            v8::scope!(let handle_scope, isolate);
            let v8_context = v8::Local::new(handle_scope, &self.context);
            let scope = &mut v8::ContextScope::new(handle_scope, v8_context);

            // Update persistent context object in-place (avoids GC allocation).
            let ctx_obj = self.ctx_object.open(scope);
            set_number_property(scope, ctx_obj, "request_id", plugin_ctx.request_id as f64);
            set_number_property(scope, ctx_obj, "core_id", plugin_ctx.core_id as f64);
            set_bool_property(scope, ctx_obj, "is_sampled", plugin_ctx.is_sampled);
            match plugin_ctx.session_id {
                Some(id) => set_number_property(scope, ctx_obj, "session_id", id as f64),
                None => set_null_property(scope, ctx_obj, "session_id"),
            }

            // Call generate(ctx).
            let generate_fn = self.generate_fn.open(scope);
            let undefined = v8::undefined(&**scope);
            let ctx_local = v8::Local::new(scope, &self.ctx_object);
            let value = generate_fn
                .call(scope, undefined.into(), &[ctx_local.into()])
                .ok_or_else(|| PluginError::V8("generate() threw an exception".into()))?;
            let obj = v8::Local::<v8::Object>::try_from(value).map_err(|_| {
                PluginError::InvalidResponse("generate() must return an object".into())
            })?;
            self.specs.from_fields(&mut V8Fields { scope, obj: &obj })
        });
        Ok(result?)
    }

    fn on_response(&mut self, result: &netanvil_types::ExecutionResult) {
        if !self.has_on_response {
            return;
        }

        with_isolate(|isolate| {
            v8::scope!(let handle_scope, isolate);
            let v8_context = v8::Local::new(handle_scope, &self.context);
            let scope = &mut v8::ContextScope::new(handle_scope, v8_context);

            // Update persistent result object in-place.
            if let Some(ref result_global) = self.result_object {
                let rt = result_global.open(scope);

                set_number_property(scope, rt, "request_id", result.request_id as f64);
                match result.status {
                    Some(s) => set_number_property(scope, rt, "status", s as f64),
                    None => set_null_property(scope, rt, "status"),
                }
                set_number_property(
                    scope,
                    rt,
                    "latency_ms",
                    result.timing.total.as_secs_f64() * 1000.0,
                );
                set_number_property(scope, rt, "bytes_sent", result.bytes_sent as f64);
                set_number_property(scope, rt, "response_size", result.response_size as f64);

                match &result.error {
                    Some(err) => set_string_property(scope, rt, "error", &err.to_string()),
                    None => set_null_property(scope, rt, "error"),
                }

                if self.response_cfg.headers {
                    if let Some(ref headers_global) = self.headers_object {
                        let ht = headers_global.open(scope);
                        if let Some(names) = ht.get_own_property_names(scope, Default::default()) {
                            for i in 0..names.length() {
                                if let Some(key) = names.get_index(scope, i) {
                                    ht.delete(scope, key);
                                }
                            }
                        }
                        if let Some(ref headers) = result.response_headers {
                            for (k, v) in headers {
                                set_string_property(scope, ht, k, v);
                            }
                        }
                    }
                }

                if self.response_cfg.body {
                    if let Some(ref body) = result.response_body {
                        if let Ok(s) = std::str::from_utf8(body) {
                            set_string_property(scope, rt, "body", s);
                        } else {
                            set_null_property(scope, rt, "body");
                        }
                    } else {
                        set_null_property(scope, rt, "body");
                    }
                }
            }

            // Call on_response(result).
            if let Some(ref on_response_fn) = self.on_response_fn {
                if let Some(ref result_global) = self.result_object {
                    let on_resp = on_response_fn.open(scope);
                    let rt = v8::Local::new(scope, result_global);
                    let undefined = v8::undefined(&**scope);
                    let _ = on_resp.call(scope, undefined.into(), &[rt.into()]);
                }
            }
        });
    }

    fn wants_responses(&self) -> bool {
        self.has_on_response
    }

    fn update_targets(&mut self, targets: netanvil_types::target::Targets) {
        self.specs.update_targets(targets.addrs());
        let targets = targets.names();
        let Some(ref update_fn) = self.update_targets_fn else {
            return;
        };

        with_isolate(|isolate| {
            v8::scope!(let handle_scope, isolate);
            let v8_context = v8::Local::new(handle_scope, &self.context);
            let scope = &mut v8::ContextScope::new(handle_scope, v8_context);

            let targets_array = v8::Array::new(scope, targets.len() as i32);
            for (i, target) in targets.iter().enumerate() {
                let val = v8_string(scope, target);
                targets_array.set_index(scope, i as u32, val.into());
            }
            let update_local = update_fn.open(scope);
            let undefined = v8::undefined(&**scope);
            let _ = update_local.call(scope, undefined.into(), &[targets_array.into()]);
        });
    }
}

// ---------------------------------------------------------------------------
// Reading the object a script's generate() returned.
// ---------------------------------------------------------------------------

struct V8Fields<'a, 'b, 's, 'i> {
    scope: &'a mut v8::PinScope<'s, 'i>,
    obj: &'b v8::Object,
}

impl<'s> V8Fields<'_, '_, 's, '_> {
    /// The field's value, with `undefined` and `null` meaning absent.
    fn value(&mut self, key: &str) -> Option<v8::Local<'s, v8::Value>> {
        let k = v8_string(self.scope, key);
        let val = self.obj.get(self.scope, k.into())?;
        (!val.is_null_or_undefined()).then_some(val)
    }

    /// Strings, and numbers in their usual string form.
    fn text(&mut self, val: v8::Local<'s, v8::Value>) -> Option<String> {
        if !val.is_string() && !val.is_number() {
            return None;
        }
        let s = val.to_string(self.scope)?;
        Some(s.to_rust_string_lossy(self.scope))
    }

    fn texts(&mut self, val: v8::Local<'s, v8::Value>) -> Option<Vec<String>> {
        let array = v8::Local::<v8::Array>::try_from(val).ok()?;
        (0..array.length())
            .map(|i| {
                let item = array.get_index(self.scope, i)?;
                self.text(item)
            })
            .collect()
    }
}

impl OutputFields for V8Fields<'_, '_, '_, '_> {
    fn string(&mut self, key: &str) -> Result<Option<String>> {
        let Some(val) = self.value(key) else {
            return Ok(None);
        };
        match self.text(val) {
            Some(s) => Ok(Some(s)),
            None => Err(wrong_type(key, "a string")),
        }
    }

    fn bytes(&mut self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.string(key)?.map(String::into_bytes))
    }

    fn boolean(&mut self, key: &str) -> Result<Option<bool>> {
        match self.value(key) {
            None => Ok(None),
            Some(val) if val.is_boolean() => Ok(Some(val.is_true())),
            Some(_) => Err(wrong_type(key, "a boolean")),
        }
    }

    fn strings(&mut self, key: &str) -> Result<Option<Vec<String>>> {
        let Some(val) = self.value(key) else {
            return Ok(None);
        };
        match self.texts(val) {
            Some(list) => Ok(Some(list)),
            None => Err(wrong_type(key, "an array of strings")),
        }
    }

    fn pairs(&mut self, key: &str) -> Result<Option<Vec<(String, String)>>> {
        let expected = "an array of [name, value] arrays";
        let Some(val) = self.value(key) else {
            return Ok(None);
        };
        let array = v8::Local::<v8::Array>::try_from(val).map_err(|_| wrong_type(key, expected))?;
        (0..array.length())
            .map(|i| {
                let pair = array
                    .get_index(self.scope, i)
                    .and_then(|pair| self.texts(pair))
                    .and_then(|pair| <[String; 2]>::try_from(pair).ok());
                match pair {
                    Some([name, value]) => Ok((name, value)),
                    None => Err(wrong_type(key, expected)),
                }
            })
            .collect::<Result<_>>()
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::RequestGenerator;

    #[test]
    fn basic_generate() {
        let script = r#"
            var targets = [];
            var counter = 0;
            function init(t) { targets = t; }
            function generate(ctx) {
                var idx = counter % targets.length;
                var url = targets[idx] + "?seq=" + counter + "&core=" + ctx.core_id;
                counter++;
                return {
                    method: "GET",
                    url: url,
                    headers: [["X-Request-ID", String(ctx.request_id)]],
                    body: null
                };
            }
        "#;
        let targets = vec!["http://localhost:8080".to_string()];
        let mut gen =
            V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &targets).unwrap();
        let now = std::time::Instant::now();
        let ctx = netanvil_types::RequestContext {
            request_id: 42,
            core_id: 1,
            is_sampled: false,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            session_id: None,
        };
        let spec = gen.generate(&ctx).unwrap();
        assert_eq!(spec.method, http::Method::GET);
        assert!(spec.url.contains("localhost:8080"));
        assert!(spec.url.contains("seq=0"));
        assert!(spec.url.contains("core=1"));
    }

    #[test]
    fn generate_with_body() {
        let script = r#"
            function generate(ctx) {
                return {
                    method: "POST",
                    url: "http://example.com/api",
                    headers: [["Content-Type", "application/json"]],
                    body: '{"id":' + ctx.request_id + '}'
                };
            }
        "#;
        let mut gen = V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &[]).unwrap();
        let now = std::time::Instant::now();
        let ctx = netanvil_types::RequestContext {
            request_id: 7,
            core_id: 0,
            is_sampled: false,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            session_id: None,
        };
        let spec = gen.generate(&ctx).unwrap();
        assert_eq!(spec.method, http::Method::POST);
        assert_eq!(spec.url, "http://example.com/api");
        let body = String::from_utf8(spec.body.unwrap().into()).unwrap();
        assert!(body.contains("\"id\":7"));
    }

    #[test]
    fn wants_responses_false_by_default() {
        let script = r#"
            function generate(ctx) {
                return { method: "GET", url: "http://x.com", headers: [], body: null };
            }
        "#;
        let gen = V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &[]).unwrap();
        assert!(!gen.wants_responses());
    }

    #[test]
    fn wants_responses_true_when_defined() {
        let script = r#"
            function generate(ctx) {
                return { method: "GET", url: "http://x.com", headers: [], body: null };
            }
            function on_response(result) {}
        "#;
        let gen = V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &[]).unwrap();
        assert!(gen.wants_responses());
    }

    #[test]
    fn response_config_detection() {
        let script = r#"
            function generate(ctx) {
                return { method: "GET", url: "http://x.com", headers: [], body: null };
            }
            function on_response(result) {}
            function response_config() { return { headers: false, body: true }; }
        "#;
        let gen = V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &[]).unwrap();
        assert!(gen.wants_responses());
        assert!(!gen.response_cfg.headers);
        assert!(gen.response_cfg.body);
    }

    #[test]
    fn update_targets() {
        let script = r#"
            var targets = [];
            function init(t) { targets = t; }
            function generate(ctx) {
                return { method: "GET", url: targets[0], headers: [], body: null };
            }
            function update_targets(t) { targets = t; }
        "#;
        let mut gen =
            V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &["http://old.com".into()])
                .unwrap();
        let now = std::time::Instant::now();
        let ctx = netanvil_types::RequestContext {
            request_id: 0,
            core_id: 0,
            is_sampled: false,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            session_id: None,
        };
        assert_eq!(gen.generate(&ctx).unwrap().url, "http://old.com");
        gen.update_targets(vec!["http://new.com".to_string()].into());
        assert_eq!(gen.generate(&ctx).unwrap().url, "http://new.com");
    }

    #[test]
    fn bad_return_value_is_an_error() {
        let script = r#"
            function generate(ctx) { return "not an object"; }
        "#;
        let mut gen = V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &[]).unwrap();
        let now = std::time::Instant::now();
        let ctx = netanvil_types::RequestContext {
            request_id: 0,
            core_id: 0,
            is_sampled: false,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            session_id: None,
        };
        assert!(gen.generate(&ctx).is_err());
    }

    #[test]
    fn targets_and_failures() {
        let now = std::time::Instant::now();
        let ctx = netanvil_types::RequestContext {
            request_id: 0,
            core_id: 0,
            is_sampled: false,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            session_id: None,
        };
        let generate = |body: &str| {
            let script = format!("function generate(ctx) {{ {body} }}");
            V8Generator::<netanvil_types::RedisRequestSpec>::new(&script, &["127.0.0.1:1".into()])
                .unwrap()
                .generate(&ctx)
        };
        let spec = generate("return {command: 'SET', args: ['k', 7]}").unwrap();
        assert_eq!(spec.target.port(), 1);
        assert_eq!(spec.args, ["k", "7"]);
        let own = generate("return {command: 'PING', target: '127.0.0.9:9'}").unwrap();
        assert_eq!(own.target.to_string(), "127.0.0.9:9");
        for body in [
            "throw new Error('boom')",
            "return {}",
            "return {command: 'GET', args: 'k'}",
        ] {
            assert!(generate(body).is_err(), "{body}");
        }
    }

    #[test]
    fn missing_generate_fails() {
        let script = r#"var x = 1;"#;
        assert!(V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &[]).is_err());
    }

    #[test]
    fn contexts_are_isolated() {
        let script_a = r#"
            var state = "A";
            function generate(ctx) {
                return { method: "GET", url: "http://" + state, headers: [], body: null };
            }
        "#;
        let script_b = r#"
            var state = "B";
            function generate(ctx) {
                return { method: "GET", url: "http://" + state, headers: [], body: null };
            }
        "#;
        let now = std::time::Instant::now();
        let ctx = netanvil_types::RequestContext {
            request_id: 0,
            core_id: 0,
            is_sampled: false,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            session_id: None,
        };
        let mut gen_a = V8Generator::<netanvil_types::HttpRequestSpec>::new(script_a, &[]).unwrap();
        let mut gen_b = V8Generator::<netanvil_types::HttpRequestSpec>::new(script_b, &[]).unwrap();
        assert_eq!(gen_a.generate(&ctx).unwrap().url, "http://A");
        assert_eq!(gen_b.generate(&ctx).unwrap().url, "http://B");
        assert_eq!(gen_a.generate(&ctx).unwrap().url, "http://A");
    }
}
