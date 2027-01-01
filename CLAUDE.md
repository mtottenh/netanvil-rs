# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build and Development Commands

```bash
cargo build              # Build the default members (all but the lua54, v8 and python plugins)
cargo build --release    # Optimized build
cargo test               # Run all tests of the default members
cargo test -p netanvil-core # Run tests for a specific crate
cargo check              # Type-check without building
cargo fmt                # Format code
cargo clippy             # Lint
cargo test test_name -- --exact     # Run a specific test
cargo test -- --nocapture           # Tests with stdout
cargo run --bin netanvil-cli -- [args] # Run CLI
```

## Architecture

**Read `docs/architecture.md` for the full design.** Key points:

### Runtime: compio (thread-per-core, io_uring)

- Hot-path code is `!Send`. Use `Rc<RefCell<...>>` for per-core state, NOT `Arc<Mutex<...>>`.
- Cross-core communication via `flume` channels, plus a few atomics (drop counters, the request permit).
- Each I/O worker core runs its own compio runtime with its own io_uring instance.
- HTTP runs hyper directly on compio sockets (not tokio).
- Timer, coordinator and workers take the time and every wait from `netanvil-clock` (`now()`, `since()`, `sleep()`, `timeout()`, `blocking::*`, `owned::*`), never from `Instant::now()`, `std::thread::sleep`, `compio::time` or a flume timeout. Clippy denies those in the libraries of core, net and the protocol crates; an exception needs `#[allow(clippy::disallowed_methods, reason = "...")]`.
- The engine starts its threads with `netanvil_clock::thread` (`spawn_owned` for the timer, `spawn_event_loop` for a worker), so that a test can run all of them on its own thread.
- The control plane (leader, API and agent servers) uses tokio and axum.

### System Structure (N:M Timer Thread Model)

```
Coordinator (main thread, synchronous loop, one tick per control interval: at least 1s, default 3s)
  ├── ControlLoop (Box<dyn RateController>: static, step, adaptive arbiter; hold and release)
  ├── Limits (max_requests, error and byte limits that end the test)
  ├── SaturationDetector (backpressure, scheduling delays, stalled workers)
  ├── AggregateMetrics (merged from per-core snapshots)
  └── TimerThreadHandle + IoWorkerHandles

Timer Thread (a physical core of its own, synchronous, hands requests out up to 1 ms before they are due, in rounds of 250 us)
  ├── Scheduler[0..N] (one per I/O worker, min-heap dispatch)
  └── Bounded fire channels → I/O workers

I/O Worker (per-core, compio runtime, !Send)
  ├── RequestGenerator (creates the request spec of the protocol — native or plugin)
  ├── RequestTransformer (modifies the spec, Rc-shared)
  ├── RequestExecutor (protocol client, Rc-shared with spawned tasks)
  └── MetricsCollector (HDR histogram, Rc-shared with spawned tasks)
```

### Crate Structure

- `netanvil-types` — Traits, data types, `TestConfig` with its one JSON form and validation, the reader for tests of older releases (`old_format`), pass/fail criteria, the facts about protocols and plugin types (`kinds`). No async runtime or channels.
- `netanvil-proto` — Messages between leader, agents and API clients, and the one form of results: at the end, as a live view, and for Prometheus. Depends on types and metrics.
- `netanvil-topology` — CPUs, cores and their kinds, last-level caches, NUMA domains, sockets, affinity. Facts only, no placement policy. Depends on no other crate of the workspace.
- `netanvil-clock` — The clock of the threads that send requests: what time it is, every wait, of tasks and of whole threads, and how those threads are started. With the feature `sim`, for tests only, a thread can be put on a simulated clock that jumps to the next thing that is due; the threads that are started there become tasks of it. Depends on no other crate of the workspace, only on compio and flume.
- `netanvil-sampling` — Samplers for value distributions.
- `netanvil-metrics` — HDR histogram metrics collector and aggregation. Depends on types and hdrhistogram.
- `netanvil-core` — Engine, Coordinator, timer thread, I/O workers, rate controllers. Depends on types, metrics, topology and compio.
- `netanvil-http` — HTTP executor (hyper + rustls), generator and transformers. Depends on compio.
- `netanvil-net` — Connection layer shared by TCP, UDP, DNS and Redis. Its connection pool is used by TCP and Redis; HTTP uses its error classification and its rule for reusing connections. Depends on compio.
- `netanvil-tcp`, `netanvil-udp`, `netanvil-dns`, `netanvil-redis` — One protocol each.
- `netanvil-events` — Per-request event log (Arrow IPC).
- `netanvil-serve` — How the network services listen, authenticate and limit their clients, and the form of their answers (axum, rustls). Makes `GET /docs` from the routes of a service. Depends on no other crate of the workspace. Every service has to be run by it. With the feature `testing`, a service can be asked over connections in memory (`Local`).
- `netanvil-certs` — Certificates of a cluster: CA, requests, lifetimes, files that only their owner can read (rcgen, rustls, x509-parser). Depends on serve.
- `netanvil-login` — Login at a leader: list of users, proofs of identity behind a trait (SSH keys), issuer of short-lived certificates. Depends on certs and serve.
- `netanvil-api` — What a running test answers to, for `test --api-port` and the agent (axum). Converts results into the form of proto. Depends on types, topology, metrics, core, proto and serve.
- `netanvil-runner` — The only crate that turns a `TestConfig` into a running test. Depends on core, protocols and plugins.
- `netanvil-agent` — Remotely controlled node. Runs its tests through a `TestRunner`: the real one, or with the feature `testing` one whose tests follow a script. Depends on runner, api, proto and serve.
- `netanvil-distributed` — Leader (HTTP-based multi-node). Depends on core, metrics, proto and serve; must not depend on the runner, protocol or plugin crates.
- `netanvil-plugin` — Plugin system: WASM, Rhai, the generator of hybrid plugins, limits of all plugins. Depends on wasmtime and rhai.
- `netanvil-plugin-luajit` — Lua plugins, per-request and hybrid, with LuaJIT. Depends on mlua.
- `netanvil-plugin-lua54` — The same with Lua 5.4, built from netanvil-plugin-luajit with the feature `lua54`. Not in default-members (link conflict with LuaJIT).
- `netanvil-plugin-v8` — JavaScript per-request generator. Not in default-members; enabled with `--features v8`.
- `netanvil-plugin-python` — Python per-request generator: CPython through `pyo3-ffi`, one interpreter per instance, not confined. Not in default-members; enabled with `--features python`, needs Python 3.12 or later with headers (`PYO3_PYTHON` selects one).
- `netanvil-test-servers` — Loopback servers for tests, including ones that record what they receive. Its module `model` is a target without a socket, behind `RequestExecutor`, for tests of the engine on a simulated clock.
- `netanvil-dashboard` — Live view of a test in the terminal: model, screens, keys and the terminal itself (ratatui without a backend). Depends on types and proto; must not depend on the engine or the network.
- `netanvil-cli` — CLI entry point. Depends on clap.

### Core Traits (in netanvil-types)

Hot-path traits (per-core, `!Send` except RequestScheduler):
- `RequestScheduler: Send` — `fn peek(&self) -> NextRequest`, `fn next_request_time(&mut self) -> Option<Instant>`, `fn update_rate(&mut self, rps, now)` (Send for timer thread)
- `RequestGenerator` — `fn generate(&mut self, context: &RequestContext) -> Result<Self::Spec, GenerateError>` (an error sends nothing and is counted as a generator error)
- `RequestTransformer` — `fn transform(&self, spec: Self::Spec, context: &RequestContext) -> Self::Spec`
- `RequestExecutor` — `fn execute(&self, spec: &Self::Spec, context: &RequestContext) -> impl Future<Output = ExecutionResult>`
- `MetricsCollector` — `fn record(&self, result: &ExecutionResult)`, `fn record_generator_error(&self, error)`, `fn snapshot(&self) -> MetricsSnapshot`

Control-plane trait:
- `RateController` — `fn update(&mut self, summary: &MetricsSummary) -> RateDecision`, `fn current_rate(&self) -> f64`

### Key Design Principles

1. **Shared-nothing workers.** All hot-path state is duplicated per core.
2. **N:M timer thread model.** Dedicated timer thread owns schedulers and hands requests out early; I/O workers start them on time.
3. **No `Send + Sync` on hot-path traits** (except `RequestScheduler` for timer thread). Thread-per-core means `Rc`, not `Arc`.
4. **Coordinated omission prevention.** Every `RequestContext` has `intended_time` and `actual_time`.
5. **Composable metrics.** `AggregateMetrics::merge()` is associative+commutative — works for both local core aggregation and distributed node aggregation.
6. **Plugin transparency.** Plugin generators implement `RequestGenerator` — I/O workers don't know or care if generation is native or scripted.

### Extension Pattern

Every advanced feature is a new trait implementation or a decorator:
- Rate control on a new kind of rule → `impl Constraint` (threshold and setpoint/PID constraints under the `Arbiter`)
- Plugin generators → `impl RequestGenerator` (WASM, Lua, Hybrid, Rhai)
- Profiling or tracing → decorator wrapping `RequestExecutor`
- Distributed mode → `DistributedCoordinator` (HTTP-based, in netanvil-distributed)

### Testing

- Unit tests colocated with implementation
- Async tests of hot-path code use `#[compio::test]`; those of the leader and the control APIs use tokio
- Tests of what a leader, an agent or the control API does and when pause the clock of tokio (`#[tokio::test(start_paused = true)]`, or the `World` of `crates/netanvil-agent/tests/paused/agent.rs`) and assert exact times: the agent runs scripted tests that send nothing (`netanvil_agent::testing::FakeRunner`), requests go over connections in memory (`netanvil_serve::Local`), the leader's queue reaches its agents with `TestQueue::run_scheduler_with`. They are in `tests/paused/` of agent and distributed and in `api_behavior.rs`. Tests about the load itself keep real agents and targets
- Tests of timing do not sleep: they put their thread on a simulated clock (`netanvil_clock::sim`, feature `sim` in dev-dependencies only) and assert exact times and counts. `Sim::start()` for a synchronous loop (timer, coordinator), with what comes from outside scheduled by `Sim::at`/`every`; `sim::run(async { ... })` for tasks of a worker
- A whole test runs on a simulated clock too: `Sim::start()`, then `GenericTestBuilder::run()` on the thread of the test, with `cores` given and executors that need no socket, such as the target of `netanvil_test_servers::model`. A thread that is to be slow sleeps with `blocking::sleep`
- Only tests that need threads of the system, real sockets, the kernel or CPU time use the real clock
- The examples in README.md, docs/*.md and man/ are tested by `netanvil-cli` (`src/doc_tests.rs`), Markdown links by `tests/doc_links.rs`
- Manual mock implementations for traits (no mockall needed — traits are simple)
- Integration tests in `tests/` directory of each crate

### Error Handling

- `thiserror` for error definitions
- `Result` propagation throughout
- `tracing` for logging
