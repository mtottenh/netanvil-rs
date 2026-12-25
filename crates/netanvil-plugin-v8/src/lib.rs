//! V8 JavaScript plugin runtime for netanvil-rs.
//!
//! Provides `V8Generator` — a `RequestGenerator` backed by V8 via rusty_v8.
//! Requires the `v8` feature flag on consumer crates due to V8's large binary
//! size and compile time.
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
//! - `response_config()` — returns `{headers, body}`: what on_response needs.
//!   `headers` can be `true` or `"list"`, and `body` `true` or `"bytes"`
//! - `update_targets(targets)` — called to update targets mid-test
//!
//! Every generator has its own isolate, so that its memory can be limited and
//! no script affects another. See `engine`.

mod engine;

use netanvil_plugin::callbacks::Callbacks;
use netanvil_plugin::error::{PluginError, Result};
use netanvil_plugin::spec::{
    wrong_part, wrong_type, Asked, Budget, OutputFields, PluginSetup, PluginSpec, SpecBuilder,
};
use netanvil_plugin::types::{BodyForm, HeaderForm, ResponseConfig};
use netanvil_types::{PluginLimits, Protocol};

use crate::engine::{call, string, Cache, Engine, Functions, Scope, BUFFERS_IN_MEMORY};

/// A RequestGenerator backed by V8 (rusty_v8).
pub struct V8Generator<S: PluginSpec> {
    script: String,
    targets: Vec<String>,
    limits: PluginLimits,
    /// `None` after the script ran out of memory, until the next call.
    engine: Option<Engine>,
    /// Why the engine could not be replaced.
    broken: Option<String>,
    /// What response data the plugin needs. `None` without `on_response`.
    responses: Option<ResponseConfig>,
    callbacks: Callbacks,
    specs: SpecBuilder<S>,
}

impl<S: PluginSpec> V8Generator<S> {
    /// Create a new V8Generator with default protocol options.
    pub fn new(script: &str, targets: &[String]) -> Result<Self> {
        Self::with_setup(script, PluginSetup::new(targets, S::Config::default())?)
    }

    /// Create a new V8Generator from JavaScript source code.
    pub fn with_setup(script: &str, setup: PluginSetup<S>) -> Result<Self> {
        let mut generator = Self {
            script: script.into(),
            targets: setup.targets().to_vec(),
            limits: setup.limits(),
            engine: None,
            broken: None,
            responses: None,
            callbacks: Callbacks::default(),
            specs: SpecBuilder::new(setup),
        };
        generator.load()?;
        Ok(generator)
    }

    /// Returns whether the script has a function for them.
    fn deliver_targets(&mut self) -> Result<bool> {
        let targets = self.targets.clone();
        self.call("update_targets()", |scope, functions, _| {
            let targets = string_array(scope, &targets)?;
            let update = &functions.update_targets;
            Ok(call(scope, update, &[targets], "update_targets()")?.is_true())
        })
    }

    fn load(&mut self) -> Result<()> {
        let targets = &self.targets;
        let (engine, responses) = Engine::load(&self.script, self.limits, |scope, functions| {
            let targets = string_array(scope, targets)?;
            let config = call(scope, &functions.load, &[targets], "script load")?;
            read_response_config(scope, config, S::PROTOCOL)
        })?;
        self.engine = Some(engine);
        self.responses = responses;
        Ok(())
    }

    /// Run one call of the script, starting it again first if it had run out
    /// of memory.
    fn call<R>(
        &mut self,
        name: &'static str,
        f: impl FnOnce(&mut Scope, &Functions, &SpecBuilder<S>) -> Result<R>,
    ) -> Result<R> {
        if let Some(reason) = &self.broken {
            return Err(PluginError::V8(reason.clone()));
        }
        if self.engine.is_none() {
            if let Err(e) = self.load() {
                let reason = format!("the plugin failed to load again after an error: {e}");
                self.broken = Some(reason.clone());
                return Err(PluginError::V8(reason));
            }
        }
        let engine = self.engine.as_mut().expect("loaded above");
        let result = engine.call(name, |scope, functions| f(scope, functions, &self.specs));
        if engine.is_exhausted() {
            self.engine = None;
        }
        result
    }
}

fn string_array<'s>(
    scope: &mut Scope<'s, '_>,
    items: &[String],
) -> Result<v8::Local<'s, v8::Value>> {
    let items: Vec<v8::Local<v8::Value>> = items
        .iter()
        .map(|item| Ok(string(scope, item)?.into()))
        .collect::<Result<_>>()?;
    Ok(v8::Array::new_with_elements(scope, &items).into())
}

/// `null` without `on_response`, `undefined` without `response_config`.
fn read_response_config<'s>(
    scope: &mut Scope<'s, '_>,
    config: v8::Local<'s, v8::Value>,
    protocol: Protocol,
) -> Result<Option<ResponseConfig>> {
    if config.is_null() {
        return Ok(None);
    }
    if config.is_undefined() {
        return Ok(Some(ResponseConfig::on_response_default()));
    }
    let mut fields = V8Fields::new(scope, config, Budget::new(1000), "response_config()")?;
    ResponseConfig::read(&mut fields, protocol, false).map(Some)
}

impl<S: PluginSpec> netanvil_types::RequestGenerator for V8Generator<S> {
    type Spec = S;

    fn generate(
        &mut self,
        context: &netanvil_types::RequestContext,
    ) -> std::result::Result<S, netanvil_types::GenerateError> {
        self.callbacks.check()?;
        let output = self.call("generate()", |scope, functions, specs| {
            let args = [
                v8::Number::new(scope, context.request_id as f64).into(),
                v8::Number::new(scope, context.core_id as f64).into(),
                v8::Boolean::new(scope, context.is_sampled).into(),
                match context.session_id {
                    Some(id) => v8::Number::new(scope, id as f64).into(),
                    None => v8::null(scope).into(),
                },
            ];
            let value = call(scope, &functions.generate, &args, "generate()")?;
            let fields = V8Fields::new(scope, value, specs.budget(), "generate()")?;
            specs.read(&mut V8Fields {
                cache: Some(&functions.cache),
                ..fields
            })
        })?;
        Ok(self.specs.build(output)?)
    }

    fn on_response(&mut self, result: &netanvil_types::ExecutionResult) {
        let Some(wanted) = self.responses else {
            return;
        };
        let limits = self.limits;
        let mut callbacks = std::mem::take(&mut self.callbacks);
        callbacks.on_response(self.limits.call_timeout(), || {
            self.call("on_response()", |scope, functions, _| {
                let args = response_args(scope, functions, result, wanted, limits)?;
                call(scope, &functions.on_response, &args, "on_response()")?;
                Ok(())
            })
        });
        self.callbacks = callbacks;
    }

    fn wants_responses(&self) -> bool {
        self.responses.is_some()
    }

    fn wants_response_bodies(&self) -> bool {
        self.responses
            .is_some_and(|wanted| wanted.body != BodyForm::None)
    }

    fn update_targets(&mut self, targets: netanvil_types::target::Targets) {
        self.specs.update_targets(targets.addrs());
        self.targets = targets.into_names();
        let update = self.deliver_targets();
        if netanvil_plugin::mentions_update_targets(&self.script) {
            // One that failed is reported as such.
            self.specs.note_delivery(*update.as_ref().unwrap_or(&true));
        }
        self.callbacks.record(update.map(drop));
    }

    fn target_changes(&self) -> netanvil_types::target::TargetChanges {
        let may_define_it = netanvil_plugin::mentions_update_targets(&self.script);
        self.specs.target_changes(may_define_it)
    }
}

fn response_args<'s>(
    scope: &mut Scope<'s, '_>,
    functions: &Functions,
    result: &netanvil_types::ExecutionResult,
    wanted: ResponseConfig,
    limits: PluginLimits,
) -> Result<[v8::Local<'s, v8::Value>; 8]> {
    let null: v8::Local<v8::Value> = v8::null(scope).into();
    let undefined: v8::Local<v8::Value> = v8::undefined(scope).into();

    let error = match &result.error {
        Some(error) => string(scope, &error.to_string())?.into(),
        None => null,
    };
    let headers = result.response_headers.iter().flatten();
    let headers = match wanted.headers {
        HeaderForm::None => undefined,
        HeaderForm::ByName => {
            let (mut names, mut values) = (Vec::new(), Vec::<v8::Local<v8::Value>>::new());
            for (name, value) in headers {
                names.push(string(scope, name)?.into());
                values.push(string(scope, value)?.into());
            }
            v8::Object::with_prototype_and_properties(scope, null, &names, &values).into()
        }
        HeaderForm::List => {
            let mut pairs = Vec::<v8::Local<v8::Value>>::new();
            for (name, value) in headers {
                let pair = [string(scope, name)?.into(), string(scope, value)?.into()];
                pairs.push(v8::Array::new_with_elements(scope, &pair).into());
            }
            v8::Array::new_with_elements(scope, &pairs).into()
        }
    };
    let body = match (&result.response_body, wanted.body) {
        (_, BodyForm::None) => undefined,
        (None, _) => null,
        (Some(body), BodyForm::Text) => string(scope, &String::from_utf8_lossy(body))?.into(),
        (Some(body), BodyForm::Bytes) => bytes(scope, functions, body, limits)?,
    };
    let number = |n: f64| -> v8::Local<'s, v8::Value> { v8::Number::new(scope, n).into() };
    Ok([
        number(result.request_id as f64),
        result.status.map_or(null, |s| number(s.into())),
        number(result.timing.total.as_secs_f64() * 1000.0),
        number(result.bytes_sent as f64),
        number(result.response_size as f64),
        error,
        headers,
        body,
    ])
}

/// A `Uint8Array` with a copy of `bytes`, which counts as memory of the script.
fn bytes<'s>(
    scope: &mut Scope<'s, '_>,
    functions: &Functions,
    bytes: &[u8],
    limits: PluginLimits,
) -> Result<v8::Local<'s, v8::Value>> {
    // Asking V8 for it would cost the script all it has kept.
    let limit = limits.memory_bytes() / BUFFERS_IN_MEMORY;
    if bytes.len() > limit {
        return Err(PluginError::V8(format!(
            "a body of {} bytes is too large: array buffers can take {limit}, \
             1/{BUFFERS_IN_MEMORY} of --plugin-memory",
            bytes.len()
        )));
    }
    let length = v8::Number::new(scope, bytes.len() as f64).into();
    let value = call(scope, &functions.new_bytes, &[length], "on_response()")?;
    let array = v8::Local::<v8::Uint8Array>::try_from(value).expect("made by our function");
    assert_eq!(array.byte_length(), bytes.len());
    if !bytes.is_empty() {
        // SAFETY: the array has this length, and nothing else has access to it.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), array.data().cast(), bytes.len());
        }
    }
    Ok(value)
}

/// Reads the object a script's `generate()` returned.
struct V8Fields<'a, 's, 'i> {
    scope: &'a mut Scope<'s, 'i>,
    object: v8::Local<'s, v8::Object>,
    /// For an object that is read on every request.
    cache: Option<&'a Cache>,
    budget: Budget,
    asked: Asked,
}

impl<'a, 's, 'i> V8Fields<'a, 's, 'i> {
    fn new(
        scope: &'a mut Scope<'s, 'i>,
        value: v8::Local<'s, v8::Value>,
        budget: Budget,
        name: &str,
    ) -> Result<Self> {
        let object = value
            .try_into()
            .map_err(|_| PluginError::InvalidResponse(format!("{name} must return an object")))?;
        Ok(Self {
            scope,
            object,
            cache: None,
            budget,
            asked: Asked::default(),
        })
    }

    fn name(&mut self, key: &'static str) -> Result<v8::Local<'s, v8::String>> {
        let cached = self.cache.and_then(|cache| {
            let names = cache.names.borrow();
            let (_, name) = names.iter().find(|(cached, _)| *cached == key)?;
            Some(v8::Local::new(self.scope, name))
        });
        if let Some(name) = cached {
            return Ok(name);
        }
        // Internalized, as the names in the script are: V8 then finds the
        // property without comparing text.
        let kind = v8::NewStringType::Internalized;
        let name = v8::String::new_from_one_byte(self.scope, key.as_bytes(), kind)
            .ok_or_else(|| PluginError::V8("a string is too long".into()))?;
        if let Some(cache) = self.cache {
            let global = v8::Global::new(self.scope, name);
            cache.names.borrow_mut().push((key, global));
        }
        Ok(name)
    }

    /// The field's value, with `undefined` and `null` meaning absent.
    fn value(&mut self, key: &'static str) -> Result<Option<v8::Local<'s, v8::Value>>> {
        let name = self.name(key)?;
        match self.object.get(self.scope, name.into()) {
            Some(value) => Ok((!value.is_null_or_undefined()).then_some(value)),
            None => Err(PluginError::InvalidResponse(format!(
                "reading '{key}' threw an exception"
            ))),
        }
    }

    /// Strings, and numbers in their usual string form.
    fn text(&mut self, value: v8::Local<'s, v8::Value>) -> Result<Option<String>> {
        let text = match v8::Local::<v8::String>::try_from(value) {
            Ok(text) => Some(text),
            Err(_) if value.is_number() => value.to_string(self.scope),
            Err(_) => None,
        };
        let Some(text) = text else {
            return Ok(None);
        };
        // A short one is copied before it is measured, which saves a call.
        let mut short = [std::mem::MaybeUninit::uninit(); 96];
        if text.length() * 3 <= short.len() {
            let text = text.to_rust_cow_lossy(self.scope, &mut short);
            self.budget.take(text.len())?;
            return Ok(Some(text.into_owned()));
        }
        self.budget.take(text.utf8_length(self.scope))?;
        Ok(Some(text.to_rust_string_lossy(self.scope)))
    }

    /// Whether a value is an array with named properties, which reading its
    /// elements would leave out.
    fn has_named_properties(&mut self, value: v8::Local<'s, v8::Value>) -> Result<bool> {
        let Ok(array) = v8::Local::<v8::Array>::try_from(value) else {
            return Ok(false);
        };
        // The indices are not asked for, which would cost more than the rest.
        let names = self.names(array.into(), v8::IndexFilter::SkipIndices)?;
        Ok(names.length() != 0)
    }

    /// `None` if the value is not an array or `element` returns `None`.
    fn list<T>(
        &mut self,
        value: v8::Local<'s, v8::Value>,
        mut element: impl FnMut(&mut Self, v8::Local<'s, v8::Value>) -> Result<Option<T>>,
    ) -> Result<Option<Vec<T>>> {
        let Ok(array) = v8::Local::<v8::Array>::try_from(value) else {
            return Ok(None);
        };
        let mut elements = Vec::new();
        for i in 0..array.length() {
            self.budget.take(0)?;
            let Some(value) = array.get_index(self.scope, i) else {
                return Ok(None);
            };
            match element(self, value)? {
                Some(value) => elements.push(value),
                None => return Ok(None),
            }
        }
        Ok(Some(elements))
    }

    /// The names of an object's own enumerable properties, symbols included.
    fn names(
        &mut self,
        object: v8::Local<'s, v8::Object>,
        index_filter: v8::IndexFilter,
    ) -> Result<v8::Local<'s, v8::Array>> {
        let args = v8::GetPropertyNamesArgs {
            mode: v8::KeyCollectionMode::OwnOnly,
            property_filter: v8::PropertyFilter::ONLY_ENUMERABLE,
            index_filter,
            key_conversion: v8::KeyConversionMode::KeepNumbers,
        };
        object
            .get_property_names(self.scope, args)
            .ok_or_else(|| PluginError::InvalidResponse("reading an object threw".into()))
    }

    /// Whether an object has the prototype of `{}`, or none.
    fn is_plain(&mut self, object: v8::Local<'s, v8::Object>) -> bool {
        let plain = match self.cache {
            Some(cache) => Some(v8::Local::new(self.scope, &cache.object_prototype)),
            None => v8::Object::new(self.scope).get_prototype(self.scope),
        };
        object.get_prototype(self.scope).is_some_and(|prototype| {
            prototype.is_null() || plain.is_some_and(|plain| prototype.strict_equals(plain))
        })
    }

    /// The names and values of an object such as `{ "X-User": "1" }`, sorted
    /// by name. `None` for other kinds of objects, whose entries are not their
    /// properties, such as a `Map`. `part` receives what is wrong with one
    /// entry, for the message.
    fn map(
        &mut self,
        value: v8::Local<'s, v8::Value>,
        part: &mut Option<String>,
    ) -> Result<Option<Vec<(String, String)>>> {
        let Ok(object) = v8::Local::<v8::Object>::try_from(value) else {
            return Ok(None);
        };
        // A proxy would seem to have neither a prototype nor properties.
        if value.is_proxy() {
            return Ok(None);
        }
        if !self.is_plain(object) {
            return Ok(None);
        }
        let names = self.names(object, v8::IndexFilter::IncludeIndices)?;
        let mut pairs = Vec::new();
        for i in 0..names.length() {
            self.budget.take(0)?;
            let Some(name) = names.get_index(self.scope, i) else {
                return Ok(None);
            };
            let value = object.get(self.scope, name);
            let (Some(name), Some(value)) = (self.text(name)?, value) else {
                return Ok(None);
            };
            let Some(value) = self.text(value)? else {
                *part = Some(format!("the value of '{name}'"));
                return Ok(None);
            };
            pairs.push((name, value));
        }
        pairs.sort_unstable();
        Ok(Some(pairs))
    }

    /// Read a field with `read`, which returns `None` for a wrong type.
    fn field<T>(
        &mut self,
        key: &'static str,
        expected: &str,
        read: impl FnOnce(&mut Self, v8::Local<'s, v8::Value>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.asked.ask(key);
        let Some(value) = self.value(key)? else {
            return Ok(None);
        };
        match read(self, value)? {
            Some(value) => {
                self.asked.found += 1;
                Ok(Some(value))
            }
            None => Err(wrong_type(key, expected)),
        }
    }
}

impl OutputFields for V8Fields<'_, '_, '_> {
    fn string(&mut self, key: &'static str) -> Result<Option<String>> {
        self.field(key, "a string", Self::text)
    }

    fn bytes(&mut self, key: &'static str) -> Result<Option<Vec<u8>>> {
        Ok(self.string(key)?.map(String::into_bytes))
    }

    fn boolean(&mut self, key: &'static str) -> Result<Option<bool>> {
        self.field(key, "a boolean", |_, value| {
            Ok(value.is_boolean().then(|| value.is_true()))
        })
    }

    fn strings(&mut self, key: &'static str) -> Result<Option<Vec<String>>> {
        self.field(key, "an array of strings", |fields, value| {
            if fields.has_named_properties(value)? {
                return Ok(None);
            }
            fields.list(value, Self::text)
        })
    }

    fn pairs(&mut self, key: &'static str) -> Result<Option<Vec<(String, String)>>> {
        let expected = "an array of [name, value] arrays, or an object of names and values";
        self.field(key, expected, |fields, value| {
            // What is wrong, for the message.
            let mut part = None;
            if !value.is_array() {
                return match fields.map(value, &mut part)? {
                    None if part.is_some() => Err(wrong_part(key, expected, part)),
                    pairs => Ok(pairs),
                };
            }
            // Such as `headers["X-User"] = "1"` on an array.
            if fields.has_named_properties(value)? {
                return Ok(None);
            }
            let mut at = 0;
            let pairs = fields.list(value, |fields, pair| {
                let pair = fields.list(pair, Self::text)?;
                let pair = pair.and_then(|p| <[String; 2]>::try_from(p).ok());
                if pair.is_none() {
                    part = Some(format!("entry [{at}]"));
                }
                at += 1;
                Ok(pair.map(Into::into))
            })?;
            match pairs {
                None if part.is_some() => Err(wrong_part(key, expected, part)),
                pairs => Ok(pairs),
            }
        })
    }

    fn finish(&mut self) -> Result<()> {
        let names = self.names(self.object, v8::IndexFilter::IncludeIndices)?;
        // As many as were read: the names are only needed if not. A field may
        // come from a prototype of the script's own, and make the numbers agree
        // although one is unknown.
        if names.length() as usize == self.asked.found && self.is_plain(self.object) {
            return Ok(());
        }
        for i in 0..names.length() {
            self.budget.take(0)?;
            let name = names.get_index(self.scope, i);
            let name = name.map(|name| name.to_rust_string_lossy(self.scope));
            self.asked.check(&name.unwrap_or_default())?;
        }
        Ok(())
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
        let wanted = gen.responses.unwrap();
        assert!(wanted.headers == HeaderForm::None && wanted.body == BodyForm::Text);
        assert!(gen.wants_response_bodies());
    }

    #[test]
    fn it_is_known_whether_a_script_has_noticed_new_targets() {
        let generate = "function generate(ctx) { return { url: '' }; }";
        for (more, expected) in [
            ("function update_targets(targets) {}", true),
            ("// update_targets", false),
            ("(() => { function update_targets(targets) {} })()", false),
        ] {
            let script = format!("{generate}\n{more}");
            let mut gen =
                V8Generator::<netanvil_types::HttpRequestSpec>::new(&script, &[]).unwrap();
            assert_eq!(gen.deliver_targets().unwrap(), expected, "{more}");
        }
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
        assert!(gen.target_changes().check().is_ok());
        gen.update_targets(vec!["http://new.com".to_string()].into());
        assert_eq!(gen.generate(&ctx).unwrap().url, "http://new.com");
    }

    #[test]
    fn a_script_without_update_targets_does_not_take_them() {
        let script = "function generate(ctx) { return { url: 'http://a/' }; }";
        let gen = V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &[]).unwrap();
        let reason = gen.target_changes().check().unwrap_err();
        assert!(reason.contains("has no update_targets"), "{reason}");

        // Not yet.
        let script = "function generate(ctx) { update_targets = () => {}; return { url: '' }; }";
        let gen = V8Generator::<netanvil_types::HttpRequestSpec>::new(script, &[]).unwrap();
        assert!(gen.target_changes().check().is_ok());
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
