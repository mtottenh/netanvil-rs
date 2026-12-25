# Section 7 of the design: the example table by rate. "buy" goes through a queue with 6 places, the other steps are not limited. Timeout 10 s.
import heapq, math, random
random.seed(5)
ln = lambda median, p95: random.lognormvariate(math.log(median), math.log(p95 / median) / 1.645)
LEVEL = 120; RATES = [20, 20, 40, 60, 80]; events, seq = [], 0
def push(t, f, *a):
    global seq; seq += 1; heapq.heappush(events, (t, seq, f, a))
free = [0.0] * 6; heapq.heapify(free); S, R = [], []
def start(t):
    s = dict(start=t, plan=["login"] + ["browse"] * random.randint(1, 5) + (["buy"] if random.random() < .6 else []), waited=0.0, how=None, end=None); S.append(s); push(t, step, s, t)
def step(t, s, due):
    n = s["plan"].pop(0)
    if n == "buy":
        begin = max(t, heapq.heappop(free)); took = ln(.140, .30); ok = begin + took - t <= 10
        heapq.heappush(free, begin + took if ok or begin < t + 10 else begin); done = begin + took if ok else t + 10
    else: done, ok = t + ln(.03, .08), True
    s["waited"] += done - t; R.append((t, n, done - t, ok))
    if not ok: s.update(how="gave up", end=done)
    elif not s["plan"]: s.update(how="finished", end=done)
    else: due = done + (5 if s["plan"][0] == "buy" else ln(3, 12)); push(due, step, s, due)
t = 0
for k, r in enumerate(RATES):
    for i in range(LEVEL * r): push(k * LEVEL + i / r, start)
while events: t, _, f, a = heapq.heappop(events); f(t, *a)
q = lambda v, p: sorted(v)[min(len(v) - 1, int(p * len(v)))]
# A level is judged by its second half: requests that were due then, and sessions that gave up or finished then.
for k, r in enumerate(RATES):
    a, b = k * LEVEL + LEVEL / 2, (k + 1) * LEVEL
    ended = [s for s in S if a <= s["end"] < b]; rq = [x for x in R if a <= x[0] < b]; act = [sum(1 for s in S if s["start"] <= u < s["end"]) for u in range(int(a), b, 5)]
    fail = {n: 100 * sum(1 for x in rq if x[1] == n and not x[3]) / max(1, sum(1 for x in rq if x[1] == n)) for n in ("login", "browse", "buy")}
    p95 = {n: 1e3 * q([x[2] for x in rq if x[1] == n], .95) for n in fail}
    print(r, "active", round(sum(act) / len(act)), "requests/s", round(len(rq) / (LEVEL / 2)), "gave up %", round(100 * sum(s["how"] == "gave up" for s in ended) / len(ended), 1), {n: (round(p95[n]), round(fail[n], 1)) for n in fail})
