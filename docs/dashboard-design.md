# Design: a live dashboard in the terminal

A proposal for the owner. Nothing of it is built. It replaces the first proposal, which had
one view and no levels. It is based on commit `2813c07`. A section in
[architecture.md](architecture.md) will replace it before the work is merged. The drawings are
output of a prototype with made-up tests, which uses the library proposed here.

In short:

- **One key from the cluster to the cause, one more to its log.** The first screen lists what
  is wrong, worst first. Enter opens the agent or thread that has the trouble, `l` its log, Esc
  goes back.
- **Three levels with the same screens:** test, agent, thread. A test on one machine starts at
  that machine.
- `test` and `leader` get the option `--dashboard`. A new command, `watch`, shows a test that
  runs on a leader-server. Without them, the output stays as it is.
- One thread draws and reads keys. The test never waits for it, nor it for the terminal.
- Agents tell the leader more than today, but only while somebody looks: see question 4.

## From the cluster to the cause

Here, one of 96 workers is in trouble. The test still does 99.85% of its rate, and p99 shows that
something is late, but not where. The view judges every thread, so it can say:

```text
 checkout-soak                                  RUNNING  4:12 of 10:00  1 s old
 ━━━━━━━━━━━━━━━━━━━━━━▄▄▄▄▄▄▄▄▄▄▄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄
  1 Overview   2 Agents   3 Latency   4 Failures   5 Control   6 Log 8!
 Load     ok     99,850 of 100,000 requests/s
 Target   ok     p99 is 39 ms from the start of a request, 0.02% fail
 Client   LATE   lg-07 › worker 3: waits 45% of the time for CPU 5
 Agents   11/12  ■■■■■■!■■■■■  1 late
─ Rate/s  █ done ░ not done ───────────  ─ p99, ms  █ target ░ late here ───────
 120k ┤▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁     80 ┤                               ░
      ┤████████████████████████████████        ┤   ░  ░    ░  ░  ░  ░░ ░░    ░ ░
  60k ┤████████████████████████████████     40 ┤░╌░░░░░░░░░░░░░░░░╌░░░░░░░░░░░░░
      ┤████████████████████████████████        ┤████████████████████████████████
      ┤████████████████████████████████        ┤████████████████████████████████
─ Problems 1 ─────────────────────────────────────────────────────────── since ─
▶  LATE   lg-07 › worker 3  waits 45% of the time for CPU 5                2:51
─ Agents 12 ────────── rate/s── done── late─ p99, ms─ failed─ threads───────────
  lg-07      LATE       8,250  99.0%    11%      316   0.02% ▄▅▅!▅▅▄▄          ┃
  lg-01      ok         8,332   100%  0.02%       39   0.02% ▄▄▅▅▅▄▅▅          ┃
  lg-02      ok         8,328   100%  0.02%       41   0.02% ▄▄▄▄▅▄▅▅          ┃
  lg-03      ok         8,327   100%  0.02%       38   0.02% ▅▄▅▄▄▄▄▅          ┃
  lg-04      ok         8,327   100%  0.03%       39   0.02% ▄▅▄▅▄▄▄▄          │
  lg-05      ok         8,330   100%  0.02%       40   0.02% ▄▅▅▅▅▄▄▄          │
  lg-06      ok         8,327   100%  0.01%       39   0.02% ▅▄▅▄▄▄▅▄          │
 ↑↓ choose  Enter open  l log  p pause  s stop  h hold  ? help  q leave
```

Enter opens the problem. This page says what is wrong, why, and what to do about it:

```text
 checkout-soak › lg-07 › worker 3               RUNNING  4:12 of 10:00  1 s old
 ━━━━━━━━━━━━━━━━━━━━━━▄▄▄▄▄▄▄▄▄▄▄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄
  1 Overview   6 Log 7!
  LATE   Waits 45% of the time for CPU 5, since 2:51
         It was ready to run but had to wait for CPU 5, 45% of the time. Other
         programs use CPU 5. Keep them off it, or give the test other CPUs with
         --cpu-layout.
─ Last interval ──────────── on CPU 5 ─  ─ Its time  █ works ░ waits ───────────
 works              51%  ▆▆▆▆▆▆▆          100% ┤░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
 waits for its CPU  45%  ░░░░░░                ┤░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
 free              3.4%  ·                 50% ┤████████████████████████████████
 others: programs 47%, interrupts 0.98%        ┤████████████████████████████████
─ Compared with the other 7 workers ─── this one  the others ───────────────────
 requests/s                                  973       1,039  94% of that
 started more than 1 ms late                 97%       0.02%  far more
 p99 from when it was due, ms                423          40  11 times as much
 p99 from its start, ms                       45          40
 waited for the timer, ms                      0           0
 waited for this worker, ms                  187        0.01  far more
 waited for others in it, ms                 1.7        0.02  89 times as much
 in flight                                    13          14
─ Log ───────────────────────────────────────────────────────────── l opens it ─
   4:06 WARN  backpressure: requests being dropped worker=3 total_dropped=11981
 Esc back  l log  [ ] next  p pause  s stop  h hold  ? help  q leave
```

`l` shows the log of this worker. Screen 6 of the whole test has the logs of all agents and of
the leader, here after a search:

```text
 checkout-soak                                  RUNNING  4:12 of 10:00  1 s old
 ━━━━━━━━━━━━━━━━━━━━━━▄▄▄▄▄▄▄▄▄▄▄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄
  1 Overview   2 Agents   3 Latency   4 Failures   5 Control   6 Log 8!
─ Log of the test   info and above   with "lg-07" ─────────── 18 of 3155 lines ─
   0:01 INFO  lg-07               preparing a test for a leader
   0:01 INFO  lg-07     timer     timer thread starting num_workers=8
   0:01 INFO  lg-07     8 threads io worker starting core_id=0 ×8
   0:01 WARN  lg-07               not allowed to raise the priority of the wor…
   2:51 WARN  lg-07     worker 3   LATE  waits 52% of the time for CPU 5
   2:51 WARN  lg-07     timer     backpressure: requests being dropped worker=…
   3:06 WARN  lg-07     timer     backpressure: requests being dropped worker=…
   3:21 WARN  lg-07     timer     backpressure: requests being dropped worker=…
   3:36 WARN  lg-07     timer     backpressure: requests being dropped worker=…
   3:51 WARN  lg-07     timer     backpressure: requests being dropped worker=…
   4:06 WARN  lg-07     timer     backpressure: requests being dropped worker=…





─ 3:51 WARN  lg-07 › worker 3 ─────────────────── Enter opens lg-07 › worker 3 ─
  backpressure: requests being dropped worker=3 total_dropped=9333

 ↑↓ choose  Enter open  Esc back  / search  e w i d level  ? help  q leave
```

The first screen in 160x50, with four agents in trouble:

```text
 checkout-soak                                                                                                                  RUNNING  3:48 of 10:00  1 s old
 ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄
  1 Overview   2 Agents   3 Latency   4 Failures   5 Control   6 Log 58!
 Load     LOW    177,099 of 180,000 requests/s, 98%
 Target   FAILS  lg-18: 31% of its requests: no connection
 Client   LOST   lg-11: no answer for 24 s  (+2 more)
 Agents   20/24  ■■■■!■■■■■!■■■■■■!■■!■■■  1 lost, 1 stuck, 1 fails, 1 late

─ Rate/s  █ done ░ not done ──────────────────────── last 0:57 ─  ─ Problems 4 ───────────────────────────────────────────────────────────────────────── since ─
 200k ┤╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌  ▶  LOST   lg-11             no answer for 24 s                                           3:35
      ┤█████████████████████████████████████████████████████████     STUCK  lg-21 › worker 5  has not reported for 78 s                                    2:30
      ┤█████████████████████████████████████████████████████████     FAILS  lg-18             31% of its requests: no connection                           1:36
      ┤█████████████████████████████████████████████████████████     LATE   lg-05             8 of 8 workers have no time left                             0:01
      ┤█████████████████████████████████████████████████████████           It has stopped sending by itself, as every agent does without its leader. The
 100k ┤█████████████████████████████████████████████████████████           others take over its share if they can. Look at the machine and its network; what
      ┤█████████████████████████████████████████████████████████           is shown here is what it said last.
      ┤█████████████████████████████████████████████████████████
      ┤█████████████████████████████████████████████████████████  ─ Agents 24 ────────── rate/s── done── late─ p99, ms─ failed─ threads─ why, or trend──────────
      ┤█████████████████████████████████████████████████████████    lg-11      LOST           –      –      –        –       – ········ no answer for 24 s     ┃
─ p99, ms  █ target ░ late here ──────────────────── last 0:57 ─    lg-21      STUCK      6,839    87%  0.02%       40   0.03% ▄▅▄▄▄!▄▄ worker 5 has not repor…┃
  240 ┤                                                             lg-18      FAILS      7,825   100%  0.02%       40     31% ▄▄▄▄▄▄▄▄ 31% of its requests: n…┃
      ┤   ░ ░       ░       ░         ░             ░      ░        lg-05      LATE       6,006    77%    97%      367   0.03% !!!!!!!! 8 of 8 workers have no…┃
      ┤░░░░ ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    lg-01      ok         7,820   100%  0.02%       40   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    lg-02      ok         7,825   100%  0.02%       40   0.03% ▅▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    lg-03      ok         7,819   100%  0.02%       40   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
  120 ┤░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    lg-04      ok         7,820   100%  0.02%       42   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    lg-06      ok         7,821   100%  0.02%       41   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    lg-07      ok         7,820   100%  0.02%       41   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤█████████████████████████████████████████████████████████    lg-08      ok         7,814   100% <0.01%       41   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤█████████████████████████████████████████████████████████    lg-09      ok         7,822   100%  0.01%       42   0.03% ▄▅▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
─ Failures and drops/s ───────────────────────────── last 0:57 ─    lg-10      ok         7,820   100%  0.02%       40   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
   6k ┤                                                             lg-12      ok         7,824   100%  0.02%       40   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤▂▂▂▁   ▁ ▂     ▃  ▁ ▂▂  ▁▁   ▁▁  ▁▁  ▁▃▁  ▁█▅▆▇▇█▇▆▅▆▇█▆▆    lg-13      ok         7,824   100%  0.02%       39   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤█████▇██▇█▇▇██▇███████▇▇██▇████▇███▇▇███▇▅███████████████    lg-14      ok         7,824   100%  0.02%       41   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤█████████████████████████████████████████████████████████    lg-15      ok         7,822   100%  0.02%       40   0.03% ▄▄▄▅▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤█████████████████████████████████████████████████████████    lg-16      ok         7,824   100%  0.02%       40   0.03% ▄▄▅▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
   3k ┤█████████████████████████████████████████████████████████    lg-17      ok         7,821   100%  0.02%       40   0.03% ▄▄▄▄▄▄▅▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤█████████████████████████████████████████████████████████    lg-19      ok         7,823   100%  0.02%       40   0.03% ▄▄▄▄▄▄▄▅ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤█████████████████████████████████████████████████████████    lg-20      ok         7,822   100%  0.03%       41   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤█████████████████████████████████████████████████████████    lg-22      ok         7,822   100%  0.02%       40   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄┃
      ┤█████████████████████████████████████████████████████████    lg-23      ok         7,825   100%  0.03%       41   0.03% ▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄│
─ Log ───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────── l opens it ─
   3:30 WARN  2 agents  timer     backpressure: requests being dropped worker=0 total_dropped=39134 ×4
   3:31 WARN  leader              no report from the agent, trying again node=lg-11 error="connection timed out"
   3:35 ERROR lg-11                LOST  no answer for 11 s
   3:35 ERROR leader              no answer for 11 s: connection timed out node=lg-11
   3:35 INFO  leader              the others take over the share of lg-11
   3:36 WARN  lg-21               saturation detected client_signals=[UnresponsiveWorker] worker=5
   3:45 WARN  2 agents  timer     backpressure: requests being dropped worker=0 total_dropped=42303 ×4
 ↑↓ choose  Enter open  l log  p pause  s stop  h hold  b its beginning  Space look back  o order  z zoom out  ? help  q leave
```

| Screen | Test | Agent, or the only machine | Thread |
|---|---|---|---|
| 1 Overview | Load, target, client; problems; charts; agents | The same, with its threads | Cause and advice; how it spends its time; compared with the other workers |
| 2 Agents, Threads | All, to sort and to filter | All | |
| 3 Latency | p50, p90, p99 from when requests were due and from their start; where they waited | The same | |
| 4 Failures | Each kind: how many, over time, which agents see it | The same, for this agent | |
| 5 Control | Rate, limits, which one holds it back | Only in a local test | |
| 6 Log | Leader and all agents | This agent | This thread |

- `░` is what should not be there: in the rate, what was asked for and not done; in the
  latency, time that requests waited in the client. A test without `░` is a good test.
- The squares are the agents, always in the same places. The column `threads` has a cell for
  each worker: the height says how busy it is, `!` means trouble. Colour only repeats this.
- At the top are the phase (`STARTING`, `WARM-UP`, `RUNNING`, `HELD at 500/s`, `PAUSED`,
  `STOPPING`), the time and the age of the numbers. The line below is the whole test: `━` fine, `▄`
  trouble, `┄` still to come.
- Space makes the view stand still, ← and → go through the past on all screens, and `b` goes to
  when the chosen problem began.
- `–` is unknown, never 0. The first lines say `?` until the first interval is over.
- With less room, the charts go first, then the least important columns; below 40x8 there is one
  line. The view uses the user's own 16 colours and no background, for light and dark. `NO_COLOR`
  leaves bold and reverse. Without UTF-8, `#` and `:` replace the blocks.

## What counts as a problem

| Word | When | What it says |
|---|---|---|
| `LOST` | An agent has not answered for longer than its lease | Since when, and the last error |
| `STUCK` | A worker has not reported | For how long |
| `FAILS` | More than 5% of the requests fail | The kind, and so whether it is the target; how many agents see it |
| `SLOW` | p99 from the start over 5 s, no answers, or too many requests in flight | Which of them |
| `LATE` | More than 10% of the requests start over 1 ms late, or a busy worker drops more than 1% | Why, see below |
| `LOW` | Less than 99% of the rate asked for | Listed only if nothing above explains it |

These are the limits of today's verdict (`saturation.rs`), now also applied to each agent and
thread. Only `LOW` is new. The lines Load, Target and Client show the worst of their kind.

**Why a thread is late** can be seen from outside, at no cost for it. Linux counts how long each
thread ran, and how long it was ready but waited for a CPU (`/proc/self/task/ID/schedstat`). For
each CPU, it counts the time for interrupts and for the hypervisor (`/proc/stat`).

1. The thread waits for its CPU more than 5% of the time. Something else uses it: programs,
   interrupts or the hypervisor, whichever takes most.
2. It works more than 95% of the time. It has no time left.
3. Neither, but requests wait for each other in the worker. Most likely, a plugin is slow.
4. Otherwise, the view says that the reason is not known.

I tried the first one with a small real test on two workers. While another program computed on the
CPU of one of them, that worker waited 16% of the time, and 0% before and after. The result of
that test says `Healthy`.

**One cause, one line.** The same trouble in most workers of an agent is one problem of the
agent. In most agents, it is one of the test: "13% rejected, seen by 12 of 12 agents" points at
the target, "31% no connection" at one of 24 agents points at that agent. A problem is over after
three intervals without it. Its beginning and end are also lines in the log.

## The data

One model serves all three uses. What can be unknown is an `Option`.

```text
Snapshot    time, phase, planned, interval, hold        one for each control interval
  figures     asked, done, late, in flight; p50, p90, p99 from due time and from start;
              failures by kind; delays                  the same for test, agent, thread
  control     kind, bounds, limits, which one holds the rate back
  agents      name, address, state, figures, notes about its machine
    threads     CPU, figures, works, waits, who else uses its CPU, cause of its trouble
Log line    time, level, agent, thread, text
History     1,000 intervals for test and agents, 100 for threads, 5,000 lines
```

The types are in `netanvil-proto`, in a file of their own, because a leader sends them to `watch`.
That file is also the only place that makes them from `Counts`, `MetricsSummary`, `SaturationInfo`
and `ControllerView`, so a change of field names ends there. It turns zeros that mean "unknown"
into `None`. Text from others goes through `printable` when it enters the model, so that no part of
the view can forget it.

**Threads.** The coordinator gets a snapshot of each worker, merges them and forgets which was
whose. With the dashboard, it keeps a few sums for each; the p99 of a worker costs it 5.5 µs. The
other session changes the same place, so this goes into a file of its own. The counters of the
kernel take 0.12 ms for 64 threads. The dashboard's thread reads them, on an agent the one that
answers the leader.

**Logs** go to the view instead of the terminal, with the name of the thread. Search looks at all
parts of a line: every word must occur, `!word` must not. Lines that come at the same time and
differ only in their numbers take one row, so the start of 96 workers does not hide the rest.

**Between leader and agents.** The leader asks for a report at least every 3 s. The question gets
an optional field, "with details, and lines after number N", and the answer two, threads and lines.
They are used with `leader --dashboard`, and on a leader-server while somebody watches. By
estimate, a report grows by 2.3 KB with 8 workers and by 16 KB with 64, plus at most 64 KB of new
lines.

**For `watch`**, the leader gets a new route, `live`, next to `/tests/{id}/metrics`, which stays as
it is. It needs the permission `ReadTests`. The answer has what is new since the last one: the
figures of the test and all agents, all threads of the agent in view, and the troubled ones of the
others. It also says whether this client may change this test, so that `watch` offers no key that
would be refused. A leader does not let the new kinds `viewer` and `submitter` in yet
(`access.rs`); until then, it takes the certificate of an operator.

`watch` asks once a second over one connection, with the TLS client in `netanvil-distributed`. A
stream would make the numbers at most one second younger, and would need more code on both sides,
for slow viewers and lost connections. With polling, the next question does that.

**Always on**, also if nobody looks, are two things in memory: an agent keeps its last 1,000 log
lines, at most 1 MB, and a leader-server the figures of the running test, by estimate 3.6 MB with 24
agents. Without them, whoever starts to watch because something went wrong would not see how it
began.

## Threads and the terminal

```text
coordinator (or leader) ── try_send(Snapshot) ──► queue, 64 ──┐
all threads ── log lines, try_send ─────────────► queue, 1024 ├─► dashboard thread ◄─► /dev/tty
signal handler ── one byte ─────────────────────► pipe ───────┘         │
commands of the test  ◄── Hold, Release, Stop, StopNow, ControllerInfo ─┘
```

- **Handing over** never waits and takes no lock that the dashboard's thread could hold while
  it has no CPU. If a queue is full, the item is lost, and the view says so.
- **The terminal** is opened a second time, non-blocking, which does not reach the shell or
  stderr. If it takes nothing, frames are left out, and the next one shows the latest state. With
  a terminal that nobody reads, no write took longer than 0.1 ms.
- **CPU.** The thread exists before the test starts. It gives up any priority it has inherited,
  takes nice 19, and goes to the CPU of the coordinator before the first worker starts, or to any
  other than those of timer and workers (`Hooks` gets a method `on_layout`). It draws when there is
  something new, at most 4 times a second.
- **Afterwards**, warnings, errors and the last 1,000 other lines are written to stderr, followed
  by the usual report. If stderr is a file, all lines go there at once.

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

Off by default: scripts, recordings and habits depend on today's output, and a full screen hides
what was there before. Without a terminal, with `TERM=dumb` or in the background, a message says
so, and today's output is used. The view needs neither stdout nor stderr, so
`--output json > file` works.

| Key | Effect | Asks first |
|---|---|---|
| ↑ ↓ PgUp PgDn, Enter, Esc | Choose, open, one step back. Esc never leaves the view | |
| `1` to `6`, Tab, `[` `]` | Another screen; the agent or thread before or after | |
| `l`, `/`, `o` | Its log, search, another order | |
| `e` `w` `i` `d`, `f` | In the log: least level, unfold repeated lines | |
| Space, ← →, `b`, `z` | Stand still, look back, to where the problem began, charts of the whole test | |
| `p` | Pause: hold at 0. Again: back to what was before, also to an earlier hold | yes |
| `h` | Hold at a rate that is typed in | Enter |
| `r` | Release: the controller goes on | yes |
| `s`, `S` | Stop with a result, after the last requests or at once | yes |
| `q` | Leave the view. The test goes on with today's line | |
| `?`, Ctrl-L | Help, draw again | |

Each question says what is going to happen, and that it is for the whole test, also on the page
of an agent. After a pause, an adaptive controller would start again at its lowest rate, so `p`
goes back to the rate before the pause and then releases it. The mouse is left to the terminal,
so that text can still be selected.

Today, a channel for commands raises the automatic limit of requests in flight to 4,096 per core,
whatever the rate (`Plan::new` in `engine.rs`). A dashboard would change slow tests just by being
there, so I will tell the engine that this channel is no reason to.

**Ctrl-C** never asks, because it is what people press in an emergency:

| Ctrl-C | `test --dashboard` | `leader --dashboard` | `watch` |
|---|---|---|---|
| First | Stop, wait for the last requests, result | The same, as today | Leave. The test goes on |
| Second | Stop at once, result | Stop at once, result | |
| Third | End without a result | End without a result | |

This also holds after `q`. Such a result is incomplete and says so; the exit code is 1.

## Crate and libraries

`netanvil-dashboard` has the screens, the rules that join problems, the keys and the terminal. It
depends on `netanvil-types`, `netanvil-proto`, `libc` and `ratatui`, not on the engine or the
network, so every screen can be tested with made-up data.

| Choice | New packages in Cargo.lock | |
|---|---|---|
| **`ratatui` 0.30.2 without default features** | 19 | With tables, scroll bars and frames, without input and output |
| `ratatui-core` 0.1.2 | 10 | The first proposal. The widgets would be ours |
| `ratatui` 0.30.2 with crossterm | 35 | See below |
| `ratatui` 0.30.2 as it comes | 86 | Also two more libraries for terminals |

All 19 have the MIT licence, some with Apache-2.0 as a choice, except `foldhash` (Zlib). The
prototype builds with Rust 1.89, and Cargo.lock stays in format 3.

Input and output would be ours, about 300 lines by estimate, because nothing in them may wait.
crossterm 0.29 can block when it writes. When the terminal had gone and SIGHUP was ignored, as with
`nohup`, a call that may take 100 ms did not return within 5 s and kept a CPU busy. This part is
for Linux; I cannot test macOS.

## Showing that it does not change the measurement

20,000 requests/s with a release build, in turns: without, with, with a stalled terminal, at least
five runs each. Rate, start delays, service time and CPU time of each thread. The differences have
to be within the spread of the runs without it. The same for an agent with and without somebody
who looks. All numbers go into the report.

An option for later: the timer thread already counts what it hands out. Reading that four times a
second would cost the workers nothing and make the rate smoother, but not the latency.

## Questions

The first three hold up the start. The next two have to be settled before the second use.

1. **Ctrl-C** in `test --dashboard` stops with a result, unlike `test` without it, which ends
   without one. Is that right? I recommend it.
2. **Names**: `--dashboard`, `watch` and `netanvil-dashboard`, off by default?
3. **CLAUDE.md** needs a line for the new crate, or a test fails. May I add it?
4. **Messages between leader and agents** get three optional fields. An older release would ignore
   them, so by the rule in `cluster.rs` they need no new `PROTOCOL_VERSION`. It is still 9, also
   with the certificates. Shall I leave it, or take 11 and leave 10 for the other session?
5. **Logs of agents** can be read today only on their machines. With this, everybody who may read
   tests sees them, also what a plugin prints, which can be something that the target answered.
   Is that right, or shall I leave out the lines of plugins? And may agents keep their last 1,000
   lines, and a leader-server the figures of the running test, also when nobody looks?
6. **A rate held by hand** is not mentioned in results today, neither with the API nor in JSON.
   May I add a note to the verdict, such as "the rate was held at 0 for 45 s"? Both kinds of
   results have such notes already, so there is no new field.
7. **Today's line can stop the control of a test**: the coordinator writes it and waits for the
   terminal. A test of 9 s with Ctrl-S after 2 s ended after 20 s, when I pressed Ctrl-Q, and the
   result does not mention it. Shall I repair it in a separate commit, with the same way of handing
   over? Its text would not change.

## Order of work

1. Crate with model, rules and screens; terminal with the tests on a pseudo-terminal; `test` with
   its threads and log; the measurement.
2. `leader`, with details and logs of the agents.
3. `watch`, with the new route, permissions and history.

Manual pages, README, architecture.md and this document go along with each. After each, a
separate agent that does not know my reasons tries to prove the work wrong.
