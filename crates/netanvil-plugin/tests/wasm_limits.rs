//! WASM plugins that misbehave, and what they can reach.

mod common;

use std::time::{Duration, Instant};

use netanvil_plugin::{compile_wasm_module, PluginError, PluginSetup, WasmGenerator};
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, PluginLimits, RequestContext, RequestGenerator,
    TimingBreakdown,
};

const LIMITS: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(300),
    call_timeout: Duration::from_millis(100),
    memory_mb: 16,
};

/// For tests of something else than time, which may run on a busy machine.
const PATIENT: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(60_000),
    call_timeout: Duration::from_millis(10_000),
    memory_mb: 16,
};

/// Generous, because other tests may keep the machine busy.
const SOON: Duration = Duration::from_secs(20);

fn context() -> RequestContext {
    let now = Instant::now();
    RequestContext {
        request_id: 0,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    }
}

fn response(body: usize) -> ExecutionResult {
    let now = Instant::now();
    ExecutionResult {
        request_id: 0,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        timing: TimingBreakdown::default(),
        status: Some(200),
        bytes_sent: 0,
        bytes_received: body as u64,
        response_size: body as u64,
        error: None,
        response_headers: None,
        response_body: Some(vec![7; body].into()),
    }
}

/// A module in text form. `parts` replace the defaults of the same name.
fn module(parts: &[(&str, &str)], extra: &str) -> String {
    let part = |name: &str, default: &'static str| {
        parts
            .iter()
            .find(|(n, _)| *n == name)
            .map_or(default, |(_, body)| body)
            .to_string()
    };
    // The request in postcard encoding: GET http://a/<calls>
    format!(
        r#"(module
            {imports}
            (memory (export "memory") {memory})
            (global $calls (mut i32) (i32.const 48))
            (data (i32.const 1024) "\03GET\0ahttp://a/?")
            {extra}
            (func (export "get_input_buf_ptr") (result i32) {input})
            (func (export "get_output_buf_ptr") (result i32) i32.const 1024)
            (func (export "init") (param i32) (result i32) {init})
            (func (export "update_targets") (param i32) (result i32) {update})
            (func (export "generate") (param i32) (result i32) {generate}))"#,
        imports = part("imports", ""),
        memory = part("memory", "2"),
        input = part("input", "i32.const 4096"),
        init = part("init", "i32.const 0"),
        update = part("update", "i32.const 0"),
        generate = part("generate", NEXT_URL),
    )
}

/// The last character of the URL counts the calls of this instance.
const NEXT_URL: &str = "(global.set $calls (i32.add (global.get $calls) (i32.const 1)))
    (i32.store8 (i32.const 1038) (global.get $calls))
    (i32.const 15)";

const LOOP: &str = "(loop $l (br $l)) unreachable";

type Generator = WasmGenerator<HttpRequestSpec>;

fn load(source: &str) -> Result<Generator, PluginError> {
    load_with(source, LIMITS)
}

fn load_with(source: &str, limits: PluginLimits) -> Result<Generator, PluginError> {
    common::cap_memory();
    let (engine, module) = compile_wasm_module(source.as_bytes())?;
    let setup = PluginSetup::new(&["http://target/".into()], ())?.with_limits(limits);
    WasmGenerator::with_setup(&engine, &module, setup)
}

#[track_caller]
fn load_error(source: &str) -> String {
    let start = Instant::now();
    let error = load(source).err().expect("must not load").to_string();
    assert!(start.elapsed() < SOON, "took {:?}", start.elapsed());
    error
}

fn url(generator: &mut Generator) -> Result<String, String> {
    let start = Instant::now();
    let result = generator.generate(&context());
    assert!(start.elapsed() < SOON, "took {:?}", start.elapsed());
    result.map(|spec| spec.url).map_err(|e| e.to_string())
}

#[test]
fn loading_has_a_time_limit() {
    let expected = "loading the plugin took longer than the limit of 300ms";
    assert_eq!(load_error(&module(&[("init", LOOP)], "")), expected);
    assert_eq!(load_error(&module(&[("input", LOOP)], "")), expected);
    let start = format!("(func $forever {LOOP}) (start $forever)");
    assert_eq!(load_error(&module(&[], &start)), expected);
}

/// `body` runs in the second call of each instance.
fn in_second_call(body: &str) -> String {
    let generate =
        format!("(if (i32.eq (global.get $calls) (i32.const 49)) (then {body})) {NEXT_URL}");
    module(&[("generate", &generate)], "")
}

#[test]
fn an_endless_generate_is_an_error_and_the_plugin_starts_afresh() {
    let mut generator = load(&in_second_call(LOOP)).unwrap();
    for _ in 0..3 {
        assert_eq!(url(&mut generator).unwrap(), "http://a/1");
        let error = url(&mut generator).unwrap_err();
        assert_eq!(error, "generate() took longer than the limit of 100ms");
    }
}

#[test]
fn a_trap_is_an_error_and_the_plugin_starts_afresh() {
    let mut generator = load(&in_second_call("unreachable")).unwrap();
    for _ in 0..3 {
        assert_eq!(url(&mut generator).unwrap(), "http://a/1");
        assert!(url(&mut generator).unwrap_err().contains("unreachable"));
    }
}

/// The watchdog interrupts all instances of a module. Only the one whose time
/// is up may notice.
#[test]
fn other_instances_are_not_disturbed() {
    let source = |generate: &str| module(&[("generate", generate)], "");
    let (engine, looping) = compile_wasm_module(source(LOOP).as_bytes()).unwrap();
    let count = "(local $i i32)
        (loop $l
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br_if $l (i32.lt_u (local.get $i) (i32.const 300000000))))";
    let counting = wasmtime::Module::new(&engine, source(&format!("{count} {NEXT_URL}"))).unwrap();
    let start = |module: &wasmtime::Module, call_timeout_ms| -> Generator {
        let limits = PluginLimits {
            call_timeout: Duration::from_millis(call_timeout_ms),
            ..LIMITS
        };
        let setup = PluginSetup::new(&[], ()).unwrap().with_limits(limits);
        WasmGenerator::with_setup(&engine, module, setup).unwrap()
    };

    std::thread::scope(|scope| {
        let looping = scope.spawn(|| {
            let mut generator = start(&looping, 100);
            for _ in 0..5 {
                assert!(url(&mut generator).is_err());
            }
        });
        let mut generator = start(&counting, 60_000);
        for i in 1..=9 {
            assert_eq!(url(&mut generator).unwrap(), format!("http://a/{i}"));
            if looping.is_finished() {
                break;
            }
        }
    });
}

#[test]
fn memory_is_limited() {
    // 256 pages are 16 MiB.
    assert!(load(&module(&[("memory", "256")], "")).is_ok());
    assert!(load_error(&module(&[("memory", "257")], "")).contains("memory limit"));

    let grow = format!("(drop (memory.grow (i32.const 100))) {NEXT_URL}");
    let mut generator = load(&module(&[("generate", &grow)], "")).unwrap();
    assert_eq!(url(&mut generator).unwrap(), "http://a/1");
    assert_eq!(url(&mut generator).unwrap(), "http://a/2");
    assert!(url(&mut generator).unwrap_err().contains("memory limit"));
    assert_eq!(url(&mut generator).unwrap(), "http://a/1");

    assert!(load(&module(&[], "(table 2000000 funcref)")).is_err());
    assert!(load(&module(&[], "(memory 1)")).is_err());
}

#[test]
fn endless_recursion_is_an_error() {
    let recurse = "(func $f (param i32) (result i32)
        (i32.add (call $f (local.get 0)) (i32.const 1)))";
    let source = module(&[("generate", "(call $f (i32.const 1))")], recurse);
    let error = url(&mut load_with(&source, PATIENT).unwrap()).unwrap_err();
    assert!(error.contains("stack"), "{error}");
}

/// Responses are delivered in a row before the next request is generated.
#[test]
fn a_failed_callback_is_reported_once_by_the_next_generate() {
    let on_response = format!(r#"(func (export "on_response") (param i32) (result i32) {LOOP})"#);
    let mut generator = load(&module(&[], &on_response)).unwrap();
    assert!(generator.wants_responses());
    let start = Instant::now();
    for _ in 0..1000 {
        generator.on_response(&response(1));
    }
    assert!(start.elapsed() < SOON, "every response took the full time");
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("on_response() took longer"), "{error}");
    assert_eq!(url(&mut generator).unwrap(), "http://a/1");

    let mut generator = load(&module(&[("update", LOOP)], "")).unwrap();
    assert!(generator.target_changes().check().is_ok());
    generator.update_targets(vec!["http://new/".to_string()].into());
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("update_targets() took longer"), "{error}");
    assert_eq!(url(&mut generator).unwrap(), "http://a/1");

    let mut generator = load(&module(&[("update", "i32.const 3")], "")).unwrap();
    generator.update_targets(vec!["http://new/".to_string()].into());
    let error = url(&mut generator).unwrap_err();
    assert!(
        error.contains("update_targets() returned error 3"),
        "{error}"
    );
}

#[test]
fn input_stays_inside_the_buffer_of_the_guest() {
    // on_response() traps if the byte behind the default buffer has changed.
    let source = |size: &str| {
        let extra = format!(
            r#"{size}
            (func (export "response_config") (result i32) i32.const 2)
            (func (export "on_response") (param i32) (result i32)
                (if (i32.load8_u (i32.const 69632)) (then unreachable))
                i32.const 0)"#
        );
        module(&[], &extra)
    };
    // 40 fixed bytes and a few for the encoding.
    let mut generator = load(&source("")).unwrap();
    generator.on_response(&response(65536 - 50));
    assert_eq!(url(&mut generator).unwrap(), "http://a/1");
    generator.on_response(&response(65536));
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("buffer of 65536 bytes"), "{error}");
    assert_eq!(url(&mut generator).unwrap(), "http://a/2");

    let size = |bytes: i32| {
        format!(r#"(func (export "get_input_buf_len") (result i32) i32.const {bytes})"#)
    };
    let mut generator = load(&source(&size(200))).unwrap();
    generator.on_response(&response(100));
    assert!(url(&mut generator).is_ok());
    generator.on_response(&response(200));
    assert!(url(&mut generator)
        .unwrap_err()
        .contains("buffer of 200 bytes"));

    assert!(load_error(&module(&[], &size(5))).contains("buffer of 5 bytes"));
    assert!(load_error(&module(&[("input", "i32.const -8")], "")).contains("outside"));
}

/// Calls one WASI function. The end of the URL is the character '0' plus the
/// error number.
fn wasi(import: &str, call: &str) -> Result<String, String> {
    let import = format!(r#"(import "wasi_snapshot_preview1" {import})"#);
    let generate =
        format!("(i32.store8 (i32.const 1038) (i32.add (i32.const 48) {call})) (i32.const 15)");
    let source = module(&[("imports", &import), ("generate", &generate)], "");
    url(&mut load(&source).unwrap()).map(|url| url["http://a/".len()..].to_string())
}

#[test]
fn wasi_has_no_files_and_never_waits() {
    const DONE: &str = "0";
    const BAD_FILE: &str = "8";
    const FAULT: &str = "E"; // 21
    const NOT_SUPPORTED: &str = "d"; // 52

    let open = wasi(
        r#""path_open" (func $f (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32))"#,
        "(call $f (i32.const 3) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)
            (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 0))",
    );
    assert_eq!(open.unwrap(), NOT_SUPPORTED);
    let poll = wasi(
        r#""poll_oneoff" (func $f (param i32 i32 i32 i32) (result i32))"#,
        "(call $f (i32.const 0) (i32.const 64) (i32.const 1) (i32.const 128))",
    );
    assert_eq!(poll.unwrap(), NOT_SUPPORTED);
    let prestat = wasi(
        r#""fd_prestat_get" (func $f (param i32 i32) (result i32))"#,
        "(call $f (i32.const 3) (i32.const 0))",
    );
    assert_eq!(prestat.unwrap(), BAD_FILE);

    let random = |len| {
        wasi(
            r#""random_get" (func $f (param i32 i32) (result i32))"#,
            &format!("(call $f (i32.const 8192) (i32.const {len}))"),
        )
        .unwrap()
    };
    assert_eq!(random(1000), DONE);
    assert_eq!(random(-1), FAULT);

    let print = |file, count| {
        wasi(
            r#""fd_write" (func $f (param i32 i32 i32 i32) (result i32))"#,
            &format!(
                "(call $f (i32.const {file}) (i32.const 0) (i32.const {count}) (i32.const 64))"
            ),
        )
        .unwrap()
    };
    assert_eq!(print(1, 1), DONE);
    assert_eq!(print(1, -1), FAULT);
    assert_eq!(print(3, 1), BAD_FILE);

    let exit = wasi(
        r#""proc_exit" (func $f (param i32))"#,
        "(block (result i32) (call $f (i32.const 3)) i32.const 0)",
    );
    assert!(exit.unwrap_err().contains("exited with code 3"));

    let unknown = r#"(import "env" "system" (func (param i32) (result i32)))"#;
    assert!(load_error(&module(&[("imports", unknown)], "")).contains("env::system"));
}

#[test]
fn threads_are_not_available() {
    let shared = module(&[("memory", "1 1 shared")], "");
    assert!(compile_wasm_module(shared.as_bytes()).is_err());
}

/// Each of these would take the compiler many seconds or gigabytes.
#[test]
fn modules_that_take_long_to_compile_are_refused() {
    let function = |body: &str| format!("(module (func (local i32) {body}))");
    let values = "i32 ".repeat(900);
    let modules = [
        ("functions", format!("(module {})", "(func)".repeat(30_000))),
        (
            "calls with many arguments",
            format!(
                "(module (func (param {}) unreachable) (func unreachable {}))",
                "i32 ".repeat(40),
                "(call 0)".repeat(40_000)
            ),
        ),
        (
            "loops",
            function(&"(loop (br_if 0 (local.get 0)))".repeat(5_000)),
        ),
        (
            "nested loops",
            function(&format!(
                "{}{}",
                "loop ".repeat(5_000),
                "end ".repeat(5_000)
            )),
        ),
        (
            "blocks with many variables",
            format!(
                "(module (func (local {}) {}))",
                "i32 ".repeat(20_000),
                "(block (br 0))".repeat(5_000)
            ),
        ),
        (
            "blocks with many operands",
            function(&format!(
                "{}{}{}",
                "local.get 0 ".repeat(10_000),
                "(block (br 0))".repeat(5_000),
                "drop ".repeat(10_000)
            )),
        ),
        (
            "large signatures",
            format!(
                "(module {})",
                format!("(func (param {values}) (result {values}) unreachable)").repeat(100)
            ),
        ),
        (
            "large jump tables",
            format!(
                "(module (func (local {}) {}))",
                "i32 ".repeat(100),
                format!("(br_table {} (i32.const 0))", "0 ".repeat(9_000)).repeat(100)
            ),
        ),
    ];
    for (name, source) in modules {
        let error = compile_wasm_module(source.as_bytes()).err();
        let error = error
            .unwrap_or_else(|| panic!("{name}: accepted"))
            .to_string();
        assert!(
            error.contains("too large or too complex"),
            "{name}: {error}"
        );
    }

    // One function with 900,000 calls, in the binary format: the text would be
    // too long.
    let mut calls = b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x0a".to_vec();
    let size = |n: usize| [n as u8 | 128, (n >> 7) as u8 | 128, (n >> 14) as u8];
    let body = [&[0][..], &[0x10, 0].repeat(900_000), &[0x0b]].concat();
    calls.extend(size(body.len() + 4));
    calls.push(1);
    calls.extend(size(body.len()));
    calls.extend(body);
    let error = compile_wasm_module(&calls).err().unwrap().to_string();
    assert!(error.contains("too large or too complex"), "{error}");

    let text = format!("(module){}", " ".repeat(3 << 20));
    let binary = [&b"\0asm\x01\0\0\0"[..], &vec![0; 17 << 20]].concat();
    for source in [text.into_bytes(), binary] {
        let error = compile_wasm_module(&source).err().unwrap().to_string();
        assert!(error.contains("the module is too large"), "{error}");
    }
}

#[test]
fn large_modules_of_ordinary_code_compile() {
    let functions = "(func (param i32 i32) (result i32) (local i32 i32)
        (block (loop
            (br_if 1 (i32.eqz (local.get 0)))
            (local.set 0 (i32.sub (local.get 0) (i32.const 1)))
            (local.set 2 (i32.add (local.get 2) (i32.load (local.get 1))))
            (br 0)))
        (local.get 2))"
        .repeat(3_000);
    compile_wasm_module(format!("(module (memory 1) {functions})").as_bytes()).unwrap();
}

/// The guests in the repository are built for WASI and work without it.
#[test]
fn compiled_guests_run() {
    for guest in [
        &include_bytes!("../testdata/netanvil_guest_wasm.wasm")[..],
        &include_bytes!("../testdata/netanvil_guest_wasm_response.wasm")[..],
    ] {
        let (engine, module) = compile_wasm_module(guest).unwrap();
        let targets = ["http://target".to_string()];
        let mut generator: Generator = WasmGenerator::new(&engine, &module, &targets).unwrap();
        generator.on_response(&response(10));
        assert!(url(&mut generator).unwrap().starts_with("http://target"));
        generator.update_targets(vec!["http://new".to_string()].into());
        assert!(url(&mut generator).unwrap().starts_with("http://new"));
    }
}
