//! Rhai plugin runtime.
//!
//! Rhai is a scripting language written in Rust. It is interpreted and much
//! slower than Lua for longer computations.
//!
//! Time: the interpreter asks before every operation whether to go on.
//!
//! Memory: Rhai uses the allocator of the process, which counts what the thread
//! allocates (see `allocated`). The count is checked before every operation as
//! well. Rhai's own limits keep a single operation from allocating much.
//!
//! Stack: values are compared, printed and dropped recursively. Everything runs
//! on a stack that is large enough for the deepest nesting that the limits allow.
//!
//! Closures cannot capture variables, because captured values escape these
//! limits and can form cycles, which are never freed.
//!
//! Access: there is nothing to import, and the standard functions do not reach
//! outside of the script.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use rhai::{
    ASTNode, CallFnOptions, Dynamic, Engine, EvalAltResult, Expr, FuncArgs, ImmutableString, Map,
    NativeCallContext, OptimizationLevel, Scope, AST,
};

use netanvil_types::text::printable;
use netanvil_types::{PluginLimits, Protocol};

use crate::allocated::allocated;
use crate::callbacks::Callbacks;
use crate::error::{shorten, PluginError, Result};
use crate::spec::{
    wrong_part, wrong_type, Asked, Budget, OutputFields, PluginSetup, PluginSpec, SpecBuilder,
};
use crate::stack::with_large_stack;
use crate::types::{BodyForm, HeaderForm, ResponseConfig};
use crate::watchdog::Watch;

/// Parsing cannot be interrupted, so it must not take long.
const MAX_SCRIPT_BYTES: usize = 1 << 20;

/// A string can be this part of the memory limit. Splitting one takes many
/// times its size, in a single operation.
const STRINGS_IN_MEMORY: usize = 64;

/// How many elements a list or map can have, including those of nested ones.
/// Also limits how deeply they are nested, see `stack`.
const MAX_ELEMENTS: usize = 10_000;

const MAX_CALL_LEVELS: usize = 32;

const MAX_EXPRESSION_DEPTH: usize = 64;

/// Later output of `print` is dropped. Scripts often print for every request.
const MAX_PRINTED_LINES: u32 = 1000;

/// A RequestGenerator backed by a Rhai script.
///
/// The Rhai script must define a function `generate(ctx)` that receives an
/// object map with `{request_id, core_id, is_sampled, session_id}` and
/// returns an object map with the fields of the protocol (see `spec`).
///
/// Optionally:
/// - `init(targets)` — called once with the target URL list
/// - `update_targets(targets)` — called to update targets mid-test
/// - `on_response(result)` — receives the result of each request, with the body
///   as a string or blob
/// - `response_config()` — returns `#{headers, body}`: what `on_response` needs.
///   `headers` can be `true` or `"list"`, and `body` `true` or `"bytes"`
///
/// These functions share the variables that the script declares outside of
/// functions, which keep their values between calls. Other functions do not see
/// them. Two exist from the start: `targets` and `counter`, which is 0 at first.
pub struct RhaiGenerator<S: PluginSpec> {
    script: Script,
    /// What response data the plugin needs. `None` without `on_response`.
    responses: Option<ResponseConfig>,
    takes_targets: bool,
    callbacks: Callbacks,
    specs: SpecBuilder<S>,
}

struct Script {
    engine: Engine,
    ast: AST,
    scope: Scope<'static>,
    watch: Rc<Watch>,
    memory: Rc<Memory>,
    limits: PluginLimits,
    targets: Vec<String>,
    /// The script used up its memory and has to start again.
    exhausted: bool,
    /// Why it could not.
    broken: Option<String>,
}

/// The memory of one script.
#[derive(Default)]
struct Memory {
    limit: isize,
    /// What the script holds between calls.
    held: Cell<isize>,
    /// The thread's count when a running call would hold nothing.
    base: Cell<isize>,
    /// The running call used more than the limit.
    exceeded: Cell<bool>,
}

impl Memory {
    fn start_call(&self) {
        self.exceeded.set(false);
        self.base.set(allocated() - self.held.get());
    }

    fn used(&self) -> isize {
        allocated() - self.base.get()
    }

    fn is_exceeded(&self) -> bool {
        let exceeded = self.used() > self.limit;
        if exceeded {
            self.exceeded.set(true);
        }
        exceeded
    }

    fn end_call(&self) {
        self.held.set(self.used());
    }

    /// Drop something that the script allocated.
    fn free<T>(&self, value: T) {
        self.start_call();
        drop(value);
        self.end_call();
    }
}

impl<S: PluginSpec> RhaiGenerator<S> {
    /// Create a new RhaiGenerator with default protocol options.
    pub fn new(script: &str, targets: &[String]) -> Result<Self> {
        Self::with_setup(script, PluginSetup::new(targets, S::Config::default())?)
    }

    /// Create a new RhaiGenerator from Rhai source code.
    pub fn with_setup(script: &str, setup: PluginSetup<S>) -> Result<Self> {
        let mut script = Script::parse(script, setup.limits(), setup.targets())?;
        script.check_signatures()?;
        if !script.defines("generate", 1) {
            return Err(PluginError::Rhai("script must define generate(ctx)".into()));
        }
        let takes_targets = script.takes_targets();
        script.load()?;
        let responses = script.read_response_config(S::PROTOCOL)?;
        Ok(Self {
            script,
            responses,
            takes_targets,
            callbacks: Callbacks::default(),
            specs: SpecBuilder::new(setup),
        })
    }
}

type RhaiResult = std::result::Result<Dynamic, Box<EvalAltResult>>;

const LOADING: &str = "loading the plugin";

impl Script {
    fn parse(source: &str, limits: PluginLimits, targets: &[String]) -> Result<Self> {
        if source.len() > MAX_SCRIPT_BYTES {
            return Err(PluginError::Rhai(format!(
                "the script has {} bytes, at most {MAX_SCRIPT_BYTES} are possible",
                source.len()
            )));
        }
        // Nothing to do here: the interpreter looks at the watch by itself.
        let watch = Rc::new(Watch::new(|| ()));
        let memory = Rc::new(Memory {
            limit: limits.memory_bytes() as isize,
            ..Default::default()
        });
        let mut engine = Engine::new();
        let (expired, used) = (watch.expired(), memory.clone());
        engine.on_progress(move |_| {
            // Scripts cannot catch this.
            (used.is_exceeded() || expired.get()).then_some(Dynamic::UNIT)
        });
        engine
            .set_max_call_levels(MAX_CALL_LEVELS)
            .set_max_expr_depths(MAX_EXPRESSION_DEPTH, MAX_EXPRESSION_DEPTH)
            .set_max_string_size(limits.memory_bytes() / STRINGS_IN_MEMORY)
            .set_max_array_size(MAX_ELEMENTS)
            .set_max_map_size(MAX_ELEMENTS)
            .set_optimization_level(OptimizationLevel::None)
            .disable_symbol("curry")
            .disable_symbol("eval");
        // It would wait without looking at the watch.
        engine.register_fn("sleep", |_: i64| refuse_sleep());
        engine.register_fn("sleep", |_: f64| refuse_sleep());
        // The original looks at the size of the result once it exists.
        engine.register_fn("replace", replace::<ImmutableString, ImmutableString>);
        engine.register_fn("replace", replace::<ImmutableString, char>);
        engine.register_fn("replace", replace::<char, ImmutableString>);
        engine.register_fn("replace", replace::<char, char>);
        let printed = Cell::new(0);
        engine.on_print(move |line| {
            if printed.get() < MAX_PRINTED_LINES {
                printed.set(printed.get() + 1);
                let line = shorten(line);
                tracing::info!(target: "netanvil_plugin", "{}", printable(&line));
                if printed.get() == MAX_PRINTED_LINES {
                    tracing::warn!("further output of the plugin is suppressed");
                }
            }
        });
        engine.on_debug(|_, _, _| ());

        let ast = with_large_stack(|| engine.compile(source))
            .map_err(no_stack)?
            .map_err(|e| PluginError::Rhai(shorten(format_args!("compile: {e}"))))?;
        Ok(Self {
            engine,
            ast,
            scope: Scope::new(),
            watch,
            memory,
            limits,
            targets: targets.to_vec(),
            exhausted: false,
            broken: None,
        })
    }

    fn defines(&self, name: &str, parameters: usize) -> bool {
        self.ast
            .iter_functions()
            .any(|f| f.name == name && f.params.len() == parameters)
    }

    /// Whether new targets may reach the script: through `update_targets`, or because
    /// a function reads the variable `targets` while the test runs, which is replaced.
    /// That one of its own with this name hides it is not noticed.
    fn takes_targets(&self) -> bool {
        const NAME: &str = "targets";
        self.ast.iter_functions().any(|f| {
            // In others, it is a parameter. `init` only sees the first targets.
            f.name == "update_targets"
                || f.name != "init"
                    && !f.params.contains(&NAME)
                    && self.reads(NAME, f.name, f.params.len())
        })
    }

    /// Whether a variable appears in a function.
    fn reads(&self, variable: &str, function: &str, parameters: usize) -> bool {
        let mut others_removed = self.ast.clone_functions_only();
        others_removed.retain_functions(|_, _, name, n| name == function && n == parameters);
        // The callback ends the walk when it has found one.
        !others_removed.walk(&mut |path| {
            !matches!(path.last(), Some(ASTNode::Expr(Expr::Variable(v, ..))) if v.1 == variable)
        })
    }

    /// A function that the plugin is called by, but with another number of
    /// parameters, would never be called.
    fn check_signatures(&self) -> Result<()> {
        for (name, signature, parameters) in [
            ("generate", "generate(ctx)", 1),
            ("init", "init(targets)", 1),
            ("update_targets", "update_targets(targets)", 1),
            ("on_response", "on_response(result)", 1),
            ("response_config", "response_config()", 0),
        ] {
            let other = self.ast.iter_functions().find(|f| f.name == name);
            if let Some(other) = other.filter(|_| !self.defines(name, parameters)) {
                return Err(PluginError::Rhai(format!(
                    "{name}() has to be {signature}; the number of its parameters is {}, \
                     not {parameters}",
                    other.params.len()
                )));
            }
        }
        Ok(())
    }

    /// Start the script from the beginning.
    fn load(&mut self) -> Result<()> {
        let limit = self.limits.load_timeout;
        let load = |script: &mut Self| {
            script.scope.clear();
            script.scope.push("targets", string_array(&script.targets));
            script.scope.push("counter", 0_i64);
            script
                .engine
                .run_ast_with_scope(&mut script.scope, &script.ast)?;
            if !script.defines("init", 1) {
                return Ok(Dynamic::UNIT);
            }
            let targets = string_array(&script.targets);
            script.call_function("init", (targets,))
        };
        self.run(LOADING, limit, load, |_| Ok(()))
    }

    fn read_response_config(&mut self, protocol: Protocol) -> Result<Option<ResponseConfig>> {
        if !self.defines("on_response", 1) {
            return Ok(None);
        }
        if !self.defines("response_config", 0) {
            return Ok(Some(ResponseConfig::on_response_default()));
        }
        let limit = self.limits.load_timeout;
        let config = |script: &mut Self| script.call_function("response_config", ());
        self.run(LOADING, limit, config, |config| {
            let mut fields = RhaiFields::new(config, Budget::new(1000), "response_config()")?;
            ResponseConfig::read(&mut fields, protocol, false).map(Some)
        })
    }

    /// Run script code within the limits of a call, starting the script again
    /// first if it had run out of memory.
    fn call<R>(
        &mut self,
        name: &'static str,
        f: impl FnOnce(&mut Self) -> RhaiResult,
        read: impl FnOnce(&Dynamic) -> Result<R>,
    ) -> Result<R> {
        if self.exhausted && self.broken.is_none() {
            self.broken = self
                .load()
                .err()
                .map(|e| format!("the plugin failed to load again after an error: {e}"));
            self.exhausted = false;
        }
        if let Some(reason) = &self.broken {
            return Err(PluginError::Rhai(reason.clone()));
        }
        self.run(name, self.limits.call_timeout, f, read)
    }

    fn run<R>(
        &mut self,
        name: &'static str,
        limit: Duration,
        f: impl FnOnce(&mut Self) -> RhaiResult,
        read: impl FnOnce(&Dynamic) -> Result<R>,
    ) -> Result<R> {
        with_large_stack(|| self.run_here(name, limit, f, read))
            .unwrap_or_else(|e| Err(no_stack(e)))
    }

    /// `f` runs the script. `read` copies what is needed from its result, so
    /// that everything that belongs to the script can be freed here.
    fn run_here<R>(
        &mut self,
        name: &'static str,
        limit: Duration,
        f: impl FnOnce(&mut Self) -> RhaiResult,
        read: impl FnOnce(&Dynamic) -> Result<R>,
    ) -> Result<R> {
        let watch = self.watch.clone();
        self.memory.start_call();
        let result = watch.run(limit, || f(self), || ());
        // Some of it has been freed since then. The last operation of the script
        // has not been checked yet.
        let exceeded = self.memory.is_exceeded() || self.memory.exceeded.get();
        self.memory.end_call();

        let output = match &result {
            _ if exceeded => Err(PluginError::Rhai(format!(
                "{name}: not enough memory (the limit is {} MiB, see --plugin-memory)",
                self.limits.memory_mb
            ))),
            None => Err(PluginError::TimeLimit { call: name, limit }),
            Some(Ok(value)) => read(value),
            // The message can contain values of the script.
            Some(Err(e)) => Err(PluginError::Rhai(shorten(format_args!("{name}: {e}")))),
        };
        self.memory.free(result);
        // The next calls would hardly have any memory.
        self.exhausted = exceeded && self.memory.held.get() > self.memory.limit / 2;
        output
    }

    fn call_function(&mut self, name: &'static str, args: impl FuncArgs) -> RhaiResult {
        // The rest of the script ran while it was loaded.
        let options = CallFnOptions::new().eval_ast(false);
        self.engine
            .call_fn_with_options(options, &mut self.scope, &self.ast, name, args)
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        // Without the memory for a stack, the usual one has to do.
        let _ = with_large_stack(|| self.scope.clear());
    }
}

fn no_stack(e: std::io::Error) -> PluginError {
    PluginError::Rhai(format!("no memory for a stack: {e}"))
}

/// `text.replace(from, to)`, for strings and characters.
fn replace<F: ToString, T: ToString>(
    context: NativeCallContext,
    text: &mut ImmutableString,
    from: F,
    to: T,
) -> std::result::Result<(), Box<EvalAltResult>> {
    let (from, to) = (from.to_string(), to.to_string());
    let count = text.matches(from.as_str()).count();
    let kept = text.len() - count * from.len();
    if count.saturating_mul(to.len()).saturating_add(kept) > context.engine().max_string_size() {
        let what = "Length of string".into();
        return Err(EvalAltResult::ErrorDataTooLarge(what, context.call_position()).into());
    }
    if count > 0 {
        *text = text.replace(from.as_str(), &to).into();
    }
    Ok(())
}

fn refuse_sleep() -> std::result::Result<(), Box<EvalAltResult>> {
    Err("plugins must not sleep, which would hold up other requests".into())
}

fn string_array(items: &[String]) -> rhai::Array {
    items.iter().map(|s| Dynamic::from(s.clone())).collect()
}

fn number(n: u64) -> Dynamic {
    Dynamic::from_int(i64::try_from(n).unwrap_or(i64::MAX))
}

fn optional<T>(value: Option<T>, convert: impl FnOnce(T) -> Dynamic) -> Dynamic {
    value.map_or(Dynamic::UNIT, convert)
}

impl<S: PluginSpec> netanvil_types::RequestGenerator for RhaiGenerator<S> {
    type Spec = S;

    fn generate(
        &mut self,
        context: &netanvil_types::RequestContext,
    ) -> std::result::Result<S, netanvil_types::GenerateError> {
        self.callbacks.check()?;
        let specs = &self.specs;
        let call = |script: &mut Script| {
            let ctx = Map::from([
                ("request_id".into(), number(context.request_id)),
                ("core_id".into(), number(context.core_id as u64)),
                ("is_sampled".into(), context.is_sampled.into()),
                ("session_id".into(), optional(context.session_id, number)),
            ]);
            script.call_function("generate", (ctx,))
        };
        let output = self.script.call("generate()", call, |value| {
            specs.read(&mut RhaiFields::new(value, specs.budget(), "generate()")?)
        })?;
        Ok(self.specs.build(output)?)
    }

    fn on_response(&mut self, result: &netanvil_types::ExecutionResult) {
        let Some(wanted) = self.responses else {
            return;
        };
        let call = |script: &mut Script| {
            let body = result.response_body.as_ref();
            if let Some(body) = body.filter(|b| b.len() > MAX_ELEMENTS) {
                if wanted.body == BodyForm::Bytes {
                    // The interpreter would say so once the script uses it.
                    let text = "a blob can have at most 10000 bytes, but the body has";
                    return Err(format!("{text} {}", body.len()).into());
                }
            }
            let headers = match (&result.response_headers, wanted.headers) {
                (Some(headers), HeaderForm::ByName) => {
                    let pairs = headers.iter().map(|(name, value)| {
                        let value = Dynamic::from(value.clone());
                        (name.as_str().into(), value)
                    });
                    Dynamic::from_map(pairs.collect())
                }
                (Some(headers), HeaderForm::List) => {
                    let pairs = headers.iter().map(|(name, value)| {
                        let pair = vec![name.clone().into(), value.clone().into()];
                        Dynamic::from_array(pair)
                    });
                    Dynamic::from_array(pairs.collect())
                }
                (None, _) | (_, HeaderForm::None) => Dynamic::UNIT,
            };
            let body = match (&result.response_body, wanted.body) {
                (Some(body), BodyForm::Text) => String::from_utf8_lossy(body).into_owned().into(),
                (Some(body), BodyForm::Bytes) => Dynamic::from_blob(body.to_vec()),
                (None, _) | (_, BodyForm::None) => Dynamic::UNIT,
            };
            let latency_ms = result.timing.total.as_secs_f64() * 1000.0;
            let result = Map::from([
                ("request_id".into(), number(result.request_id)),
                (
                    "status".into(),
                    optional(result.status, |s| number(s.into())),
                ),
                ("latency_ms".into(), Dynamic::from_float(latency_ms)),
                ("bytes_sent".into(), number(result.bytes_sent)),
                ("response_size".into(), number(result.response_size)),
                (
                    "error".into(),
                    optional(result.error.as_ref(), |e| e.to_string().into()),
                ),
                ("headers".into(), headers),
                ("body".into(), body),
            ]);
            script.call_function("on_response", (result,))
        };
        self.callbacks
            .on_response(self.script.limits.call_timeout, || {
                self.script.call("on_response()", call, |_| Ok(()))
            });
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
        self.script.targets = targets.names().to_vec();
        let call = |script: &mut Script| {
            let targets = string_array(&script.targets);
            script.scope.set_value("targets", targets.clone());
            if !script.defines("update_targets", 1) {
                return Ok(Dynamic::UNIT);
            }
            script.call_function("update_targets", (targets,))
        };
        let update = self.script.call("update_targets()", call, |_| Ok(()));
        self.callbacks.record(update);
    }

    fn target_changes(&self) -> netanvil_types::target::TargetChanges {
        self.specs.target_changes(self.takes_targets)
    }
}

/// Copies the fields of the object map that a script's `generate()` returned.
struct RhaiFields<'a> {
    /// An object map.
    map: &'a Dynamic,
    budget: Budget,
    asked: Asked,
}

impl<'a> RhaiFields<'a> {
    fn new(map: &'a Dynamic, budget: Budget, name: &str) -> Result<Self> {
        if !map.is_map() {
            return Err(PluginError::InvalidResponse(format!(
                "{name} must return an object map"
            )));
        }
        Ok(Self {
            map,
            budget,
            asked: Asked::default(),
        })
    }

    /// Read a field with `read`, which returns `None` for a wrong type.
    /// `()` means absent.
    fn field<T>(
        &mut self,
        key: &'static str,
        expected: &str,
        read: impl FnOnce(&mut Budget, &Dynamic) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let map = self.map.as_map_ref().expect("checked in new()");
        self.asked.ask(key);
        match map.get(key) {
            None => Ok(None),
            Some(value) if value.is_unit() => Ok(None),
            Some(value) => match read(&mut self.budget, value)? {
                Some(value) => {
                    self.asked.found += 1;
                    Ok(Some(value))
                }
                None => Err(wrong_type(key, expected)),
            },
        }
    }
}

fn text(budget: &mut Budget, value: &Dynamic) -> Result<Option<String>> {
    let Ok(text) = value.as_immutable_string_ref() else {
        return Ok(None);
    };
    budget.take(text.len())?;
    Ok(Some(text.to_string()))
}

/// `None` if the value is not an array or `element` returns `None`.
fn list<T>(
    budget: &mut Budget,
    value: &Dynamic,
    mut element: impl FnMut(&mut Budget, &Dynamic) -> Result<Option<T>>,
) -> Result<Option<Vec<T>>> {
    let Ok(array) = value.as_array_ref() else {
        return Ok(None);
    };
    let elements = array.iter().map(|value| {
        budget.take(0)?;
        element(budget, value)
    });
    elements.collect()
}

impl OutputFields for RhaiFields<'_> {
    fn string(&mut self, key: &'static str) -> Result<Option<String>> {
        self.field(key, "a string", text)
    }

    fn bytes(&mut self, key: &'static str) -> Result<Option<Vec<u8>>> {
        self.field(key, "a string or blob", |budget, value| {
            let Ok(blob) = value.as_blob_ref() else {
                return Ok(text(budget, value)?.map(String::into_bytes));
            };
            budget.take(blob.len())?;
            Ok(Some(blob.to_vec()))
        })
    }

    fn boolean(&mut self, key: &'static str) -> Result<Option<bool>> {
        self.field(key, "a boolean", |_, value| Ok(value.as_bool().ok()))
    }

    fn strings(&mut self, key: &'static str) -> Result<Option<Vec<String>>> {
        self.field(key, "an array of strings", |budget, value| {
            list(budget, value, text)
        })
    }

    fn pairs(&mut self, key: &'static str) -> Result<Option<Vec<(String, String)>>> {
        let expected = "an array of [name, value] arrays, or a map of names to strings";
        self.field(key, expected, |budget, value| {
            // What is wrong, for the message.
            let mut part = None;
            // The keys of a map are sorted.
            let pairs = if let Ok(map) = value.as_map_ref() {
                let entries = map.iter().map(|(name, value)| {
                    budget.take(0)?;
                    budget.take(name.len())?;
                    let value = text(budget, value)?;
                    if value.is_none() {
                        part = Some(format!("the value of '{name}'"));
                    }
                    Ok(value.map(|value| (name.to_string(), value)))
                });
                entries.collect::<Result<Option<_>>>()?
            } else {
                let mut at = 0;
                list(budget, value, |budget, pair| {
                    let pair = list(budget, pair, text)?;
                    let pair = pair.and_then(|p| <[String; 2]>::try_from(p).ok());
                    if pair.is_none() {
                        part = Some(format!("entry [{at}]"));
                    }
                    at += 1;
                    Ok(pair.map(Into::into))
                })?
            };
            match (pairs, part) {
                (None, Some(part)) => Err(wrong_part(key, expected, Some(part))),
                (pairs, _) => Ok(pairs),
            }
        })
    }

    fn finish(&mut self) -> Result<()> {
        let map = self.map.as_map_ref().expect("checked in new()");
        if map.len() == self.asked.found {
            return Ok(());
        }
        map.keys().try_for_each(|name| self.asked.check(name))
    }
}
