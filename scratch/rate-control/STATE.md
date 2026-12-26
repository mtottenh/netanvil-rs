# Inventory of the state of the adaptive rate control

Read from main at 3ac92acd. Only what lives longer than one tick. "Resume" is
`resume_from` after a hold; "command" is `set_max_rps` or `set_min_rps` that moves
the rate (`keep_within_bounds`). Configuration that never changes is left out
(`cooldown`, `limits`, `timing`, `clock`, `test_limit`, `interval`, `id`).

Marked **(!)**: state that is read after the time it belongs to.

## Arbiter (`arbiter.rs`)

| Field | Meaning | Written by | Read by | Ends, or is reset | Hold, command, warm-up |
|---|---|---|---|---|---|
| `rate` | The rate decided last | end of `tick`; `resume_from`; `keep_within_bounds` | everything | never | Resume: the held rate, within the bounds. Command: clamped at once |
| `bounds` | Lowest and highest rate | `set_max_rps`, `set_min_rps` | `tick`, `resume_from` | never | |
| `warmup: Option` | Rate and end of the warm-up | constructor | `tick` (which constraints are evaluated, ceiling) | `None` at the first tick after its end, for good | Its end is a point in time, so it can pass during a hold |
| `ceiling` | Upper limit of growth, rising over half the test | `finish_warmup` (start), `set_max_rps` (end value) | growth in `tick` | never | Not reset by a resume |
| `growth.failure_rate` | The rate that is believed to cause failures | `record_failure` at the first cut of an episode; `record_healthy` clears it when a clearly higher rate is proven | growth (slow near it) | by a proven higher rate | Not reset by a resume |
| `known_good` | Highest proven rate (floor), and the streak that proves one | `observe` in every tick; `discard` in `cut_target`; `restart_streak` | `cut_target` (limits a cut), trace | discarded when a floored cut did not help | Streak restarts at a resume and at a command. The floor itself stays |
| `last_tick`, `ticks` | Time and number of the last tick | `tick`, `resume_from` | `dt`, `pause` | | |
| `last_increase: Option` | When the rate last rose | end of `tick`; a command that raises the rate | constraints, through `EvalContext` | never | Not reset by a resume |
| `history` | Applied rates over time | start of `tick`, `pause`, `resume_from`, a command | `culprit`, `wait_for_command`, `shortfall`, the setpoint | old entries expire | `start_over` at a resume |
| `shortfall` | Clearly fewer answers than were due, for two windows | start of `tick` | ends the wait after a command | by windows that keep up | Reset at a resume that follows more than one interval without a tick |
| `held: Option` | The rate applied during a hold | `pause` | `keep_within_bounds`, `resume_from` | taken by `resume_from` | The hold is also stored in `ControlLoop` (`HoldState`) |
| `latency` | Last measured p99 | `tick`, if measured | `delay()`, and so every wait | never | Not reset by a resume |
| `cooldown_until` | No growth before | `start_backoff` (only later) | growth | by time | Now at a resume |
| `backoff: Option<Backoff>` | What the last lowering of the rate left behind, see below **(!)** | `start_backoff` (a cut); `wait_for_command` (a command, the end of a hold) | `may_cut`, `awaits_command`, `cut_target`, `tick` | replaced by the next cut or command; `None` only at a resume | A command replaces it and keeps the later start of each wait |
| `descent: Option` | Target of a cut that the limit of decrease spreads over ticks | a cut in `tick` | `tick` | at its target; at a command below its target; at a resume | A command above its target keeps it |
| `cut_severity[slot]` | Severity of each constraint at the last cut **(!)** | `start_backoff` (all); `may_cut` when a violation shrinks (one slot, also when no episode is open) | `may_cut` (is it shrinking?) | zero at the end of an episode and at a resume | |
| `episode: Option` | Start of a run of violations, from its first cut | `start_backoff` | `tick` | the first window with answers and without a violation | `None` at a resume |
| `recovery: Option` | Average length of an episode | end of an episode | `start_backoff` (learned cooldown) | never | Not reset by a resume |
| `stalled_since: Option` | First window without answers while requests are due | `tick` | stall cut after the patience | any window with an answer | `None` at a resume |
| `answered` | A request has completed at least once | `tick` | `stall_patience` | never | |
| `culprit: Option` | The rate before the present violation began | `tick`, when a violation begins | `start_backoff`, for the failure rate | the first window without a violation | `None` at a resume |
| `binding`, `backoff_count` | Who decided last; number of cuts | `tick`, `start_backoff` | state, trace | | |

### `Backoff`

| Field | Meaning | Belongs to | Read |
|---|---|---|---|
| `waiting_since[slot]` | Start of the wait of each constraint: the cut, a shrinking violation, each tick of a descent, or the last clearly higher rate before a command | the wait | `is_waiting` |
| `waiting_until[slot]` | Fixed end of the wait. `None`: it follows the present p99, so a wait that was over can begin again | the wait | `is_waiting` |
| `peak[slot]` **(!)** | Highest momentary severity while waiting | the episode | after the wait: an extreme violation below 0.8 of it counts as shrinking. Read by the next episode too: open fault B |
| `level: Option` | How bad it was at the cut. `None`: a command whose first window has not ended | the wait | counts `worse` |
| `worse[slot]` | Windows in a row at least twice as bad as `level` | the wait | a cut ahead of the feedback, while waiting |
| `escalated` | After a cut: it came before the wait of the last one was over. After a command: a limit was exceeded in its first window | the wait | forbids a cut ahead; after a command it also decides whether the wait follows the latency |
| `floored` **(!)** | The known-good floor limited this cut | the episode | the next cut below the floor discards the floor, also in a later episode. Proven by the second opposing review (`review/fault-b-and-floor-with-tests.patch`): after a floor that held, one bad window gives it up |
| `commanded` | No constraint asked for it | the wait | `awaits_command`, `see_command` |

Combinations that the types allow and the code never makes: `commanded` with
`floored`; a cut with `level: None`. Twelve flags and options of the arbiter
(`warmup`, `held`, `backoff`, `descent`, `episode`, `culprit`, `stalled_since`,
`recovery`, and in `Backoff` `level`, `escalated`, `floored`, `commanded`) allow
(1 + 16) x 2^7 = 2,176 combinations.

## Setpoint (`setpoint.rs`)

| Field | Meaning | Written by | Ends, or is reset | Hold, command, lost signal |
|---|---|---|---|---|
| `mode` | `Tuned`, `Approach`, `Testing`, `Returning` | see the diagram of the document | `Tuned` is final | Lost signal, command wait (`disregard`), resume, `set_target`: `abort_test` (Testing to Approach, Returning to Tuned). `set_gains`: `Tuned` directly |
| `gains: Option` | Set exactly in `Tuned` and `Returning`, by the order of the code | `finish_tuning`, `set_target`, `set_gains` | never | |
| `measured: Option` | Gains that were measured, to follow a new target | `finish_tuning` | `None` by `set_gains` | |
| `target` | | `set_target` | | |
| `attempts` | Interrupted step tests | `run_test` | never, also not for a new target | |
| `last_error`, `q_applied`, `proposal` | Memory of the PID law | `pid`, `settle` | `reset_history`: end of tuning, an interrupted test, lost signal, `disregard`, both commands | Resume: reset |
| `smoother` | | `evaluate` | lost signal, `disregard`, `set_target`, end of an overshoot | Resume: reset |
| `last_severity`, `last_value` | Last reading | `evaluate` | never | |
| `applied`, `bound` | What the arbiter decided | `decided` | `applied` is `None` at a pause | |
| `attainment` | Whether the target was reached, for the note at the end | `evaluate`, `decided` | `interrupt` at a pause and a lost signal; new at `set_target` | |
| `now` | Time of the last evaluation | `evaluate` | | `settle` after a command uses it, although time has passed |
| `source` | The metric: evidence of failures, whether the signal is present, direction | `read`, `rate_was_cut`, `pause`, `restart` | by its own rules (`metric.rs`, `evidence.rs`, `presence.rs`) | |

### `Approach`

| Field | Meaning | Used in | Ends, or is reset |
|---|---|---|---|
| `delay` | Measured delay of the metric, zero until an overshoot showed it | all modes | never; kept by `set_target` |
| `lowest`, `first_rate` | Where the approach began | written in every mode, read by the step test | `set_target` |
| `flat_until` | No step test below this rate | `Approach` | `set_target` |
| `too_high`, `overshoots` | The rate that went past the target; how often | `Approach` | `too_high` when a clearly higher rate is fine; both at `set_target` |
| `moved` | When the rate last changed | `Approach` | `set_target` |
| `crossed` | When the metric went past the target | written in every mode | `abort_test`; when it is below the target and no overshoot is open |
| `overshoot: Option` **(!)** | A metric far past the target: cut, wait (`wait` x 1.5, at most 600 s), cut again until it falls to 0.9 of its peak | `Approach` only, but `violated` reads it in every mode | by `recover` (only in `Approach`), by `abort_test`. Not by `set_gains`, which leaves it in `Tuned` for good |
| `goal: Option` | The rate to go to before looking again | `Approach` | `abort_test`, `recover`, `approach` |
| `grow_to: Option` | How far it may grow until the next value | `Approach` | `abort_test`, each evaluation |

## Threshold (`threshold.rs`)

| Field | Meaning | Ends, or is reset |
|---|---|---|
| `limit` | `Known`, or `Pending` while a baseline is learned | `Pending` to `Known` once; `set_threshold` |
| `violated_since: Option` | Start of the present violation, for the patience | below the limit, lost signal, resume, `set_threshold` |
| `last_severity`, `last_momentary` | Last reading; a very bad window counts at once only after another bad one | never. Not at a resume or a lost signal; I found no effect of that |
| `smoother`, `source` | As for the setpoint | lost signal, resume |

## Helpers

Each keeps what its name says and has unit tests: `history.rs` (rates over
time), `shortfall.rs` (answers against requests that were due), `evidence.rs`
(how many requests a fraction rests on, and what is old news), `presence.rs`
(whether a signal is there), `wrong_way.rs` (a signal that moves away from its
goal), `attainment.rs` (the note at the end), `smoothing.rs`, `floor.rs`,
`growth.rs`, `ceiling.rs`, `autotune.rs` (`StepTest` with the stages `Baseline`,
`Stepping`, `Response`). I found no state there that outlives its use.
