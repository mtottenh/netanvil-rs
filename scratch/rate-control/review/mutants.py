#!/usr/bin/env python3
"""Mutate the prototype (reaction.rs) one slip at a time in the worktree, record
all decisions, and see who notices: the recording, the test suites, the unit
tests of reaction.rs.

usage: mutants.py <worktree> <proto repo> <base golden dir> <out dir> [name ...]
"""
import os, subprocess, sys, shutil

C = "crates/netanvil-core/src/controller/"
R = C + "reaction.rs"

MUTANTS = {
    "proto": [],
    # level of a command after a first window without a violation
    "well-has-no-level": [(R,
        "            Self::Command(Seen::Well) => Some(1.0),\n            Self::Command(Seen::NotYet) => None,",
        "            Self::Command(Seen::Well) | Self::Command(Seen::NotYet) => None,")],
    # a command never forbids a cut ahead
    "command-always-allows-cut-ahead": [(R,
        "            Self::Command(seen) => !matches!(seen, Seen::Violated { .. }),",
        "            Self::Command(_) => true,")],
    # a command always forbids a cut ahead
    "command-never-allows-cut-ahead": [(R,
        "            Self::Command(seen) => !matches!(seen, Seen::Violated { .. }),",
        "            Self::Command(_) => false,")],
    # piling up moves an end that was earlier to now
    "pile-up-overwrites-earlier-end": [(R,
        "                    state.until = Some(state.until.map_or(now, |end| end.min(now)));",
        "                    state.until = Some(now);")],
    # a second command forgets the waits of the first
    "command-forgets-older-waits": [(R,
        "                *at = since.max(old.since);",
        "                *at = since;")],
    # a command that hardly changes the rate still replaces what is there
    "command-replaces-newer-waits": [(R,
        "            if lowered.slots.iter().all(|state| state.since >= since) {\n                return;\n            }",
        "")],
    # recovering does not remember the severity it was judged from
    "recovering-keeps-old-severity": [(R,
        "                state.peak = momentary;\n                self.cut_severity[slot] = severity;",
        "                state.peak = momentary;")],
    # recovering does not start the peak again
    "recovering-keeps-old-peak": [(R,
        "                state.wait_again(now);\n                state.peak = momentary;",
        "                state.wait_again(now);")],
    # the end of an episode keeps the severities of its cuts
    "episode-end-keeps-severities": [(R,
        "        let start = self.since.take()?;\n        self.cut_severity.fill(0.0);",
        "        let start = self.since.take()?;")],
    # a hold keeps the severities
    "resume-keeps-severities": [(R,
        "        *self = Self::new(self.cut_severity.len());",
        "        let kept = std::mem::take(&mut self.cut_severity);\n        *self = Self::new(kept.len());\n        self.cut_severity = kept;")],
    # the wait begins with the cut, not when the rate has arrived
    "no-wait-again-during-descent": [(R,
        "            lowered.slots.iter_mut().for_each(|s| s.wait_again(now));",
        "            let _ = now;")],
    # a command does not end a descent that it has overtaken
    "command-keeps-descent": [(R,
        "        if self.descent.as_ref().is_some_and(|d| d.target >= rate) {\n            self.descent = None;\n        }",
        "        let _ = rate;")],
    # the cut after a command counts as ahead of nothing
    "cut-ahead-flag-lost": [(R,
        "                level,\n                ahead,\n                floored,\n            },\n            slots: momentary",
        "                level,\n                ahead: false,\n                floored,\n            },\n            slots: momentary")],
    # the floor flag is lost
    "floored-flag-lost": [(R,
        "                level,\n                ahead,\n                floored,\n            },\n            slots: momentary",
        "                level,\n                ahead,\n                floored: false,\n            },\n            slots: momentary")],
    # the first window after a command already counts as worse
    "level-after-first-window": [(R,
        "        let level = lowered.cause.level();\n        if let Cause::Command(seen) = &mut lowered.cause {",
        "        if let Cause::Command(seen) = &mut lowered.cause {"),
        (R,
        "        let Some(level) = level else {\n            return;\n        };",
        "        let Some(level) = lowered.cause.level() else {\n            return;\n        };")],
    # worse is counted from the peak at the cut only for the slot that cut
    "peak-of-other-slots-zero": [(R,
        "                .map(|peak| Slot {\n                    since: now,\n                    until: None,\n                    peak: *peak,",
        "                .enumerate()\n                .map(|(i, peak)| Slot {\n                    since: now,\n                    until: None,\n                    peak: if i == slot { *peak } else { 0.0 },")],
    # the culprit is looked up again in every window
    "culprit-every-window": [(R,
        "        } else if self.culprit.is_none() {\n            self.culprit = culprit();",
        "        } else {\n            self.culprit = culprit();")],
    # a wait that is over can begin again (the fault of 8fd36157)
    "wait-over-does-not-stay-over": [(R,
        "                } else if !state.waits(*delay, now) {\n                    // A wait that is over stays over.\n                    state.until = Some(now);\n                }",
        "                }")],
}

def sh(cmd, cwd, env=None):
    return subprocess.run(cmd, cwd=cwd, env=env, shell=True, capture_output=True, text=True)

def main():
    tree, proto, base, out = (os.path.abspath(a) for a in sys.argv[1:5])
    names = sys.argv[5:] or list(MUTANTS)
    env = dict(os.environ, CARGO_PROFILE_DEV_OPT_LEVEL="2", CARGO_PROFILE_TEST_OPT_LEVEL="2",
               CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_TEST_DEBUG="0")
    os.makedirs(out, exist_ok=True)
    for name in names:
        target = os.path.join(out, name)
        sh("git checkout -q -- .", tree)
        for f in ("arbiter.rs", "reaction.rs", "mod.rs"):
            shutil.copy(os.path.join(proto, C, f), os.path.join(tree, C, f))
        problem = None
        for file, old, new in MUTANTS[name]:
            path = os.path.join(tree, file)
            text = open(path).read()
            if text.count(old) != 1:
                problem = f"PATCH FAILED: {text.count(old)} matches"
                break
            open(path, "w").write(text.replace(old, new))
        if problem:
            print(f"{name:36} {problem}", flush=True)
            continue
        sh(f"scratch/rate-control/golden.sh {target}", tree, env)
        result = open(os.path.join(target, "RESULT.txt")).read() if os.path.exists(os.path.join(target, "RESULT.txt")) else ""
        if "test result" not in result:
            build = sh("cargo test --locked -p netanvil-core --test control_policies --no-run 2>&1 | grep -E '^error' -A7 | head -20", tree, env)
            print(f"{name:36} BUILD FAILED\n{build.stdout}", flush=True)
            continue
        failed = result.count("FAILED") - result.count("test result: FAILED")
        units = sh("cargo test --locked -p netanvil-core --lib --no-fail-fast controller::reaction 2>&1 | grep -E '^test result'",
                   tree, {k: v for k, v in env.items() if k != "GOLDEN_DIR"})
        compare = sh(f"python3 scratch/rate-control/compare_golden.py {base} {target}", tree).stdout.splitlines()
        head = compare[0] if compare else "?"
        fuzz = [l for l in compare if "any_valid_config" in l]
        tests = [l for l in compare if l.startswith("  ") and "any_valid_config" not in l]
        scen = sum(int(l.split(":")[1].split("/")[0]) for l in tests)
        diff = head.split("different: ")[1].split(";")[0] if "different: " in head else "?"
        missing = head.split("missing in other: ")[1].split(";")[0] if "missing in other: " in head else "?"
        unit = units.stdout.strip().replace("test result: ", "").split(";")[0:2]
        print(f"{name:36} differ: {diff:>4} (scenario controllers: {scen:>3} in {len(tests):>2} tests; missing {missing}) | "
              f"suite tests failed: {failed:>2} | reaction unit tests: {'; '.join(unit)}", flush=True)
        sh(f"rm -f {target}/*.log", tree)
    sh("git checkout -q -- .", tree)

if __name__ == "__main__":
    main()
