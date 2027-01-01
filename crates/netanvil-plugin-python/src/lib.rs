//! Python plugin runtime for netanvil-rs.
//!
//! Provides `PythonGenerator` — a `RequestGenerator` backed by CPython.
//! Requires the `python` feature flag on consumer crates, because the program
//! then needs the shared library and the standard library of the Python it was
//! built with.
//!
//! ## Script interface
//!
//! The script must define a global function `generate(ctx)` that receives an
//! object with the attributes `request_id`, `core_id`, `is_sampled` and
//! `session_id`, and returns a dict with the fields of the protocol (see
//! [`netanvil_plugin::spec`]).
//!
//! Optionally:
//! - `init(targets)` — called once at startup with the list of target URLs
//! - `on_response(result)` — called with each completed request result
//! - `response_config()` — returns a dict of `headers` and `body` flags for
//!   the data in `on_response`
//! - `update_targets(targets)` — called to update targets mid-test
//!
//! Every generator has its own interpreter, so that all cores can run at once.
//! Scripts can do everything that the user of the process can. See `engine`.

mod engine;
mod memory;
mod object;

use netanvil_plugin::callbacks::Callbacks;
use netanvil_plugin::error::{PluginError, Result};
use netanvil_plugin::spec::{
    wrong_part, wrong_type, Asked, Budget, OutputFields, PluginSetup, PluginSpec, SpecBuilder,
};
use netanvil_plugin::types::{BodyForm, ResponseConfig};
use netanvil_types::PluginLimits;

use crate::engine::{Engine, Script};
use crate::object::{Object, Python};

/// A RequestGenerator backed by CPython.
pub struct PythonGenerator<S: PluginSpec> {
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

impl<S: PluginSpec> PythonGenerator<S> {
    /// Create a new PythonGenerator with default protocol options.
    pub fn new(script: &str, targets: &[String]) -> Result<Self> {
        Self::with_setup(script, PluginSetup::new(targets, S::Config::default())?)
    }

    /// Create a new PythonGenerator from source code.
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

    fn load(&mut self) -> Result<()> {
        let targets = &self.targets;
        let (engine, responses) = Engine::load(&self.script, self.limits, |py, script| {
            if script.function(py, "generate")?.is_none() {
                let missing = "the script must define generate(ctx)";
                return Err(PluginError::Python(missing.into()));
            }
            if let Some(init) = script.function(py, "init")? {
                py.call(&init, &[&py.strings(targets)?], "init()")?;
            }
            if script.function(py, "on_response")?.is_none() {
                return Ok(None);
            }
            let Some(config) = script.function(py, "response_config")? else {
                return Ok(Some(ResponseConfig::on_response_default()));
            };
            let config = py.call(&config, &[], "response_config()")?;
            let mut fields =
                PythonFields::new(py, script, config, Budget::new(1000), "response_config()")?;
            ResponseConfig::read(&mut fields, S::PROTOCOL, false).map(Some)
        })?;
        self.engine = Some(engine);
        self.responses = responses;
        Ok(())
    }

    /// Run one call of the script, starting it again first if it had run out
    /// of memory.
    fn call<R: Send>(
        &mut self,
        name: &'static str,
        f: impl FnOnce(Python, &Script, &SpecBuilder<S>) -> Result<R>,
    ) -> Result<R> {
        if let Some(reason) = &self.broken {
            return Err(PluginError::Python(reason.clone()));
        }
        if self.engine.is_none() {
            if let Err(e) = self.load() {
                let reason = format!("the plugin failed to load again after an error: {e}");
                self.broken = Some(reason.clone());
                return Err(PluginError::Python(reason));
            }
        }
        let engine = self.engine.as_mut().expect("loaded above");
        let result = engine.call(name, |py, script| f(py, script, &self.specs));
        if engine.is_exhausted() {
            self.engine = None;
        }
        result
    }

    /// Returns whether the script has a function for them.
    fn deliver_targets(&mut self) -> Result<bool> {
        let targets = self.targets.clone();
        self.call("update_targets()", |py, script, _| {
            let Some(update) = script.function(py, "update_targets")? else {
                return Ok(false);
            };
            py.call(&update, &[&py.strings(&targets)?], "update_targets()")?;
            Ok(true)
        })
    }
}

impl<S: PluginSpec> netanvil_types::RequestGenerator for PythonGenerator<S> {
    type Spec = S;

    fn generate(
        &mut self,
        context: &netanvil_types::RequestContext,
    ) -> std::result::Result<S, netanvil_types::GenerateError> {
        self.callbacks.check()?;
        let output = self.call("generate()", |py, script, specs| {
            let context = py.record(
                &script.context,
                [
                    py.integer(context.request_id)?,
                    py.integer(context.core_id as u64)?,
                    py.boolean(context.is_sampled),
                    match context.session_id {
                        Some(id) => py.integer(id)?,
                        None => py.none(),
                    },
                ],
            )?;
            let generate = script.function(py, "generate")?;
            let generate = generate.ok_or_else(|| {
                PluginError::Python("generate() is not a function any more".into())
            })?;
            let value = py.call(&generate, &[&context], "generate()")?;
            let mut fields = PythonFields::new(py, script, value, specs.budget(), "generate()")?;
            specs.read(&mut fields)
        })?;
        Ok(self.specs.build(output)?)
    }

    fn on_response(&mut self, result: &netanvil_types::ExecutionResult) {
        let Some(wanted) = self.responses else {
            return;
        };
        let mut callbacks = std::mem::take(&mut self.callbacks);
        callbacks.on_response(self.limits.call_timeout, || {
            self.call("on_response()", |py, script, _| {
                let response = response(py, script, result, wanted)?;
                if let Some(on_response) = script.function(py, "on_response")? {
                    py.call(&on_response, &[&response], "on_response()")?;
                }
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

/// What `on_response` gets. Data that it did not ask for is `None`.
fn response(
    py: Python,
    script: &Script,
    result: &netanvil_types::ExecutionResult,
    wanted: ResponseConfig,
) -> Result<Object> {
    let error = match &result.error {
        Some(error) => py.string(&error.to_string())?,
        None => py.none(),
    };
    let headers = if wanted.headers {
        let headers = py.dict()?;
        for (name, value) in result.response_headers.iter().flatten() {
            py.set(&headers, &py.string(name)?, &py.string(value)?)?;
        }
        headers
    } else {
        py.none()
    };
    let body = match (&result.response_body, wanted.body) {
        (None, _) | (_, BodyForm::None) => py.none(),
        (Some(body), BodyForm::Text) => py.string(&String::from_utf8_lossy(body))?,
        (Some(body), BodyForm::Bytes) => py.bytes(body)?,
    };
    py.record(
        &script.response,
        [
            py.integer(result.request_id)?,
            match result.status {
                Some(status) => py.integer(status.into())?,
                None => py.none(),
            },
            py.float(result.timing.total.as_secs_f64() * 1000.0)?,
            py.integer(result.bytes_sent)?,
            py.integer(result.response_size)?,
            error,
            headers,
            body,
        ],
    )
}

/// Reads the dict a script's function returned.
struct PythonFields<'a> {
    py: Python<'a>,
    script: &'a Script,
    dict: Object,
    budget: Budget,
    asked: Asked,
}

impl<'a> PythonFields<'a> {
    fn new(
        py: Python<'a>,
        script: &'a Script,
        value: Object,
        budget: Budget,
        name: &str,
    ) -> Result<Self> {
        if !value.is_dict() {
            return Err(PluginError::InvalidResponse(format!(
                "{name} must return a dict, not {}",
                value.type_name()
            )));
        }
        Ok(Self {
            py,
            script,
            dict: value,
            budget,
            asked: Asked::default(),
        })
    }

    /// Read a field with `read`, which returns `None` for a wrong type. `None`
    /// as the value is the same as no field.
    fn field<T>(
        &mut self,
        key: &'static str,
        expected: &str,
        read: impl FnOnce(&mut Self, Object) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.asked.ask(key);
        let name = self.script.name(self.py, key)?;
        let Some(value) = self.py.get(&self.dict, &name)? else {
            return Ok(None);
        };
        self.asked.found += 1;
        if value.is_none() {
            return Ok(None);
        }
        let value = read(self, value)?;
        value.map(Some).ok_or_else(|| wrong_type(key, expected))
    }

    fn text(&mut self, key: &str, value: &Object) -> Result<Option<String>> {
        let Some(text) = self.py.text(value, key)? else {
            return Ok(None);
        };
        self.budget.take(text.len())?;
        Ok(Some(text.into()))
    }

    /// `None` if the value is not a list or `element` returns `None`.
    fn list<T>(
        &mut self,
        value: &Object,
        mut element: impl FnMut(&mut Self, usize, Object) -> Result<Option<T>>,
    ) -> Result<Option<Vec<T>>> {
        if value.sequence_len().is_none() {
            return Ok(None);
        }
        let mut elements = Vec::new();
        while let Some(item) = value.item(elements.len()) {
            self.budget.take(0)?;
            match element(self, elements.len(), item)? {
                Some(value) => elements.push(value),
                None => return Ok(None),
            }
        }
        Ok(Some(elements))
    }

    /// The names and values of a dict such as `{"X-User": "1"}`, sorted by
    /// name. `part` receives what is wrong with one entry, for the message.
    fn map(
        &mut self,
        key: &str,
        dict: &Object,
        part: &mut Option<String>,
    ) -> Result<Option<Vec<(String, String)>>> {
        let mut pairs = Vec::new();
        dict.for_each_entry(|name, value| {
            self.budget.take(0)?;
            if part.is_some() {
                return Ok(());
            }
            let Some(name) = self.text(key, &name)? else {
                *part = Some("a name".into());
                return Ok(());
            };
            match self.text(key, &value)? {
                Some(value) => pairs.push((name, value)),
                None => *part = Some(format!("the value of '{name}'")),
            }
            Ok(())
        })?;
        pairs.sort_unstable();
        Ok(part.is_none().then_some(pairs))
    }
}

impl OutputFields for PythonFields<'_> {
    fn string(&mut self, key: &'static str) -> Result<Option<String>> {
        self.field(key, "a string", |fields, value| fields.text(key, &value))
    }

    fn bytes(&mut self, key: &'static str) -> Result<Option<Vec<u8>>> {
        self.field(key, "a string or bytes", |fields, value| {
            if let Some(bytes) = value.as_bytes() {
                fields.budget.take(bytes.len())?;
                return Ok(Some(bytes.to_vec()));
            }
            Ok(fields.text(key, &value)?.map(String::into_bytes))
        })
    }

    fn boolean(&mut self, key: &'static str) -> Result<Option<bool>> {
        self.field(key, "a boolean", |_, value| Ok(value.as_bool()))
    }

    fn strings(&mut self, key: &'static str) -> Result<Option<Vec<String>>> {
        self.field(key, "a list of strings", |fields, value| {
            fields.list(&value, |fields, _, item| fields.text(key, &item))
        })
    }

    fn pairs(&mut self, key: &'static str) -> Result<Option<Vec<(String, String)>>> {
        let expected = "a dict of names and values, or a list of (name, value) pairs, all strings";
        self.field(key, expected, |fields, value| {
            // What is wrong, for the message.
            let mut part = None;
            let pairs = if value.is_dict() {
                fields.map(key, &value, &mut part)?
            } else {
                fields.list(&value, |fields, at, pair| {
                    let pair = fields.list(&pair, |fields, _, item| fields.text(key, &item))?;
                    let pair = pair.and_then(|p| <[String; 2]>::try_from(p).ok());
                    if pair.is_none() {
                        part = Some(format!("entry [{at}]"));
                    }
                    Ok(pair.map(Into::into))
                })?
            };
            match pairs {
                None if part.is_some() => Err(wrong_part(key, expected, part)),
                pairs => Ok(pairs),
            }
        })
    }

    fn finish(&mut self) -> Result<()> {
        // As many as were read: the names are only needed if not.
        if self.dict.dict_len() == self.asked.found {
            return Ok(());
        }
        let (py, asked) = (self.py, &self.asked);
        self.dict.for_each_entry(|name, _| {
            let text = py.text(&name, "a field")?;
            asked.check(text.unwrap_or("(a name that is not a string)"))
        })
    }
}
