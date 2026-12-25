# Three requests on each connection: at once, right after the response, and after a pause. Prints how long each took, in ms.
# usage: client.py <address> <port> <sizes>
import socket, time, sys
def get(c, n):
    t = time.monotonic(); c.sendall(b"GET /%d HTTP/1.1\r\nhost: x\r\n\r\n" % n); b = b""; first = None
    while b"\r\n\r\n" not in b:
        b += c.recv(65536)
        if first is None: first = time.monotonic()
    got = len(b.split(b"\r\n\r\n", 1)[1])
    while got < n: got += len(c.recv(262144))
    return first - t, time.monotonic() - t
for n in [int(x) for x in sys.argv[3:] for _ in range(3)]:
    t = time.monotonic(); c = socket.create_connection((sys.argv[1], int(sys.argv[2]))); c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); conn = time.monotonic() - t
    a = get(c, n); b = get(c, n); time.sleep(0.05); d = get(c, n)
    print(n, round(a[1]*1e3,1), round(b[1]*1e3,1), round(d[1]*1e3,1))
    c.close()
