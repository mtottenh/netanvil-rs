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
pub mod session;

use mlua::prelude::*;

use netanvil_plugin::callbacks::Callbacks;
use netanvil_plugin::error::{PluginError, Result};
use netanvil_plugin::hybrid::{GeneratorConfig, WeightedPattern};
use netanvil_plugin::spec::{
    wrong_part, wrong_type, Asked, Budget, OutputFields, PluginSetup, PluginSpec, SpecBuilder,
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
    keys: Keys,
    /// PROTOTYPE: several states, each with some of the sessions.
    sessions: Vec<session::LuaSessions<S>>,
    collecting: usize,
}

impl<S: PluginSpec> LuaJitGenerator<S> {
    /// Create a new LuaJitGenerator with default protocol options.
    pub fn new(script: &str, targets: &[String]) -> Result<Self> {
        Self::with_setup(script, PluginSetup::new(targets, S::Config::default())?)
    }

    /// Create a new LuaJitGenerator from Lua source code.
    pub fn with_setup(script: &str, setup: PluginSetup<S>) -> Result<Self> {
        let mut has_sessions = false;
        let (sandbox, responses) = Sandbox::load(script, setup.limits(), |lua| {
            has_sessions = function(lua, "session")?.is_some();
            if function(lua, "generate")?.is_none() && !has_sessions {
                return Err(PluginError::Lua("script must define generate(ctx)".into()));
            }
            if let Some(init) = function(lua, "init")? {
                call_with_targets(lua, &init, setup.targets()).map_err(lua_error("init()"))?;
            }
            read_response_config(lua)
        })?;
        let mut sessions = Vec::new();
        if has_sessions {
            let states = std::env::var("SESSION_STATES").map_or(25, |n| n.parse().unwrap());
            for _ in 0..states {
                let state = session::LuaSessions::new(script, setup.clone())?;
                state.collect_in_gaps();
                sessions.push(state);
            }
        }
        let responses = responses.or(has_sessions.then_some(ResponseConfig {
            headers: true,
            body: false,
        }));
        Ok(Self {
            sessions,
            collecting: 0,
            sandbox,
            responses,
            callbacks: Callbacks::default(),
            specs: SpecBuilder::new(setup),
            keys: Keys::default(),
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
    let config = ResponseConfig {
        headers: fields.boolean("headers")?.unwrap_or(false),
        body: fields.boolean("body")?.unwrap_or(false),
    };
    fields.finish()?;
    Ok(Some(config))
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
        let output = self.sandbox.call("generate()", |lua| {
            let table = self
                .sandbox
                .generate()
                .call::<LuaTable>(args)
                .map_err(lua_error("generate()"))?;
            self.specs.read(&mut LuaFields {
                keys: Some((lua, &mut self.keys)),
                ..LuaFields::new(&table, self.specs.budget())
            })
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

    fn has_sessions(&self) -> bool {
        !self.sessions.is_empty()
    }

    fn session_start(
        &mut self,
        slot: u32,
        id: u64,
    ) -> std::result::Result<netanvil_types::SessionNext<S>, netanvil_types::GenerateError> {
        let states = self.sessions.len();
        let state = &mut self.sessions[slot as usize % states];
        next(state.start(slot, id)?)
    }

    fn session_respond(
        &mut self,
        slot: u32,
        result: &netanvil_types::ExecutionResult,
    ) -> std::result::Result<netanvil_types::SessionNext<S>, netanvil_types::GenerateError> {
        let states = self.sessions.len();
        let state = &mut self.sessions[slot as usize % states];
        let headers = result.response_headers.as_deref().unwrap_or_default();
        let token = headers.iter().find(|(name, _)| name == "x-token");
        let token = token.map(|(_, value)| value.as_str());
        next(state.respond_one(slot, result.status, token, result.response_body.as_deref())?)
    }

    fn session_end(&mut self, slot: u32) {
        let states = self.sessions.len();
        self.sessions[slot as usize % states].give_up(slot);
    }

    fn idle(&mut self) -> bool {
        for _ in 0..self.sessions.len() {
            if self.sessions[self.collecting].collect_a_little() {
                return true;
            }
            self.collecting = (self.collecting + 1) % self.sessions.len();
        }
        false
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

/// The names of fields as Lua strings. Making one anew takes a large part of
/// the time that reading a field takes.
#[derive(Default)]
struct Keys(Vec<(&'static str, LuaString)>);

impl Keys {
    fn get(&mut self, lua: &Lua, name: &'static str) -> Result<&LuaString> {
        let at = match self.0.iter().position(|(made, _)| *made == name) {
            Some(at) => at,
            None => {
                let key = lua
                    .create_string(name)
                    .map_err(lua_error("reading a table"))?;
                self.0.push((name, key));
                self.0.len() - 1
            }
        };
        Ok(&self.0[at].1)
    }
}

/// Reads the table a script's `generate()` returned.
struct LuaFields<'a> {
    table: &'a LuaTable,
    /// For a table that is read on every request.
    keys: Option<(&'a Lua, &'a mut Keys)>,
    budget: Budget,
    asked: Asked,
}

impl<'a> LuaFields<'a> {
    fn new(table: &'a LuaTable, budget: Budget) -> Self {
        Self {
            table,
            keys: None,
            budget,
            asked: Asked::default(),
        }
    }

    /// The field as `T`, with nil meaning absent.
    fn get<T: FromLua>(&mut self, key: &'static str, expected: &str) -> Result<Option<T>> {
        self.asked.ask(key);
        let value = match &mut self.keys {
            Some((lua, keys)) => self.table.get::<Option<T>>(keys.get(lua, key)?),
            None => self.table.get::<Option<T>>(key),
        }
        .map_err(|_| wrong_type(key, expected))?;
        self.asked.found += usize::from(value.is_some());
        Ok(value)
    }

    fn text(&mut self, value: LuaString) -> Result<Option<String>> {
        self.budget.take(value.as_bytes().len())?;
        Ok(value.to_str().ok().map(|s| s.to_owned()))
    }

    /// The elements of a list: a table with the keys 1 to n and no others.
    /// `None` for anything else, and if `element` returns that; an error if
    /// some of the keys are missing. `name` is that of the field. Without
    /// metamethods, which could make it endless.
    fn list<T: FromLua, U>(
        &mut self,
        name: &str,
        list: &LuaTable,
        mut element: impl FnMut(&mut Self, T) -> Result<Option<U>>,
    ) -> Result<Option<Vec<U>>> {
        let mut elements = Sequence::new();
        let complete = self.entries(list, |fields, key: LuaValue, value| {
            let LuaValue::Integer(key) = key else {
                return Ok(false);
            };
            let element = element(fields, value)?;
            Ok(element.map(|e| elements.push(key, e)).is_some())
        })?;
        if !complete {
            return Ok(None);
        }
        match elements.finish() {
            Ok(elements) => Ok(Some(elements)),
            Err(Some(gap)) => Err(PluginError::InvalidResponse(format!(
                "'{name}' has a gap (nil) at position {gap}"
            ))),
            Err(None) => Ok(None),
        }
    }

    /// A `{name, value}` pair. As `list`, without collecting one.
    fn pair(&mut self, pair: &LuaTable) -> Result<Option<(String, String)>> {
        let (mut name, mut value) = (None, None);
        // As `LuaString`, numbers are strings.
        let complete = self.entries(pair, |fields, key: LuaValue, text: LuaString| {
            let slot = match key {
                LuaValue::Integer(1) => &mut name,
                LuaValue::Integer(2) => &mut value,
                _ => return Ok(false),
            };
            *slot = fields.text(text)?;
            Ok(slot.is_some())
        })?;
        Ok(name.zip(value).filter(|_| complete))
    }

    /// The first part of a table of pairs that is wrong by itself. Only for the
    /// message, after reading the table has failed.
    fn wrong_pair(&mut self, table: &LuaTable) -> Option<String> {
        let mut wrong = None;
        // Stops with an error at the part that is found.
        let _ = table.for_each(|key: LuaValue, value: LuaValue| {
            wrong = match (key, value) {
                (LuaValue::Integer(at), LuaValue::Table(pair)) => match self.pair(&pair) {
                    Ok(None) => Some(format!("entry {at}")),
                    _ => None,
                },
                (LuaValue::Integer(at), _) => Some(format!("entry {at}")),
                (
                    LuaValue::String(_),
                    LuaValue::String(_) | LuaValue::Integer(_) | LuaValue::Number(_),
                ) => None,
                (LuaValue::String(name), _) => {
                    Some(format!("the value of '{}'", name.to_string_lossy()))
                }
                _ => None,
            };
            match wrong {
                Some(_) => Err(LuaError::runtime("found")),
                None => Ok(()),
            }
        });
        wrong
    }

    /// Call `entry` for every entry of a table until it returns false, and say
    /// whether it never did. An entry that is not a `K` and a `V` counts as
    /// false. Every entry counts towards the size of the request.
    fn entries<K: FromLua, V: FromLua>(
        &mut self,
        table: &LuaTable,
        mut entry: impl FnMut(&mut Self, K, V) -> Result<bool>,
    ) -> Result<bool> {
        let (mut complete, mut failure) = (true, None);
        let traversal = table.for_each(|key: K, value: V| {
            match self.budget.take(0).and_then(|()| entry(self, key, value)) {
                Ok(true) => return Ok(()),
                Ok(false) => complete = false,
                Err(e) => failure = Some(e),
            }
            Err(LuaError::runtime("stop"))
        });
        match failure {
            Some(e) => Err(e),
            None => Ok(complete && traversal.is_ok()),
        }
    }
}

/// The elements of a list, collected from the entries of a table. They arrive
/// in order unless the script filled the table in another one.
struct Sequence<T> {
    in_order: Vec<T>,
    /// Those from the first one on that is not the next.
    others: Vec<(i64, T)>,
}

impl<T> Sequence<T> {
    fn new() -> Self {
        Self {
            in_order: Vec::new(),
            others: Vec::new(),
        }
    }

    fn push(&mut self, key: i64, element: T) {
        if self.others.is_empty() && key == self.in_order.len() as i64 + 1 {
            self.in_order.push(element);
        } else {
            self.others.push((key, element));
        }
    }

    /// The elements by key, which have to be 1 to n. Fails with the first key
    /// that is missing, or with `None` if there is one below 1.
    fn finish(mut self) -> std::result::Result<Vec<T>, Option<i64>> {
        self.others.sort_unstable_by_key(|(key, _)| *key);
        for (key, element) in self.others {
            let next = self.in_order.len() as i64 + 1;
            if key != next {
                return Err((key > next).then_some(next));
            }
            self.in_order.push(element);
        }
        Ok(self.in_order)
    }
}

/// Whether a table has `count` entries and no more. Looks at no more than that.
fn has_only(table: &LuaTable, count: usize) -> bool {
    let mut left = count;
    let within = table.for_each(|_: bool, _: bool| {
        left = left
            .checked_sub(1)
            .ok_or_else(|| LuaError::runtime("more"))?;
        Ok(())
    });
    within.is_ok() && left == 0
}

impl OutputFields for LuaFields<'_> {
    fn string(&mut self, key: &'static str) -> Result<Option<String>> {
        let expected = "a UTF-8 string";
        match self.get::<LuaString>(key, expected)? {
            None => Ok(None),
            Some(value) => match self.text(value)? {
                Some(text) => Ok(Some(text)),
                None => Err(wrong_type(key, expected)),
            },
        }
    }

    fn bytes(&mut self, key: &'static str) -> Result<Option<Vec<u8>>> {
        let Some(value) = self.get::<LuaString>(key, "a string")? else {
            return Ok(None);
        };
        self.budget.take(value.as_bytes().len())?;
        let bytes = value.as_bytes().to_vec();
        Ok(Some(bytes))
    }

    fn boolean(&mut self, key: &'static str) -> Result<Option<bool>> {
        // Lua's own conversion would accept anything as a truth value.
        match self.get(key, "a boolean")? {
            None => Ok(None),
            Some(LuaValue::Boolean(b)) => Ok(Some(b)),
            Some(_) => Err(wrong_type(key, "a boolean")),
        }
    }

    fn strings(&mut self, key: &'static str) -> Result<Option<Vec<String>>> {
        let expected = "a list of strings";
        let Some(list) = self.get::<LuaTable>(key, expected)? else {
            return Ok(None);
        };
        // As `LuaString`, numbers are strings.
        match self.list(key, &list, Self::text)? {
            Some(strings) => Ok(Some(strings)),
            None => Err(wrong_type(key, expected)),
        }
    }

    fn pairs(&mut self, key: &'static str) -> Result<Option<Vec<(String, String)>>> {
        let expected = "a list of {name, value} pairs, or a table of names and values";
        let Some(table) = self.get::<LuaTable>(key, expected)? else {
            return Ok(None);
        };
        // With a second entry alone, it is a list that lacks the first.
        let is_list = [1, 2].into_iter().any(|at| {
            table
                .raw_get::<LuaValue>(at)
                .is_ok_and(|entry| !entry.is_nil())
        });
        let pairs = if is_list {
            self.list(key, &table, |fields, pair: LuaTable| fields.pair(&pair))?
        } else {
            // A map, or a table with nothing in it.
            let mut map = Vec::new();
            let complete = self.entries(&table, |fields, name: LuaValue, value: LuaString| {
                let LuaValue::String(name) = name else {
                    return Ok(false);
                };
                let pair = fields.text(name)?.zip(fields.text(value)?);
                Ok(pair.map(|pair| map.push(pair)).is_some())
            })?;
            map.sort_unstable();
            complete.then_some(map)
        };
        match pairs {
            Some(pairs) => Ok(Some(pairs)),
            None => Err(wrong_part(key, expected, self.wrong_pair(&table))),
        }
    }

    fn finish(&mut self) -> Result<()> {
        // Counting is cheap. The names are only needed if something is wrong,
        // or if a metatable may have provided some of the fields.
        if !self.table.has_metatable() && has_only(self.table, self.asked.found) {
            return Ok(());
        }
        let table = self.table;
        let mut unknown = Ok(true);
        self.entries(table, |fields, name: LuaValue, _: LuaValue| {
            let name = match &name {
                LuaValue::String(name) => name.to_string_lossy(),
                other => format!("[{}]", other.to_string().unwrap_or_default()),
            };
            unknown = fields.asked.check(&name).map(|()| true);
            Ok(unknown.is_ok())
        })?;
        unknown.map(drop)
    }
}

/// Parse a Lua hybrid configuration script and return a `GeneratorConfig`.
///
/// The script must define a `configure()` function returning a table with:
/// `{method, url_patterns: [{pattern, weight}], headers, body_template}`, with
/// headers as `{{name, value}}` pairs or as a table of names and values.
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
            .list("url_patterns", &list, |fields, entry: LuaTable| {
                let mut entry = LuaFields::new(&entry, fields.budget.split());
                let pattern = entry
                    .string("pattern")?
                    .ok_or_else(|| PluginError::Lua("missing pattern in url_patterns".into()))?;
                let weight = entry.get("weight", "a number")?.unwrap_or(1.0);
                entry.finish()?;
                fields.budget = entry.budget;
                Ok(Some(WeightedPattern { pattern, weight }))
            })?
            .ok_or_else(|| wrong_type("url_patterns", expected))?;

        let method = fields.string("method")?.unwrap_or_else(|| "GET".into());
        let headers = fields.pairs("headers")?.unwrap_or_default();
        let body_template = fields.string("body_template")?;
        fields.finish()?;
        Ok(GeneratorConfig {
            url_patterns,
            method,
            headers,
            body_template,
        })
    })?;
    Ok(config)
}

fn next<S>(
    next: session::Next<S>,
) -> std::result::Result<netanvil_types::SessionNext<S>, netanvil_types::GenerateError> {
    match next {
        session::Next::Request(spec, pause) => Ok(netanvil_types::SessionNext::Request(spec, pause)),
        session::Next::Done(pause) => Ok(netanvil_types::SessionNext::Done(pause)),
        session::Next::Think(_) => Err(netanvil_types::GenerateError("use later()".into())),
    }
}
