# Simulated clients with sessions

**Status:** design for decision, based on `main` at `49d4756`. Nothing of it is built. *Measured*
figures come from a prototype outside the repository, *simulated* ones from small models. A second
design, made without sight of this one, came to the same clock, queue and first language. It
differs mainly in decisions 2 and 6.

A **session** is one visit: it arrives, takes steps that depend on each other, pauses in between,
and leaves. Sessions start on schedule, whatever the server does. Each later step is due when the
step before was complete, plus the pause. The main figure is the **wait per session**, its
duration without the pauses: a stall of the server hits a far larger share of the sessions than of
the requests. A prototype held 100,000 active sessions in Lua, and later steps started as
punctually as the first ones. With the visit of section 4 in Lua, one worker is on time up to
about 8,000 requests per second, or 6,000 if each visit opens its own connection, and 2,000 with
TLS. With own connections, ports also limit an agent to about 25,000 visits at once for each
address of the target, or fewer with some servers.

## Decisions for you

| | Question | My recommendation |
|---|---|---|
| 1 | What sets the rate? | A new option, `--session-rate`. `--rps` is refused: it always means requests |
| 2 | Does each session have its own connections? | Yes, by default, as this is what a server sees. The price: an agent has ports for about 25,000 visits at once per address of the target (section 5), and a worker sends a quarter to a half less, with TLS three quarters (section 8). The second design keeps the shared pool. I would build both in stage 2, so the default stays |
| 3 | May a test last up to 30 s longer, so that sessions can finish? | Yes, and the time is an option ([k6](https://grafana.com/docs/k6/latest/using-k6/scenarios/concepts/graceful-stop/) does the same). Otherwise long sessions are missing in the figures (section 1) |
| 4 | How are slow and distant clients made? | By a model of the link in the tool, one for each client. The kernel can do more, but needs root (section 6) |
| 5 | Refuse adaptive control? | At first, yes: *simulated*, it drove the server to 1.7 times the right rate (section 2) |
| 6 | Do users get a closed loop, "N users at once"? | Not at first: while the server stalls, nobody new arrives. I need it only in the tests. The second design offers it, with a warning in every report |
| 7 | Is Lua fast enough? One worker is on time up to about 8,000 requests per second, 6,000 with own connections and 2,000 with TLS (section 8) | For stage 2, yes. It can get faster, but I cannot promise your 20,000. A fixed visit in Rust reached 20,000, 12,000 and 4,000. The file of stage 4 would run in Rust, too (not measured), so it should come earlier if you need more soon. Requests without sessions keep their speed |

## 1. What is on schedule, and what is a delay

**Each session has a clock, and a request is due at the time that it shows.** It starts at the
time for which the timer thread scheduled the session. When a response is complete, or the request
failed, it shows that time. `think(t)` in the script adds t. For clients that poll, `every(t)`
sets it to t after the time at which the step before was *due*: overdue polls follow each other,
and each shows its delay, as scheduled requests do today.

Response time counts from the due time, as today, so a busy worker, a slow script or a wait for a
connection count. After a `think`, the time of the server is only in the request that waited for
it. **Duration = wait + pauses**, from the scheduled start. The wait is all time in which a
request was due or under way. The report shows both. (Literature calls such a load "partly open":
Schroeder, Wierman and Harchol-Balter, NSDI 2006.)

*Simulated:* 100 sessions per second for 60 s, 20 steps, no pauses. The server needs 50 ms, with
one stop of 2 s.

| | Every step on schedule | **Only starts on schedule** | Closed loop |
|---|---|---|---|
| Sessions started in the stall | 200 | **200** | 10 |
| Requests over 100 ms; p99 | 3.3 %; 1.45 s | **0.2 %; 50 ms** | 0.1 %; 50 ms |
| Late sessions; p99 of the wait, usually 1 s | 4.8 %; 24.5 s | **4.8 %; 2.97 s** | 1.7 %; 2.97 s |

- With every step on schedule, a client asks for page 2 before page 1 is there, and one stall is
  counted up to 20 times. In the closed loop (a fixed number of users) nobody new arrives in the
  stall.
- In the recommended model, a stall hits each client only once, unless it uses `every`. So few
  requests show it, but the share of the sessions is 20 times as high. In a long test no
  percentile shows a short stall. So the report also says how many sessions waited at the same
  moment: *simulated*, in 10 minutes with the visits of section 7, about 30 at most, and 430 with
  a stall of 2 s.

**Warm-up and end.** A *request* belongs to the part of the test in which it was due, as today. A
*session* belongs to the part in which its start was scheduled. After `--duration` no session
starts. Active ones go on, with their pauses, as there would be a burst otherwise that no user
makes. After 30 s (`--session-drain-timeout`) they are cut off. Requests due in this time are left
out of the figures, as the load falls. (With `--max-sessions` they count. The rate of sessions is
then measured until the next start would have been due, as with `--max-requests` today, that of
requests until the last session ends.) After a stop by hand, or at a limit on errors or bytes, no
further step starts. Requests under way are treated as today: the first stop waits for them, a
second one does not. The report warns if the warm-up, or half a level of `--steps`, was shorter
than the p90 of the durations: the load had not settled then.

**Sessions without an end** are no failures, but they do not vanish from the percentiles either. A
session counts as longer than all others if it was cut off, if it gave up because an answer never
came, or if there was no place for it (section 2). The tool cannot know whether the server was too
slow then or the limit too low, so it assumes the worse, as criteria do with requests today.
Unlike today, the percentiles below rise, too. A percentile that falls among them is shown as `>
41 s`, the least that it can be, and a limit on it is not met. One exception: who was cut off in a
pause was not waiting, and counts with the *wait* so far. Sessions that gave up after an error
response are left out, as failed requests are, and have their own line. So are starts dropped
because the worker was behind. If more than half gave up, no limit is met.

**A step that fails** ends the session, as nobody buys without a login. It counts as "gave up at"
this step. A request can say `on_failure = "continue"` or `retry = 2`; each attempt is a request
of its step. The report shows how many sessions got to each step, and so a changed mix.

## 2. Options, limits and controllers

| Option | With sessions |
|---|---|
| `--session-rate` | New. Sessions that start per second, by all agents together. Also the unit of `--steps` and hold; at 0, active sessions go on. The control API gets a field of its own and refuses `rps` |
| `--rps`, `--max-requests` | Refused, as the script decides how many requests a session sends. The message names the option to use |
| `--max-sessions` | New. As exact in a cluster as `--max-requests` today: a start asks the `SendPermit`, step 4 does not |
| `--max-active-sessions` | New, for each agent. By default the least of what memory, open files, ports and a file of users allow, at most 100,000. Printed at the start. A larger value is refused before the test |
| Criteria | `rps` stays completed requests per second. New are `session-rate`, `session-wait-pN`, `session-duration-pN`, counts such as `finished-sessions`, and for a step `step.buy.latency-p99` or `step.buy.error-rate` |
| Prometheus | `netanvil_target_session_rate` replaces `netanvil_target_rps`; `netanvil_request_rate` stays; a label for steps |

**A session is refused at the door, not inside.** Only a start is dropped for reasons of the tool:
because there is no place (too many active sessions, or no free user or port on this worker), or
because the worker is behind. The report calls them "not started" and names the cause. While there
is no place, the test is a closed loop, and the report says so. A step is never dropped, not even
the first. At the in-flight limit (4,096 for each worker by default) it waits for its turn, up to
the request timeout, and this time counts.

**Controllers.** I ran today's controllers in their simulator, with sessions of 35 s between the
rate and the server (a limit of 50 ms on the p99, 10 minutes, the worst of 5 runs). The rate rose
to 1.74 times the right one, and the p99 to 13 times its limit; with plain requests to 1.04 and
1.5 times. A control interval of 12 s instead of 3 s helped (1.22 times), but took 8 minutes to
get near the right rate. Until stage 4 finds a better way, adaptive control is refused.

## 3. The engine

The timer thread stays as it is: one slot starts one session. The worker gets a heap of due steps
and handles finished responses, due steps and new starts in one order, the oldest first. A session
that pauses holds no task and no in-flight place. Two other ways lost: later steps through the
timer thread cost two messages each, and a full channel would drop some. A task per session needs
more memory in pauses, and wakes up late.

**One mechanism for sessions and Rust functions** (branch `claude/balter-api-design`): the start
by the timer thread, the ledger of sessions (started, finished, gave up, cut off, lost, active),
the recorder of steps (`transaction("login", …)` there) and the parts of the test. Only the
waiting differs: a function waits in a task of its own, a scripted session in the heap. Heap and
ledger go into `netanvil-core`, coroutines into the Lua crate, cookies and connections into
`netanvil-http`; no new crate is needed.

Names of steps are fixed before the test, at most 32. Each has two histograms with 2 significant
digits, 26 KB each in a worker. With all 32, a report of an agent grows by 30 to 330 KB. Totals
stay as they are. Everything merges by adding, on workers and on agents. So do active and waiting
sessions: the workers count them at the same moments, and the leader will note how much later an
agent has started.

## 4. How users describe a session

The same visit three times: log in, look at 1 to 5 pages, and 60 % buy something. I ran the Lua
and the Rhai text with a stand-in for the session, and parsed the file.

**Lua, one coroutine per session** (first). A script that defines `session` instead of `generate`
gets sessions:

```lua
steps = { "login", "browse", "buy" }
function session(s)
    local r = s:post("login", "/login", { form = { user = s.user.name, password = s.user.password } })
    local auth = { Authorization = "Bearer " .. r:json().token }
    for page = 1, s:random(1, 5) do
        s:think { median = 3, p95 = 12 }
        s:get("browse", "/products?page=" .. page, { headers = auth })
    end
    if s:random() < 0.6 then
        s:think(5)
        s:post("buy", "/orders", { headers = auth, json = { product = 17 } })
    end
end
```

**A file with steps** (second)

```toml
[[step]]
name = "login"
post = "/login"
form = { user = "{user.name}", password = "{user.password}" }
save = { token = "json:/token" }
[[step]]
name = "browse"
repeat = "uniform:1,5"
think = { median = "3s", p95 = "12s" }
get = "/products?page={n}"
headers = { Authorization = "Bearer {token}" }
[[step]]
name = "buy"
chance = 0.6
think = "5s"
post = "/orders"
headers = { Authorization = "Bearer {token}" }
json = { product = 17 }
```

**A state per session, handed to a function** (for Rhai and WASM; here Rhai)

```rust
fn steps() { ["login", "browse", "buy"] }
fn next(s, r) {
    let token = if s.state.at == "login" { r.json.token } else { s.state.token };
    let auth = #{ Authorization: "Bearer " + token };
    switch s.state.at {
        "start" => post("login", "/login", #{ form: s.user, state: #{ at: "login" } }),
        "login" => page(auth, #{ at: "browse", token: token, page: 1, pages: s.random(1, 5) }),
        "browse" if s.state.page < s.state.pages => { s.state.page += 1; page(auth, s.state) }
        "browse" if s.random() < 0.6 => post("buy", "/orders",
            #{ think: 5, headers: auth, json: #{ product: 17 }, state: #{ at: "end" } }),
        _ => ()
    }
}
fn page(auth, state) {
    let think = #{ median: 3, p95: 12 };
    get("browse", "/products?page=" + state.page, #{ think: think, headers: auth, state: state })
}
```

| | Lua | File | State |
|---|---|---|---|
| Reads like the visit | Yes | While it is a plain list | No |
| Checked before the test | Names of steps | Everything | Names of steps |
| Who may submit it to a leader | `operator`, as every plugin | `submitter`, too | `operator` |
| Memory per session, *measured* | 11 KB (6 KB with a simpler script) | Less than 1 KB, with a visit in Rust | – |

**Lua first**, as it can say everything, and is the hardest to do well. JavaScript has functions
that can wait, so it could follow, but I could not try it. The open points of the brief:

- *Pauses of the collector* grow with the coroutines in one Lua state: about 1 ms with 1,000, 100
  to 120 ms with 100,000. So a worker has many states, of about 500 sessions each, and collects in
  gaps.
- *Limits* of time and memory hold in coroutines, in LuaJIT and Lua 5.4: 12 kinds of broken
  scripts were stopped, and the 45 sessions next to them went on. `--plugin-memory` has to count
  all states of a worker.
- `think` only moves the clock: the code after it runs early, so that the next request is ready
  when it is due.

**The file stops** at a list of steps with pause, chance, repetition, saved and inserted values
and what to do on failure, and at several such lists with shares. No conditions, calculations or
nesting. For more, the tool writes the Lua script that does the same, and the user goes on there.
It needs the library `toml` (MIT or Apache-2.0), which wasmtime brings in already, and nothing
else here needs a new one.

## 5. State, identity and connections

| Topic | Decision |
|---|---|
| Identity | Sequence × all workers + index of the worker: unique in a cluster, and the value of `session_id` |
| Randomness | A stream per session, from the seed and its number. Without `--seed` the tool picks one and prints it, so every test can be repeated, and agents differ |
| Users from a file | Worker *i* of *n* has the rows *i*, *i + n*, … A session takes one at its start and gives it back at its end, so no user is active twice (an option allows it). Without a free one, the session is not started. So the file needs more rows than active sessions: *simulated*, 1,200 for 800 on 64 workers |
| A lost agent | Without a lease it starts no steps, so it has stopped before the leader gives it up. If it cannot be reached again by the end, only its last report is known. Either way, the sessions that were active are counted as lost, and left out of the percentiles. One request timeout later, the other agents get its users |
| Secrets | A value of that file is an object that prints as `[hidden]`, and that a request can use. Only `reveal()` gives its text. Results and the event log name the session and the row. The users, the file with steps and the script are hidden from everybody who may only look at a test, the names of steps are not. An agent gets only its own rows. A leader-server does not store them, like private keys today: after a restart, the test has to be submitted again |
| Cookies | A small jar of our own per session, on by default: domain, path, `Secure`, expiry (RFC 6265). `cookie_store` needs three maps for each. Of two `Set-Cookie` headers, Lua and Rhai get only the last today; sessions get both |
| Targets | Sessions take several `--url` in turns and stay with theirs. Paths such as `/login` belong to it |
| Protocols | HTTP first. The engine knows nothing of it, so Redis and TCP can follow. UDP and DNS are refused |
| Addresses | Last stage: a range per agent, one address per session. The connection layer can already bind to one |

**Connections** (`--session-connections`) are `own`, opened by the session and closed when it
leaves (one with HTTP/2), or `shared`, the pool of today. Visitors bring connections and
handshakes, and a shared pool hides both, so `own` should be the default. `--connection-policy`
works inside the session, and `--max-connections` is refused.

- *Memory:* 39 KB per connection with a request under way (*measured* without TLS), so 4 GB for
  100,000.
- *TLS:* clients share no tickets, so each makes a full handshake: 0.9 ms of the tool's CPU time
  today, and 0.4 ms if it offers X25519 first, as from stage 2 on (*measured*; section 8).
- *Ports:* 28,232 for each pair of a source address and an address of the target. If the kernel
  picks them, each rests for 60 s after use, so only 297 visits of 35 s can start per second. And
  once half of them are in use, each search stops the worker for about 1 ms. **So the tool picks
  them itself** (`bind` with `SO_REUSEADDR`). It can then use its resting ports again if the
  server has TCP timestamps, as Linux does; the first connection shows that. Otherwise about 270
  such visits can start per second. As other programs cannot use these ports, a tenth stays free,
  which leaves about 25,000 visits at once (calculated). *Measured* on one worker: 540 visits per
  second, 18,900 at once, no errors, 1 % of the requests over 1 ms late. More takes targets,
  agents, source addresses (stage 4), or the shared pool.

## 6. Fast, slow and distant clients

A script lists kinds of clients, such as `clients = { mobile = { share = 25, rtt = "150ms", down =
"1.6M", up = "750k" }, … }`, also with `jitter`. A session finds its kind in `s.client`.

| Way | Right | Wrong | Needs |
|---|---|---|---|
| Delay each request | Rough times | Handshakes, transfer. [Lighthouse](https://github.com/GoogleChrome/lighthouse/blob/main/docs/throttling.md): "isn't highly accurate" | Nothing |
| **Model of the link in the tool** | Round trips (connection, TLS, requests), slow start, bandwidth per client, a slow reader | Loss. The server's TCP sees a near neighbour | Own connections |
| `netem`, `htb` in the kernel | All on the wire, also the server's TCP | Clients of a kind share its bandwidth. The added time is not known per request. With eBPF and `fq` there is a delay per connection, but only for what the tool sends | Root |

I recommend the **model in the tool**: everybody can use it, and the report can show what it adds.
Its rule, below TLS: a round trip to connect and for each write after a read, one window of data
per round trip, and the bandwidth. *Measured* against really delayed packets (6 links of 30 to 600
ms, responses of 1 to 300 KB): 81 of 90 times are within 4 %. The other 9, all with 100 KB or
more, are up to a round trip too short (14 to 50 %). **The weak point** is the server's TCP: its
slow start, congestion control and repeated packets are not tested. The report says so.

## 7. What the report looks like (simulated with these rules)

```text
Sessions                    50.0 per second set, 50.0 started
  Started                   6000
    Finished                5810  (96.8 %)   4.59 requests each
    Gave up                  160  ( 2.7 %)   3.86 requests each; at login 24, browse 45, buy 91
    Cut off                   30  ( 0.5 %)   still active 30 s after the end, the oldest for 69 s
  Not started                  0
  Active at once             798 on average (expected: 50.0 x 15.8 s = 791), 824 at most
  Waiting at once           14.6 on average, 29 at most
  Wait, without pauses      p50  187ms   p90  537ms   p99  1.74s
    gave up after an error  p50  173ms   p90  444ms   longest 1.10s
  Duration, with pauses     p50  14.2s   p90  28.6s   p99  50.4s

Requests                    229.1 per second, one at a time per client
  Step        sessions   requests         failed      p50      p99
  login           6000       6000     24 (0.4 %)     38ms    161ms
  browse          5973      17913     53 (0.3 %)     22ms     89ms
  buy             3561       3581     88 (2.5 %)    139ms    2.09s
  all                       27494    165 (0.6 %)     28ms    708ms
  2046 of them come from sessions of the warm-up; 1934 more, due after the end, are left out.
```

The kinds of failures of each step follow below. JSON has the service time as well. With `--steps`
there is a table by rate, from the second half of each level, when the new load has built up:

```text
  Rate     active   requests/s   gave up   p95 of login   browse      buy
  20/s        321           93     0.0 %           81ms     80ms    316ms
  40/s        637          182     0.0 %           80ms     80ms    315ms
  60/s        968          277     0.0 %           81ms     79ms    615ms
  80/s       1740          367    40.7 %           80ms     80ms  > 10.0s
```

This server takes 60 visits per second, about 970 users at once. Then `buy` breaks first: most of
these requests get no answer in 10 s. Kinds of clients get a table, too: sessions, wait, the part
of it that the link added, duration.

## 8. What the prototype showed

A virtual machine with 4 CPUs of 2.1 GHz, disturbed by others on the same host, with the server on
one or two of them. TLS only where it says so. All figures are from the time when all sessions are
active.

**100,000 active sessions, two workers, shared pool.** Medians of all workers and runs:

| Load, requests per second | First steps: delay p50; p99 | Later steps: p50; p99 | Memory |
|---|---|---|---|
| **Lua, visit of section 4**, 11,500 (5 runs) | 67 µs; 1.14 ms | 42 µs; 0.98 ms | 1,140 MiB |
| Lua, simpler script without JSON, 20,000 (17 runs) | 38 µs; 0.87 ms | 27 µs; 0.81 ms | 650 MiB |
| A visit in Rust, 20,000 (6 runs) | 9 µs; 0.31 ms | 7 µs; 0.29 ms | 120 MiB |
| Plain requests, 20,000 (2 runs) | 3 µs; 0.19 ms | | 45 MiB |

- **Later steps are as punctual as the first ones** of the same test.
- In 5 of the 17 runs with the simpler script, the p99 of a worker was over 3 ms, once 203 ms. Of
  8 stops of more than 40 ms that I looked into, one of them in Rust, the host explains 4. The
  others are open.

**The limit is CPU time.** Many sessions cost little of it: at the same rate, the p99 of the first
steps was 0.74 ms with 50,000 sessions on a worker (in the two quieter runs), and 0.60 ms with
2,100. The table shows how many requests started more than 1 ms late, on one worker: the median of
the runs, and in how many of them it was more than 5 %. Up to one in five of them I call on time.
Pauses were a tenth of those in section 4, so few sessions were active (2,900 at 8,000 requests
per second). TLS is with X25519 first. Plain requests at 20,000: < 1 % (0/5).

| Requests per second | 2,000 | 4,000 | 6,000 | 8,000 | 12,000 | 16,000 | 20,000 |
|---|---|---|---|---|---|---|---|
| **Lua, visit of section 4** | | | < 1 % (0/5) | < 1 % (1/15) | 2 % (4/10) | 76 % (5/5) | |
| – own connections | | < 1 % (2/10) | 1 % (1/8) | 35 % (5/5) | | | |
| – and with TLS | 2 % (1/10) | 90 % (10/10) | | | | | |
| **A visit in Rust** | | | | | < 1 % (0/5) | < 1 % (0/5) | 1 % (2/15) |
| – own connections | | | | 1 % (1/5) | 1 % (0/5) | 69 % (5/5) | |
| – and with TLS | | < 1 % (1/10) | 41 % (4/5) | 100 % (10/10) | | | |
| Today's Lua script | | | | | < 1 % (0/5) | 3 % (0/5) | 19 % (4/5) |

- Where only some runs were bad, the machine was slower: a call of the script took 1.2 to 2.3
  times as long.
- A call of the script takes about 21 µs, only 2 to 3 of them in Lua alone. The rest are many
  small things between Lua and Rust, and cold caches. So there is room, but I have not tried how
  much.
- **The allocator of the C library** (glibc) stopped a worker for 240 ms to tidy up its "fast
  bins", in 3 of 3 runs of a small benchmark, and for 3 ms at most without them. So sessions
  switch them off, as all other tests here did.
- None of 113 million requests, from 23 million sessions, had a wrong token.
- **Without sessions the speed is the same:** 62,700 requests per second against 62,400 before the
  change, ten pairs in turns. A difference of less than 10 % would not show.
- With a stall of 2 s, all sessions started: 1,693 active at most, 1,271 at the end (calculated:
  1,670 and 1,270).

**Found in today's code.** Whoever works on these files can cure it, or I do:

- `HttpExecutor` empties its cache of 1,024 parsed URLs at once. With many different URLs this
  stops a worker for 1.4 ms every 1,024 requests; the p99 of delays is 1.1 instead of 0.3 ms.
- With `https`, the tool offers the key exchange P-384 first, and browsers X25519. So a server
  with OpenSSL 3.0 needs 3.4 instead of 1.1 ms of CPU time per connection, and looks slower than
  it is.
- Many new connections make response times look longer: with 400 per second to one target, the p50
  is 8.9 ms, and 6.4 ms if the tool picks the ports itself (section 5).

## 9. Stages and proof

As in the brief, but cookies and own connections come in stage 2, with the choice of ports and
X25519 first, and kinds of clients in stage 3. In stage 2, leader and agents refuse sessions with
a reason. Stage 3 changes the messages, so we have to agree on a protocol number.

Stage 2 brings proofs 1 to 7 of the brief: 2 also as a closed loop, 3 within 5 %, 4 with drops,
errors and both kinds of stop, 5 against the first steps of the same test. Stage 3 adds a lost
agent, and the link against delayed packets.

**Not tested so far:** a real network (with firewalls or NAT), IPv6, HTTP/2, cookies, users from a
file, agents, JavaScript, more than 19,000 own connections or 100,000 sessions, more cores, and
inside the engine the model of the link (and its cost), a closed loop and Lua 5.4.
