# Section 7 of the design: the example report. The rules of the design, applied to simulated visits: 50 sessions per second, warm-up 45 s,
# 120 s measured, up to 30 s to finish.
import math, random
random.seed(11)
RATE, WARM, LEN, DRAIN = 50, 45, 120, 30
ln = lambda median, p95: random.lognormvariate(math.log(median), math.log(p95 / median) / 1.645)
STEPS = {"login": (.038, .110, .004), "browse": (.022, .060, .003), "buy": (.140, .900, .026)}
sessions, requests = [], []
def visit(start):
    t = start; n = random.randint(1, 5); plan = [("login", 0)] + [("browse", None)] * n + ([("buy", 5)] if random.random() < .6 else [])
    s = dict(start=start, end=None, how="finished", waited=0.0, requests=0, reached=[], pausing=False)
    for name, think in plan:
        due = t + (ln(3, 12) if think is None else think)
        if due >= LEN + DRAIN: s.update(how="cut off", end=LEN + DRAIN, pausing=True); break
        med, p95, fail = STEPS[name]; took = ln(med, p95)
        if due + took >= LEN + DRAIN: s.update(how="cut off", end=LEN + DRAIN, waited=s["waited"] + LEN + DRAIN - due); requests.append((due, name, LEN + DRAIN - due, False, start)); break
        failed = random.random() < fail
        requests.append((due, name, took, failed, start)); s["requests"] += 1; s["waited"] += took; s["reached"].append(name); t = due + took
        if failed: s.update(how="gave up", end=t, at=name); break
    else: s["end"] = t
    sessions.append(s)
for i in range(-WARM * RATE, LEN * RATE): visit(i / RATE)
def percentile(known, longer, p):                       # `longer` sessions count as longer than all others
    d = sorted(known); i = int(p * (len(d) + longer)); return d[i] if i < len(d) else None
q = lambda v, p: percentile(v, 0, p)
def show(t, bound=0):
    if t is None: return f"> {bound:.0f}s"
    return f"{t*1e3:.0f}ms" if t < 1 else (f"{t:.2f}s" if t < 10 else f"{t:.1f}s")
m = [s for s in sessions if s["start"] >= 0]; by = lambda h: [s for s in m if s["how"] == h]
fin, gave, cut = by("finished"), by("gave up"), by("cut off"); waiting = [s for s in cut if not s["pausing"]]
age = lambda s: s["end"] - s["start"]
def at_once(intervals):                                 # counted ten times per second
    diff = [0] * (LEN * 10 + 1)
    for a, b in intervals:
        i, j = max(0, math.ceil(a * 10)), min(LEN * 10, math.ceil(b * 10))
        if i < j: diff[i] += 1; diff[j] -= 1
    out, n = [], 0
    for d in diff[:-1]: n += d; out.append(n)
    return sum(out) / len(out), max(out)
act, act_most = at_once((s["start"], s["end"]) for s in sessions)
wai, wai_most = at_once((r[0], r[0] + r[2]) for r in requests)
mean = sum(map(age, m)) / len(m); n = len(m); wait_known = [s["waited"] for s in fin] + [s["waited"] for s in cut if s["pausing"]]
wait = [percentile(wait_known, len(waiting), p) for p in (.5, .9, .99)]; dur = [percentile(map(age, fin), len(cut), p) for p in (.5, .9, .99)]
inside = [r for r in requests if 0 <= r[0] < LEN]
at = {k: sum(s["at"] == k for s in gave) for k in STEPS}
print(f"Sessions                    {RATE:.1f} per second set, {n/LEN:.1f} started")
print(f"  Started                 {n:6}")
print(f"    Finished              {len(fin):6}  ({100*len(fin)/n:.1f} %)   {sum(s['requests'] for s in fin)/len(fin):.2f} requests each")
print(f"    Gave up               {len(gave):6}  ({100*len(gave)/n:4.1f} %)   {sum(s['requests'] for s in gave)/len(gave):.2f} requests each; at login {at['login']}, browse {at['browse']}, buy {at['buy']}")
print(f"    Cut off               {len(cut):6}  ({100*len(cut)/n:4.1f} %)   still active 30 s after the end, the oldest for {max(map(age, cut)):.0f} s")
print(f"  Not started                  0")
print(f"  Active at once          {act:6.0f} on average (expected: {RATE:.1f} x {mean:.1f} s = {RATE*mean:.0f}), {act_most} at most")
print(f"  Waiting at once         {wai:6.1f} on average, {wai_most} at most")
print(f"  Wait, without pauses      p50 {show(wait[0]):>6}   p90 {show(wait[1]):>6}   p99 {show(wait[2]):>6}")
print(f"  Duration, with pauses     p50 {show(dur[0]):>6}   p90 {show(dur[1]):>6}   p99 {show(dur[2]):>6}")
g = [s["waited"] for s in gave]; print(f"  [gave up: wait p50 {show(q(g,.5))} p90 {show(q(g,.9))} longest {show(max(g))}; cut off waiting {len(waiting)}, in a pause {len(cut)-len(waiting)}; longest wait of a finished one {show(max(s['waited'] for s in fin))}, longest duration {max(map(age, fin)):.1f} s]")
print(f"\nRequests                    {len(inside)/LEN:.1f} per second, one at a time per client")
print("  Step        sessions   requests         failed      p50      p99")
for k in STEPS:
    rs = [r for r in inside if r[1] == k]; f = sum(r[3] for r in rs); ok = [r[2] for r in rs if not r[3]]
    print(f"  {k:9} {sum(k in s['reached'] for s in m):10} {len(rs):10} {f:6} ({100*f/len(rs):.1f} %) {show(q(ok,.5)):>8} {show(q(ok,.99)):>8}")
f = sum(r[3] for r in inside); ok = [r[2] for r in inside if not r[3]]
print(f"  {'all':9} {'':10} {len(inside):10} {f:6} ({100*f/len(inside):.1f} %) {show(q(ok,.5)):>8} {show(q(ok,.99)):>8}")
print(f"  {sum(r[4] < 0 for r in inside)} of them come from sessions of the warm-up; {sum(r[0] >= LEN for r in requests)} more, due after the end, are left out.")
