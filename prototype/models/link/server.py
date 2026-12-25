# Answers GET /<n> with n bytes. usage: server.py <address> <port>
import socket, threading, sys
def serve(c):
    c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    b = b""
    while True:
        while b"\r\n\r\n" not in b:
            d = c.recv(65536)
            if not d: return
            b += d
        head, b = b.split(b"\r\n\r\n", 1)
        n = int(head.split(b" ")[1].strip(b"/"))
        c.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: %d\r\n\r\n" % n + b"x" * n)
s = socket.create_server((sys.argv[1], int(sys.argv[2])), backlog=512); s.setsockopt(socket.IPPROTO_TCP, socket.TCP_CONGESTION, b"cubic")
while True:
    c, _ = s.accept(); threading.Thread(target=serve, args=(c,), daemon=True).start()
