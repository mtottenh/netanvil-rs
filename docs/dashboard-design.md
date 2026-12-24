# Design: a live dashboard in the terminal

A proposal for the owner. Nothing of it is built. It is based on commit `03f0d86`, the
branch of pull request #21. It will be replaced by a section in
[architecture.md](architecture.md) before the work is merged.

In short:

- `test` and `leader` get the option `--dashboard`. A new command `watch` shows a test that
  runs on a leader-server. Without them, nothing changes.
- A new crate, `netanvil-dashboard`, has the model, the drawing, the keys and the terminal.
  It knows neither the network nor the engine.
- One thread draws and reads keys. The test never waits for it, and it never waits for the
  terminal.
- With the dashboard, Ctrl-C stops the test and keeps its result.

## The view

The first lines answer the three questions: is the load the one I asked for, does the
target cope, does this client cope. Each has a word (`ok`, `LOW`, `LATE`, `FAILS`, `?`) and a
reason. The verdict on client and target is that of the engine (`SaturationInfo`); the view
has only one rule of its own, `LOW` below 99% of the rate asked for.

There is one sign to learn: `░` is what should not be there. In the rate it is what was asked
for and not done, in the latency it is the time that a request waited in the client. A test
without `░` is a good test. A gap that matters is always at least one cell high. Colour
repeats what the words and signs say.

`test --dashboard` in 80x24, with a client that is too slow. Each column is one interval:

```text
 GET http://shop.example/cart   1 target, 2 cores                       RUNNING
 ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌     2:06 of 3:00, 54 s left
 Load    LOW    18 240 of 20 000 requests/s, 91 %
 Target  ok     p99 is 35 ms, 0.2 % of the requests fail
 Client  LATE   14 % of the requests started more than 1 ms late, up to 412 ms.
                This machine is too slow for the rate: add cores or nodes
── Rate, requests/s   █ done  ░ asked for, not done ───────────────── 2 s old ──
  20k┤███████████████████████████░░░░░░░░░░░░░░░     asked for         20 000
     ┤██████████████████████████████████████████     done              18 240
  10k┤██████████████████████████████████████████     in flight          1 312
     ┤██████████████████████████████████████████     rate: static, not held
── Latency p99, ms    █ service time  ░ late: waited in this client ────────────
  440┤                               ░ ░░░ ░░░ ░       ms     p50   p90   p99
     ┤                              ░░░░░░░░░░░░     response 1.9    44   412
  220┤                           ░░░░░░░░░░░░░░░     service  1.2   8.1    35
     ┤▂▃▂▂▂▂▂▂▃▂▂▂▃▂▂▂▃▂▂▂▂▂▂▃▂░▂▃▂▂▂▂▂▂▃▂▂▂▃▂▂▃     late     0.7    36   377
── Failures: target ── last 3 s ──── total ── this client ── last 3 s ─── total
   rejected                109      4 210   failed here            0          0
   timed out                 0          0   dropped, busy      5 280     38 410
   no connection             0          0   not sent, limit        0          0
   broken                    0          3   not generated          0          0
── Log ──────────────────────────────────────────────────────────── 1 warning ──
 14:02:51 WARN saturation detected: requests started late
 p pause  h hold  s stop  q leave the view                     Tab more  ? help
```

`leader --dashboard` in 160x50, with an adaptive rate. One agent is late, one is lost:

```text
 GET https://shop.example/cart   4 agents, adaptive                                                                                                     RUNNING
 ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌              4:42 of 10:00, 5:18 left
 Load    LOW    11 310 of 12 000 requests/s, 94 %. The limit for p99 holds it back: 184 ms of at most 200 ms
 Target  ok     p99 is 145 ms from the start of a request, 0.4 % of the requests fail
 Client  LATE   agent-2: 22 % of its requests started more than 1 ms late, up to 96 ms. Give it more cores, or add agents
         LOST   agent-4: no answer for 10 s. The others have taken over its share
── Rate, requests/s   █ done  ░ asked for, not done ────────────────────────────────────────────────── Control ─────────────────── numbers 1 s old, every 3 s ──
  16k┤                                                                                                adaptive, between 100 and 50 000 requests/s
     ┤                                                       ▁▃▃  ▁▃▃▃▃▃▃▃▃▃▃▃  ▁▃▃▃▃▃░░░░░░   ░░░░
     ┤                                                    ▂▄▇███▄▇████████████▄▇████████████░░▆████░  limit                    now      of the limit
     ┤                                                ▂▄▆███████████████████████████████████████████► p99 under 200 ms       184 ms  ▕█████████▏   92 %
   8k┤                                          ▁▂▃▅▇███████████████████████████████████████████████  errors under 5 %        0.4 %  ▕▉        ▏    8 %
     ┤                                   ▁▂▃▄▅▆▇████████████████████████████████████████████████████  timeouts under 5 %        0 %  ▕         ▏    0 %
     ┤                       ▁▁▂▂▃▄▄▅▆▆▇████████████████████████████████████████████████████████████► holds the rate back; no increase for another 6 s
     ┤▄▄▄▄▄▄▄▄▄▄▄▅▅▅▅▆▆▆▇▇██████████████████████████████████████████████████████████████████████████  not held by hand
── Latency, ms   █ service time  ░ late: waited in the client ──────────────────────────────────────────────────────────────────────────────────────────────────
  p50    response 22  = service 21  + late 1           p90    response 97  = service 88  + late 9           p99    response 184 = service 145 + late 39
   32┤                                                 120┤                                                 240┤
     ┤                                                    ┤                  ▁              ▁   ▁              ┤
     ┤        ▂▂▁  ▂▂▁▁▃▄▃▂▁▃▃▂  ▁▂▁▁▂▃▄▂▁▂▃▃▁  ▂▂▁▁▂     ┤▁▁▂▄▅▄▃▅▇▇▆▅▄▆▇▆▆███▆▆██▇▅▃▆▇▆▅▆██▇▆▇██▆▃▅▇▇▅▅▇     ┤                                  ░░░░░  ░░░  ░
     ┤▅▄▆██▇▇███████████████████▇█████████████▇██████     ┤███████████████████████████████████████████████     ┤▂▁▃▅▅▄▄▅▇▇▆▅▄▆▆▆▆▇██▆▆▇█▇▅▄▆▇▆▅▆██▇▆▇██▆▄▅▇▇▅▅▇
   16┤███████████████████████████████████████████████   60┤███████████████████████████████████████████████  120┤███████████████████████████████████████████████
     ┤███████████████████████████████████████████████     ┤███████████████████████████████████████████████     ┤███████████████████████████████████████████████
     ┤███████████████████████████████████████████████     ┤███████████████████████████████████████████████     ┤███████████████████████████████████████████████
     ┤███████████████████████████████████████████████     ┤███████████████████████████████████████████████     ┤███████████████████████████████████████████████
── Agents, by trouble ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  agent     address                 state       share    asked for      done             p99, ms   failed
  agent-4   10.0.0.14:9090          LOST            –            –         –       –           –        –   no answer for 10 s: connection timed out
  agent-2   10.0.0.12:9090          LATE         33 %        4 000     3 316    83 %         312    0.4 %   requests started late
  agent-1   10.0.0.11:9090          ok           33 %        4 000     3 998   100 %         151    0.4 %
  agent-3   10.0.0.13:9090          ok           33 %        4 000     3 996   100 %         149    0.5 %
── Failures: target ─────────── last 3 s ───────── total ── the client ───────────── last 3 s ───────── total ──────────────────────────────────────────────────
   rejected                          136            9 377   failed here                        0               0
   timed out                           0               12   dropped, worker busy           2 031           8 114
   no connection                       0                0   not sent, limit in flight          0               0
   broken                              0               41   not generated                      0               0
── Log ────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────── 1 error, 3 warnings ──
 14:01:02 INFO  test started on 4 agents
 14:03:55 INFO  leader rate adjustment 12 900 → 11 094
 14:04:37 INFO  leader rate adjustment 12 900 → 11 094
 14:04:40 INFO  leader rate adjustment 11 094 → 11 705
 14:04:46 WARN  agent-2: target 10.0.0.90 has only 28 000 free ports for this load
 14:04:49 INFO  leader rate adjustment 12 349 → 12 900
 14:04:58 WARN  agent-2: requests started late
 14:05:21 WARN  agent-4: no report: connection timed out
 14:05:31 ERROR agent-4: no answer for 10 s
 14:05:31 INFO  leader rate adjustment 12 900 → 11 094
 14:05:43 INFO  leader rate adjustment 11 705 → 12 000

 p pause  h hold at a rate  s stop  S stop at once  q leave the view, the test goes on                                                            l log  ? help
```

- **Unknown** is `–`, and `?` in the first lines, never 0. Before the first interval is over,
  they say when the first numbers come. The figure for `late` is the difference of two
  percentiles; the share of late requests in the first lines is measured directly.
- **Phases** in the corner: `STARTING`, `WARM-UP`, `RUNNING`, `HELD at 500`, `PAUSED`,
  `STOPPING` (waiting for the last requests, with the time that is left for that).
- **80x24** shows one of failures, agents, control and log more fully; Tab changes between
  them. The first lines always name the agent that is behind.
- **Smaller**: first the log goes, then the failures, then the charts. The first lines and the
  percentiles stay down to 40x8. Below that there is one line.
- **Terminals**: the 16 colours of the user's own palette and no background, for light and
  dark. `NO_COLOR` leaves bold and reverse. Without UTF-8, `#` and `:` replace the blocks.

## The data

One model for all three uses. It has plain fields and no type of another crate:

```text
Snapshot   taken at, elapsed, planned, interval, phase, hold
           asked for, done, in flight           Option where it can be unknown
           response and service time: p50, p90, p99
           failures: per kind, total and in the last interval
           verdict on client and target: word and reasons
           agents[]: name, address, state, share, asked, done, p99, failed, reason
Control    kind, bounds, limits[] (now, allowed, part), which one holds it back, cooldown
History    the last 1,000 snapshots, reduced to what the charts need
```

`crates/netanvil-cli/src/dashboard/convert.rs` is the only place that makes these from
`ProgressUpdate`, `DistributedProgressUpdate`, `ControllerView` and the answers of a leader.
When field names change, only this file does. It also turns zeros that mean "unknown" into
`None`; the live values have several, such as delays and round trip times without requests,
and `Healthy` without data. All text from others goes through `printable` when it enters the
model, so that no part of the drawing can forget it.

In a local test, the controller and the hold are asked for with `ControllerInfo` after each
update, and only if there is a dashboard. A leader knows more about its agents than it
tells: state, verdict and error are in its memory. They become fields of `NodeProgress`. **The
messages between leader and agents stay as they are.**

## Threads

```text
coordinator (or leader) ── try_send(Snapshot) ──► queue, 64 ──┐
all threads ── log lines, try_send ─────────────► queue, 1024 ├─► dashboard thread ◄─► /dev/tty
signal handler ── one byte ─────────────────────► pipe ───────┘         │
commands of the test  ◄── Hold, Release, Stop, StopNow, ControllerInfo ─┘
```

- **Handing over** never waits and takes no lock that the dashboard thread could hold while
  it has no CPU. If a queue is full, the item is lost, and the view says so.
- **The terminal** is opened a second time, non-blocking. That setting does not reach the
  shell or stderr. If the terminal takes nothing, frames are left out, and the next one shows
  the latest state. I tried this with a terminal that nobody reads: no write took longer than
  0.1 ms, and the modes could be restored while output was stuck.
- **CPU**: the thread exists before the test starts. It gives up any priority it has inherited,
  takes nice 19, and is put on the CPU of the coordinator before the first worker starts. If
  there is none, it goes anywhere but to the CPUs of timer and workers. `Hooks` needs one more
  method for that, `on_layout`. It draws when there is something new, at most 4 times a second.
- **The log** goes to the view instead of a terminal; if stderr is a file, it goes there as
  well. Afterwards, all warnings and errors and the last 1,000 other lines are written to
  stderr, followed by the usual report.

How it ends:

| What happens | What the terminal sees |
|---|---|
| End or error of the test | Restored, then log and report. One second of patience if it is stalled |
| Panic in a thread of the test | The message goes to the log, not on the screen. Then like any error |
| Panic while drawing | Restored. The test goes on with today's line |
| SIGTERM | Restored, then the same as today: `test` ends at once, `leader` stops with a result |
| Ctrl-Z | Restored. The whole test stands still, as today. After `fg`, a warning says for how long |
| SIGKILL, or a crash such as in compiled plugin code | Not restored: `reset` helps. Nothing can be done in the process |

## Options and keys

| Use | Command |
|---|---|
| Local, several machines | `--dashboard` for `test` and `leader` |
| From elsewhere | `watch --leader HOST:PORT [--test ID] [--certs DIR]`; without an ID, the running test or the next one |
| `agent`, `leader-server`, a submitted test | Refused. The message names `watch` |

Off by default: scripts, recordings and habits depend on today's output, and a full screen
hides what was there before. Without a terminal, with `TERM=dumb` or in the background, a
message says so, and today's output is used. The view does not need stdout or stderr, so
`--output json > file` works.

| Key | Effect | Asks first |
|---|---|---|
| `p` | Pause: hold at 0. Again: back to what was before, also to an earlier hold | yes |
| `h` | Hold at a rate that is typed in | Enter |
| `r` | Release: the controller goes on | yes |
| `s`, `S` | Stop with a result, after the last requests or at once | yes |
| `q` | Leave the view. The test goes on with today's line | no |
| Tab, `l`, `?`, Ctrl-L | Other panel, log, help, draw again | no |

Each question says what is going to happen: "Go on at 20 000 requests/s? The time of the test
went on meanwhile. y / n". After a pause, an adaptive controller would start again at its
lowest rate, so `p` goes back to the rate before the pause and then releases it.

**Ctrl-C** never asks, because it is what people press in an emergency:

| Ctrl-C | `test --dashboard` | `leader --dashboard` | `watch` |
|---|---|---|---|
| First | Stop, wait for the last requests, result | The same, as today | Leave. The test goes on |
| Second | Stop at once, result | Stop at once, result | |
| Third | End without a result | End without a result | |

This also holds after `q`. Such a result is incomplete and says so; the exit code is 1.

## Watching a leader

`GET /tests/{id}/metrics` gets the missing parts: phase, interval, verdict, agents,
controller, hold, and `may_change`. The leader computes the last one for each client and test
from its own table of permissions. `watch` only offers keys if it is true, which also fits
clients that may change only their own tests. The request is made by `netanvil-distributed`,
with the TLS client that is there.

Polling, once a second over one connection. An answer is about 2 KB with four agents, by
estimate. Either way, each viewer has one connection open. A stream would make the numbers at
most one second younger, and would need more code on both sides: for viewers that read too
slowly, and to begin again after a lost connection. With polling, the next question does that.
If a leader does not answer, the numbers stay, their age grows, and the view says
that the connection is lost. The charts begin when watching begins, and the leader's log is
not shown.

## Crate and libraries

The crate depends on `netanvil-types`, for `printable`, and on two libraries. So the view can be
tested without a running test, and a change of the engine cannot break it.

| Choice | New packages in Cargo.lock | |
|---|---|---|
| **`ratatui-core` 0.1.2** | 10 | Buffer, layout, styles, differences between frames |
| `ratatui` 0.30.2, only with crossterm | 35 | Its input and signals have state of their own, and its output can block |
| `ratatui` 0.30.2 as it comes | 86 | Also two more libraries for terminals |
| Nothing | 0 | Width of characters, layout and differences would be ours |

I propose the first, with `libc` for the terminal modes. The other nine packages are
`compact_str`, `foldhash`, `itertools`, `kasuari`, `lru`, `strum`, `strum_macros`,
`unicode-segmentation` and `unicode-truncate`. `foldhash` has the Zlib licence, all others MIT,
some with Apache-2.0 as a choice. It builds with Rust 1.89. A present cargo turns Cargo.lock
into format 4 when it adds a package, so I will keep it in 3 by hand.

The part for the terminal is then ours, about 300 lines by estimate. It has to be, as nothing
in it may wait. It is for Linux; I cannot test macOS.

## Showing that it does not change the measurement

20,000 requests/s with a release build, in turns: without, with, with a stalled terminal, at
least five runs each. Rate, start delays, service time and CPU time per thread. The differences
have to be within the spread of the runs without it. All numbers go into the report.

As an option for later: the timer thread already counts the requests that it hands out.
Reading that four times a second would cost the workers nothing and make the rate smoother,
but not the latency. I would leave it out at first.

## What I found in the code

1. **Commands change the limit of requests in flight.** The automatic limit follows from the
   rate, 1,024 to 4,096 per core. With a channel for commands it is always 4,096 (`Plan::new`
   in `engine.rs`). A dashboard would change slow tests just by being there. I will tell the
   engine that these commands are no reason to raise it. The question for a hold above the
   planned rate mentions the limit.
2. **Today's line can stop the control of a test.** The coordinator writes it and waits for
   the terminal. A test of 9 s with Ctrl-S after 2 s ended after 20 s, when I pressed Ctrl-Q.
   The result does not mention it.
3. **A result does not say that somebody held the rate**, neither today with the API nor in
   JSON.
4. There is no `priority.rs` on this branch, and the coordinator has no raised priority. The
   design does not depend on it.
5. While a test waits for its last requests, there are no updates. During the warm-up,
   failures are not counted by kind. The view shows both as what they are.
6. The kinds `viewer` and `submitter` exist, but a leader does not let them in yet
   (`access.rs`). Until then, `watch` needs the certificate of an operator.

## Questions

1. **Ctrl-C** in `test --dashboard` stops with a result, unlike `test` without it, which ends
   without one. Is that right? I recommend it.
2. **Names**: `--dashboard`, `watch` and `netanvil-dashboard`, off by default?
3. **CLAUDE.md** needs a line for the new crate, or a test fails. May I add it?
4. **A rate held by hand**: may I add a note to the verdict, such as "the rate was held at 0
   for 45 s"? Both kinds of results have these notes already, so there is no new field. It
   would also appear for holds through the API.
5. **The answer of `/tests/{id}/metrics`** is about to change in the other session. I would add
   my fields to the present format last, and let that session rename them. Or should I wait
   for the new format?
6. **Today's line** (number 2 above): shall I repair it in a separate commit, with the same
   way of handing over? Its text would not change.

## Order of work

Crate with model and view; terminal with the tests on a pseudo-terminal; `test`; the
measurement; `leader`; `watch`. Manual pages, README and this document go along with each. The
review by a separate agent comes before each hand-over.
