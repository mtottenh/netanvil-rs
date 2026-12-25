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

A test like this runs on this machine alone and needs no certificates.

For adaptive rate control (find max RPS under a latency constraint):

```sh
netanvil-cli test --url https://example.com \
  --rate-mode adaptive --latency-limit 200 --duration 60s
```

See `netanvil-cli test --help` for the full option set.

### Watching a test

With `--dashboard`, `test` and `leader` show the running test on the whole terminal:

```sh
netanvil-cli test --url https://example.com --rps 1000 --duration 10m --dashboard
```

The first lines say whether the load is the one that was asked for, and if not, whether
that is because of the target or of the machines that generate it. This is a test on twelve
agents, and on one of them, another program uses the CPU of a worker:

```text
 checkout-soak  POST https://shop.example/che…  RUNNING  4:12 of 10:00  1 s old
 ━━━━━━━━━━━━━━━━━━━━━━▄▄▄▄▄▄▄▄▄▄▄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄
  1 Overview   2 Agents   3 Latency   4 Failures   5 Control   6 Log 8!
 Load     ok     99,702 of 100,000 requests/s
 Target   ok     p99 is 40 ms from the start of a request, 0.01% fail
 Client   LATE   lg-07 › worker 3: waits 50% of the time for CPU 5: postgres (…
 Agents   11/12  ■■■■■■!■■■■■  1 late
─ Rate/s  █ done ░ not done ───────────  ─ p99, ms  █ target ░ late here ───────
 120k ┤▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁     80 ┤                              ░
      ┤████████████████████████████████        ┤ ░░░░ ░░░ ░░  ░░ ░ ░  ░   ░░  ░
  60k ┤████████████████████████████████     40 ┤░░░░░░░░░░░░░░░░░░░░░░░░░╌░░░░░░
      ┤████████████████████████████████        ┤████████████████████████████████
      ┤████████████████████████████████        ┤████████████████████████████████
─ Problems 1 ─────────────────────────────────────────────────────────── since ─
▶  LATE   lg-07 › worker 3  waits 50% of the time for CPU 5: postgres (pi… 2:51
─ Agents 12 ────────── rate/s── done── late─ p99, ms─ failed─ threads───────────
  lg-07      LATE       8,106    97%   9.8%      273   0.01% ▅▄▄!▄▄▅▄          ┃
  lg-01      ok         8,326  99.9%  0.02%       40   0.01% ▄▄▅▅▄▄▅▄          ┃
  lg-02      ok         8,326  99.9%  0.02%       41   0.01% ▅▅▄▄▄▄▅▄          ┃
  lg-03      ok         8,327  99.9%  0.02%       41   0.01% ▅▅▄▅▄▄▅▄          ┃
  lg-04      ok         8,326  99.9%  0.02%       39   0.01% ▅▅▄▄▅▅▄▄          │
  lg-05      ok         8,327  99.9%  0.02%       39   0.01% ▅▅▄▄▄▄▅▄          │
  lg-06      ok         8,331   100%  0.02%       39   0.01% ▅▄▄▅▄▄▅▄          │
 ↑↓ choose  Enter open  l log  p pause  s stop  h hold  ? help  q leave
```

Enter opens what is chosen, here the worker in trouble, and says more about it. Each agent
and each thread has its own figures and log. `p` pauses the test, `h` holds its rate, `s`
stops it, and `?` explains all keys. `q` leaves the view, and the test goes on. The tests
of a leader server can be [watched from anywhere](#running-as-a-daemon-server-mode). The
manual page netanvil-dashboard(7) describes everything on the screens.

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

### Trying it on one machine

Agents, leaders and everybody who uses them prove who they are with certificates
(mTLS). This makes all that you need to try everything on one machine, in
`~/.config/netanvil`:

```sh
netanvil-cli certs init
```

Then start two agents, each in a terminal of its own:

```sh
netanvil-cli agent --listen 127.0.0.1:9091 --cores 1
netanvil-cli agent --listen 127.0.0.1:9092 --cores 1
```

The leader shares the load between them. Give it the URL of something that you may
test:

```sh
netanvil-cli leader --workers localhost:9091,localhost:9092 \
  --url http://localhost:8080 --rps 100 --duration 10s
```

These certificates are of no use on other machines.

### Certificates for a cluster

Whoever has the key of the CA controls the whole cluster. So make it on a machine
that is neither an agent nor a leader:

```sh
netanvil-cli certs init --cluster
```

Every other machine makes its own key, which never leaves it, and a request for a
certificate:

```sh
# On each agent, with the names and addresses by which the leader reaches it
netanvil-cli certs request 10.0.0.2
# On the leader
netanvil-cli certs request --as leader
```

Copy each request to the machine with the CA, under the name of its owner, and sign
it there. This shows what the certificate will be good for, and asks first:

```sh
netanvil-cli certs sign 10.0.0.2.csr --as agent
netanvil-cli certs sign 10.0.0.3.csr --as agent
netanvil-cli certs sign leader1.csr --as leader --name leader1
```

Copy each result back to the machine with its key, together with `ca.crt` and
`crl.pem`, and put them in their places. This shows the fingerprint of the CA, which is
the one that `certs init` has shown, and asks before the machine trusts it:

```sh
netanvil-cli certs install 10.0.0.2.crt ca.crt crl.pem
```

The output of each command says how to go on. A certificate ends after a while, for
example that of a leader after 90 days, and agents and leaders say in their logs when it
is time for the next one: `netanvil-cli certs renew leader` begins with the same steps
again. `certs revoke` takes one away before it ends, and leaders tell their agents.
netanvil-cli-certs(1) has the details.

Agents run the plugins of others. So an agent that can read the key of a leader takes no
plugins: on a machine with both, let them run as two users. For the try-out above, that is
not necessary, because its keys are of no use for other machines.

| Kind | Who has it | What it is good for |
|---|---|---|
| `agent`, `server` | An agent, and the API of a leader or a test | Clients know that they talk to the right machine |
| `leader` | The leader | Everything on every agent |
| `operator` | People who look after a leader | Everything at the API of a leader or a test |
| `submitter` | People and CI jobs that submit tests | Tests without plugins, and control over their own |
| `viewer` | People and dashboards that only look | Seeing all tests and results |
| `signal` | A program that measures something | Sending signals to a running test |
| `metrics` | Prometheus | Reading metrics |

Two files show how others use these certificates:
[examples/prometheus.yml](examples/prometheus.yml) and
[examples/kubernetes.yaml](examples/kubernetes.yaml).

### Running agents

Start an agent on each worker machine:

```sh
netanvil-cli agent --listen 9090
```

Agents wait for instructions from a leader. They run whatever it sends, plugins
included, and nobody else can use them.
Use `--node-id` to assign a human-readable name (defaults to `hostname:port`),
`--cores N` to limit the number of I/O worker cores (0 = auto-detect), and
`--cpu-layout` to choose the CPUs yourself.

### Running a one-shot test from the leader

```sh
netanvil-cli leader \
  --workers 10.0.0.2:9090,10.0.0.3:9090 \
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
netanvil-cli leader-server --workers 10.0.0.2:9090,10.0.0.3:9090 --results-dir results
```

Its API needs a certificate, too: `netanvil-cli certs request --as server ADDRESS...`.
Whoever submits tests gets one with `netanvil-cli certs request --as submitter`, or
`--as operator` for plugins and for the tests of others. The server writes down who has
done what in `results/audit.jsonl`.

Submit tests via the HTTP API:

```sh
curl --cacert ca.crt --cert operator.crt --key operator.key \
  -X POST https://leader:8080/tests \
  -H 'Content-Type: application/json' \
  -d '{"targets":["https://target.example.com"],"duration":"60s","rate":{"type":"Static","rps":5000}}'
```

To see the running test, or the next one, on the terminal of any machine with such a
certificate or that of a `viewer`, down to the threads and logs of each agent:

```sh
netanvil-cli watch --leader leader:8080
```

The server queues tests and runs them sequentially. While a test is running you
can poll progress, push external signals, freeze/release the rate, or update
controller parameters through the REST API. See `GET /tests/{id}/metrics` for
live totals, and `GET /metrics/prometheus` for a per-node breakdown.

The most important endpoints (the manual page `netanvil-cli-leader-server` has all of them,
and `GET /docs` also has most of their fields):

| Endpoint | Method | Description |
|---|---|---|
| `/tests` | POST | Enqueue a new test |
| `/tests` | GET | List tests (filter by status) |
| `/tests/{id}` | GET | Test info and live progress |
| `/tests/{id}/live` | GET | What `netanvil-cli watch` shows: the test, its agents and their threads and logs |
| `/tests/{id}` | DELETE | Cancel a queued or running test |
| `/tests/{id}/result` | GET | Final aggregated result |
| `/tests/{id}/hold` | PUT | Freeze rate at a given RPS |
| `/tests/{id}/hold` | DELETE | Resume dynamic rate control |
| `/tests/{id}/signal` | PUT | Push an external signal value |
| `/agents` | GET | State of the agents, who has used each of them last, and warnings |
| `/health` | GET | Always `ok`. For probes, which have no certificate, use `--health-listen` |

See [Security](docs/architecture.md#security) for who can do what, and what
submitted tests may contain.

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
