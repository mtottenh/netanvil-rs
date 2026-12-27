# Migration

What has to be changed when upgrading, newest first. Changes that only add
something are not listed.

## Unreleased

**Every service needs a certificate, and so does each of its clients.** These are
agents, leaders, the API of `leader-server`, `test --api-port` and all ports for
metrics. Without certificates, none of them starts any more. A `test` without
`--api-port` needs none.

- *Everything on one machine*: `netanvil-cli certs init` makes what is needed there.
- *A cluster without certificates*: make a CA with `netanvil-cli certs init --cluster`,
  and a certificate for each agent and leader. The [README](../README.md) has the
  steps, and netanvil-cli-certs(1) the details.
- *A `leader-server`* needs two certificates: one of the kind `leader` for its agents,
  and one of the kind `server` for its API. So do `leader` and `leader-server` with
  `--metrics-port`. A `test` with `--api-port` only needs the one for a `server`.
- *A cluster with certificates of `scripts/gen-certs.sh`*: `netanvil-cli certs init --ca
  DIR` goes on with its CA. Agents keep their files, and leaders warn about them. Each
  leader needs a new certificate, which says that it is for a leader. The script is
  gone. It put the key of the CA, `ca.key`, into the same directory as the files for agents
  and leaders. *Delete it on every machine* to which that directory was copied: whoever has
  it controls all agents and leaders that trust this CA. If somebody else could have read
  it, do not go on with this CA, but make a new one as for a cluster without certificates.
- *Certificates end sooner* than those of the script, which lasted for ten years: that of an
  agent after 365 days, and both of a leader after 90 days. Agents and leaders say in their
  logs when it is time for the next one, and take it without a restart. See
  netanvil-cli-certs(1), RENEWAL.
- *Tokens* of a program that was built from source in between are gone. Their options
  and variables are errors now, which say what to do.
- *Whoever uses `leader-server`* logs in there with an SSH key, and gets a certificate for a
  short time. That needs `ssh-keygen` from OpenSSH 8.2 or newer on the machine of the user.
  The daemon does not start without a list of its users, so add them first:
  `netanvil-cli users add NAME --as ROLE --ssh-key FILE.pub`. This shows the command with which
  they log in. An `operator` can do everything, a `submitter` is enough for a program that
  submits tests without a plugin, and a `viewer` for one that only looks at them. Programs
  such as `curl` have to use `https` and the files that `netanvil-cli login` shows.
- *The directory for the results of `leader-server`* also has the CA for these users, so one
  that others can change is refused, such as a volume of a container. Name a new directory
  in the volume, such as `--results-dir /results/netanvil`, and move there what is in it. A
  pod also needs `fsGroupChangePolicy: OnRootMismatch`, see the example for Kubernetes.
- *Programs that use the API of a `test`* have to use `https` as well. They need a certificate
  of the CA for the cluster: that for an `operator` lets them do everything, and that for a
  `signal` is enough to send signals.
- *Tests that a daemon has stored before* belong to nobody, so only an `operator` can
  see everything in them and cancel those that are still waiting.
- *Prometheus* needs `scheme: https`, and a certificate for `metrics` in its
  `tls_config`. This also goes for `--metrics-port`. For a `leader-server` it logs in from a
  timer. [examples/prometheus.yml](../examples/prometheus.yml) is complete.
- *Direct use of an agent*, without a leader, needs the certificate of a leader.
- *An agent beside a leader* refuses tests with a plugin if it can read the key of the
  leader, or another private key beside its own. Let both run as users of their own, with
  a directory for each. After `certs init` without `--cluster`, nothing has to be changed.
- *Probes* of Kubernetes and load balancers, which have no certificate, cannot use
  `/health` of a leader any more. There is a port for them, if you want it:
  `--health-listen 0.0.0.0:8081`, also for agents.
  [examples/kubernetes.yaml](../examples/kubernetes.yaml) has the probes, and
  certificates from secrets.

Files that are in `~/.config/netanvil` or `/etc/netanvil` do not need the options
`--tls-*` any more. If these are used, it has to be all three.

A cluster with a `leader-server` gets there in these steps:

1. Wait until its tests have ended, stop the daemon and the agents, and make a copy of the
   directory for the results.
2. Install the new program on all machines, also on those of the users.
3. On the machine for the CA: `netanvil-cli certs init --cluster`, or with `--ca DIR` for a
   CA of `scripts/gen-certs.sh`. This shows the commands for the next step.
4. Get the certificates. On each machine: `certs request`. Where the CA is: `certs sign`.
   On the machine again, as the user of the service: `certs install`. The daemon needs one as
   a `leader` and one as a `server`. Agents need one if they had none.
5. On the machine of the daemon, as its user: `netanvil-cli users add` for everybody who
   uses it. This shows the command for each of them.
6. Remove what does not exist any more from all service files: every option and variable for
   tokens, `--trusted-san` and `--api-trusted-san`. From that of the daemon, also remove
   `--tls-ca`, `--tls-cert`, `--tls-key` and all `--api-tls-*`. They name the certificates of
   before, which do not say that they are for a leader and for its API, so agents and the
   daemon itself refuse them. Agents that keep their files also keep their `--tls-*`.
7. Start the agents, and then the daemon. `GET /agents` there shows what each agent still
   needs, if anything.
8. Let the users log in, and change what sends requests: `https`, the files of a login, and
   the port for probes.

**Threads run on other CPUs than before**, except on machines with one L3 cache,
one NUMA domain and one kind of core with one thread each. CPUs used to be taken in
the order of their numbers. Now the timer thread has a physical core for itself, and
workers get the fastest cores and those closest to the timer first. What else runs
on the machine, for example interrupts of the network device, may have to move as
well. Every test logs which CPUs it uses. `--cpu-layout` of `test` and `agent` asks
for others, for example the ones before: `timer=0:workers=1-6:coordinator=7` with 8
CPUs.

**By default, there can be fewer workers than before**, and with them fewer
connections and requests in flight, as these are limited per worker. Use `--cores`
to get the old number, which was the number of CPUs minus 2.

- With two threads per core and at least 8 CPUs, there is one worker less: the CPU
  next to the timer thread stays free.
- Cores that are much slower than the others get no worker, such as the two
  low-power cores of some laptops. The log says which ones.

### Scripts that use `test` or `leader`

- **Text results go to stdout.** They used to go to stderr. JSON results stay on
  stdout.
- **The log goes to stderr.** It used to go to stdout, where it was mixed with
  JSON results. This also applies to `agent` and `leader-server`. The progress is
  only shown as one changing line on a terminal, and otherwise as log messages.
- **There are more exit codes**: 2 for wrong arguments or a wrong configuration,
  which used to be 1, and 3 for a test that did not meet its criteria.
- **A test in which no request succeeded ends with 3.** It used to end with 0.
- **A test that was stopped through its control API ends with 1**, and so does one
  whose event log or control trace could not be written completely.
- **A directory with an event log cannot be used again.** `--event-log-dir` with
  a directory that has `events_core_*.arrow` files is refused, with exit code 2.
  Those files used to be written over, and the ones of cores that the new test did
  not have stayed. Use a new directory for each test, or move or remove them.
- **The event log has a new column `warmup`** (boolean, after `protocol`). It is
  `true` for requests of the warmup, which are logged but not part of the results.
  Readers that pick columns by position have to be adjusted.
- **A test that the machine cannot run is refused, with exit code 2.** That is the
  case if there are not enough open files for the workers and one connection, or if
  the kernel has no local ports to give away. Such a test used to end with 1 or to
  have only errors. Raise the hard limit on open files, use fewer `--cores`, or
  widen `net.ipv4.ip_local_port_range`. Agents refuse such tests as well. Other
  limits only lead to warnings, see "Limits of the machine" in netanvil-cli(1).
- The time limit for UDP and DNS requests is 5 seconds unless `--timeout` or
  `timeout` in JSON says something else. It was 30 seconds.
- With `--output json`, there is a document even if the test could not run. It
  then only has an `error`. All results have a new field `verdict`, and those of
  tests that failed have an `error`.
- **Latencies are those of successful requests only.** They used to include
  requests that failed, for example after waiting for the whole timeout, or at once
  because a connection was refused. So they can be lower or higher than before for
  the same target. Latencies and the ratio of errors in JSON are `null` if there is
  nothing to calculate them from. They used to be 0.
- **The service time no longer contains the wait for a connection**, as it was always
  documented. If requests have to wait because all connections or sockets are in use,
  it is lower than before, and so `--require service-time-pN` can be met by a test that
  used to fail. Do not compare it with that of results from earlier releases then. The
  latency is the same as before. The wait is in the report, in the `saturation` part of
  JSON results as `connection_wait_mean_ms`, `connection_wait_max_ms` and
  `connection_wait_ratio`, and in the metrics for Prometheus, with a leader as well as
  without one. The event log has a new column `connection_wait_us`
  before `total_us`, which still contains it, so read its columns by name. A criterion
  about the service time can still fail because of the queue alone: requests without an
  answer count as slower than all others, also if they were still waiting for a
  connection when the test ended or gave up waiting.
- **A test in which requests wait for a connection for longer than the server takes to
  answer them is not healthy.** It used to be, or the server was said to answer slowly.
  The `assessment` in JSON has a new value for it, `WaitedForConnections`, and
  `client_signals` has `TooFewConnections`. It does not say that the client is at
  fault, nor that the server is not: that cannot be told from the waits, and the report
  says so. The same is said of requests that were given up because no connection became
  free, which used to be `ClientSaturated`. If there is also something wrong with the
  client or the server, `assessment` names that, and `client_signals` still has the
  waits. For Prometheus, `netanvil_client_saturated` is 0 if there were only waits, and
  the new gauge `netanvil_too_few_connections` is 1. New in the `saturation` part and the
  report are `service_time_usual_ms` and `service_time_mean_ms`. If the mean is much
  higher, look for pauses and slow requests of the server. Errors of the server count as a part of
  the requests that did not fail inside the client, so the server is also blamed if it
  failed many of the few that it got.
- **Received bytes of HTTP include the status line, headers and framing**, as those sent
  always did. They used to be the bodies alone, and 0 for answers without one. So
  `bytes_received` and `throughput_recv_mbps` are higher than before, by far if
  the bodies are small. The same goes for `throughput-recv` in `--require` and in
  limits and setpoints of an adaptive rate. `--max-bytes` ends a test earlier.
  `response_size` in the event log and in plugins is still the size of the body.
- **A latency can be slightly longer than the timeout.** A reply that has arrived by
  the time a request is given up counts, even if the load generator was held up and
  only gets to it later. Some of these used to be timeouts.
- **Requests without an answer raise the latency in `--require`.** If 4% of all
  got none, `latency-p95` is nearly the highest latency of the others, as these are
  slower than all of them. It used to be the 95th percentile of the others, as in the
  report, unless more than 5% got no answer. So a test can fail that has passed. The
  verdict says how many there were, and JSON has them as `unanswered`. Limits and
  setpoints of an adaptive rate use the same percentile, except that requests not sent
  at the limit of `--max-in-flight` do not raise it above the slowest answer.
- **`TimeoutFraction` no longer counts requests that failed inside the client**, for
  example because no connection became free. It is the part of the others that timed
  out. So an adaptive rate can be lower than before if there are too few connections.
  Nor does the rate grow while more than half of the requests fail inside the client.
- **An adaptive rate with a latency limit is also lowered when more than half of all
  requests fail**, however fast the others are.
- **The rate in `step` mode changes at the times of the steps**, no longer at the end
  of the next control interval. Commands for a running test, such as holding the
  rate, releasing it or stopping, also take effect at once. A leader passes a new rate
  on to its agents right away. `/metrics` and `/status` show the target rate of the
  last control interval until the next one.
- **The duration in a result can be longer than the one that was asked for**, and
  the rates lower, if the load generator was behind at the end. What it sent late
  used to count, but not the time in which it did.
- **Requests that run into the connect timeout count as timeouts**, no longer as
  failed connections, so `--max-refused` does not include them.
- **DNS replies with a response code such as SERVFAIL or REFUSED are errors**, as
  the query was not answered. Only NOERROR and NXDOMAIN are not. They used to count
  as successful.
- **`test` and `leader` have a result when they are interrupted** with Ctrl-C or
  `kill`: they stop the load, wait for the requests in flight, and print it. They used to
  end at once, and the agents went on without their leader. A second signal ends the
  wait, and a third one the program. As before, it is ended by the signal in the eyes
  of a shell, which then ends its loop or script and has the status 130 or 143. A CI
  runner that kills after some seconds may need a shorter `--drain-timeout`.
- **Whoever reads stderr too slowly no longer holds up a test**, for example a terminal
  after Ctrl-S. What is said meanwhile is written later. If more than 1 MB waits, the
  rest is left out, and a line says how many messages are missing. A file always gets
  all of them.
- **`agent` and `leader-server` end with 2 if a certificate is missing** or cannot be
  used, as the other commands do. It was 1.
- **A leader uses no proxy from the environment any more**, such as that in `http_proxy`,
  and follows no redirects, neither for its agents nor for external metrics. If it only
  reaches them through a proxy, it needs a route to them or a tunnel, which passes the
  connections on as they are.

### Results and metrics

`test` and `leader` print results in the same format now. It is also what a leader
stores and answers, and what an agent answers. A name says the unit: `_ms`, `_secs`,
`_rps`, `_mbps`, and `_ratio` from 0 to 1. What is not known is `null` instead of 0.
The new field `format_version` is 2. It goes up when a field is renamed or removed.

- **HTTPS targets are offered X25519 first**, then P-256, then P-384, for the key
  exchange. Builds with newer versions of the TLS library offered P-384 first. Figures
  of tests with many new HTTPS connections can change, both of the target and of
  NetAnvil. A target that prefers P-384 itself, as servers with current versions of
  rustls do, now asks for another round trip to get its key: for every new connection
  with `--target-no-resumption`, and else only for the first ones.

- **`error_rate` is `error_ratio`**, still from 0 to 1. `error-rate` in `--require` is
  in percent and counts more, such as requests that were not sent.
- **Latencies of `test` are in milliseconds.** They were in seconds. `latency_p99` is
  gone, so that no script takes one for the other.
- **`nodes` is `agents`**, the word that commands and options use.

| `test --output json` before | `leader` and stored results before | Now |
|---|---|---|
| `duration` | `duration_secs` | `duration_secs` |
| `request_rate` | `request_rate` | `request_rate_rps` |
| `error_rate` | `error_rate` | `error_ratio` |
| `latency_p50`, `_p90`, `_p99`, `_max` (seconds) | `latency_p50_ms`, `_p90_ms`, `_p99_ms` | `latency_p50_ms`, `latency_p90_ms`, `latency_p99_ms`, `latency_max_ms` |
| `total_bytes_sent`, `total_bytes_received` | | `bytes_sent`, `bytes_received` |
| `saturation.backpressure_drops` | | `backpressure_drops` |
| `saturation.*_ns`, see [below](#names-of-delays) | | `saturation.*_ms` |
| `saturation.rate_achievement` | | `saturation.rate_achievement_ratio` |
| | `nodes[]` | `agents[]`, now with everything that the whole result has |
| | `nodes[].node_id` | `agents[].id` |
| | `nodes[].current_rps` | `agents[].request_rate_rps` |

In `saturation`, the values for `cpu_affinity_ratio` and TCP are `null` if nothing was
sampled, and in the sum of several agents. Each agent has its own.

**Older leaders cannot read new results.** They skip such files in `--results-dir`, with
a warning, and leave them alone. Results that older ones have stored can still be read,
and are shown in the new format.

The live numbers have the names of the result: `GET /metrics` of an agent and of `test
--api-port`, and `GET /tests/{id}/metrics` and `progress` of a leader. What is about the
latest control interval is in an object `window`, which is `null` when no test runs:

| Before | Now |
|---|---|
| `current_rps` | `window.request_rate_rps`. In `GET /status`, `request_rate_rps` |
| `latency_p50_ms` and the like, `throughput_send_mbps`, `throughput_recv_mbps`, `saturation` | the same in `window`. The throughput of an agent was that since the start |
| `error_rate` | `error_ratio` since the start, `window.error_ratio` |
| `packets_sent`, `packets_received`, `packets_lost` | `packets.sent`, `packets.received`, `packets.lost`; `packets` is `null` for other protocols than UDP and DNS |
| `timeout_count` | `timeouts` |
| `saturation.in_flight_drops` | `in_flight_drops`, since the start |
| `saturation.in_flight_count`, `saturation.in_flight_capacity` | `window.in_flight`, and `window.in_flight_limit`, which is `null` without a limit. No longer in the result |
| `active_nodes` (leader) | `active` of each of the `agents[]` |
| `latency_buckets` | only for Prometheus |

The messages in `first_errors` are `[hidden]` for clients that may not change the test, as
with a certificate for `metrics` or, at a leader or a test, a `viewer`: they can tell what
the target answers, and quote a plugin.

Metrics for Prometheus have the same names everywhere, and units as Prometheus wants
them. All begin with `netanvil_`:

| Before | Now |
|---|---|
| `bytes_sent_total`, `bytes_received_total` | `sent_bytes_total`, `received_bytes_total` |
| `latency_nanoseconds` (histogram) | `latency_seconds`, also at a leader, with finer buckets below 1 ms and one of 30 s |
| `latency_p50_seconds`, `latency_p90_seconds`, `latency_p99_seconds` (leader) | `window_latency_seconds{quantile="0.5"}` and so on |
| `request_rate`, `target_rps` | `requests_per_second`, `target_requests_per_second` |
| `error_rate` | `error_ratio` |
| `scheduling_delay_mean_nanoseconds`, `scheduling_delay_max_nanoseconds` | `scheduling_delay_mean_seconds`, `scheduling_delay_max_seconds`, and the others as [below](#names-of-delays) |
| `rate_achievement` | `rate_achievement_ratio` |
| `node_request_rate` | `node_requests_per_second` |
| `node_latency_p99_seconds` | `node_window_latency_seconds{quantile="0.99"}` |
| `arbiter_ceiling`, `arbiter_floor`, `arbiter_failure_rate` | `arbiter_ceiling_requests_per_second` and so on |
| `arbiter_backoff_count` | `arbiter_backoffs_total` |
| `arbiter_cooldown_remaining` | `arbiter_cooldown_remaining_seconds` |
| `arbiter_exploration_progress`, `arbiter_ticks_since_increase` | gone |

Those of the arbiter now have the label `node_id` like all others. An agent without a
test only has `netanvil_test_running 0`, instead of zeros for everything. After a test,
counters stay as they were and what belongs to a window is missing.

The report for people that `leader` prints has the form of the one of `test`.

### Names of delays

A request is now handed to its worker shortly before it is due, so these figures
mean something else than before. They are in the `saturation` part of JSON
results and reports, in the metrics for Prometheus, and in the event log.

| Before | Now | Meaning |
|---|---|---|
| `timer_lag_mean_ns`, `timer_lag_max_ns` | `timer_delay_mean_ms`, `timer_delay_max_ms` | handed to the worker after it was due. Normally 0 |
| `channel_transit_mean_ns`, `channel_transit_max_ns` | `worker_delay_mean_ms`, `worker_delay_max_ms` | due and handed out, but the worker was asleep or busy |
| `dispatch_gap_mean_ns`, `dispatch_gap_max_ns` | `task_delay_mean_ms`, `task_delay_max_ms` | from then until the request started |
| `netanvil_timer_lag_*_nanoseconds`, `netanvil_channel_transit_*_nanoseconds`, `netanvil_dispatch_gap_*_nanoseconds` | `netanvil_timer_delay_*_seconds`, `netanvil_worker_delay_*_seconds`, `netanvil_task_delay_*_seconds` | the same |
| `timer_lag_us`, `channel_transit_us`, `dispatch_gap_us` (event log) | `timer_delay_us`, `worker_delay_us`, `task_delay_us` | the same |

A new rate and the end of the test take effect up to a millisecond later than
before. Workers now poll shortly before a request is due unless they are short
of CPU time. `--no-spin` turns that off, which is better if the target runs on the
same CPUs.

`scheduling_delay_mean_ms` and `scheduling_delay_max_ms` were in nanoseconds, too, but
mean the same as before. For each request, it is the sum of these three, and so are the
means, but not the maxima.

### Arguments

| Before | Now |
|---|---|
| `--rate-mode pid` with `--pid-metric M --pid-target V` | `--rate-mode adaptive --setpoint M=V`. The old form has been an error for a while |
| `--pid-kp`, `--pid-ki`, `--pid-kd` | `--gains KP,KI,KD`. The units have changed, so the old values must not be used again, see [Gains of a setpoint](#gains-of-a-setpoint) |
| `--rate-mode ramp` | `--rate-mode adaptive`, which takes the same `--ramp-*` options |
| `--pid-min-rps`, `--pid-max-rps`, `--pid-autotune-duration` | `--min-rps`, `--max-rps`, `--autotune-duration`. The old names still work |
| `--pid-constraint` | `--limit`. The old name still works, and now has an effect |
| `--rate-config FILE` without `--rate-mode` | The same with `--rate-mode adaptive`. The file was ignored. It has to contain an `Adaptive` configuration |
| `--url host:port`, without a scheme | Add `http://`. Other protocols always needed a scheme |
| `--url` with an unknown scheme, such as `ftp://` | Still an error, but now one that lists the schemes. In capital letters, as in `TCP://`, they work for all protocols |
| `--url ' tcp://host:port'`, with a space before the scheme, also in the targets of a test as JSON and in `PUT /targets` | An error. Leave out the space |
| `--url http://user:password@host` | `--header 'Authorization: Basic ...'`. The name and password were not sent, without a message. Redis takes `--redis-password-file` |
| `--chunk-size` | `--request-size` for `stream` and `bidir`, `--response-size` for `maerts`. It had no effect |
| `--trusted-san` | Nothing. Agents only obey clients whose certificate says that they are a leader |

These were ignored and are errors now:

- Options for another protocol than that of the target, such as `--method` with
  `tcp://` or `--payload` with `dns://`. With their default value, they are
  accepted.
- Options for another rate mode, such as `--latency-limit` without `--rate-mode
  adaptive`, `--rps` with `--rate-mode step`, or any of them with `--rate-config`.
- `--persistent-ratio` and `--conn-lifetime` without `--connection-policy mixed`,
  `--delimiter` without `--framing delimiter`, and options that describe requests
  together with a plugin that generates them.
- `--plugin-type` other than `auto` without `--plugin`, and `--event-sample-rate`
  without `--event-log-dir`.
- A `--control-interval` below one second. `test` and agents used one second instead,
  only `leader` used the value.
- 0 for `--max-requests`, `--max-errors`, `--max-refused` and `--max-bytes`. The test
  ended before it had really begun, and passed in most cases. For no limit, leave the
  option out.
- Durations of more than 365 days, as for `--duration` and `--timeout`. The limit was ten
  years, and `--drain-timeout` was reduced to 24 hours without a word.
- Options for another TCP mode: `--framing`, `--delimiter` and `--no-response`
  other than with `echo`, sizes with `echo`, `--request-size` with `maerts`,
  `--response-size` with `stream`, `--latency-us` other than with `rr`, `crr` and
  `maerts`, and `--error-rate` other than with `rr` and `crr`.
- `--connection-policy` other than `keepalive`, and with it `--conn-lifetime`, with
  `--mode crr`. Every request has a connection of its own there. Leave them out, or
  use `--mode rr`.
- `--target-*` without an `https://` target or a plugin.
- `--ramp-multiplier`, `--baseline-floor` and `--ramp-max-errors` together with a
  limit of one's own that takes their place.
- A limit or setpoint for an `external:` signal that nothing provides. If the
  signal stops during the test, the rate no longer rises, and the result has a note.
  It used to rise as if there were no such limit. `"on_missing": "Ignore"` in
  `--rate-config` brings that back.
- More than one of `--payload`, `--payload-hex` and `--payload-file`.

These were ignored and have an effect now:

- `--payload`, `--payload-hex` and `--payload-file` for HTTP targets are the body.
- `--delimiter` of `leader`.

`--mode stream`, `maerts` and `bidir` without a size and payload transfer 65,535
bytes per request instead of none. The modes `echo`, `rr` and `crr` without a
payload and size are errors, as such a test would transfer nothing.

HTTP methods in lower case, such as `--method get`, are errors. They were sent as
they are, and `get` is not `GET` for a server.

Over HTTP/1.1, a request without a body has no `Content-Length: 0` any more, except
for `POST`, `PUT` and `PATCH`. Over HTTP/2, `OPTIONS`, `TRACE` and methods of your
own still carry it.

### Plugins

- **Plugins have limits**: 10 seconds to load, 1 second for each call and 128 MiB of
  memory for each core. A plugin that needs more takes `--plugin-load-timeout`,
  `--plugin-call-timeout` and `--plugin-memory`, or `plugin.limits` in JSON.
  Agents have limits for what a test may ask for, see `--max-plugin-memory` and the
  two options after it in netanvil-cli-agent(1).
- **Plugins cannot reach the machine any more.** Lua has no `io`, `require`,
  `load`, `debug`, `ffi` and `jit`, and of `os` only the functions for time. WASM
  modules cannot open files or sockets, and only import from WASI. Rhai has no
  `import` and `eval`. Put data such as a pool of users into the script. The
  complete list is in [Limits and Access](plugins.md#limits-and-access).
- **Agents refuse JavaScript plugins** unless they are started with
  `--allow-js-plugins`.
- **A request that a plugin cannot generate is not sent.** It used to be replaced by
  another one, or took default values for fields of the wrong type. Now it is a
  generator error, which counts as failed for `--require`.
- **What a plugin gets wrong is an error, not ignored.** That is a field that does not
  exist, such as `header` for `headers`, in a request, in `response_config()`, and in
  the configuration of a hybrid plugin. A `url`, and every URL pattern of a hybrid
  plugin, has to begin with `http://` or `https://`. The message names the field,
  and in `headers` also the header or the entry.
- **A list with a gap is an error in Lua**, such as `{ a, nil, b }`, which an
  expression like `cond and x or nil` in the middle of a list gives. It used to end
  at the gap. This applies to lists of headers, of `args` of Redis and of URL
  patterns. Add entries with `table.insert` instead.
- `on_response` gets the body for TCP, UDP, DNS and Redis too, if `response_config`
  asks for it. It was always nil. A plugin that asks where there is never a body, such
  as in the TCP mode `sink`, no longer loads. Nor does a Rhai or JavaScript plugin for
  DNS with `body: true`, because a DNS message is not text: use `body: "bytes"`, or
  leave it out.
- Responses that wait for `on_response` can have `--plugin-memory` bytes on each core.
  More are dropped, as more than 1024 already were, and the log now says so.
- In JavaScript, a body that is not UTF-8 is a string in which such bytes are
  replaced, as in Rhai. It was null. `body: "bytes"` in `response_config` gives the
  bytes, in both languages.
- A Rhai plugin that defines `generate`, `init`, `update_targets`, `on_response` or
  `response_config` only with another number of parameters no longer loads. Such a
  function was never called.
- `headers` can also be a map, such as `{ ["X-User"] = "1" }`. Requests with such a
  table were sent without these headers.
- `weight` in hybrid plugins has an effect. All patterns were used equally often.
- A plugin that does not stop costs the test its success, but no longer its result:
  see `stuck_threads`.
- A leader can take a plugin without `--url`, and there are Rhai plugins
  (`--plugin-type rhai`, files ending in `.rhai`).
- Building with Lua 5.4 instead of LuaJIT takes `--no-default-features --features
  lua54`.

### Configurations and submitted tests

**A test has one JSON format.** `POST /tests` of a leader daemon, `POST /test/start` of
an agent and files for `--rate-config` had two, with different names for the same
thing. Now a field has the name of its option everywhere, and durations are text such as
`"30s"`.

| `POST /tests` before | `POST /test/start` before | Now, in both |
|---|---|---|
| `num_cores` | `num_cores` | `cores` |
| `error_status_threshold` | `error_status_threshold` | `protocol.error_threshold` |
| `autostop_threshold` | `autostop_threshold` | `max_errors` |
| | `refusestop_threshold` | `max_refused` |
| | `target_bytes` | `max_bytes` |
| | `warmup_duration` | `warmup` |
| | `bandwidth_limit_bps` | `protocol.bandwidth` |
| | `md5_check_enabled` | `protocol.check_md5` |
| | `"graceful_shutdown": false` | `"drain_timeout": "0s"` |
| `timeout` | `connections.request_timeout` | `timeout` |
| | `connections.max_in_flight_per_core` | `max_in_flight` |
| | `connections.max_connections_per_core` | `protocol.connections.max_connections` |
| `connection_policy` | `connections.connection_policy` | `protocol.connections.connection_policy` |
| | `connections.connect_timeout`, `connections.dns_mode` | `protocol.connect_timeout`, `protocol.dns_mode` |
| `method`, `headers`, `http_version` | the same, and `tls_client`, `tracked_response_headers`, `response_signal_headers`, `health_sample_rate` | the same names in `protocol` |
| `"protocol": null` for HTTP | the same | `"protocol": {"type": "Http"}`, or leave it out |
| `"external_metrics_url": "http://a/load", "external_metrics_field": "cpu"` | the same | `"external_metrics": {"url": "http://a/load", "field": "cpu"}` |
| `"duration": "30s"` | `"duration": {"secs": 30, "nanos": 0}` | `"duration": "30s"`, and so for all durations |
| `"gains": {"kp": 1, "ki": 1, "kd": 0}` | the same | `"gains": {"kp": 1, "ki_per_s": 1, "kd_s": 0}`, with values in [other units](#gains-of-a-setpoint) |
| `"tracking_gain": 0.5` | the same | Leave it out. There is no such setting any more |
| `"rate": {"type": "Static", "rps": 5}` | `"rate": {"Static": {"rps": 5}}` | `"rate": {"type": "Static", "rps": 5}`, also in a file for `--rate-config` |

Options that only have an effect on some protocols are in the section of the protocol,
`protocol`. This test in the format of `POST /tests` before

```json OldTestConfig
{"targets": ["http://a/"], "duration": "30s", "rate": {"type": "Static", "rps": 5},
 "num_cores": 2, "method": "PUT", "connection_policy": "AlwaysNew"}
```

is now

```json TestConfig
{"targets": ["http://a/"], "duration": "30s", "rate": {"type": "Static", "rps": 5},
 "cores": 2,
 "protocol": {"type": "Http", "method": "PUT",
              "connections": {"connection_policy": "AlwaysNew"}}}
```

- The sections of `Http`, `Tcp` and `Redis` have `connections`, with `max_connections`,
  `connection_policy` and `tcp_fast_open`. UDP and DNS have none.
- Options that have no effect on the protocol of an old test, such as `method` for
  `udp://`, are left out of the new one. The error names them if they were not the
  default.
- Programs built from source after 0.1.36 already had the names of today, but the
  options of HTTP and `connections` beside `protocol`. This is refused in the same way.
- The old format is refused. The error shows the same test in the new one, without what
  may be secret, and `--rate-config` does so too. Where the default has changed, it has
  the old one: `"timeout": "30s"`, which is shorter for UDP and DNS now, and
  `"on_missing": "Ignore"`. A test with more than 1 MiB or 5,000 values is only refused.
  One that still has `[fill in]` or `[hidden]` in the place of
  a value is refused.
- For an agent, all fields but `targets`, `duration` and `rate` can now be left out.
- `config` in the answer to `GET /tests/{id}` has the new names as well, and durations
  in their usual form: a test with `"5m"` has `"300s"` there.
- A leader daemon reads the tests that older versions have stored. It writes a file
  again when its test ends, or to remove a password from it. After that, an older
  release does not find this test any more. Keep a copy of the directory if you may have
  to go back.

Apart from the names:

- The errors above also apply to JSON: options that have no effect are refused. That is `tls_client` without an `https://` target or a
  plugin, `control_trace` without an adaptive rate, `method` with a plugin, everything
  that is only for another protocol, such as `method` and `error_threshold` for
  a `udp://` target, for which there is no place any more, a `connection_policy` for TCP in mode `crr`, and in the section
  of the protocol:
  - TCP: `framing` other than `raw` and `expect_response: false` except in mode
    `echo`, `request_size` in `echo` and `maerts`, `response_size` in `echo` and
    `stream`, `payload_hex` in `maerts`, `latency_us` and `error_rate` as on the
    command line. The size of the messages in `echo` is that of the payload, so
    leave the sizes at 0. In `rr` and `crr`, `payload_hex` needs a `request_size`:
    without one, nothing of the payload would be sent.
  - UDP: `max_sockets` with `sequenced` matching, and without `expect_response` also a
    `loss_timeout` other than 1 second.
- A `control_interval` below one second is refused as well, and so is 0 for
  `max_requests`, `max_errors`, `max_refused` and `max_bytes`.
- Agents refuse `criteria` in `POST /test/start`, as they do not judge results. A
  leader and `netanvil-cli test` do.
- The leader daemon removes passwords and private keys from the tests that older
  releases have stored.
- Queued tests that contain a password or a private key fail if the leader daemon
  is restarted, as those are no longer stored.
- Tests that were waiting in a leader daemon run when the new release is started. Those
  of 0.1.36 are there as well, which forgot them whenever it was restarted, but went on
  to list them as `queued`. Look for this status in `GET /tests` before the upgrade: to
  get rid of such a test, remove its file from `--results-dir` while no daemon runs.
- A waiting test that the new release does not accept, for example because it is beyond
  one of the limits below, does not run. It has the status `failed`, with an `error` that
  says why, and the others go on. Tests that have ended stay as they are, whatever is in
  them. If a setting cannot even be read, such as a `mode` of TCP that does not exist,
  then `GET /tests/{id}` has no `config`, and the file is not changed.
- Headers that would fail every request are refused, at the start of a test and by
  `PUT /headers`, which answers 400:
  - an invalid name or value, and any header for a protocol other than HTTP;
  - a `Host` that is no valid authority, such as `a b`;
  - more than 1,000 headers;
  - a `Content-Length` that is not a number, is given twice, or differs from the
    length of the configured body (0 without one). The right one is sent where one is
    needed, so the header can be left out. With a plugin, which generates the bodies,
    any number is accepted.
- Leader and agents have to be of the same release. A leader refuses agents with another
  version of the cluster protocol: among other things, they would measure the service
  time differently.
- A test can still have up to 64 MiB, but no more than 2,000,000 values. This concerns
  a plugin above 2 MB as an array of numbers: write it as base64 text.
- A test for agents can have at most 500,000 targets.
- Up to 1,000 tests of one person can wait, which take up to 128 MiB of memory together.
  `POST /tests` answers 429 if there are more, and 503 if others are just submitting
  several large ones. Such a test can be submitted again later. Those that are waiting
  during the upgrade stay, however many they are. See [the limits](architecture.md#limits-for-large-tests).
- A program that submits tests, however small, should send their `Content-Length`. The
  service cannot know how large a body with `Transfer-Encoding: chunked` will be, so it
  counts as a large one: one person can only submit one at a time, and may have to wait
  for others.
- A test can have at most 1,000 `criteria`, 1,000 `tracked_response_headers`, 1,000
  `response_signal_headers` and 100 `constraints`. The names of signals and of tracked
  headers and the `id` of a constraint can have up to 256 bytes.
- `PUT /signal` answers 400 if the name has more than 256 bytes, and 429 if a test gets
  more than 100 different ones within 9 seconds. `PUT /rate` and other changes are
  answered with 429 if a test cannot take them as fast as they come.
- One person can make 600 changes within a minute, among them the tests that they
  submit, at a leader daemon and at the control API of a `test`. The next one is answered
  with 429, and `Retry-After` says when there is room again. Signals do not count, and a
  test, or the hold of its rate, can always be ended.
- One user can log in 600 times within a minute, and then gets 503.
- The values of all tracked headers of a node can have 256 KiB together. Beyond that they
  are counted as other values, as they already are beyond 100 values of a header.
- A line of the log is cut after 8 KiB. If the same place in the program writes more
  than 1,000 lines within a minute, the rest of them is left out, which the log says.
- The ID of a test ends with 8 random characters instead of 4.

#### Gains of a setpoint

The gains now belong to the *relative* error, `(target - value) / target`, and to
seconds instead of control intervals. In JSON, their names say so: `kp`, `ki_per_s` and
`kd_s`. JSON with `ki` or `kd` is refused, in a submitted test, in a file for
`--rate-config` and for the action `set_gains` of a running test, and the error says why.

- Gains in the JSON of a test or a file had no effect in 0.1.36: it tuned its own,
  without a message. For the same behaviour, leave out `gains`.
- `--pid-kp`, `--pid-ki` and `--pid-kd` of `test`, and `set_gains`, did have an effect.
  The best replacement is to leave them out as well, or to start with `kp` = 0.05 and
  `ki_per_s` = 0.005. There is no exact conversion, as the controller itself is another
  one. For an old `ki` of 0, this comes close:

  | Now | From the old values |
  |---|---|
  | `ki_per_s` | old `kp` * target / control interval in seconds |
  | `kp` | old `kd` * target |
  | `kd_s` | 0 |

  The old `ki` has no counterpart. For example, `--pid-kp 0.001` with a target of 50 ms
  and an interval of 3 s is about `ki_per_s` = 0.017.
- Stored tests keep their controller. Those of 0.1.36 contain the automatic tuning
  that was really used.
- `GET /controller` shows the gains under the new names, too.

### Control APIs

The API of an agent, of `test --api-port` and of the leader daemon now agree in what
they accept and refuse, see [Control API](architecture.md#control-api).

| Request | Before | Now |
|---|---|---|
| A change of a test that waits for its last requests: `PUT /hold`, `PUT /rate`, `DELETE /hold`, `PUT /targets`, `PUT /headers`, `PUT /signal` | 200, without effect | 409 |
| `GET` and `PUT /controller` during that time | 500 after a moment | 409 |
| `GET /status` during that time | `running` | `draining` |
| `GET /status` before the first control interval is over | An empty state | `running`, or `starting` while an agent prepares the test |
| The first `POST /stop` to an agent during that time | Ended the test at once, without waiting | No effect, only a second one ends the test at once. That is also so with `test --api-port` |
| `PUT /targets` if a plugin would ignore new targets, for example a hybrid one | 200, without effect | 409, see [plugins](plugins.md#new-targets-while-a-test-runs) |
| `PUT /signal` to an agent without a test, or with that of a leader | 200, without effect | 409 |
| `PUT /tests/{id}/hold`, `rate`, `signal` and `controller`, `DELETE /tests/{id}/hold` and `GET /tests/{id}/controller` with an unknown ID | 409 | 404 |
| The same requests about a test that is being cancelled, or waits for its last requests | 200, without effect | 409 |
| `DELETE /tests/{id}` when the load has ended by itself | The test was cancelled, although nothing was missing | No effect, the `action` is `waiting`. A second one cancels the test. The same goes for Ctrl-C and `kill` with `leader` |
| A second `DELETE /tests/{id}` | No effect | Ends the wait for the last requests. Agents that do not confirm it within 4 seconds count as lost |
| A method that a path does not have | 405 without a body | 405 with the reason as JSON |
| A body above 64 KiB, except that of a test and of `PUT /targets` | Accepted up to 64 MiB | 413 |

A script that waits for the end of a test with `GET /status` should go on waiting
while the state is `starting`, `running` or `draining`, and not wait for `completed`:
an agent shows that for only 5 seconds, and not after a test that has failed. `GET
/test/result` of an agent answers 404 until the test is over, and has the result as
soon as the state is no longer `draining`. With `test --api-port`, there is no answer
any more when the test is over. Messages about missing fields of a body have other
words.

### The test server

- **The number of lost segments is gone**: `netanvil_server_tcp_lost_total` of
  `--report prometheus`, and `tcp_lost` of `--report json`. The kernel says how many
  segments it takes to be lost at a moment, and adding that up over samples counted
  the same ones again and again. `netanvil_server_tcp_retransmits_total` and
  `tcp_retransmits` remain.
- **A `--tcp-health-sample-rate` below 0.0 or above 1.0, or `NaN`, is an error.**

### Programs that use the Rust crates

**Configured headers are no longer in `HttpRequestSpec::headers`.** This compiles
without a change and then ignores them: `HeaderTransformer` puts the headers of the
configuration and of `PUT /headers` into the new field `shared_headers`. An executor
or transformer of your own that only reads `headers` does not see them.
`HttpRequestSpec::all_headers()` yields those of both fields. Names in
`shared_headers` are in lower case.

**`RequestGenerator::target_changes` says whether a generator takes new targets.** One of
your own with `update_targets` also needs this method, which returns
`TargetChanges::Taken`. Without it, `netanvil-runner` reports that new targets would be
ignored. Whoever runs a test for `SharedState` has to pass
`PreparedTest::target_changes()` to `SharedState::set_target_changes`, or `PUT /targets` is
refused.

These no longer compile:

- `TestConfig` and `QueueConfig` have `external_metrics: Option<MetricsSource>` instead
  of `external_metrics_url` and `external_metrics_field`. `HttpSignalPoller::new` takes
  a `MetricsSource`, in both crates that have one, `HttpSignalPoller::from_config` is
  gone, and `MetricsSource::check_url` replaces `check_metrics_url`.
- The fields of `TestConfig` that are only for HTTP are in
  `ProtocolConfig::Http(HttpProtocolConfig { .. })`, and `connections` is in that of
  each protocol that has some. `TestConfig::protocol` is no `Option` any more, and HTTP is
  its default. `TestConfig::protocol_kind()` is `protocol.kind()`, and
  `protocol.http()` has the options of HTTP, if it is one.
- `RedisProtocolConfig::password`, `RedisConfig::password` and the certificates and the
  key of `TlsClientConfig` are a `Secret`, which does not print what it is. Make one with
  `.into()`, and read it with `reveal()`. `TlsClientConfig::has_private_key` is gone.
- `HttpRequestSpec::body` is an `Option<Bytes>` instead of an `Option<Vec<u8>>`. Add
  `.into()` to the vector. `SimpleGenerator::with_body` takes the same, and so does
  `generator_factory`, which has the body as a third argument.
- A `HttpRequestSpec { .. }` without `shared_headers` needs `..Default::default()`.
- `HttpRequestSpec` is not `Send` any more. Send what you need of it to another
  thread, not the whole.
- `TimingBreakdown` has the new fields `connection_wait` and `fast_open`, and
  `..Default::default()` sets both to nothing. An executor of your own that makes requests
  wait for a connection should set `connection_wait`. `total` still contains it, and
  `service_time()` does not. `fast_open` is `None` unless your executor opens connections
  with TCP Fast Open.
- `ExecutionResult` has a new field `bytes_received`, from which the received bytes are
  counted. An executor of your own has to set it to all that arrived, with what the
  protocol adds. `response_size` is what plugins and the event log see.
- `TestSpec` and the types for its rate are gone. `TestConfig` has the same options, and
  its fields have the names from the table [above](#configurations-and-submitted-tests).
  `TestQueue::enqueue` takes a `TestConfig`, and `enqueue_config` is `enqueue_own`.
- `netanvil_api::control::ControlApiDoc` and `netanvil_distributed::leader_api::LeaderApiDoc`
  are gone, and so is `leader_server::handle_prometheus`. The documentation is made from
  the routes.
- How threads are assigned to CPUs has moved from `netanvil_core::isolation` to
  `netanvil_core::placement`, and everything about the CPUs themselves to
  `netanvil-topology`. It has types for the numbers of CPUs and for sets of them.
- `ControlServer::new` makes the channel for commands itself, and also returns a
  `TestSide`: what the test has to be given. The test has to call its `on_drain`.
- `Protocol::from_target` returns an error for an unknown scheme instead of `Http`, and
  `Protocol::default_request_timeout()` is now `facts().default_request_timeout`.
  `SharedState::protocol()` is `None` until the test is known.
- Routes of a service that is made with `netanvil-serve` accept bodies of up to 64 KiB.
  `Routes::add_large` instead of `Routes::add` allows 64 MiB. `JsonBody::read` has a third
  argument, a closure that gets the value, and the second one is an `Explain`. The
  closure runs on another thread if the body is large, so everything that takes long with
  it belongs there.
- `netanvil_core::TestResult` cannot be serialized any more, and `netanvil_core::Report`
  is gone. `netanvil_api::document` makes a `netanvil_proto::ResultDocument` of a result,
  which has also replaced `StoredTestResult` of `netanvil-distributed`. `MetricsView` is
  `netanvil_proto::LiveView`, and `DistributedCoordinator::on_progress` gets one.
- `netanvil_proto::ApiResponse` is in `netanvil_serve`, and `WorkerCommand::UpdateRate`
  is gone: `WorkerCommand::Hold` does the same. The handlers of the control API are in
  `netanvil_api::control`.
