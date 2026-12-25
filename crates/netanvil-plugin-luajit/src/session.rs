//! PROTOTYPE, to be thrown away: sessions as Lua coroutines.

use std::time::Duration;

use mlua::prelude::*;
use netanvil_plugin::error::{PluginError, Result};
use netanvil_plugin::spec::{PluginSetup, PluginSpec, SpecBuilder};

use crate::sandbox::{lua_error, Sandbox};
use crate::{Keys, LuaFields};

/// What a session wants to do next.
pub enum Next<S> {
    /// To be sent this long after the previous response.
    Request(S, Duration),
    Think(Duration),
    /// The session ends after this time.
    Done(Duration),
}

pub struct LuaSessions<S: PluginSpec> {
    sandbox: Sandbox,
    specs: SpecBuilder<S>,
    keys: Keys,
    start: LuaFunction,
    resume: LuaFunction,
    respond: LuaFunction,
    respond_one: LuaFunction,
    give_up: LuaFunction,
    /// Memory in use from which on to collect garbage.
    threshold: std::cell::Cell<usize>,
}

const REQUEST: i64 = 1;
const THINK: i64 = 2;

impl<S: PluginSpec> LuaSessions<S> {
    pub fn new(script: &str, setup: PluginSetup<S>) -> Result<Self> {
        let (sandbox, ()) = Sandbox::load(script, setup.limits(), |_| Ok(()))?;
        helpers(sandbox.lua()).map_err(lua_error("setup"))?;
        let get = |name: &'static str| sandbox.sessions.get(name).map_err(lua_error("setup"));
        Ok(Self {
            start: get("start")?,
            resume: get("resume")?,
            respond: get("respond")?,
            respond_one: get("respond_one")?,
            give_up: get("give_up")?,
            threshold: std::cell::Cell::new(usize::MAX),
            sandbox,
            specs: SpecBuilder::new(setup),
            keys: Keys::default(),
        })
    }

    /// Turn off the automatic collector.
    pub fn collect_in_gaps(&self) {
        #[cfg(not(feature = "luajit"))]
        self.lua().gc_inc(200, 100, 8);
        self.lua().gc_stop();
        self.threshold.set(self.lua().used_memory() * 2);
    }

    /// One small step of the collector, if there is garbage.
    pub fn collect_a_little(&self) -> bool {
        let lua = self.lua();
        if lua.used_memory() < self.threshold.get() {
            return false;
        }
        let done = lua.gc_step_kbytes(0).unwrap_or(true);
        lua.gc_stop();
        if done {
            // Not less than what a new state fills quickly.
            self.threshold.set((lua.used_memory() * 2).max(1 << 20));
        }
        true
    }

    pub fn lua(&self) -> &Lua {
        self.sandbox.lua()
    }

    fn step(
        &mut self,
        name: &'static str,
        call: impl FnOnce(&Lua) -> LuaResult<(i64, LuaValue, f64)>,
    ) -> Result<Next<S>> {
        let output = self.sandbox.call(name, |lua| {
            let (kind, value, pause) = call(lua).map_err(lua_error(name))?;
            let pause = Duration::from_secs_f64(pause.max(0.0));
            match (kind, value) {
                (REQUEST, LuaValue::Table(table)) => {
                    let output = self.specs.read(&mut LuaFields {
                        keys: Some((lua, &mut self.keys)),
                        ..LuaFields::new(&table, self.specs.budget())
                    })?;
                    Ok(Next::Request(output, pause))
                }
                (THINK, LuaValue::Number(seconds)) => {
                    Ok(Next::Think(Duration::from_secs_f64(seconds.max(0.0))))
                }
                (THINK, LuaValue::Integer(seconds)) => {
                    Ok(Next::Think(Duration::from_secs(seconds.max(0) as u64)))
                }
                (0, _) => Ok(Next::Done(pause)),
                _ => Err(PluginError::Lua("wrong use of the session".into())),
            }
        })?;
        if self.threshold.get() != usize::MAX
            && self.lua().used_memory() > self.threshold.get() / 2 * 3
        {
            let begin = std::time::Instant::now();
            self.collect_a_little();
            let time = begin.elapsed().as_nanos() as u64;
            netanvil_types::proto_trace::GC_IN_CALLS.with(|c| {
                let (sum, n) = c.get();
                c.set((sum + time, n + 1));
            });
        }
        Ok(match output {
            Next::Request(output, pause) => Next::Request(self.specs.build(output)?, pause),
            Next::Think(time) => Next::Think(time),
            Next::Done(pause) => Next::Done(pause),
        })
    }

    pub fn start(&mut self, slot: u32, id: u64) -> Result<Next<S>> {
        let start = self.start.clone();
        self.step("session()", |_| start.call((slot, id)))
    }

    /// After a pause.
    pub fn resume(&mut self, slot: u32) -> Result<Next<S>> {
        let resume = self.resume.clone();
        self.step("session()", |_| resume.call(slot))
    }

    pub fn respond(
        &mut self,
        slot: u32,
        status: Option<u16>,
        headers: Option<&[(String, String)]>,
        body: Option<&[u8]>,
    ) -> Result<Next<S>> {
        let respond = self.respond.clone();
        self.step("session()", |lua| {
            let headers = headers
                .map(|h| lua.create_table_from(h.iter().map(|(k, v)| (k.as_str(), v.as_str()))))
                .transpose()?;
            let body = body.map(|b| lua.create_string(b)).transpose()?;
            respond.call((slot, status, headers, body))
        })
    }

    pub fn respond_one(
        &mut self,
        slot: u32,
        status: Option<u16>,
        header: Option<&str>,
        body: Option<&[u8]>,
    ) -> Result<Next<S>> {
        let respond = self.respond_one.clone();
        self.step("session()", |lua| {
            let body = body.map(|b| lua.create_string(b)).transpose()?;
            respond.call((slot, status, header, body))
        })
    }

    pub fn give_up(&mut self, slot: u32) {
        let _ = self.give_up.call::<()>(slot);
    }
}

/// PROTOTYPE: forms and JSON in Rust instead of Lua.
fn helpers(lua: &Lua) -> LuaResult<()> {
    fn escape(out: &mut String, text: &[u8]) {
        for &b in text {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    fn to_lua(lua: &Lua, value: &serde_json::Value) -> LuaResult<LuaValue> {
        use serde_json::Value;
        Ok(match value {
            Value::Null => LuaValue::Nil,
            Value::Bool(b) => LuaValue::Boolean(*b),
            Value::Number(n) => LuaValue::Number(n.as_f64().unwrap_or(0.0)),
            Value::String(s) => LuaValue::String(lua.create_string(s)?),
            Value::Array(items) => {
                let table = lua.create_table_with_capacity(items.len(), 0)?;
                for (i, item) in items.iter().enumerate() {
                    table.raw_set(i + 1, to_lua(lua, item)?)?;
                }
                LuaValue::Table(table)
            }
            Value::Object(fields) => {
                let table = lua.create_table_with_capacity(0, fields.len())?;
                for (key, item) in fields {
                    table.raw_set(key.as_str(), to_lua(lua, item)?)?;
                }
                LuaValue::Table(table)
            }
        })
    }
    fn from_lua(value: &LuaValue) -> LuaResult<serde_json::Value> {
        Ok(match value {
            LuaValue::Boolean(b) => (*b).into(),
            LuaValue::Integer(n) => (*n).into(),
            LuaValue::Number(n) if n.fract() == 0.0 => (*n as i64).into(),
            LuaValue::Number(n) => (*n).into(),
            LuaValue::String(s) => s.to_str()?.to_string().into(),
            LuaValue::Table(t) => {
                let mut fields = serde_json::Map::new();
                for pair in t.pairs::<LuaString, LuaValue>() {
                    let (key, item) = pair?;
                    fields.insert(key.to_str()?.to_string(), from_lua(&item)?);
                }
                fields.into()
            }
            _ => serde_json::Value::Null,
        })
    }
    let table = lua.create_table()?;
    table.set(
        "form",
        lua.create_function(|lua, fields: LuaTable| {
            let mut out = String::with_capacity(64);
            for pair in fields.pairs::<LuaString, LuaString>() {
                let (key, value) = pair?;
                if !out.is_empty() {
                    out.push('&');
                }
                escape(&mut out, &key.as_bytes());
                out.push('=');
                escape(&mut out, &value.as_bytes());
            }
            lua.create_string(out)
        })?,
    )?;
    table.set(
        "json",
        lua.create_function(|lua, body: LuaString| {
            let value = serde_json::from_slice(&body.as_bytes()).map_err(LuaError::external)?;
            to_lua(lua, &value)
        })?,
    )?;
    table.set(
        "to_json",
        lua.create_function(|lua, value: LuaTable| {
            let value = from_lua(&LuaValue::Table(value))?;
            lua.create_string(value.to_string())
        })?,
    )?;
    lua.globals().set("NATIVE", table)
}
