#!/usr/bin/env python3
"""What does a change of a rule of the rate control do in the simulations of the tests?

  decisions.py record <directory> [arguments of cargo test]
      Runs the tests with simulated targets and records every decision of every
      controller that they build (recorder.rs) into a new directory.
  decisions.py compare <directory before> <directory after>
      Names the tests in which something changed. Exits with 1 if there are any.
"""

import collections
import os
import re
import subprocess
import sys

CORE = [
    "any_valid_config",
    "closed_loop_control",
    "closed_loop_robustness",
    "control_policies",
    "controller_behavior",
    "open_loop_response",
    "queue_control",
]
DISTRIBUTED = ["queue_control"]


def record(directory, arguments):
    directory = os.path.abspath(directory)
    os.makedirs(directory)  # Fails if there is one: it may have other recordings.
    failed = []
    for package, tests in (("netanvil-core", CORE), ("netanvil-distributed", DISTRIBUTED)):
        command = ["cargo", "test", "--locked", "--no-fail-fast", "-p", package]
        for test in tests:
            command += ["--test", test]
        environment = dict(os.environ, NETANVIL_RECORD_DECISIONS=directory)
        run = subprocess.run(
            command + arguments,
            cwd=os.path.dirname(os.path.abspath(__file__)),
            env=environment,
            stdout=subprocess.PIPE,
            text=True,
        )
        failed += re.findall(r"^test (\S+) \.\.\. FAILED$", run.stdout, re.M)
        if run.returncode != 0 and not failed:
            sys.exit(f"{run.stdout}\ncargo test failed")
    files = [name for name in os.listdir(directory) if name.endswith(".log")]
    print(f"{len(files)} controllers recorded in {directory}")
    for test in failed:
        print(f"failed: {test} (its recording ends there)")


class Recording:
    def __init__(self, path):
        with open(path) as file:
            self.lines = file.read().splitlines()
        # Of a command, only the rate that it led to. Its answer is not a decision.
        updates = [line.split() for line in self.lines if line.startswith("u ")]
        self.rates = [float(update[1]) for update in updates]
        self.cuts = int(updates[-1][-2]) if updates else 0
        # Some random configurations allow rates whose sum is too large for a float.
        self.mean = sum(rate / len(self.rates) for rate in self.rates)

    def moved_rates(self):
        return [line.split()[1] for line in self.lines if line[0] in "urt"]


def compare(before, after):
    names = [
        {name for name in os.listdir(directory) if name.endswith(".log")}
        for directory in (before, after)
    ]
    if not all(names):
        sys.exit("one of the directories has no recordings")
    controllers = collections.Counter()
    # Test: what happened to its controllers.
    moved = collections.defaultdict(list)
    for name in sorted(names[0] | names[1]):
        binary, test, number = name.removesuffix(".log").split("__")
        key = f"{binary}: {test}"
        controllers[key] += 1
        if name not in names[1]:
            moved[key].append((number, "missing after", 0, 0.0, 0))
        elif name not in names[0]:
            moved[key].append((number, "only after", 0, 0.0, 0))
        else:
            old, new = (Recording(os.path.join(d, name)) for d in (before, after))
            if old.lines == new.lines:
                continue
            kind = "state only" if old.moved_rates() == new.moved_rates() else "rate"
            pairs = zip(old.lines, new.lines)
            same = min(len(old.lines), len(new.lines))
            first = next((i for i, (a, b) in enumerate(pairs) if a != b), same)
            change = 100 * (new.mean / old.mean - 1) if old.mean > 0 else 0.0
            moved[key].append((number, kind, first, change, new.cuts - old.cuts))
    differ = sum(len(all_of) for all_of in moved.values())
    print(f"{differ} of {sum(controllers.values())} controllers differ, ", end="")
    print(f"in {len(moved)} of {len(controllers)} tests")
    for key in sorted(moved, key=lambda key: -max(abs(m[3]) for m in moved[key])):
        print(f"\n{key}")
        for kind in ("rate", "state only", "missing after", "only after"):
            of_kind = [m for m in moved[key] if m[1] == kind]
            if not of_kind:
                continue
            line = f"  {kind}: {len(of_kind)} of {controllers[key]} controllers"
            if kind == "rate":
                changes = [m[3] for m in of_kind]
                cuts = [m[4] for m in of_kind]
                worst = max(of_kind, key=lambda m: abs(m[3]))
                line += (
                    f", mean rate {min(changes):+.1f}% to {max(changes):+.1f}%, "
                    f"cuts {min(cuts):+d} to {max(cuts):+d}"
                    f"; most in {worst[0]}, from line {worst[2] + 1}"
                )
            print(line)
    return 1 if moved else 0


def main():
    match sys.argv[1:]:
        case ["record", directory, *arguments]:
            record(directory, arguments)
        case ["compare", before, after]:
            sys.exit(compare(before, after))
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    main()
