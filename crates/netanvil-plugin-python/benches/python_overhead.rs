//! Benchmarks for the Python plugin runtime.
//!
//! Measures per-call generate() overhead, on_response() callback cost,
//! instance creation, and sustained throughput — matching the structure
//! of the main plugin benchmark suite in netanvil-plugin.
//!
//! Run: `cargo bench -p netanvil-plugin-python`

use std::time::{Duration, Instant};

use criterion::measurement::WallTime;
use criterion::{black_box, criterion_group, criterion_main, BenchmarkGroup, Criterion};

use netanvil_plugin_python::PythonGenerator;
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, RequestContext, RequestGenerator, TimingBreakdown,
};

const TARGETS: &[&str] = &[
    "http://api.example.com/users",
    "http://api.example.com/items",
    "http://api.example.com/orders",
];

fn make_context(request_id: u64) -> RequestContext {
    let now = Instant::now();
    RequestContext {
        request_id,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    }
}

fn make_result(request_id: u64, with_headers: bool) -> ExecutionResult {
    let now = Instant::now();
    ExecutionResult {
        request_id,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        timing: TimingBreakdown {
            total: Duration::from_micros(500),
            time_to_first_byte: Duration::from_micros(400),
            ..Default::default()
        },
        status: Some(200),
        bytes_sent: 128,
        bytes_received: 4096,
        response_size: 4096,
        error: None,
        response_headers: if with_headers {
            Some(vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                (
                    "x-session-token".to_string(),
                    "tok-abc123def456".to_string(),
                ),
                ("X-Request-ID".to_string(), format!("{request_id}")),
                ("X-Cache".to_string(), "HIT".to_string()),
            ])
        } else {
            None
        },
        response_body: None,
    }
}

fn targets() -> Vec<String> {
    TARGETS.iter().map(|s| s.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Per-call generate() overhead
// ---------------------------------------------------------------------------

fn bench_python_generate(c: &mut Criterion) {
    let script = include_str!("../../netanvil-plugin/examples/scripts/generator.py");
    let mut gen: PythonGenerator<HttpRequestSpec> =
        PythonGenerator::new(script, &targets()).expect("Python init failed");
    let mut id = 0u64;

    c.bench_function("python_generate", |b| {
        b.iter(|| {
            id += 1;
            let ctx = make_context(id);
            black_box(gen.generate(&ctx).unwrap());
        })
    });
}

// ---------------------------------------------------------------------------
// on_response() per-call overhead
// ---------------------------------------------------------------------------

/// Measure `on_response`. That includes the time for making its argument, which is
/// most of it if the script is not called at all.
fn bench_percall<G: RequestGenerator>(
    group: &mut BenchmarkGroup<WallTime>,
    name: &str,
    gen: &mut G,
    with_headers: bool,
) {
    assert!(gen.wants_responses(), "{name} should want responses");
    let mut id = 0u64;
    group.bench_function(name, |b| {
        b.iter(|| {
            id += 1;
            // All responses between two requests share the time limit of one
            // call. Without any request, they would soon be skipped. It also
            // fails if a response was not handled.
            if id.is_multiple_of(1000) {
                assert!(gen.generate(&make_context(id)).is_ok());
            }
            gen.on_response(black_box(&make_result(id, with_headers)));
        })
    });
}

fn bench_on_response_percall(c: &mut Criterion) {
    let mut group = c.benchmark_group("python_on_response_percall");

    // Minimal (no headers)
    let script_minimal =
        include_str!("../../netanvil-plugin/examples/scripts/response_handler_minimal.py");
    let mut gen_minimal: PythonGenerator<HttpRequestSpec> =
        PythonGenerator::new(script_minimal, &targets()).expect("Python init");
    bench_percall(&mut group, "minimal", &mut gen_minimal, false);

    // With headers
    let script_headers = include_str!("../../netanvil-plugin/examples/scripts/response_handler.py");
    let mut gen_headers: PythonGenerator<HttpRequestSpec> =
        PythonGenerator::new(script_headers, &targets()).expect("Python init");
    bench_percall(&mut group, "with_headers", &mut gen_headers, true);

    group.finish();
}

// ---------------------------------------------------------------------------
// Instance creation (one-time cost)
// ---------------------------------------------------------------------------

fn bench_instance_creation(c: &mut Criterion) {
    let mut group = c.benchmark_group("python_instance_creation");
    let tgts = targets();

    // Without on_response
    let gen_script = include_str!("../../netanvil-plugin/examples/scripts/generator.py");
    group.bench_function("no_on_response", |b| {
        b.iter(|| {
            black_box(PythonGenerator::<HttpRequestSpec>::new(gen_script, &tgts).unwrap());
        })
    });

    // With on_response + response_config
    let resp_script = include_str!("../../netanvil-plugin/examples/scripts/response_handler.py");
    group.bench_function("with_on_response", |b| {
        b.iter(|| {
            black_box(PythonGenerator::<HttpRequestSpec>::new(resp_script, &tgts).unwrap());
        })
    });

    group.finish();
}

// ---------------------------------------------------------------------------
// Throughput (sustained 1000-call batches)
// ---------------------------------------------------------------------------

fn bench_throughput(c: &mut Criterion) {
    let mut group = c.benchmark_group("python_throughput_1000_calls");
    group.sample_size(50);

    // Generate only
    let gen_script = include_str!("../../netanvil-plugin/examples/scripts/generator.py");
    let mut gen: PythonGenerator<HttpRequestSpec> =
        PythonGenerator::new(gen_script, &targets()).unwrap();

    group.bench_function("generate_only", |b| {
        b.iter(|| {
            for i in 0..1000u64 {
                let ctx = make_context(i);
                black_box(gen.generate(&ctx).unwrap());
            }
        })
    });

    // Generate + on_response (minimal)
    let resp_script =
        include_str!("../../netanvil-plugin/examples/scripts/response_handler_minimal.py");
    let mut gen_resp: PythonGenerator<HttpRequestSpec> =
        PythonGenerator::new(resp_script, &targets()).unwrap();

    group.bench_function("generate_plus_on_response", |b| {
        b.iter(|| {
            for i in 0..1000u64 {
                let ctx = make_context(i);
                black_box(gen_resp.generate(&ctx).unwrap());
                let result = make_result(i, false);
                gen_resp.on_response(black_box(&result));
            }
        })
    });

    // Generate + on_response (with headers)
    let resp_hdr_script =
        include_str!("../../netanvil-plugin/examples/scripts/response_handler.py");
    let mut gen_resp_hdr: PythonGenerator<HttpRequestSpec> =
        PythonGenerator::new(resp_hdr_script, &targets()).unwrap();

    group.bench_function("generate_plus_on_response_headers", |b| {
        b.iter(|| {
            for i in 0..1000u64 {
                let ctx = make_context(i);
                black_box(gen_resp_hdr.generate(&ctx).unwrap());
                let result = make_result(i, true);
                gen_resp_hdr.on_response(black_box(&result));
            }
        })
    });

    group.finish();
}

// ---------------------------------------------------------------------------
// wants_responses() cost (should be effectively zero — cached bool)
// ---------------------------------------------------------------------------

fn bench_wants_responses(c: &mut Criterion) {
    let script = include_str!("../../netanvil-plugin/examples/scripts/response_handler.py");
    let gen: PythonGenerator<HttpRequestSpec> =
        PythonGenerator::new(script, &targets()).expect("Python init");

    c.bench_function("python_wants_responses_check", |b| {
        b.iter(|| {
            black_box(gen.wants_responses());
        })
    });
}

criterion_group!(
    benches,
    bench_python_generate,
    bench_on_response_percall,
    bench_instance_creation,
    bench_throughput,
    bench_wants_responses,
);
criterion_main!(benches);
