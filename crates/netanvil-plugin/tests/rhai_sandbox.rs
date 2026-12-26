//! Rhai scripts that misbehave, and what they can reach.

mod common;

use std::time::{Duration, Instant};

use netanvil_plugin::{PluginError, PluginSetup, RhaiGenerator};
use netanvil_types::{
    target::Targets, ExecutionResult, HttpRequestSpec, PluginLimits, Protocol, RequestContext,
    RequestGenerator, TimingBreakdown,
};

const LIMITS: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(300),
    call_timeout: Duration::from_millis(100),
    memory_mb: 16,
};

/// For tests of something else than time, which may run on a busy machine.
const PATIENT: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(60_000),
    call_timeout: Duration::from_millis(60_000),
    memory_mb: 16,
};

/// Generous, because other tests may keep the machine busy.
const SOON: Duration = Duration::from_secs(70);

type Generator = RhaiGenerator<HttpRequestSpec>;

fn load_with(script: &str, limits: PluginLimits) -> Result<Generator, PluginError> {
    common::cap_memory();
    let setup = PluginSetup::new(&["http://target/".into()], ())?.with_limits(limits);
    RhaiGenerator::with_setup(script, setup)
}

fn context() -> RequestContext {
    let now = Instant::now();
    RequestContext {
        request_id: 7,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        core_id: 1,
        is_sampled: false,
        session_id: None,
    }
}

fn url(generator: &mut Generator) -> Result<String, String> {
    let now = Instant::now();
    let result = generator.generate(&context());
    assert!(now.elapsed() < SOON, "took {:?}", now.elapsed());
    // Scripts pass other values in it, behind this.
    result
        .map(|spec| match spec.url.strip_prefix("http://t/") {
            Some(value) => value.to_string(),
            None => spec.url,
        })
        .map_err(|e| e.0)
}

/// The result of running statements in `generate()`.
fn run(statements: &str) -> Result<String, String> {
    let script = format!("fn generate(ctx) {{ {statements} }}");
    url(&mut load_with(&script, PATIENT).map_err(|e| e.to_string())?)
}

fn response(body: Vec<u8>) -> ExecutionResult {
    let now = Instant::now();
    ExecutionResult {
        request_id: 3,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        timing: TimingBreakdown::default(),
        status: Some(200),
        bytes_sent: 0,
        bytes_received: body.len() as u64,
        response_size: body.len() as u64,
        error: None,
        response_headers: Some(vec![("a".into(), "b".into())]),
        response_body: Some(body.into()),
    }
}

const ENDLESS: &[(&str, &str)] = &[
    ("loop", "loop {}"),
    ("while", "let x = 0; while true { x += 1; }"),
    ("range", "let x = 0; for i in 0..9223372036854775807 { x = i; }"),
    ("caught", "loop { try { loop {} } catch {} }"),
    ("caught calls", "loop { try { throw 1; } catch {} }"),
    (
        "closure",
        "let a = []; a.pad(1000, 0); loop { a.map(|x| { loop {} }); }",
    ),
    (
        "sort",
        "let a = []; a.pad(1000, 0); a.sort(|x, y| { loop {} });",
    ),
    (
        "sorting",
        "let a = []; a.pad(1000, 0); loop { a.sort(|x, y| 1); }",
    ),
    (
        "strings",
        "let s = \"a\"; s.pad(60000, \"a\"); loop { let t = s.sub_string(1); t.replace(\"a\", \"b\"); }",
    ),
    (
        "nested arrays",
        "let a = []; for i in 0..1000 { a = [a]; } loop { let b = a == a; }",
    ),
];

#[test]
fn an_endless_generate_is_an_error_and_the_plugin_stays_usable() {
    for (name, body) in ENDLESS {
        let script = format!(
            "let calls = 0;
            fn misbehave() {{ {body} }}
            fn generate(ctx) {{
                calls += 1;
                if calls % 2 == 0 {{ misbehave(); }}
                #{{ url: \"http://a/\" + calls }}
            }}"
        );
        let mut generator = load_with(&script, LIMITS).unwrap_or_else(|e| panic!("{name}: {e}"));
        for i in 0..3 {
            let result = url(&mut generator);
            assert_eq!(result.unwrap(), format!("http://a/{}", 2 * i + 1), "{name}");
            let error = url(&mut generator).expect_err(name);
            let expected = "generate() took longer than the limit of 100ms";
            assert_eq!(error, expected, "{name}");
        }
    }
}

#[test]
fn a_stopped_call_leaves_no_variables_behind() {
    let script = "fn generate(ctx) {
            if is_def_var(\"local\") { throw \"left behind\"; }
            let local = 1;
            counter += 1;
            if counter % 2 == 1 { loop {} }
            #{ url: \"http://t/x\" }
        }";
    let mut generator = load_with(script, LIMITS).unwrap();
    for _ in 0..2 {
        let error = url(&mut generator).unwrap_err();
        assert!(error.contains("took longer"), "{error}");
        assert_eq!(url(&mut generator).unwrap(), "x");
    }
}

#[test]
fn loading_has_a_time_limit() {
    let expected = "loading the plugin took longer than the limit of 300ms";
    let generate = "fn generate(ctx) {}";
    for script in [
        format!("{generate} loop {{}}"),
        format!("{generate} fn init(targets) {{ loop {{}} }}"),
        format!("{generate} fn on_response(r) {{}} fn response_config() {{ loop {{}} }}"),
    ] {
        let start = Instant::now();
        let error = load_with(&script, LIMITS).err().unwrap().to_string();
        assert_eq!(error, expected, "{script}");
        assert!(start.elapsed() < SOON);
    }
}

#[test]
fn values_have_a_maximum_size() {
    for hoard in [
        "let s = \"a\"; loop { s += s; }",
        "let s = \"a\"; loop { s = `${s}${s}`; }",
        "let s = \"\"; s.pad(1000000000, \"a\");",
        "let a = [1]; loop { a += a; }",
        "let a = [1]; loop { a = [a, a]; }",
        "let a = [1]; loop { a.push(a); }",
        "let a = []; a.pad(1000000000, 0);",
        "let b = blob(1000000000);",
        "let b = blob(10); loop { b += b; }",
        "let m = #{ a: 1 }; loop { m = #{ a: m, b: m }; }",
        "let s = \"a\"; s.pad(60000, \"a\"); let a = []; loop { a.push(s + a.len()); }",
    ] {
        let error = run(hoard).expect_err(hoard);
        assert!(error.contains("too large"), "{hoard}: {error}");
    }
}

/// Text that is as long as possible.
const LONG: &str = "let s = \"a\"; s.pad(250000, \"a\");";

/// The result is refused before it exists. It would have tens of gigabytes.
#[test]
fn replacing_text_cannot_exceed_the_maximum_size() {
    for replace in ["\"a\", s", "'a', s", "\"\", s"] {
        let error = run(&format!(
            "{LONG} s.replace({replace}); #{{ url: \"http://t/\" }}"
        ))
        .unwrap_err();
        assert!(error.contains("too large"), "{replace}: {error}");
    }
    for (replace, expected) in [
        ("\"bc\", \"X\"", "aXaX"),
        ("\"bc\", 'X'", "aXaX"),
        ("'b', \"XY\"", "aXYcaXYc"),
        ("'b', 'X'", "aXcaXc"),
        ("\"\", \"-\"", "-a-b-c-a-b-c-"),
        ("\"x\", \"y\"", "abcabc"),
    ] {
        let script =
            format!("let s = \"abcabc\"; s.replace({replace}); #{{ url: \"http://t/\" + s }}");
        assert_eq!(run(&script).unwrap(), expected, "{replace}");
    }
}

const OUT_OF_MEMORY: &str = "not enough memory (the limit is 16 MiB, see --plugin-memory)";

#[test]
fn the_memory_of_a_script_is_limited() {
    let variables: String = (0..200).map(|i| format!("let v{i} = s + {i};")).collect();
    let arguments = format!("f({})", "s + 1, ".repeat(20_000));
    for hoard in [
        // Nothing here is a single value over the limit.
        variables.as_str(),
        &arguments,
        "let m = #{}; for i in 0..1000 { m[s + i] = 1; }",
        "let m = #{}; let i = 0; loop { m[\"\" + i] = i; i += 1; }",
        "let a = []; for i in 0..1000 { a.push(blob(1000)); a[i][0] = 1; } hoard(a, 0);",
        "loop { try { let m = #{}; loop { m[s + m.len()] = 1; } } catch {} }",
    ] {
        let script = format!(
            "fn hoard(a, n) {{ a[0] = 1; hoard(a, n + 1) }}
            let calls = 0;
            fn generate(ctx) {{
                calls += 1;
                if calls % 2 == 0 {{ {LONG} {hoard} }}
                #{{ url: \"http://t/\" + calls }}
            }}"
        );
        let mut generator =
            load_with(&script, PATIENT).unwrap_or_else(|e| panic!("{hoard:.60}: {e}"));
        for i in 0..3 {
            // The script goes on where it was.
            let expected = (2 * i + 1).to_string();
            assert_eq!(url(&mut generator).unwrap(), expected, "{hoard:.60}");
            let error = url(&mut generator).expect_err(hoard);
            assert!(
                error.contains(OUT_OF_MEMORY) || error.contains("too large"),
                "{hoard:.60}: {error}"
            );
        }
    }
    let error = load_with(
        &format!("{LONG} {variables} fn generate(ctx) {{}}"),
        PATIENT,
    )
    .err()
    .unwrap()
    .to_string();
    assert!(error.contains(OUT_OF_MEMORY), "{error}");
}

#[test]
fn a_script_that_keeps_too_much_starts_again() {
    let script = format!(
        "let kept = #{{}};
        let calls = 0;
        {LONG}
        fn generate(ctx) {{
            calls += 1;
            kept[s + calls] = 1;
            #{{ url: \"http://t/\" + calls }}
        }}"
    );
    let mut generator = load_with(&script, PATIENT).unwrap();
    for _ in 0..3 {
        for i in 1..=40 {
            let result = url(&mut generator);
            assert_eq!(result, Ok(i.to_string()));
        }
        let error = (0..40).find_map(|_| url(&mut generator).err()).unwrap();
        assert!(error.contains(OUT_OF_MEMORY), "{error}");
    }
}

/// What a script returns or receives is not its memory for ever.
#[test]
fn normal_use_never_runs_out_of_memory() {
    let script = "let s = \"a\"; s.pad(100000, \"a\");
        fn response_config() { #{ body: true } }
        fn on_response(r) { counter += r.body.len(); }
        fn generate(ctx) {
            if counter % 2 == 1 { counter += 1; throw s + counter; }
            #{ url: \"http://t/x\", body: s + counter, headers: [[\"a\", s]] }
        }";
    let mut generator = load_with(script, PATIENT).unwrap();
    for i in 0..500 {
        assert_eq!(url(&mut generator).unwrap(), "x", "{i}");
        generator.on_response(&response(vec![0; 100_001]));
        let error = url(&mut generator).unwrap_err();
        assert!(error.contains("aaa"), "{i}: {error}");
    }
}

/// Dropping, copying and comparing nested values must not overflow the stack.
#[test]
fn nesting_is_harmless() {
    // More than fits on the stack of a thread. Rhai copies the value each time, so
    // the time grows with the square of the depth.
    for wrap in ["[a]", "#{ a: a }"] {
        let script = format!(
            "let a = #{{}};
            for i in 0..3000 {{ a = {wrap}; }}
            let b = a;
            let same = a == b && [a].contains(b);
            print(a);
            debug(a);
            switch a {{ 1 => 1 }}
            #{{ a: a }}.to_json();
            #{{ url: `http://t/${{same}} ${{a.to_string().len() > 6000}}` }}"
        );
        assert_eq!(run(&script).unwrap(), "true true");
    }
    let error = run("let a = [1]; for i in 0..3000 { a = [a]; } throw a;").unwrap_err();
    assert!(error.contains("[[["), "{error}");
    for script in [
        format!("x = {}1{}", "(".repeat(100_000), ")".repeat(100_000)),
        format!("x = {}", "[".repeat(100_000)),
        "`${".repeat(100_000),
        "{".repeat(100_000),
        format!("x = {}1", "-".repeat(100_000)),
        format!("x = 1{}", "+1".repeat(100_000)),
        "if true {} else ".repeat(100_000),
    ] {
        let start = Instant::now();
        assert!(load_with(&script, PATIENT).is_err());
        assert!(start.elapsed() < SOON, "{:.30}", script);
    }
    for recursion in [
        "fn f() { f(); } f();",
        "fn f() { 1 + f() } f();",
        "fn f() { [1].map(|x| f()); } f();",
        "fn f() { try { f(); } catch { f(); } } f();",
    ] {
        let (function, call) = recursion.split_at(recursion.rfind('f').unwrap());
        let script = format!("{function} fn generate(ctx) {{ {call} }}");
        let error = url(&mut load_with(&script, LIMITS).unwrap()).unwrap_err();
        let expected = ["Stack overflow", "took longer"];
        assert!(expected.iter().any(|e| error.contains(e)), "{error}");
    }
}

/// The outcome of a script that runs `statement` in one of the places from where
/// scripts are called, and nothing special in the others.
fn run_in(place: &str, statement: &str) -> Result<String, String> {
    let at = |name| if name == place { statement } else { "" };
    let script = format!(
        r#"{}
        fn init(targets) {{ {} }}
        fn update_targets(targets) {{ {} }}
        fn response_config() {{ {} #{{ headers: true, body: true }} }}
        fn on_response(r) {{ {} }}
        fn generate(ctx) {{ {} #{{ url: "http://t/x" }} }}"#,
        at("load"),
        at("init"),
        at("update_targets"),
        at("response_config"),
        at("on_response"),
        at("generate"),
    );
    let mut generator = load_with(&script, PATIENT).map_err(|e| e.to_string())?;
    generator.on_response(&response(b"ok".to_vec()));
    let targets = Targets::resolve(vec!["http://127.0.0.1:1/".into()], Protocol::Http).unwrap();
    generator.update_targets(targets);
    url(&mut generator)
}

#[test]
fn scripts_reach_nothing_outside() {
    for place in [
        "load",
        "init",
        "update_targets",
        "response_config",
        "on_response",
        "generate",
    ] {
        assert_eq!(run_in(place, "let f = Fn(\"g\");").unwrap(), "x");
        // That the statement is executed there.
        let error = run_in(place, "throw \"executed\";").unwrap_err();
        assert!(error.contains("executed"), "{place}: {error}");
        for (statement, reason) in [
            ("import \"x\" as x;", "import"),
            ("import \"/etc/passwd\" as x;", "import"),
            ("eval(\"1\");", "eval"),
            ("let f = Fn(\"g\").curry(1);", "compile"),
            ("sleep(1);", "sleep"),
            ("sleep(1.5);", "sleep"),
            ("open_file(\"/etc/passwd\");", "open_file"),
            ("env(\"PATH\");", "env"),
        ] {
            let start = Instant::now();
            let error = run_in(place, statement).expect_err(statement);
            assert!(error.contains(reason), "{place}: {statement}: {error}");
            let took = start.elapsed();
            assert!(took < Duration::from_millis(900), "{place}: {statement}");
        }
    }
}

#[test]
fn state_is_kept_and_functions_are_called() {
    let script = r#"
        let calls = 0;
        let seen = [];
        counter += 10;
        fn init(targets) { seen.push("init " + targets[0]); }
        fn update_targets(targets) { seen.push("update " + targets[0]); }
        fn response_config() { #{ headers: true, body: true } }
        fn on_response(r) {
            seen.push(`${r.request_id} ${r.status} ${r.headers["a"]} ${r.body} ${r.error == ()}`);
        }
        fn generate(ctx) {
            calls += 1;
            counter += 1;
            let text = `${calls}${counter} ${ctx.request_id} ${ctx.core_id} ${ctx.session_id == ()} ${targets[0]}`;
            for s in seen { text += "|" + s; }
            #{ url: "http://t/" + text }
        }"#;
    let mut generator = load_with(script, PATIENT).unwrap();
    assert!(generator.wants_responses());
    assert_eq!(
        url(&mut generator).unwrap(),
        "111 7 1 true http://target/|init http://target/"
    );
    generator.on_response(&response(b"ok".to_vec()));
    let targets = Targets::resolve(vec!["http://127.0.0.1:1/".into()], Protocol::Http).unwrap();
    generator.update_targets(targets);
    assert_eq!(
        url(&mut generator).unwrap(),
        "212 7 1 true http://127.0.0.1:1/|init http://target/|3 200 b ok true|update http://127.0.0.1:1/"
    );
}

/// `targets` is replaced, but not what was made from it.
#[test]
fn new_targets_are_taken_if_the_script_can_see_them() {
    const FIXED: &str = r#"fn generate(ctx) { #{ url: "http://t/x" } }"#;
    for (script, taken) in [
        (FIXED.to_string(), false),
        (format!("{FIXED} fn update_targets(targets) {{}}"), true),
        ("fn generate(ctx) { #{ url: targets[0] } }".into(), true),
        (
            "fn generate(ctx) { #{ url: `${targets[0]}?a` } }".into(),
            true,
        ),
        // Not a variable.
        (
            r#"fn generate(ctx) { #{ url: "targets" } } // targets"#.into(),
            false,
        ),
        // Not in a function that is called while the test runs.
        (format!("let base = targets[0]; {FIXED}"), false),
        (
            format!("let base; {FIXED} fn init(targets) {{ base = targets[0]; }}"),
            false,
        ),
        // A parameter of the same name.
        (
            r#"fn first(targets) { targets[0] } fn generate(ctx) { #{ url: first(["a"]) } }"#
                .into(),
            false,
        ),
        // The first ones are all that it sees.
        (
            format!("let base; {FIXED} fn init(first) {{ base = targets[0]; }}"),
            false,
        ),
        // Variables of the same name do not hide it everywhere.
        (
            "fn generate(ctx) { let targets = targets; #{ url: targets[0] } }".into(),
            true,
        ),
        (
            "fn generate(ctx) { if false { let targets = 1; } #{ url: targets[0] } }".into(),
            true,
        ),
        // It is visible in a function that is called like this.
        (
            "fn first() { targets[0] } fn generate(ctx) { #{ url: first!() } }".into(),
            true,
        ),
        (
            format!("let url; {FIXED} fn on_response(r) {{ url = targets[0]; }}"),
            true,
        ),
    ] {
        let changes = load_with(&script, PATIENT).unwrap().target_changes();
        assert_eq!(changes.check().is_ok(), taken, "{script}");
    }
}

/// The same as in the other languages.
#[test]
fn headers_arrive_by_name_or_as_a_list() {
    let load = |config: &str| {
        let script = format!(
            "let seen;
            fn on_response(r) {{ seen = r.headers.to_debug(); }}
            fn generate(ctx) {{ #{{ url: \"http://t/\" + seen }} }}
            {config}"
        );
        load_with(&script, PATIENT)
    };
    let last = r#"#{"set-cookie": "b=2", "via": "c"}"#;
    let all = r#"[["set-cookie", "a=1"], ["set-cookie", "b=2"], ["via", "c"]]"#;
    for (config, expected) in [
        ("", last),
        ("fn response_config() { #{ headers: true } }", last),
        (r#"fn response_config() { #{ headers: "list" } }"#, all),
    ] {
        let mut generator = load(config).unwrap();
        let header = |(name, value): (&str, &str)| (name.to_string(), value.to_string());
        let headers = [("set-cookie", "a=1"), ("set-cookie", "b=2"), ("via", "c")].map(header);
        for (response_headers, expected) in [(Some(headers.to_vec()), expected), (None, "()")] {
            generator.on_response(&ExecutionResult {
                response_headers,
                ..response(Vec::new())
            });
            assert_eq!(url(&mut generator).unwrap(), expected, "{config}");
        }
    }
    for value in [r#""map""#, "1"] {
        let error = load(&format!(
            "fn response_config() {{ #{{ headers: {value} }} }}"
        ));
        let error = error.err().unwrap().to_string();
        assert!(
            error.contains(r#"'headers' must be a boolean or "list""#),
            "{value}: {error}"
        );
    }
}

#[test]
fn a_failed_callback_is_reported_once_by_the_next_generate() {
    let script = "
        fn update_targets(targets) { throw \"no\"; }
        fn generate(ctx) { #{ url: \"http://t/x\" } }";
    let mut generator = load_with(script, PATIENT).unwrap();
    let targets = Targets::resolve(vec!["http://127.0.0.1:1/".into()], Protocol::Http).unwrap();
    generator.update_targets(targets);
    assert!(url(&mut generator).unwrap_err().contains("no"));
    assert_eq!(url(&mut generator).unwrap(), "x");
}

#[test]
fn requests_have_a_size_limit() {
    // An eighth of the memory, in pieces that are allowed.
    let error = run(
        "let s = \"\"; s.pad(65000, \"a\"); let h = []; for i in 0..30 { h.push([\"a\", s]); }
        #{ url: \"http://t/x\", headers: h }",
    )
    .unwrap_err();
    assert!(
        error.contains("too large") || error.contains("exceeds"),
        "{error}"
    );
}

#[test]
fn the_example_runs() {
    let script = include_str!("../examples/scripts/generator.rhai");
    let mut generator = load_with(script, PATIENT).unwrap();
    for i in 0..3 {
        assert_eq!(
            url(&mut generator).unwrap(),
            format!("http://target/?seq={i}&core=1")
        );
    }
}

/// The headers of a request with the given `headers` field, or the error.
fn headers_of(headers: &str) -> Result<Vec<(String, String)>, String> {
    let script = format!("fn generate(ctx) {{ #{{ url: \"http://a/\", headers: {headers} }} }}");
    let result = load_with(&script, PATIENT).unwrap().generate(&context());
    result.map(|spec| spec.headers).map_err(|e| e.0)
}

#[test]
fn headers_can_be_a_map() {
    let owned = |name: &str, value: &str| (name.to_string(), value.to_string());
    // Sorted by name, so that every request is the same.
    assert_eq!(
        headers_of(r#"#{ "X-B": "2", "X-A": "1" }"#).unwrap(),
        [owned("X-A", "1"), owned("X-B", "2")]
    );
    assert_eq!(
        headers_of(r#"[["b", "2"], ["a", "1"]]"#).unwrap(),
        [owned("b", "2"), owned("a", "1")]
    );
    // Numbers are no strings in either form.
    for headers in [
        "#{ a: 1 }",
        r#"#{ a: ["1"] }"#,
        r#"[["a", "1"], #{ b: "2" }]"#,
        r#""a: 1""#,
    ] {
        let error = headers_of(headers).expect_err(headers);
        assert!(error.contains("'headers' must be"), "{headers}: {error}");
    }
}

#[test]
fn a_field_that_nothing_reads_is_an_error() {
    let error = run(r#"#{ url: "http://a/", header: #{} }"#).unwrap_err();
    assert!(error.contains("unknown field 'header'"), "{error}");
    // `()` is how to leave a field out.
    run(r#"#{ url: "http://a/", body: () }"#).unwrap();
}

#[test]
fn the_message_says_which_header_is_wrong() {
    for (headers, part) in [
        (r#"#{ a: "1", b: 2 }"#, "the value of 'b'"),
        (r#"[["a", "1"], ["b"]]"#, "entry [1]"),
        (r#"[["a", "1"], ()]"#, "entry [1]"),
    ] {
        let error = headers_of(headers).expect_err(headers);
        let expected = format!("; {part} is something else");
        assert!(error.contains(&expected), "{headers}: {error}");
    }
}

#[test]
fn a_function_with_another_number_of_parameters_is_an_error() {
    let generate = "fn generate(ctx) { #{ url: \"http://a/\" } }";
    for (functions, expected) in [
        (
            "fn generate() {}",
            "generate() has to be generate(ctx); the number of its parameters is 0, not 1",
        ),
        (
            "fn generate(a, b) {}",
            "generate(ctx); the number of its parameters is 2",
        ),
        ("fn init(a, b) {}", "init() has to be init(targets)"),
        (
            "fn update_targets() {}",
            "has to be update_targets(targets)",
        ),
        ("fn on_response() {}", "has to be on_response(result)"),
        ("fn response_config(x) {}", "has to be response_config()"),
    ] {
        let script = match functions.starts_with("fn generate") {
            true => functions.to_string(),
            false => format!("{generate} {functions}"),
        };
        let error = load_with(&script, LIMITS)
            .err()
            .expect(functions)
            .to_string();
        assert!(error.contains(expected), "{functions}: {error}");
    }
    // Another function of the same name beside the right one is the script's own.
    let both = format!("{generate} fn init(t) {{}} fn init(a, b) {{}}");
    load_with(&both, LIMITS).unwrap();
}

#[test]
fn bodies_are_text_or_bytes() {
    let source = |form: &str| {
        format!(
            r#"let seen = "";
            fn response_config() {{ #{{ body: {form} }} }}
            fn on_response(r) {{ seen = type_of(r.body) + r.body.len(); }}
            fn generate(ctx) {{ #{{ url: "http://t/" + seen }} }}"#
        )
    };
    for (form, expected) in [
        ("true", Some("string3")),
        (r#""bytes""#, Some("blob3")),
        ("false", None),
    ] {
        let mut generator = load_with(&source(form), PATIENT).unwrap();
        assert_eq!(generator.wants_response_bodies(), expected.is_some());
        if let Some(expected) = expected {
            generator.on_response(&response(b"a\xff\0".to_vec()));
            assert_eq!(url(&mut generator).unwrap(), expected);
            // More than its memory: an error, not a part of the body.
            generator.on_response(&response(vec![b'x'; 32 << 20]));
            let error = url(&mut generator).unwrap_err();
            assert!(error.contains("on_response"), "{error}");
        }
    }
    let error = load_with(&source(r#""text""#), PATIENT)
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains(r#"'body' must be a boolean or "bytes""#),
        "{error}"
    );

    // A blob has the limit of arrays. It can be used up to there.
    let used = source(r#""bytes""#).replace("r.body.len()", "r.body.extract(1, 9999).len()");
    let mut generator = load_with(&used, PATIENT).unwrap();
    generator.on_response(&response(vec![0; 10_000]));
    assert_eq!(url(&mut generator).unwrap(), "blob9999");
    generator.on_response(&response(vec![0; 10_001]));
    let error = url(&mut generator).unwrap_err();
    assert!(
        error.contains("at most 10000 bytes, but the body has 10001"),
        "{error}"
    );

    let dns = |form| RhaiGenerator::<netanvil_types::DnsRequestSpec>::new(&source(form), &[]);
    assert!(dns(r#""bytes""#).is_ok() && dns("false").is_ok());
    let error = dns("true").err().unwrap().to_string();
    assert!(error.contains("a DNS response is not text"), "{error}");
}
