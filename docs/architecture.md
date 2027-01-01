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
request schedulers and hands requests out through bounded channels, shortly
before they are due. I/O workers start each request by their own clock at the
time it is due — they have no other scheduling logic. This separation means an I/O worker stalling on a slow response does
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
A worker must not use compio's own pool of blocking threads (`spawn_blocking`,
files, `ToSocketAddrsAsync`): its driver can miss that such a call has finished,
and then sleeps until something else happens. A channel always wakes the worker.
In a debug build the workers have no such threads, and compio panics when it wants
one, so the tests find any use. A release build keeps them for old kernels, on
which compio needs them for operations that io_uring does not have there.

For HTTP, `netanvil-http` runs hyper's HTTP/1.1 and HTTP/2 connections directly
on compio sockets. It opens and pools the connections itself: that way each
request can report how long its name resolution, TCP connect and TLS handshake
took and which of them failed, and connection limits and policies are exact. TLS
is rustls, which supports TLS 1.2 and 1.3 with ECDHE and AEAD cipher suites, but
nothing older (no TLS 1.0 or 1.1, CBC suites, or RSA and DHE key exchange);
certificates and trusted roots are loaded once, when the test is prepared. To
targets it offers X25519 first, then P-256, then P-384, the order of common
clients apart from their post-quantum hybrid.
Requests that need the same host name at the same time share one lookup, which
runs on a thread of the executor's own and reports back through a `flume`
channel. HTTP/1.1 connections carry one request at a time and are reused most
recently used first. All HTTP/2 requests of a core to one target share one
connection.

A server may close a kept connection at any time. A request that finds it closed
moves to another connection, and the user does not notice. A worker that is busy
learns of a close late, so the kernel is asked before every reuse of a connection.
That costs about 0.2 us of CPU time per request. A request can still end up on a
connection that is lost:

- *The server closes while the request is on its way, or about to be sent by a busy
  worker.* The bytes leave at the end of a turn of the event loop. No client can
  prevent that.
- *The server ended TLS (`close_notify`), but has not closed the TCP connection.*
  The kernel does not know of that, only the worker once it has read the message.
- *Other requests are using the same HTTP/2 connection.* It is not checked then.

The request then fails with `connection closed before message completed` or a
similar error. It is not repeated, because the server may have acted on it. A
server that announces the end of a connection, with `Connection: close` or the
`GOAWAY` of HTTP/2, avoids this.

compio comes from a fork with linked SQE support for io_uring (see the
`[patch.crates-io]` section in the workspace `Cargo.toml`), which
`netanvil-test-server` uses.

### The clock

The threads that send requests (timer, coordinator, I/O workers) ask
`netanvil-clock` what time it is, and for every wait: the sleeps and timeouts of
tasks, and the waits of a whole thread for a channel or an instant. In a normal
build these are the calls of the system, of compio and of flume, and nothing
more.

Tests build the crate with its feature `sim` and can put a thread on a simulated
clock (`netanvil_clock::sim::Sim`). That clock stands still while the thread
computes, and jumps to the next thing that is due when the thread waits. So a
test of timing takes no time, runs the same way on every machine, and says
exactly what happens when: 1000 requests a second for one second are 1000
requests, each handed out between 750 us and 1 ms before it is due. What comes
from outside in such a test, such as a command or whoever takes requests from a
channel, is scheduled on the same clock. `Sim::block_on` is an event loop for
the tasks of a worker that jumps in the same way when no task can run, after
real I/O that is ready has been delivered.

A simulation has one thread, and a test has several. So the engine starts its
threads through `netanvil_clock::thread`. On a simulated thread that starts no
thread of the system, but a task of the calling thread that stands for one. The
timer and the workers then take turns while the thread of the test waits, which
is the coordinator, and the clock moves when none of them can go on. It is the
same `run()` as on real threads, so a test of the whole engine is exact as well:
five minutes with a minute of overload in the middle take a few seconds, and of
42,000 requests, each sent at its time, the target refuses 5,950. A thread that
computes says so with a blocking sleep. Its own clock is ahead until the clock of
the simulation is there, and the others go on meanwhile: that is a worker that is
stuck, or a timer that is behind.

The simulated clock does not wait for the kernel, so such a test has no socket.
Its target is a model behind `RequestExecutor` (`netanvil_test_servers::model`):
so many requests at a time, each for so long, so many that may wait, and a
refusal for the rest. The engine cannot tell its answers from those of a server.

What needs threads of the system, the kernel's own time or the time of a CPU
keeps the real clock, in tests and in the code: the breaks of real-time threads,
the wait for CPUs that another test still uses, ports that were closed recently,
sockets that the kernel has yet to give back, the watchdog of plugins, the thread
that polls `external_metrics`. A simulated test that asks for one of these is
refused, with what to do instead. The executors of the protocols, pinning and
real-time priority are tested on real threads with loopback sockets.

A single `Instant::now()` in between would compare instants of two clocks. In
the crates that are on the clock, clippy therefore denies it, and every other
way to the system's time, in library code (`clippy.toml` of each crate). The
places above say there why they are exceptions. A simulated thread never spins:
`Spin` turns itself off, as a clock that stands still never gets there.

The leader, the agents and the control API wait with the timers of tokio, whose
clock a test can pause: it then moves like the simulated one. What these tests
are about is rarely the load, but who is told what and when. So each of the
three can be tested without a test that sends anything:

- An agent runs its tests through a `TestRunner`. The one of a normal build
  starts `netanvil-runner` on a thread. Tests of the agent's protocol give it
  one that follows a script (`netanvil_agent::testing`): its tests are tasks on
  the paused clock, and report what a load generator would measure whose
  requests are sent when they are due and answered after a fixed time.
- A service can be asked over connections in memory (`netanvil_serve::Local`).
  Such a request goes through the handshake of TLS with the certificates of both
  sides, the permissions, the limits and the routes, as one from the network.
- The queue of a leader takes how it reaches its agents
  (`TestQueue::run_scheduler_with`), as its coordinator takes a `NodeClient`.

A leader, its agents and their scripted tests are then tasks of one thread, and
a test says at which millisecond a lease ends or a queued test begins. The few
parts of the engine that an agent uses outside a test read `netanvil-clock`,
which follows the clock of tokio there (`sim::follow`). The scripted runner and
the connections in memory are behind the feature `testing` of their crates, for
dev-dependencies only. Tests that are about the load itself keep real agents,
real targets and the real clock.

## Thread model

A running test has three kinds of threads:

```mermaid
graph TB
    subgraph coord["Coordinator (main thread, one tick per control interval)"]
        RC["RateController"]
        AM["AggregateMetrics"]
        SD["SaturationDetector"]
    end

    subgraph timer["Timer Thread (own core)"]
        HEAP["Min-heap of<br/>per-worker schedulers"]
    end

    subgraph workers["I/O Workers (one CPU each, compio)"]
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
per control interval (1 to 60 seconds). Each tick it drains metrics snapshots from workers, feeds a
`MetricsSummary` to the rate controller, and sends the resulting target RPS to
the timer thread. It also handles external commands (from the control API or
distributed leader) and computes saturation assessments. The coordinator holds
a `Box<dyn RateController>`, selected at startup based on CLI flags or config.

The **timer thread** runs without an async runtime. It owns one
`RequestScheduler` per I/O worker and keeps a min-heap of the next request time
of each. It works in rounds, at most one every 250 us: in each, it hands out all
requests that are due within the next millisecond, as `ScheduledRequest`s through
a bounded channel per worker, and then sleeps on its command channel. So it can
wake up late without making requests late, and rarely needs much CPU time. All
commands that are waiting are carried out before the next round, in their order.
Each new rate comes with the time at which it was decided. So if several are
waiting, each applies to its part of the schedule.

A request that was handed out counts, and is not taken back. A new rate therefore
applies from the last request that was handed out, up to a millisecond later than
decided, and a stop does not prevent the requests of the last millisecond. All
counts, and `max_requests`, stay exact. Only an abort drops what has not started,
and it counts that.

If the channel is full (capacity 1024, roughly 10 ms of buffering at 100K RPS),
the worker has time until the request is due. Then the request is dropped and
counted. The timer thread counts for each worker how many requests it handed out
and how many it dropped, because a worker that is stuck cannot count anything. It
is the only one that writes these counters, so they cost no atomic addition, and
the coordinator reads them each tick for backpressure detection. All totals are
sums over the workers. What a worker gives up itself is in its own metrics. Target updates, header updates and stop messages use a
separate unbounded channel per worker, so an overloaded worker cannot block the
timer thread.

With more requests than the timer thread can hand out, it does not sleep any more.
If it has real-time priority (`SCHED_FIFO`, which needs `CAP_SYS_NICE`), Linux does
not allow that: per CPU, such threads get 95% of each second by default, and then
nothing for the remaining 50 ms. So the timer thread takes breaks of 100 us, for a
share of 10% of the time (twice what the kernel wants; `Breaks` in `breaks.rs`).
Sleep between the rounds counts as well, so there are none at usual rates. The share
follows a lower `sched_rt_runtime_us` or control group limit. Below 50%, and
without the right to real-time priority, the thread uses nice -20 and takes no
breaks. Each timer thread keeps its own account. A break delays no request as long as
it is short compared to the millisecond by which requests are handed out early.

Workers never have real-time priority. They give up one that the process was started
with (`chrt`) and use nice -10 instead: a worker that is busy all the time would be
stopped by the kernel as well, and it could not take breaks without delaying requests.

**Threads that control a test** use nice -15 (`priority.rs`): the coordinator, the API
servers of a local test and of an agent, and the leader. They need little time, but on
a machine with too much to do, they would get it late. Then a stop or a new rate would
wait, and a leader could take an agent for lost. Loading a plugin is ordinary work and
has no such priority. Like all negative nice values, these need `CAP_SYS_NICE` or a
limit that allows them. `ulimit -e 35` is enough for -15. If less is allowed, the
threads that control a test take what they can get above the workers. Without any
right, all threads keep the priority of the process. Nice values only count among the
threads of a control group (and of a session, if the kernel groups by session).
Between groups, their CPU weights decide.

If the coordinator shares the only CPU of a worker, it interrupts that a little more
often, which the slowest 1% of the requests show: with one CPU and a debug build, a
p99 lateness of 19 instead of 5 us was measured. With a CPU of its own, there was no
difference.

**Waiting for the due time** is up to the workers (`spin.rs`). A worker starts each
request by its own clock, never before it is due. To sleep until exactly then would
make it late by the time that waking up takes, 10 to 50 us. So it wakes up
earlier, by as much as nearly all of its recent wake-ups took, between 5 and
100 us, and polls for the rest of the time. Responses are handled meanwhile. It only
does this when there is nothing else to do, and tries not to take CPU time that is
needed elsewhere:

- not if the worker has no CPU of its own, or if a CPU quota is not enough for all
  workers and the timer thread, because the kernel would stop them all;
- not for a while if threads wait for a CPU. The kernel counts for how long a
  thread was ready to run without getting one (`/proc/thread-self/schedstat`). If
  that is more than 5% of 10 ms, the worker sleeps until requests are due for the
  next 0.1 s, and for up to 10 s if it is still like that afterwards. Without this
  count, workers never poll;
- not with `--no-spin` (`spin` in the configuration).

A worker only notices when it has to wait itself, not when it makes others wait. With
its nice value of -10 it gets more CPU time than a target on the same CPU, and may
take some from it unnoticed. It does not know either that polling slows down the
other hyperthread of its core, or uses power that other cores need to run faster.
`--no-spin` is the right choice in these cases.

In a measurement with one worker on a quiet machine, the median lateness was 1 to 2 us
with polling. Without, it was about 40 us at 2,000 requests/s, 20 us at 10,000 and
20,000, and 11 us at 40,000, where the worker hardly sleeps.

**One timer thread for all workers** hands requests out through `flume` channels, which
use a mutex. A lock-free ring per worker could be faster, but the channel is not what
sets the limit at usual sizes. Handing out to 64 workers at 40,000 requests/s each was
measured to take 0.31 of a CPU, or 123 ns per request. With 256 workers and 10 million
requests/s in total it would take 1.81 CPUs, so a single timer thread is not enough
for that. One per group of 16 workers is, with the same channel. Not measured so far:
the cost of waking workers that are really asleep, and of the traffic between chiplets
and between sockets.

**Delays.** What makes a request late is reported in parts that add up to
`scheduling_delay`, for each request and for the means, but not for the maxima:

| Part | From | To | If it is high |
|---|---|---|---|
| `timer_delay` | due | handed out, if that is later | the timer thread does not get its CPU, or has too much to do |
| `worker_delay` | due and handed out | taken by the worker | the worker was asleep or busy |
| `task_delay` | taken | the request task runs | generator, transformer or other tasks are slow |

That a request waits in the channel until it is due is not a delay. How long it
does is `handout_lead`, the reserve of the timer thread. `spin_ratio` is the part
of the time in which workers polled for a due time. That is spare time, so it does
not count as load and plays no part in the saturation assessment.

Each **I/O worker** runs a compio event loop. On receiving a request, it calls
the generator, applies the transformer, then gives the request to a compio task,
which executes it and records its metrics. A task that is done waits for another
request, so there are as many as requests were in flight at once. Generation and
transformation are synchronous (run on the event loop); execution and recording
are async (run as `!Send` tasks on the same core). Hundreds of requests can be
in-flight concurrently on a single core without blocking the event loop. The
kernel does not interrupt the worker for every finished operation; it hands over
the results when the worker asks for more, which it does all the time
(`coop_taskrun`, from Linux 5.19).

The worker starts requests in small batches and gives way to the runtime after
each. It takes no further requests until all tasks of the last batch have run.
An overloaded worker therefore keeps completing requests, and the excess stays
in the bounded channel, where it is dropped and counted. Metrics snapshots go out
on a fixed cadence, whether requests arrive or not.

### Coordinator

`Coordinator::tick` only determines the order of things. Each concern has a type
of its own:

| Type | Concern | Also used by the leader |
|------|---------|-------------------------|
| `ControlLoop` | Rate controller, hold and release, controller updates | yes |
| `Limits` | Whether `max_requests`, an error threshold or `max_bytes` ends the test | yes |
| `Signals` | Merging polled, pushed and response header signals | `override_signals` |
| `summarize` (`netanvil-metrics`) | From counts and histograms to a `MetricsSummary` | yes |
| `SaturationDetector` | Load since the last tick, stalls, unresponsive workers | |
| `Threads` | Waiting for threads and noticing their failures | |

Merging a snapshot takes long compared with everything else that the coordinator
does, because of its histograms: about 0.1 ms if the latencies are close together,
0.2 ms if they spread over a factor of 1000. So each one is merged only once,
into an aggregate of the tick. The total gets that aggregate with the tick, which
is the same as merging the snapshots themselves, and so does the rate controller,
together with that of the warmup. Merging reads only the range of values that
occurred, unless that is large.

In a test on one node, `Limits` are checked every 100 ms, not once per tick. If
there are any, each worker sends its counts as often (`Counting`), without
histograms. They are only used for the limits; everything else comes from the
snapshots, of which there are two per control interval. Both keep a fixed cadence
from the start of the schedule, the workers 10 ms before the coordinator, so that it
never sees counts that are a whole interval old. When a limit ends a test, the
workers send a snapshot at once, and progress is shown once more 100 ms later: the
wait for answers can be long. A leader checks them when its agents
have reported, see [Distributed mode](#distributed-testing). Requests that are in flight then still complete, so the error
and byte counts can end up above their limits. `max_requests` is exact: the timer
thread has a permit (`SendPermit`) for a number of requests that count for the
result. When they are used up, the schedule goes on without sending. A worker
that does not send a request after all (dropped at the in-flight limit or not
generated) gives its permission back at once, so that another one replaces it.
The test ends when the last request is complete. Its duration and rates refer to
the time until one more would have been due: 3 requests at 4 rps take 0.75 s.

A worker that is behind when the test ends still sends what is in its channel.
The duration and the rates of the result then refer to the time until the last
request was sent, if that is more than 0.1% longer. So they do not claim a rate
that the client did not achieve.

### Threads and CPUs

`netanvil-topology` reads from `/sys/devices` which CPUs are threads of one physical
core, and which last-level cache (usually L3), NUMA domain, socket and kind each
core belongs to. Linux and `numactl` call a NUMA domain a *node*. Kinds of cores
differ in speed, like the performance and efficiency cores of a laptop. There is no
order between these groups: some servers have several L3 caches in a NUMA domain,
others several NUMA domains on one L3 cache.

`placement.rs` decides from this what runs where. It only assigns CPUs that the
process may use (its affinity mask):

1. The timer thread gets a physical core of the fastest kind for itself. Another
   thread on this core would slow the timer down, and with it the start of every
   request. That is why a core that also has CPUs that the process may not use,
   because of `taskset` for example, is only taken if there is no other one of
   this kind: somebody else may run there. The log mentions it then. What remains
   is decided by the number of unused cores on the same L3 cache, which are good
   for workers.
2. The I/O workers get one core each: the fastest kind first, and within a kind
   the closest cores to the timer first. These are the ones on the same L3 cache,
   then those with the shortest distance between NUMA domains, as stated by the
   firmware, and then those in the same socket.
3. Workers that are left get the second threads of these cores, in the same
   order. A CPU that shares its core with a busy one is worth less than a whole
   core that is slower or farther away.
4. The coordinator gets one of the slowest CPUs that are left. It hardly needs any
   time, but threads that it or a library starts run there as well and, with
   `--isolate-cpus`, everything else on the machine. That is why it is not put next
   to the timer.
5. If more threads are asked for, the CPUs next to the timer are used after all.
   Threads for which there is nothing left are not pinned.

By default there is one worker for each CPU that is not needed for the timer's
core or the coordinator, second threads included. Limits for connections and
requests in flight apply per worker, so one worker per physical core would halve
them. On a machine with 8 cores and 16 CPUs that makes 13 workers, one less than
if the timer shared its core. If the timer's core is more than a quarter of the
CPUs, it is too much to give up: then only two CPUs are left to timer and
coordinator, and the coordinator is the one that runs next to the timer. A CPU
quota (cgroup) lowers the number further.

All workers get the same share of the rate, so the slowest one sets the limit for
all. Slow cores get workers by default only if that raises this limit, which is the
number of workers times the speed of the slowest one. Efficiency cores do, but the
two low-power cores of some laptops do not. The log says which CPUs are left out
for this reason, and which value of `--cores` keeps to the fastest cores.

Every test logs its layout, for example:

```
CPU layout: timer=0:workers=1-8:coordinator=9
  L3 cache of CPUs 0-2,48-50, NUMA domain 0, socket 0: timer 0, workers 1-2
  L3 cache of CPUs 3-5,51-53, NUMA domain 0, socket 0: workers 3-5
  L3 cache of CPUs 6-8,54-56, NUMA domain 1, socket 0: workers 6-8
  L3 cache of CPUs 9-11,57-59, NUMA domain 1, socket 0: coordinator 9
  not used: 48, on the physical core of the timer
```

The first line has the format of `--cpu-layout`, which replaces the layout for all
tests of a process. A layout that is not possible is an error. It is not part of
the test configuration, because it is about one machine, not about the test. So
`test` and `agent` have this option, and `leader` says that it belongs to the
agents.

If it is not known which CPUs share a core, each counts as one. The fastest kind
still comes first, and within a kind the order is numeric, because most machines
number the second threads last. Anything else that is not known counts as far away.
The log says what is not known and why. In a virtual machine, all of this is only as
good as what the hypervisor makes up.

Other programs, and threads that this one has started before the test (control
API, writer of the event log), may still run on any CPU, unless an agent keeps
them away with `--isolate-cpus`.

CPUs in use by another test in the same process are left out, and so are those next
to its timer, unless there are no others. A core of its own is then worth more for
the timer than a fast one: it gets a slow core rather than one on which another test
runs. With `--cpu-layout`, a test waits a few seconds for threads of the one before,
and fails if its CPUs are still in use. An agent waits for those threads before it
accepts a test, with or without a layout, so the test does not wait again. Processes do not know of each other: to run
two at the same time, for example two agents, give each its own CPUs with `taskset`,
`--cpu-layout` or a container. The calling thread gets its original affinity back
when the test ends.

### Life of a test

1. The configuration is validated and the rate controller is built. The kernel's
   table of open files gets room for all sockets the test can need. If it had to
   grow later, every thread that opens a file would wait for 10 to 35 ms
   (`open_files.rs`).
2. The workers start and build their pipelines, and the timer thread takes its
   CPU and priority. The schedule starts only when all of them are ready, so
   setup time is neither measured nor missing from it. Constant-rate workers
   are staggered by a fraction of their interval; Poisson workers have
   independent random streams. In a distributed test, both go by the place of a
   worker among those of all agents. The test fails if a thread is not ready
   after 30 seconds, if it is stopped before that, or if whoever asked for a
   ready signal is gone.
3. The timer thread dispatches requests until the test ends or is stopped. If it
   is behind then, it first dispatches everything that was due before the end.
   Every change of the rate has the time at which it was decided, and the schedule
   changes at that time, unless later requests have been handed out already.
4. Workers complete what was dispatched. After the drain timeout (default:
   slightly more than the request timeout, at most 10 seconds), unfinished
   requests are cancelled and reported as abandoned, and connections are closed.
   UDP and DNS datagrams without a reply by then count as lost. If somebody stops
   the test, a worker that is behind does not work off its queue: requests that it
   would start more than a millisecond late are abandoned as well. The end of the
   duration or a limit cuts nothing off, also if the leader has to tell its agents.

Every scheduled request is either dispatched or counted as dropped, unless a
limit on the number of requests forbids it. Every dispatched request ends up in
exactly one of three counters: completed, dropped at the in-flight limit, or
abandoned. A panic while executing a request counts as an error of that request.
If a worker (including its metrics) or the timer thread itself fails, the other
threads are stopped at once and the test returns an error.

Requests that were due during the configured warmup period reach the rate
controller but are left out of the results, however late they complete. The
reported duration and rates cover only the time after the warmup.

### Saturation

Each tick, and once for the whole test, the load is assessed:

- **Client**: requests are not dispatched at the target rate, are dropped before
  a worker takes them or still wait for one at the end, start late (more than just
  a few), or fail inside the client, for example because a plugin fails. Or there are too
  few connections for all requests that wait for an answer: more than 5% of the
  requests are given up, or 10% wait for longer than the server then takes, and so
  do all together, by a millisecond or more on average. That can also be the fault of
  a server that is slow or does not answer. Or a worker does not report any more,
  because a plugin call does not return. `client_signals` tells which. Except for
  the last three, more CPUs or nodes help. While a worker
  does not report, and for two ticks after, the server is not judged: requests
  time out and answers look slow because of the worker. For the whole test, only
  what was also seen at other times is held against the server.
- **Server**: errors (as part of the requests that did not fail inside the client,
  since the server may never have got those; if most did, at least 3 errors), a high
  service time, drops at the
  in-flight limit, no answers for much longer than usual while requests pile up, or
  (for the whole test) more than 5% of the requests unfinished at the end.
  `server_signals` tells which. More client capacity does not help.

Waits for connections do not say whose fault they are: more connections would have
ended them, but so would a faster server. No figure of the client tells the two
apart. A server that paused looks like one with service times that vary a lot, as
those of a cache do, and one that was slow from the start looks like one that needs
more connections. So `client_signals` has `TooFewConnections`, which is the only
signal that does not make the client count as saturated: without others, the
assessment is `WaitedForConnections`. If the client or the server also has a real
signal, the assessment is about that alone, and the report has a line for the waits.
The same goes for the agents of a leader taken together. The text names both
remedies, and nothing is held against the server just because of the waits. That
includes requests that are dropped at the in-flight limit or unfinished at the end,
as most of them were in the queue, unless the server was silent until the end. The
report shows how long requests waited, and the usual and the mean service time: the
usual one is the lowest median of any 100 successive requests or more, so it does not
change when a server stays slow. A mean that is much higher is a reason to look at
the server. With a leader, both are the means of what its agents say, weighted by their
successful requests: with the lowest of all, an agent that is far from the server would
make the server look as if it had been slower at times.

If a few workers drop much more of their requests than the others (more than 1%,
at least 30 requests, and more than twice as large a part as the median worker), `workers_behind` says how many, and `worst_workers` names up to three
with their CPUs. If the other workers together drop at most 1%
(`only_some_workers_behind`), more CPUs do not help: maybe something else runs on
those of the few, or their requests take more work. If the others are behind as
well, the advice is the usual one. This does not depend on the assessment, because
one worker among many can lose most of its requests without mattering for the
total. If all workers are equally late, none is named.

Two of these signals can have a harmless cause. A slow but healthy server
reaches the in-flight limit if rate × latency exceeds it, so if that is the only
signal, the report and a one-time warning say so and suggest a higher limit.
Requests can also be unfinished because the drain timeout is short compared to
the latency.

### Limits of the machine

`netanvil-runner` compares the planned load with the machine before the test
(`preflight.rs`), and looks at counters of the kernel before and after it
(`watch.rs`). Both only judge facts: `machine.rs` reads the files of the kernel,
below a root directory that tests replace, and `servers.rs` finds the addresses
of the targets. A missing file means that a limit is not known, and nothing is
said about it.

A test is **refused** only if it could not send anything, whatever the target
does: if the open files are not enough for the runtime and the event log of each
worker, the control API and one connection, if there is no local port, or if the
test wants TCP Fast Open and the kernel does not allow it. All else is a **warning**:

- *UDP sockets, with a configured limit.* The default limit leaves some local ports
  free: all workers together use nine tenths of them at most.
- *Ports, with a new connection per request.* They only run out if this side
  closes connections first, which is up to the target.
- *Ports and files, with a limit on connections.* The limit is what a slow target
  would lead to. A connection is only opened when it is needed.
- *A CPU quota.* It delays requests but does not prevent them. The preflight check
  only compares it with what the timer thread needs at the planned rate
  (`timer_cpu_share`), and only if that has no real-time priority, as the quota
  does not apply then. After the test, the number of throttled periods tells
  what really happened.
- *Interrupts and queues of the network device.* These need a high rate to
  matter, so there is a threshold for each, and nothing is said about targets that
  are not behind a hardware device.

Each address and port of a target has all local ports to itself, so ports are
counted for each server, however many names it has. That can need DNS. It is only
asked if the ports for one address are not enough for all requests together, and
for two seconds at most: a warning must not delay a test or its result.

Workers in another NUMA domain than the network device are only worth a warning if
that domain has a physical core for each of them, one for the timer thread and one
for the coordinator. Nothing is said if it is not known which CPUs share a core.

Warnings are logged and are part of the result. An agent does not find the rate in
its configuration, so `prepare` tells it separately what to expect. Its warnings
are part of its reports.

### In-flight limit

Each worker limits its concurrent requests. Requests beyond the limit are
dropped and counted, which bounds memory when a target stops answering. The
default allows for rate × request timeout / workers, but between 1024 and 4096 per
worker. A stalled HTTP request takes about 40 KB, so that is up
to 170 MB per worker. If the rate can be changed from outside, the upper bound
applies. `unlimited` turns the limit off.

Over UDP, a request whose datagram got lost would count towards the limit until
it times out. Therefore UDP and DNS have a request timeout of 5 seconds by default
instead of 30, and their executors learn the limit through
`RequestExecutor::set_in_flight_limit()`. From three quarters of it, they give up
on requests that are unlikely to be answered (`netanvil_net::Reclaimer`): those
overtaken by the reply to a request sent a second later. They are counted
separately from lost datagrams, so packet loss is a range when there are any.

After an outage, all requests in flight may be lost. Then no reply arrives and
none can be sent, so nothing would happen until they time out. The worker
therefore reports each request it drops at the limit with
`RequestExecutor::in_flight_limit_reached()`, and the executor lets one of the
overdue requests give up. If the request that takes its place is answered, the
others are known to be lost. This costs nothing while requests are being sent,
and needs no timer.

With one socket per request, the sockets can run out as well. Requests then wait
for one, and have less time left for the reply. How long that takes is judged by
the latest replies from the same target (`ReplyTimes::longest_wait()`). This one
estimate decides whether the request is still sent and, if it gets no reply,
whether that says anything about the target. If requests were sent with less time
than some replies take, those replies would never be seen. The estimate would then
forget them, and they would look like losses.

A target that stops for a moment delays all requests on their way at once. That is
one event, not many slow replies: a slow reply only counts beside another one if
its request was sent after that had arrived, and a single one is ignored.
Otherwise, the requests that waited meanwhile would be given up although the target
is fast again, and the highest latencies of the test would be missing. For the same
reason, after a silence only the reply to a request that was sent later shows that
others are lost: what piled up may be answered in any order.

For the same reason, the estimate cannot notice by itself that a target suddenly
needs much longer. So while a target answers nothing, one request at a time does
not have to wait in line: the newest one gets the next socket, and has nearly all
of its timeout left (`ReplyTimes::selects_sample()`). Until that is answered or has
failed, requests without a reply are not counted as lost.

A target can also become slower for some requests only. Then others are answered,
but the slow replies never arrive in time, and look like losses. So if requests get
no reply, some others get more time as well, one for four on average, and once such
a reply is slow, half of all do for a while. They are selected at random, each time
that a socket is handed over. A fixed rule could fall into step with the target: if
one of five servers behind an address is slow and four unanswered requests led to
one with more time, all of these might get to the same fast server. The simulation
in `reclaim_simulation.rs` tests this with many intervals and timings. A request
only counts as lost if it had as much time as the slowest of the latest replies
took, and a little more if it was sent before enough of them were known: at the
start, every request that had to wait may get just too little. As long as every
request is answered, none of this has an effect.

For connections, there is another rule, the same for TCP, Redis and HTTP, as no loss
has to be told from slow replies: a request is only given up if the reply would
probably be too late (`probe.rs`). Replies come
in groups: a target that stops for a moment delays as many as there are
connections. If they made the target look slow, all that waited meanwhile would be
given up although it is fast again, and with them, the highest latencies of the
test would be missing. The longer the pause, the better the result. So one request
at a time is a probe, and the median of the last probes counts. `ConnectionWait`
(`wait.rs`) holds the decisions for one request, also about who is to blame for a
timeout, and does not depend on the pool of `netanvil-net`, which HTTP does not use.

Lost requests can hold all sockets for the whole loss timeout, and others queue up
behind them. Sent in one burst, those can overload a target that easily handles
the rate of the test, get lost, and hold all sockets next, without end. A single
stall of the client can start this. So when lost requests are found after a while
without any, `Waiting::limit_backlog()` looks at how densely they were lost. If at
some time so many were lost that the usual share of lost requests is a very
unlikely reason, no more of the queue are sent than were answered then. The rest
fails as `PoolExhausted`. At the first look nothing is known about the usual
share, as the test may have started with an outage. So the client assumes that 128
requests were answered before. A steady random loss does not cause this, except in
the first seconds of a test if about 30 % of all requests or more are lost. Loss
in bursts can, but only while requests have to wait for a socket. A fixed number
of lost requests would not do as the limit: with fewer sockets than that, the
client would never recover.

A late reply to a closed socket must not reach a new one that got the same local
port. So a table that all cores share notes when a socket on each port was closed
(`ports.rs`), and `UdpSockets::open()` tries a few times to get one that was not
closed recently. Only opening and closing a socket touches the table. While
requests are answered, sockets are used again, so that does not happen per request.

## Request pipeline

Each I/O worker runs the same pipeline per request:

1. **Generate** — `RequestGenerator::generate()` produces a protocol-specific
   request spec (HTTP, TCP, UDP, DNS, or Redis). Generators may be native Rust
   or a plugin runtime (Lua, Rhai, WASM, V8, Python). When a generator returns an error,
   the worker counts it with `MetricsCollector::record_generator_error()` and
   sends nothing; the remaining steps are skipped.

2. **Transform** — `RequestTransformer::transform()` modifies the spec. Used
   for injecting headers, applying connection policies, or bandwidth
   throttling.

3. **Execute** — `RequestExecutor::execute()` sends the request and awaits the
   response. Returns an `ExecutionResult` with timing breakdown, status, and
   any error.

4. **Record** — `MetricsCollector::record()` classifies the result, counts it,
   and logs the latency of a success into two HDR histograms, one sample each.

### Outcomes

Protocols report in their own terms: an HTTP status, a DNS response code, a Redis
error. Everything behind the executors only looks at the `Outcome` of a request,
which `ExecutionResult::outcome()` derives in one place:

| Outcome | Meaning | Latency |
|---------|---------|---------|
| `Success` | The target answered as it should | Recorded |
| `Rejected` | The target answered with an error, e.g. a status at or above `error_threshold`, or SERVFAIL | None |
| `NotConnected` | No usable connection to the target: refused, unknown host, or a failed TLS handshake | None |
| `TimedOut` | No connection within the connect timeout, or no complete answer within the request timeout | None |
| `Broken` | The exchange failed: connection reset or protocol error | None |
| `GaveUp` | No connection or socket to spare in the client, although the request waited | None |
| `NotIssued` | The load generator could not issue the request: invalid, no ports or file descriptors | None |

All but `Success` are errors, and the last two are client errors.
Each has a counter in `Counts`, which is what workers, nodes and results add up.
`status` in an `ExecutionResult` is only passed on to scripts and the event log. What
it is for each protocol is in [plugins.md](plugins.md#responses-of-each-protocol);
TCP and UDP have none.

### Latency

A failure has no latency. How long it took says when the client gave up or how
quickly a connection was refused, not how fast the target answers. If failures
were recorded, a target that starts to refuse connections would seem to get
faster. So:

- **Reports** show the percentiles of the *successful* requests, next to the
  number of failures of each kind. They are missing, not 0, if none succeeded.
- **Rate controllers** treat every request that waited or was sent and got no
  answer (`TimedOut`, `Broken`, `GaveUp`) as slower than all that were answered.
  When more than 1% are like that, the p99 lies among them, and a p99 constraint
  is violated however fast the others are. When 0.9% are, the p99 of all is
  nearly the slowest of the others, not their p99. `Waited` calculates that
  rank, for the verdict as well, and `MetricsSummary` has both kinds of
  percentiles. Requests not sent at the in-flight limit raise the percentile,
  too, but for a controller not above the slowest answer. A short pause of the
  target causes many of them, and there is a constraint of its own for them,
  `InFlightDropFraction`, which the command line adds to all others.
  Requests that were turned down (`Rejected`, `NotConnected`) make the
  percentiles neither better nor worse. How many are acceptable is up to error
  rate constraints. But when more than half of all requests fail (judged from
  several windows if they are few), no latency limit is met: otherwise the few
  that are served quickly would let the rate grow without end. `NotIssued` says
  nothing about the target. `Outcome::latency_evidence()` decides this for each
  outcome.

The two histograms answer different questions:

- **Response time** runs from the intended send time to completion. This is what
  is reported as "latency". It includes delays inside the client, so it is free
  of coordinated omission.
- **Service time** runs from the start of execution to completion, without the wait
  for a connection. It shows the target alone, including DNS lookup, connect and TLS
  handshake. A large gap between the two means that requests start late, or that they
  wait because all connections are in use.

`connection_wait_*` in the results tells the second case from the first: the mean and
the maximum over all requests, also those that failed or were given up while they
waited, and the part of them that waited for longer than the target then took. The
mean latency is the sum of the mean `scheduling_delay`, `connection_wait` and service
time of the same requests.

Rate controllers use the response time. If the client cannot keep up, a further
increase would not reach the target, so backing off is the safe reaction; the
service time would look healthy and invite an increase. Values above one hour
are recorded as one hour and counted.

All four traits are defined in `netanvil-types`. They are `!Send` (except
`RequestScheduler`, which must be `Send` because schedulers are created on the
main thread and moved to the timer thread). The traits use `&self` with
interior mutability where shared across request tasks (executor, metrics) and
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
for one feedback delay between cuts, and after a command that has lowered the rate.
There are two kinds of constraints:

- **Threshold** — additive or multiplicative increase and multiplicative
  decrease around a limit, which is absolute or a multiple of the latency
  measured during warmup.
- **Setpoint** — a PID loop in velocity form on the logarithm of the rate,
  starting from the rate that was actually applied. It therefore has no
  integral that could wind up while another constraint is in control. Gains are
  configured, or derived from the response to a step of the rate near the
  setpoint (SIMC rules). If there is none that could be measured, as is common
  with queues, the gains are cautious ones.

The error, timeout and drop fractions are judged by an exact binomial test on as
many recent windows as it takes to be conclusive (`evidence.rs`). At a few
requests per second a single failure is above any useful limit, and cutting the
rate for it would make the next one look worse still. After five minutes, the fraction
is taken as it is, conclusive or not. So with less than one request every three
seconds, a single timeout is a violation of a limit of 1% in the end.

Timeouts are a fraction of the requests that did not fail inside the client, as the
errors are that count against the server (`Counts::requests_without_client_errors`).
With few connections, most requests give up waiting for one if the rate is too high.
As a fraction of all, the timeouts of the others would become fewer the higher the
rate is.

If the others are answered in time, there are no timeouts, however many give up. A
limit on errors keeps the rate where few do. A file can leave it out. Then the rate
stops growing when more than half of the requests that were due fail inside the
client, because so few of them do not show that the target can take more. That is
still up to twice what the connections allow.

If too many requests got no answer, the latency is not known, only that it is
longer than some time, and a setpoint has no error to work with. It takes the
largest possible one for each window in which such requests ended (automatic gains
use an average, which a single such window moves only part of the way there). To
prove that they are rare again takes hundreds of requests, which is minutes at a low
rate. Repeating the error until then would integrate one event again and again. So the
rate is held in the windows after it, and only until so many requests were answered
in a row that the failures cannot have gone on as they were (`Evidence::is_over`).
While the target fails, each window has failures of its own, at the latest after
the timeout, so the rate goes on falling.

The default smoothing of percentiles is a median, which discards a few extreme
windows. Those in which too many requests got no answer are not extreme by
chance, so they bypass it. Otherwise a target that loses everything in every third
window would look fine. Between such windows the error is positive, so a setpoint
alone can still settle where far more than 1% get no answer. A threshold for
`TimeoutFraction` limits that.

Policies are defined in time, not in control ticks, so the control interval does
not change what a configuration means. Measurements that a window does not
contain are `None` in `MetricsSummary`: a controller holds the rate through short
gaps and never raises it without evidence that the target is healthy.
`ControlTiming` tells it how old measurements are and how long a request may take.
`tests/closed_loop_control.rs` and `tests/closed_loop_robustness.rs` run the
controllers against smooth models of targets. `tests/queue_control.rs`, here and in
netanvil-distributed, runs them against a queue that is simulated request by
request. The smooth models hide what is hard about queues, so a change of the
control law has to pass both. `tests/any_valid_config.rs` checks
random configurations with random metrics.

Assertions only notice what somebody thought of. To see everything that a change of
a rule does, record the decisions of all controllers in these tests before and after
it, and compare:

```bash
# Without the change, and then with it:
crates/netanvil-core/tests/control_sim/decisions.py record /tmp/before
crates/netanvil-core/tests/control_sim/decisions.py record /tmp/after
crates/netanvil-core/tests/control_sim/decisions.py compare /tmp/before /tmp/after
```

This names the tests in which a decision changed. Of each test, it says what happened
to how many of its controllers:

- `rate`: they chose other rates. The mean rate and the number of cuts moved so much.
- `state only`: all rates are the same, but something else that is recorded is not,
  such as an internal value, the constraint that decided, or a warning.
- `missing after`: there is no such controller any more, because the test builds fewer,
  has a new name, is gone, or failed before it built the controller. `only after` is
  the opposite.

A test that fails while it is recorded is named as well. Its recording may end early,
and then differs for that reason alone.

A refactoring must not change anything. After a change of a rule, look at each kind of
scenario in the list: either the change was meant for it, or it is a side effect that
needs a reason. A rule whose removal moves scenarios but fails no test needs a test.
Tests build their controllers with `control_sim/recorder.rs`, which writes nothing
unless the script asks for it. Arguments after the directory go to `cargo test`;
`--release` saves time if both recordings use it.

External signals can feed into the rate controller via two paths: a pull-based
HTTP poller (`--response-signal`) or push-based delivery through `PUT /signal`
on the control API. Both inject named values into `MetricsSummary` for
constraints with an external metric. A pushed value stays current for 9 seconds
(`SignalStore`). What counts as an answer of a polled endpoint is decided by
`read_answer` for both pollers. A signal that is missing for long holds the rate
unless its constraint says otherwise, and one that comes less often than there are
control ticks is judged by its own pace (`presence.rs`). A signal that moves away
from its goal while the rate goes to a bound leads to a warning, as its direction
may be wrong (`wrong_way.rs`). `RateController::warnings` brings such warnings into
the notes of the verdict. If somebody held the rate, there is a note about that, too
(`Holds` in `control_loop.rs`).

## Saturation detection

Each coordinator tick, the system classifies the test state as `Healthy`,
`ClientSaturated`, `ServerSaturated`, `BothSaturated`, or `WaitedForConnections`.
Client saturation is detected from backpressure drops (fire channel full), scheduling
delay (from the intended time to the start of execution), too few dispatched
requests, failures inside the client, and workers that do not report. Server
saturation is detected from failed, slow, withheld and unanswered requests, see
[Saturation](#saturation). The timer thread's drops are known for each worker, so
that a single one that is behind can be named, by the leader together with its agent.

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

The protocol is selected by the URL scheme, and a target with an unknown scheme is
refused. The schemes, the default timeout and whether there are connections are the
facts of a protocol, `Protocol::facts()` in `netanvil_types::kinds`. The parser,
validation, help and error messages all use them. An option that only has an effect on
one protocol is in `ProtocolConfig`, in the section of that protocol: `method` in that of
HTTP, for example, and `connections` in those of HTTP, TCP and Redis. So a test cannot
even say that a UDP request has a method. `TestConfig` itself has what all protocols
have in common. `PluginType::facts()` does the
same for the languages of plugins. `netanvil-runner` is the only place that chooses the
generator, transformer and executor for a `TestConfig`. The CLI's `test`
command and the agent both call it, so a configuration runs the same way in
either. Before the test counts as started it validates the configuration,
resolves host names, and loads the plugin and TLS files; any failure is
returned to the caller.

### TCP Fast Open

`tcp_fast_open` is an option of the connection, not of the request.
`ConnectOptions` in `netanvil-net` sets `TCP_FASTOPEN_CONNECT` on the sockets of
HTTP, TCP and Redis. If the kernel has a cookie of the server, connecting then
returns at once, and the first write sends the SYN with the data. hyper, rustls and
the other protocols write as always and do not know. What does change is when
things are found out:

- *A refusal shows up on the first write or read.* An error of a connection on which
  the server has not even acknowledged the SYN (`tcpi_bytes_acked` is 0) counts as
  `NotConnected`, as it would without Fast Open, and not as `Broken`.
- *Requests that do not wait for a reply* would count as a success although the server
  refused. The configuration rejects such modes. Within the others, a request
  that expects 0 bytes opens its connection as usual.
- *The cookie can be gone at the first write.* That fails once with `EINPROGRESS`, and
  is repeated.
- *HTTP/2 without TLS* begins with a preface, which hyper would send on its own. The
  request would then wait for the handshake after all, so the preface waits
  until the request has joined it.

`TimingBreakdown::fast_open` tells for the first request of a connection what came of
the data, as `TCP_INFO` has it once there is a reply. `Counts` adds that up.

Plugins do not see any of this. Whether a request opens a connection is decided by
the pool, after `generate()` has returned, so a field in its context could
only repeat the configuration. What a script might have a use for is an opt-out in the
table that it returns, for requests that must not arrive twice. There is none so
far.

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
| Hybrid Lua | `netanvil-plugin-luajit` (or `netanvil-plugin-lua54`, see below) runs the script, `netanvil-plugin` generates | Lua `configure()` runs once, native Rust hot path |
| LuaJIT | `netanvil-plugin-luajit` | Per-request scripting via `generate(ctx)`, compiled to machine code |
| Lua 5.4 | `netanvil-plugin-lua54` | In place of LuaJIT (`--no-default-features --features lua54`): both define the same C functions, so a program can only contain one. Shares the implementation of `netanvil-plugin-luajit` |
| Rhai | `netanvil-plugin` | Per-request scripting, interpreted |
| WASM | `netanvil-plugin` | Compiled module via wasmtime |
| V8 JavaScript | `netanvil-plugin-v8` | Feature-gated (`--features v8`) due to binary size |
| Python | `netanvil-plugin-python` | Feature-gated (`--features python`), because the program then needs the shared library of CPython. One interpreter with a lock of its own (PEP 684) per instance, so that the cores do not wait for each other. Uses the C API through `pyo3-ffi`, as PyO3 itself does not support more than one interpreter |

Except for Python, plugins are treated as untrusted, because whoever may submit one to
an agent chooses what it does. Every call into one runs through a `Watch` with a time
limit. A single watchdog thread per process looks at all watches every 5 ms and
interrupts calls that take too long, so the hot path only pays for two stores:

| Runtime | How a call is interrupted | Afterwards | Memory limit |
|---------|---------------------------|------------|--------------|
| WASM | The engine's epoch advances; compiled code checks it in every loop | New instance | `ResourceLimiter` |
| LuaJIT | A hook that raises an error is set in the state from outside. Compiled code normally ignores hooks. LuaJIT is therefore built with `LUAJIT_ENABLE_CHECKHOOK` (`third_party/luajit-src`), which makes it look for them in every loop and trace. Library functions that run long in C are replaced | State stays usable | Allocator of the state. LuaJIT does not cope with every failed allocation, so a layer in `third_party/luajit-src` lets some of them exceed the limit |
| Lua 5.4 | A hook runs every 1,000 instructions, because it cannot be set from another thread | State stays usable | Allocator of the state |
| Rhai | The interpreter asks before every operation | State stays usable; loaded again if its variables fill the memory | The global allocator counts what each thread allocates; checked before every operation |
| V8 | `TerminateExecution` | Isolate stays usable; new one if it was out of memory | Heap limit and array buffer allocator |
| Python | `PyThreadState_SetAsyncExc` raises an exception in the script. That needs the lock of the interpreter, which a function in C may not release for a long time. So a thread of its own waits for it, not the watchdog | Interpreter stays usable; new one if its variables fill the memory | The allocators of CPython are replaced with ones that count for the interpreter that the thread runs |

V8 does not enforce this against a determined script. The runner refuses
JavaScript unless the process has called `allow_js_plugins()`, which the CLI does
for its own tests and an agent only with `--allow-js-plugins`.

Python is not confined at all: its scripts can use files, the network and other
programs, and the limits only catch mistakes. CPython has no sandbox, and its standard
library, which is the reason to use it, is there to reach the system. It therefore
relies on who may submit plugins (see [Security](#security)), and is only in
builds that ask for it. There is no option like `--allow-js-plugins`, because an agent
only obeys leaders with a certificate, and whoever builds it with Python has already
made that decision.

See [plugins.md](plugins.md) for the user-facing plugin guide.

## Event log

With an event log, each worker collects one row per completed request and hands
full batches to a writer thread, which is shared by all workers of the test. File I/O
therefore never blocks a worker. The queue is bounded: if the disk cannot keep
up, whole batches are dropped, and the result says how many rows are missing. At
the end the worker waits until its file is complete.

The column `warmup` says whether the request belongs to the warmup. The worker
passes on what it decided for its metrics, so the other rows are those of the
result.

A directory holds the log of one test, as files of an earlier one could not be
told apart from its own. The runner refuses a test whose directory already has
such files. The files of all workers are created before any of them starts, and
no file is ever opened that exists. So if another test creates one in the
meantime, or one cannot be created, the test ends before it sends anything and
leaves no file behind. The same holds for a test that is ready and then does not
start, for example because its leader is gone: the engine removes the log files
and a control trace that it has created. From the start of the schedule on, they
stay, however the test ends. A control trace that existed is emptied only then.

A batch is written as a whole. If that fails, for example because the disk is
full, the file is cut off after the last complete batch, and nothing more is
written to it. It then lacks the end marker of an Arrow stream, but can be read
like any other. Only if cutting it off fails as well, or if the process is killed
or the machine crashes during a write, the file can end in the middle of a batch.
Readers then return all batches before that and report an error at the end.

## Control API

There are three HTTP servers (axum) with an API. They and the ports below are run by
`netanvil-serve`, and all clients but those of the health port need a certificate:

**Standalone control server** (`netanvil-api`) — started with `--api-port`
during a local test. Exposes live metrics, mid-test rate changes, target/header updates, and signal
injection.

**Agent server** (`netanvil-agent`) — started with `netanvil-cli agent`. A long-lived process
that accepts tests from a distributed leader or a manual operator. The same
endpoints, plus `GET /info`, `POST /test/start` and `GET /test/result` for operators and
`POST /cluster/...` for leaders (see [Distributed testing](#distributed-testing)).
`POST /test/start` answers once the test is running: 400 with the reason if the
configuration cannot run on this node or its plugin asks for more than the
operator allows, 409 if a test is already running or threads of earlier tests
have not stopped after another 5 seconds. In the latter case `/info` reports the
state `Failed` and `/status` the state `stuck`. A test that is not running after 30 seconds, or whose client goes away before that, is
abandoned: it generates no load and the node is free for the next one. A panic
ends the test, not the agent. After a failure `GET /test/result` returns 404 with
the reason. An agent gives no verdict, so the `notes` of one, such as that somebody
held the rate, are part of the result there.

**Leader daemon** (`netanvil-distributed`) — started with `netanvil-cli leader-server`.
Queues tests, runs them on agents and stores the results. Its API is about many
tests, so its paths have the ID of one (`/tests/{id}/hold`), and there are no
endpoints for targets and headers.

Besides, there can be ports with less on them:

- *metrics* (`--metrics-port` of `agent`, `leader` and `leader-server`): only
  `GET /metrics/prometheus` and the like, so that whoever scrapes them needs no
  access to the API. `leader` has no other port.
- *health* (`--health-listen` of `agent` and `leader-server`): only `GET /health`, over
  plain HTTP and for everybody, for load balancers and Kubernetes.

A route is a handler together with its documentation (`route!` in `netanvil-serve`).
Method and path come from there, so a handler without `#[utoipa::path]` cannot be added.
`GET /docs` of every service is made from the routes that it has, with the permission that
each of them needs. A test looks for each route in the manual pages.

What a test has measured is written in one form, `netanvil-proto` says which:
`ResultDocument` for a result, `LiveView` for a running test, and `prometheus::write` for
Prometheus. The engine has types of its own (`TestResult`, `ProgressUpdate`), which
cannot be serialized. `netanvil-api` converts them, for `test` and for an agent. A leader
adds up the `Tally` of each agent, so that its result comes about in the same way as that
of a single machine. A file with all fields (`form.json`) shows every change of a name in
the diff. A leader also reads results of older releases (`result_store/format1.rs`).

When a leader daemon is started, it checks each waiting test again, like a new one. If it
does not accept one any more, that test has failed and says why. Tests that have ended are
not checked, and are there even if this release cannot read their settings.

The endpoints for a running test are written once, in `netanvil_api::control`. Each
server of a single test only says which one they are about (`trait Controls`), so they
behave the same at a local test and at an agent:

| Endpoint | Effect |
|----------|--------|
| `GET /metrics`, `GET /metrics/prometheus`, `GET /status` | The latest numbers, also when no test runs. The state of a test is `running` from the start, `draining` while it waits for its last requests, then `completed`. An agent that prepares a test shows `starting`, and one without a test an empty state |
| `PUT /hold`, `DELETE /hold` | Hold the rate, and return to the controller. 0 pauses the load. `PUT /rate` is an older name of `PUT /hold` |
| `GET /controller`, `PUT /controller` | Look at the rate controller, or change its parameters |
| `PUT /targets`, `PUT /headers` | Replace all of them. 409 if the generators of the test would ignore new targets, which `RequestGenerator::target_changes` says before the test starts; 400 for headers if the protocol has none |
| `PUT /signal` | Give the controller an external signal |
| `POST /stop` | End the test |

Commands take effect at once, not at the end of the control interval. That includes
all changes of the rate that need no measurements: a hold and its end, a new rate or
step, and new bounds of an adaptive rate that the present one is outside of. A new
limit of a constraint shows in the next decision. `GET /metrics` and `GET /status` are
only updated with each control interval, so until then they show the target rate as it
was. `GET /controller` shows the present one.

- 400: the body is wrong. Rates, targets and headers have to be ones that the test
  could have started with.
- 409: there is no test, or it sends no more requests. That includes the time in which
  it waits for its last ones: a change would have no effect. An agent also refuses to
  change the test of a leader; it can still be looked at and stopped.
- `POST /stop` lets the test wait for its requests in flight. A second one ends it at
  once. It takes two even if the test has come to its end by itself: a client does not
  know whether its first one arrives just before the end or just after, and in both
  cases the test has to have the same result.

The endpoints of a leader daemon are about one of many tests and have an ID in their
path, so they have handlers of their own: 404 if there is no such test, and 409 for a
change if it is not running or generates no more load. `DELETE /tests/{id}` takes the
place of `POST /stop`. What it does depends on the test, and `action` in the answer says
so:

| The test | Status | `action` | What happens |
|----------|--------|----------|--------------|
| waits in the queue | 200 | `cancelled` | It never begins. The status is 500 if that cannot be stored, because the leader would begin it after a restart |
| is running | 200 | `stopping` | Its load ends, and it waits for its requests in flight |
| waits for them after its load has ended by itself | 200 | `waiting` | Nothing, for the reason above |
| waits for them, and this is the second time | 200 | `stopping` | The wait ends at once |
| is over, or was cancelled in the queue | 409 | | Nothing, however often |

The bodies are the same, and so is the form of a refusal in all services:
`{"ok": false, "error": "..."}`, from `netanvil-serve`. A body that is
[too large](#limits-for-large-tests) is refused
with 413, if possible after the client has sent it, because many clients only look at
the answer then.
Who may use them, and from where, is described under [Security](#security).

The API and test engine communicate through `Arc<Mutex<SharedState>>`. The
coordinator writes metrics and status each tick via its progress callback; API
handlers read from it. Push signals flow the other direction.

## Security

Whoever controls an agent decides what it sends, to whom and how much, and can
run plugin code on it. A leader passes tests and plugins on to its agents, so
whoever controls the leader controls them all. Every service therefore has a
certificate, and only serves clients whose certificate says that they may do what
they ask for (mTLS). There is no other way to get in, and no option, variable or
build without it.

### Threat model

| Who | What they can do | What stops them |
|-----|------------------|-----------------|
| Somebody on the network without a certificate | Connect to every open port | There is no answer without one, except from a health port, which only says whether a restart would help. Limits apply before that |
| Somebody with a certificate for something else from the same CA | Get through the TLS handshake | Services look for a mark in the certificate that says what kind of client it is, and refuse all others |
| Somebody whose certificate has ended or was revoked | Keep a connection open from before | Each request is checked again. A machine only knows what was revoked if it has the new list, which leaders give to their agents |
| Somebody who is not a user of a leader daemon any more | Use the certificate of the last login | Each request is compared with the list of users, which is read every 10 seconds, and twice for each new test |
| Somebody who wants to be a user | Try to log in, any number of times | A login needs a proof that only this connection can use, and a place among few |
| Somebody with a copy of a leader's key | Everything on every agent, until that certificate is revoked | Agents tell each leader who has used them last with its name. A leader daemon knows what it has done itself, and warns about the rest |
| Somebody with a copy of the key for the API of a leader daemon | Pose as this daemon at its address, and get the tests that are sent there | Only the end of that certificate, after 90 days at most, as users do not know what was revoked. So they are told another address |
| Somebody with a copy of the CA for users | Pose as each user of this one leader whose entry in the list they know | `users reset-ca` ends all certificates from it. Agents and other leaders do not trust it |
| A web site that somebody visits with a certificate in the browser | Make the browser send requests, to which it adds the certificate | `Origin` and content type are checked. No CORS headers are sent |
| Somebody who may read metrics or send signals | Hold a certificate for that | It is not accepted for anything else |
| Somebody who may only look at tests (`viewer`) | See who tests what, and the results | What a test sends is hidden from them, and they can change nothing |
| Somebody who may submit tests (`submitter`) | Generate any load | Trusted with that. But they can neither submit a plugin nor control the tests of others. A test cannot name files on the leader or an agent, and agents only obey leaders |
| Somebody who may do everything at a leader (`operator`) | Run plugins on all agents, control every test | Trusted with that. The leader records what they do |
| Somebody who listens on the network | Read and repeat what is sent | Everything is encrypted, and each connection proves anew who is there |
| An agent that was taken over | Answer the leader with anything, use the credentials for the target in the tests that it gets | Size limits, no redirects. Its certificate is of no use as a client, so it can control nobody, and it cannot report in the name of another agent |
| A plugin that got out of its limits, or one in Python | What the agent can do | An agent runs no plugins if it finds a private key beside its own that is good for other machines |
| Another user of the leader's machine | Read files | Stored tests, which can contain credentials for the target, are only for the user who runs the leader, and so are the list of users and their CA. A key that others can read is refused |

Not covered: what other programs of the same user do, as they can read its keys. What
a plugin may do within an agent is described in [plugins.md](plugins.md). Somebody
with a valid certificate can exhaust the resources of an agent or a leader; that is
close to what the program is for.

### Services and permissions

All services are run by `netanvil-serve`, so the rules are the same everywhere
and there is one place to check them. A route can only be added together with the
permission that a client needs for it:

| Permission | For | Who has it |
|------------|-----|------------|
| `ReadMetrics` | `GET /metrics/prometheus` of every service, `/metrics` of an agent or a test, and `/health` of a leader daemon. The messages of failed requests are only shown to those who may change the test, as a target or a plugin has written them | `operator`, `submitter`, `viewer`, `metrics` |
| `ReadTests` | Everything else that can be read in the API of a leader or a test | `operator`, `submitter`, `viewer` |
| `PushSignal` | `PUT .../signal` there | `operator`, `signal` |
| `SubmitTest` | `POST /tests` | `operator`, `submitter` |
| `SubmitPlugin` | The same, if the test has a plugin | `operator` |
| `ControlOwnTests` | All other changes of a test in the list of a leader, up to cancelling it, if the same user has submitted it | `operator`, `submitter` |
| `ControlAnyTest` | The same for all other tests, and all changes of `test --api-port` | `operator` |
| `DriveAgent` | Everything on an agent except its metrics | `leader` |

The last column has the kinds of certificates. On top of that, each service only
knows some of them, and refuses the others even if the same CA has signed them:

| Service | Its own certificate | Its clients | Signed by |
|---------|---------------------|-------------|-----------|
| `agent` | `agent.crt` | `leader`, `metrics` | The CA of the cluster |
| `leader-server` | `server.crt` | `operator`, `submitter`, `viewer`, `signal`, `metrics` | The CA of this leader for its users, at each login |
| `test --api-port`, `leader --metrics-port` | `server.crt` | `operator`, `viewer`, `signal`, `metrics` | The CA of the cluster |

So an operator cannot use agents directly, where nothing would record it, and the
certificate of a leader is no use at the API of a leader. `Kind::permissions` in
`netanvil-serve` has the only list of who may do what, `Port` says who counts where, and
no other code asks who a client is. Each service can list its routes. Tests compare all this with
tables that are written by hand, and try every route of every port with every kind of
certificate. On a path that does not exist, or with a method that it does not have,
whoever may do nothing is refused like everywhere else, and all others are told so.

**What a certificate says.** Kind and name are in a mark, a URI like
`netanvil:leader:leader1` among the alternative names. `Mark` in `netanvil-serve` is
the only code that writes and reads it. A client gets status 403 if there is no mark,
if there are several, if it is not exactly in this form, or if the certificate does
not state that it is for a client. A name has only small letters, digits, `.`, `_` and
`-`, so it can be used in logs and paths as it is. Everything else in the certificate
is only for people.

**Whose test it is.** A leader daemon keeps with each test who has submitted it: the
ID in the list of users, the name, and the serial number of the certificate. The test
belongs to the ID. So another login, another SSH key or another name makes no difference,
and whoever gets the name of somebody who was removed does not get their tests. What
somebody can do with their own tests still depends on their role. A route only knows what
is needed at least. So `TestQueue` takes the `Caller` for everything that changes a test,
and asks for what this test needs. The same goes for a plugin. No handler can forget
that. Tests that older releases have stored have no such ID and belong to nobody, which
means that they need `ControlAnyTest`. Signals are for every test, because the program
that watches a target does not know whose test that is.

**What is hidden.** Whoever cannot control a test sees that it is there, how it goes and
how it has ended. What it sends is `[hidden]`: the values of headers, bodies, payloads
and arguments, the code of a plugin, and what a URL asks for after a `?`. Its path is
open, because it says what is tested, so no secret belongs there. A new option
stays hidden until somebody adds it to the list of those that are open, `OPEN` in
`netanvil-types/src/hidden.rs`. The messages of failed requests are hidden, too, because
they can quote what was sent, and so are all errors of a test with a plugin, which can
quote its code. For all others there is `plugin_sha256`, which only says whether two tests
have the same one. `GET /tests/{id}/live` also has the logs of the leader and the agents
since the test began. With a plugin, which can print anything, all of their lines are
hidden. Without one, only the messages of failed requests are, and what is below the level
`info`, where libraries say what they do.

**Audit log.** `Audit` in `netanvil-serve` writes one line of JSON for each change, with
the certificate of the client, and for clients that are refused. That happens in the
layer that also checks permissions, so a new route needs nothing for it, and where
connections are accepted. All services write these lines to their log after `audit:`. A
leader daemon also has a file for them (`--audit-log`), which only its own user can read,
and does not start without it.

| Field | Content |
|-------|---------|
| `time` | When the answer was ready, in UTC |
| `address` | Where the connection comes from |
| `name`, `kind` | What the certificate says about the client, or `null` if it has no clear mark |
| `serial` | The serial number of the certificate, as in `certs list` |
| `user` | At a leader daemon, the ID in the list of users, as in `users list` |
| `permission` | What was needed, such as `submit_plugin`. For a path that does not exist, `null` |
| `method`, `path` | The request. What a client has written is cut after 100 bytes, as they are in the line |
| `test`, `signal` | The ID of the test, however the path is written, and the name of the signal that it is about, or `null` |
| `status`, `error` | The answer, and what was wrong if it is not a success |
| `proof` | For a login: with what somebody has proven who they are, for example `ssh-key` and the fingerprint of the key |
| `left_out` | How many of the same there were between the last line about them and this one |

A successful change always has a line, also if the client hangs up before it gets the
answer. So has a login, which is on the disk before the certificate leaves the leader: if
that is impossible, there is no certificate.

Only refusals and signals can come in any number. If one is the same as an earlier one,
except for `time` and `address`, there is at most one line per minute: the first one is
written at once, and of those that follow the last one, at the end of the minute or when a
leader daemon ends. If the process is killed before that, this last one is lost. Within a
minute, 100 different ones of one person are told apart, however many certificates they
have. Beyond that, all signals share one line per minute, and so do all refusals, with their
number in `left_out`. Reads, and requests that are not possible, are only in the log, at the
level `debug`. So are those of a leader to an agent, which writes down instead whose test it
prepares, and requests that change nothing because it was so already: to release a rate that
nobody holds, or to end a test once more that has been told to end at once.

Nothing else is left out or put together, so there is a limit instead: one person can make
600 changes within a minute. The next one is answered with 429, and `Retry-After` says when
there is room again. A person is whoever has the same entry in the list of users, or, where
there is no such list, the same name in the certificate, however many certificates they have.
Whoever ends a test, or the hold of its rate, is never refused because of this. That needs no
limit, as each hold ends once, and a test hears at most three times that it should end sooner.
So whatever somebody has sent before, each change has a line with the person, the test and
the time. The handler of such a route has to say if nothing has changed (`About::Nothing`), or
it gets a line each time.

Logins have the same limit: one person can log in 600 times within a minute, and then gets 503
until there is room again. So there is an upper limit for what one person can add to the file,
and somewhat more to the log of the daemon, which has the same lines with more around them.
It is per day, with paths, IDs and names that are as long as possible. Then a line has 870
bytes, and usually less than half of that:

| Lines | At most |
|---|---|
| Signals and refusals | 130 MB |
| Changes other than signals | 760 MB |
| Requests that end a test, or the hold of its rate | 760 MB |
| Logins | 760 MB |

Somebody whose program may only send signals, and who has no SSH key for a login, cannot add
more than the first of these.

To rotate the file of `--audit-log`, move it away. It is opened again for each line, so the
daemon needs no signal: the next line begins a new file, which only its user can read. The
page netanvil-cli-leader-server(1) has an example. A copy that is followed by `truncate`, as
with `copytruncate` of logrotate, works as well, but lines that are written between these two
are lost.

A refused login has the reason, of which the client is only told that it was refused. It can
repeat what the client has sent, so it is cut after 500 bytes. As everybody can send one,
all of them from one network count as the same, whatever they say.

A client whose certificate has ended, comes from another CA or is not there at all gets
no connection. Such a line only has `time`, `address`, `error` and `left_out`, because
the request is not read, and what such a certificate says proves nothing. All that are
refused for the same reason share one line per minute. Other connections that fail are
only in the log, at the level `debug`.

A test also keeps who has cancelled it, and its first 100 changes, at most 20 of them
signals, for as long as it is stored. A leader daemon keeps `--max-results` finished
tests. The next one to go is the oldest one of whoever has the most, so many tests of
one person or program do not push out the results of those who have fewer. All this is a
record and not proof: it says whose key was used, and whoever can write to the files of
the daemon can change it.

**Both directions.** A leader only sends a test to an address if the certificate there
is valid for this address and has the mark of an agent, so nobody can pose as an agent
with the certificate of another service or person. An agent whose certificate has no
mark at all is accepted with a warning. That way, the agents of a CA that was taken
over can keep their files.

What an agent calls itself (`--node-id`) proves nothing. A report belongs to the address
that the leader has asked, and to the certificate there. During a test, answers from an
address only count if the certificate has the same name as at the beginning. An agent
that calls itself like another one, by the address or the name in the certificate of
that, is refused before the test begins, because its results would look like those of the
other.

`netanvil-certs` makes the settings of rustls for both sides (`Files`). In addition to
what webpki checks, it checks the dates of the CA. TLS sessions are not resumed,
because the server would then take over the certificate of the client from the old
session without another look. A service or leader does not start with files that are
of no use, such as a certificate that has ended or is for something else, nor with a key
that others can read or a CA that they can change. A certificate that none of its own
CAs has signed is only a warning, as the other side can trust another one.

**While certificates are in use.** A connection can outlive the certificate of its
client, and a program can outlive its own. So `ServerFiles` and `ClientFiles` in
`netanvil-certs` read their files again every 10 seconds. `serve` only knows them as
traits (`ServerTls`, `ClientTls`) that always give what counts now:

- A service checks the certificate of the client for each request, with the present CAs,
  lists and time, and not only when it connects. If the request can change something, it
  does so again when the whole body is there, for which a client can take a minute.
- An agent ends a test at once when none of the certificates counts any more with which
  somebody has controlled it. It looks once a second. Otherwise the test would go on for
  as long as its lease or its duration, which both come from that somebody, and nobody
  else could use the agent. A leader with a new certificate keeps its test, as the agent
  sees the new one with each request.
- A leader makes a new HTTP client whenever something has changed, or when the
  certificate of an agent has ended that it has accepted. With the old one, all
  connections are gone, so every agent has to show its certificate again. `watch` does
  the same with the leader that it asks, and goes on with the files of the next login.
- Whom to trust (`ca.crt` with `crl.pem`) and the own certificate (with its key) are two
  parts. If the files of one do not fit together, what was read before stays in use, and
  the log says why as long as it is so. The first time, it says nothing, as somebody could
  just be replacing them. An own certificate that is not valid yet does not replace one
  that is.
- An older list than the one in use is not taken over. What it lacks would be accepted
  again. The newer one is written into the file instead.
- If an error in the program ends all this, a service refuses everybody until it is started
  again. Otherwise nobody would notice what is revoked from then on. The same while a look at
  its files has not ended for 2 minutes, as with a disk that does not answer, until it ends.
  Only the time since a look began counts, so a pause of the whole program counts only if it
  comes in the middle of a look, which takes a few milliseconds. The log has one ERROR when
  this begins, for each look. As no certificate counts then, a running test ends on an agent.
  A leader goes on with its running test, but the API of a daemon refuses everybody as well,
  so nobody can cancel the test there: only on each agent, with `POST /stop` and the
  certificate of a leader.

A leader daemon reads the CA for its users and their list in the same way. Without a proper
list nobody is a user, so everybody gets status 503 until somebody repairs it. It never
goes on with what it has read before, as that could have somebody in it who was removed.
Tests that are waiting or running go on.

A test does not begin if the certificate of the leader or of an agent ends before it does,
unless no certificate lasts that long. Then there is a warning with the date. A daemon does
not refuse such a test when it is submitted, as the certificate can be renewed while the test
waits, but `warnings` in its answer name each one that ends too early.

The time comes from a `Clock`, so tests can let a certificate end while a connection is
open.

**Taking certificates back.** `certs revoke` writes a list, signed by the CA, which each
machine with a leader has to get as `crl.pem`. There is one list for each CA, and the one
with the highest number counts, whoever brings it. A list whose date is over still counts,
with a warning: it would help nobody if all agents stood still because of a forgotten file.

In a company, there can be other CAs between the one in `ca.crt` and a certificate. Each of
them counts for itself. If there is a list of a CA, it has to have an answer about what this
CA has signed on the way to the certificate, and that must not be revoked. Without a list,
nobody can know, so whatever the CA has signed is accepted, with a warning about this CA
once a day. A leader warns in its log and in `GET /agents` as well if neither it nor an agent
has a list of a CA that both go by. So no list locks out what another CA has signed. `webpki`
checks both, for one way after the other from the certificate to a trusted CA. Only
`netanvil-certs` decides which lists it gets, by their signatures: names of CAs are not
unique, and what a list says about the key of its CA was chosen by whoever made it. So two
lists are only of one CA if one key has signed both, which is known once somebody has shown
the CA, or once it is in a certificate file of the machine. Until then, no list of a CA in
between replaces another one.

Agents get the list from their leaders. `GET /info` says which one an agent goes by for each
CA in its `ca.crt`, and for each one between those and the certificate of whoever asks. A
leader that has another one sends its own (`/cluster/revoked`): before a test, every 60
seconds during one, and a daemon also between tests. That needs no lease, so it works while
another leader uses the agent. The agent takes only what is newer, up to 1 MB, whoever sends
it, and only lists of these CAs and of those that one of them has signed itself. So a thief
with a leader's key can neither undo a list nor make one up. Whoever has the key of a CA in
between can make as many others below it as he likes, so the lists of CAs further below have
to be put into the file by hand. So has a list that is only for some of the certificates of
its CA, unless it replaces one of the same kind: it has no answer about the others, and would
lock them out. If a leader brings one of either kind, the log of the agent says so, once a
day.

A list of a CA in between may fill 128 KiB, and all of them together 512 KiB, half of the
file, so there is room for the one that revokes such a CA. Those that somebody has put into
the file count there as well. The log names a list for which there is no room. Lists of CAs
that a trusted one has revoked do not count, and stay, as a CA can have another certificate
with the same key. But whenever the agent writes the file, all of these together get only as
much room as a single other one, and only what the others leave. The largest ones are left
out first. They count until the next start, and the log names them once a day. After a start,
an agent only knows that a CA has been revoked once somebody comes with a certificate of this
CA. Until then, its list counts like any other.

The agent goes by a new list at once, also for the test that it is running, and then writes
it into its file, unless that is impossible. If somebody puts an older one there, or takes it
out, the agent puts its own back, as it would only know the file after a restart. For a CA in
between, that needs to know which CA has signed the list, see above. The other lists of such
CAs are up to whoever writes the file, so that a program that writes it every day can replace
them. Every service does the same with its own file. A leader names its own test
when it sends lists, because the agent may not have seen yet that it has another certificate
now. If the agent's list is newer than the leader's, the leader says that its own file is old.

**Who has used an agent.** With a copy of a leader's key, somebody is this leader for every
agent. Only the leader itself can notice that, so agents help it. `GET /info` has the last
use by each leader, for up to 16 names: the serial number of the certificate, the address,
the test and how long ago that was. The answer to `prepare` has the last one with the name of
this leader, which covers the time between the two requests, and the ID of the new one. The
agent makes this ID up, so nobody can choose that of somebody else.

A daemon stores the ID of its last use of each agent (`last-uses` in its directory). If the
last use with its name has another one, that was somebody else. It may not know the ID, for
example because an answer was lost. Then it goes by the tests that it has stored: it has to
know the test, which must have been running at that time. It knows all tests that have ended
after the last one whose results it has removed (`complete-since`). For the time before, like
`netanvil-cli leader`, which stores nothing, it can only say that the address is another one
than its own now.

This finds whoever brings tests to an agent. Other commands do not count, such as one that
ends a test of the leader itself, and an agent forgets all this when it is started again.

What an agent says about itself comes into logs, and to everybody who asks the leader about
its agents. So names, numbers and IDs in it have at most 128 bytes, the name of a CA has
1024, and an answer that is no report or result has 64 KiB. A leader has no use for an agent
that says more.

**Keys beside plugins.** The sandbox of plugins limits what they can do, but it is one line of
defence. A key that is good for other machines should not be behind it alone. So before a
test with a plugin, the agent looks for private keys in the directories of its own files, in
all usual ones, in that of the logins, and below them (`ServerTls::may_run_code`), and
refuses the plugin if it can read one that is not its own. It does not ask who owns a key or
what it is for: whether it can read it is all that counts, and a certificate may be anywhere.
So an agent that runs as root is always refused there. If all CAs beside a key can only
vouch for this machine, which their name constraints say, then the key is no use elsewhere,
and a try-out can run everything as one user. The CA for the users of a leader daemon does
not say where its leader belongs, so its key counts if any CA on this machine can vouch for
others. A search in more than 1000 files ends with a refusal as well.

**Making certificates.** `netanvil-cli certs` (crate `netanvil-certs`) keeps a CA on
one machine. Every other machine makes its own key and sends a request, so that no
key has to be copied. Only the public key and the addresses come from the request,
and whoever signs it is shown both, and what the owner will be able to do. That
follows from the kind, which has to be given then, and so does the time for which the
certificate is valid. It can be shortened but not extended, because a lost key is not
always noticed. The time is 365 days for an agent, whose key gives no rights, 90 days for a
leader, both at its agents and for its own API, and 30 days for everybody who uses a leader
or a test. The CA of a try-out can only vouch for servers on its own
machine: its certificate has name constraints, and as they are critical, a client
that does not know them has to refuse it. New files are for their owner only. The key
of a CA is refused if others can read it.

`certs renew` makes a new key each time, and leaves the present one in use until the
certificate for the new one is there. The new key can be read by the same group as the old
one. `certs renew ca` keeps the key and the name of the CA, so everything that it has signed
is good with the old and with the new certificate.

`init --ca` goes on with a CA from elsewhere. What that has signed before is of no use
to a client, as it has no mark. `init --ca` refuses a CA that `init` has made, because
its list of revoked certificates and the copies of all signed ones would be missing
in the new directory.

Whoever is in `ca.crt` decides who controls a machine, so nobody should have to put
that file in place unseen. `certs install` shows the fingerprint of a CA that is new
there, and asks. It takes certificate and CA together, and only if they fit the key
of the machine and each other: a certificate for another key, of another CA, or that
has ended changes nothing. It names other certificates in the directory that no CA in
the new `ca.crt` has signed.

The next certificate comes with a new key. `certs renew` and `certs request` put the
key and its request beside the present files, for example as `leader.new.key`, so a
service can start at any time. Only `certs install` replaces something, and `certs
renew` where the CA is. It writes everything first, and then gives one file after the
other its name. If it is interrupted between two of them, they may not fit together,
and the same command repairs that: `certs renew` goes on with a key or a request that is
there already. Others wait for a lock in the meantime. If somebody has changed the key
or the CAs since this was confirmed, nothing is done.

**Login.** At a leader daemon, people and programs prove who they are and get a
certificate for a short time (crate `netanvil-login`). A `Method` only finds out who
somebody is, such as the owner of an SSH key, and its types have no words for what they
may do. The `Issuer` does the rest in the same way for all methods: it looks for the proof
in the list of users and takes name, role and end date from there. That list is a file which
only `netanvil-cli users` changes, on the machine of the leader. No request can change it.

The CA for these certificates is made by the leader daemon itself, and is not that of the
cluster. No agent, no other leader and no test trusts it, so its key can be on a machine that
many people reach. The other way round, the API of a leader daemon trusts nobody else: with
two ways in, taking somebody out of the list would only close one of them. A certificate says
whose entry in the list it is for, and with which proof it was given. For each request, all of
that is compared with the list. So somebody who was removed and added again needs a new login,
and a lost SSH key ends the certificates that it has led to and no others. What has ended stays
so: each proof in the list has a random number, which is another one after a change that ends
its certificates, and the certificates contain a hash of that. So nobody comes back with an old
certificate because a role, a key or a last day is again as it was before. If somebody could
have a copy of a certificate and its key, but nothing else has to change,
`users set --end-logins` draws new numbers as well.

The leader reads the list every 10 seconds, which is soon enough for whatever ends with its
client. A test goes on without its owner, so the leader reads the list twice more for each new
one: before it stores the test, and when that is done, before the test can run. If its owner
is not in the list any more, the test is removed again. So each test of somebody who was
removed was stored before that, and `users remove` finds and names all of them, although it
only sees the files of the daemon. Until the second look, the file has a name (`.tmp`) by
which no leader takes it for a test. So none runs whose owner got no answer because the
leader was killed just then.

Whoever logs in has no certificate, so this is the one thing that a service does for somebody
who has none. It is kept apart from the rest. The client says in the first message of the TLS
handshake (ALPN) that it wants to log in, and gets another configuration of TLS and another
piece of code, `Door`, for the whole connection. That has one route, `POST /login`, and takes
one message. All others need a certificate before the handshake is over, and find no such
route. Only TLS 1.3 will do. From there comes a value that only the two ends of this
connection know, and the SSH key signs it together with the request. So nobody can use a proof
again or pass it on to another leader.

The client has to know the leader before it says anything: by its CA or the fingerprint of
that, which the administrator has given to the user. It is never asked to believe what it sees
the first time. The leader shows its CA together with its certificate, so a fingerprint is
enough. But the client has no list of revoked certificates, and nobody that it could believe
says so. A leader daemon whose key was stolen therefore needs another address, see *AFTER A
BREAK-IN* in netanvil-cli-certs(1).

A method can need several messages, for example to wait until somebody has confirmed something
elsewhere. Each has a connection of its own, and `Desk` keeps what has been said so far. The
thread that serves everybody runs no code of a method: a method has 100 threads of its own for
that (`Threads`). If it waits for something without an end, or there is an error in it, only
this login fails, with the status 503 and a line in the audit log. Once it is clear who
somebody is, another such thread reads the list and the CA and writes the line of the audit log,
so nobody else waits until that is on the disk.

**Metrics.** Prometheus gets certificates that are good for nothing else: one from the CA of
the cluster for agents, and one from each leader daemon, where it logs in.
`--metrics-port` serves metrics alone, for networks in which it should not reach the
API at all. What it shows are numbers and the IDs of agents, which contain their host
names unless `--node-id` is used. It accepts only `GET` and `HEAD`, and reads no bodies.
`netanvil_certificate_end_timestamp_seconds` says for each service and leader when its
certificate ends, and `netanvil_node_certificate_end_timestamp_seconds` the same for the
agents of a leader. `netanvil_node_unknown_uses_total` counts for each agent how often
somebody else has used it in the name of the leader.

**Health.** Kubernetes and load balancers have no certificate. For them, `agent` and
`leader-server` can open a port of its own with `--health-listen`, which is the only
one without TLS and only exists if somebody asks for it. `HealthPort` in
`netanvil-serve` gets nothing but a function that says yes or no, so nobody can add
anything to it: it answers `GET /health` with 200 or 503, and everything else with
404. It has limits of its own: 16 connections, of which a random one is closed for a
new one, with 2 seconds and 4 KiB each. The answer is no if only a restart would help.
That is the case for an agent with threads of earlier tests that do not end, as it
takes no other test. It is also the case for both services if an error in the program has
ended the thread that looks at their files, as they refuse everybody then, or start no
test. Kubernetes starts them again after that, which ends a test that is running. Nothing is
lost with it on an agent, as such an agent refuses its leader anyway. It is not the case for
an agent that is busy, nor for a leader that cannot reach its agents, nor if the disk with
the files does not answer: everybody is refused then as well, but a restart does not repair
the disk. A service that hangs does not answer.

### Where services listen

An address is given as a port or as address and port. A port alone means all
interfaces, which is also the default. The program does not start without
certificates, nor if only some of the options for files are given.

### Requests from browsers

A browser adds the certificate of its user to every request, also if a page from
somewhere else has caused it. So these checks come first, on every service:

- An `Origin` must be the same as the `Host` or one from `--allowed-host`.
- A body must be declared as `application/json`, which a page from elsewhere
  cannot do without asking first.

The page at `/docs` loads its script from a CDN. It is sandboxed, so that the
script is not of the same origin as the API and cannot use it with the certificate of
whoever looks at the page. The version of the script is fixed, and the browser only runs
it if it has the hash that the page names (`docs.html` in `netanvil-serve`). The page does
not load or send anything else by itself.

A proxy in front of a service has to pass on connections as they are. If it ends TLS,
the service only sees its certificate, and all its users can do the same.

### Limits before authentication

| What | Limit |
|------|-------|
| Connections of clients that have proven who they are, per service | 256, and 64 from one address other than loopback. Beyond that, another one makes room for the new one as described below, or the new client gets status 503. A certificate that is accepted counts from the end of the handshake |
| Other connections | In addition: a quarter of the file descriptors that the process may have, but at most 4096, and a quarter of these from one address other than loopback. Beyond that, one of them has to make room for the new one, as described below |
| Head of a request | 16 KiB |
| Time for a TLS handshake, the head of a request, or anything else on a connection without a successful authentication | 30 seconds in total |
| Other certificates that come with that of a client or a service | 3: those of the CAs between it and the one in `ca.crt`, and maybe that itself. Nobody needs more, and looking at them takes time |
| Body | Not read before authentication; then 64 KiB, or 64 MiB [where one can be large](#limits-for-large-tests), within 60 seconds. Never read from clients that can only read something |
| Logging in | One message of 16 KiB for each connection, and 120 seconds for all of it, in which somebody may have to type a passphrase. A method has 10 seconds for each message |
| Logins that need another message | 100, and 4 from one address. For a new one, the oldest from the same address has to make room, or else a random one. Each ends after 15 minutes |

If a new connection needs the place of one that is not proven, that is taken from the kind
which has the most connections (there are six kinds, see below), and there from the older one
of two random ones. Connections that are already proven stay open.

So connections that somebody opens and leaves open keep nobody out, and whoever is in the
middle of a handshake or a login does not have to go for those who have only just come.
Opening new ones all the time still can keep others out, if it is fast enough: with *n*
places, *r* others per second that get as far as a client, and the time *t* that it needs for
its next step, it loses its place with a probability of about tanh²(r·t/n). With 4096 places
and *t* = 100 ms, that is 0.1% at 1000 connections per second, 6% at 10,000, 71% at 50,000. A
client behind the same address as the attacker has only a quarter of the places. There is no
limit for loopback addresses, so everybody who comes through a proxy or a tunnel on the same
machine shares all places with everybody else there. Such a proxy needs a limit for each of
its own clients.

As long as nobody has proven who is at the other end, a connection takes turns with the
others. A TLS handshake keeps the thread that answers everybody busy for up to a few
milliseconds, in two steps, and thousands can begin at the same moment. (Most of the first
step is the key exchange with P-384. It takes several times as long as with X25519, but
the TLS library prefers it as part of the transition to post-quantum cryptography, and
this is left as it is.) So the service does one step of one of them, then it looks at the
network and answers whoever has proven who that is, and only then comes the next step. For
whoever logs in that goes on until the end of the login, but nobody keeps a turn while a
method looks at a proof.

Three kinds of connections have a turn one after the other: the new ones, those in the
middle of a handshake, and at a leader daemon those on which somebody logs in. The latter two
have three turns for each one of a new connection, because each of these leads to further
steps, and be it only that its client hangs up. So the service finishes what it has begun
before it begins with more. Each of these kinds is there twice, once for the addresses from
which somebody has proven before who that is, and once for all others. So a leader that has
lost its connection is back after a few steps, and everybody else waits for new clients only
once, whatever their number and that of their addresses.

Of the same kind, the client is next whose open connections have had the fewest turns, and
then the newest connection. So thousands of connections from one address, or from some
hundred, do not hold up a client from another one. But with IPv6, where all addresses in the
same /64 count as one client, everybody with a /48 has 65,536 of them, and then each
connection can come from a new one. If the service has no time for all, it serves as many as
it can, and these at once. In the order in which they have come, all of them would give up
before it is their turn. All that have come since a new one last had a turn count as equally
new, and one of them is next at random. So each has the same chance, and nobody gets ahead by
sending its first message at the right moment. The others are closed when they have to make
room. If the service accepted only as many connections as it can serve, the system would
ignore some of the others, and their clients would try again by themselves after 1, 3 and 7
seconds. But nobody goes before others there, so those from known addresses would have to wait
as long.

A client gets on faster with another connection than by waiting for the first one. So
`login`, `watch` and leaders have a `Connector`: whenever they need a connection, it opens one
every 250 ms until one of them is through its handshake, and closes the others. It goes on for
10 seconds at most, and for a leader that wants to reach an agent for 4.75 seconds. However
many agents do not answer, a leader has at most 32 more connections at the same time than it
needs. Eleven agents that say nothing have all of these after 750 ms, and until they are given
up, another one that is only busy gets a single connection. Requests only go out over a
connection that is open, so none has to go out twice for that. Other programs have to try
again by themselves: on the machine on which this was measured, every second connection from a
new address got through with 1,500 new ones per second, and every fifth with 5,000. Whoever
comes from a known address hardly notices any of this.

The service remembers 1024 addresses, for each certificate the last 32. A successful login
counts like a certificate of that user, and all of these together count as one here. So the
first request after it is not one of a stranger any more. If there are more addresses, the one
goes from which nobody has proven anything for the longest time, and a service that starts
knows none. To be known gives no rights, only an earlier turn, and there are two cases
in which it does not help. Whoever shares the address of a leader, for example behind the same
proxy, cannot be told apart from it before the end of a handshake. And a leader that comes
back with a new address is as unknown as everybody else. In a flood from the same address, or
from thousands of others, each of its connections then has the same chance as all new ones,
which is the share of them for which the service has time. But it opens many before its lease
ends. On the machine on which this was measured, all of these leaders got through in time with
1,500 new connections per second, 98 of 100 with 5,000, and three of four with 10,000.

With one certificate, somebody keeps at most 32 connections when others need a place.
A client that has proven who it is and finds none, or none for its address, takes that
of another one, for which the service looks in this order:

1. of the certificate with the most connections, if it has more than 32 and more than
   the certificate of the new client;
2. of somebody who does not control everything there, if the new client does, which is
   a leader at an agent and an operator at a leader or test, and has fewer than 32;
3. of the certificate with the most connections among those that are equal to the new
   client in this respect, if it has more than that client.

If none of them is there, one of the connections of the same certificate makes room, from the
address with the most of them, if it has at least two more there than the address of the new
client, so that no place goes back and forth. So nobody can keep all others out with one
certificate, nobody can keep out the owner of a certificate with a copy of it from elsewhere,
and clients that only look at something never keep out those who control it. But with a copy
and many addresses, somebody can end open connections of the owner, until there are no more of
them than from each of these addresses. Only revoking the certificate ends that. At a leader
daemon, all certificates of one user count as a single one here, because everybody can log in
as often as they want.

At most 1024 connections wait until they are accepted, or fewer if the system does not
allow that many (`net.core.somaxconn`). If there are more, the system ignores some, and
their clients try again after a second. The service accepts 64 connections, then the others
go on, so the last one in the queue waits for 16 steps of handshakes at most. Nobody goes
before others in that queue, so if new connections come faster than the service can accept
them, those of a leader get in as rarely as all others. On the machine on which this was
measured, that was not the case with 10,000 new connections per second, but with 20,000.

An unproven connection costs about 5 KB. With an unfinished TLS handshake it costs up to
70 KB, so all of them together add up to about 280 MB. Nothing is kept of a request
without TLS: the client is told at once that it needs it.

Whoever can send that much can also occupy the CPU or the network of the machine, so
a service that strangers can reach needs a firewall. That of an agent should let nobody
through but its leaders and whatever reads its metrics, and that of a leader daemon only the
networks of its users. A limit for the new connections of each address helps against a
single sender, but not against many.

### Limits for large tests

A test can contain a plugin, a body and a long list of targets, so it can have up to
64 MiB. To read, check and store one of that size takes seconds. An agent and a leader
answer each other on one thread, and a running test ends if that takes too long, so
large tests must not get in its way:

- Bodies of `POST /tests`, `POST /test/start`, `POST /cluster/prepare`, `POST
  /cluster/revoked` and `PUT /targets` can have up to 64 MiB, and all others up to 64
  KiB. Those commands are read at once and never wait for a large body.
- Everything that takes long with a large body is done on another thread, which has an
  ordinary priority. Each of these endpoints works on one body above 256 KiB at a time.
- For a body above 256 KiB, or one of unknown size, a client needs a place before the
  service receives it. Each endpoint has 4 places, and one person or program has at most
  one of them, with all certificates together: those of one entry in the list of users, or
  without such a list, those with the same name, also if they are of different kinds. So
  whoever sends slowly keeps out nobody else, and all bodies together have a limited size. Whoever gets no place within 60 seconds is refused with 503. The
  place is kept until the body has been worked on, also if the client hangs up. As
  agents have places of their own for the tests of leaders, those do not wait for tests
  that are started by hand, and neither do their lists of revoked certificates.
- Just before anything is done that the client wants, its certificate is checked again.
  It may have been revoked while the body waited for a place or for its turn, or was
  read.
- A body can have at most 2,000,000 values, with all lists and objects: a number of two
  bytes in a list takes more than ten times as much memory, and lists in lists up to
  sixty times. So a body takes up to 300 MB while it is read, and the service gives this
  back to the system afterwards. An agent, and a `test` with `--api-port`, only does so
  when its test is over: it takes tens of milliseconds, and could delay the requests. A
  plugin in base64 is one value, but as an array of numbers it has one for each byte.
  `POST /tests` also refuses a test if it would be too large for the agents with all its
  defaults.
- A test for agents can have at most 500,000 targets, whether a daemon or
  `netanvil-cli leader` gives it to them. Each agent looks at all of them before it is
  ready, which has to happen in time.
- The same goes for answers above 256 KiB: they are made on another thread, each
  endpoint makes one at a time, and one person gets one at a time from it. That concerns
  tests, their lists and results, the state of the controller, the list of agents, and
  metrics. An answer below that never waits for a client. So nobody can keep much memory
  by not reading answers, or by asking again and again. There is no such limit for all
  people together: one for each of them stays in memory if none of them reads it, up to
  64 MiB for a very large test. A limit would let a few who do not read keep out all
  others.
- Whoever has not received the last large answer waits for the next one from the same
  endpoint for up to 60 seconds, and then gets 503. But if the last one has not moved for
  3 seconds, it is cut off, and the next one is sent: the network of its client may have
  failed, which the system only notices after about 15 minutes. As long as nobody wants
  the next one, a client can pause for longer, and it can take as much time as it needs in
  any case. With less than about 40 KB/s, an answer can seem not to move, so there one
  person should ask for one after the other. Once it is somebody's turn, there is no limit
  for how long it takes until an answer is made.
- An answer of `GET /tests/{id}/live` has no more than about 512 KiB, the rest follows
  with the next one. Only what the threads of one agent did in one moment is never divided:
  that is up to about 2 MB with 2,048 threads that are all in trouble, and about 5 MB if
  somebody has taken over the agent. What is new since the last second is so small that whoever watches a
  test never waits for other answers. It repeats 2,000 characters of an error of an agent,
  and 1,000 bytes of a line of a log.
- 1,000 tests of one person can wait. They can take up to 128 MiB of memory together,
  but one test can always wait. A test counts with its size as JSON and 60 bytes for
  each value in it, but with 8 KiB at least. Beyond that, `POST /tests` answers 429.
  Tests that have waited since before the daemon was started stay in any case.

What is kept longer than a request has a limit of its own, whoever has sent it:

| What | Limit |
|------|-------|
| Error of a test | 64 KiB. Of what an agent says about one, 4 KiB. Longer ones that older releases have stored are shortened when they are read |
| Messages of failed requests | The first one of each kind, 200 characters each |
| Tracked headers and headers with signals | 1,000 each per test, with names of up to 256 bytes |
| Values of the tracked headers | 100 per header, 256 bytes each, and 256 KiB for all headers together. Others are counted without their text |
| Criteria | 1,000 per test |
| Constraints | 100 per test, with IDs of up to 256 bytes |
| Signals from outside | Names of up to 256 bytes, and 100 different ones per test within 9 seconds. Then `PUT /signal` answers 429 |
| Changes that a running test has not taken yet | 100 at an agent or a `test`, or 4 with new targets among them, and 1,000 at a leader daemon. Then they are refused with 429. A test can be ended in any case |
| Changes of one person | 600 within a minute at a leader daemon or a `test`, because each has a line in the audit log. Then they are refused with 429. Signals, and requests that end a test or the hold of its rate, are not among them. Another 600 logins, then 503 |
| Test of an old release | Comes back in the current format without the rest of long lists, or not at all if it has more than 1 MiB or 5,000 values |
| Report or result of an agent | 8 MiB and 250,000 values are read. Of these, the leader keeps what there can be in the test: tracked headers and signals by the names in the test, 256 KiB of header values, 100 warnings with 16 KiB, and lists without repetitions. For those who watch the test, 2,048 threads and 128 KiB of its log at a time. A warning in the result says what an agent has sent beyond that. A report with an impossible number, such as a negative time, is not used at all |
| Tests that were cancelled twice while an agent could not be told | The IDs of the latest 100 |
| Line of the log | 8 KiB. The same place in the program writes up to 1,000 lines per minute, except for those of the audit log and at the level `debug` |

A leader daemon runs its tests on a thread of their own, which does nothing for the
clients of the API. Whatever takes long with a file of a test is done without holding
the state of the queue, so that the scheduler and other clients can go on.

### What a submitted test may contain

Every field of `TestConfig` is accounted for in `netanvil_types::submission`,
which does not compile if one is added without a decision.

| Field | On an agent | On a leader |
|-------|-------------|-------------|
| `event_log.output_dir` | Name of a new directory in `--artifact-dir`; refused without that flag | Only a name; the agents create it |
| `control_trace` | Name of a new file in `--artifact-dir`, likewise. Removed at the end if the test made no decision, as one that is shorter than the control interval | The same |
| `protocol.tls_client`: `client_cert`, `client_key`, `ca_cert` | PEM text only, no paths. Not repeated in answers and logs | The same. Private keys are not stored |
| `external_metrics` | `http` without a user name, polled by the agent | `http` or `https`, polled by the leader |
| `plugin.source` | The code itself, never a path | Passed on |
| `targets`, `protocol` | Sent to the target, never opened as a file | Passed on |
| everything else | Numbers, switches and names of headers and signals | Passed on |

Fields that do not exist are errors.

**Secrets on the way to the agents.** Private keys, `Authorization` headers and Redis
passwords for the target are sent to every agent of a test, always encrypted and only
after it has proven to be one.

**Secrets on the disk of the leader.** Redis passwords, private keys and a URL of
external metrics with a password are only in the memory of the daemon. The
stored test, which the API also returns, has `[not stored]` in their place.
Headers and bodies are stored, since they usually are what makes a test
understandable later. The files are only readable for the user of the daemon.

A name has only letters, digits, `.`, `_` and `-`, and does not begin with a dot.
The file or directory must not exist, not even as a symbolic link, and is created
in one step. So a test cannot leave the directory or replace anything. The
command line can still name any path, since that is the user's own.

**Requests on behalf of a submitter.** An agent sends requests to any target, so
`external_metrics` adds nothing there. The leader may be in a network that the
agents cannot reach. Whoever submits a test can make it send `GET` requests there.
They cannot choose the method, headers or body, redirects are not followed, at
most 1 MB is read, and all they learn is one number from a JSON object. This is
accepted for somebody who may submit tests. An operator who does not want it can
turn it off with `--no-submitted-metrics-url`; the URL from the leader's own
command line works regardless.

## Distributed testing

A leader runs one test on several agents. The pattern is recursive: the
`DistributedCoordinator` controls agents the same way the local `Coordinator`
controls I/O workers. It feeds the merged measurements of all agents to one rate
controller and splits the resulting rate between them.

```mermaid
sequenceDiagram
    participant L as Leader
    participant A as Agent (each)
    L->>A: GET /info (protocol version, ID, cores)
    L->>A: prepare (test, configuration, lease)
    loop until every agent is ready
        L->>A: report
        A-->>L: preparing ... ready
    end
    L->>A: start (rate)
    loop every control interval
        L->>A: report
        A-->>L: running, window n, totals, histograms
        L->>A: rate (n, rps)
    end
    L->>A: stop (unless the test ran its full time)
    loop until every agent has finished
        L->>A: report
        A-->>L: draining ... finished
    end
    L->>A: result
    A-->>L: exact totals, histograms, error
```

### Requests

The messages are defined in `netanvil_proto::cluster`. Each is a `POST` to
`/cluster/<command>` on the agent.

| Command | Carries, besides the test | Effect |
|---------|---------------------------|--------|
| `prepare` | protocol version, `TestConfig`, lease, planned load | Load everything the test needs. Answers at once; progress shows in reports |
| `start` | the same as `rate`, and which of all workers are the agent's | Generate load. Only accepted when ready |
| `rate` | sequence number, rps, time of the last report received | Change this agent's rate |
| `report` | time of the last report received, and whether somebody looks at the test | Return phase, warnings about the machine, latest window and running totals, and [more](#with-agents) if somebody looks |
| `stop` | whether to wait for outstanding requests | Stop sending, and end after that wait or at once. Can be repeated |
| `result` | | Return the outcome. Only accepted when finished |
| `revoked` | lists of revoked certificates, and a test only if the leader has one there | Go by those that are newer. Possible at any time, for every leader |

**Identity.** Every request names the test and the leader that owns it, except for `revoked`
between tests. An agent refuses a command for a test it is not running, and refuses to prepare a second
one. It says whose test it is busy with. So a late command of a previous test, a
restarted agent and a second leader are all noticed instead of being mixed up.
Refusals have a machine-readable code besides the message.

**Version.** `GET /info` states the version of this protocol, and `prepare` names
the one that the leader speaks. If they differ, the test fails with a message
that names both nodes' releases. The leader reads the version before anything else
in the answer. A new field of `TestConfig` needs a new version too, because agents
refuse fields that they do not know. All nodes should run the same release.

**Trust.** What an agent says ends up on the terminal and in the calculations of the
leader. Control characters in its words are escaped (`netanvil_types::text`) before
they get into errors, logs and reports. A report with an impossible time or rate
counts as none, and so does one about another test, so such an agent is given up
like one that is silent, and a result
that is less than the last report counts as missing.

**Order.** `start` and `rate` carry increasing sequence numbers, and an agent
refuses one that is not newer than the last. Reports number the agent's
measurement windows, so the leader can tell a repeated or outdated report from a
new window in which nothing happened.

**Lease.** An agent only sends requests as long as it has a lease. Each report
says when it was written, on the agent's clock. `start`, `rate` and `report` tell
the agent which report the leader has received last, and the lease runs from the
time of that one. The leader gives an agent up when it has received no report for
the length of the lease, and shares its load out among the others.

The agent therefore always stops first, whatever goes missing: commands, answers,
or only one of them. That a command arrives proves nothing about the way back, so
it does not renew the lease by itself. An agent whose lease has ended does not
come back into the test. If its process was suspended meanwhile, it does not send
what it has missed either; within the lease it does, like any open-loop test.

The leader asks for a report once per control interval, or several times if that is
longer than 3 seconds. The lease is three and a half times as long as the time
between two reports, but at least 5 seconds. So an agent may miss some requests.

This is also how long an agent goes on if its leader is gone: 10.5 seconds with the
default interval, and after that it waits for outstanding requests until the drain
timeout. A leader therefore does not leave at once when it is interrupted. It
cancels the test, waits for the agents and prints the result, or stores it if it is
a daemon. A second signal ends the daemon without waiting, and the agents by their
lease. `leader` first tells the agents not to wait for requests in flight any longer,
and leaves 2 seconds later. Then it ends itself with the same signal, as `test` does,
for the shell to see it. Nothing on that way waits for a reader of the log. A
daemon that was killed also stops them when it is back, before its next test.

**Changes of the rate.** A rate controller with a schedule says in how much time its
output changes next (`RateController::until_next_change`). Both coordinators wake up at that time and
only apply the rate; the window of the measurements goes on. On one node, the
timer thread has the new rate within about a millisecond. In a cluster, agents do
not know the schedule: each changes its rate when the request of the leader
arrives. How late that is depends on:

- the latency of the network, for every change. Agents differ by as much as their
  latencies do.
- agents that do not answer. The leader handles one round of requests at a time,
  and waits at most a second for the answers. A change that is due during a round
  waits for its end, and reports go first, so it can be late by two seconds for
  all agents. If several are due by then, only the latest is made. The leader gives
  up an agent that does not answer at all. One that always takes almost a second is
  fine, so it delays the changes for all agents throughout the test.
- lost requests. The rate is sent again after each report, so an agent that has
  missed a change gets it with the next one, normally within 3 seconds.

The start has the same uncertainty: the schedule begins when the leader tells the
agents to start.

**Phases.** `preparing`, `ready`, `running`, `draining`, `finished`. An agent is
ready once every I/O worker has built its generator, so the time that a plugin
takes to load is not part of the test. The leader's clock starts when all agents
are ready and it tells them to start. If an agent does not confirm that, its
report tells whether it has started, and otherwise it is told again. If one agent
cannot be started, the test ends with an error, and with a result, since the
others did generate load. Two leaders can want the same agents at the same moment.
Both ask the one with the first ID before the others, so one of them gets all. An agent can end a test in any phase; it is `finished`
then, and the report carries the reason. A finished test does not occupy the agent, but
its result stays available until the next one is prepared.

**Deadlines.** The leader talks to all agents at once and gives each exchange at
most a second while the test runs. It does not depend on the control interval, since the
network does not either. An agent that does not answer costs the others two of
them per tick and no more: with an interval below two seconds, ticks are then further apart
until its lease ends. How long agents may load (30 seconds) and drain (the drain
timeout, about 10 seconds by default) bounds the waits before and after the
load. The leader starts the next queued test only when every agent that it
started has finished or can no longer be reached.

### Measurements

Reports contain running totals since the start of the test, including the
histograms of response and service times. The leader subtracts the previous
report, so nothing is lost when a report is missed. `NodeWindows` does this for
every agent and merges the results; percentiles for the rate controller, for live
metrics and for the final result come from merged histograms. The time covered by
a window is measured by the agent, so rates do not depend on when the leader
asks. If no agent has a new window, the rate controller is not consulted.

A histogram travels as the base64 text of the HdrHistogram V2 format, which only
spends space on the range of values that occurred. Agents measure in windows of
one second, whatever the control interval of the test.

Response header signals are extracted by the agents and combined by the leader
according to their aggregation; a maximum is that of the latest one-second
window. The last value is the one that was received the latest after the start of
the test, whichever order the reports arrive in. Signals from outside (`--external-metrics-url`,
`PUT /tests/{id}/signal`) go to the leader only.

`max_requests`, the error thresholds and `max_bytes` apply to the whole
cluster. The leader enforces them whenever the agents have reported. For
`max_requests` it divides the permission: every `start` and `rate` says how many
requests the agent may send in total. The leader never grants more than the
limit altogether, and grants each agent only what it needs until the next
requests, so that a slow agent does not keep much of it. It never takes back
what it has granted, because it could not know whether the agent has just used
it. The requests of a few seconds are therefore shared out at the start, and if
one agent is much slower than the others, a short test takes as long as that one
needs for its share. What a lost agent has not used as of its last report is
given to the others. It may have sent more since then, at most what it was
allowed to, so the limit is exact only as long as no agent is lost. A lost agent
whose result can be fetched at the end counts with all its requests.

The duration of the test is that of the agent that sent for the longest time. If
`max_requests` ended the test, each agent reports the time until its own next
request would have been due, and when it sent its last one. The first of these
times is that of the next request of the whole cluster, as the workers of all agents
take turns. The leader takes it, but at least the time until the last request was
sent. So two requests at 0.5 per second take 4 seconds on three agents, as they do on
one. The times of each agent count from its own start: if one agent starts 1.4 seconds
late, 30 requests at 10 per second still take 3.0 seconds, but the target sees them
during 4.3 seconds.

The other limits are checked once per control interval, and at least every 3
seconds. Until then the load goes on: at 1000 failures per second, a test with
a `max_errors` of 10 can end with several thousand. The leader then stops
the agents and says that the load has ended (`load_ended`), as opposed to being
cancelled. So workers that are behind still send what was due before, as in a test
on one node. The same goes for an agent that goes on after the end of the duration.

### Sharing the load

An agent's weight is the number of I/O workers it runs. An agent that reports itself
saturated and starts fewer requests than it was told to gets what it has shown it can
do, which is the part that it started, and the others take the rest as long as they are
not limited themselves. The rate at which requests complete says less: it is lower
while a queue grows at the server or for connections, and an agent that gets less
because of that would get less and less. For the same reason, requests that were
withheld because too many are in flight count as started. An agent whose requests only
wait for connections keeps its share, even if some are given up: the others have as
many per worker, and the results would depend on the way to the target if they took
over. An agent that fails requests itself, for example without local ports, gets the
rate of those that it did send. A share that is too small to schedule is a rate of 0.

An agent that starts everything still starts fewer requests than were due in every
second window, by chance or because its report was made a little earlier. So an agent
only counts as too weak if it started less than 95% of what was due and chance does not
explain this, nor that the counts in a report are up to 0.1 s old. One window can be
enough at a high rate; at a low one, or if little is missing, the last windows are
judged together. Around a change of the rate, only what was due in any case counts. So
an agent that is too weak only for bursts of up to two control intervals, 6 s by
default, is not noticed: each window then also counts as one of the lower rate.

If all agents are limited, each gets its limit, and what is left is divided in proportion
to the limits, so that none is much further behind than the others. For that, no agent
counts as weaker than a quarter of what it would get by its workers. So one that has
stalled gets something to do, and shows when it is well again: the rate that it has just
kept up with is the least that it can do.

A limit goes away once the share is below it. Until then it rises with every report,
by 10% if the agent is not saturated any more, and by 2% if it still says so but
starts everything, for example because it is always a little late. So an agent that was
busy with something else for a few seconds has its share back after some minutes, and
one that is too weak is asked for a little more than it can do from time to time.

`start` tells an agent which place its workers have among those of all agents. So
as long as the shares follow the number of workers, a cluster sends the same
requests at the same times as one machine with as many workers: evenly spaced at a
constant rate, one after the other at a low one, and reproducible with a seed. If an
agent is lost, the others keep their places and only take over its rate.

### How a test ends

Every agent has to take part. If one cannot be reached, has the wrong version,
shares its ID with another or cannot run the configuration, the test fails before
any load is generated, and the error names each such agent and its reason.
Running on fewer nodes than asked for would give results that look valid but are
not comparable.

If an agent fails or is lost later, the others go on and take over its load, but
the test counts as failed: `completed` means that every agent ran the test to its
end. The result is kept and shows what became of each agent. For a lost agent it
contains the totals of its last report, or its final result if it can be reached
again by the end. The error says whose totals are only those of the last report.
When no agent is left the test ends at once.

A cancelled test is `cancelled`, also with the result so far. Whoever cancels it when
the load has already ended by itself cannot know that, and there is nothing to cut
off. So the first `DELETE /tests/{id}` or signal then has no effect, as with `POST
/stop`, and only the second one ends the wait for the last requests. A test in which the
generator failed every time and nothing was sent has failed.

The leader stores each change of a test's status before acting on it. After a
restart it runs the tests that were still queued, and marks one that was running
as failed. `GET /info` names the test that an agent is busy with. If that is an
earlier one of the same leader, which has kept its ID, the leader ends it before
the next test. Every test is one file in
the results directory. The list of tests is read from these files at the start,
so there is no index that could disagree with them.

A daemon has this directory for itself. It locks `daemon.lock` there before it touches
anything else, and the kernel frees that when the process has ended, however that happens. A
second one would run the same tests again, and end those of the first on the agents, because
both would have the same ID. Commands like `netanvil-cli users` can work there all the time,
as they only change files that they replace as a whole.

If the disk is full, a test whose start cannot be stored fails without being
started. A test that ended keeps its final state in memory. If the disk still says
that it is queued, its file is removed, which needs no space: nobody expects a test
to run that was cancelled or has failed. A client that cancels a test gets an error
if not even that works.

### Operating an agent without a leader

`POST /test/start` and the other endpoints of the agent's API are for running a
single agent by hand or from a script. Such a test has no lease, but it ends when the
certificate does not count any more with which it was started. While an agent
belongs to a leader, it refuses to change the test: the leader would overwrite a
rate, and its result would not tell that an agent had other targets or headers.
`POST /stop` always works.

A test that was stopped waits for its requests in flight until the drain timeout,
which may be long, and so does one whose leader is gone. The second `POST /stop` ends
the test at once; the requests count as abandoned. A thread in a plugin call that
does not return gets another 5 seconds and the time limits of the plugin; then the test
ends without it, and the agent takes no new one until the thread is gone. The API of `netanvil-cli
test` does the same. A leader may repeat a stop only because it got no answer, so it
has to say if the agent is not to wait.

## Dashboard

`test --dashboard` and `leader --dashboard` show the running test on the whole
terminal, and `watch` does so for a test of a leader daemon, from anywhere. The
screens, the keys and the words for what is wrong are described in
`netanvil-dashboard(7)`. This is about how the figures get there, and why that does
not change the test.

### From the test to the view

The view knows one form of a test, whatever runs it: a `Snapshot` for each interval,
with the figures of the test, its nodes and their threads, and the lines of the log.
The types are in `netanvil-proto` (`watch.rs`, `log.rs`), because they also travel
between agents, leader and viewer. `watch.rs` is the only place that makes them from
what the engine measures, so a change of names there ends in it. What can be unknown
is an `Option`, and is shown as `–`, never as 0. Text from others loses its control
characters when it comes in (`make_harmless`), not where it is drawn.

| | Who makes the snapshots | How commands get to the test |
|-|-------------------------|------------------------------|
| `test` | The view's thread, from what the coordinator tells with each tick | The channel that the control API uses, too |
| `leader` | The leader, with each round of reports (`Live`) | Calls of the queue in the same process |
| `watch` | The same, elsewhere: `GET /tests/{id}/live`, once a second | `PUT /tests/{id}/hold` and the others |

Workers report a little before a tick, and the rate can change at any time. So the
engine says which time their latest reports are about and what was due in exactly that
time (`WorkersUpdate::reported`). Compared with what was due until the tick, less would
seem to be sent than was asked for whenever the rate changes.

`netanvil-dashboard` has the rules that say what is wrong (`findings.rs`), the
screens, the keys and the terminal. It depends neither on the engine nor on the
network, so its tests draw every screen of made-up tests into a buffer. The CLI
connects it with the three uses (`trait Source`).

What counts as trouble is decided as in [saturation detection](#saturation-detection),
but for each node and thread. Three rules are only here: a rate is low below 99%, a
target that answers less than 90% of what it gets is slow, also if nothing has failed
yet, and requests that wait for a [connection](#too-few-connections) count while they
still wait. Trouble that most workers of a node have in common is one problem of that
node, and trouble of most nodes is one of the test: if all of them get rejected requests, that is the target, and if one
of them gets no connections, that is this node. The first lines of the view show the
worst that there is to say about the load, the target and the client.

Whether too little is answered is hard to tell from chance at a low rate, because the
number of requests in flight goes up and down by itself. So the rule (`answers_only`)
looks at the latest 3 intervals, at the latest 4, and so on up to 60, and compares what
was answered in them with what was sent as long before as answers take. The target
falls behind if less than 90% was answered in one of these times, and more is missing
than chance explains. It copes again as soon as a shorter one shows that. What it did
at quite another rate does not count, unless the rate has changed all the time.

### Why a thread is late

Linux counts for each thread how long it ran, and how long it was ready but had to
wait for a CPU (`/proc/self/task/ID/schedstat`). For each CPU it counts the time of
interrupts and of the hypervisor (`/proc/stat`). The engine knows what became of the
requests of each worker. The coordinator merges that and forgets whose it was, but a
`WorkersObserver` gets a few sums and the p99 of each worker. All of this can be read
without the thread that it is about. `observe.rs` in `netanvil-api` puts it together
and names the first reason that applies:

1. The worker does not report. Most likely, a call of a plugin does not return.
2. The process has used up its CPU quota.
3. The thread has no time left, and what others took from it is less than a third of
   what it lacks. It could not do its part without them either.
4. It waited for its CPU for more than 5% of the time. Whoever used that most is to
   blame: programs, interrupts or the hypervisor.
5. Its requests wait for each other in the worker, although it has time left. Most
   likely, a plugin is slow.

Otherwise the view says that the reason is not known. To name the programs on a CPU,
the files of all processes have to be read. That is only done if programs take more
than 2% of the CPU of a thread that is late, or while somebody looks at a thread.

### Too few connections

A request that waits for a free connection is in flight, although the target does not know
of it yet. The result tells how long requests have waited, but only of those that are done.
If the target hangs, that is too late: nothing is done until the first requests time out. So each executor also says how many connections it has
and how many requests wait for one at this moment (`RequestExecutor::connection_use`). A
worker asks once for each of its reports. The numbers are kept up to date by whoever joins
or leaves the queue, so a request that finds a free connection costs nothing more.
`SaturationInfo::connections` has their sum, also in the reports of agents.

The view divides the time of a request into three parts: at the target (`█`), waiting for
a connection (`▒`), and started late (`░`). The first is measured for each percentile, and
so is the whole. How the rest is made up is only known on average, so it is divided in
that proportion. Waits belong to the line about the load and not to the target or the
client, for the same reason as in the result: nobody can tell whether there are too few
connections or the target is too slow for them.

Some of it stays unknown:

- With several targets, nobody knows for which of them the requests wait. One of them may
  hang while the others are fast, so the view does not say how many connections would be
  enough.
- With one target, that follows from how many requests all connections take while none
  is free. A target can answer many at once and then none for a while, so the view waits
  until each connection was used five times on average.
- A request that timed out may have had a connection or not. If some do while others
  wait, the view says how many were sent at most. The same is true for one that was
  given up while it waited for a socket.
- With HTTP/2, the server says how many requests share a connection, and hyper does not
  tell how many wait for such a stream (`has_streams`). This time is a part of that of the
  target. A wait for the connection itself is measured, which happens if each has a limited
  number of requests.

What helps depends on what a request occupies (`Needs`). That, whether the test waits
for answers and whether requests are due at random times are in the description of the
test (`About`), so whoever watches it says the same as whoever runs it.

### Out of the way of the test

The coordinator, the workers and the timer thread never wait for the view, and the
view never waits for the terminal.

- **One thread** (`netanvil-view`) takes in what is new, draws and reads the keys. It
  gives up any priority that it inherits, takes nice 19, and runs on the CPU of the
  coordinator, or else on any that belongs to no worker and not to the timer thread. It
  draws at most four times a second, unless somebody presses keys.
- **Handing over** is a `try_send` into a channel with 64 places. If the view gets no
  CPU for so long, it says how many intervals are missing. No lock is shared that the
  test would have to wait for.
- **The terminal** is opened a second time, non-blocking, which neither the shell nor
  stderr notices. While it takes nothing, nothing new is drawn. This layer is our own,
  because crossterm waits when it writes, and spins if the terminal is gone while
  SIGHUP is ignored.
- **What belongs on stderr** is kept while the view covers it, and written afterwards:
  warnings, errors and the last 1,000 other lines (`stderr.rs` in the CLI). If stderr
  is a file, it goes there at once.
- **Whatever ends the view** restores the terminal: the end of the test, a panic in
  any thread, a signal, Ctrl-Z. `terminal::restore` also works in a signal handler. If
  the terminal takes nothing just then, it gets the rest as soon as it does, but a
  program that a signal ends waits only 0.1 seconds for that.
- **Ctrl-C** is only a key as long as the view reads it, so the view sends the signal
  itself. What stops a test is the same with and without the view (`Interrupts` in the
  CLI), and only tells the view (`netanvil_dashboard::received`). The terminal would
  send the signal to all programs in front of it, but the others only get it when this
  one ends. A script needs it to end as well, but some would not wait for the test:
  Python's `subprocess.run` kills it after 0.25 seconds, with the view on the screen.
- **A channel for commands** usually makes the engine allow more requests in flight,
  because somebody can raise the rate. For the view it does not, nor for signals, which
  only stop a test (`TestOptions::keep_in_flight_limit`). Otherwise some tests would
  change just because somebody looks.

Without the option, two things remain, because the usual output must not hold up the
coordinator either when the terminal takes nothing, as after Ctrl-S: stderr is opened
a second time, and a sleeping thread writes later what had to wait. The program ends when
all of it is written. But after a signal it does not wait for a reader who takes nothing.

### With agents

The leader makes the snapshots from the reports that it gets anyway. While somebody
looks, and for 10 seconds after that, its questions have the field `details`. Then the
agent adds what its threads did and what is new in its log. A helper thread with nice
19 looks at the threads, and the answer waits for it for 20 ms at most: what comes
later is part of the next one. The fields for this (`details` in the question and in
the answer, `load` in the window) are optional and only for people to look at. Who
does not know them, or what is in them, ignores them, so they do not need a new
version of the protocol.

An agent that does not answer is not lost before its lease is over, but nobody knows
what it does meanwhile. So it is `silent` in the snapshots from the first question
without an answer, and also if its answers have had nothing new for 2.5 seconds. Then
it has no figures but the rate that it was asked for, which the leader knows better
than the agent does. Without that, the figures of the whole test would look complete:
200 of 200 requests per second, and not 200 of 300. The same holds for the seconds
before every agent has told something, when only the totals of the whole test are
there.

`GET /tests/{id}/live` has what is new since the last answer: snapshots, lines of the
log, the description of the test if it has changed, how old all of this is, and
whether whoever asks may change the test, so that `watch` offers no key that would be
refused. Only the agent that somebody looks at has all of its threads in there, the
others those in trouble. An answer has at most about half a megabyte, or one snapshot
if that is larger, and the rest comes with the next one. Whoever may read tests may
read this, too, except for [what is hidden](#services-and-permissions) from them.
Of the log, only the lines of some modules are in there: those that generate the load, and
that say how a test and its machines are doing (`ABOUT_A_TEST` in the CLI). Any other line
could be about those who use a service, about their certificates or about other tests, so
only whoever runs a daemon or an agent finds it, in its own log. None of them is from
before the test. A test that is over can be looked at until the next one begins. Whoever
looks at it then sees the rest of it: it goes when they have not asked for 10 seconds.

`watch` asks once a second over one connection. A stream would make the figures at
most a second younger, and need more on both sides: what to leave out for a slow
viewer, how to notice that a silent connection is gone, and how to go on after that.
With questions, the next one does all of this.

Two things are also there if nobody looks, so that whoever begins to watch because
something went wrong sees how it began. An agent keeps the last 1,000 lines of its
log. A leader daemon keeps the last 5,000 lines, and 300 snapshots of the test. Of the
older ones it keeps fewer, those with the most trouble, and of their threads only
those in trouble, if they are at most 64. With more, it is not about single threads
any more.

So whatever is in a snapshot has a largest size, also what somebody writes into a
test. A schedule with a step for each second of a day has 86,400 of them: only the 100
around the current one are in there (`controller_info_in_brief`), and at most 100
limits of an adaptive test and 2,000 characters of the error of an agent.

### What it costs

Measured with an optimized build on a virtual machine with 4 CPUs: 20,000 requests per
second for 11 s, with the timer thread, one worker and the target each alone on a CPU,
and the view on that of the coordinator. There were 23 runs of each kind, in turns.
Numbers are medians, and in brackets the lowest and the highest run.

| | Without | `--dashboard` | The same, and nobody reads the terminal |
|-|---------|---------------|-----------------------------------------|
| Requests per second | 20,000.0 in all runs | 20,000.0 in all runs | 20,000.0 in all runs |
| Requests not sent | 0 in all runs | 0 in all runs | 0 in all runs |
| Started more than 1 ms late | 0.000% (0 to 0.096) | 0.000% (0 to 0.053) | 0.003% (0 to 0.164) |
| p50 of the response time | 28.5 µs (26.2 to 36.4) | 28.8 µs (26.0 to 33.2) | 27.4 µs (25.8 to 38.6) |
| p99 of the response time | 0.06 ms (0.04 to 0.76) | 0.06 ms (0.04 to 0.08) | 0.06 ms (0.04 to 0.09) |
| p99 of the service time | 0.06 ms (0.04 to 0.44) | 0.06 ms (0.04 to 0.07) | 0.05 ms (0.04 to 0.08) |
| CPU time of the view | | 0.26% of one CPU | 0.26% of one CPU |

None of these differences is larger than what chance explains (sign test over the 23
rounds, p > 0.2). The high values of single runs come from the machine, whose hypervisor
takes the CPUs away now and then. The coordinator uses 0.03% of a CPU instead of 0.02%,
because it also adds up what each worker does.

With an earlier build, it was the same with an agent whose leader shows one of its
threads, compared with a leader without the view (16 runs each): 20,000.0 requests per
second in all runs, and a p99 of 0.08 ms (0.06 to 0.8) instead of 0.09 ms (0.05 to 0.6).
The helper thread of the agent takes 0.17% of a CPU, the view of the leader 0.23%, and
the rest of the leader 0.07% more than without.

A leader daemon keeps its snapshots also if nobody watches. That takes about 0.3 ms
per agent and heartbeat, and 3 MB with 24 agents, or at most 12 MB if some of their
threads are always in trouble. `leader` without the view does none of this.

## Test options

A test can be started in four ways: `netanvil-cli test`, `netanvil-cli leader`,
`POST /tests` on a leader daemon, and `POST /test/start` on an agent. An option
must not exist in one and be missing or ignored in another, so there is one path:

```text
arguments of `test`       ─┐
arguments of `leader`     ─┴─ TestArgs ─┐
JSON of POST /tests       ──────────────┼─► TestConfig ──► runner, or leader and agents
JSON of POST /test/start  ──────────────┘       │
                                                ▼
                               stored by a leader, without secrets
```

- `TestConfig` is the only description of a test. It is complete: every option is a
  field of it, and what it cannot express does not exist for the command line either.
  The same JSON goes to a leader, to an agent and onto the disk of a leader. In it, a
  field has the name of its option, and durations are text.
- `TestConfig::default()` is the only place for defaults. The arguments take theirs
  from there, and so does JSON for fields that are missing. Only `targets`,
  `duration` and `rate` have to be given.
- `netanvil_types::old_format` reads the tests that releases up to 0.1.36 have stored,
  and those of versions built from source after them. Nothing else knows the old names and
  places. In a stored file, `spec` means the format of the releases, and `config` a later
  one. Files are only written again when a test ends, or to remove a secret.
- `TestArgs` in the CLI is the only definition of arguments that describe a test.
  Both commands include it. What else they have is about where to run the test
  and how to report it. Files are read here, because neither the leader daemon
  nor an agent opens a file that a test names.

Tests enforce what the compiler cannot. They go through all arguments and all
fields, and fail for an argument that changes nothing, and for a field that no
argument reaches and that is not on a short list of exceptions with the reason.
The defaults of the arguments have to be those of the configuration, and the
manual pages have to give the same ones. Limits are constants next to the type that
they are for, and the help is built from them.

**Whoever adds something is told where it belongs.** Where an option, a kind of rate, an
outcome or a counter needs a decision, the code takes its type apart without `..`, or
matches it without `_`, so it does not compile until there is one. For a field of
`TestConfig`, `prepare_on` in the runner asks which part of the program acts on it, and for
an option of a protocol, `assemble_for_protocol` does. `TestConfig::validate` asks what is
allowed. For a field of the result, the report for people and the metrics for Prometheus
ask whether they show it, and for one of what an agent says about a test, `Possible` in
`netanvil_proto` asks what can be in it. A list of all variants of an enum, for example of
the metrics that `--require` knows, comes from the enum itself (`kinds!` in
`netanvil_types`), and tests compare it with the manual pages.

**Options without effect are errors.** An option that does not apply to the
protocol, the rate mode or the connection policy of the test is refused, since
the test would otherwise not be the one that was asked for. Arguments that only some
protocols have are in groups, and `Group::all_of` in the CLI says which groups a protocol
has. What the configuration alone shows is checked by `TestConfig::validate` for everybody.
An explicit default value is accepted, as scripts write them out and it is what
happens anyway.

**Secrets.** The password for Redis comes from a file or the environment, not from
an argument, which other users of the machine could see. A leader daemon keeps
passwords and private keys only in memory: the stored test says `[not stored]` in
their place. If the leader ends while such a test is queued, the test fails
instead of running without its credentials. In memory, they are a `Secret`, which does not
print what it is. `TestConfig::secrets` lists them, and does not compile if a field is
added without a decision.

### Pass or fail

A test has criteria such as `latency-p99 < 200`. They are part of the
configuration, but unlike the constraints of the rate controller they do not
influence the load. They are evaluated once, on the final result without the
warmup: by the CLI for a local test and by the leader, over all nodes, for a
distributed one. The verdict is part of the result. Every test has the additional
criterion that at least one request succeeded.

A target that hangs must not pass for a fast one. So requests without an answer
are failures, whether they timed out, were given up, or were still waiting when
the drain timeout expired. They are also slower than any that was answered. This is
the rule that the rate controller uses, `Outcome::latency_evidence` and `Waited`:
percentiles are about both together, so a criterion can see a higher one than the
report shows. One that lies among the unanswered has no value, and a criterion
without a value is not met.
Requests that the target turned down only matter if more than half of all requests
failed, as no latency limit is met then, and those that the client did not issue
never do.

Requests that were due but never sent all count as failed, because the test did
not show that the target can handle them. Whether they are also slow depends on
whose fault it is:

- *At the in-flight limit*: slow. As many requests as the limit allows had no
  answer, and this one would have waited behind them. Otherwise a target that
  hangs would only fail the few requests that fill the limit.
- *A worker was behind (backpressure), or the generator failed*: not slow. Nothing
  is known about the target.

The verdict has the numbers of each kind and says what can be done, since a limit
that was set too low for a healthy target has the same effect as one that hangs.
A worker that is too busy to process the answers it has got also reaches its
limit. That cannot be told from the requests, but such a test has client signals
in its saturation assessment.

Whether a test ran and whether it passed are different questions. A test that
lost an agent, was stopped, has a thread that did not stop, or lost records of its
event log or control trace is
not the one that was asked for. Its result has an `error`, and it has not passed,
whatever the criteria say. The exit codes of `test` and
`leader` are:

| Code | Meaning |
|---|---|
| 0 | The test ran as configured and met all criteria |
| 1 | The test could not be started or completed. There may be a result, but it is not that of the whole test |
| 2 | The arguments or the configuration are wrong, or need more than the machine allows, in the opinion of the CLI or of every agent that refused it. Nothing was sent |
| 3 | The test was completed, but did not meet all criteria |

Only the result goes to stdout: a report, or with `--output json` one JSON
document. The latter is there in all four cases, with an `error` if there was one.
Everything else goes to stderr.

## Crate structure

```text
netanvil-types          Traits, data types, TestConfig parsing and validation.
netanvil-proto          Messages of leader, agents and API clients; the one form of
                        results, live numbers and metrics for Prometheus.
netanvil-sampling       Distribution sampling.
netanvil-metrics        HDR histogram metrics collector and aggregation.
netanvil-topology       Cores and their kinds, last-level caches, NUMA domains and
                        sockets of this machine; affinity masks and pinning.
                        Facts only, no policy.
netanvil-clock          The clock of the threads that send requests: what time it
                        is, every wait, and how they are started. A test can
                        replace it with a simulated one, for all of them at once.
netanvil-core           Engine, coordinator, timer thread, I/O workers, rate controllers.
netanvil-http           HTTP executor (compio + hyper + rustls), generator, transformers.
netanvil-net            Connection layer shared by TCP, UDP, DNS and Redis. Its
                        connection pool is used by TCP and Redis; HTTP uses
                        its error classification and its rule for reusing
                        connections.
netanvil-tcp            TCP executor with framing strategies.
netanvil-udp            UDP executor with loss tracking.
netanvil-dns            DNS executor with wire-format codec.
netanvil-redis          Redis executor (RESP protocol).
netanvil-events         Per-request Arrow IPC event logging.
netanvil-serve          How network services listen, who may do what there, and how
                        clients get connections to one that is busy. For tests,
                        a way to a service that needs no socket.
netanvil-certs          Certificates: CAs of a cluster and of a leader's users,
                        requests, lifetimes, files, and the settings of TLS.
netanvil-login          Login at a leader: list of users, proofs of identity behind
                        a trait, certificates for a short time.
netanvil-api            Control API of a running test (axum), and a look at what its
                        threads do.
netanvil-distributed    Distributed coordinator (HTTP-based multi-node).
netanvil-plugin         Plugin system core (WASM, Rhai, hybrid generator, limits).
netanvil-plugin-luajit  Lua per-request generator (LuaJIT by default).
netanvil-plugin-lua54   The same with Lua 5.4, in builds without LuaJIT.
netanvil-plugin-v8      V8 JavaScript generator (feature-gated).
netanvil-plugin-python  Python generator (feature-gated).
netanvil-test-servers   Embeddable TCP/UDP/DNS servers and request recorders for testing,
                        and a model of a target that needs no socket.
netanvil-runner         Turns a TestConfig into a running test, and compares it with
                        the machine.
netanvil-agent          Remotely controlled node: runs tests on request. For
                        tests of its protocol, a runner whose tests follow a
                        script and send nothing.
netanvil-dashboard      Live view of a test in the terminal.
netanvil-cli            CLI entry point.
```

Dependencies flow in one direction. What is not in these tables is not allowed,
also as an optional dependency. Dependencies of tests are exempt.

| Crates (`netanvil-`) | May depend on (`netanvil-`) |
|---|---|
| `types`, `topology`, `serve`, `clock` | nothing |
| `sampling`, `metrics`, `events` | `types` |
| `proto` | `types`, `metrics` |
| `certs` | `serve` |
| `login` | `certs`, `serve` |
| `net` | `types`, `sampling`, `clock` |
| `core` | `types`, `metrics`, `topology`, `clock` |
| `http`, `tcp`, `udp`, `dns`, `redis` | `types`, `sampling`, `metrics`, `topology`, `clock`, `net` |
| `plugin` | `types`, `sampling` |
| `plugin-luajit`, `plugin-v8`, `plugin-python` | `types`, `plugin` |
| `plugin-lua54` | `types`, `plugin`, `plugin-luajit` |
| `test-servers` | `types`, `topology`, `clock` |
| `runner` | `types`, `topology`, `core`, `net`, `events`, `http`, `tcp`, `udp`, `dns`, `redis`, `plugin`, `plugin-luajit`, `plugin-lua54`, `plugin-v8`, `plugin-python` |
| `api` | `types`, `topology`, `metrics`, `core`, `proto`, `serve` |
| `agent` | `types`, `metrics`, `core`, `proto`, `serve`, `api`, `runner` |
| `distributed` | `types`, `metrics`, `core`, `proto`, `serve` |
| `dashboard` | `types`, `proto` |
| `cli` | `types`, `proto`, `core`, `serve`, `certs`, `login`, `api`, `runner`, `agent`, `distributed`, `dashboard` |

Async runtimes, channels and what the network needs are only for some crates. The
last row has the libraries that need no such rule. One that is not here may be used
by a single crate: a second one that wants it has to add a row.

| Library | Only for (`netanvil-`) |
|---|---|
| `compio` | `clock`, `core`, `net`, `http`, `tcp`, `udp`, `dns`, `redis`, `test-servers` |
| `tokio` | `serve`, `login`, `api`, `agent`, `distributed`, `cli` |
| `flume` | `clock`, `core`, `http`, `events`, `runner`, `api`, `agent`, `distributed`, `cli`, `test-servers` |
| `axum` | `serve`, `api`, `agent`, `distributed` |
| `hyper` | `http`, `serve`, `login`, `distributed` |
| `hyper-util` | `serve`, `distributed` |
| `http-body-util` | `http`, `login`, `distributed` |
| `h2` | `http` |
| `reqwest` | `distributed` |
| `rustls` | `http`, `serve`, `certs`, `login`, `distributed`, `cli` |
| `x509-parser` | `serve`, `certs` |
| `ring` | `certs`, `login`, `distributed` |
| `time` | `serve`, `certs`, `login` |
| `tokio-rustls` | `serve` |
| `ratatui` | `dashboard` |
| `base64`, `bytes`, `clap`, `futures`, `hdrhistogram`, `hostname`, `http`, `libc`, `memchr`, `mlua`, `rand`, `rand_distr`, `rustls-pemfile`, `serde`, `serde_json`, `slab`, `socket2`, `tempfile`, `thiserror`, `tracing`, `tracing-subscriber`, `url`, `utoipa` | every crate |

Three crates are at the bottom of everything, so these are all the libraries that
they use:

| Crate (`netanvil-`) | All its libraries |
|---|---|
| `types` | `base64`, `bytes`, `hdrhistogram`, `http`, `serde`, `serde_json`, `serde_path_to_error`, `thiserror`, `url`, `utoipa` |
| `topology` | `libc`, `tempfile`, `thiserror` |
| `clock` | `compio`, `flume` |

A test (`crates/netanvil-cli/tests/crates.rs`) reads the list and the tables and
compares them with the `Cargo.toml` files. A new crate or dependency fails it until
it is written down here.

`netanvil-topology` depends on no other crate of the workspace and on no async
runtime. It is the only place that reads the topology or changes the affinity of
a thread. It knows nothing about timers and workers: what runs where is decided in
`netanvil-core` (`placement.rs`). Other crates can test with recorded and made-up
machines by enabling its feature `testing` in their dev-dependencies.

`netanvil-distributed` must not depend on `runner` or on any protocol or plugin
crate: the leader only validates and forwards a test.

## Extension points

Every feature is a trait implementation, a decorator, or a new coordinator
layer:

- New rate control strategy → `impl RateController`
- New protocol → generator + transformer + executor in a new crate, a variant of
  `Protocol` with its facts, and one of `ProtocolConfig`. The compiler points to
  every place that treats protocols differently, and tests to the lists in the
  documentation and to the options that need a decision
- New plugin runtime → `impl RequestGenerator` for every `PluginSpec` in a new crate,
  and a variant of `PluginType` with its facts, which works in the same way
- New scheduling discipline → `impl RequestScheduler`
- Connection behavior → `impl RequestTransformer`
- Profiling / tracing → decorator wrapping `RequestExecutor`
- New transport between leader and agents → `impl NodeClient`
- Another proof of identity at login → `impl Method` for the leader and
  `impl Prover` for the client. It says who somebody is, never what they may do

## Design decisions

| Decision | Choice | Why |
|----------|--------|-----|
| Async runtime | compio | Thread-per-core, io_uring |
| Timer thread model | Dedicated thread that hands out requests up to 1 ms early; workers start them by their own clock | Requests are on time although both sleep in between |
| Hot-path trait bounds | `!Send` (except scheduler) | Matches thread-per-core; `Rc`, not `Arc` |
| Time | A clock per thread (`netanvil-clock`) that tests can simulate, with all threads of a test on one | Tests of timing are exact and take no time, also those of a whole test; a normal build calls the system directly |
| Control plane | Synchronous main-thread loop | A tick at most once a second does not need async |
| Rate controller dispatch | `Box<dyn RateController>` | Runtime-selected; one virtual call per tick costs nothing |
| Metrics pipeline | Snapshot → Aggregate → Summary | Decouples histogram dependency from rate controller trait |
| Metrics merge | Associative + commutative | Same merge works for per-core and per-node aggregation |
| Type erasure boundary | Channel between coordinator and workers | Coordinator does not know worker generic types |
| Backpressure | Bounded channels + atomic drop counters | Detects saturation without adding overhead to the fire path |
| Plugin model | Per-core instances via factory closure | Preserves shared-nothing; plugins are just `RequestGenerator` |
| Distributed communication | HTTP with mTLS, leader polls | Behind the `NodeClient` trait; agents need no connection back to the leader |

## Open questions

1. **HTTP/2 on one connection.** All HTTP/2 requests of a core to one target
   share a connection, so beyond the server's stream limit they queue in the
   client. The wait counts as latency, but nothing says that it happened. When
   the server ends the connection or refuses streams, requests that it did not
   process are sent again (see `netanvil-protocols(7)`).

2. **io_uring completion latency.** Under extreme load, io_uring completion
   processing in I/O workers may delay `recv_async()`, increasing the gap
   between fire event receipt and actual request dispatch.

3. **Clearing histograms.** With 256 workers and a control interval of 1 s, the
   coordinator needs 5 to 11% of a CPU for the snapshots. A third of that or more
   is for clearing them before they go back to the worker: 720 kB each, even if
   only a few counters were used. `hdrhistogram` cannot clear a range.
