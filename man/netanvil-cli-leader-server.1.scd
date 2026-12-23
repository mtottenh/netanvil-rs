netanvil-cli-leader-server(1)

# NAME

netanvil-cli-leader-server - run a persistent netanvil leader daemon

# SYNOPSIS

*netanvil-cli* *leader-server* _--workers HOST:PORT,..._ [_OPTIONS_]

# DESCRIPTION

Runs a long-lived leader daemon that exposes an HTTP API for queueing, starting,
and inspecting distributed tests. Unlike *netanvil-cli-leader*(1) which runs a
single test and exits, *leader-server* accepts test specifications over HTTP,
executes them in sequence against a fixed pool of agents, and persists results
to disk.

This mode is intended for long-running deployments (systemd service, container
workload) where an external scheduler or UI drives test execution. A web-based
report viewer reads from *--results-dir* to render per-test summaries.

# REQUIRED OPTIONS

*--workers* _HOSTS_
	Comma-separated list of agent addresses (_host:port_). The daemon
	contacts them at the start of every test.

# SERVER OPTIONS

*--listen* _ADDR_
	Listen address of the HTTP API: a bare port (_8080_) or _addr:port_. When
	only a port is given, it binds to all interfaces if a token or
	certificates for the API are configured, and to _127.0.0.1_ otherwise.
	Another address than a loopback one is an error without them. Default:
	_8080_.

*--results-dir* _DIR_
	Directory where tests and their results are stored, each as one JSON
	file, which only the user who runs the daemon can read, as tests can
	contain credentials. After a restart, the daemon runs the tests that were still queued
	and marks one that was running as failed. The file _leader-id_ lets it
	recognize and end that test on the agents, so two daemons must not share
	a directory. Default: _/opt/netanvil-rs/results_.

*--max-results* _N_
	Maximum number of completed results to retain. Older results are
	pruned when the cap is exceeded. Default: _100_.

*--artifact-dir* _DIR_
	Directory in which submitted tests may create files, which is created if
	necessary. The _control_trace_ of a test is then the name of a new file
	in it. Without this option, tests that have one are refused.

*--no-submitted-metrics-url*
	Refuse tests that have an _external_metrics_url_. The leader would poll
	it, so a submitter could reach what only the leader can, although all that
	is made of the answer is one number.

# ACCESS TO THE API

Whoever can use the API can run plugins and generate load on all agents. With a
token, clients have to send _Authorization: Bearer <token>_, unencrypted. With
certificates (mTLS), they need one with a name in *--api-trusted-san*. If both are
configured, they need both. For HTTPS with a token only, use a reverse proxy.
Without a token or certificates, requests that came through a proxy are refused.

*--api-token-file* _PATH_
	File with the token, which has at least 16 characters. Without this
	option, the environment variable _NETANVIL_API_TOKEN_ is used if it is
	set.

*--api-tls-ca* _PATH_, *--api-tls-cert* _PATH_, *--api-tls-key* _PATH_
	CA certificate for clients, and certificate and key of the API.

*--api-trusted-san* _NAMES_
	Comma-separated list of host names and IP addresses, one of which has to
	be in the certificate of a client. The case does not matter, there are no
	wildcards, and names of other kinds do not count. Needed together with the
	three options above.

*--allow-unauthenticated-remote-control*
	Accept anybody who can reach the listen address. Only for networks where
	you trust everybody.

*--allowed-host* _NAMES_
	Comma-separated list of names by which clients address the API. As a
	protection against web pages, an API without credentials refuses requests
	to other names than _localhost_ and that of the machine. IP addresses are
	always accepted. Web pages from these hosts may use the API.

Everybody can read _GET /health_ and the documentation at _/docs_.

# METRICS OPTIONS

*--metrics-port* _PORT_
	Port for the Prometheus metrics endpoint. Exposes the same aggregated
	metrics as one-shot mode, so Prometheus scrape configuration is
	identical regardless of which leader variant is running. Accepts
	everybody unless there is a metrics token. The metrics contain the IDs of
	the agents, and thereby usually their host names. Omit to disable.

*--metrics-token-file* _PATH_
	File with a token that is only good for reading metrics, on both ports.
	Without this option, the environment variable _NETANVIL_METRICS_TOKEN_ is
	used if it is set. It must differ from all other tokens.

# ACCESS TO THE AGENTS

*--agent-token-file* _PATH_
	File with the token that the agents require. Without this option, the
	environment variable _NETANVIL_AGENT_TOKEN_ is used if it is set. The
	token is sent unencrypted unless mTLS is used, too. Each agent learns it,
	and could use it to control the others.

Without mTLS, tests are sent to the agents unencrypted, including _Authorization_
headers and Redis passwords for the target.

mTLS needs all three of *--tls-ca*, *--tls-cert*, and *--tls-key*. It is an error
if only some of them are given.

*--tls-ca* _PATH_
	CA certificate PEM used to verify agent certificates.

*--tls-cert* _PATH_
	Leader's certificate PEM, presented to agents.

*--tls-key* _PATH_
	Leader's private key PEM.

# EXTERNAL METRICS

*--external-metrics-url* _URL_
	Optional URL to poll for external metrics during tests that do not have
	an _external_metrics_url_ of their own.

*--external-metrics-field* _FIELD_
	JSON field name to extract from *--external-metrics-url* responses.

# HTTP API

The daemon exposes a REST-style API on *--listen*. Broad endpoint categories:

- *POST /tests* -- submit a new test specification (JSON). Required are
  _targets_, _duration_ and _rate_. Unknown fields are errors. Among the optional fields are _timeout_,
  _drain_timeout_, _max_in_flight_, _max_requests_, _autostop_threshold_,
  _external_metrics_url_ with _external_metrics_field_, and
  _response_signal_headers_. _max_requests_ is the exact number of requests of all
  agents together. Only if an agent is lost there can be more, because the
  others replace what it did not report. With only a few requests per agent, the
  reported duration is too long and the rate too low. The other limits for the whole test are checked whenever the
  agents have reported, which is once per control interval and at least every 3
  seconds. Until then the load goes on, so the result can exceed them.
- *GET /tests* -- list all tests. The _status_ is _queued_, _running_,
  _completed_, _failed_ or _cancelled_. _completed_ means that every agent ran
  the test to its end.
- *GET /tests/{id}* -- fetch the status and metrics of a specific test. For a
  test that failed, _error_ says why, for example which agent rejected it.
- *DELETE /tests/{id}* -- cancel a queued test or abort a running one.
- *GET /tests/{id}/result* -- fetch the result, also that of a test which was
  cancelled or during which an agent failed. It has the state of each agent.
- *GET /agents* -- the agents as last seen, with _Idle_, _Running_ or
  _Unreachable_ as _state_.
- *GET /metrics/prometheus* -- Prometheus exposition format (if not routed to
  *--metrics-port*).

See the *netanvil-distributed* crate source for the authoritative endpoint list and
request/response schemas.

# ENVIRONMENT

*NETANVIL_AGENT_TOKEN*, *NETANVIL_API_TOKEN*, *NETANVIL_METRICS_TOKEN*
	Tokens, if the options for their files are not used.
	Prefer the file: all child processes inherit the variable, and
	service managers and crash reports show it.

*RUST_LOG*
	Log verbosity. See *netanvil-cli*(1).

# EXAMPLES

Minimal deployment with two agents and a results directory:

	netanvil-cli leader-server --workers agent1:9090,agent2:9090 --agent-token-file agent.token --api-token-file api.token --results-dir /var/lib/netanvil/results

Production deployment with mTLS to agents and dedicated metrics port:

	netanvil-cli leader-server --workers agent1:9090,agent2:9090 --listen 127.0.0.1:8080 --results-dir /var/lib/netanvil/results --max-results 500 --metrics-port 9500 --tls-ca /etc/netanvil/ca.pem --tls-cert /etc/netanvil/leader.pem --tls-key /etc/netanvil/leader.key

Submit a test via curl:

	curl -X POST http://localhost:8080/tests -H "Authorization: Bearer $(cat api.token)" -H 'Content-Type: application/json' -d '{"targets": ["http://target:8080/"], "duration": "5m", "rate": {"type": "Static", "rps": 1000}}'

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-leader*(1), *netanvil-cli-agent*(1),
*netanvil-rate-control*(7), *netanvil-protocols*(7)
