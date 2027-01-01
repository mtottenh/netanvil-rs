netanvil-cli-agent(1)

# NAME

netanvil-cli-agent - run a remotely controllable netanvil agent node

# SYNOPSIS

*netanvil-cli* *agent* [_--listen ADDR_] [_OPTIONS_]

# DESCRIPTION

Runs the node as a worker that accepts test commands from a netanvil leader
over HTTPS. The agent exposes an RPC-style API used by *netanvil-cli-leader*(1)
and *netanvil-cli-leader-server*(1) to start/stop tests, push plugins, and
stream metrics.

A single agent binary can host any number of tests sequentially. When running
in distributed mode, agents typically span multiple machines and the leader
fans out identical test configurations to each. An agent runs one test at a
time and refuses commands of anybody but the leader that started it, except for
*POST /stop*. If it hears nothing from that leader for 10.5 seconds, or for
5 with a control interval of 1 second, it ends the test. As after *POST /stop*,
it still waits for requests in flight until the drain timeout of the test, and is
not free before that. A second *POST /stop* ends the test at once, unless a call of its
plugin does not return: then it waits for the time limits of the plugin. The first
one has no effect if the test is ending already, for whatever reason.

A test that was started by hand, with *POST /test/start*, can be changed while it
sends requests, see *HTTP API*.

Every test ends at once, without waiting for anything, if the certificate with which
somebody controls it is revoked or ends, unless the leader has shown a new one.

Whoever controls an agent can run code and generate load on its machine. So an
agent does not start without certificates, and only obeys clients with one for a
leader. See *CERTIFICATES*.

# OPTIONS

*--listen* _ADDR_
	Listen address: a bare port (_9090_) or _addr:port_ (_10.0.0.2:9090_).
	When only a port is given, the agent binds to all interfaces. Default:
	_9090_.

*--node-id* _ID_
	Human-readable identifier for metrics labels and logging. Must be
	different for each agent of a leader, and have no quotes, backslashes or
	line breaks. Defaults to _HOSTNAME:PORT_ if not specified. A leader
	refuses an agent whose ID is the name in the certificate of another agent,
	also with a port after it. So if two agents on one machine have certificates
	with different names, and one of those is the name of the host, the other
	agent needs this option.

*--cores* _N_
	Number of I/O worker cores. _0_ = one for each available CPU, except for
	the physical core of the timer thread and one CPU for everything else. On
	machines with fewer than four cores: all CPUs but two. Default: _0_.
	All workers get the same share of the rate, so the slowest one sets the
	limit. On machines with several kinds of cores, for example performance
	and efficiency cores, the log says how many workers fit on the fastest
	ones. Cores that are too slow to be of any help get no worker by default.
	Each worker is a thread with its own memory and connections. If there are
	more of them than CPUs, they have to share, and requests are late. The log
	says how many have no CPU of their own.

*--cpu-layout* _LAYOUT_
	CPUs of the threads, for example
	_timer=0:workers=1-6:coordinator=7_. The coordinator is optional. Every
	test logs its layout in this form, together with the L3 caches, NUMA
	domains (nodes), kinds of cores and shared physical cores behind it. By
	default, the timer thread gets a physical core of its own, and workers get
	the fastest and closest cores first.
	With *--cores*, only the first CPUs of the workers are used. It is an
	error if the process may not use one of the CPUs, or if a test needs more
	workers. Applies to all tests of this agent.

*--allow-js-plugins*
	Accept JavaScript plugins. An error in builds without the *v8* feature. A
	malicious JavaScript plugin can block or crash the agent. Use this only
	if you trust everybody who can submit tests to it.

	Python plugins need no such option, but only run in builds with the
	*python* feature. They can do everything that the user of the agent can, so
	that everybody who may submit them has, in effect, a shell of that user. See
	_docs/plugins.md_ in the source of the program.

	The other plugins cannot exceed their memory limit or reach anything
	outside of their own data. WASM and Rhai plugins cannot exceed their time
	limit either, but a Lua plugin that was built for it can block its cores. The
	agent then keeps the result of the test, reports the state _Failed_, and
	refuses new tests until the plugin has stopped or the agent is
	restarted.

*--max-plugin-memory* _MIB_
	Most memory that a test may allow each instance of its plugin, of which
	there is one per core. Tests that ask for more are refused. Default: half
	of the memory divided by the number of cores, at least _128_ and at most
	_2048_. The limit can be from _16_ to _2048_.

*--max-plugin-load-timeout* _DURATION_
	Longest time that a test may allow its plugin for loading. Default: _30s_.
	It can be from _1ms_ to _60s_.

*--max-plugin-call-timeout* _DURATION_
	Longest time that a test may allow a single call of its plugin. Default:
	_5s_. It can be from _1ms_ to _10s_.

*--isolate-cpus*
	Migrate non-essential system threads off hot-path CPU cores before
	starting workers. Shields timer and I/O worker cores from scheduling
	noise by moving other processes to the CPU of the coordinator. If there is
	a *--cpu-layout*, it has to have one. Requires CAP_SYS_NICE for
	cross-process migration. Recommended on production load-test hosts where
	consistent latency measurements matter.

*--artifact-dir* _DIR_
	Directory in which submitted tests may create files, which is created if
	necessary. The _control_trace_ and _event_log.output_dir_ of a test are
	then names of new files in it, which are removed if the test does not
	start. Without this option, tests that have one are refused.

# CERTIFICATES

Leader and agent show each other a certificate, and the connection is encrypted
(mTLS). *netanvil-cli-certs*(1) makes these certificates. The agent has the
certificate _agent.crt_ with the key _agent.key_, and accepts clients whose
certificate is signed by the CA in _ca.crt_ and says that they are

- a _leader_, which can do everything here except reading metrics, or
- for _metrics_, which can do only that.

Everybody else is refused, also with a certificate of the same CA, and the log says
so. So the key of one agent is of no use at another, and people need the API of a
leader, which writes down what they change.

Only leaders and whoever reads the metrics have to reach this port. A firewall that lets
nobody else through protects running tests: strangers cannot do anything here, but each of
their connections takes time of the thread that also answers the leader. If a leader has
lost its connection and does not get through in time, the agent stops the test. A leader
that comes back from the same address does, while strangers open up to about 10,000
connections per second. If it has a new address, or shares one with them, 5,000 per second can
be too many.

The agent reads its files again every 10 seconds, also during a test, so a new
certificate, CA or list of revoked certificates (_crl.pem_) needs no restart. Each
request is checked against the present ones. The agent warns when it is time for its
next certificate, see *RENEWAL* in *netanvil-cli-certs*(1).

Leaders bring their list of revoked certificates. If it is newer and the CA has signed it,
the agent goes by it and writes it into _crl.pem_. A list of a CA between one in _ca.crt_ and
the certificates only comes from a leader if a CA in _ca.crt_ has signed that one itself, see
_crl.pem_ under *FILES* in *netanvil-cli-certs*(1). It also tells its leaders which of them
has used it last, see *REVOKING* in *netanvil-cli-certs*(1). All uses are in its log.

An agent that can read a private key other than its own, such as that of a leader or of the
CA, refuses every test with a plugin, see *AN AGENT BESIDE A LEADER* in
*netanvil-cli-certs*(1).

*--certs* _DIR_
	Directory with these files. The default is the one in the variable
	_NETANVIL_CERTS_, or else the first of these that exists:
	_~/.config/netanvil_ and _/etc/netanvil_.

*--tls-ca* _PATH_, *--tls-cert* _PATH_, *--tls-key* _PATH_
	CA, certificate and key (PEM) if they have other names or are somewhere
	else. It is an error if only some of the three are given. The list of
	revoked certificates is then _crl.pem_ beside the file of the CA.

*--allowed-host* _NAMES_
	Comma-separated list of host names. Web pages from these hosts may use the
	agent from the browser of somebody with a certificate for it. All others
	are refused.

# WHAT A LEADER LEARNS

A leader gets what it needs for the result, and warnings. While somebody watches the
test, see *netanvil-dashboard*(7), it also gets what the threads of the test do with their
time, the names of other programs that use the same CPUs, never their arguments, and what
this agent has written to its log since the test began. That can have what plugins print,
but not who connects to the agent. The agent always keeps the last 1000 lines for this,
which take about 1 MB at most.

# HTTP API

An agent has all endpoints of the control API of *netanvil-cli-test*(1). If there is no
test, those that change one are refused with status 409. For a test of a leader, all of
them are but *POST /stop*. In addition, there are:

- *GET /info* -- what the agent is and what it is doing. The _state_ is _Idle_, _Running_,
  _Completed_ or _Failed_.
- *POST /test/start* -- start a test. The body is described in
  *netanvil-cli-leader-server*(1). The answer comes when the test runs.
- *GET /test/result* -- the result of the last test, as in *RESULTS* of *netanvil-cli*(1).
- *GET /docs* -- a page for the browser about all endpoints, with the fields of most
  bodies and answers.
- *POST /cluster/prepare*, *POST /cluster/start*, *POST /cluster/rate*,
  *POST /cluster/report*, *POST /cluster/stop*, *POST /cluster/result*,
  *POST /cluster/revoked* -- the commands of a leader. They can change with every
  release.

The body of a test can have up to 64 MiB and 2,000,000 values. The status is 413 if it is
larger, and 503 if others are just sending several large ones. One without a
_Content-Length_ counts as a large one, however small it is.

# METRICS OPTIONS

*--metrics-port* _PORT_
	Another port for Prometheus, on all interfaces, with nothing but
	_/metrics_ and _/metrics/prometheus_. Clients need a certificate for
	_metrics_ here as well. Omit to disable.

# HEALTH OPTIONS

*--health-listen* _IP:PORT_
	Another port, for Kubernetes and load balancers, which have no certificate.
	Everybody who can reach it can ask with *GET /health*, over plain HTTP,
	whether a restart would help, and nothing else. Omit to disable.

	The status is 200 if the agent works, also while it is busy with a test.
	It is 503 if the agent refuses all others until it is started again,
	because threads of an earlier test do not end, or because an error in the
	program keeps it from looking at its certificates. If Kubernetes starts it
	again then, that ends a running test, but such an agent refuses its leader
	anyway. The address has to be complete: _0.0.0.0:8081_ stands for all
	interfaces.

	The same probe is good for liveness and for readiness, because the leader
	has to reach a busy agent. Under full load, an answer can take a while.
	So use _timeoutSeconds: 5_, _periodSeconds: 10_ and _failureThreshold: 6_,
	and only a minute without an answer restarts the agent.

# ENVIRONMENT

*NETANVIL_CERTS*
	Directory with the certificates if there is no *--certs*.

*RUST_LOG*
	Log verbosity. See *netanvil-cli*(1).

# EXAMPLES

Agent on the default port, with certificates from one of the usual directories:

	netanvil-cli agent

Agent on a specific interface with 16 workers:

	netanvil-cli agent --listen 10.0.0.2:9090 --cores 16 --isolate-cpus

Agent with a port of its own for Prometheus:

	netanvil-cli agent --metrics-port 9100

Agent in Kubernetes, with a port for the probes:

	netanvil-cli agent --health-listen 0.0.0.0:8081

End whatever test an agent runs, for example because somebody has got into a machine with a
leader. This needs the certificate of a leader. The second time, the agent does not wait
for requests in flight any more:

	curl --cacert ca.crt --cert leader.crt --key leader.key -X POST https://10.0.0.2:9090/stop

Under a typical systemd unit, _ExecStart_ would be:

	/usr/bin/netanvil-cli agent --certs /etc/netanvil --isolate-cpus

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-leader*(1), *netanvil-cli-leader-server*(1),
*netanvil-cli-certs*(1), *netanvil-cli-test*(1), *netanvil-dashboard*(7)
