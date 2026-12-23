# Architecture

This document describes the design of netanvil-rs for contributors and people
integrating with it. It covers the runtime model, how threads communicate, and
where to find things in the source. It does not reproduce type definitions or
function signatures — read the source or run `cargo doc --open` for that.

## Design principles

**Shared-nothing, thread-per-core.** Each CPU core runs an independent I/O
worker with its own connection pool, metrics collector, and request generator.
No state is shared between cores during a test. The only cross-core
communication is periodic metrics snapshots sent to a coordinator via channels.

**Separated timing and I/O.** A dedicated timer thread owns all per-worker
request schedulers and dispatches fire events through bounded channels. The
timer runs a synchronous spin-loop for microsecond-precision scheduling. I/O
workers receive fire events and execute requests — they have no scheduling
logic. This separation means an I/O worker stalling on a slow response does
not affect the timing accuracy of other workers.

**Coordinated omission prevention.** Every request carries an `intended_time`
(when it should have been sent) and an `actual_time` (when it was dispatched).
Latency is measured from the intended time, so queuing delays are always
visible in the percentile distribution.

**Traits for extensibility.** The hot-path pipeline (generate, transform,
execute, record) and the control plane (rate control, node discovery) are
defined as traits in `netanvil-types`. Advanced features are trait
implementations or decorators — PID control, plugin generators, connection
policies, distributed coordination, and profiling all extend the system
without modifying core types.

## Runtime

NetAnvil uses [compio](https://github.com/compio-rs/compio), a
completion-based async runtime. On Linux it uses io_uring for all network I/O.
On macOS and Windows it falls back to kqueue and IOCP respectively (adequate
for development, but production performance requires Linux).

compio is thread-per-core: each I/O worker runs its own event loop on a pinned
core. Tasks are `!Send`, so per-core state uses `Rc<RefCell<...>>` instead of
`Arc<Mutex<...>>`. Cross-core communication goes through `flume` channels.

For HTTP, `netanvil-http` runs hyper's HTTP/1.1 and HTTP/2 connections directly
on compio sockets. It opens and pools the connections itself: that way each
request can report how long its name resolution, TCP connect and TLS handshake
took and which of them failed, and connection limits and policies are exact. TLS
is rustls, which supports TLS 1.2 and 1.3 with ECDHE and AEAD cipher suites, but
nothing older (no TLS 1.0 or 1.1, CBC suites, or RSA and DHE key exchange);
certificates and trusted roots are loaded once, when the test is prepared.
Requests that need the same host name at the same time share one lookup. HTTP/1.1 connections carry one request at a time and are reused most
recently used first. All HTTP/2 requests of a core to one target share one
connection.

compio comes from a fork with linked SQE support for io_uring (see the
`[patch.crates-io]` section in the workspace `Cargo.toml`), which
`netanvil-test-server` uses.

## Thread model

A running test has three kinds of threads:

```mermaid
graph TB
    subgraph coord["Coordinator (main thread, one tick per control interval)"]
        RC["RateController"]
        AM["AggregateMetrics"]
        SD["SaturationDetection"]
    end

    subgraph timer["Timer Thread (own core, spin-loop)"]
        HEAP["Min-heap of<br/>per-worker schedulers"]
    end

    subgraph workers["I/O Workers (cores 1..N, compio)"]
        W0["Worker 0"]
        W1["Worker 1"]
        WN["Worker N"]
    end

    coord -- "UpdateRate / Stop" --> timer
    timer -- "ScheduledRequest<br/>bounded channel" --> W0
    timer -- "ScheduledRequest" --> W1
    timer -- "ScheduledRequest" --> WN
    W0 -- "MetricsSnapshot" --> coord
    W1 -- "MetricsSnapshot" --> coord
    WN -- "MetricsSnapshot" --> coord
```

The **coordinator** runs on the main thread as a synchronous loop with one tick
per control interval (at least 1 second). Each tick it drains metrics snapshots from workers, feeds a
`MetricsSummary` to the rate controller, and sends the resulting target RPS to
the timer thread. It also handles external commands (from the control API or
distributed leader) and computes saturation assessments. The coordinator holds
a `Box<dyn RateController>`, selected at startup based on CLI flags or config.

The **timer thread** runs without an async runtime. It owns one
`RequestScheduler` per I/O worker and keeps a min-heap of the next request time
of each. It sleeps on its command channel until shortly before the next request
is due and spins for the rest, so dispatch is precise and commands still take
effect immediately at low rates. When a request is due, it sends a
`ScheduledRequest` through a bounded channel (capacity 1024, roughly 10 ms of
buffering at 100K RPS). If the channel is full, the request is dropped and an
atomic counter is incremented — the coordinator reads this counter each tick
for backpressure detection. Target updates, header updates and stop messages use
a separate unbounded channel per worker, so an overloaded worker cannot block
the timer thread.

Each **I/O worker** runs a compio event loop. On receiving a request, it calls
the generator, applies the transformer, then spawns a compio task to execute the
request and record metrics. Generation and transformation are synchronous (run on
the event loop); execution and recording are async (run as `!Send` tasks on the
same core). Hundreds of requests can be in-flight concurrently on a single core
without blocking the event loop.

The worker starts requests in small batches and gives way to the runtime after
each. It takes no further requests until all tasks of the last batch have run.
An overloaded worker therefore keeps completing requests, and the excess stays
in the bounded channel, where it is dropped and counted. Metrics snapshots go out
on a fixed cadence, whether requests arrive or not.

### Threads and CPUs

The CPUs the process may use (its affinity mask) are assigned in order: the
first to the timer thread, then one per I/O worker, then one to the coordinator.
Threads that do not get a CPU of their own are not pinned. The calling thread
gets its original affinity back when the test ends.

### Life of a test

1. The configuration is validated and the rate controller is built.
2. The workers start and build their pipelines. The schedule starts only when
   all of them are ready, so setup time is not measured. Constant-rate workers
   are staggered by a fraction of their interval; Poisson workers have
   independent random streams. The test fails if the workers are not ready
   after 30 seconds, if it is stopped before that, or if whoever asked for a
   ready signal is gone.
3. The timer thread dispatches requests until the test ends or is stopped. If it
   is behind then, it first dispatches everything that is already due.
4. Workers complete what was dispatched. After the drain timeout (default:
   slightly more than the request timeout, at most 10 seconds), unfinished
   requests are cancelled and reported as abandoned, and connections are closed.
   UDP and DNS datagrams without a reply by then count as lost.

Every dispatched request ends up in exactly one of three counters: completed,
dropped at the in-flight limit, or abandoned. A panic while executing a request
counts as an error of that request. If a worker (including its metrics) or the
timer thread itself fails, the other threads are stopped at once and the test
returns an error.

Requests that were due during the configured warmup period reach the rate
controller but are left out of the results, however late they complete. The
reported duration and rates cover only the time after the warmup.

### Saturation

Each tick, and once for the whole test, the load is assessed:

- **Client**: requests are not dispatched at the target rate, are dropped before
  a worker takes them, or start late. More CPUs or nodes help.
- **Server**: errors, a high service time, drops at the in-flight limit, no
  answers for much longer than usual while requests pile up, or (for the whole
  test) more than 5% of the requests unfinished at the end. `server_signals`
  tells which. More client capacity does not help.

Two of these signals can have a harmless cause. A slow but healthy server
reaches the in-flight limit if rate × latency exceeds it, so if that is the only
signal, the report and a one-time warning say so and suggest a higher limit.
Requests can also be unfinished because the drain timeout is short compared to
the latency.

### In-flight limit

Each worker limits its concurrent requests. Requests beyond the limit are
dropped and counted, which bounds memory when a target stops answering. The
default allows for rate × request timeout / workers, but at least 1,024 and at
most 4,096 per worker. A stalled HTTP request takes about 40 KB, so that is up
to 170 MB per worker. If the rate can be changed from outside, the upper bound
applies. `unlimited` turns the limit off.

## Request pipeline

Each I/O worker runs the same pipeline per request:

1. **Generate** — `RequestGenerator::generate()` produces a protocol-specific
   request spec (HTTP, TCP, UDP, DNS, or Redis). Generators may be native Rust
   or a plugin runtime (Lua, WASM, V8, Rhai). When a generator returns an error,
   the worker counts it with `MetricsCollector::record_generator_error()` and
   sends nothing; the remaining steps are skipped.

2. **Transform** — `RequestTransformer::transform()` modifies the spec. Used
   for injecting headers, applying connection policies, or bandwidth
   throttling.

3. **Execute** — `RequestExecutor::execute()` sends the request and awaits the
   response. Returns an `ExecutionResult` with timing breakdown, status, and
   any error.

4. **Record** — `MetricsCollector::record()` logs the result into two HDR
   histograms, one sample each, and increments counters.

The histograms answer different questions:

- **Response time** runs from the intended send time to completion. This is what
  is reported as "latency". It includes delays inside the client, so it is free
  of coordinated omission.
- **Service time** runs from the start of execution to completion. It shows the
  target alone. A large gap between the two means that the client is the
  bottleneck.

Rate controllers use the response time. If the client cannot keep up, a further
increase would not reach the target, so backing off is the safe reaction; the
service time would look healthy and invite an increase. Values above one hour
are recorded as one hour and counted. Timeouts and requests that failed before
they were sent, for example because the target refused the connection, are
counted, but are in neither histogram: their duration says nothing about how fast
the target answers.

All four traits are defined in `netanvil-types`. They are `!Send` (except
`RequestScheduler`, which must be `Send` because schedulers are created on the
main thread and moved to the timer thread). The traits use `&self` with
interior mutability where shared across spawned tasks (executor, metrics) and
`&mut self` where owned exclusively (generator).

## Rate control

The coordinator selects a rate controller at startup. The controller receives a
`MetricsSummary` each tick and returns a `RateDecision` (target RPS and next
update interval). Implementations in `netanvil-core/src/controller/`:

- **Static** — constant RPS, adjustable from the API.
- **Step** — time-based rate changes from a predefined schedule.
- **Adaptive** (`Arbiter`) — raises the rate until a constraint objects.

`build_rate_controller` validates the `RateConfig` and returns an error for one
that cannot work.

Each constraint of the adaptive controller watches one metric and returns a
request: allow growth, slow it down, hold, cut by a factor, or track a rate. The
arbiter applies the lowest one and owns everything that concerns the rate as a
whole: growth, cooldown, rate-change limits, the known-good floor, and waiting
for one feedback delay between cuts. There are two kinds of constraints:

- **Threshold** — additive or multiplicative increase and multiplicative
  decrease around a limit, which is absolute or a multiple of the latency
  measured during warmup.
- **Setpoint** — a PID loop in velocity form on the logarithm of the rate,
  starting from the rate that was actually applied. It therefore has no
  integral that could wind up while another constraint is in control. Gains are
  configured, or derived from the response to a step of the rate near the
  setpoint (SIMC rules).

The error, timeout and drop fractions are judged by an exact binomial test on as
many recent windows as it takes to be conclusive (`evidence.rs`). At a few
requests per second a single failure is above any useful limit, and cutting the
rate for it would make the next one look worse still.

Policies are defined in time, not in control ticks, so the control interval does
not change what a configuration means. Measurements that a window does not
contain are `None` in `MetricsSummary`: a controller holds the rate through short
gaps and never raises it without evidence that the target is healthy.
`ControlTiming` tells it how old measurements are and how long a request may take.
`tests/closed_loop_control.rs` and `tests/closed_loop_robustness.rs` run the
controllers against simulated targets, and `tests/any_valid_config.rs` checks
random configurations with random metrics.

External signals can feed into the rate controller via two paths: a pull-based
HTTP poller (`--response-signal`) or push-based delivery through `PUT /signal`
on the control API. Both inject named values into `MetricsSummary` for
constraints with an external metric. A pushed value stays current for 9 seconds
(`SignalStore`).

## Saturation detection

Each coordinator tick, the system classifies the test state as `Healthy`,
`ClientSaturated`, `ServerSaturated`, or `BothSaturated`. Client saturation is
detected from backpressure drops (fire channel full), scheduling delay
(from the intended time to the start of execution), and too few dispatched
requests. Server saturation is detected from failed, slow, withheld and
unanswered requests, see [Saturation](#saturation).

## Protocols

NetAnvil supports multiple protocols, each implemented as a set of trait
implementations (generator, transformer, executor) in its own crate:

| Protocol | Crate | Executor |
|----------|-------|----------|
| HTTP/1.1, HTTP/2 | `netanvil-http` | hyper on compio sockets, rustls |
| TCP | `netanvil-tcp` | compio-net, with framing (raw, length-prefix, delimiter, fixed) |
| UDP | `netanvil-udp` | compio-net, with loss tracking |
| DNS | `netanvil-dns` | UDP with TCP retry, wire-format encoding/decoding |
| Redis | `netanvil-redis` | TCP-based RESP protocol |

The protocol is selected by the URL scheme (`http://`, `tcp://`, `udp://`,
`dns://`, `redis://`). `netanvil-runner` is the only place that chooses the
generator, transformer and executor for a `TestConfig`. The CLI's `test`
command and the agent both call it, so a configuration runs the same way in
either. Before the test counts as started it validates the configuration,
resolves host names, and loads the plugin and TLS files; any failure is
returned to the caller.

## Plugin system

Plugins implement `RequestGenerator` and replace the default native generator.
The I/O worker does not know whether generation is native or scripted — it
calls `generator.generate(context)` either way. Plugins are instantiated
per-core (one instance per I/O worker) to maintain the shared-nothing model.
Every runtime reads the script's output through the `OutputFields` trait and
every protocol turns that output into its request through `PluginSpec`, so a new
runtime supports all protocols at once.

| Runtime | Crate | Notes |
|---------|-------|-------|
| Hybrid Lua | `netanvil-plugin` | Lua `configure()` runs once, native Rust hot path |
| LuaJIT | `netanvil-plugin-luajit` | Per-request scripting via `generate(ctx)` |
| Lua 5.4 | `netanvil-plugin-lua54` | Same API, excluded from default build (link conflict with LuaJIT) |
| WASM | `netanvil-plugin` | Compiled module via wasmtime |
| Rhai | `netanvil-plugin` | Embedded Rust-native scripting |
| V8 JavaScript | `netanvil-plugin-v8` | Feature-gated (`--features v8`) due to binary size |

See [plugins.md](plugins.md) for the user-facing plugin guide.

## Control API

There are two axum-based HTTP servers:

**Standalone control server** (`netanvil-api`) — started with `--api-port`
during a local test. Exposes live metrics, mid-test rate changes, target/header updates, and signal
injection.

**Agent server** (`netanvil-agent`) — started with `netanvil-cli agent`. A long-lived process
that accepts test commands from a distributed leader or manual operator. Same
endpoints, plus `POST /test/start` and `POST /stop` for lifecycle management.
`POST /test/start` answers once the test is running: 400 with the reason if the
configuration cannot run on this node, 409 if a test is already running. A test
that is not running after 30 seconds, or whose client goes away before that, is
abandoned: it generates no load and the node is free for the next one. A panic
ends the test, not the agent. After a failure `GET /test/result` returns 404 with
the reason.

Key endpoints: `GET /metrics`, `GET /metrics/prometheus`, `PUT /rate`,
`PUT /targets`, `PUT /headers`, `PUT /signal`, `GET /info`, `GET /status`.
Rates sent to `PUT /rate` and `PUT /hold` must be 0, which pauses the load, or
within the limits that apply to a test configuration.
TLS with client certificate verification is supported for distributed
deployments.

The API and test engine communicate through `Arc<Mutex<SharedState>>`. The
coordinator writes metrics and status each tick via its progress callback; API
handlers read from it. Push signals flow the other direction.

## Distributed testing

The leader validates a test when it is submitted and rejects it with a precise
error instead of queueing it. What only an agent can check, such as loading the
plugin, is reported by the agent when the leader starts the test.

Every agent has to take part. If one cannot be reached or does not start the
test, the leader stops it on the others and the test fails with an error that
names those agents and their reasons. Running on fewer nodes than asked for would
give results that look valid but are not comparable. The leader waits longer for
an answer (40 seconds) than an agent takes to give up on a start, so an agent
never generates load for a leader that no longer listens.

An agent's share of a very low rate can be too small to schedule. It then gets a
rate of 0 and waits until its share is large enough.

Multiple nodes can coordinate as a test cluster without modifying any core
types. The pattern is recursive: a `DistributedCoordinator` wraps remote agent
nodes the same way the local `Coordinator` wraps I/O workers.

```mermaid
graph TB
    subgraph leader["Leader Node"]
        DC["DistributedCoordinator"]
        DRC["RateController"]
        DC --- DRC
    end

    subgraph agents["Agent Nodes"]
        A["Agent A<br/>(full local stack)"]
        B["Agent B<br/>(full local stack)"]
        C["Agent C<br/>(full local stack)"]
    end

    DC -- "POST /test/start, PUT /rate" --> A
    DC -- "POST /test/start, PUT /rate" --> B
    DC -- "POST /test/start, PUT /rate" --> C
    A -- "GET /metrics" --> DC
    B -- "GET /metrics" --> DC
    C -- "GET /metrics" --> DC
```

Each tick the leader discovers nodes, fetches metrics from each agent,
aggregates them, runs its rate controller on the aggregate, and distributes the
resulting RPS to agents weighted by core count. Agents report cumulative
counters. `NodeWindows` turns them into what the nodes that answered have done
since the last tick, also when an agent restarts or was away, and takes the
highest percentile of any node. The distributed layer is defined by three traits
(`NodeDiscovery`, `MetricsFetcher`, `NodeCommander`) in `netanvil-types`, with
HTTP implementations in `netanvil-distributed`. mTLS variants exist for
secured clusters.

## Crate structure

```
netanvil-types          Traits, data types, TestConfig parsing and validation.
netanvil-proto          Leader/agent messages and mTLS setup.
netanvil-sampling       Distribution sampling and lifecycle counters.
netanvil-metrics        HDR histogram metrics collector and aggregation.
netanvil-core           Engine, coordinator, timer thread, I/O workers, rate controllers.
netanvil-http           HTTP executor (compio + hyper + rustls), generator, transformers.
netanvil-net            Connection pool, buffered reads and error classification
                        shared by the TCP, UDP, DNS and Redis executors.
netanvil-tcp            TCP executor with framing strategies.
netanvil-udp            UDP executor with loss tracking.
netanvil-dns            DNS executor with wire-format codec.
netanvil-redis          Redis executor (RESP protocol).
netanvil-events         Per-request Arrow IPC event logging.
netanvil-api            Control API of a running test (axum).
netanvil-distributed    Distributed coordinator (HTTP-based multi-node).
netanvil-plugin         Plugin system core (WASM, Rhai, Hybrid Lua).
netanvil-plugin-luajit  LuaJIT per-request generator.
netanvil-plugin-lua54   Lua 5.4 per-request generator (excluded from default build).
netanvil-plugin-v8      V8 JavaScript generator (feature-gated).
netanvil-test-servers   Embeddable TCP/UDP/DNS servers and request recorders for testing.
netanvil-runner         Turns a TestConfig into a running test.
netanvil-agent          Remotely controlled node: runs tests on request.
netanvil-cli            CLI entry point.
```

Dependencies flow in one direction:

```
types ── proto
  └───── metrics ── core
core, protocol crates, plugin crates, events ── runner
core, proto ── api
runner, api, proto ── agent
core, proto ── distributed
everything ── cli
```

`netanvil-distributed` must not depend on `runner` or on any protocol or plugin
crate: the leader only validates and forwards a test. `cargo tree -p
netanvil-distributed -e normal` shows whether that holds.

## Extension points

Every feature is a trait implementation, a decorator, or a new coordinator
layer:

- New rate control strategy → `impl RateController`
- New protocol → generator + transformer + executor in a new crate, a
  `ProtocolConfig` variant, and an arm in `netanvil-runner`
- New plugin runtime → `impl RequestGenerator` for every `PluginSpec` in a new crate
- New scheduling discipline → `impl RequestScheduler`
- Connection behavior → `impl RequestTransformer`
- Profiling / tracing → decorator wrapping `RequestExecutor`
- New node discovery → `impl NodeDiscovery`

## Design decisions

| Decision | Choice | Why |
|----------|--------|-----|
| Async runtime | compio | Thread-per-core, io_uring |
| Timer thread model | Dedicated spin-loop thread | Timing precision independent of I/O load |
| Hot-path trait bounds | `!Send` (except scheduler) | Matches thread-per-core; `Rc`, not `Arc` |
| Control plane | Synchronous main-thread loop | 10–100 Hz loop does not need async |
| Rate controller dispatch | `Box<dyn RateController>` | Runtime-selected; virtual dispatch at 10 Hz is irrelevant |
| Metrics pipeline | Snapshot → Aggregate → Summary | Decouples histogram dependency from rate controller trait |
| Metrics merge | Associative + commutative | Same merge works for per-core and per-node aggregation |
| Type erasure boundary | Channel between coordinator and workers | Coordinator does not know worker generic types |
| Backpressure | Bounded channels + atomic drop counters | Detects saturation without adding overhead to the fire path |
| Plugin model | Per-core instances via factory closure | Preserves shared-nothing; plugins are just `RequestGenerator` |
| Distributed communication | HTTP + optional mTLS | Trait-abstracted; can be replaced with gRPC or gossip later |

## Open questions

1. **HTTP/2 on one connection.** All HTTP/2 requests of a core to one target
   share a connection, so beyond the server's stream limit they queue in the
   client. The wait counts as latency, but nothing says that it happened. When
   the server ends the connection or refuses streams, requests that it did not
   process are sent again.

2. **io_uring completion latency.** Under extreme load, io_uring completion
   processing in I/O workers may delay `recv_async()`, increasing the gap
   between fire event receipt and actual request dispatch.

3. **Histogram merge cost.** At high core counts (32+), periodic histogram
   merges in the coordinator could become a bottleneck. Pre-aggregated counters
   for the rate controller (full histogram merge only for final reporting) may
   be needed.

4. **LuaJIT/Lua 5.4 link conflict.** The two Lua runtimes cannot coexist in
   the same binary due to symbol conflicts. Handled via workspace
   `default-members` exclusion.
