# Section 5 of the design: users from a file, divided into rows i, i+n, ... for n workers. A start without a free row in its worker is refused.
# Sessions as in report.py: 50 per second by all workers, about 16 s on average, so about 800 are active.
import math, random, heapq
ln = lambda median, p95: random.lognormvariate(math.log(median), math.log(p95 / median) / 1.645)
def duration():
    t = ln(.038, .110)
    for _ in range(random.randint(1, 5)): t += ln(3, 12) + ln(.022, .060)
    if random.random() < .6: t += 5 + ln(.140, .900)
    return t
def run(rows, workers, rate=50.0, T=2400.0, warm=200.0, pool=False, lost=0):
    """lost: number of workers that are gone; their rows are gone, their rate goes to the others."""
    alive = workers - lost
    have = [len(range(i, rows, workers)) for i in range(alive)]
    busy = [[] for _ in range(alive)]; started = refused = 0
    if pool: have = [sum(have)] + [0] * (alive - 1)
    n = int(T * rate)
    for i in range(n):
        t = i / rate; w = 0 if pool else i % alive
        b = busy[w]
        while b and b[0] <= t: heapq.heappop(b)
        if len(b) < have[w]:
            heapq.heappush(b, t + duration()); ok = 1
        else: ok = 0
        if t >= warm: started += ok; refused += 1 - ok
    return 100 * refused / (started + refused)
random.seed(9)
print("mean duration", sum(duration() for _ in range(100000)) / 100000)
for rows in (1000, 1200, 1600):
    print(rows, "rows:", {w: round(run(rows, w), 1) for w in (1, 2, 4, 8, 16, 32, 64, 128)}, "% of starts refused, by number of workers")
print("one of 2 agents lost (16 workers -> 8), 1000 rows:", round(run(1000, 16, lost=8), 1), "% ; one of 4 agents (32 -> 24):", round(run(1000, 32, lost=8), 1), "%")
