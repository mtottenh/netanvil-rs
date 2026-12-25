# Section 1 of the design: sessions that wait for an answer at the same moment, with and without a stall of 2 s. The visits are those of report.py.
import math, random
ln = lambda median, p95: random.lognormvariate(math.log(median), math.log(p95 / median) / 1.645)
STEPS = {"login": (.038, .110), "browse": (.022, .060), "buy": (.140, .900)}
def most(length, stall, seed, rate=50):
    random.seed(seed); ev = []; per = {}
    for i in range(length * rate):
        t = i / rate
        for name, think in [("login", 0.0)] + [("browse", None)] * random.randint(1, 5) + ([("buy", 5.0)] if random.random() < .6 else []):
            t += ln(3, 12) if think is None else think; took = ln(*STEPS[name])
            if stall and stall[0] <= t < stall[1]: took += stall[1] - t
            ev += [(t, 1), (t + took, -1)]; per.setdefault(int(t // 3), []).append(took); t += took
    ev.sort(); n = m = 0
    for _, d in ev: n += d; m = max(m, n)
    med = {k: sorted(v)[len(v) // 2] for k, v in per.items() if 30 <= k * 3 < length}
    return m, max(med.values())
for stall in (None, (300.0, 302.0)):
    r = [most(600, stall, s) for s in range(4)]
    print("stall 2 s" if stall else "no stall ", "most waiting at once", [x[0] for x in r], "| highest median response time of 3 s", [round(x[1], 3) for x in r])
