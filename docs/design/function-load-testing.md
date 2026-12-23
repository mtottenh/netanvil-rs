# Load testing arbitrary functions with netanvil-rs: feasibility study

**Status:** design proposal with prototypes (section 10). Decided: rate means scenario runs per second. The other decisions in section 2 are open.

**Question:** can netanvil-rs offer an API like [Balter](https://github.com/BalterLoadTesting/balter), where users write ordinary Rust functions and load test them, and how would that fit the distributed-first architecture?

**Commit:** `4909779` (0.1.36). Findings about existing defects describe that commit; section 7 says which are fixed since.

## 1. Verdict

**Feasible, and a good fit.** The engine already runs an arbitrary async closure with no engine changes. The leader's rate control does not depend on the protocol, so it works as is. A prototype ran a named Rust scenario on two agents under the existing leader, with about 76 lines added to existing files plus one small runtime file.

| Build | Don't build |
|---|---|
| An open-loop scenario API, where rate means scenario runs per second | Balter's closed worker pool |
| A tokio worker alongside the compio one | Balter's peer-to-peer gossip |
| One user binary that acts as local runner, agent or leader | Dynamic library loading |
| Explicit scenario registry with a build check | WASM components, for now |

Most of the work is in the tokio worker, per-step metrics and the build check. Several existing engine and leader defects also need fixing first (section 7).

Balter is worth copying for its ergonomics, not its distribution. Its work-sharing code is commented out. Goose's current distributed preview is the closest model for that part.

## 2. Decisions needed from you

| # | Question | Recommendation |
|---|---|---|
| 1 | Should rate mean scenario runs per second, or transactions per second as in Balter? **This shapes everything else.** | **Decided: scenario runs** |
| 2 | Is tokio acceptable as an optional dependency of `netanvil-core`? | Yes, behind a feature. Without it, most Rust clients cannot be used |
| 3 | Is this for internal use or for crates.io? | If public, the compio and io-uring forks must be published or made optional |
| 4 | What should happen if an agent mismatches or dies? | Refuse to start on a mismatch; continue with a loud warning if one dies mid-run |
| 5 | Must one test span CPU architectures? | If so, the exact binary hash needs a user-supplied version as an alternative |
| 6 | Is per-step reporting required in the first release? | No. If yes, do phase 3 before phase 2 |
| 7 | What are the default in-flight cap and drain timeout? | Must be finite. Choose from expected latency |

## 3. Prior art

### Balter

Read from source at commit `e469f667` (February 2025) and crate 0.8.2. It was not executed.

| Topic | What it does |
|---|---|
| API | `#[scenario]` marks a function. `#[transaction]` wraps each `Result`-returning step. Limits are chained: `.tps()`, `.error_rate()`, `.latency()`, `.duration()` |
| Load model | A closed pool: N tasks loop the scenario behind a shared limiter |
| Rate | Transactions per second, not scenarios. Counts successes only |
| Timing | Waits for the limiter, *then* starts the clock, so queueing delay is never measured |
| Runtime | Tokio, and futures must be `Send` |
| Distribution | Every node runs the same binary and starts scenarios by name. The function that would share work is commented out and ends in `todo!()`, so only the node that receives the request generates load. There is no build check, authentication or metric merging |
| Maturity | Mostly one author, with no commits since February 2025. `.saturate()` has been removed |

### Other tools

| Tool | Load model | How user code reaches workers |
|---|---|---|
| Goose (0.20 development) | Simulated users | Same binary everywhere. Workers send a plan hash, and mismatches are refused unless overridden |
| rlt | Closed | No distributed mode. Has a clean `setup / bench / teardown` trait with per-worker state |
| Locust | Closed users | Workers can fetch the script from the master. A version mismatch only warns |
| k6 | Open arrival rate on iterations | Script or archive mounted on each runner. Reports iterations it had to drop |
| Gatling | Open or closed | Distribution is an Enterprise feature |

**Combine three ideas:** k6's rate semantics, rlt's per-worker state and Goose's handshake.

## 4. What the prototypes showed

One worker on a 4-CPU machine, with the server on the same host. Treat the numbers as indicative.

### Closure on the unmodified engine

| Case | Result |
|---|---|
| 5 ms sleep, 10% errors, 1,000/s | 4,994 calls, 499 errors, p50 5.05 ms, p99 5.3 ms |
| Blocking 2 ms call, 400/s | Kept up, p99 2.4 ms |
| Blocking 2 ms call, 1,000/s | Only 454/s achieved, mean dispatch delay 63 ms, no drops reported |
| Same call through `spawn_blocking`, 1,000/s | On target, p99 2.4 ms |
| 10% of calls panic | **Reported 0 errors**; the panicking calls vanished |
| 800 ms calls, 100/s | About 80 slow calls missing at the end |

These figures reproduced on a repeat run. Blocking functions need explicit support, and the last two rows are existing defects.

### Running tokio clients such as reqwest

p50 / p99 for a local HTTP request:

| Approach | 5,000/s | 10,000/s | Notes |
|---|---|---|---|
| Built-in compio HTTP (reference) | 54 µs / 0.31 ms | 62 µs / 0.72 ms | |
| **Tokio worker** | 62 µs / 0.28 ms | 67 µs / **89 ms** | `spawn_local` works |
| Compio worker inside a tokio context | 104 µs / 0.44 ms | 130 µs / 46 ms | `spawn_local` panics |
| Offload to a separate tokio runtime | 88 µs / 11.6 ms | 149 µs / 98 ms | Needs `Send` |
| reqwest directly on compio | fails | fails | Reported as 0 requests, 0 errors |

- **Scheduling precision was not affected.** With an empty function, both workers averaged 17 µs dispatch delay at 10,000/s.
- **reqwest has a long tail at 10,000/s in all three variants.** The cause is unknown. Treat about 5,000/s per core as the level shown to be clean, and retest once the worker loop's yield is fixed.
- **Compio code panics on a tokio worker**, so the runtime must be chosen per scenario.

### Distributed

The existing leader drove modified agents, all in one process, with a two-step scenario.

| Case | Result |
|---|---|
| Two matching agents, 600/s | 4,796 runs split 2,397 / 2,399, with per-step counts and means |
| One of three agents has a stale build | The agent correctly refused with 409. The leader ignored it and ran at **400/s instead of 600/s**, still listing 3 nodes |
| Unknown scenario name | The leader "ran" for 8 s and reported 0 requests as success |

Hashing the 36 MB binary took 34 ms, so checking the exact build at startup is cheap.

## 5. Design choices

### Rate and measurement

| Question | Choice | Reason |
|---|---|---|
| What is scheduled? | Scenario runs | One scheduled event stays one result, so scheduler, controllers and leader are unchanged |
| Step rate | Report it; perhaps add a step-rate target later | A limiter inside scenarios would hide queueing delay, as Balter does |
| Run latency | From the intended start time | Keeps delay visible |
| Step latency | From the step's own start, labelled "service time" | Later steps have no schedule of their own, so a correction would be invented |
| Overload | Mandatory in-flight cap, with drops counted | Otherwise a slow target consumes unlimited memory |
| Failures | Errors, timeouts and panics are each counted | Panics are lost today |

### Runtime

Make the worker loop generic over a small runtime trait. Built-in protocols stay on compio, and scenarios use a tokio `current_thread` runtime with a `LocalSet`. The loop touches compio in only four places: runtime creation, spawning and two sleeps. Futures do not need to be `Send`, which is less strict than Balter.

Blocking work goes through a helper backed by a bounded thread pool. Heavy CPU work still competes with the load generator, so warn when dispatch delay rises.

### Getting user code to agents

| Option | Assessment |
|---|---|
| **Same binary on every node, scenarios selected by name** | **Recommended.** Full Rust at native speed with a small protocol change. Users must deploy the binary |
| WASM components | The leader could push code, sandboxed, but most client crates probably would not work. Revisit later |
| Dynamic libraries | Rust has no stable ABI, and agents would have to load native code sent to them. Avoid |
| Let Lua and JavaScript plugins make calls | Useful, but does not serve Rust functions. Separate project |

### Balter features on existing controllers

| Balter | netanvil |
|---|---|
| `.tps(n)` | Static rate, counting scenario runs |
| `.error_rate(x)` | Adaptive with an error-rate limit. This is a ceiling, whereas Balter hunts around the value |
| `.latency(d, q)` | Adaptive with a limit on p50, p90 or p99. Other quantiles need new work |
| Combined limits | Several constraints; the lowest rate wins, as in Balter |
| Saturate (since removed) | Adaptive with timeout, in-flight and error limits. Needs the in-flight cap |

- Use the threshold (AIMD) constraints, not PID or autotuning, until the controller fixes on `claude/hopeful-sagan-7m6yea` are on `main`. The adaptive floor needs its fix too.
- The error-rate limit is a percentage while the timeout limit is a fraction. The new API must hide that.

## 6. Proposed API

This is a sketch and has not been compiled.

### User code

```rust
use netanvil_scenario::prelude::*;

#[derive(Deserialize)]
struct Params { url: String }

struct Shop { http: reqwest::Client, url: String }   // one per core, may be !Send

impl Scenario for Shop {
    type Params = Params;

    async fn setup(p: &Params, _w: WorkerInfo) -> anyhow::Result<Self> {
        Ok(Shop { http: reqwest::Client::new(), url: p.url.clone() })
    }

    async fn run(&self, cx: &Cx) -> anyhow::Result<()> {
        let token = cx.transaction("login", self.login()).await?;
        cx.transaction("checkout", self.checkout(token)).await?;
        cx.blocking("hash", || expensive_hash()).await?;
        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    netanvil_scenario::App::new()
        .register::<Shop>("shop")
        .register_fn("ping", |cx: Cx| async move { ping(&cx).await })  // short form
        .main()   // subcommands: run | agent | leader | list
}
```

The context is passed explicitly. Balter uses a task-local, which silently stops measuring outside its scope. A `#[scenario]` macro can be added later as optional sugar.

### Local use from a test or program

```rust
let report = Shop::load(params)
    .rate(500.0)
    .max_error_rate(0.03)
    .max_latency(Quantile::P99, ms(200))
    .timeout(secs(5))
    .max_in_flight(2_000)
    .duration(secs(60))
    .run()?;
```

### Distributed use, with one binary everywhere

```
shop-load agent  --listen 10.0.0.2:7000 --cores 4
shop-load leader --nodes a:7000,b:7000 --scenario shop --params p.json --rate 5000 --duration 60s
```

### Changes to netanvil

| Place | Change |
|---|---|
| `ProtocolConfig` | New `Scenario { name, params, fingerprint }` variant |
| `NodeInfo` | Protocol version, build ID and scenario list, all optional for compatibility |
| `RemoteMetrics` | Per-step counts, errors and an encoded histogram |
| `netanvil-api` | A `ScenarioRunner` hook in place of the hard-coded protocol match. Plugins behind features, otherwise every user binary links wasmtime and LuaJIT |
| `netanvil-core` | Runtime trait, with tokio behind a feature |
| `netanvil-scenario` (new) | Trait, context, executor, registry and `App` |

The timer thread, schedulers, rate splitting, mTLS and existing protocols keep their design.

### Mismatch detection

1. **Before starting:** the leader reads `/info` from every agent. It refuses to start if the scenario, protocol version or build differs, and names the node.
2. **On start:** the agent checks again and validates the parameters. The leader treats any non-success status as a failure.

An exact binary hash also catches changed function bodies, which Goose's structural hash misses. An override flag covers mixed architectures and non-reproducible builds.

## 7. Prerequisites

The work on branch `claude/hopeful-sagan-7m6yea` covers most of these. It is not on `main` yet.

| Fix in the existing code | Needed before | State on that branch |
|---|---|---|
| `cargo test` compiles again | Anything | Done |
| Panics in request tasks are counted as errors | Phase 1 | Done |
| A finite default in-flight cap | Phase 1 | Done, 4,096 per core |
| Configurable drain at the end of a test, with unfinished calls reported | Phase 1 | Done |
| One latency sample per run | Phase 1 results being published | Done |
| Worker loop yields and reports under load | Phase 1, for plugin-like CPU cost | Done. Retest the reqwest tail |
| Leader checks HTTP status and handles failed nodes | Phase 2 | Done. A test starts on all agents or on none |
| Access control between leader and agents | Phase 2 | In review |
| Leader uses per-window counters | Any adaptive distributed run | Done |
| Histograms merged across nodes | Phase 3 | Done |

That branch also adds a check that leader and agents have the same protocol version, and moves the code that starts a test from `netanvil-api` to `netanvil-runner`. The hook for scenarios belongs there now.

## 8. Phases

| Phase | Scope | Size | Main risk |
|---|---|---|---|
| 0 | Prerequisites for phases 1 and 2 | M | New defaults affect existing users |
| 1 | Runtime trait, `netanvil-scenario`, local runs, timeouts, panic handling, blocking helper | M | API changes; reqwest tail at high rates |
| 2 | Agent hook, scenario config, preflight check, `App` agent and leader modes | M | Dependency size |
| 3 | Per-step metrics through agent, leader, reports and Prometheus | L | Too many step names (needs a cap); wire compatibility |
| 4 | Macro, saturate preset, step-rate target, publishing | M | The forked dependencies |
| 5 | Optional: Lua/JavaScript calls, WASM components | L | Unclear demand |

**Stopping after phase 2 makes a sensible first release.** It would already distribute load, which Balter's current code does not.

**Publishing blocker:** the workspace patches compio and io-uring to git forks. Cargo ignores a dependency's `[patch]` section, so outside users would have to copy that block, or the forks must be published.

## 9. Not verified

- Agents on separate machines, mTLS with scenarios, or more than one worker core per agent.
- Adaptive control over scenarios.
- sqlx and tonic. Only reqwest, tokio timers and `spawn_local` were tested.
- The cause of the reqwest tail at 10,000/s.
- An outside crate depending on netanvil.

## 10. Prototypes

The last commit of this branch contains the code behind section 4. It is there to repeat the measurements, not to be merged: it is based on 0.1.36, has no tests and takes shortcuts, such as an unconditional tokio dependency in `netanvil-core`.

| Example | Shows |
|---|---|
| `netanvil-core/examples/p1_closure.rs` | Async closures on the engine as it is |
| `netanvil-core/examples/p2_tokio.rs` | Ways to run tokio clients from compio workers |
| `netanvil-core/examples/p3_rt.rs` | The tokio worker, from `netanvil-core/src/worker_rt.rs` |
| `netanvil-distributed/examples/p4_dist.rs` | A scenario on several agents, including build mismatches |

```bash
cargo run --release -p netanvil-core --example p1_closure
cargo run --release -p netanvil-core --example p3_rt -- 5000 10000   # rates for reqwest
cargo run --release -p netanvil-distributed --example p4_dist
```

Panic messages in the output are expected: some cases show what does not work. Use release builds on an idle machine for timings.
