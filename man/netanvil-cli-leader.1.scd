netanvil-cli-leader(1)

# NAME

netanvil-cli-leader - run a one-shot distributed netanvil test leader

# SYNOPSIS

*netanvil-cli* *leader* _--workers HOST:PORT,..._ _--url URL_ [_OPTIONS_]++
*netanvil-cli* *leader* _--workers HOST:PORT,..._ _--plugin PATH_ [_OPTIONS_]

# DESCRIPTION

Coordinates a one-shot distributed load test across a fleet of agent nodes
(see *netanvil-cli-agent*(1)). The leader partitions the target RPS across
agents, pushes an identical test configuration to each, collects per-agent
metrics, and prints an aggregated summary when the test completes.

Rate control decisions are made centrally by the leader and broadcast to
agents each tick, so *adaptive* mode operates on the aggregate
system response rather than per-agent.

Every agent has to take part. If an agent cannot be reached or rejects the
test, the test is stopped on the others and the command fails with an error that
names the agent and the reason.

For a long-running daemon with an HTTP API and test queue, see
*netanvil-cli-leader-server*(1).

# REQUIRED OPTIONS

*--workers* _HOSTS_
	Comma-separated list of agent addresses (_host:port_). At least one is
	required. Example: _agent1:9090,agent2:9090,agent3:9090_.

*--url* _URL_ (repeatable)
	Target URL(s). Required unless *--plugin* is specified. Without *--url*,
	the plugin has to return complete HTTP URLs of its own. Scheme selects the
	protocol -- see *netanvil-protocols*(7).

# PLUGIN OPTIONS

*--plugin* _PATH_
	Path to a plugin script (_.lua_, _.rhai_, _.js_, _.py_, _.wasm_). The plugin is read
	locally and pushed to every agent before the test starts.

*--plugin-type* _TYPE_
	_hybrid_, _lua_, _rhai_, _wasm_, _js_, _python_, or _auto_. Default: _auto_.
	Agents only accept _js_ if their operator allows it, and _python_ if they were
	built with it, see *netanvil-cli-agent*(1).

*--plugin-load-timeout* _DURATION_
	Time that loading the plugin, including its *init* function, may take, at
	most _60s_. If it takes longer, the test does not start. Default: _10s_.

*--plugin-call-timeout* _DURATION_
	Time that a single call of a plugin function may take, at most _10s_. If
	generating a request takes longer, the request is not sent and counts as
	a generator error. Default: _1s_. Not for _hybrid_ plugins, which are only
	called when they are loaded.

*--plugin-memory* _MIB_
	Memory for each instance of the plugin, of which there is one per core:
	_16_ to _2048_. Default: _128_.

Agents refuse tests that ask for more than their operator allows, by default
_30s_, _5s_ and a share of the memory, see *netanvil-cli-agent*(1). An agent
loads the plugin twice, to check it and then on its cores, and has 30 seconds
for both together.

# TEST DURATION AND RATE

*--rps* _N_
	Target requests per second, *total across all agents*. Each agent gets a
	share in proportion to its I/O workers. Default: _100_.

	All agents together send as many requests as one node would. But if an
	agent falls behind, others take over a part of its rate during the test.
	The agents learn of that one after the other, so in the end there can be
	a few more or fewer requests. For an exact number, use *--max-requests*.

*--duration* _DURATION_
	Test duration. Default: _10s_.

*--rate-mode* _MODE_
	_static_, _step_ or _adaptive_. Default: _static_. See
	*netanvil-rate-control*(7).

*--scheduler* _DISCIPLINE_
	_constant_, _poisson_ or _poisson:SEED_. Default: _constant_. See
	*netanvil-rate-control*(7).

Rate-mode flags are documented in full in *netanvil-rate-control*(7):

	*--steps*, *--min-rps*, *--max-rps*, *--limit*, *--latency-limit*,
	*--error-rate-limit*, *--setpoint*, *--latency-setpoint*, *--gains*,
	*--autotune-duration*, *--additive-increase*, *--ramp-warmup*,
	*--ramp-multiplier*, *--ramp-max-errors*, *--baseline-floor*,
	*--rate-config*, *--control-interval*, *--response-signal*,
	*--external-metrics-url*, *--external-metrics-field*, *--control-trace*

# WORKER AND TIMEOUT OPTIONS

*--cores* _N_
	Number of I/O worker cores *per agent*. _0_ = auto-detect on each
	agent. Default: _0_. Which CPUs they are is up to each agent, see
	*--cpu-layout* in *netanvil-cli-agent*(1).

*--no-spin*
	Workers never poll while waiting for the next request. Saves CPU time, but
	requests start later, by the time it takes a worker to wake up. When to use
	it: see *netanvil-cli-test*(1).

*--timeout* _DURATION_
	Per-request timeout. A reply that has arrived by then still counts, also if
	the agent only gets to it later. Default: _30s_ for HTTP, TCP and Redis,
	_5s_ for UDP and DNS.

*--max-in-flight* _LIMIT_
	Maximum concurrent requests per core of each agent: _auto_, _unlimited_
	or a number. Requests beyond the limit are not sent. They count as failed
	and as slow for *--require*. _auto_ allows for as many as the rate and *--timeout* can
	produce, between 1024 and 4096. Default: _auto_.

# END AND RESULT OF THE TEST

*--require*, *--warmup*, *--max-requests*, *--max-errors*, *--max-refused*, *--max-bytes*, *--drain-timeout*
	These are documented in *netanvil-cli-test*(1). They are about the result and the load of all agents together, except that each
agent waits for its own in-flight requests.

# PROTOCOL OPTIONS

Protocol-specific flags are documented in *netanvil-protocols*(7). Summary:

	*HTTP*: *--method*, *-H*/*--header*, *--http-version*, *--bandwidth*,
	*--error-threshold*, *--track-header*, *--check-md5*,
	*--connect-timeout*, *--dns-mode*, *--target-ca*, *--target-cert*,
	*--target-key*, *--target-sni*, *--target-insecure*,
	*--target-ciphers*, *--target-no-resumption*

	*HTTP, TCP and Redis*: *--max-connections*, *--connection-policy*,
	*--persistent-ratio*, *--conn-lifetime*, *--tcp-fast-open*

	*HTTP, TCP and UDP*: *--payload*, *--payload-hex*, *--payload-file*

	*TCP and UDP*: *--no-response*

	*TCP*: *--mode*, *--framing*, *--delimiter*, *--request-size*,
	*--response-size*, *--max-response-bytes*, *--latency-us*,
	*--error-rate*

	*UDP*: *--udp-matching*, *--udp-max-sockets*, *--udp-loss-timeout*

	*DNS*: *--dns-domains*, *--dns-query-type*, *--dns-no-recursion*

	*Redis*: *--redis-command*, *--redis-arg*, *--redis-db*,
	*--redis-password-file*

An option that has no effect on the test is an error, for example one for another
protocol than that of the target, unless it is given with its default value.

# EXTERNAL METRICS

For *adaptive* mode, the leader can poll an external metrics endpoint on
the target and feed a JSON field into the controller as a constraint input.

*--external-metrics-url* _URL_
	URL (http or https) of a JSON endpoint on the target system. Polled each
	coordinator tick.

*--external-metrics-field* _FIELD_
	JSON field to extract from the response, for example for
	*--limit* _"external:FIELD < 80"_.

# CERTIFICATES

Agents only obey clients with a certificate for a leader, and all connections to
them are encrypted (mTLS). *netanvil-cli-certs*(1) makes certificates. The leader
shows _leader.crt_ with the key _leader.key_. Each agent needs one that is signed by
the CA in _ca.crt_ and valid for its address in *--workers*. For the target of a
test, see the *--target-* options in *netanvil-protocols*(7).

A test that would take longer than one of these certificates is valid does not start,
unless no certificate could last that long. The leader reads its files again every 10
seconds, also during a test, so a new certificate or list of revoked ones (_crl.pem_)
needs no restart. See *RENEWAL* in *netanvil-cli-certs*(1). An agent with an older list
gets that of the leader.

Before the test starts, a line in the log says for each agent who has brought the last test
to it: the name in the certificate of the leader, its serial number, from where, when, and
which test that was. It is a warning if it was the name of this leader, but from another
address than now. If nobody has done that on purpose, somebody else has a copy of the
key, see *REVOKING* in *netanvil-cli-certs*(1).

*--certs* _DIR_
	Directory with these files. The default is the one in the variable
	_NETANVIL_CERTS_, or else the first of these that exists:
	_~/.config/netanvil_ and _/etc/netanvil_.

*--tls-ca* _PATH_, *--tls-cert* _PATH_, *--tls-key* _PATH_
	CA, certificate and key (PEM) if they have other names or are somewhere
	else. It is an error if only some of the three are given. The list of
	revoked certificates is then _crl.pem_ beside the file of the CA.

# OBSERVABILITY OPTIONS

*--output* _FORMAT_
	_text_ or _json_. Default: _text_. Both go to stdout. See *netanvil-cli*(1).

*--dashboard*
	Show the test on the whole terminal while it runs: whether the load is the one
	that was asked for, and which agent has the trouble if it is not, down to the
	thread, with its log. Keys can change the rate and stop the test. The usual
	output comes afterwards. Without a terminal, there is only that one. See
	*netanvil-dashboard*(7). While somebody looks, the agents tell this leader more
	about their threads, including the names of other programs that use the same
	CPUs.

*--event-log-dir* _NAME_
	Log every request (Arrow IPC) on the agents. This is the name of a new
	directory, which each agent creates in its *--artifact-dir*. An agent
	without that option refuses the test, and so does one whose directory
	already has this name. Use another name for each test. Agents on one
	machine need an *--artifact-dir* each.

*--event-sample-rate* _FRACTION_
	Fraction (0.0-1.0) of requests to include in the event log. Default:
	_1.0_.

*--metrics-port* _PORT_
	Port for the leader's aggregated Prometheus metrics endpoint, on all
	interfaces. Serves _/metrics/prometheus_ with cluster-level aggregates so a
	single scrape target covers the whole test. This is a service, so it needs
	_server.crt_ and _server.key_ in the directory of *--certs*, and its clients
	need a certificate for _metrics_ or an _operator_.

*--health-sample-rate* _FRACTION_
	Fraction (0.0-1.0) of HTTP socket reads after which to look at the
	connection: which CPU received the data (SO_INCOMING_CPU) and the state
	of TCP (TCP_INFO: round-trip time, retransmits). Default: _0.0_.

*--control-trace* _FILE_
	Record per-tick controller decisions to a JSONL file. See
	*netanvil-rate-control*(7).

# AGENT FAILURES

Every agent has to take part. If one cannot be reached, runs another release
with a different protocol, has the same *--node-id* as another or rejects the
test, no load is generated and the command names each such agent. An agent also
rejects a test for which its machine has too few open files or local ports; see
*LIMITS OF THE MACHINE* in *netanvil-cli*(1).

An agent that fails during the test is replaced by the others, which take over
its load. So is one that does not answer for 10.5 seconds, at the next attempt to
reach it. With another *--control-interval* than the default of 3 seconds, the
time without an answer is between 5 and 10.5 seconds: 5 with an interval of 1
second. Agents may be far away: an answer can take almost 1 second, whatever the
interval. The test then counts as failed: the command prints the result, with the
state of each agent, and exits with status 1.

When it is interrupted with Ctrl-C or SIGTERM, *leader* stops the agents, waits for
outstanding requests until *--drain-timeout* and prints the result. If the load has
already ended by itself, it only goes on waiting, and the result is as if it had not
been interrupted. A second time, the agents stop waiting as well, and it prints the
result. A third time, or 2 seconds after the second one, it exits at once and without
a result, for example because an agent does not answer. A shell sees status 130 or
143, see *netanvil-cli*(1).

Agents stop by themselves if the leader disappears: after the same time
without contact (10.5 seconds by default), and then they wait for outstanding
requests as well.

# ENVIRONMENT

*NETANVIL_CERTS*
	Directory with the certificates if there is no *--certs*.

*RUST_LOG*
	Log verbosity. See *netanvil-cli*(1).

# EXAMPLES

Distributed static test across three agents:

	netanvil-cli leader --workers agent1:9090,agent2:9090,agent3:9090 --url http://target:8080/ --rps 15000 --duration 5m

Distributed adaptive test with latency ceiling, and certificates that are somewhere
else:

	netanvil-cli leader --workers agent1:9090,agent2:9090 --certs /srv/netanvil --url http://target:8080/ --rate-mode adaptive --latency-limit 300 --duration 10m

Constraint on an external signal exposed by the target:

	netanvil-cli leader --workers agent1:9090,agent2:9090 --url http://target:8080/ --rate-mode adaptive --limit 'external:cpu < 80' --external-metrics-url http://target:9090/load.json --external-metrics-field cpu --duration 5m

Leader aggregated metrics for Prometheus:

	netanvil-cli leader --workers agent1:9090,agent2:9090 --url http://target:8080/ --metrics-port 9500 --duration 1h

A view of the test, with a row for each agent, and the result in a file:

	netanvil-cli leader --workers agent1:9090,agent2:9090 --url http://target:8080/ --rps 15000 --duration 10m --dashboard --output json > result.json

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-test*(1), *netanvil-cli-agent*(1),
*netanvil-cli-leader-server*(1), *netanvil-cli-certs*(1),
*netanvil-dashboard*(7), *netanvil-rate-control*(7), *netanvil-protocols*(7)
