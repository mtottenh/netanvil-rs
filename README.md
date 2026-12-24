# NetAnvil

NetAnvil is a network load testing tool written in Rust. It generates
controlled request traffic against HTTP, TCP, UDP, DNS, and Redis targets,
measures latency with HDR histograms, and reports percentile distributions.

NetAnvil uses a thread-per-core architecture where each CPU core runs an
independent I/O worker with its own scheduler, connection pool, and metrics
collector. Workers share no mutable state and require no locks on the request
path. On Linux, I/O is completion-based via io_uring. A dedicated timer thread
hands out requests shortly before they are due, and each worker starts them
within microseconds of that time, preventing coordinated omission — every request records its intended send time
alongside its actual send time, so latency percentiles reflect queuing delays
rather than hiding them.

Rate control ranges from a fixed RPS to an adaptive feedback controller that
adjusts load based on observed latency and error rates. A PID controller, AIMD
back-off, and constraint-based policies can be composed to find the maximum
sustainable throughput for a given latency or error budget. Tests can also be
scripted with Lua (compiled by LuaJIT), Rhai, JavaScript (V8), or compiled WASM modules for
per-request generation logic.

Multiple nodes can coordinate as a distributed test cluster, with a leader
aggregating metrics from remote agents over HTTP. See [Distributed
Mode](#distributed-mode) below.

## Building

Requires Rust 1.89+ and Linux kernel 5.6+ (for io_uring).

```sh
cargo build --release
```

The program is then `target/release/netanvil-cli`. The examples here assume that
it is in your `PATH`.

## Quick start

```sh
netanvil-cli test --url https://example.com --rps 1000 --duration 30s
```

For adaptive rate control (find max RPS under a latency constraint):

```sh
netanvil-cli test --url https://example.com \
  --rate-mode adaptive --latency-limit 200 --duration 60s
```

See `netanvil-cli test --help` for the full option set.

### In a CI job

```sh
netanvil-cli test --url https://example.com --rps 500 --duration 2m \
  --require 'latency-p99 < 200' --require 'error-rate <= 0.1' \
  --output json > result.json
```

The exit code is 0 if the test met all criteria, 3 if it did not, 1 if it could
not be completed, and 2 if the arguments are wrong or the machine is too small.
`leader` works the same.
[docs/migration.md](docs/migration.md) lists what has changed for scripts.

## Distributed Mode

NetAnvil can scale a load test across multiple machines. A **leader** node
orchestrates one or more **agent** nodes, distributing target RPS in proportion
to each agent's CPU core count and aggregating metrics centrally.

### Running agents

An agent runs whatever its leader sends, plugins included, so it only accepts
others than programs on its own machine if they have a token or a certificate.
Create a token once and copy it to every machine that takes part:

```sh
(umask 077; openssl rand -hex 32 > netanvil.token)
```

Start an agent on each worker machine:

```sh
netanvil-cli agent --listen 9090 --agent-token-file netanvil.token
```

Agents expose an HTTP control API and wait for instructions from the leader.
Use `--node-id` to assign a human-readable name (defaults to `hostname:port`),
`--cores N` to limit the number of I/O worker cores (0 = auto-detect), and
`--cpu-layout` to choose the CPUs yourself.

### Running a one-shot test from the leader

```sh
netanvil-cli leader \
  --workers 10.0.0.2:9090,10.0.0.3:9090 --agent-token-file netanvil.token \
  --url https://target.example.com \
  --rps 5000 --duration 60s
```

The leader discovers agents, pushes the test configuration, and prints
aggregated results when the test finishes. All rate-control modes (static,
step, adaptive) work the same as in single-node mode — the leader
runs the controller and distributes the resulting rate across agents each tick.

### Running as a daemon (server mode)

For repeated or API-driven tests, run the leader as a long-lived server:

```sh
(umask 077; openssl rand -hex 32 > api.token)
netanvil-cli leader-server --workers 10.0.0.2:9090,10.0.0.3:9090 \
  --agent-token-file netanvil.token --api-token-file api.token \
  --results-dir results
```

`api.token` is for those who may submit tests.
Without it, the API is only available on the machine of the leader.

Submit tests via the HTTP API:

```sh
curl -X POST http://leader:8080/tests \
  -H "Authorization: Bearer $(cat api.token)" \
  -H 'Content-Type: application/json' \
  -d '{"targets":["https://target.example.com"],"duration":"60s","rate":{"type":"Static","rps":5000}}'
```

The server queues tests and runs them sequentially. While a test is running you
can poll progress, push external signals, freeze/release the rate, or update
controller parameters through the REST API. See `GET /tests/{id}/metrics` for
live totals, and `GET /metrics/prometheus` for a per-node breakdown.

Key API endpoints:

| Endpoint | Method | Description |
|---|---|---|
| `/tests` | POST | Enqueue a new test |
| `/tests` | GET | List tests (filter by status) |
| `/tests/{id}` | GET | Test info and live progress |
| `/tests/{id}` | DELETE | Cancel a running test |
| `/tests/{id}/result` | GET | Final aggregated result |
| `/tests/{id}/hold` | PUT | Freeze rate at a given RPS |
| `/tests/{id}/hold` | DELETE | Resume dynamic rate control |
| `/tests/{id}/signal` | PUT | Push an external signal value |
| `/agents` | GET | List discovered agents |
| `/health` | GET | Health check |

### mTLS

A token is sent unencrypted, so whoever can listen on the network can use it. All
agents share it, so one that was taken over can control the others. Where that
matters, use mutual TLS instead of it, or in addition:

```sh
# A CA, certificates for a leader, and for an agent at each of these addresses
scripts/gen-certs.sh certs 10.0.0.2
scripts/gen-certs.sh certs 10.0.0.3

# Agent at 10.0.0.2
netanvil-cli agent --listen 9090 --trusted-san leader \
  --tls-ca certs/ca.crt --tls-cert certs/agent-10.0.0.2.crt --tls-key certs/agent-10.0.0.2.key

# Leader
netanvil-cli leader --workers 10.0.0.2:9090,10.0.0.3:9090 \
  --tls-ca certs/ca.crt --tls-cert certs/leader.crt --tls-key certs/leader.key \
  --url https://target.example.com --rps 1000 --duration 30s
```

Copy to each machine only what it needs:

| Machine | Files |
|---|---|
| Agent at 10.0.0.2 | `ca.crt`, `agent-10.0.0.2.crt`, `agent-10.0.0.2.key` |
| Leader | `ca.crt`, `leader.crt`, `leader.key` |
| Nobody else | `ca.key`, which can make a leader of anybody. Keep it in a safe place, it is needed to add agents |

To add an agent later, run the script again in the same directory with the names
and addresses of that agent. The other machines keep their files. If an agent can
be reached by several names, give all of them in one run. With `--new-ca` the
script replaces everything, after which every machine needs new files; the old
ones are kept in a subdirectory.

`netanvil-cli certs` makes certificates, too, without the source and `openssl`.
There, the key of an agent or a leader never leaves its machine. This makes
everything for a try-out on one machine, and shows how to use it:

```sh
netanvil-cli certs init
```

See netanvil-cli-certs(1) for a cluster, and for going on with the CA of the script.

Without TLS, everything in a test is readable on the way to the agents. That
includes `Authorization` headers and Redis passwords for the target.

The API of `leader-server` has the same options with the prefix `--api-tls-`.
See [Security](docs/architecture.md#security) for who can do what, tokens for
Prometheus, and what submitted tests may contain.

### Rate distribution

Each control-loop tick the leader computes a new target RPS (via the configured
rate controller) and splits it across agents weighted by the I/O workers they run. For
example, three agents with 4, 8, and 4 cores receiving a total target of
1000 RPS would get 250, 500, and 250 RPS respectively.

An agent that cannot keep up gets less, and the others more. If an agent stops
answering for about 10 seconds, the remaining agents absorb its
share of the load, and the test is reported as failed together with its result.

## Documentation

- [Architecture](docs/architecture.md) — system design, crate structure, and
  extension points
- [Plugins](docs/plugins.md) — Lua, Rhai, WASM and JavaScript plugin system
- [Write your first plugin](docs/plugins.md#write-your-first-plugin) — step by step, in Lua and in WASM

## License

MIT
