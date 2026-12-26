# My view of the rate control code, written before reading any commit message

Written 26 Dec, on main at 3ac92acd, after reading every non-test line of
controller/*.rs, control_loop.rs, the Constraint and RateController traits, the
simulation harness (tests/control_sim) and "Rate control" in docs/architecture.md.
Not yet read: git history, saturation.rs, the coordinators, allocation.rs, pace.rs.

## What looks right

- Arbiter + constraints + small helpers is a sound outline. floor, growth, ceiling,
  history, shortfall, evidence, presence, attainment, wrong_way, smoothing are small,
  do one thing, have unit tests, and their state mostly ends by itself (time-based or
  self-resetting).
- The explicit types that exist carry their weight: RateRequest, Reading, Unknown,
  Limit (Known | Pending), setpoint Mode, StepTest::Stage.
- Time-based rules instead of tick counts; injected clock.

## Where I expect the structure to cause faults

1. Arbiter backoff. One `Option<Backoff>` is created by two different events (a cut,
   a command), means different things in each (`escalated`, `level`), and is never
   ended: only replaced by the next cut or command, or dropped by `resume_from`.
   The state that belongs to it lives outside with other lifetimes: `cut_severity`
   (reset at episode end), `episode`, `culprit`, `descent`, `cooldown_until`,
   `stalled_since`. Fault B (peak outlives the episode) is the visible case; by
   reading, `floored`, `escalated`, `level` and `worse` outlive it the same way.
2. `tick` is one function of about 24 ordered steps. Decisions made during
   composition have side effects (`may_cut` restarts waits and rewrites
   `cut_severity`; `cut_target` can discard the floor even if that cut does not win).
   Several orderings are load-bearing (shortfall before latency update; level read
   before see_command; disregard after evaluate but before settle).
3. No unit tests in arbiter.rs, setpoint.rs, threshold.rs: a rule in the arbiter can
   only be reached through a closed-loop simulation.
4. Setpoint: `Mode` is explicit, but what belongs to `Mode::Approach` is a struct of
   eight Options beside the enum, and `gains: Option` duplicates the mode. By reading:
   `set_gains` during an overshoot leaves (Tuned, overshoot = Some), which reports
   `violated` for the rest of the test. To be proven by test.
5. The same decision in two places: "cut, wait for the effect, cut again only if it
   does not recede" exists in the arbiter (may_cut: RECOVERING 0.8, peak, wait_again)
   and again in the setpoint's approach (Overshoot: FALLEN 0.9, peak, next_cut,
   wait x 1.5). Notifications on Constraint (settle, decided, disregard, on_pause,
   on_resume, observe_warmup) are partly legitimate (settle = external reset feedback
   for the PID) and partly a sign of this split (disregard; settle used by the
   overshoot to learn that the arbiter did cut).

## Where I expect the problem itself to be hard

- metric.rs / evidence.rs: what a percentile means when requests got no answer, and
  how many requests prove that failures are over. Statistics with few samples; the
  special cases belong there.
- autotune.rs StepTest: an identification experiment on a noisy plant.
- Recovery of a setpoint after a hang (fault A): a PI loop without memory of the
  operating point comes back at integral speed. A control-design question, not a
  structural one, unless the structure prevents the fix.

## Predictions to check against the history

- Most of the 43 commits are "wrong or missing input" and "missing case"; a visible
  minority add a field to Backoff or a reset to resume_from/pause.
- Backoff's fields were added one at a time by separate fixes.
- Few fixes in the small helper modules after their introduction.
- Preliminary recommendation (to be tested, and dropped if the two open faults are
  not clearly easier): refactor the arbiter's backoff/episode state and tick into
  explicit states and stages, with unit tests; make setpoint's Approach state part of
  Mode; leave metric/evidence/autotune/threshold. No redesign.
