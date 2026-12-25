//! An isolate for a script that nobody has checked.
//!
//! Time: the watchdog terminates the execution, which scripts cannot catch.
//!
//! Memory: V8 ends the process when a heap is full. Shortly before, it asks
//! whether the limit can be raised. Agreeing and terminating the script turns
//! that into an error of one call. The isolate is then replaced. Array
//! buffers are outside of the heap and have an allocator with a limit.
//!
//! This is not enough for scripts from people who are not trusted. V8 relies
//! on a process per script for that. Built-in functions do not all look for an
//! interruption: `Array.prototype` methods, for example, accept any object
//! and believe the length it claims. And V8 still ends the process if a single
//! result exceeds its own maximum sizes. The limits stop mistakes, not
//! attacks. The runner therefore only accepts JavaScript when told to.
//!
//! Access: JavaScript itself has no files, network or processes, and nothing
//! of that kind is added.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::{Arc, Once};
use std::time::Duration;

use netanvil_plugin::error::{shorten, PluginError, Result};
use netanvil_plugin::Watch;
use netanvil_types::PluginLimits;

pub(crate) type Scope<'s, 'i> = v8::PinScope<'s, 'i>;

/// The part of the memory limit that array buffers can take.
pub(crate) const BUFFERS_IN_MEMORY: usize = 4;

fn initialize_v8() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

/// The functions of `prelude.js`, which call those of the script.
pub(crate) struct Functions {
    pub load: v8::Global<v8::Function>,
    pub generate: v8::Global<v8::Function>,
    pub on_response: v8::Global<v8::Function>,
    pub update_targets: v8::Global<v8::Function>,
    /// Makes a `Uint8Array` of a length for the body of the next result.
    pub new_bytes: v8::Global<v8::Function>,
    pub cache: Cache,
}

/// What reading a request needs from the isolate on every call.
pub(crate) struct Cache {
    /// The names of the fields, filled as they are first read. Making one anew
    /// takes a large part of the time that reading a field takes.
    pub names: RefCell<Vec<(&'static str, v8::Global<v8::String>)>>,
    /// `Object.prototype`
    pub object_prototype: v8::Global<v8::Value>,
}

/// An isolate with a script. It is only entered while it is in use, so that
/// a thread can have several of them.
pub(crate) struct Engine {
    // Handles have to be dropped before their isolate.
    context: v8::Global<v8::Context>,
    functions: Option<Functions>,
    watch: Watch,
    isolate: v8::OwnedIsolate,
    /// Used by a callback of the isolate.
    heap: Box<Heap>,
    limits: PluginLimits,
}

struct Heap {
    isolate: v8::IsolateHandle,
    exhausted: AtomicBool,
}

impl Engine {
    /// Create an isolate and run `script` and then `init` in it.
    pub(crate) fn load<R>(
        script: &str,
        limits: PluginLimits,
        init: impl FnOnce(&mut Scope, &Functions) -> Result<R>,
    ) -> Result<(Self, R)> {
        initialize_v8();
        let buffer_bytes = limits.memory_bytes() / BUFFERS_IN_MEMORY;
        let heap_bytes = limits.memory_bytes() - buffer_bytes;
        let params = v8::CreateParams::default()
            .heap_limits(0, heap_bytes)
            .array_buffer_allocator(limited_allocator(buffer_bytes))
            .allow_atomics_wait(false);
        let mut isolate = v8::Isolate::new(params);

        let handle = isolate.thread_safe_handle();
        let heap = Box::new(Heap {
            isolate: handle.clone(),
            exhausted: AtomicBool::new(false),
        });
        isolate.add_near_heap_limit_callback(heap_is_full, &*heap as *const Heap as *mut c_void);
        let context = {
            v8::scope!(let scope, &mut isolate);
            let context = v8::Context::new(scope, Default::default());
            v8::Global::new(scope, context)
        };
        // SAFETY: new isolates are entered. From here on it is entered by `run`
        // and by `drop`.
        unsafe { isolate.exit() };

        let mut engine = Self {
            context,
            functions: None,
            watch: Watch::new(move || {
                handle.terminate_execution();
            }),
            isolate,
            heap,
            limits,
        };
        let (functions, result) =
            engine.run("loading the plugin", limits.load_timeout, |scope, _| {
                let functions = run_prelude(scope)?;
                let source = string(scope, script)?;
                run_script(scope, source)?;
                let result = init(scope, &functions)?;
                Ok((functions, result))
            })?;
        engine.functions = Some(functions);
        Ok((engine, result))
    }

    /// Run script code within the time limit of a call. That includes
    /// reading the objects it returns, because their properties can be
    /// functions.
    pub(crate) fn call<R>(
        &mut self,
        name: &'static str,
        f: impl FnOnce(&mut Scope, &Functions) -> Result<R>,
    ) -> Result<R> {
        self.run(name, self.limits.call_timeout, |scope, functions| {
            f(scope, functions.expect("set after loading"))
        })
    }

    fn run<R>(
        &mut self,
        name: &'static str,
        limit: Duration,
        f: impl FnOnce(&mut Scope, Option<&Functions>) -> Result<R>,
    ) -> Result<R> {
        let isolate = &mut self.isolate;
        // SAFETY: exited below. If `f` panics, the isolate stays entered,
        // which does not matter to the others.
        unsafe { isolate.enter() };
        let call = || {
            v8::scope!(let scope, &mut *isolate);
            let context = v8::Local::new(scope, &self.context);
            let scope = &mut v8::ContextScope::new(scope, context);
            // V8 prints exceptions that nothing catches.
            v8::tc_scope!(let scope, scope);
            f(scope, self.functions.as_ref())
        };
        let handle = &self.heap.isolate;
        let result = self
            .watch
            .run(limit, call, || {
                handle.cancel_terminate_execution();
            })
            .unwrap_or(Err(PluginError::TimeLimit { call: name, limit }));
        // SAFETY: entered above.
        unsafe { self.isolate.exit() };

        if self.is_exhausted() {
            return Err(PluginError::V8(format!(
                "{name}: the memory limit of {} MiB is exceeded, see --plugin-memory",
                self.limits.memory_mb
            )));
        }
        result
    }

    /// The script needed more memory than it may use. The isolate cannot be
    /// used any more.
    pub(crate) fn is_exhausted(&self) -> bool {
        self.heap.exhausted.load(Relaxed)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: dropping the isolate exits it, after the handles are gone.
        unsafe { self.isolate.enter() };
    }
}

/// Called when garbage collection cannot make enough room. Returns the new
/// limit.
unsafe extern "C" fn heap_is_full(heap: *mut c_void, current: usize, _initial: usize) -> usize {
    // SAFETY: the engine owns both this and the isolate.
    let heap = unsafe { &*(heap as *const Heap) };
    heap.exhausted.store(true, Relaxed);
    heap.isolate.terminate_execution();
    // Enough for the largest object, because an allocation in progress is not
    // cancelled and must not fail.
    current + (2 << 30)
}

struct Buffers {
    used: AtomicUsize,
    limit: usize,
}

/// Allocates array buffers up to `limit` bytes.
fn limited_allocator(limit: usize) -> v8::UniqueRef<v8::Allocator> {
    /// V8 may allocate and free on different threads.
    unsafe extern "C" fn allocate(buffers: &Buffers, len: usize) -> *mut c_void {
        let reserve = |used: usize| used.checked_add(len).filter(|sum| *sum <= buffers.limit);
        if buffers
            .used
            .fetch_update(Relaxed, Relaxed, reserve)
            .is_err()
        {
            return std::ptr::null_mut();
        }
        let data = unsafe { std::alloc::alloc_zeroed(layout(len)) };
        if data.is_null() {
            buffers.used.fetch_sub(len, Relaxed);
        }
        data.cast()
    }

    unsafe extern "C" fn free(buffers: &Buffers, data: *mut c_void, len: usize) {
        unsafe { std::alloc::dealloc(data.cast(), layout(len)) };
        buffers.used.fetch_sub(len, Relaxed);
    }

    unsafe extern "C" fn drop(buffers: *const Buffers) {
        std::mem::drop(unsafe { Arc::from_raw(buffers) });
    }

    /// Valid for every length below the limit. Not empty, for `alloc`.
    fn layout(len: usize) -> std::alloc::Layout {
        std::alloc::Layout::from_size_align(len.max(1), 16).expect("a small length")
    }

    static FUNCTIONS: v8::RustAllocatorVtable<Buffers> = v8::RustAllocatorVtable {
        allocate,
        allocate_uninitialized: allocate,
        free,
        drop,
    };
    let buffers = Arc::new(Buffers {
        used: AtomicUsize::new(0),
        limit,
    });
    // SAFETY: the functions belong together, and `drop` takes the reference.
    unsafe { v8::new_rust_allocator(Arc::into_raw(buffers), &FUNCTIONS) }
}

fn run_prelude(scope: &mut Scope) -> Result<Functions> {
    let source = string(scope, include_str!("prelude.js"))?;
    let functions = run_script(scope, source)?;
    let functions = v8::Local::<v8::Array>::try_from(functions).expect("an array");
    let function = |i| {
        let function = functions.get_index(scope, i).expect("five elements");
        let function = v8::Local::<v8::Function>::try_from(function).expect("a function");
        v8::Global::new(scope, function)
    };
    let [load, generate, on_response, update_targets, new_bytes] = [0, 1, 2, 3, 4].map(function);
    let prototype = v8::Object::new(scope).get_prototype(scope);
    let cache = Cache {
        names: RefCell::default(),
        object_prototype: v8::Global::new(scope, prototype.expect("an object has one")),
    };
    Ok(Functions {
        load,
        generate,
        on_response,
        update_targets,
        new_bytes,
        cache,
    })
}

fn run_script<'s>(
    scope: &mut Scope<'s, '_>,
    source: v8::Local<'s, v8::String>,
) -> Result<v8::Local<'s, v8::Value>> {
    v8::tc_scope!(let scope, scope);
    let result = v8::Script::compile(scope, source, None).and_then(|script| script.run(scope));
    result.ok_or_else(|| {
        let message = scope.message().map(|m| m.get(scope));
        exception("script load", message, scope)
    })
}

/// Call a function of the prelude.
pub(crate) fn call<'s>(
    scope: &mut Scope<'s, '_>,
    function: &v8::Global<v8::Function>,
    args: &[v8::Local<'s, v8::Value>],
    name: &str,
) -> Result<v8::Local<'s, v8::Value>> {
    v8::tc_scope!(let scope, scope);
    let undefined = v8::undefined(scope).into();
    let function = v8::Local::new(scope, function);
    let result = function.call(scope, undefined, args);
    result.ok_or_else(|| {
        let message = scope.message().map(|m| m.get(scope));
        exception(name, message, scope)
    })
}

/// The error for an exception with the given message, if it has one.
fn exception(
    name: &str,
    message: Option<v8::Local<'_, v8::String>>,
    isolate: &v8::Isolate,
) -> PluginError {
    let message = match message {
        // Do not copy a string that will be cut anyway.
        Some(m) if m.length() < 100_000 => m.to_rust_string_lossy(isolate),
        _ => "failed".into(),
    };
    PluginError::V8(shorten(format_args!("{name}: {message}")))
}

pub(crate) fn string<'s>(scope: &Scope<'s, '_>, s: &str) -> Result<v8::Local<'s, v8::String>> {
    v8::String::new(scope, s).ok_or_else(|| PluginError::V8("a string is too long".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The interruption stays pending if it arrives while no script code runs.
    #[test]
    fn a_late_interruption_does_not_reach_the_next_call() {
        let limits = PluginLimits {
            call_timeout: Duration::from_millis(20),
            ..Default::default()
        };
        let script = "function generate() { return 1; }";
        let (mut engine, ()) = Engine::load(script, limits, |_, _| Ok(())).unwrap();
        for _ in 0..3 {
            let late = engine.call("late", |_, _| {
                std::thread::sleep(Duration::from_millis(200));
                Ok(())
            });
            assert!(matches!(late, Err(PluginError::TimeLimit { .. })));
            let next = engine.run("next", Duration::from_secs(60), |scope, _| {
                let source = string(scope, "for (let i = 0; i < 9; i++) {}")?;
                run_script(scope, source)?;
                Ok(())
            });
            next.unwrap();
        }
    }
}
