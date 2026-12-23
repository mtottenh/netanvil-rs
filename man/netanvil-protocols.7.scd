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

# HTTP OPTIONS

*--method* _METHOD_
	HTTP method: _GET_, _POST_, _PUT_, _DELETE_, etc. Default: _GET_. Methods
	are case-sensitive, so these have to be in upper case. Any other name is
	sent as it is.

*--http-version* _VERSION_
	_1.1_ (default), _2_ (h2 over TLS), _2c_ (h2 cleartext), or _auto_ (ALPN
	negotiation). Default: _1.1_. With _2_, a server that does not agree to
	HTTP/2 is an error. All HTTP/2 requests of a core to one target share a
	connection.

*-H*, *--header* _NAME: VALUE_ (repeatable)
	Add a header to every request. Example:
	_-H 'Authorization: Bearer abc123'_.

*--connection-policy* _POLICY_
	_keepalive_ (default): reuse connections across requests. _always-new_:
	open a fresh connection per request and close it afterwards. _no-reuse_:
	open a fresh connection per request and leave the old ones open, which
	needs a high file descriptor limit and cannot be combined with
	*--max-connections*. _mixed_: reuse a fraction controlled by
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

	Omit for unlimited lifetime.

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
	Per-request timeout. Default: _30s_.

*--connect-timeout* _DURATION_
	Limit on opening a connection: name resolution, TCP connect and TLS
	handshake together. Default: _5s_.

*--max-connections* _N_
	Connections per core and target, for HTTP and TCP. A request that finds
	all of them busy waits for one, and the wait is part of its latency. If
	most of the request timeout is spent waiting, the request fails with a
	client-side error rather than as a timeout of the target. _0_ =
	unlimited. Default: unlimited for HTTP, _100_ for TCP.

*--dns-mode* _MODE_
	Which addresses of the target to connect to: _v4_ or _v6_ only, or
	_prefer-v4_ or _prefer-v6_ to try those first. Default: all, in the
	order of the resolver.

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
the agents with it. A leader refuses to send a private key to agents over
unencrypted connections; see *netanvil-cli-leader*(1).

TLS connections to targets use TLS 1.2 or 1.3 with ECDHE key exchange and
AES-GCM or ChaCha20-Poly1305. Targets that only offer TLS 1.0 or 1.1, CBC cipher
suites, or key exchange without ECDHE (RSA or DHE) cannot be tested: the
handshake fails.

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

## Test modes (--mode)

*echo* (default)
	Send payload, read echoed response, measure round-trip.

*rr*
	Request-response mode: send request, read response of a potentially
	different size. See *--request-size* and *--response-size*.

*crr*
	Like *rr*, with a new connection for each request.

*stream*
	Write-only: each request sends *--request-size* bytes. Measures outbound
	throughput.

*maerts*
	Read-only (reverse of stream): each request reads *--response-size*
	bytes.

*bidir*
	Concurrent read and write.

## TCP-specific flags

*--request-size* _SPEC_
	Bytes to send per request, in all modes but *echo* and *maerts*. See
	*SIZE DISTRIBUTIONS* below. Default: the size of the payload, or _65535_
	for *stream* and *bidir* without a payload.

*--response-size* _SPEC_
	Bytes to receive per request, in all modes but *echo* and *stream*.
	Default: the request size, or _65535_ for *maerts*.

*--no-response*
	Fire-and-forget: don't wait for a response. Useful for UDP or TCP write
	benchmarks.

*--latency-us* _MICROSECONDS_
	Request server-side latency injection (requires v2 protocol header
	support on the server). The server inserts a delay before each response.

*--error-rate* _PER_10000_
	Request server-side error injection rate. The server truncates responses
	at this rate, causing client-side errors.

# UDP OPTIONS

UDP targets (_udp://HOST:PORT_) accept the same payload flags as TCP.
*--no-response* is especially useful for pure-send UDP workloads.

# DNS OPTIONS

DNS targets (_dns://HOST:PORT_) issue DNS queries and measure response time.

*--dns-domains* _LIST_
	Comma-separated list of domain names to query. Queries are issued
	round-robin across the list. Default: _example.com_.

*--dns-query-type* _TYPE_
	Query type: _A_, _AAAA_, _MX_, _CNAME_, _TXT_, _NS_, _SOA_, _PTR_,
	_SRV_, or _ANY_. Default: _A_.

*--dns-no-recursion*
	Do not set the flag that asks the server to query others (RD).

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
	see it. A leader sends it to its agents, unencrypted unless mTLS is used.
	It is neither logged nor stored.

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
	- *raw*: no framing; bytes flow both ways unstructured (default).
	- *length-prefix:1*, *length-prefix:2*, *length-prefix:4*: prefix each
	  frame with a big-endian length of 1, 2, or 4 bytes.
	- *delimiter*: frames are separated by *--delimiter* bytes.
	- *fixed:N*: every frame is exactly _N_ bytes.

*--delimiter* _BYTES_
	Delimiter for *delimiter* framing. Backslash escapes accepted
	(_\r\n_, _\n_, _\0_). Default: _\r\n_.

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
