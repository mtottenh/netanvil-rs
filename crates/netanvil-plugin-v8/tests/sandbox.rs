//! Scripts that misbehave, and what they can reach.

#[path = "../../netanvil-plugin/tests/common/mod.rs"]
mod common;

use std::time::{Duration, Instant};

use netanvil_plugin::{PluginError, PluginSetup};
use netanvil_plugin_v8::V8Generator;
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, PluginLimits, RequestContext, RequestGenerator,
    TimingBreakdown,
};

const LIMITS: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(1000),
    call_timeout: Duration::from_millis(100),
    memory_mb: 32,
};

/// For tests of something else than time, which may run on a busy machine.
const PATIENT: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(60_000),
    call_timeout: Duration::from_millis(10_000),
    memory_mb: 64,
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

fn response() -> ExecutionResult {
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
        bytes_received: 2,
        response_size: 2,
        error: None,
        response_headers: Some(vec![("a".into(), "b".into())]),
        response_body: Some(b"ok"[..].into()),
    }
}

type Generator = V8Generator<HttpRequestSpec>;

fn load_with(script: &str, limits: PluginLimits) -> Result<Generator, PluginError> {
    common::cap_memory();
    let setup = PluginSetup::new(&["http://target/".into()], ())?.with_limits(limits);
    V8Generator::with_setup(script, setup)
}

fn load(script: &str) -> Result<Generator, PluginError> {
    load_with(script, LIMITS)
}

#[track_caller]
fn load_error(script: &str) -> String {
    let start = Instant::now();
    let error = load(script).err().expect("must not load").to_string();
    assert!(start.elapsed() < SOON, "took {:?}", start.elapsed());
    error
}

fn url(generator: &mut Generator) -> Result<String, String> {
    let start = Instant::now();
    let result = generator.generate(&context());
    assert!(start.elapsed() < SOON, "took {:?}", start.elapsed());
    // Scripts pass other values in it, behind this.
    result
        .map(|spec| match spec.url.strip_prefix("http://t/") {
            Some(value) => value.to_string(),
            None => spec.url,
        })
        .map_err(|e| e.to_string())
}

/// The value of an expression as a string.
#[track_caller]
fn eval(expression: &str) -> String {
    let script =
        format!("function generate() {{ return {{ method: 'GET', url: 'http://t/' + String({expression}) }}; }}");
    url(&mut load_with(&script, PATIENT).unwrap()).unwrap_or_else(|e| panic!("{expression}: {e}"))
}

/// Ways to spend time, as statements. V8 does not interrupt every built-in
/// function, see `engine`.
const ENDLESS: &[(&str, &str)] = &[
    ("loop", "while (true) {}"),
    ("optimized loop", "let x = 0; while (true) x = (x + 1) ^ 3;"),
    (
        "caught",
        "while (true) { try { while (true) {} } catch (e) {} finally { continue; } }",
    ),
    (
        "microtask",
        "(function again() { Promise.resolve().then(again); })()",
    ),
    (
        "generator",
        "function* g() { while (true) yield 1; } for (const _ of g());",
    ),
    ("regular expression", "/^(a*)*b$/.test('a'.repeat(100))"),
    ("replace", "'a'.repeat(100).replace(/^(a*)*b$/, '')"),
    ("sort", "[3, 2, 1].sort(() => { while (true) {} })"),
    ("getter", "({ get x() { while (true) {} } }).x"),
    ("proxy", "new Proxy({}, { get() { while (true) {} } }).x"),
    (
        "string conversion",
        "String({ toString() { while (true) {} } })",
    ),
    (
        "join of a sparse array",
        "while (true) new Array(2 ** 32 - 1).join('')",
    ),
    (
        "search of a sparse array",
        "while (true) new Array(2 ** 32 - 1).includes(1)",
    ),
    ("big number", "let x = 3n; while (true) x = x * x"),
    (
        "big number in digits",
        "while (true) (1n << 8000000n).toString()",
    ),
    (
        "JSON",
        "const a = Array(1e6).fill(1); while (true) JSON.stringify(a)",
    ),
    (
        "string search",
        "const s = 'a'.repeat(1e6); while (true) s.indexOf('a'.repeat(5e5) + 'b')",
    ),
    ("eval", "while (true) eval('1')"),
    (
        "spread",
        "const o = { *[Symbol.iterator]() { while (true) yield; } }; new Set(o)",
    ),
    ("from", "Array.from({ length: 2 ** 32 - 1 }, () => 1)"),
];

/// Long lists run out of memory before the time is up.
fn is_limit_error(error: &str) -> bool {
    error.contains("took longer than the limit") || error.contains("memory limit")
}

#[test]
fn an_endless_generate_is_an_error_and_the_plugin_stays_usable() {
    for (name, body) in ENDLESS {
        // Shows the culprit with --nocapture after a crash.
        println!("{name}");
        let script = format!(
            "let calls = 0;
            function misbehave() {{ {body} }}
            function generate(ctx) {{
                calls++;
                if (calls % 2 == 0) misbehave();
                return {{ method: 'GET', url: 'http://a/' + calls % 2 }};
            }}"
        );
        let mut generator = load(&script).unwrap_or_else(|e| panic!("{name}: {e}"));
        for _ in 0..3 {
            // The microtasks of the failed call are still there.
            if *name != "microtask" {
                assert_eq!(url(&mut generator).as_deref(), Ok("http://a/1"), "{name}");
            }
            let start = Instant::now();
            let error = loop {
                match url(&mut generator) {
                    Ok(_) if *name == "microtask" => continue,
                    result => break result.expect_err(name),
                }
            };
            assert!(is_limit_error(&error), "{name}: {error}");
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "{name}: {:?}",
                start.elapsed()
            );
        }
    }
}

#[test]
fn loading_has_a_time_limit() {
    let expected = "loading the plugin took longer than the limit of 1s";
    assert_eq!(load_error("while (true) {}"), expected);
    let generate = "function generate() {}";
    for function in ["init", "on_response() {} function response_config"] {
        let script = format!("{generate} function {function}() {{ while (true) {{}} }}");
        assert_eq!(load_error(&script), expected, "{function}");
    }
}

/// The host reads the returned object, and reading can run the script's code.
#[test]
fn reading_the_result_is_part_of_the_call() {
    for result in [
        "{ get method() { while (true) {} } }",
        "{ method: 'GET', url: 'http://a/', headers: new Proxy([], { get() { while (true) {} } }) }",
        "{ method: 'GET', url: 'http://a/', get body() { while (true) {} } }",
        "new Proxy({}, { get() { while (true) {} } })",
    ] {
        let script = format!("function generate() {{ return {result}; }}");
        assert!(url(&mut load(&script).unwrap()).is_err(), "{result}");
    }
    let throws =
        "function generate() { return { method: 'GET', url: 'http://a/', get body() { throw 1; } }; }";
    assert!(url(&mut load(throws).unwrap())
        .unwrap_err()
        .contains("body"));
}

#[test]
fn a_failed_callback_is_reported_once_by_the_next_generate() {
    let generate = "function generate() { return { method: 'GET', url: 'http://a/' }; } ";
    let on_response = |body: &str| format!("{generate} function on_response(r) {{ {body} }}");

    let mut generator = load(&on_response("while (true) {}")).unwrap();
    let start = Instant::now();
    for _ in 0..1000 {
        generator.on_response(&response());
    }
    assert!(start.elapsed() < SOON, "every response took the full time");
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("on_response() took longer"), "{error}");
    assert_eq!(url(&mut generator).unwrap(), "http://a/");

    let mut generator = load(&on_response("throw new Error('unhappy')")).unwrap();
    generator.on_response(&response());
    assert!(url(&mut generator).unwrap_err().contains("unhappy"));
    assert!(url(&mut generator).is_ok());

    let script = format!("{generate} function update_targets() {{ while (true) {{}} }}");
    let mut generator = load(&script).unwrap();
    generator.update_targets(vec!["http://new/".to_string()].into());
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("update_targets() took longer"), "{error}");
    assert!(url(&mut generator).is_ok());
}

/// V8 ends the process if an allocation finally fails, so all of this has to
/// be noticed before. That is not possible for a single operation that needs
/// more than V8 supports at all, see `engine`.
#[test]
fn memory_is_limited() {
    for hoard in [
        "const a = []; while (true) a.push({})",
        "const a = []; while (true) try { while (true) a.push({}) } catch (e) {}",
        "let s = 'x'; const a = []; while (true) { s += s; a.push(s.split('')) }",
        "const a = []; while (true) a.push('x'.repeat(1e7) + a.length)",
        "const a = []; while (true) a.push(new Array(1e6).fill(1))",
        "new Array(1e7).fill(1.5)",
        "const m = new Map(); for (let i = 0; ; i++) m.set(i, {})",
        "[...Array(1e8).keys()]",
        "const a = []; while (true) a.push('ab'.repeat(5e5).split(''))",
        "JSON.stringify(Array(1e7).fill('x'))",
        "const a = []; while (true) a.push(eval('(function() { return ' + a.length + '})'))",
        "const a = []; while (true) a.push(BigInt.asUintN(1e6, -1n))",
        "const a = []; while (true) a.push(new Uint8Array(1e6))",
        "new Uint8Array(1e8)",
        "new Float64Array(new ArrayBuffer(1e8))",
        "new ArrayBuffer(8, { maxByteLength: 1e9 }).resize(1e9)",
        "class A extends ArrayBuffer {}; new A(8, { maxByteLength: 1e9 }).resize(1e9)",
        "new (new Uint8Array(8).buffer.constructor)(8, { maxByteLength: 1e9 }).resize(1e9)",
        "const a = []; while (true) a.push(new Uint8Array(1e6).buffer.transfer(2e6))",
        "const a = []; while (true) a.push(/x/[Symbol.split]('x'.repeat(1e5)))",
    ] {
        println!("{hoard}");
        let script = format!(
            "let calls = 0;
            function hoard() {{ {hoard} }}
            function generate() {{
                calls++;
                if (calls % 2 == 0) hoard();
                return {{ method: 'GET', url: 'http://a/' + calls % 2 }};
            }}"
        );
        let mut generator = load_with(
            &script,
            PluginLimits {
                memory_mb: 32,
                ..PATIENT
            },
        )
        .unwrap();
        for _ in 0..3 {
            assert_eq!(url(&mut generator).as_deref(), Ok("http://a/1"), "{hoard}");
            let error = url(&mut generator).expect_err(hoard);
            assert!(!error.contains("took longer"), "{hoard}: {error}");
        }
    }
    assert!(load_error("const a = []; while (true) a.push({})").contains("memory limit"));
}

#[test]
fn a_plugin_that_ran_out_of_memory_starts_afresh() {
    let script = "
        let hoard = [], target;
        function init(targets) { target = targets[0]; }
        function generate() {
            while (hoard.length > 0) hoard.push({});
            hoard.push(1);
            return { method: 'GET', url: target };
        }";
    let mut generator = load_with(script, PATIENT).unwrap();
    generator.update_targets(vec!["http://new/".to_string()].into());
    assert_eq!(url(&mut generator).unwrap(), "http://target/");
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("see --plugin-memory"), "{error}");
    // init() gets the current targets.
    assert_eq!(url(&mut generator).unwrap(), "http://new/");
}

#[test]
fn requests_have_a_size_limit() {
    for pair in ["[s, s]", "['', '']"] {
        let script = format!(
            "const s = 'x'.repeat(100000);
            const headers = Array(500000).fill({pair});
            function generate() {{
                return {{ method: 'GET', url: 'http://a/', headers }};
            }}"
        );
        let mut generator = load_with(&script, PATIENT).unwrap();
        let error = url(&mut generator).unwrap_err();
        assert!(error.contains("too large"), "{error}");
    }
}

#[test]
fn endless_recursion_is_an_error() {
    for recursion in [
        "function f() { return 1 + f(); } f()",
        "const f = () => [1].map(f); f()",
        "const o = { toString() { return String(o); } }; String(o)",
        "const f = () => 'x'.replace('x', f); f()",
        "const p = new Proxy({}, { get(t, k) { return p[k]; } }); p.x",
        "let a = []; for (let i = 0; i < 1e5; i++) a = [a]; JSON.stringify(a)",
        "new Function('('.repeat(1e6))",
        "new RegExp('('.repeat(1e6))",
        "eval('['.repeat(1e6))",
    ] {
        println!("{recursion}");
        let script = format!("function generate() {{ {recursion} }}");
        assert!(url(&mut load(&script).unwrap()).is_err(), "{recursion}");
    }
}

#[test]
fn scripts_reach_nothing_outside_of_their_isolate() {
    for name in [
        "WebAssembly",
        "SharedArrayBuffer",
        "Atomics",
        "require",
        "process",
        "Deno",
        "fetch",
        "setTimeout",
        "XMLHttpRequest",
        "Worker",
        "load",
        "read",
        "print",
        "os",
        "d8",
        "gc",
    ] {
        assert_eq!(eval(&format!("typeof {name}")), "undefined", "{name}");
    }
    let import = "function generate() { return import('fs').then(() => 1); }";
    assert!(url(&mut load(import).unwrap()).is_err());

    // New globals have to be looked at first.
    let names = eval("Object.getOwnPropertyNames(globalThis).sort().join(' ')");
    let expected = "AggregateError Array ArrayBuffer AsyncDisposableStack BigInt BigInt64Array \
        BigUint64Array Boolean DataView Date DisposableStack Error EvalError \
        FinalizationRegistry Float16Array Float32Array Float64Array Function Infinity \
        Int16Array Int32Array Int8Array Intl Iterator JSON Map Math NaN Number Object Promise \
        Proxy RangeError ReferenceError Reflect RegExp Set String SuppressedError Symbol \
        SyntaxError Temporal TypeError URIError Uint16Array Uint32Array Uint8Array \
        Uint8ClampedArray WeakMap WeakRef WeakSet console decodeURI decodeURIComponent \
        encodeURI encodeURIComponent escape eval generate globalThis isFinite isNaN parseFloat \
        parseInt undefined unescape";
    assert_eq!(names, expected);
}

#[test]
fn array_buffers_keep_their_meaning() {
    for (expression, expected) in [
        ("new ArrayBuffer(5).byteLength", "5"),
        ("new ArrayBuffer(5) instanceof ArrayBuffer", "true"),
        ("new Uint8Array(3).buffer instanceof ArrayBuffer", "true"),
        ("new ArrayBuffer(8).slice(2).byteLength", "6"),
        ("ArrayBuffer.isView(new Uint8Array(1))", "true"),
        (
            "new (class A extends ArrayBuffer {})(4).constructor.name",
            "A",
        ),
        ("new Uint8Array([1, 2, 3]).join()", "1,2,3"),
    ] {
        assert_eq!(eval(expression), expected, "{expression}");
    }
}

#[test]
fn every_instance_has_its_own_random_numbers() {
    assert_ne!(eval("Math.random()"), eval("Math.random()"));
}

/// Several instances on one thread, dropped in the order of their creation.
#[test]
fn instances_are_independent() {
    let script = |name: &str| {
        format!(
            "let n = 0; function generate() {{ return {{ method: 'GET', url: 'http://t/{name}' + n++ }}; }}"
        )
    };
    let mut a = load_with(&script("a"), PATIENT).unwrap();
    let mut b = load_with(&script("b"), PATIENT).unwrap();
    assert_eq!(url(&mut a).unwrap(), "a0");
    assert_eq!(url(&mut b).unwrap(), "b0");
    assert_eq!(url(&mut a).unwrap(), "a1");
    drop(a);
    assert_eq!(url(&mut b).unwrap(), "b1");
}

#[test]
fn errors_say_what_the_script_said() {
    let script = "function generate() { throw new TypeError('wrong ' + 'thing'); }";
    let error = url(&mut load(script).unwrap()).unwrap_err();
    assert!(error.contains("TypeError: wrong thing"), "{error}");
    assert!(load_error("function (").contains("SyntaxError"));
    assert!(load_error("const x = 1;").contains("must define generate"));

    let long = "function generate() { throw new Error('x'.repeat(1e6)); }";
    assert!(url(&mut load(long).unwrap()).unwrap_err().len() < 2000);
}

#[test]
fn responses_arrive_as_the_script_asked() {
    let script = "
        let seen = '';
        function response_config() { return { headers: true, body: true }; }
        function on_response(r) {
            seen = '' + r.status + r.headers.a + r.body + r.response_size + r.error;
        }
        const generate = () => ({ method: 'GET', url: 'http://t/' + seen });";
    let mut generator = load(script).unwrap();
    generator.on_response(&response());
    assert_eq!(url(&mut generator).unwrap(), "200bok2null");
    generator.on_response(&ExecutionResult {
        response_headers: None,
        response_body: None,
        ..response()
    });
    assert_eq!(url(&mut generator).unwrap(), "200undefinednull2null");

    assert!(load_error(
        "function generate() {} function on_response() {}
        function response_config() { return { body: 'yes' }; }"
    )
    .contains("'body' must be a boolean or \"bytes\""));
}

#[test]
fn bodies_can_be_bytes() {
    let generator = |form: &str| {
        let script = format!(
            "let seen = '';
            function response_config() {{ return {{ body: {form} }}; }}
            function on_response(r) {{
                seen = (r.body instanceof Uint8Array) + Array.from(r.body).join();
            }}
            const generate = () => ({{ method: 'GET', url: 'http://t/' + seen }});"
        );
        let generator = load(&script).unwrap();
        assert_eq!(generator.wants_response_bodies(), form != "false");
        generator
    };
    let response = ExecutionResult {
        response_body: Some(b"a\xff\0"[..].into()),
        ..response()
    };
    for (form, expected) in [("'bytes'", "true97,255,0"), ("true", "falsea,\u{fffd},\0")] {
        let mut generator = generator(form);
        generator.on_response(&response);
        assert_eq!(url(&mut generator).unwrap(), expected);
    }
    generator("false");
}

#[test]
fn bodies_arrive_whatever_the_script_does_to_the_constructors() {
    let script = "
        const Original = Uint8Array;
        let seen = '';
        function response_config() { return { body: 'bytes' }; }
        function on_response(r) { seen = (r.body instanceof Original) + r.body.join(); }
        const generate = () => ({ method: 'GET', url: 'http://t/' + seen });
        globalThis.Uint8Array = function () { throw new Error('replaced'); };
        globalThis.ArrayBuffer = undefined;";
    let mut generator = load(script).unwrap();
    generator.on_response(&response());
    assert_eq!(url(&mut generator).unwrap(), "true111,107");
}

/// They are array buffers, which have a quarter of the memory.
#[test]
fn bodies_count_as_memory_of_the_script() {
    let load = |handle: &str| {
        let script = format!(
            "const kept = [];
            function response_config() {{ return {{ body: 'bytes' }}; }}
            function on_response(r) {{ {handle} }}
            const generate = () => ({{ method: 'GET', url: 'http://t/' + kept.length }});"
        );
        let limits = PluginLimits {
            memory_mb: 64,
            ..PATIENT
        };
        load_with(&script, limits).unwrap()
    };
    let response = |bytes| ExecutionResult {
        response_body: Some(vec![b'x'; bytes].into()),
        ..response()
    };
    let mut hoarder = load("kept.push(r.body);");
    let body = response(3 << 20);
    for _ in 0..2 {
        for kept in 1..=5 {
            hoarder.on_response(&body);
            assert_eq!(url(&mut hoarder).unwrap(), kept.to_string());
        }
        // One that can never fit costs the script nothing.
        hoarder.on_response(&response((16 << 20) + 1));
        let error = url(&mut hoarder).unwrap_err();
        assert!(error.contains("a body of 16777217 bytes"), "{error}");
        assert_eq!(url(&mut hoarder).unwrap(), "5");

        hoarder.on_response(&body);
        let error = url(&mut hoarder).unwrap_err();
        assert!(error.contains("the memory limit of 64 MiB"), "{error}");
        assert_eq!(url(&mut hoarder).unwrap(), "0", "it starts afresh");
    }

    // One that keeps none can handle any number.
    let mut generator = load("if (r.body.at(-1) != 120) throw new Error('wrong');");
    for _ in 0..200 {
        generator.on_response(&body);
        assert_eq!(url(&mut generator).unwrap(), "0");
    }
    for _ in 0..3 {
        generator.on_response(&response(16 << 20));
        assert_eq!(url(&mut generator).unwrap(), "0");
    }
}

#[test]
fn dns_responses_are_not_text() {
    let load = |form: &str| {
        let script = format!(
            "function generate() {{}} function on_response() {{}}
            function response_config() {{ return {{ body: {form} }}; }}"
        );
        V8Generator::<netanvil_types::DnsRequestSpec>::new(&script, &[])
    };
    assert!(load("'bytes'").is_ok() && load("false").is_ok());
    let error = load("true").err().unwrap().to_string();
    assert!(error.contains("a DNS response is not text"), "{error}");
}

/// The same as in the other languages.
#[test]
fn headers_arrive_by_name_or_as_a_list() {
    let load = |config: &str| {
        let script = format!(
            "let seen;
            function on_response(r) {{ seen = JSON.stringify(r.headers); }}
            const generate = () => ({{ url: 'http://t/' + seen }});
            {config}"
        );
        load_with(&script, PATIENT)
    };
    let last = r#"{"set-cookie":"b=2","via":"c"}"#;
    let all = r#"[["set-cookie","a=1"],["set-cookie","b=2"],["via","c"]]"#;
    for (config, expected, none) in [
        ("", last, "{}"),
        (
            "const response_config = () => ({ headers: true });",
            last,
            "{}",
        ),
        (
            "const response_config = () => ({ headers: 'list' });",
            all,
            "[]",
        ),
    ] {
        let mut generator = load(config).unwrap();
        let header = |(name, value): (&str, &str)| (name.to_string(), value.to_string());
        let headers = [("set-cookie", "a=1"), ("set-cookie", "b=2"), ("via", "c")].map(header);
        for (response_headers, expected) in [(Some(headers.to_vec()), expected), (None, none)] {
            generator.on_response(&ExecutionResult {
                response_headers,
                ..response()
            });
            assert_eq!(url(&mut generator).unwrap(), expected, "{config}");
        }
    }
    for value in ["'map'", "1", "['list']"] {
        let config = format!("const response_config = () => ({{ headers: {value} }});");
        let error = load(&config).err().unwrap().to_string();
        assert!(
            error.contains("'headers' must be a boolean or \"list\""),
            "{value}: {error}"
        );
    }
}

/// The scripts in the repository do not need what is missing.
#[test]
fn the_examples_run() {
    let directory = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../netanvil-plugin/examples/scripts"
    );
    let mut count = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "js") {
            continue;
        }
        count += 1;
        let script = std::fs::read_to_string(&path).unwrap();
        let mut generator = load_with(&script, PATIENT).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        for _ in 0..50 {
            generator.on_response(&response());
            url(&mut generator).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        }
    }
    assert_eq!(count, 3);
}

/// The headers of a request with the given `headers` field, or the error.
fn headers_of(headers: &str) -> Result<Vec<(String, String)>, String> {
    let script =
        format!("function generate() {{ return {{ url: 'http://a/', headers: {headers} }}; }}");
    let result = load(&script).unwrap().generate(&context());
    result.map(|spec| spec.headers).map_err(|e| e.to_string())
}

#[test]
fn headers_can_be_an_object() {
    let owned = |name: &str, value: &str| (name.to_string(), value.to_string());
    // A number as a name is a name like any other.
    assert_eq!(headers_of("{ 7: 'x' }").unwrap(), [owned("7", "x")]);
    // Sorted by name, as for the other languages.
    assert_eq!(
        headers_of("{ 'X-B': 'two', 'X-A': 1 }").unwrap(),
        [owned("X-A", "1"), owned("X-B", "two")]
    );
    assert_eq!(
        headers_of("[['b', 2], ['a', '1']]").unwrap(),
        [owned("b", "2"), owned("a", "1")]
    );
    for headers in [
        "{ a: ['1'] }",
        "{ a: true }",
        "new Map([['a', '1']])",
        "new Proxy({ a: '1' }, {})",
        "Object.assign([['a', '1']], { b: '2' })",
        "Object.assign([], { b: '2' })",
        "[['a', '1'], { b: '2' }]",
        "'a: 1'",
    ] {
        let error = headers_of(headers).expect_err(headers);
        assert!(error.contains("'headers' must be"), "{headers}: {error}");
    }
}

#[test]
fn a_field_that_nothing_reads_is_an_error() {
    let script = "function generate() { return { url: 'http://a/', header: {} }; }";
    let error = load(script).unwrap().generate(&context()).unwrap_err();
    let error = error.to_string();
    assert!(error.contains("unknown field 'header'"), "{error}");
    let script = "function generate() { return { url: 'http://a/', body: undefined }; }";
    load(script).unwrap().generate(&context()).unwrap();
}

#[test]
fn a_field_from_a_prototype_does_not_hide_an_unknown_one() {
    let script =
        "class Request { constructor() { this._u = 1; } get url() { return 'http://a/'; } }
        function generate() { return new Request(); }";
    let error = load(script).unwrap().generate(&context()).unwrap_err();
    let error = error.to_string();
    assert!(error.contains("unknown field '_u'"), "{error}");
    let script = "class Request { get url() { return 'http://a/'; } }
        function generate() { return new Request(); }";
    load(script).unwrap().generate(&context()).unwrap();
}

#[test]
fn the_message_says_which_header_is_wrong() {
    for (headers, part) in [
        ("{ a: '1', b: true }", "the value of 'b'"),
        ("[['a', '1'], ['b']]", "entry [1]"),
        ("[['a', '1'], null]", "entry [1]"),
    ] {
        let error = headers_of(headers).expect_err(headers);
        let expected = format!("; {part} is something else");
        assert!(error.contains(&expected), "{headers}: {error}");
    }
}
