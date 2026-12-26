netanvil-protocols(7)

# NAME

netanvil-protocols - protocol support and protocol-specific flags for netanvil-cli

# DESCRIPTION

*netanvil-cli* dispatches to a protocol-specific executor based on the URL
scheme passed to *--url*. This page documents the supported protocols, the
flags each one recognises, and the shared payload/framing/mode system.

# URL SCHEMES

Each URL scheme selects an executor:

- *http://* and *https://* -- HTTP/1.1, HTTP/2 (via ALPN), or HTTP/2 cleartext
- *tcp://HOST:PORT* -- raw TCP with configurable framing
- *udp://HOST:PORT* -- UDP datagrams
- *dns://HOST:PORT* -- DNS queries
- *redis://HOST:PORT* -- RESP protocol

Multiple *--url* arguments select round-robin across targets.

For *tcp*, *udp*, *dns* and *redis*, a host name stands for a single address: the
first IPv4 address that the resolver returns, or the first IPv6 address if there
are no others. It is looked up when the test starts. To test several addresses,
give a *--url* for each. For *http* and *https*, see *--dns-mode*.

# HTTP OPTIONS

*--method* _METHOD_
	HTTP method: _GET_, _POST_, _PUT_, _DELETE_, etc. Default: _GET_. Methods
	are case-sensitive, so these have to be in upper case. Any other name is
	sent as it is.

*--http-version* _VERSION_
	_1.1_, _2_, _2c_ or _auto_. Default: _1.1_.
	With _2_, every request uses HTTP/2. For an _https://_ target, a server that
	does not agree to that is an error. For an _http://_ target, HTTP/2 is
	spoken without encryption and without asking (h2c, prior knowledge), as with
	_2c_. With _auto_, an _https://_ target chooses between HTTP/2 and
	HTTP/1.1, and an _http://_ target gets HTTP/1.1. All HTTP/2 requests of a core to one target share a
	connection.

*-H*, *--header* _NAME: VALUE_ (repeatable)
	Add a header to every request. Example:
	_-H 'Authorization: Bearer abc123'_.

*--connection-policy* _POLICY_
	Default: _keepalive_.

	_keepalive_: reuse connections across requests. _always-new_:
	open a fresh connection per request and close it afterwards. _no-reuse_:
	open a fresh connection per request and leave the old ones open, which
	needs a high file descriptor limit and cannot be combined with
	*--max-connections*; for TCP and Redis the same as _always-new_. _mixed_: reuse a fraction controlled by
	*--persistent-ratio*. For https:// targets, _always-new_ and _no-reuse_ do
	a full TLS handshake every time. To measure resumed handshakes, use
	_mixed_ with *--persistent-ratio* _0_ instead.

*--persistent-ratio* _FRACTION_
	For *mixed* policy only: fraction (0.0-1.0) of requests that reuse
	existing connections. Default: _0.7_.

*--conn-lifetime* _SPEC_
	Connection lifetime distribution -- how many requests per connection
	before closing. Accepts:

	- _fixed:100_
	- _uniform:50,200_
	- _normal:100,20_ (mean, stddev)

	Default: unlimited. The last request on an HTTP/1.1 connection
	has a _Connection: close_ header. HTTP/2 requests share a connection until
	it has carried this many, and later ones share the next. A connection
	carries fewer if *--persistent-ratio* is below _1_, if the server closes
	it, or if a request on it fails or asks to close it.

*--bandwidth* _LIMIT_
	Bandwidth cap for modem-speed simulation. Throttles TCP reads to create
	real server-side backpressure. Accepts human-friendly values
	(_56k_, _384k_, _1m_, _10m_) or raw bps (_56000_).

*--payload* _TEXT_, *--payload-hex* _HEX_, *--payload-file* _PATH_
	Body of every request. The text is sent as it is. Set the Content-Type
	with *-H*. Not together with a plugin.

*--track-header* _NAME_ (repeatable)
	Count how often each value of this response header occurs.

*--check-md5*
	Compare the body of each response with its Content-MD5 header.

*--timeout* _DURATION_
	Per-request timeout. Default: _30s_ for HTTP, TCP and Redis, _5s_ for
	UDP and DNS. With these two, nothing else tells that a datagram got lost.

*--connect-timeout* _DURATION_
	Limit on opening a connection: name resolution, TCP connect and TLS
	handshake together. Default: _5s_. A request that runs into it counts as
	timed out, not as refused.

*--max-connections* _N_
	Connections per core and target, for HTTP, TCP and Redis. A request that
	finds all of them busy waits for one, and the wait is part of its
	latency, but not of its service time. The result says how long
	requests waited, and that there were too few connections if this took
	longer than the target needed to answer. That does not mean
	that the target is not at fault: a faster one would have ended the
	waits as well. If its mean service time is much higher than the usual
	one, look for pauses and slow requests first. If a request waits for most of the request timeout, it may fail with a
	client-side error rather than as a timeout of the target. The streams of
	an HTTP/2 connection are limited by the server instead, so waiting for one
	counts as time that the server took. _0_ = unlimited. Default: unlimited
	for HTTP, _100_ for TCP and Redis.

*--tcp-fast-open*
	Send the first data of a connection together with the SYN. For HTTP, TCP
	and Redis. See *TCP FAST OPEN* below.

*--dns-mode* _MODE_
	Which addresses of the target to connect to: _v4_ or _v6_ only, or
	_prefer-v4_ or _prefer-v6_ to try those first. Default: as resolved.
	That is all of them, in the order of the resolver.

*--target-ca* _PATH_
	PEM file with the CA certificates to trust for https:// targets, instead
	of those of the system.

*--target-cert* _PATH_, *--target-key* _PATH_
	PEM files with a client certificate and its private key.

*--target-sni* _NAME_
	Name to send as SNI and to expect in the certificate, instead of the
	host in the URL. The Host header stays the same.

*--target-insecure*
	Do not verify certificates.

*--target-ciphers* _LIST_
	Cipher suites to offer, in OpenSSL syntax.

*--target-no-resumption*
	Make a full handshake for every connection.

The *--target-* files are read by the command that starts the test and sent to
the agents with it. Those connections are always encrypted.

TLS connections to targets use TLS 1.2 or 1.3 with ECDHE key exchange and
AES-GCM or ChaCha20-Poly1305. Targets that only offer TLS 1.0 or 1.1, CBC cipher
suites, or key exchange without ECDHE (RSA or DHE) cannot be tested: the
handshake fails.

For the key exchange, X25519 is offered first, then P-256, then P-384. A new
connection starts with a key for X25519. A server that wants another group has to
ask for its key, which takes one more round trip. With TLS 1.3 and without
*--target-no-resumption*, later connections start with the group that the server
took. A target that prefers P-384 itself, as servers with current versions of
rustls do, asks for this round trip also from other clients that have no key for
P-384 in their first message. With *--target-no-resumption* it does so for every
connection.

*--error-threshold* _CODE_
	HTTP status codes >= this value count as errors. _0_ = transport errors
	only. Default: _400_.

Details of what counts as a failure, and what is counted:

- A response may arrive before the request is sent completely, for example a
  413. The request is then a success. The rest of its body is still sent for
  250 ms, and then the connection is closed. What is sent after the response
  counts towards the bytes sent of the next request on that connection, if there
  is one.
- A response without a length ends with the connection. Over TLS, the server
  must announce that with close_notify, or the response counts as cut off.
- A server that closes an idle connection may do that just when a request is written
  to it. The request then counts as "exchange failed". It is not repeated,
  because the server may have processed it. A test that shows such errors now and
  then uses its connections less often than the server expects: set the keep-alive
  timeout of the server to more than the time between two requests on a connection.
- The head of a response is limited to 100 headers and about 400 KiB with HTTP/1,
  and to 16 KiB with HTTP/2, where the names, the values and 32 bytes for each header
  count. A response with more is a failure.
- A request that an HTTP/2 server did not process, because it ended the
  connection, is sent again on another one, up to 32 times. One that it refuses
  (REFUSED_STREAM) is sent again twice, after 10 and 100 ms, so such a server
  can see up to three times the configured rate. The time all of this takes is
  part of the latency.

# TCP OPTIONS

TCP targets (_tcp://HOST:PORT_) use the payload and framing system described
in *PAYLOADS* and *FRAMING* below. They also accept *--mode*, *--no-response*,
and request/response size distributions for the multi-mode wire protocol used
by *netanvil-test-server*(1).

The connection limit applies per core and target. All targets together are
limited to the core's share of half the open files limit (*ulimit -n*), whose
soft limit is raised to the hard limit at startup. A request that finds all
connections busy waits for one, and the wait is part of its latency, but not of its
service time. If it gets one so late that the reply would probably not arrive within *--timeout*, it is not
sent and fails with a client-side error. Sent all the same, it would time out and
cost the connection, and with more requests than the connections can carry, hardly
any would be answered. Like a timeout, it counts as slower than all requests that
were answered.

How long a reply takes is judged by the last 15 of a sample from the same target,
if there were at least three within 10 seconds: half of them took no longer. The
sample is one request at a time, so a pause of the target, which delays all
requests at once, hardly counts. A request needs that much time and a little more.
In doubt it is sent. To notice when a server becomes slower, a request that has
only just begun to wait gets the next free connection now and then, when others
got no reply.

A request that was sent after a wait and timed out counts as a timeout of the
target if it had at least half of *--timeout* and as much as other requests
needed, or if the target has answered later requests. If it was sent before enough
replies were known, it must have had a little more than others needed. Otherwise it
counts as a client-side error. If the target has answered nothing for one and a
half times *--timeout*, or longer if its replies take more than a quarter of
*--timeout*, all requests that waited count as timeouts of the target, whether they
got a connection or not. All of this also applies to Redis and HTTP.

Running out of local
ports or file descriptors is reported as a client-side error as well.

*--connection-policy* and *--tcp-fast-open* work as for HTTP.

_TCP_NODELAY_ is set on connections in modes where requests wait for replies. It
is not set for *stream* and *bidir*, where it would send every chunk in a packet
of its own and only cost throughput.

## Test modes (--mode)

*echo* (default)
	Send payload, read echoed response, measure round-trip. With *raw*
	framing, the response has to be as long as the request. A shorter or
	longer one is an error that says how many bytes arrived.

*rr*
	Request-response mode: send request, read response of a potentially
	different size. See *--request-size* and *--response-size*.

*crr*
	Like *rr*, with a new connection for each request. This leaves nothing to
	*--connection-policy* and *--conn-lifetime*, which are errors here.

*stream*
	Write-only: each request sends *--request-size* bytes. Measures outbound
	throughput.

*maerts*
	Read-only (reverse of stream): each request reads *--response-size*
	bytes.

*bidir*
	Concurrent read and write.

## TCP-specific flags

*--mode* _MODE_
	One of the test modes above. Default: _echo_.

*--request-size* _SPEC_
	Bytes to send per request, in all modes but *echo* and *maerts*. See
	*SIZE DISTRIBUTIONS* below. Default: the size of the payload, or _65535_
	for *stream* and *bidir* without a payload.

*--response-size* _SPEC_
	Bytes to receive per request, in all modes but *echo* and *stream*.
	Default: the request size, or _65535_ for *maerts*.

	With a plugin, the default request size is that of the payload it
	generates. As this is not known in advance, *rr* and *crr* need
	*--response-size* or *--request-size*, and *bidir* reads _65535_ bytes.

	A test that would neither send nor receive anything is an error.

	In *rr* mode with sizes that vary, each request carries a 6-byte prefix
	with its sizes, which requires a *netanvil-test-server*(1) of the same or
	a later version. An older one is reported as such.

*--no-response*
	Fire-and-forget: don't wait for a response. For UDP, and for TCP in
	*echo* mode.

*--latency-us* _MICROSECONDS_
	Request server-side latency injection (requires v2 protocol header
	support on the server). The server inserts a delay before each response.
	For the modes *rr*, *crr* and *maerts*.

*--error-rate* _PER_10000_
	Request server-side error injection rate. The server truncates responses
	at this rate, causing client-side errors. For the modes *rr* and *crr*.

# UDP OPTIONS

UDP targets (_udp://HOST:PORT_) accept the same payload flags as TCP.
*--no-response* is especially useful for pure-send UDP workloads.

Datagrams contain exactly the configured payload. A request that expects a reply
has a socket to itself until the reply arrives. A datagram without a reply within
*--timeout* is counted as lost. At the end of the test, so is one without a reply
when *--drain-timeout* expires. The summary shows the resulting packet loss.

The number of requests that can wait for a reply is limited by the number of
sockets (see *--udp-max-sockets*) and by *--max-in-flight*. To make room for
others when there are too many, a request may be given up once a request sent
*--udp-loss-timeout* later has been answered, and it has waited well beyond the
usual time, because its own reply is then unlikely to come. After a pause of the
target, the later request must have been sent when the target was back. This is a
client-side error. Whether such a datagram was lost is not known, so packet loss is shown as a
range: from none of them to all of them. A server that is slow but answers in
order is not cut off. While a server does not answer at all, a request is given up
now and then to notice when it comes back: one per *--udp-loss-timeout*, or up to
16 if the server usually answers fast.

When all sockets are taken, further requests wait for one, and the wait is part
of their latency, but not of their service time. They fail with a client-side error after twice the
*--udp-loss-timeout*, or when they get a socket so late that a reply is not to be
expected within *--timeout*. How long it may take is judged by some hundred of the
latest replies from the same target: as long as the slowest of them, except for a
single one that took longer than all others, or several if a pause of the target
delayed them together. A request is only sent if it has that much time and a little
more. As long as too few replies are known, it is sent in any case.

This has two limits. If the target pauses again and again and gets few requests in
between, its pauses count as the usual reply time, and requests that waited for the
end of one are given up: with 100 requests per second, 10 sockets and a pause of
1.2 s every 3 s, about a sixth of them. The report says how many are missing in the
latencies. And if a target is slow and overloaded from the start, the first
requests that waited are sent with too little time for the reply. They count as
given up, so *Packet loss* shows a range although nothing was lost.

While lost requests hold all sockets, many others can queue up. To send all of
them once there is room could be more than the server can take, even if the rate
of the test is not. So if at some time far more requests in a row were lost than
the server usually loses, only as many of the queue are sent as were answered in
that time. The others fail at once with the same client-side error, as if they had
waited too long. That is also so if the server could have taken them all, which
cannot be known. They count neither as errors of the server nor as lost, and if
they are many, the test reports that it had too few connections. Their latency
would have been high, but the percentiles do not contain it: the report says how
many are missing. In *--require*, they count as slower than all others.

This does not happen if each request is lost at random with the same probability,
unless that is about 30 % or more: then the start of a test can look like an
outage, and some requests of the first seconds are refused. But networks often
lose several datagrams in a row, and each such burst can look like an outage. If
sockets are scarce, so that requests queue up, that can refuse requests again and
again and end in "too few connections". With more sockets than wait for a reply at
any time (*--udp-max-sockets*), nothing queues up, and no request is refused.

With fewer than 20 sockets, a test near the limit of the server may not get back
to its rate after an outage that is clearly longer than *--udp-loss-timeout*, and
with six or fewer not even after a shorter one. More sockets help.

After the load generator was held up for a second or more, _raw_ matching and DNS
may not get back to the full rate, although the server answers. This happens if
the load generator is short of CPU time, above all if the server is near its limit
too: far more requests then wait for a socket than can get one in time, and
handling them takes the time that is needed to send others. The number of errors
keeps growing in the progress lines. In the result, *Total errors* is much higher
than the number of lost datagrams in *Packet loss*, as most requests were not
sent, *Total delay* has a maximum of about the length of the pause, and the
assessment says that there were too few connections. Set *--max-in-flight* a
little higher than *--udp-max-sockets*, so that only a few requests can wait, or
use more *--cores* or a lower rate. The limit has a price: of a short burst, it
also drops requests that would have got a socket in time. For UDP, *--udp-matching
sequenced* helps as well if the server supports it: it needs no socket per
request, so nothing queues up for one.

A datagram that was sent after such a wait and got no reply is counted as lost if
it had as much time as others needed, and at least half of *--timeout*. If it was
sent before enough replies were known, that is a little more than others needed. If
it had less, the target must have answered later ones when the reply was
overdue, or nothing at all for longer than *--timeout*. Otherwise the datagram was
given up, because the target may have paused or become slower.

To notice when a server answers some requests much more slowly than others, a few
of those that waited get nearly all of *--timeout* when others got no reply. They
are selected at random. Until one of them shows it, slow replies are taken for lost
ones. If they are rare, that can last, and the lower end of the packet loss is too
high: at most by the share of the slow replies, provided that the load generator
keeps up. This only happens while requests have to wait for a socket. If it does not
keep up, the lower end can be further off. So do not rely on it if the result has a
*Backpressure* line, or if the assessment advises to add more cores or nodes.

If datagrams get lost and a few replies are also very slow, a lost request keeps its
socket for nearly all of *--timeout*, as its reply could still come. With too few
sockets much less is sent than *--rps* asks for. Then *Total errors* is much higher
than the number of lost datagrams, *Packet loss* is about far fewer datagrams than
there were requests, and the assessment says that there were too few
connections, or sometimes "SERVER SATURATED". Raise *--udp-max-sockets*, or use more
*--cores*: besides those for answered requests, it takes about as many sockets as
datagrams get lost within *--timeout*, and some to spare. A shorter
*--udp-loss-timeout* also lets more requests be sent, but makes the range of the
packet loss much wider.

At a very high loss, with too few sockets, the same can happen without slow replies:
the requests selected at random keep their sockets for up to the whole *--timeout*,
and much less is sent. More sockets or a shorter *--timeout* help.

When *--max-in-flight* is reached, requests are not sent. This happens if more
than that number get lost within the *--udp-loss-timeout*: with the default limit
of at most 4096 per core, at more than about 4000 lost datagrams per second and
core, or when a server does not answer for a while. Once an outage has lasted for
the *--udp-loss-timeout*, sending resumes soon after it ends. If more get lost all
the time, lower *--udp-loss-timeout* or raise *--max-in-flight*. With _raw_
matching, each request in flight needs a socket, so beyond 4096 per core
*--udp-max-sockets* has to be raised as well.

These limits are shared by all targets. A target that never answers takes up
nearly all of them, even among healthy ones: a core then sends about
*--max-in-flight* divided by *--timeout* requests per second to it, some 800 with
the defaults, and no more than that to each of the others. Remove such a target
from the test.

*--udp-matching* _MODE_
	How replies are matched to requests. Default: _raw_.
	- _raw_: one socket per request in flight, works with any service.
	  A duplicated reply that arrives while the next request uses the socket
	  is taken for its reply, and hides if that one gets lost. When there are
	  more replies than requests, a warning says so, and the upper end of the
	  packet loss is raised by their number. This is no upper limit: a
	  duplicate that hides a loss is not noticed, so more can be lost than
	  that, above all if few sockets are used again and again. The loss of a
	  network that duplicates datagrams can only be measured with _sequenced_
	  matching.
	- _sequenced_: datagrams start with an 8-byte sequence number (so payloads
	  can have up to 65499 bytes), which the
	  server has to return at the start of its reply, as an echo server
	  does. Needs only one socket per target, and recognises late and
	  duplicate replies.

	With _raw_ matching, the socket of a request without a reply is closed, so a
	late reply finds nobody. Its local port is avoided for 5 seconds, unless
	most local ports were closed in that time. If a reply is later than that,
	or no other port was found, a new socket can have the same port. The request on that socket then seems to be answered
	too early. So does each later one, until the socket is idle when the reply to
	the one before arrives. This is only frequent if many requests time out before
	their replies arrive. It can also raise the lower end of the packet loss a
	little.

*--udp-max-sockets* _N_
	Maximum number of sockets per core with _raw_ matching. Default: the
	core's share of half the open files limit or of nine tenths of the local
	ports, at most _4096_. Whichever is less counts. See *ulimit -n* and
	_net.ipv4.ip\_local\_port\_range_.

*--udp-loss-timeout* _DURATION_
	How long a request can count on getting its reply when there is no room
	for others. Default: _1s_.

The last two are for requests that expect a reply.

# DNS OPTIONS

DNS targets (_dns://HOST:PORT_) issue DNS queries and measure response time.
Queries without a response are counted as lost or given up, as described for UDP
above, with the default limits.

*--dns-domains* _LIST_
	Comma-separated list of domain names to query. Queries are issued
	round-robin across the list. With several servers, each one is asked for
	every name. Default: _example.com_.

*--dns-query-type* _TYPE_
	Query type: _A_, _AAAA_, _MX_, _CNAME_, _TXT_, _NS_, _SOA_, _PTR_,
	_SRV_, or _ANY_. Default: _A_.

*--dns-no-recursion*
	Do not set the flag that asks the server to query others (RD).

A response has to carry the transaction ID and the question of the query. Other
datagrams are ignored; if nothing else arrives until the timeout, the error says
why they were not accepted.
Response codes other than NOERROR and NXDOMAIN, such as SERVFAIL and REFUSED,
count as errors. Truncated responses are requested again over TCP.
Each takes a connection and a local port of its own, which cannot be used again
for a minute. If they run out, the requests fail as errors of the client; use
more target addresses or a lower rate.

# REDIS OPTIONS

Redis targets (_redis://HOST:PORT_) are sent one command per request.

*--redis-command* _NAME_
	The command. Default: _PING_.

*--redis-arg* _ARG_ (repeatable)
	An argument of the command. *--redis-command* _SET_ *--redis-arg* _key_
	*--redis-arg* _"a value"_ sends a command with two arguments.

*--redis-db* _N_
	Database to select on each connection.

*--redis-password-file* _PATH_
	File with the password (AUTH). Without this option, the environment
	variable _NETANVIL_REDIS_PASSWORD_ is used if it is set. There is no
	option for the password itself, because other users of the machine could
	see it. A leader sends it to its agents over an encrypted connection.
	It is neither logged nor stored.

# TCP FAST OPEN

With *--tcp-fast-open*, HTTP, TCP and Redis tests open connections as RFC 7413
describes. The first data leaves together with the SYN, which saves a round trip:

- _http://_, TCP and Redis: the first request. With a password or a database, it
  is AUTH or SELECT.
- _https://_: the start of the TLS handshake.

This only matters for new connections, so use it with *--connection-policy*
_always-new_ or _mixed_, or with *--mode* _crr_.

The kernels of both sides have to allow it in _net.ipv4.tcp_fastopen_: _1_ for
clients, _2_ for servers, _3_ for both. A test is refused on a machine that does
not allow it for clients. The server program has to ask for it as well.

A server hands out a cookie on the first connection, which is therefore opened as
usual. The kernel keeps cookies by the address of the server, for all programs. The
results say on how many connections the data was accepted, of those on which a
request was answered, and why not on the others:

- _had no cookie_: normal at the start of a test. If it is most of them, the server
  does not support Fast Open.
- _ignored by the server_: it does not accept the cookie, or has too many
  such connections waiting. The data was sent again after the handshake.
- _lost on the way_: the SYN was sent again without data. Something between the
  two may drop SYNs that have some.

With a cookie, nothing is waited for when connecting, so some things look different:

- The round trip of the TCP handshake is part of the TLS handshake or of the time
  to first byte, and the time to connect in the event log is next to nothing.
- For _http://_ targets, *--connect-timeout* does not cover the handshake.
  *--timeout* does.
- If a host has several addresses and the first one refuses, the request fails
  instead of trying the next one.

A SYN can arrive twice, and then the server acts on the request in it twice. Keep
that in mind for requests that change something.

It cannot be combined with *--no-response*, *--mode* _stream_ and _bidir_: without
a reply to wait for, nobody would learn that the server had refused the connection.

# PAYLOADS

TCP and UDP accept one of the following payload sources. For HTTP, they give the
body of the requests.

*--payload* _STRING_
	UTF-8 string payload. For TCP and UDP, _\\r_, _\\n_ and _\\t_ stand for
	control characters.

*--payload-hex* _HEX_
	Hex-encoded bytes, e.g. _deadbeef_ for the four bytes 0xDE 0xAD 0xBE
	0xEF.

*--payload-file* _PATH_
	Read the payload from a file. Useful for large or binary payloads.

# FRAMING

TCP targets support pluggable framing:

*--framing* _MODE_
	Default: _raw_.

	- *raw*: no framing. A response ends after as many bytes as
	  were sent, so this only suits echo servers.
	- *length-prefix:1*, *length-prefix:2*, *length-prefix:4*: prefix each
	  frame with a big-endian length of 1, 2, or 4 bytes.
	- *delimiter*: frames are separated by *--delimiter* bytes.
	- *fixed:N*: every frame is exactly _N_ bytes. Shorter payloads are padded
	  with zeros.

	A payload that the framing cannot represent is an error: longer than the
	length prefix or the fixed size allows, or containing the delimiter. If a
	plugin returns one, only that request fails.

*--delimiter* _BYTES_
	Delimiter for *delimiter* framing. Backslash escapes accepted
	(_\\r\\n_, _\\n_, _\\0_). Default: _\\r\\n_.

*--max-response-bytes* _N_
	For *length-prefix* and *delimiter*: a longer response is an error.
	Default: _134217728_. That is 128 MiB. Responses are discarded while they
	arrive, so long ones take no memory, unless a plugin asks for their bodies.
	The limit finds servers that use another framing: text taken for a 4-byte
	length is longer than the default.

# BYTES SENT AND RECEIVED

For TCP, Redis, DNS and UDP, the numbers of bytes include everything that was
written to and read from a connection or socket, also by requests that failed or
timed out. So they include the framing and its padding, what *--mode* tells the
server about sizes, the numbers of _sequenced_ datagrams and the whole RESP
message, but no headers of UDP, TCP or lower layers. For HTTP, they include request
and status lines, headers, the framing of chunked bodies and the frames of HTTP/2, but
nothing that TLS adds. In plugins and the event log, _response_size_ is the size of
the body for HTTP.

These are missing:

- requests that were still unfinished at the end of the test
  (_abandoned-requests_)
- responses that nobody waits for and that arrive after the last request on
  their connection (*--no-response*, *--mode sink* and *bidir*), or for UDP, all
  of them
- the commands that prepare a Redis connection (AUTH and SELECT)
- what an HTTP server sends on a connection after the last request on it, such as an
  answer that comes after the timeout

Bytes count as sent when the kernel has taken them, or for HTTP, when they are in
a buffer in front of it. If a request times out while it is written, or the
connection breaks, the server may have got less.

# SIZE DISTRIBUTIONS

*--request-size* and *--response-size* accept either a bare integer or
distribution syntax:

- *1200* -- fixed 1200-byte payload (shorthand for *fixed:1200*).
- *fixed:1200* -- explicit fixed size.
- *uniform:200,1500* -- uniformly sampled between 200 and 1500 bytes.
- *normal:800,200* -- normally distributed, mean 800, stddev 200.
- *weighted:200@30,1200@50,1500@20* -- discrete mixture; 30% 200B, 50% 1200B,
  20% 1500B. Weights need not sum to 100.

# EXAMPLES

HTTP POST with a JSON body:

	netanvil-cli test --url https://api:8443/login --method POST -H 'Content-Type: application/json' --payload-file body.json

TCP request-response against the test server:

	netanvil-cli test --url tcp://target:9000 --mode rr --request-size fixed:128 --response-size uniform:512,4096

UDP fire-and-forget:

	netanvil-cli test --url udp://target:9001 --payload 'ping' --no-response

DNS A-record load:

	netanvil-cli test --url dns://10.0.0.53:53 --dns-domains example.com,example.org --dns-query-type A

# SEE ALSO

*netanvil-cli-test*(1), *netanvil-cli-leader*(1), *netanvil-rate-control*(7),
*netanvil-test-server*(1)
