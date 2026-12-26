# The case for leaving the rate control as it is

## Verdicts

- **Part 1 (`Reaction`): do not.** Fault B is three lines on main today, with a test; fault A is untouched. By the owner's rule ("if the difference is small, leave it") that decides it.
- **Part 2 (setpoint fields into `Mode`): do not as described.** Dropping the fields when `Approach` is left changes 37 scenario controllers and fails a test. C3, its only fault, is one line on main.
- **Recorder: do it, but only in test code**, with random-input controllers reported separately. The case against it is weak.

## Arguments, strongest first

1. **Fault B today is three lines (ran).** In wt2 I added `backoff.peak.fill(0.0)` where the episode already ends (arbiter.rs:574), and a 20-line test in `tests/control_policies.rs`, which already tests the rules with chosen signals (32 tests, under 0.1 s). On main the test fails: the first cut comes after 33 s instead of 3 s. With the fix it passes, as do the library tests and all seven suites. The proposal writes the same reset in `forget_the_episode()`. The hard part is the same in both: with the fix, a setpoint (kp 0.05) under a 5 s hang every 120 s falls from 744–747 to 664–670 rps (ran before and after).

2. **Part 2 cannot keep both of its promises (ran).** I cleared `crossed`, `overshoot`, `goal` and `grow_to` in `start_test`, which is what "leaving a mode drops them" means for `Approach` → `Testing`. 48 controllers decide differently (37 in 8 scenario tests, mean rate up to +92%), and `queue_control::autotuning_ends_on_queues_at_any_operating_point` fails. `goal` alone: 18. `crossed` alone: 33. The other two: 0. An interrupted step test goes on with both. Moving `gains` removes nothing reachable: `gains.is_some()` matched `Tuned`/`Returning` in every recorded evaluation (instrumented).

3. **C3 is one line (ran).** With `self.abort_test();` in `set_gains` (setpoint.rs:1021) the state no longer arises, and the run with the command during the overshoot learns the failure rate (472 instead of 991 rps). That gauge is the only measured harm: both runs cut once, from 490 and 505 rps. The trigger is `set_gains` during the few windows of an overshoot.

4. **The prototype states lifetimes in a comment, not in types (read).** `Slot` holds `since`/`until` (wait) beside `peak`/`worse` (episode). `forget_the_episode()` resets four fields by hand, and never runs while `LIFETIMES_AS_TODAY` is true. C1 proves this version. The step that gives types a lifetime changes behaviour, so it cannot be proved identical.

5. **No past fault would have been impossible (read the commits).** The five of 24 December are discoveries about targets after a command: old requests in the next window, a wait that followed the latency, a queue that gets slower, a collapse, refusals counted as progress. Each changed the rule. The fifth is in shortfall.rs only.

6. **`may_cut` can be unit-tested on main (ran).** A test module in arbiter.rs (87 lines, no other change): three rules pass, and the fault-B test fails until the fix. Removing any rule of `may_cut` already fails 2 to 26 existing tests (summaries, read).

7. **"167, 270, 588 controllers" overstates (read the summaries).** 165, 268 and 559 of them belong to `any_valid_config`, which feeds random metrics. Scenario controllers: 2, 2 and 29. The first two variants change the same two (−21.5% and −0.8%).

8. **The recording is thin for commands (ran 3 of 18 planned mutants).** Two of three deliberate slips in reaction.rs (`Seen::Well` without a level; a command never allows a cut ahead) changed one random-input controller each: no scenario controller, no failing test, none of the six unit tests.

9. **Collision (blame, ran).** Of the 245 lines of arbiter.rs that part 1 rewrites, 113 date from 24 December, and `tick` changed in 9 of the last 13 arbiter commits. Pending branches: not checked.

**What survives.** C1: I recorded the prototype again (0 of 2,419 differ) and added the leader's tests (netanvil-distributed, 8 controllers, 1,547 decisions): identical. `Cause`/`Seen` read better than `commanded`, `level: Option` and an `escalated` with two meanings. The recorder sees what the tests miss: removing `see_command` changes 47 controllers and no test fails (read). Its weak points: it sits in `build_rate_controller`, though the core tests build controllers at five places, and it wraps a trait that gained two defaulted methods in two days (`warnings`, `pause`); a wrapper swallows the next silently. A test-side wrapper: not tried.

## Claims checked

- **C1 holds.** Ran the compare script, a new recording and the leader's tests; read both versions line by line.
- **C2 holds in part.** All three outlive the episode and no test notices (read; ran a unit test for `peak`). Only `peak` has an effect outside random input.
- **C3 holds** (ran both scratch tests). "For good" means until a hold, a lost signal, a lowering command or a new target.
- **C4 holds in part.** Four of the five commits are in that state. The command now lists 43 commits, not 34: the history became deeper while I worked. The nine older ones, among them `05d69871` "Rework adaptive rate control" of 22 December: not checked.
- **C5 holds in part.** A: no difference. B: the numbers hold (read); "a statement in the types" does not hold for the prototype.
- **C6 holds** (counted: 868 → 719, 324, `tick` 276 → 258). The hour: could not check.
- **C7 holds**, and it matters: see argument 2.

Patches and logs: `/tmp/claude-0/s/133433316522/scratchpad/attack/`. wt2 is restored.
