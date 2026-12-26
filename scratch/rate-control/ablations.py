#!/usr/bin/env python3
"""SCRATCH: take one rule out of the rate control at a time, run every closed-loop
test, and compare each controller decision with the unchanged code.

usage: ablations.py <worktree> <out dir> <worker index> <worker count> [name ...]

Each ablation is a list of (file, old text, new text); the old text must occur
exactly once. Results go to <out dir>/<name>/ (golden logs, RESULT.txt, SUMMARY.txt).
"""
import os, subprocess, sys

C = "crates/netanvil-core/src/controller/"
ARB, THR, SET, MET, AUT, SHO = (C + f for f in (
    "arbiter.rs", "threshold.rs", "setpoint.rs", "metric.rs", "autotune.rs", "shortfall.rs"))


def const(file, name, old, new):
    return (file, f"const {name}: f64 = {old};", f"const {name}: f64 = {new};")


EP_OLD = '''            if let Some(start) = self.episode.take() {
                let secs = now.duration_since(start).as_secs_f64();
                self.recovery = Some(self.recovery.map_or(secs, |old| {
                    RECOVERY_ALPHA * secs + (1.0 - RECOVERY_ALPHA) * old
                }));
                self.cut_severity.fill(0.0);
'''

ABLATIONS = {
    "base": [],

    # ── Arbiter: one cut per feedback delay ──
    "arb-no-escalation": [(ARB,
        "            return !backoff.escalated\n                && severity >= EXTREME_SEVERITY\n                && backoff.worse[slot] >= ESCALATING_WINDOWS;",
        "            return false;")],
    "arb-no-escalated-flag": [(ARB,
        "            return !backoff.escalated\n                && severity",
        "            return severity")],
    "arb-no-recovering": [(ARB,
        "        let shrinking = severity <= RECOVERING * at_last_cut\n            || (severity >= EXTREME_SEVERITY && momentary < RECOVERING * backoff.peak[slot]);",
        "        let shrinking = false;")],
    "arb-no-peak-clause": [(ARB,
        "        let shrinking = severity <= RECOVERING * at_last_cut\n            || (severity >= EXTREME_SEVERITY && momentary < RECOVERING * backoff.peak[slot]);",
        "        let shrinking = severity <= RECOVERING * at_last_cut;")],
    "arb-no-smoothing-remembers": [(ARB,
        "        if momentary < 1.0 {\n            // Only the smoothing still remembers it.\n            return false;\n        }\n",
        "")],
    "arb-no-wait-at-all": [(ARB,
        "        if backoff.is_waiting(slot, delay, now) {\n            // Old news",
        "        if false && backoff.is_waiting(slot, delay, now) {\n            // Old news")],
    "arb-level-without-momentary": [(ARB,
        "        let level = match worst >= EXTREME_SEVERITY {\n            true => momentary.iter().copied().fold(worst, f64::max),\n            false => worst,\n        };",
        "        let level = worst;")],
    "arb-no-descent": [(ARB,
        "            self.descent = Some(Descent {\n                target,\n                binding: slot,\n            });",
        "            let _ = target;")],
    "arb-delay-without-latency": [(ARB,
        "            self.timing.control_interval\n                + self.timing.metrics_delay\n                + self.latency.min(MAX_LATENCY_DELAY),",
        "            self.timing.control_interval + self.timing.metrics_delay,")],

    # ── Arbiter: cooldown, floor, failure rate ──
    "arb-no-learned-cooldown": [(ARB,
        "        let learned = self.recovery.map_or(Duration::ZERO, |secs| {\n            Duration::from_secs_f64(\n                (secs * self.cooldown.recovery_multiplier).min(MAX_LEARNED_COOLDOWN.as_secs_f64()),\n            )\n        });",
        "        let learned = Duration::ZERO;")],
    "arb-no-floor-discard": [(ARB,
        "                if was_floored && self.rate <= floor * 1.001 {",
        "                if false && was_floored && self.rate <= floor * 1.001 {")],
    "arb-no-record-healthy": [(ARB,
        "        if let Some(rate) = self.known_good.observe(now, self.rate, healthy, slowest) {\n            self.growth.record_healthy(rate);\n        }",
        "        let _ = self.known_good.observe(now, self.rate, healthy, slowest);")],
    "arb-failure-rate-without-culprit": [(ARB,
        "                .record_failure(self.culprit.unwrap_or(self.rate));",
        "                .record_failure(self.rate);")],
    "arb-failure-on-every-cut": [(ARB,
        "        if self.episode.is_none() {\n            self.episode = Some(now);\n            self.growth\n                .record_failure(self.culprit.unwrap_or(self.rate));\n        }",
        "        self.growth\n            .record_failure(self.culprit.unwrap_or(self.rate));\n        if self.episode.is_none() {\n            self.episode = Some(now);\n        }")],

    # ── Arbiter: growth and stall ──
    "arb-no-min-completed": [(ARB,
        "        let answering = answers > 0.0 && answers >= MIN_COMPLETED * due;",
        "        let answering = answers > 0.0 && due >= 0.0;")],
    "arb-no-stall-cut": [(ARB,
        "            if now.duration_since(since) >= self.stall_patience() {\n                rate = rate.min(consider_cut(self, stall_slot, STALL_CUT));\n            }",
        "            let _ = since;")],
    "arb-no-first-answer-patience": [(ARB,
        "        if self.answered {\n            return patience;\n        }",
        "        if self.answered || true {\n            return patience;\n        }")],

    # ── Arbiter: commands ──
    "arb-no-wait-for-command": [(ARB,
        "    fn wait_for_command(&mut self, now: Instant) {\n",
        "    fn wait_for_command(&mut self, now: Instant) {\n        if self.ticks < u32::MAX {\n            return;\n        }\n")],
    "arb-no-see-command": [(ARB,
        "        self.see_command(&momentary, now);\n",
        "")],
    "arb-no-stop-waiting": [(ARB,
        "        if self.shortfall.is_certain() {",
        "        if false && self.shortfall.is_certain() {")],
    "arb-no-disregard": [(ARB,
        "            if self.awaits_command(slot, now) {\n                self.constraints[slot].disregard();\n            }",
        "            let _ = slot;")],
    "arb-no-track-awaits": [(ARB,
        "                RateRequest::Track(target)\n                    if target < self.rate && self.awaits_command(slot, now) =>\n                {\n                    self.rate\n                }\n",
        "")],

    # ── Threshold ──
    "thr-no-sudden": [(THR,
        "        let sudden = momentary >= EXTREME_SEVERITY && self.last_momentary >= 1.0;",
        "        let sudden = false && momentary >= EXTREME_SEVERITY && self.last_momentary >= 1.0;")],
    "thr-no-foreign-patience": [(THR,
        "            Some(cap) if severity < cap && !self_caused => self.persistence + FOREIGN_PATIENCE,",
        "            Some(cap) if false && severity < cap && !self_caused => self.persistence + FOREIGN_PATIENCE,")],
    "thr-no-extreme-shortcut": [(THR,
        "        if severity >= EXTREME_SEVERITY {\n            return Duration::ZERO;\n        }\n",
        "")],
    "thr-no-slow-band": [(THR,
        "            } else if worst > SLOW_FROM {",
        "            } else if false && worst > SLOW_FROM {")],
    "thr-bands-without-momentary": [(THR,
        "            let worst = severity.max(momentary);",
        "            let worst = severity.max(momentary.min(0.0));")],
    "thr-no-forget-failures-on-cut": [(THR,
        "        if applied < 0.95 * before {\n            self.source.rate_was_cut();\n        }",
        "        let _ = (before, applied);")],

    # ── Setpoint, tuned ──
    "set-no-reset-feedback": [(SET,
        "        let remembered = if gains.kp > 0.0 {\n            overridden * (-proposal.dt * gains.ki / gains.kp).exp()\n        } else {\n            0.0\n        };",
        "        let remembered = 0.0 * overridden * gains.kp;")],
    "set-no-wait-for-news": [(SET,
        "            Some(Unknown::Before(None) | Unknown::Recently) => return self.wait_for_news(ctx),",
        "            Some(Unknown::Before(None) | Unknown::Recently) => {}")],
    "set-no-smooth-certain": [(SET,
        "            Some(Unknown::Now) => self.smoother.smooth_certain(raw),",
        "            Some(Unknown::Now) => self.smoother.smooth(raw),")],

    # ── Setpoint, autotuning ──
    "set-no-returning": [(SET,
        "        self.mode = match rate {\n            Some(rate) => Mode::Returning {\n                rate,\n                until: ctx.now + self.delay(ctx) * 3,\n                reached: false,\n            },\n            None => Mode::Tuned,\n        };",
        "        let _ = rate;\n        self.mode = Mode::Tuned;")],
    "set-no-too-high": [(SET,
        "            if let Some(too_high) = self\n                .approach\n                .too_high\n                .filter(|r| step > 0.0 && ctx.rate < *r)\n            {\n                // Not much beyond what was too much before.\n                rate = rate.min(too_high * 1.05);\n            }",
        "            rate *= 1.0;")],
    "set-no-flat-until": [(SET,
        "        let too_flat = ahead < 1.0 && ctx.rate < 0.99 * self.approach.flat_until;",
        "        let too_flat = false && ahead < 1.0 && ctx.rate < 0.99 * self.approach.flat_until;")],
    "set-no-saturation-caution": [(SET,
        "                if known_from_below && after < start + SATURATED * (1.0 - start) {",
        "                if false && known_from_below && after < start + SATURATED * (1.0 - start) {")],
    "set-no-max-overshoots": [(SET,
        "                if self.approach.overshoots >= MAX_OVERSHOOTS {",
        "                if false && self.approach.overshoots >= MAX_OVERSHOOTS {")],
    "set-no-learned-delay": [(SET,
        "                if measured {\n                    self.approach.delay = delay.mul_f64(SETTLING);\n                } else {",
        "                if measured {\n                    let _ = SETTLING;\n                } else {")],
    "set-no-far-beyond": [(SET,
        "        if smoothed > TEST_UP_TO || ahead > FAR_BEYOND {",
        "        if smoothed > TEST_UP_TO {")],
    "set-no-growth-in-gaps": [(SET,
        "            (Mode::Approach, None, Some(limit)) if ctx.rate < limit => {",
        "            (Mode::Approach, None, Some(limit)) if false && ctx.rate < limit => {")],
    # Something simpler instead of the tuning.
    "set-cautious-gains-at-once": [(SET,
        "        let request = self\n            .run_test(ctx, Some(raw))",
        "        if self.gains.is_none() {\n            self.give_up_tuning(ctx, \"ablation: no tuning at all\", Duration::ZERO, None);\n        }\n        let request = self\n            .run_test(ctx, Some(raw))")],
    "set-approach-without-step-test": [(SET,
        "    fn start_test(&mut self, ctx: &EvalContext) -> RateRequest {\n",
        "    fn start_test(&mut self, ctx: &EvalContext) -> RateRequest {\n        if ctx.dt >= 0.0 {\n            let dead_time = self.approach.delay.saturating_sub(self.interval);\n            self.approach.goal = None;\n            self.give_up_tuning(ctx, \"ablation: no step test\", dead_time, None);\n            return RateRequest::Hold;\n        }\n")],

    # ── Metric ──
    "met-no-evidence": [(MET,
        "            Some(limit) => failures\n                .evidence\n                .judge(ctx.now, failed, total, limit / unit),",
        "            Some(limit) if limit < 0.0 => failures\n                .evidence\n                .judge(ctx.now, failed, total, limit / unit),\n            Some(_) => failed / total,")],
    "met-no-majority": [(MET,
        "    failures.unknown = match most.max(tail) {",
        "    failures.unknown = match tail.max(most.min(Exceeds::No)) {")],
    "met-no-tail": [(MET,
        "    failures.unknown = match most.max(tail) {",
        "    failures.unknown = match most.max(tail.min(Exceeds::No)) {")],
    "met-never-over": [(MET,
        "        } else if evidence.is_over(limit) {",
        "        } else if false && evidence.is_over(limit) {")],

    # ── Order of the steps in `tick` ──
    "ord-latency-before-shortfall": [(ARB,
        "        let latency = self.timing.metrics_delay + self.latency.min(MAX_LATENCY_DELAY);\n        self.shortfall.observe(summary, &self.history, latency, now);\n        if self.shortfall.is_certain() {\n            self.stop_waiting_for_command(now);\n        }\n        if let Some(ns) = summary.latency_p99_ns {\n            self.latency = Duration::from_nanos(ns);\n        }\n",
        "        if let Some(ns) = summary.latency_p99_ns {\n            self.latency = Duration::from_nanos(ns);\n        }\n        let latency = self.timing.metrics_delay + self.latency.min(MAX_LATENCY_DELAY);\n        self.shortfall.observe(summary, &self.history, latency, now);\n        if self.shortfall.is_certain() {\n            self.stop_waiting_for_command(now);\n        }\n")],
    "ord-level-after-see-command": [(ARB,
        "        let level = self.backoff.as_ref().and_then(|b| b.level);\n        self.see_command(&momentary, now);\n",
        "        self.see_command(&momentary, now);\n        let level = self.backoff.as_ref().and_then(|b| b.level);\n")],
    "ord-compose-in-reverse": [(ARB,
        "        for (slot, evaluation) in evaluations.iter().enumerate() {\n            let Some(evaluation) = evaluation else {\n                continue;\n            };\n            let wanted",
        "        for (slot, evaluation) in evaluations.iter().enumerate().rev() {\n            let Some(evaluation) = evaluation else {\n                continue;\n            };\n            let wanted")],
    "ord-stop-waiting-after-disregard": [(ARB,
        "        if self.shortfall.is_certain() {\n            self.stop_waiting_for_command(now);\n        }\n",
        ""), (ARB,
        "        let stalled = self.is_stalled(summary);\n        if !stalled {",
        "        if self.shortfall.is_certain() {\n            self.stop_waiting_for_command(now);\n        }\n        let stalled = self.is_stalled(summary);\n        if !stalled {")],
    "ord-episode-end-after-compose": [(ARB,
        "        if summary.total_requests > 0 && !violated {\n" + EP_OLD + "            }\n        }\n",
        ""), (ARB,
        "        let composition_rate = rate;\n",
        "        if summary.total_requests > 0 && !violated {\n" + EP_OLD + "            }\n        }\n        let composition_rate = rate;\n")],

    # ── What ends with the episode of violations ──
    "life-forget-peak-with-episode": [(ARB, EP_OLD,
        EP_OLD + "                if let Some(b) = &mut self.backoff {\n                    b.peak.fill(0.0);\n                }\n")],
    "life-episode-scoped": [(ARB, EP_OLD,
        EP_OLD + "                if let Some(b) = &mut self.backoff {\n                    b.peak.fill(0.0);\n                    b.worse.fill(0);\n                    if !b.commanded {\n                        b.escalated = false;\n                        b.floored = false;\n                    }\n                }\n")],
    "life-backoff-none-with-episode": [(ARB, EP_OLD,
        EP_OLD + "                if self.backoff.as_ref().is_some_and(|b| !b.commanded) {\n                    self.backoff = None;\n                }\n")],
    "life-cut-severity-only-in-episode": [(ARB,
        "            self.cut_severity[slot] = severity;\n            return false;",
        "            if self.episode.is_some() {\n                self.cut_severity[slot] = severity;\n            }\n            return false;")],
    "set-gains-end-the-overshoot": [(SET,
        "                self.measured = None;\n                self.mode = Mode::Tuned;",
        "                self.measured = None;\n                self.abort_test();\n                self.mode = Mode::Tuned;")],

    # ── Constants, one at a time ──
    "const-RECOVERING-0.6": [const(ARB, "RECOVERING", "0.8", "0.6")],
    "const-RECOVERING-0.9": [const(ARB, "RECOVERING", "0.8", "0.9")],
    "const-ESCALATING-1.5": [const(ARB, "ESCALATING", "2.0", "1.5")],
    "const-ESCALATING-3": [const(ARB, "ESCALATING", "2.0", "3.0")],
    "const-MIN_COMPLETED-0.25": [const(ARB, "MIN_COMPLETED", "0.5", "0.25")],
    "const-MIN_COMPLETED-0.75": [const(ARB, "MIN_COMPLETED", "0.5", "0.75")],
    "const-STALL_CUT-0.75": [const(ARB, "STALL_CUT", "0.5", "0.75")],
    "const-CLEARLY_HIGHER-1.2": [const(ARB, "CLEARLY_HIGHER", "1.05", "1.2")],
    "const-EXTREME-2": [(THR, "pub const EXTREME_SEVERITY: f64 = 3.0;", "pub const EXTREME_SEVERITY: f64 = 2.0;")],
    "const-EXTREME-4": [(THR, "pub const EXTREME_SEVERITY: f64 = 3.0;", "pub const EXTREME_SEVERITY: f64 = 4.0;")],
    "const-HOLD_FROM-0.9": [const(THR, "HOLD_FROM", "0.95", "0.90")],
    "const-SLOW_FROM-0.5": [const(THR, "SLOW_FROM", "0.70", "0.50")],
    "const-APPROACH_PACE-0.3": [const(SET, "APPROACH_PACE", "0.4", "0.3")],
    "const-APPROACH_PACE-0.5": [const(SET, "APPROACH_PACE", "0.4", "0.5")],
    "const-TEST_FROM-0.6": [const(SET, "TEST_FROM", "0.7", "0.6")],
    "const-TEST_UP_TO-1.3": [const(SET, "TEST_UP_TO", "1.15", "1.3")],
    "const-BELOW_CROSSING-0.9": [const(SET, "BELOW_CROSSING", "0.95", "0.9")],
    "const-MAX_ELASTICITY-4": [const(SET, "MAX_ELASTICITY", "5.0", "4.0")],
    "const-FALLEN-0.8": [const(SET, "FALLEN", "0.9", "0.8")],
    "const-SETTLING-1.2": [const(SET, "SETTLING", "1.5", "1.2")],
    "const-STEEP_GAIN-20": [const(AUT, "STEEP_GAIN", "30.0", "20.0")],
    "const-STEEP_GAIN-45": [const(AUT, "STEEP_GAIN", "30.0", "45.0")],
    "const-LATE_GAIN-7.5": [const(AUT, "LATE_GAIN", "5.0", "7.5")],
    "const-KEEPING_UP-0.7": [const(SHO, "KEEPING_UP", "0.8", "0.7")],
}


def sh(cmd, cwd, env=None):
    return subprocess.run(cmd, cwd=cwd, env=env, shell=True, capture_output=True, text=True)


def main():
    tree, out = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
    index, count = int(sys.argv[3]), int(sys.argv[4])
    names = sys.argv[5:] or [n for n in ABLATIONS if n != "base"]
    names = [n for i, n in enumerate(names) if i % count == index]
    env = dict(os.environ, CARGO_PROFILE_DEV_OPT_LEVEL="2", CARGO_PROFILE_TEST_OPT_LEVEL="2",
               CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_TEST_DEBUG="0")
    here = os.path.dirname(os.path.abspath(__file__))
    base = os.path.join(out, f"base-{index}")
    if not os.path.exists(os.path.join(base, "RESULT.txt")):
        sh("git checkout -q -- .", tree)
        sh(f"{here}/golden.sh {base}", tree, env)
    for name in names:
        target = os.path.join(out, name)
        if os.path.exists(os.path.join(target, "SUMMARY.txt")):
            continue
        sh("git checkout -q -- .", tree)
        problem = None
        for file, old, new in ABLATIONS[name]:
            path = os.path.join(tree, file)
            text = open(path).read()
            if text.count(old) != 1:
                problem = f"PATCH FAILED: {text.count(old)} matches in {file}"
                break
            open(path, "w").write(text.replace(old, new))
        os.makedirs(target, exist_ok=True)
        if problem:
            open(os.path.join(target, "SUMMARY.txt"), "w").write(problem + "\n")
            continue
        run = sh(f"{here}/golden.sh {target}", tree, env)
        result = open(os.path.join(target, "RESULT.txt")).read() if os.path.exists(os.path.join(target, "RESULT.txt")) else ""
        if "test result" not in result:
            build = sh("cargo test --locked -p netanvil-core --test control_policies --no-run 2>&1 | grep -E '^error' -A7 | head -30", tree, env)
            open(os.path.join(target, "SUMMARY.txt"), "w").write("BUILD FAILED\n" + build.stdout + run.stdout[-2000:])
            continue
        units = sh("cargo test --locked -p netanvil-core --lib --no-fail-fast controller:: 2>&1 "
                   "| grep -E '^test .* FAILED|^test result'", tree, dict(env, GOLDEN_DIR=""))
        compare = sh(f"python3 {here}/compare_golden.py {base} {target}", tree)
        open(os.path.join(target, "SUMMARY.txt"), "w").write(
            result + "unit tests of controller/: " + units.stdout + "\n" + compare.stdout)
        # Keep the summary, not 40 MB of logs per ablation.
        sh(f"rm -f {target}/*.log", tree)
    sh("git checkout -q -- .", tree)


if __name__ == "__main__":
    main()
