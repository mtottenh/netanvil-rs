//! WASM plugin runtime using wasmtime.
//!
//! Loads a .wasm module compiled from Rust (or any language targeting wasm32-wasip1)
//! and calls its `generate()` function on each request.
//!
//! ## Binary protocol
//!
//! Context is passed as a 24-byte `#[repr(C)]` struct (`RawContext`) — zero
//! serialization overhead. The spec output is encoded with `postcard` (compact
//! serde binary format) and read directly from WASM linear memory without
//! intermediate allocation.
//!
//! ## Instance-per-core
//!
//! Each `WasmGenerator` owns its own `Store` and `Instance`. Since our workers
//! are `!Send`, this is safe — one instance per core, no sharing needed.
//! Instance creation from a pre-compiled `Module` is cheap (~microseconds).
//!
//! ## Limits
//!
//! Compiled code checks the epoch of the engine in every loop and function.
//! The watchdog advances the epoch when a call takes too long. Instances of
//! other cores notice that too, but carry on.
//!
//! Compiling a module cannot be interrupted. The size of modules is limited
//! instead, and only one is compiled at a time.
//!
//! A trap leaves an instance in an unknown state: the program was stopped in
//! the middle of what it was doing. It is therefore replaced by a new one.

use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use wasmtime::*;

use netanvil_types::PluginLimits;

use crate::callbacks::Callbacks;
use crate::compile_cost::check_compile_cost;
use crate::error::{PluginError, Result};
use crate::spec::{PluginSetup, PluginSpec, SpecBuilder};
use crate::types::{
    BodyForm, HeaderForm, RawContext, RawResult, ResponseConfig, ResponseVarData,
    RAW_RESULT_HAS_VAR_DATA,
};
use crate::wasi;
use crate::watchdog::{Expired, Watch};

/// The input buffer of a guest that does not export `get_input_buf_len()`.
const DEFAULT_INPUT_BYTES: usize = 65536;

/// More table entries than a large program has functions.
const MAX_TABLE_ELEMENTS: usize = 1_000_000;

const MAX_MODULE_BYTES: usize = 16 << 20;
/// Parsing the text format takes a hundred times its size.
const MAX_MODULE_TEXT_BYTES: usize = 2 << 20;

/// A RequestGenerator backed by a WASM module.
///
/// The WASM module must export:
/// - `get_input_buf_ptr() -> i32` — pointer to input buffer in linear memory
/// - `get_output_buf_ptr() -> i32` — pointer to output buffer in linear memory
/// - `init(input_len: i32) -> i32` — initialize with the postcard-encoded target URLs
/// - `generate(input_len: i32) -> i32` — generate request, returns output length
/// - `update_targets(input_len: i32) -> i32` — update targets mid-test
///
/// Optional exports:
/// - `get_input_buf_len() -> i32` — size of the input buffer, 65536 if absent
/// - `on_response(input_len: i32) -> i32` — receives the result of a request
/// - `response_config() -> i32` — what `on_response` needs: bit 0 = headers, bit 1 = body
pub struct WasmGenerator<S: PluginSpec> {
    module: Module,
    limits: PluginLimits,
    targets: Vec<String>,
    watch: Watch,
    /// `None` after a trap, until the next call.
    guest: Option<Guest>,
    /// Why the guest could not be replaced after a trap.
    broken: Option<String>,
    callbacks: Callbacks,
    wants_responses: bool,
    wants_response_bodies: bool,
    /// Pre-allocated host buffer for building response payloads.
    /// Reused per call — after warmup, no allocations occur.
    response_buf: Vec<u8>,
    specs: SpecBuilder<S>,
}

impl<S: PluginSpec> WasmGenerator<S> {
    /// Create a new WasmGenerator from a pre-compiled WASM module.
    ///
    /// `targets` are the initial target URLs passed to the WASM `init()` function.
    /// The `Engine` and `Module` must come from [`compile_wasm_module`] and should
    /// be shared across all cores (they are thread-safe and hold the compiled code).
    pub fn new(engine: &Engine, module: &Module, targets: &[String]) -> Result<Self> {
        Self::with_setup(
            engine,
            module,
            PluginSetup::new(targets, S::Config::default())?,
        )
    }

    /// Like `new`, with protocol options for what the plugin leaves out.
    pub fn with_setup(engine: &Engine, module: &Module, setup: PluginSetup<S>) -> Result<Self> {
        let engine = engine.clone();
        let mut generator = Self {
            module: module.clone(),
            limits: setup.limits(),
            targets: setup.targets().to_vec(),
            watch: Watch::new(move || engine.increment_epoch()),
            guest: None,
            broken: None,
            callbacks: Callbacks::default(),
            wants_responses: false,
            wants_response_bodies: false,
            response_buf: Vec::with_capacity(4096),
            specs: SpecBuilder::new(setup),
        };
        generator.load()?;
        Ok(generator)
    }

    fn load(&mut self) -> Result<()> {
        let limit = self.limits.load_timeout;
        let load = || {
            Guest::load(
                &self.module,
                self.limits,
                self.watch.expired(),
                &self.targets,
            )
        };
        let guest = self
            .watch
            .run(limit, load, || ())
            .ok_or(PluginError::TimeLimit {
                call: "loading the plugin",
                limit,
            })??;
        self.wants_responses = guest.on_response.is_some();
        self.wants_response_bodies = guest.response_cfg.body != BodyForm::None;
        self.guest = Some(guest);
        Ok(())
    }

    /// Run one call of the guest, replacing it first if it had trapped.
    fn call<R>(
        &mut self,
        call: &'static str,
        f: impl FnOnce(&mut Guest, &SpecBuilder<S>) -> Result<R>,
    ) -> Result<R> {
        if let Some(reason) = &self.broken {
            return Err(PluginError::Wasm(reason.clone()));
        }
        if self.guest.is_none() {
            if let Err(e) = self.load() {
                let reason = format!("the plugin failed to load again after an error: {e}");
                self.broken = Some(reason.clone());
                return Err(PluginError::Wasm(reason));
            }
        }
        let guest = self.guest.as_mut().expect("loaded above");
        let limit = self.limits.call_timeout;
        let result = self
            .watch
            .run(limit, || f(guest, &self.specs), || ())
            .unwrap_or(Err(PluginError::TimeLimit { call, limit }));
        if matches!(
            result,
            Err(PluginError::Wasm(_) | PluginError::TimeLimit { .. })
        ) {
            self.guest = None;
        }
        result
    }
}

impl<S: PluginSpec> netanvil_types::RequestGenerator for WasmGenerator<S> {
    type Spec = S;

    fn generate(
        &mut self,
        context: &netanvil_types::RequestContext,
    ) -> std::result::Result<S, netanvil_types::GenerateError> {
        self.callbacks.check()?;
        let context = RawContext::from_context(context);
        let output = self.call("generate()", |guest, specs| guest.generate(&context, specs))?;
        Ok(self.specs.build(output)?)
    }

    fn on_response(&mut self, result: &netanvil_types::ExecutionResult) {
        if !self.wants_responses {
            return;
        }
        let mut callbacks = std::mem::take(&mut self.callbacks);
        let mut data = std::mem::take(&mut self.response_buf);
        callbacks.on_response(self.limits.call_timeout, || {
            self.call("on_response()", |guest, _| {
                encode_response(result, guest.response_cfg, &mut data)?;
                guest.on_response(&data)
            })
        });
        self.response_buf = data;
        self.callbacks = callbacks;
    }

    fn wants_responses(&self) -> bool {
        self.wants_responses
    }

    fn wants_response_bodies(&self) -> bool {
        self.wants_response_bodies
    }

    fn update_targets(&mut self, targets: netanvil_types::target::Targets) {
        self.specs.update_targets(targets.addrs());
        self.targets = targets.into_names();
        let update = encode_targets(&self.targets)
            .and_then(|data| self.call("update_targets()", |guest, _| guest.update_targets(&data)));
        self.callbacks.record(update);
    }

    fn target_changes(&self) -> netanvil_types::target::TargetChanges {
        // Every module has to export update_targets().
        self.specs.target_changes(true)
    }
}

fn encode_targets(targets: &[String]) -> Result<Vec<u8>> {
    postcard::to_allocvec(targets).map_err(|e| PluginError::Wasm(format!("targets encode: {e}")))
}

/// Build the input of `on_response()`. Reuses the allocation of `buf`.
fn encode_response(
    result: &netanvil_types::ExecutionResult,
    wanted: ResponseConfig,
    buf: &mut Vec<u8>,
) -> Result<()> {
    buf.clear();

    // Fixed fields: 40-byte repr(C) struct, zero serialization.
    let mut raw = RawResult::from_execution_result(result);

    let wants_headers = wanted.headers != HeaderForm::None;
    let wants_body = wanted.body != BodyForm::None;
    // Variable data: only include what response_config() requested.
    let needs_var = result.error.is_some()
        || (wants_headers && result.response_headers.is_some())
        || (wants_body && result.response_body.is_some());
    if !needs_var {
        // Common fast path: just the 40-byte fixed struct, no variable data.
        buf.extend_from_slice(raw.as_bytes());
        return Ok(());
    }

    raw.flags |= RAW_RESULT_HAS_VAR_DATA;
    buf.extend_from_slice(raw.as_bytes());
    let headers = result.response_headers.as_ref().filter(|_| wants_headers);
    let body = result.response_body.as_ref().filter(|_| wants_body);
    let var_data = ResponseVarData {
        error: result.error.as_ref().map(|e| e.to_string()),
        headers: headers.cloned().unwrap_or_default(),
        body: body.map(|b| b.to_vec()),
    };
    let var_data = postcard::to_allocvec(&var_data)
        .map_err(|e| PluginError::InvalidResponse(format!("response encode: {e}")))?;
    buf.extend_from_slice(&var_data);
    Ok(())
}

/// A running instance of the module.
struct Guest {
    store: Store<GuestLimiter>,
    memory: Memory,
    input_bytes: usize,
    get_input_ptr: TypedFunc<(), i32>,
    get_output_ptr: TypedFunc<(), i32>,
    generate: TypedFunc<i32, i32>,
    update_targets: TypedFunc<i32, i32>,
    on_response: Option<TypedFunc<i32, i32>>,
    /// What response data the plugin wants (from `response_config()` export).
    response_cfg: ResponseConfig,
}

impl Guest {
    fn load(
        module: &Module,
        limits: PluginLimits,
        expired: Expired,
        targets: &[String],
    ) -> Result<Self> {
        let engine = module.engine();
        let limiter = GuestLimiter {
            memory_bytes: limits.memory_bytes(),
        };
        let mut store = Store::new(engine, limiter);
        store.limiter(|limiter| limiter);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(move |_| {
            if expired.get() {
                return Err(Error::msg("time limit exceeded"));
            }
            Ok(UpdateDeadline::Continue(1))
        });

        let mut linker = Linker::new(engine);
        wasi::link(&mut linker, module).map_err(|e| trap("WASI link", e))?;
        let instance = linker
            .instantiate(&mut store, module)
            .map_err(|e| trap("instantiation", e))?;

        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| PluginError::Wasm("no 'memory' export".into()))?;
        let get_input_ptr = export(&instance, &mut store, "get_input_buf_ptr")?;
        let get_output_ptr = export(&instance, &mut store, "get_output_buf_ptr")?;
        let init = export::<i32>(&instance, &mut store, "init")?;
        let generate = export(&instance, &mut store, "generate")?;
        let update_targets = export(&instance, &mut store, "update_targets")?;
        let get_input_len = optional_export::<()>(&instance, &mut store, "get_input_buf_len")?;
        let on_response = optional_export(&instance, &mut store, "on_response")?;
        let response_config = optional_export::<()>(&instance, &mut store, "response_config")?;

        let input_bytes = match get_input_len {
            Some(get_input_len) => get_input_len
                .call(&mut store, ())
                .map_err(|e| trap("get_input_buf_len()", e))?
                as u32 as usize,
            None => DEFAULT_INPUT_BYTES,
        };
        let response_cfg = match (&on_response, response_config) {
            (None, _) => ResponseConfig::default(),
            (Some(_), None) => ResponseConfig::on_response_default(),
            (Some(_), Some(response_config)) => {
                let flags = response_config
                    .call(&mut store, ())
                    .map_err(|e| trap("response_config()", e))?;
                ResponseConfig {
                    headers: match flags & 0x01 {
                        0 => HeaderForm::None,
                        _ => HeaderForm::List,
                    },
                    body: match flags & 0x02 {
                        0 => BodyForm::None,
                        _ => BodyForm::Bytes,
                    },
                }
            }
        };

        let mut guest = Self {
            store,
            memory,
            input_bytes,
            get_input_ptr,
            get_output_ptr,
            generate,
            update_targets,
            on_response,
            response_cfg,
        };
        let len = guest.write_input(&encode_targets(targets)?)?;
        let rc = init
            .call(&mut guest.store, len)
            .map_err(|e| trap("init()", e))?;
        if rc != 0 {
            return Err(PluginError::Init(format!("init() returned error {rc}")));
        }
        Ok(guest)
    }

    /// Write data into the guest's input buffer. Returns its length.
    fn write_input(&mut self, data: &[u8]) -> Result<i32> {
        if data.len() > self.input_bytes {
            return Err(PluginError::InvalidResponse(format!(
                "{} bytes of input do not fit into the plugin's buffer of {} bytes; \
                 export get_input_buf_len() if it is larger",
                data.len(),
                self.input_bytes
            )));
        }
        let ptr = self
            .get_input_ptr
            .call(&mut self.store, ())
            .map_err(|e| trap("get_input_buf_ptr()", e))? as u32 as usize;
        ptr.checked_add(data.len())
            .and_then(|end| self.memory.data_mut(&mut self.store).get_mut(ptr..end))
            .ok_or_else(|| PluginError::Wasm("the input buffer is outside of the memory".into()))?
            .copy_from_slice(data);
        Ok(data.len() as i32)
    }

    fn generate<S: PluginSpec>(
        &mut self,
        context: &RawContext,
        specs: &SpecBuilder<S>,
    ) -> Result<S::Output> {
        // 24-byte repr(C) context, no serialization.
        let len = self.write_input(context.as_bytes())?;
        let output_len = self
            .generate
            .call(&mut self.store, len)
            .map_err(|e| trap("generate()", e))?;
        if output_len <= 0 {
            return Err(PluginError::InvalidResponse(format!(
                "generate() returned length {output_len}"
            )));
        }

        // The spec is decoded in place from guest memory.
        let ptr = self
            .get_output_ptr
            .call(&mut self.store, ())
            .map_err(|e| trap("get_output_buf_ptr()", e))? as u32 as usize;
        let output = ptr
            .checked_add(output_len as usize)
            .and_then(|end| self.memory.data(&self.store).get(ptr..end))
            .ok_or_else(|| {
                PluginError::InvalidResponse("the output is outside of the memory".into())
            })?;
        specs.decode(output)
    }

    fn on_response(&mut self, data: &[u8]) -> Result<()> {
        let Some(on_response) = self.on_response.clone() else {
            return Ok(());
        };
        let len = self.write_input(data)?;
        on_response
            .call(&mut self.store, len)
            .map_err(|e| trap("on_response()", e))?;
        Ok(())
    }

    fn update_targets(&mut self, data: &[u8]) -> Result<()> {
        let len = self.write_input(data)?;
        let rc = self
            .update_targets
            .call(&mut self.store, len)
            .map_err(|e| trap("update_targets()", e))?;
        if rc != 0 {
            return Err(PluginError::InvalidResponse(format!(
                "update_targets() returned error {rc}"
            )));
        }
        Ok(())
    }
}

/// The error for a failed call. The first line of a trap's own message is a
/// backtrace; the reason comes last.
fn trap(call: &str, e: Error) -> PluginError {
    PluginError::Wasm(format!("{call}: {}", e.root_cause()))
}

fn export<P: WasmParams>(
    instance: &Instance,
    store: &mut Store<GuestLimiter>,
    name: &str,
) -> Result<TypedFunc<P, i32>> {
    instance
        .get_typed_func(store, name)
        .map_err(|e| PluginError::Wasm(format!("missing {name}: {e}")))
}

/// Like [`export`], but the function may be absent. It must still have the
/// right type if it is there.
fn optional_export<P: WasmParams>(
    instance: &Instance,
    store: &mut Store<GuestLimiter>,
    name: &str,
) -> Result<Option<TypedFunc<P, i32>>> {
    match instance.get_export(&mut *store, name) {
        Some(_) => instance
            .get_typed_func(store, name)
            .map(Some)
            .map_err(|e| PluginError::Wasm(format!("{name}: {e}"))),
        None => Ok(None),
    }
}

/// Decides how much memory an instance gets.
struct GuestLimiter {
    memory_bytes: usize,
}

impl ResourceLimiter for GuestLimiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        // Failing the call instead of the allocation names the reason.
        if desired > self.memory_bytes {
            return Err(Error::msg(format!(
                "the memory limit of {} MiB is exceeded, see --plugin-memory",
                self.memory_bytes >> 20
            )));
        }
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= MAX_TABLE_ELEMENTS)
    }

    fn instances(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        4
    }

    fn memories(&self) -> usize {
        1
    }
}

/// How long to wait for another compilation in this process.
const COMPILE_WAIT: Duration = Duration::from_secs(20);

/// Allows one compilation at a time. A caller that has given up on one leaves
/// it running, and those must not pile up.
fn compile_turn(wait: Duration) -> Result<MutexGuard<'static, ()>> {
    static COMPILING: Mutex<()> = Mutex::new(());
    let deadline = Instant::now() + wait;
    loop {
        match COMPILING.try_lock() {
            Ok(turn) => return Ok(turn),
            // There is no state that a panic could have damaged.
            Err(TryLockError::Poisoned(turn)) => return Ok(turn.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                return Err(PluginError::Wasm(
                    "another module is still being compiled, try again later".into(),
                ));
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// Pre-compile a WASM module. Returns engine + module for creating per-core instances.
///
/// The Engine is thread-safe and holds JIT-compiled native code.
/// Call `WasmGenerator::new(&engine, &module, targets)` per core.
///
/// Refuses modules that would take very long to compile, and waits while
/// another one is being compiled.
pub fn compile_wasm_module(wasm_bytes: &[u8]) -> Result<(Engine, Module)> {
    let mut config = Config::new();
    config.cranelift_opt_level(OptLevel::Speed);
    config.epoch_interruption(true);
    // Shared memory is not covered by the limiter, and waiting on it cannot
    // be interrupted.
    config.wasm_threads(false);

    let engine = Engine::new(&config).map_err(|e| PluginError::Wasm(format!("engine: {e}")))?;
    let binary = wasm_bytes.starts_with(b"\0asm");
    let max = if binary {
        MAX_MODULE_BYTES
    } else {
        MAX_MODULE_TEXT_BYTES
    };
    if wasm_bytes.len() > max {
        return Err(PluginError::Wasm(format!(
            "the module is too large: {} bytes, at most {max} are supported",
            wasm_bytes.len()
        )));
    }
    let _turn = compile_turn(COMPILE_WAIT)?;
    // The text format becomes the binary one.
    let wasm_bytes =
        wat::parse_bytes(wasm_bytes).map_err(|e| PluginError::Wasm(format!("compile: {e}")))?;
    check_compile_cost(&wasm_bytes)?;
    let module = Module::new(&engine, &wasm_bytes)
        .map_err(|e| PluginError::Wasm(format!("compile: {e:#}")))?;

    Ok((engine, module))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Metrics can need more of a response than the plugin asked for.
    #[test]
    fn guests_only_get_what_they_asked_for() {
        let now = std::time::Instant::now();
        let result = netanvil_types::ExecutionResult {
            request_id: 1,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            timing: Default::default(),
            status: Some(200),
            bytes_sent: 0,
            bytes_received: 4,
            response_size: 4,
            error: None,
            response_headers: Some(vec![("a".into(), "b".into())]),
            response_body: Some(b"body"[..].into()),
        };
        let mut input = Vec::new();
        for headers in [HeaderForm::None, HeaderForm::List] {
            for body in [BodyForm::None, BodyForm::Bytes] {
                encode_response(&result, ResponseConfig { headers, body }, &mut input).unwrap();
                let (_, data) = input.split_at(40);
                let wants_headers = headers == HeaderForm::List;
                let wants_body = body == BodyForm::Bytes;
                if !wants_headers && !wants_body {
                    assert!(data.is_empty());
                    continue;
                }
                type Data = (Option<String>, Vec<(String, String)>, Option<Vec<u8>>);
                let (error, all, bytes): Data = postcard::from_bytes(data).unwrap();
                assert_eq!((error, all.len()), (None, usize::from(wants_headers)));
                assert_eq!(bytes.is_some(), wants_body);
            }
        }
    }

    #[test]
    fn one_module_is_compiled_at_a_time() {
        let turn = compile_turn(Duration::from_secs(60)).unwrap();
        let waiting = std::thread::spawn(|| compile_turn(Duration::from_millis(50)).map(drop));
        let error = waiting.join().unwrap().unwrap_err().to_string();
        assert!(error.contains("still being compiled"), "{error}");
        // compile_wasm_module() takes its turn, too.
        let compiling = std::thread::spawn(|| compile_wasm_module(b"(module)").map(drop));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!compiling.is_finished());
        drop(turn);
        compiling.join().unwrap().unwrap();
    }
}
