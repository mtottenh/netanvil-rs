# Attack 2 on R: verdicts

**K1. R is wrong: the three-line fix is not the whole fix. RAN.**
`Backoff.floored` outlives its episode as `peak` did. Tests `a_floor_that_held_is_not_given_up_for_one_bad_window_five_minutes_later` and `..._18_s_later` (default floor settings), on main plus R's three lines: the floor (800) stops the third cut of a violation and holds, the episode ends, and later ONE bad window (load 130, limit 100) discards the floor and cuts to 720. Got `(720, Some(576))`, expected `(800, Some(800))` and `(800, Some(760))`. `cut_target` takes the stale flag for "already waited at the floor, and the violation persists" (its own comment), although the floor had held.

With one more line (`backoff.floored = false` where the episode ends) both pass and all five suites stay green (152 tests, RAN). No existing test, and neither of R's two, notices the difference.

READ: the prototype's `forget_the_episode` (reaction.rs:338) resets `peak`, `worse`, `ahead` and `floored`. R's item 3 names one of the four. The list kept by hand failed inside the recommendation itself.

Limits: the rate must still be at the floor. With the default floor window (60 s) that is about 30 s after the episode; minutes later need a longer `floor.window` (900 s in the test). `worse`, `escalated`, `level`: READ only. They count only during a wait, but a wait after a cut follows the present p99, so it can begin again in a later episode when latency rises; a stale `escalated` would then refuse the cut ahead. Not built.

**K2. R holds. READ.** Nothing there is impossible with the prototype's types. Nearest: 20668936 wrote a command as a fake cut (`level: EXTREME_SEVERITY, escalated: true`), and 8fd36157 undid it two hours later. `Cause::Command` has no level to fake, but a wrong arm in `allows_a_cut_ahead` stays possible. "Easier", not "impossible".

**K3. Against R, in part.** READ: six commits in three days touched the fields of `Backoff`. RAN: the next fix there, R's own, is incomplete in today's encoding (K1). That refactoring is cheaper now than later is an assumption; I did not re-verify that the prototype decides identically.

**K4. Not unit tests. READ; they pass (lib `controller::`, 66 ok, RAN).** `after_a_cut` builds a whole `Arbiter` (11 config fields), calls private `may_cut` and `start_backoff` in the order of `tick`, asserts the private `episode`, and passes `now` by hand while the clock stands still. They bypass `cut_target`, so cannot see `floored`.

**K5. By the owner's own test.** Today: name every field at every exit; `resume_from` drops the whole `Backoff`, the end of an episode goes field by field, and R's list misses `floored`. Proposal: one function behind one flag (`LIFETIMES_AS_TODAY`; READ, not run). The difference is no longer small. Fault A: no difference, R holds. Items 1 and 2: no objection.

**Consequence.** Item 3 must at least become "end everything that belongs to the episode", with a test for each field. Whether the floor should survive this case is the owner's decision; I judged by the comment in `cut_target`.

Patch (fix and tests): /tmp/claude-0/s/133433316522/scratchpad/attack2/K1_all_fixB_plus_floored_line_and_tests.patch. wt2 is restored.
