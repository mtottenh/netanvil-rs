# Section 1 of the design: what the figures say about a server that stands still for 2 s, with every step on schedule, with only the
# starts on schedule ("ours"), and in a closed loop. The table is the second part of the output. Discrete events, no real time.
import random
SERVICE, STALL, END = 0.05, (60.0, 62.0), 120.0
def answer(at): return (STALL[1] if STALL[0] <= at < STALL[1] else at) + SERVICE
def pct(v, q): v = sorted(v); return v[min(len(v) - 1, int(q * len(v)))] if v else float("nan")
def think(mean): return random.uniform(0.5, 1.5) * mean if mean else 0.0
def run(model, rate, steps, pause):
    random.seed(1)
    requests, waits, starts, active_at = [], [], [], []
    def session(start):   # yields (due, done) of each step
        due, waited, fixed = start, 0.0, start
        for step in range(steps):
            if model == "schedule" and step: fixed += SERVICE + think(pause); due = fixed
            done = answer(due); requests.append((due, done - due)); waited += done - due
            if model == "schedule": last = max(done, due)
            else:
                due = done + (think(pause) if step + 1 < steps else 0.0); last = done
        waits.append((start, waited)); active_at.append((start, last)); return last
    if model == "closed":   # as many users as are active on average; the next session of a user begins when the last one ends
        length = steps * SERVICE + (steps - 1) * pause; users = round(rate * length)
        for u in range(users):
            t = random.uniform(-length, 0)
            while t < END: starts.append(t); t = session(t)
    else:
        t = -60.0
        while t < END: starts.append(t); session(t); t += 1 / rate
    window = [r for due, r in requests if 30 <= due < 90]
    w = [x for s, x in waits if 30 <= s < 90]
    at = lambda t: sum(1 for a, b in active_at if a <= t < b)
    late = sum(1 for r in window if r > 2 * SERVICE)
    normal = steps * SERVICE
    print(f"  {model:9} requests {len(window):6}, late {late:5} ({100*late/len(window):4.1f} %), p99 {1000*pct(window,.99):5.0f} ms | sessions started in the stall {sum(1 for s in starts if STALL[0] <= s < STALL[1]):4}, "
          f"active before {at(59.9):5}, at its end {at(61.99):5} | wait of a session: p50 {1000*pct(w,.5):5.0f}, p95 {1000*pct(w,.95):5.0f}, p99 {1000*pct(w,.99):5.0f} ms, longer than normal {100*sum(1 for x in w if x > normal + 0.1)/len(w):4.1f} %")
for name, rate, steps, pause in [("100 sessions/s, 7 steps, pauses of 5 s", 100, 7, 5.0), ("100 sessions/s, 20 steps, no pauses", 100, 20, 0.0)]:
    print(name)
    for model in ["schedule", "ours", "closed"]: run(model, rate, steps, pause)
