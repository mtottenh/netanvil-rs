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
	Path to a plugin script (_.lua_, _.rhai_, _.js_, _.wasm_). The plugin is read
	locally and pushed to every agent before the test starts.

*--plugin-type* _TYPE_
	_hybrid_, _lua_, _rhai_, _wasm_, _js_, or _auto_. Default: _auto_. Agents only
	accept _js_ if they were started with *--allow-js-plugins*.

*--plugin-load-timeout* _DURATION_
	Time that loading the plugin, including its *init* function, may take, at
	most _60s_. If it takes longer, the test does not start. Default: _10s_.

*--plugin-call-timeout* _DURATION_
	Time that a single call of a plugin function may take, at most _10s_. If
	generating a request takes longer, the request is not sent and counts as
	a generator error. Default: _1s_.

*--plugin-memory* _MIB_
	Memory for each instance of the plugin, of which there is one per core:
	_16_ to _2048_. Default: _128_.

Agents refuse tests that ask for more than their operator allows, by default
_30s_, _5s_ and a share of the memory. See *netanvil-cli-agent*(1). An agent
loads the plugin twice, to check it and then on its cores, and has 30 seconds
for both together.

# TEST DURATION AND RATE

*--rps* _N_
	Target requests per second, *total across all agents*. Each agent gets a
	share in proportion to its I/O workers. Default: _100_.

*--duration* _DURATION_
	Test duration. Default: _10s_.

*--rate-mode* _MODE_
	_static_, _step_, _adaptive_. See
	*netanvil-rate-control*(7).

Rate-mode flags are documented in full in *netanvil-rate-control*(7):

	*--steps*, *--pid-metric*, *--pid-target*, *--pid-kp*, *--pid-ki*,
	*--pid-kd*, *--pid-min-rps*, *--pid-max-rps*, *--pid-constraint*,
	*--pid-autotune-duration*, *--ramp-warmup*, *--ramp-multiplier*,
	*--ramp-max-errors*, *--baseline-floor*, *--latency-limit*,
	*--error-rate-limit*, *--latency-setpoint*, *--rate-config*,
	*--response-signal*, *--control-trace*

# WORKER AND TIMEOUT OPTIONS

*--cores* _N_
	Number of I/O worker cores *per agent*. _0_ = auto-detect on each
	agent. Default: _0_.

*--timeout* _DURATION_
	Per-request timeout. Default: _5s_ for UDP and DNS, otherwise _30s_.

*--drain-timeout* _DURATION_
	How long each agent waits for in-flight requests at the end of the
	test. Requests that are still unfinished then are reported as abandoned.
	Default: slightly more than *--timeout*, at most _10s_.

*--max-in-flight* _LIMIT_
	Maximum concurrent requests per core of each agent: _auto_, _unlimited_
	or a number. Requests beyond the limit are dropped and counted in the
	results. _auto_ allows for as many as the rate and *--timeout* can
	produce, between 1024 and 4096. Default: _auto_.

# PROTOCOL OPTIONS

Protocol-specific flags are documented in *netanvil-protocols*(7). Summary:

	*HTTP*: *--method*, *-H*/*--header*, *--http-version*, *--error-threshold*,
	*--connect-timeout*, *--dns-mode*, *--target-ca*, *--target-cert*,
	*--target-key*, *--target-sni*, *--target-insecure*

	*HTTP, TCP and Redis*: *--max-connections*

	*TCP/UDP*: *--payload*, *--payload-hex*, *--payload-file*, *--framing*,
	*--delimiter*, *--no-response*, *--mode*, *--request-size*,
	*--response-size*, *--chunk-size*

	*DNS*: *--dns-domains*, *--dns-query-type*

# EXTERNAL METRICS

For *adaptive* mode, the leader can poll an external metrics endpoint on
the target and feed a JSON field into the controller as a constraint input.

*--external-metrics-url* _URL_
	URL (http or https) of a JSON endpoint on the target system. Polled each
	coordinator tick.

*--external-metrics-field* _FIELD_
	JSON field to extract from the response. A constraint in
	*--rate-config* uses it as _"metric": { "name": "FIELD" }_.

# AUTHENTICATION OPTIONS

Agents on other machines require a token or certificates, see
*netanvil-cli-agent*(1). For https:// targets, see the *--target-* options in
*netanvil-protocols*(7).

*--agent-token-file* _PATH_
	File with the token that the agents require. Without this option, the
	environment variable _NETANVIL_AGENT_TOKEN_ is used if it is set. The
	token is sent unencrypted unless mTLS is used, too. Each agent learns it,
	and could use it to control the others.

Without mTLS, tests are sent to the agents unencrypted, including _Authorization_
headers and Redis passwords for the target.

mTLS needs all three of *--tls-ca*, *--tls-cert*, and *--tls-key*. It is an error
if only some of them are given. The certificate of an agent has to be valid for
the address in *--workers*.

*--allow-unencrypted-target-key*
	Send the private key given with *--target-key* to the agents even though
	mTLS is not enabled. Anyone who can read the traffic then has the key.
	Without this option, the command fails before it contacts any agent, also
	if the agents run on this machine. A token does not encrypt anything.

*--tls-ca* _PATH_
	CA certificate PEM used to verify agent certificates.

*--tls-cert* _PATH_
	Leader's certificate PEM.

*--tls-key* _PATH_
	Leader's private key PEM.

# OBSERVABILITY OPTIONS

*--output* _FORMAT_
	_text_ (default) or _json_.

*--metrics-port* _PORT_
	Port for the leader's aggregated Prometheus metrics endpoint. Serves
	_/metrics/prometheus_ with cluster-level aggregates so a single scrape
	target covers the whole test. Accepts everybody unless there is a metrics
	token. The metrics contain the IDs of the agents, and thereby usually
	their host names.

*--metrics-token-file* _PATH_
	File with the token for *--metrics-port*. Without this option, the
	environment variable _NETANVIL_METRICS_TOKEN_ is used if it is set. It must
	differ from the token of the agents.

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
test, no load is generated and the command names each such agent.

An agent that fails during the test, or that does not answer for three and a
half control intervals (10.5 seconds), is replaced by the others, which take
over its load. The test then counts as failed: the command prints the result,
with the state of each agent, and exits with a non-zero status.

Agents stop by themselves if the leader disappears.

# EXAMPLES

Distributed static test across three agents:

	netanvil-cli leader --workers agent1:9090,agent2:9090,agent3:9090 --agent-token-file netanvil.token --url http://target:8080/ --rps 15000 --duration 5m

Distributed adaptive test with latency ceiling, TLS enabled:

	netanvil-cli leader --workers agent1:9090,agent2:9090 --url http://target:8080/ --rate-mode adaptive --latency-limit 300 --tls-ca /etc/netanvil/ca.pem --tls-cert /etc/netanvil/leader.pem --tls-key /etc/netanvil/leader.key --duration 10m

Constraint on an external signal exposed by the target, defined in cpu.json:

	netanvil-cli leader --workers agent1:9090,agent2:9090 --url http://target:8080/ --rate-mode adaptive --rate-config cpu.json --external-metrics-url http://target:9090/load.json --external-metrics-field cpu --duration 5m

Leader aggregated metrics for Prometheus:

	netanvil-cli leader --workers agent1:9090,agent2:9090 --url http://target:8080/ --metrics-port 9500 --duration 1h

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-test*(1), *netanvil-cli-agent*(1),
*netanvil-cli-leader-server*(1), *netanvil-rate-control*(7),
*netanvil-protocols*(7)
