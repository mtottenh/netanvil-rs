#!/usr/bin/env python3
"""SCRATCH: compare two directories written by golden.sh.

Prints how many controllers decided the same at every tick, and for the others
where they first differ and how much the rate changed on average.
usage: compare_golden.py <base dir> <other dir> [-v]
"""
import os, sys, collections

def load(path):
    rates, lines = [], []
    with open(path) as f:
        for line in f:
            lines.append(line.rstrip("\n"))
            if line.startswith("u "):
                rates.append(float(line.split()[2]))
    return lines, rates

def main():
    base, other = sys.argv[1], sys.argv[2]
    verbose = "-v" in sys.argv
    names = sorted(n for n in os.listdir(base) if n.endswith(".log"))
    missing = [n for n in names if not os.path.exists(os.path.join(other, n))]
    extra = sorted(set(n for n in os.listdir(other) if n.endswith(".log")) - set(names))
    same = 0
    per_test = collections.defaultdict(lambda: [0, 0, []])  # controllers, differing, rel changes
    worst = []
    for n in names:
        if n in missing:
            continue
        a_lines, a_rates = load(os.path.join(base, n))
        b_lines, b_rates = load(os.path.join(other, n))
        test = n.rsplit("__", 1)[0]
        per_test[test][0] += 1
        if a_lines == b_lines:
            same += 1
            continue
        first = next((i for i, (x, y) in enumerate(zip(a_lines, b_lines)) if x != y), min(len(a_lines), len(b_lines)))
        rate_differs = a_rates != b_rates
        ma = sum(a_rates) / max(len(a_rates), 1)
        mb = sum(b_rates) / max(len(b_rates), 1)
        rel = (mb / ma - 1.0) if ma > 0 else 0.0
        per_test[test][1] += 1
        per_test[test][2].append(rel)
        worst.append((abs(rel), n, first, len(a_lines), rel, rate_differs))
    total = len(names) - len(missing)
    print(f"controllers compared: {total}; identical at every tick: {same}; different: {total - same}; "
          f"missing in other: {len(missing)}; only in other: {len(extra)}")
    tests_diff = {t: v for t, v in per_test.items() if v[1]}
    print(f"tests with a difference: {len(tests_diff)} of {len(per_test)}")
    only_state = sum(1 for w in worst if not w[5])
    print(f"of the different controllers, {only_state} have the same rates and differ only in visible state")
    if worst:
        rels = sorted(abs(w[4]) for w in worst)
        print(f"mean rate changed by: median {100*rels[len(rels)//2]:.2f}%, max {100*rels[-1]:.2f}%")
    for t, (count, differing, rels) in sorted(tests_diff.items(), key=lambda kv: -max(abs(r) for r in kv[1][2])):
        lo, hi = min(rels), max(rels)
        print(f"  {t}: {differing}/{count} controllers differ, mean rate {100*lo:+.1f}% .. {100*hi:+.1f}%")
    if verbose:
        for w in sorted(worst, reverse=True)[:40]:
            print(f"    {w[1]}: first difference at line {w[2]} of {w[3]}, mean rate {100*w[4]:+.2f}%")

if __name__ == "__main__":
    main()
