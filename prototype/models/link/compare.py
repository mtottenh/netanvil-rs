# How close the model of a slow link comes to packets that are really delayed. Medians of three runs. usage: compare.py <directory>
import statistics, sys
def load(name):
    rows = {}
    for line in open(f"{sys.argv[1]}/{name}"):
        size, *times = line.split()
        rows.setdefault(int(size), []).append([float(t) for t in times])
    return {(size, k): statistics.median(r[k] for r in runs) for size, runs in rows.items() for k in range(3)}
near = total = 0
for i in range(1, 7):
    link = open(f"{sys.argv[1]}/link{i}").read().split()
    model, packets = load(f"model{i}"), load(f"packets{i}")
    for (size, k), real in packets.items():
        off = model[size, k] / real - 1
        total += 1
        near += abs(off) <= .04
        if abs(off) > .04:
            print(f"round trip {link[0]} ms, {link[1]} kbit/s, {size} bytes, request {k + 1}: {model[size, k]:.0f} instead of {real:.0f} ms ({100 * off:+.0f} %)")
print(f"{near} of {total} times are within 4 %")
