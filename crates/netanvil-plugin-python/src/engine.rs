//! An interpreter for each instance of a script.
//!
//! Python allows only one thread at a time to run in an interpreter. Every
//! instance therefore has an interpreter of its own, with its own lock, which
//! is possible since Python 3.12. They share no objects, so that all cores can
//! generate requests at once.
//!
//! Time: an exception is raised in the script from another thread, which has to
//! wait until the interpreter takes a break. It does that between its own
//! instructions, but not in functions written in C: a large power or a regular
//! expression that goes on for hours is not interrupted.
//!
//! Memory: see `memory`. Python turns an allocation that fails into an
//! exception of the script.
//!
//! Stack: until 3.13, Python only counts how deep functions in C call each other.
//! It allows more than fits on the stack of our threads, so scripts get a
//! larger one. Later versions look at the size of the stack, and must not find
//! themselves on another one.
//!
//! End: an interpreter gives its memory back only since Python 3.14. Older ones keep
//! the strings that are names in code, and with them 2 to 3 MiB. It would not be
//! safe to free that from here, as they can hand some objects to other interpreters.
//!
//! Access: everything that the user who runs the process may do. Scripts can
//! import the standard library and other modules, read files and start
//! programs. The limits stop mistakes, not attacks.

use std::cell::RefCell;
use std::ffi::{c_ulong, CStr};
use std::ptr::{null_mut, NonNull};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use netanvil_plugin::error::{shorten, PluginError, Result};
use netanvil_plugin::Watch;
use netanvil_types::text::printable;
use netanvil_types::PluginLimits;
use pyo3_ffi::*;

use crate::memory::{self, Account};
use crate::object::{Object, Python};

/// Shown in the messages of Python. The brackets keep it from looking for a
/// file of this name.
const FILE: &CStr = c"<plugin>";
const MODULE: &CStr = c"netanvil_plugin";

/// Start Python once for the whole process. It stays until the process ends.
fn start_python() -> Result<()> {
    static STARTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    STARTED
        // SAFETY: nothing else in this process uses Python.
        .get_or_init(|| unsafe { initialize() })
        .clone()
        .map_err(|e| PluginError::Init(format!("Python does not start: {e}")))
}

/// # Safety
/// To be called once.
unsafe fn initialize() -> std::result::Result<(), String> {
    fn check(status: PyStatus) -> std::result::Result<(), String> {
        // SAFETY: a status that Python has returned.
        if unsafe { PyStatus_Exception(status) } == 0 {
            return Ok(());
        }
        let message = NonNull::new(status.err_msg.cast_mut());
        // SAFETY: a constant of Python.
        let message = message.map(|m| unsafe { CStr::from_ptr(m.as_ptr()) }.to_string_lossy());
        Err(message.unwrap_or("unknown error".into()).into_owned())
    }

    // SAFETY: in the order that Python's documentation asks for. Both structures
    // are plain data, which the functions fill.
    unsafe {
        // Like `python3`, which finds the modules of the user with PYTHONPATH
        // or an active virtual environment. But the process is not its own.
        let mut before: PyPreConfig = std::mem::zeroed();
        PyPreConfig_InitPythonConfig(&mut before);
        before.parse_argv = 0;
        before.configure_locale = 0;
        before.coerce_c_locale = 0;
        before.utf8_mode = 1;
        check(Py_PreInitialize(&before))?;
        memory::install();

        let mut config: PyConfig = std::mem::zeroed();
        PyConfig_InitPythonConfig(&mut config);
        config.parse_argv = 0;
        config.install_signal_handlers = 0;
        config.configure_c_stdio = 0;
        // Nothing is imported from the directory the process happens to be in.
        config.safe_path = 1;
        let started = check(Py_InitializeFromConfig(&config));
        PyConfig_Clear(&mut config);
        started?;
        // The first interpreter is only there to make others.
        PyEval_SaveThread();
    }
    Ok(())
}

/// An interpreter. It is only entered while it is in use, so that a thread can
/// have several of them.
struct Interpreter {
    state: NonNull<PyThreadState>,
    account: Box<Account>,
    interruption: Arc<Interruption>,
}

impl Interpreter {
    fn new() -> Result<Self> {
        start_python()?;
        let account = Box::<Account>::default();
        let earlier = memory::charge(&*account);
        // SAFETY: Python has started.
        let state = unsafe { new_interpreter() };
        memory::charge(earlier);
        let state = state?;
        let interruption = Arc::new(Interruption {
            // SAFETY: the state is one of this thread.
            interpreter: unsafe { PyThreadState_GetInterpreter(state.as_ptr()) },
            thread: unsafe { PyThread_get_thread_ident() },
            exception: AtomicPtr::new(null_mut()),
            call: AtomicU64::new(0),
            raised: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            exists: Mutex::new(true),
        });
        Ok(Self {
            state,
            account,
            interruption,
        })
    }

    /// Run this interpreter on this thread until the result is dropped.
    fn enter(&self) -> Entered<'_> {
        let payer = memory::charge(&*self.account);
        // SAFETY: the state belongs to this thread, as `self` is not `Send`,
        // and no other interpreter is entered here.
        unsafe { PyEval_RestoreThread(self.state.as_ptr()) };
        Entered {
            _interpreter: self,
            payer,
        }
    }
}

impl Drop for Interpreter {
    fn drop(&mut self) {
        // An interruption can still be waiting for its turn. This waits for it,
        // and has to do so before this thread enters.
        *self.interruption.exists.lock().unwrap() = false;
        let payer = memory::charge(&*self.account);
        // SAFETY: as in `enter`. No objects are left that refer to it.
        unsafe {
            PyEval_RestoreThread(self.state.as_ptr());
            Py_EndInterpreter(self.state.as_ptr());
        }
        memory::charge(payer);
    }
}

struct Entered<'a> {
    _interpreter: &'a Interpreter,
    payer: *const Account,
}

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        // SAFETY: entered before.
        unsafe { PyEval_SaveThread() };
        memory::charge(self.payer);
    }
}

/// Make an interpreter with a lock of its own. This thread has not entered it
/// afterwards.
///
/// # Safety
/// Python has started, and this thread has not entered any interpreter.
unsafe fn new_interpreter() -> Result<NonNull<PyThreadState>> {
    let config = PyInterpreterConfig {
        use_main_obmalloc: 0,
        allow_fork: 0,
        allow_exec: 0,
        // They would take time from the thread that sends the requests, and
        // the interpreter could not end before they do.
        allow_threads: 0,
        allow_daemon_threads: 0,
        // Extension modules that are not made for this would share objects.
        check_multi_interp_extensions: 1,
        gil: PyInterpreterConfig_OWN_GIL,
    };
    unsafe {
        let first = PyThreadState_New(PyInterpreterState_Main());
        if first.is_null() {
            return Err(PluginError::Init("no memory for an interpreter".into()));
        }
        PyEval_RestoreThread(first);
        let mut state = null_mut();
        let status = Py_NewInterpreterFromConfig(&mut state, &config);
        if !state.is_null() {
            // Leaves the new one.
            PyEval_SaveThread();
            PyEval_RestoreThread(first);
        }
        PyThreadState_Clear(first);
        PyThreadState_DeleteCurrent();
        NonNull::new(state).ok_or_else(|| {
            let message = NonNull::new(status.err_msg.cast_mut());
            let message = message.map(|m| CStr::from_ptr(m.as_ptr()).to_string_lossy());
            PluginError::Init(format!(
                "no new Python interpreter: {}",
                message.unwrap_or("unknown error".into())
            ))
        })
    }
}

/// Raises an exception in a call that takes too long.
struct Interruption {
    interpreter: *mut PyInterpreterState,
    /// Python's number for the thread that runs the script.
    thread: c_ulong,
    /// A reference to `TimeLimitExceeded`, once it exists. [`Engine`] drops it.
    exception: AtomicPtr<PyObject>,
    /// The number of the call that runs, or 0. Only changes while the
    /// interpreter is entered, so that it stays the same for whoever enters it.
    call: AtomicU64,
    /// The exception was raised, but perhaps nobody has seen it yet.
    raised: AtomicBool,
    /// There is a thread for the next one.
    waiting: AtomicBool,
    /// Locked while a thread needs the interpreter.
    exists: Mutex<bool>,
}

// SAFETY: the pointers are only used by threads that have entered the
// interpreter, and while it exists.
unsafe impl Send for Interruption {}
unsafe impl Sync for Interruption {}

impl Interruption {
    /// Called by the watchdog, which has other plugins to look after. But the
    /// interpreter can keep others waiting for as long as it likes. So a thread
    /// of its own does that, which is rarely needed.
    fn request(self: &Arc<Self>) {
        let call = self.call.load(Acquire);
        if call == 0 || self.waiting.swap(true, AcqRel) {
            return;
        }
        let this = self.clone();
        let thread = std::thread::Builder::new()
            .name("netanvil-python-interrupt".into())
            .spawn(move || {
                this.raise_in(call);
                this.waiting.store(false, Release);
            });
        if thread.is_err() {
            // The next tick tries again.
            self.waiting.store(false, Release);
        }
    }

    fn raise_in(&self, call: u64) {
        let exists = self.exists.lock().unwrap();
        if !*exists {
            return;
        }
        // SAFETY: the interpreter exists as long as this has the lock.
        unsafe {
            let state = PyThreadState_New(self.interpreter);
            if state.is_null() {
                return;
            }
            // Waits until the script takes a break.
            PyEval_RestoreThread(state);
            let exception = self.exception.load(Acquire);
            if self.call.load(Acquire) == call && !exception.is_null() {
                self.raised.store(true, Relaxed);
                PyThreadState_SetAsyncExc(self.thread as _, exception);
            }
            PyThreadState_Clear(state);
            PyThreadState_DeleteCurrent();
        }
    }

    /// A call ends. The next one is not interrupted because of it.
    ///
    /// # Safety
    /// This thread has entered the interpreter.
    unsafe fn end_call(&self) {
        self.call.store(0, Release);
        if self.raised.swap(false, Relaxed) {
            unsafe { PyThreadState_SetAsyncExc(self.thread as _, null_mut()) };
        }
        unsafe { PyErr_Clear() };
    }
}

/// What the host knows of a script.
pub(crate) struct Script {
    /// The variables of its module, among them its functions.
    variables: Object,
    describe: Object,
    /// The types of what the functions get.
    pub context: Object,
    pub response: Object,
    /// The names of fields and functions, filled as they are first needed.
    names: RefCell<Vec<(&'static str, Object)>>,
}

impl Script {
    /// A function of the script, which can change while it runs.
    pub(crate) fn function(&self, py: Python, name: &'static str) -> Result<Option<Object>> {
        let function = py.get(&self.variables, &self.name(py, name)?)?;
        Ok(function.filter(Object::is_callable))
    }

    pub(crate) fn name(&self, py: Python, name: &'static str) -> Result<Object> {
        let mut names = self.names.borrow_mut();
        if let Some((_, known)) = names.iter().find(|(known, _)| *known == name) {
            return Ok(known.clone());
        }
        let object = py.name(name)?;
        names.push((name, object.clone()));
        Ok(object)
    }
}

/// An interpreter with a script.
pub(crate) struct Engine {
    /// `None` until it is loaded. Dropped before the interpreter.
    script: Option<Script>,
    watch: Watch,
    interpreter: Interpreter,
    calls: u64,
    limits: PluginLimits,
    is_exhausted: bool,
}

impl Engine {
    /// Make an interpreter and run `source` and then `init` in it.
    pub(crate) fn load<R: Send>(
        source: &str,
        limits: PluginLimits,
        init: impl FnOnce(Python, &Script) -> Result<R>,
    ) -> Result<(Self, R)> {
        let interpreter = Interpreter::new()?;
        let interruption = interpreter.interruption.clone();
        let mut engine = Self {
            script: None,
            watch: Watch::new(move || interruption.request()),
            interpreter,
            calls: 0,
            limits,
            is_exhausted: false,
        };
        let result = engine.run(LOADING, limits.load_timeout, |py, script, interruption| {
            let script = script.insert(load(py, source, interruption)?);
            let py = py.with_describe(&script.describe);
            let result = init(py, script)?;
            // Later searches for garbage do not look at what is there already.
            // With a large table of users, each would take a moment.
            py.run("import gc; gc.collect(); gc.freeze()", FILE, &py.dict()?)?;
            Ok(result)
        })?;
        Ok((engine, result))
    }

    /// Run script code within the limits of a call. That includes reading what
    /// it returns, as looking up a name can run code, too.
    ///
    /// The result is `Send`, and so has no objects: this thread has left the
    /// interpreter when the caller gets it.
    pub(crate) fn call<R: Send>(
        &mut self,
        name: &'static str,
        f: impl FnOnce(Python, &Script) -> Result<R>,
    ) -> Result<R> {
        self.run(name, self.limits.call_timeout, |py, script, _| {
            let script = script.as_ref().expect("set after loading");
            f(py.with_describe(&script.describe), script)
        })
    }

    fn run<R: Send>(
        &mut self,
        name: &'static str,
        limit: Duration,
        f: impl FnOnce(Python, &mut Option<Script>, &Interruption) -> Result<R>,
    ) -> Result<R> {
        self.calls += 1;
        let (call, script, memory) = (self.calls, &mut self.script, self.limits.memory_bytes());
        let Interpreter {
            account,
            interruption,
            ..
        } = &self.interpreter;
        let mut is_exhausted = false;
        let run = || {
            let _entered = self.interpreter.enter();
            interruption.call.store(call, Release);
            account.limit_to(memory);
            // SAFETY: entered above.
            let result = f(unsafe { Python::assume_running() }, script, interruption);
            account.lift_limit();
            let is_refused = result.is_err() && account.has_refused();
            if is_refused {
                // The script goes on if it has let go of most.
                unsafe { PyGC_Collect() };
                is_exhausted = account.held() > memory / 2;
            }
            // SAFETY: as above.
            unsafe { interruption.end_call() };
            match result {
                Err(_) if is_refused => Err(PluginError::Python(format!(
                    "{name}: the memory limit of {} MiB is exceeded, see --plugin-memory",
                    self.limits.memory_mb
                ))),
                result => result,
            }
        };
        let run = || self.watch.run(limit, run, || ());
        #[cfg(not(Py_3_14))]
        let result = netanvil_plugin::stack::with_large_stack(run)
            .map_err(|e| PluginError::Python(format!("{name}: no memory for a stack: {e}")))?;
        #[cfg(Py_3_14)]
        let result = run();
        self.is_exhausted = is_exhausted;
        result.unwrap_or(Err(PluginError::TimeLimit { call: name, limit }))
    }

    /// The script failed because it holds so much memory that it would fail
    /// again. It has to be loaded anew.
    pub(crate) fn is_exhausted(&self) -> bool {
        self.is_exhausted
    }
}

const LOADING: &str = "loading the plugin";

impl Drop for Engine {
    fn drop(&mut self) {
        let _entered = self.interpreter.enter();
        self.script = None;
        // SAFETY: entered above.
        let py = unsafe { Python::assume_running() };
        // What is frozen is not freed at the end. If this fails, it stays.
        let _ = py
            .dict()
            .and_then(|globals| py.run("import gc; gc.unfreeze()", FILE, &globals));
        let exception = &self.interpreter.interruption.exception;
        // SAFETY: a reference from `load`, or null.
        unsafe { Py_XDECREF(exception.swap(null_mut(), AcqRel)) };
    }
}

fn load(py: Python, source: &str, interruption: &Interruption) -> Result<Script> {
    let prelude = py.dict()?;
    let file = FILE.to_str().expect("ASCII");
    py.set(&prelude, &py.name("FILE")?, &py.string(file)?)?;
    py.set(&prelude, &py.name("log")?, &py.function(&LOG.0)?)?;
    py.run(include_str!("prelude.py"), c"<prelude>", &prelude)?;
    let prelude = |name| -> Result<Object> {
        let value = py.get(&prelude, &py.name(name)?)?;
        Ok(value.expect("defined in the prelude"))
    };

    let describe = prelude("describe")?;
    let py = py.with_describe(&describe);
    let exception = prelude("TimeLimitExceeded")?;
    // Until the interpreter ends.
    (interruption.exception).store(exception.into_ptr(), Release);
    let variables = py.import(source, FILE, MODULE)?;
    Ok(Script {
        variables,
        context: py.record_type(
            c"netanvil.Context",
            &[c"request_id", c"core_id", c"is_sampled", c"session_id"],
        )?,
        response: py.record_type(
            c"netanvil.Response",
            &[
                c"request_id",
                c"status",
                c"latency_ms",
                c"bytes_sent",
                c"response_size",
                c"error",
                c"headers",
                c"body",
            ],
        )?,
        names: RefCell::default(),
        describe: describe.clone(),
    })
}

struct Definition(PyMethodDef);

// SAFETY: it only refers to constants.
unsafe impl Sync for Definition {}

static LOG: Definition = Definition(PyMethodDef {
    ml_name: c"log".as_ptr(),
    ml_meth: PyMethodDefPointer { PyCFunction: log },
    ml_flags: METH_O,
    ml_doc: std::ptr::null(),
});

/// What the script prints, one line at a time. `None` after the last one.
unsafe extern "C" fn log(_: *mut PyObject, line: *mut PyObject) -> *mut PyObject {
    // SAFETY: Python calls this while the interpreter is entered, with an
    // object that it keeps until this returns.
    unsafe {
        let mut length = 0;
        if Py_IsNone(line) != 0 {
            tracing::warn!("further output of the plugin is suppressed");
            return Py_NewRef(Py_None());
        }
        let data = PyUnicode_AsUTF8AndSize(line, &mut length);
        if data.is_null() {
            return null_mut();
        }
        let line = std::slice::from_raw_parts(data.cast(), length as usize);
        let line = shorten(std::str::from_utf8_unchecked(line));
        tracing::info!(target: "netanvil_plugin", "{}", printable(&line));
        Py_NewRef(Py_None())
    }
}
