//! Scripts that misbehave, and what the others can do.

#[path = "../../netanvil-plugin/tests/common/mod.rs"]
mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use netanvil_plugin::{PluginError, PluginSetup};
use netanvil_plugin_python::PythonGenerator;
use netanvil_types::{
    DnsRequestSpec, ExecutionResult, HttpRequestSpec, PluginLimits, Protocol, RedisRequestSpec,
    RequestContext, RequestGenerator, TcpRequestSpec, TimingBreakdown,
};

const LIMITS: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(5000),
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
        request_id: 7,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        core_id: 3,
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

type Generator = PythonGenerator<HttpRequestSpec>;

fn load_with(script: &str, limits: PluginLimits) -> Result<Generator, PluginError> {
    common::cap_memory();
    let setup = PluginSetup::new(&["http://target/".into()], ())?.with_limits(limits);
    PythonGenerator::with_setup(script, setup)
}

fn load(script: &str) -> Result<Generator, PluginError> {
    load_with(script, PATIENT)
}

#[track_caller]
fn load_error(script: &str) -> String {
    load(script).err().expect("must not load").to_string()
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

/// Put lines into the body of a function.
fn indent(lines: &str) -> String {
    lines.lines().map(|line| format!("    {line}\n")).collect()
}

/// A script that runs `body` in every second call.
fn sometimes(body: &str) -> String {
    format!(
        "calls = 0\n\
         def misbehave():\n{}\
         def generate(ctx):\n    \
             global calls\n    \
             calls += 1\n    \
             if calls % 2 == 0: misbehave()\n    \
             return {{'url': f'http://t/{{calls % 2}}'}}\n",
        indent(body)
    )
}

/// The value of an expression as a string.
#[track_caller]
fn eval(expression: &str) -> String {
    let script = format!("def generate(ctx): return {{'url': f'http://t/{{{expression}}}'}}");
    url(&mut load(&script).unwrap()).unwrap_or_else(|e| panic!("{expression}: {e}"))
}

#[test]
fn an_endless_generate_is_an_error_and_the_plugin_stays_usable() {
    for body in [
        "while True: pass",
        "while True:\n    try:\n        while True: pass\n    except Exception: pass",
        "for i in range(50):\n    try:\n        while True: pass\n    except BaseException: pass",
        "try:\n    while True: pass\nfinally:\n    while True: pass",
        "sum(1 for _ in iter(int, 1))",
        "sorted([3, 2, 1], key=lambda _: exec('while True: pass'))",
        "class A:\n    def __str__(self):\n        while True: pass\nstr(A())",
        "def endless():\n    while True: yield\nlist(None for _ in endless() if False)",
        "import json\nwhile True: json.dumps([1] * 1000)",
        "import time\nwhile True: time.sleep(0.001)",
    ] {
        println!("{body}");
        let mut generator = load_with(&sometimes(body), LIMITS).unwrap();
        for _ in 0..3 {
            assert_eq!(url(&mut generator).as_deref(), Ok("1"), "{body}");
            let start = Instant::now();
            let error = url(&mut generator).expect_err(body);
            assert_eq!(error, "generate() took longer than the limit of 100ms");
            let took = start.elapsed();
            assert!(took < Duration::from_secs(5), "{body}: {took:?}");
        }
    }
}

/// Nothing stops a function written in C. It must not keep the limits of the
/// other plugins from working, and ends as a call that took too long.
#[test]
fn a_function_that_cannot_be_interrupted_only_holds_up_its_own_plugin() {
    let is_waiting = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let script = sometimes("import time\ntime.sleep(3)");
            let mut generator = load_with(&script, LIMITS).unwrap();
            assert!(url(&mut generator).is_ok());
            is_waiting.store(true, Ordering::Release);
            let start = Instant::now();
            assert!(url(&mut generator).unwrap_err().contains("took longer"));
            assert!(start.elapsed() >= Duration::from_secs(3));
            is_waiting.store(false, Ordering::Release);
            assert!(url(&mut generator).is_ok(), "interrupted for the last call");
        });
        let mut other = load_with(&sometimes("while True: pass"), LIMITS).unwrap();
        while !is_waiting.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        for _ in 0..3 {
            assert!(url(&mut other).is_ok());
            assert!(url(&mut other).unwrap_err().contains("took longer"));
        }
        assert!(is_waiting.load(Ordering::Acquire), "it has waited for it");
    });
}

/// Calls that take about as long as the limit end while they are being
/// interrupted. That must not hit a later call.
#[test]
fn interruptions_race_with_the_end_of_calls() {
    let limits = PluginLimits {
        call_timeout: Duration::from_millis(10),
        ..PATIENT
    };
    let script = "import time
calls = 0
def generate(ctx):
    global calls
    calls += 1
    if calls % 2:
        end = time.perf_counter() + 0.008 + calls / 20_000
        while time.perf_counter() < end: pass
    return {'url': 'http://t/'}";
    let mut generator = load_with(script, limits).unwrap();
    let mut interrupted = 0;
    for _ in 0..100 {
        match url(&mut generator) {
            Ok(_) => {}
            Err(e) if e.contains("took longer") => interrupted += 1,
            Err(e) => panic!("{e}"),
        }
        assert_eq!(url(&mut generator).unwrap(), "");
    }
    assert!(interrupted > 0);
}

#[test]
fn loading_has_a_time_limit() {
    let limits = PluginLimits {
        load_timeout: Duration::from_millis(1000),
        ..LIMITS
    };
    let generate = "def generate(ctx): pass";
    for script in [
        "while True: pass".to_string(),
        format!("{generate}\ndef init(targets):\n    while True: pass"),
        format!(
            "{generate}\ndef on_response(r): pass\ndef response_config():\n    while True: pass"
        ),
    ] {
        let error = load_with(&script, limits).err().expect("must not load");
        let expected = "loading the plugin took longer than the limit of 1s";
        assert_eq!(error.to_string(), expected, "{script}");
    }
}

#[test]
fn a_failed_callback_is_reported_once_by_the_next_generate() {
    let generate = "def generate(ctx): return {'url': 'http://t/'}\n";

    let script = format!("{generate}def on_response(r):\n    while True: pass");
    let mut generator = load_with(&script, LIMITS).unwrap();
    let start = Instant::now();
    for _ in 0..1000 {
        generator.on_response(&response());
    }
    assert!(start.elapsed() < SOON, "every response took the full time");
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("on_response() took longer"), "{error}");
    assert!(url(&mut generator).is_ok());

    let script = format!("{generate}def on_response(r): raise ValueError('unhappy')");
    let mut generator = load(&script).unwrap();
    generator.on_response(&response());
    let error = url(&mut generator).unwrap_err();
    assert!(
        error.contains("on_response(): ValueError: unhappy"),
        "{error}"
    );
    assert!(url(&mut generator).is_ok());

    let script = format!("{generate}def update_targets(targets):\n    while True: pass");
    let mut generator = load_with(&script, LIMITS).unwrap();
    generator.update_targets(vec!["http://new/".to_string()].into());
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("update_targets() took longer"), "{error}");
    assert!(url(&mut generator).is_ok());
}

#[test]
fn memory_is_limited() {
    for hoard in [
        "a = []\nwhile True: a.append({})",
        "a = []\nwhile True: a.append(len(a))",
        "a = []\nwhile True: a.append('x' * 10_000_000 + str(len(a)))",
        "a = {}\nwhile True: a[len(a)] = [len(a)]",
        "s = 'x'\nwhile True: s += s",
        "bytes(1 << 40)",
        "bytearray(1 << 28)",
        "[0] * (1 << 28)",
        "list(range(1 << 28))",
        "1 << (1 << 32)",
        "import json\njson.dumps(['x' * 1000] * 1_000_000)",
        "a = []\nwhile True: a.append(eval('lambda: ' + str(len(a))))",
        // Garbage that only a search finds.
        "while True:\n    a = [0] * 100_000\n    a.append(a)\n    b = []\n    b.append(b)\n    \
         keep.append(a)",
    ] {
        println!("{hoard}");
        let script = format!("keep = []\n{}", sometimes(hoard));
        let limits = PluginLimits {
            memory_mb: 32,
            ..PATIENT
        };
        let mut generator = load_with(&script, limits).unwrap();
        for _ in 0..3 {
            assert_eq!(url(&mut generator).as_deref(), Ok("1"), "{hoard}");
            let error = url(&mut generator).expect_err(hoard);
            let expected =
                "generate(): the memory limit of 32 MiB is exceeded, see --plugin-memory";
            assert!(error.contains(expected), "{hoard}: {error}");
        }
    }
    let error = load_error("a = []\nwhile True: a.append({})");
    assert!(
        error.contains("loading the plugin: the memory limit of 64 MiB"),
        "{error}"
    );
}

/// An interpreter and the modules that scripts need most fit into the least
/// that can be asked for.
#[test]
fn the_smallest_memory_limit_is_enough_for_a_script() {
    let limits = PluginLimits {
        memory_mb: 16,
        ..PATIENT
    };
    let script = "import hashlib, hmac, json, random, re, time, uuid, urllib.parse
def generate(ctx): return {'url': 'http://t/' + json.dumps([1])}";
    let mut generator = load_with(script, limits).unwrap();
    assert_eq!(url(&mut generator).unwrap(), "[1]");
}

/// The script can also deal with it itself.
#[test]
fn running_out_of_memory_is_an_exception() {
    let script = "
def generate(ctx):
    try:
        bytes(1 << 30)
    except MemoryError:
        return {'url': 'http://t/caught'}";
    let mut generator = load(script).unwrap();
    assert_eq!(url(&mut generator).unwrap(), "caught");
}

/// A script that has dropped what was too much goes on where it was.
#[test]
fn a_plugin_only_starts_afresh_if_its_variables_fill_the_memory() {
    let script = |keep: &str| {
        format!(
            "
kept, target, calls = [], None, 0
def init(targets):
    global target
    target = targets[0]
def generate(ctx):
    global calls
    calls += 1
    if calls == 2:
        {keep}
        while True: kept.append(bytes(1_000_000))
    return {{'url': target + str(calls)}}"
        )
    };
    for (keep, next) in [("kept = []", "http://target/3"), ("pass", "http://new/1")] {
        let mut generator = load(&script(keep)).unwrap();
        assert_eq!(url(&mut generator).unwrap(), "http://target/1");
        // The script has no function for them, but `init` gets them.
        generator.update_targets(vec!["http://new/".to_string()].into());
        let error = url(&mut generator).unwrap_err();
        assert!(error.contains("see --plugin-memory"), "{error}");
        assert_eq!(url(&mut generator).unwrap(), next);
    }
}

#[test]
fn requests_have_a_size_limit() {
    for pair in ["(s, s)", "('', '')"] {
        let script = format!(
            "s = 'x' * 100_000
headers = [{pair}] * 500_000
def generate(ctx): return {{'url': 'http://a/', 'headers': headers}}"
        );
        let error = url(&mut load(&script).unwrap()).unwrap_err();
        assert!(error.contains("too large"), "{error}");
    }
}

/// On a thread like those of the workers, whose stack is smaller than the one
/// that Python expects.
#[test]
fn endless_recursion_is_an_error() {
    for recursion in [
        "def f(): return 1 + f()\nf()",
        "f = lambda x: list(map(f, [x]))\nf(1)",
        "class A:\n    def __str__(self): return str(self)\nstr(A())",
        "class A:\n    def __getattr__(self, name): return getattr(self, name + 'x')\nA().x",
        "class A:\n    def __eq__(self, other): return self == other\nA() == A()",
        "f = lambda x: sorted([2, 1], key=f)\nf(1)",
        "import re\nf = lambda m: re.sub('x', f, 'x')\nf(1)",
        "a = []\nfor _ in range(100_000): a = [a]\nrepr(a)",
        "a = []\nfor _ in range(100_000): a = [a]\nimport json\njson.dumps(a)",
        "import json\njson.loads('[' * 100_000)",
        "a = b = ()\nfor _ in range(100_000): a, b = (a,), (b,)\na == b",
        "eval('(' * 100_000)",
        "eval('-' * 100_000 + '1')",
        "eval('+'.join(['1'] * 100_000))",
        "import ast\nast.parse('a' + '.b' * 100_000)",
        "import copy\na = []\nfor _ in range(100_000): a = [a]\ncopy.deepcopy(a)",
        "import pickle\na = []\nfor _ in range(100_000): a = [a]\npickle.dumps(a)",
        "from functools import partial\nf = partial(print)\nfor _ in range(50_000): f = partial(partial, f)\nrepr(f)",
        "class A:\n    def __call__(self): pass\nA.__call__ = A()\nA()()",
    ] {
        println!("{recursion}");
        let script = format!("def generate(ctx):\n{}", indent(recursion));
        let error = url(&mut load(&script).unwrap()).expect_err(recursion);
        assert!(!error.contains("took longer"), "{recursion}: {error}");
    }
}

/// The end of an interpreter frees what the script holds, on the small stack.
#[test]
fn deeply_nested_variables_are_freed() {
    for nest in ["[a]", "(a,)", "{1: a}", "Node(a)", "lambda a=a: a"] {
        let script = format!(
            "class Node:
    def __init__(self, next): self.next = next
a = None
for _ in range(100_000): a = {nest}
def generate(ctx): return {{'url': 'http://t/'}}"
        );
        assert!(url(&mut load(&script).unwrap()).is_ok(), "{nest}");
    }
}

#[test]
fn scripts_have_the_standard_library() {
    for (expression, expected) in [
        (
            "__import__('json').dumps({'a': [1, None]})",
            "{\"a\": [1, null]}",
        ),
        (
            "__import__('hashlib').sha256(b'x').hexdigest()[:8]",
            "2d711642",
        ),
        ("__import__('re').sub('a+', 'b', 'caat')", "cbt"),
        ("len(str(__import__('uuid').uuid4()))", "36"),
        ("__import__('base64').b64encode(b'ab').decode()", "YWI="),
        ("__import__('urllib.parse').parse.quote('a b')", "a%20b"),
        (
            "__import__('hmac').new(b'k', b'm', 'sha256').hexdigest()[:4]",
            "b600",
        ),
        ("__import__('datetime').date(2026, 1, 2)", "2026-01-02"),
        ("__import__('decimal').Decimal('1.10') * 2", "2.20"),
        ("__import__('csv').reader(['a,b']).__next__()[1]", "b"),
        ("__import__('collections').Counter('aab')['a']", "2"),
        ("open('/proc/self/comm').read() != ''", "True"),
        (
            "__import__('subprocess').check_output(['echo', 'x'])",
            "b'x\\n'",
        ),
        (
            "__import__('ssl').create_default_context().check_hostname",
            "True",
        ),
        (
            "__import__('sqlite3').connect(':memory:').execute('select 1 + 1').fetchone()[0]",
            "2",
        ),
    ] {
        // Quotes inside of an f-string only work since Python 3.12.
        assert_eq!(eval(expression), expected, "{expression}");
    }
}

#[test]
fn classes_and_types_of_the_script_work() {
    let script = "from __future__ import annotations
from dataclasses import dataclass
from enum import Enum
import pickle, typing

class Kind(Enum):
    ITEM = 'items'

@dataclass
class User:
    name: str
    kind: Kind = Kind.ITEM
    tags: typing.ClassVar[list] = []

def generate(ctx):
    user = pickle.loads(pickle.dumps(User('eve')))
    return {'url': f'http://t/{user.kind.value}/{user.name}/{ctx.request_id}/{ctx.core_id}'
                   f'/{ctx.is_sampled}/{ctx.session_id}'}";
    let mut generator = load(script).unwrap();
    assert_eq!(url(&mut generator).unwrap(), "items/eve/7/3/False/None");
}

/// As the documentation says: nothing keeps a script from the network.
#[test]
fn scripts_can_use_the_network() {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let thread = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut client, _) = server.accept().unwrap();
        // To close a connection with unread data would reset it.
        assert!(client.read(&mut [0; 4096]).unwrap() > 0);
        client.write_all(b"HTTP/1.0 200 OK\r\n\r\nsecret").unwrap();
    });
    let script = format!(
        "import urllib.request
opener = urllib.request.build_opener(urllib.request.ProxyHandler({{}}))
answer = opener.open('http://127.0.0.1:{port}/').read().decode()
def generate(ctx): return {{'url': 'http://t/' + answer}}"
    );
    let mut generator = load(&script).unwrap();
    assert_eq!(url(&mut generator).unwrap(), "secret");
    thread.join().unwrap();
}

/// They would compete with the thread that sends the requests.
#[test]
fn scripts_cannot_start_threads() {
    let script = "import threading
def generate(ctx):
    threading.Thread(target=print).start()";
    let error = url(&mut load(script).unwrap()).unwrap_err();
    assert!(error.contains("thread is not supported"), "{error}");
}

#[test]
fn every_instance_has_its_own_random_numbers() {
    let random = "__import__('random').random()";
    assert_ne!(eval(random), eval(random));
}

/// Several instances on one thread, dropped in the order of their creation.
#[test]
fn instances_are_independent() {
    let script = |name: &str| {
        format!(
            "import json
n = getattr(json, 'n', 0)
def generate(ctx):
    global n
    json.n = n = n + 1
    return {{'url': f'http://t/{name}{{n}}'}}"
        )
    };
    let mut a = load(&script("a")).unwrap();
    let mut b = load(&script("b")).unwrap();
    assert_eq!(url(&mut a).unwrap(), "a1");
    assert_eq!(url(&mut b).unwrap(), "b1");
    assert_eq!(url(&mut a).unwrap(), "a2");
    drop(a);
    let mut c = load(&script("c")).unwrap();
    assert_eq!(url(&mut b).unwrap(), "b2");
    assert_eq!(url(&mut c).unwrap(), "c1");
}

/// As when many tests begin and end on an agent.
#[test]
fn instances_on_many_threads_come_and_go() {
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..8 {
                    let mut generator = load_with(&sometimes("while True: pass"), LIMITS).unwrap();
                    for _ in 0..500 {
                        // Rarely, a busy machine takes a call longer than that.
                        let _ = url(&mut generator);
                        generator.on_response(&response());
                        if url(&mut generator).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    });
}

#[test]
fn errors_say_what_the_script_said_and_where() {
    let script = "def helper():\n    raise TypeError('wrong ' + 'thing')\n\ndef generate(ctx):\n    helper()";
    let error = url(&mut load(script).unwrap()).unwrap_err();
    assert_eq!(
        error,
        "Python error: generate(): TypeError: wrong thing (line 2)"
    );

    let error = load_error("x = 1\ndef generate(:");
    assert!(error.contains("SyntaxError"), "{error}");
    assert!(error.contains("line 2"), "{error}");
    assert!(load_error("x = 1").contains("must define generate(ctx)"));
    assert!(load_error("generate = 1").contains("must define generate(ctx)"));
    assert!(load_error("import no_such_module").contains("No module named 'no_such_module'"));
    assert!(load_error("x = 1\0").contains("zero byte"));
    assert!(load_error("raise SystemExit(3)").contains("SystemExit: 3"));
    assert!(load_error("def generate(ctx): pass\ndef init(): pass").contains("init()"));

    for (body, expected) in [
        ("raise ValueError('x' * 10_000_000)", "ValueError: xxx"),
        ("raise ValueError('\\ud800')", "generate(): ValueError"),
        ("assert False", "AssertionError (line 2)"),
        (
            "class E(Exception):\n    def __str__(self): raise E\nraise E",
            "generate(): E",
        ),
        ("return [1]", "generate() must return a dict, not list"),
        ("return", "generate() must return a dict, not NoneType"),
        ("return {}", "missing 'url'"),
        ("return {'url': 1}", "'url' must be a string"),
        (
            "return {'url': 'http://a/\\ud800'}",
            "surrogates not allowed",
        ),
        (
            "return {'url': 'http://a/', 'body': {}}",
            "'body' must be a string or bytes",
        ),
        (
            "return {'url': 'http://a/', 'header': {}}",
            "unknown field 'header'",
        ),
        (
            "return {'url': 'http://a/', 1: {}}",
            "a name that is not a string",
        ),
    ] {
        let script = format!("def generate(ctx):\n{}", indent(body));
        let error = url(&mut load(&script).unwrap()).expect_err(body);
        assert!(error.contains(expected), "{body}: {error}");
        assert!(error.len() < 2000, "{body}");
    }
}

#[test]
fn responses_arrive_as_the_script_asked() {
    let script = "
seen = ''
def response_config(): return {'headers': True, 'body': True}
def on_response(r):
    global seen
    seen = f'{r.status} {r.headers} {r.body} {r.response_size} {r.error} {r.latency_ms}'
def generate(ctx): return {'url': 'http://t/' + seen}";
    let mut generator = load(script).unwrap();
    generator.on_response(&response());
    assert_eq!(url(&mut generator).unwrap(), "200 {'a': 'b'} ok 2 None 0.0");
    generator.on_response(&ExecutionResult {
        status: None,
        response_headers: None,
        response_body: None,
        ..response()
    });
    assert_eq!(url(&mut generator).unwrap(), "None {} None 2 None 0.0");

    let script = "
def generate(ctx): pass
def on_response(r): pass
def response_config(): return {'body': 'yes'}";
    let error = load_error(script);
    assert!(
        error.contains("'body' must be a boolean or \"bytes\""),
        "{error}"
    );
}

#[test]
fn bodies_can_be_bytes() {
    let response = ExecutionResult {
        response_body: Some(b"a\xff\0"[..].into()),
        ..response()
    };
    for (form, expected) in [
        ("'bytes'", "b'a\\xff\\x00'"),
        ("True", "'a\u{fffd}\\x00'"),
        ("False", "None"),
    ] {
        let script = format!(
            "
seen = ''
def response_config(): return {{'body': {form}}}
def on_response(r):
    global seen
    seen = repr(r.body)
def generate(ctx): return {{'url': 'http://t/' + seen}}"
        );
        let mut generator = load(&script).unwrap();
        assert_eq!(generator.wants_response_bodies(), form != "False");
        generator.on_response(&response);
        assert_eq!(url(&mut generator).unwrap(), expected);
    }
}

#[test]
fn bodies_count_as_memory_of_the_script() {
    let script = |handle: &str| {
        format!(
            "kept = []
def response_config(): return {{'body': 'bytes'}}
def on_response(r): {handle}
def generate(ctx): return {{'url': f'http://t/{{len(kept)}}'}}"
        )
    };
    let body = ExecutionResult {
        response_body: Some(vec![b'x'; 11 << 20].into()),
        ..response()
    };
    let mut hoarder = load(&script("kept.append(r.body)")).unwrap();
    for kept in 1..=5 {
        hoarder.on_response(&body);
        assert_eq!(url(&mut hoarder).unwrap(), kept.to_string());
    }
    hoarder.on_response(&body);
    let error = url(&mut hoarder).unwrap_err();
    assert!(error.contains("the memory limit of 64 MiB"), "{error}");
    assert_eq!(url(&mut hoarder).unwrap(), "0", "it starts afresh");

    // One that keeps none can handle any number.
    let mut generator = load(&script("assert r.body[-1] == 120")).unwrap();
    for _ in 0..200 {
        generator.on_response(&body);
        assert_eq!(url(&mut generator).unwrap(), "0");
    }
}

/// The request of a script that returns `value`, or the error.
fn request<S: netanvil_plugin::PluginSpec>(value: &str) -> Result<S, String> {
    let script = format!("def generate(ctx): return {value}");
    let target = match S::PROTOCOL {
        Protocol::Http => "http://127.0.0.1:9",
        _ => "127.0.0.1:9",
    };
    let setup = PluginSetup::new(&[target.into()], S::Config::default()).unwrap();
    let mut generator =
        PythonGenerator::<S>::with_setup(&script, setup.with_limits(PATIENT)).unwrap();
    generator.generate(&context()).map_err(|e| e.to_string())
}

#[test]
fn every_protocol_has_its_fields() {
    let dns: DnsRequestSpec =
        request("{'query_name': 'example.com', 'query_type': 'AAAA', 'recursion': False}").unwrap();
    assert_eq!(dns.query_name, "example.com");
    assert!(!dns.recursion);
    let error = request::<DnsRequestSpec>("{'query_name': 'a', 'recursion': 1}").unwrap_err();
    assert!(error.contains("'recursion' must be a boolean"), "{error}");

    for payload in ["b'\\x00\\xff'", "bytearray(b'\\x00\\xff')"] {
        let tcp: TcpRequestSpec = request(&format!("{{'payload': {payload}}}")).unwrap();
        assert_eq!(&tcp.payload[..], b"\0\xff");
    }
    let tcp: TcpRequestSpec = request("{'payload': 'é'}").unwrap();
    assert_eq!(&tcp.payload[..], "é".as_bytes());

    for args in ["['k', 'v']", "('k', 'v')"] {
        let value = format!("{{'command': 'SET', 'args': {args}}}");
        let redis: RedisRequestSpec = request(&value).unwrap();
        assert_eq!((redis.command.as_str(), redis.args.len()), ("SET", 2));
    }
    for args in ["'k'", "['k', 1]", "{'k': 'v'}"] {
        let value = format!("{{'command': 'SET', 'args': {args}}}");
        let error = request::<RedisRequestSpec>(&value).unwrap_err();
        assert!(
            error.contains("'args' must be a list of strings"),
            "{error}"
        );
    }
}

#[test]
fn headers_can_be_a_dict_or_pairs() {
    let headers_of = |headers: &str| {
        let value = format!("{{'url': 'http://a/', 'headers': {headers}}}");
        request::<HttpRequestSpec>(&value).map(|spec| spec.headers)
    };
    let owned = |name: &str, value: &str| (name.to_string(), value.to_string());
    // Sorted by name, as for the other languages.
    assert_eq!(
        headers_of("{'X-B': 'two', 'X-A': '1'}").unwrap(),
        [owned("X-A", "1"), owned("X-B", "two")]
    );
    for pairs in [
        "[('b', '2'), ['a', '1']]",
        "(('b', '2'), ('a', '1'))",
        "list({'b': '2', 'a': '1'}.items())",
    ] {
        assert_eq!(
            headers_of(pairs).unwrap(),
            [owned("b", "2"), owned("a", "1")]
        );
    }
    for (headers, part) in [
        ("{'a': '1', 'b': 2}", "the value of 'b'"),
        ("{1: 'a'}", "a name"),
        ("[('a', '1'), ('b',)]", "entry [1]"),
        ("[('a', '1'), None]", "entry [1]"),
        ("[('a', '1'), ('b', 2)]", "entry [1]"),
    ] {
        let error = headers_of(headers).expect_err(headers);
        let expected = format!("; {part} is something else");
        assert!(error.contains(&expected), "{headers}: {error}");
    }
    for headers in ["'a: 1'", "{'a'}", "5"] {
        let error = headers_of(headers).expect_err(headers);
        assert!(error.contains("'headers' must be"), "{headers}: {error}");
    }
}

#[test]
fn a_field_can_be_none() {
    let value = "{'method': None, 'url': 'http://a/', 'headers': None, 'body': None}";
    let spec: HttpRequestSpec = request(value).unwrap();
    assert!(spec.headers.is_empty() && spec.body.is_none());
}

#[test]
fn the_examples_run() {
    let directory = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../netanvil-plugin/examples/scripts"
    );
    let mut count = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "py") {
            continue;
        }
        count += 1;
        let script = std::fs::read_to_string(&path).unwrap();
        let mut generator = load(&script).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        for _ in 0..50 {
            generator.on_response(&response());
            url(&mut generator).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        }
    }
    assert_eq!(count, 4);
}
