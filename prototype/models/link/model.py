# The requests of client.py, next to the server, with the model of a slow link instead of a real one:
#  - connecting takes a round trip, and every request (a write after a read) another one
#  - no more than a window is read per round trip. It starts at 10 segments and grows by what was read, as in TCP's slow start
#  - reading is limited to the bandwidth
# usage: model.py <address> <round trip in ms> <kbit/s down, 0 = no limit> <port> <sizes>
import socket, time, sys
MSS = 1448; LIMIT = 4 << 20
class Link:
    def __init__(s, rtt, down): s.rtt, s.down, s.window, s.free_at = rtt, down, 10 * MSS, 0.0
    def until(s, t):
        d = t - time.monotonic()
        if d > 0: time.sleep(d)
def get(c, n, link):
    t = time.monotonic(); time.sleep(link.rtt); c.sendall(b"GET /%d HTTP/1.1\r\nhost: x\r\n\r\n" % n)
    total, head, size = 0, b"", None; first = start = None; left = link.window
    while size is None or total < size:
        if left == 0: start += link.rtt; link.until(start); left = link.window
        d = c.recv(min(left, 262144)); now = time.monotonic()
        if first is None: first = start = now; link.free_at = now
        if size is None:
            head += d
            if b"\r\n\r\n" in head: size = len(head.split(b"\r\n\r\n", 1)[0]) + 4 + n
        total += len(d); left -= len(d); link.window = min(LIMIT, link.window + len(d))
        if link.down: link.free_at = max(link.free_at, now) + len(d) * 8.3 / (link.down * 1000); link.until(link.free_at)
    return time.monotonic() - t
rtt, down, port = float(sys.argv[2]) / 1000, float(sys.argv[3]), int(sys.argv[4])
for n in [int(x) for x in sys.argv[5:]]:
    for repeat in range(3):
        link = Link(rtt, down); c = socket.create_connection((sys.argv[1], port)); time.sleep(rtt); c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        a = get(c, n, link); b = get(c, n, link); time.sleep(0.05); d = get(c, n, link); c.close()
        print(n, round(a * 1e3, 1), round(b * 1e3, 1), round(d * 1e3, 1))
