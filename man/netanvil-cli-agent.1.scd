netanvil-cli-agent(1)

# NAME

netanvil-cli-agent - run a remotely controllable netanvil agent node

# SYNOPSIS

*netanvil-cli* *agent* [_--listen ADDR_] [_OPTIONS_]

# DESCRIPTION

Runs the node as a worker that accepts test commands from a netanvil leader
over HTTP. The agent exposes an RPC-style API used by *netanvil-cli-leader*(1)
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
sends requests. The endpoints are those of the control API of *netanvil-cli-test*(1).
Without such a test, they are refused with status 409.

Whoever controls an agent can run code and generate load on its machine. An
agent without credentials therefore only accepts connections from its own
machine. To accept a leader elsewhere, give both of them a token or certificates,
see *AUTHENTICATION*.

# OPTIONS

*--listen* _ADDR_
	Listen address: a bare port (_9090_) or _addr:port_ (_10.0.0.2:9090_).
	When only a port is given, the agent binds to all interfaces if a token
	or certificates are configured, and to _127.0.0.1_ otherwise. Another
	address than a loopback one is an error without them. Default: _9090_.

*--node-id* _ID_
	Human-readable identifier for metrics labels and logging. Must be
	different for each agent of a leader, and have no quotes, backslashes or
	line breaks. Defaults to _<hostname>:<port>_ if not specified.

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
	_2048_.

*--max-plugin-load-timeout* _DURATION_
	Longest time that a test may allow its plugin for loading. Default: _30s_.

*--max-plugin-call-timeout* _DURATION_
	Longest time that a test may allow a single call of its plugin. Default:
	_5s_.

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

# AUTHENTICATION

With a token, a leader has to know the same secret. It is sent unencrypted, so
whoever can listen on the network can use it. An agent that was taken over can
use it to control all others with the same token. Certificates have neither
problem. Create a token with:

	(umask 077; openssl rand -hex 32 > netanvil.token)

With certificates (mTLS), leader and agent authenticate each other and the
connection is encrypted. *netanvil-cli-certs*(1) and *scripts/gen-certs.sh* in the
source create some, and more when agents are added later. If
both are configured, a leader needs both.

*--agent-token-file* _PATH_
	File with the token, which has at least 16 characters. Without this
	option, the environment variable _NETANVIL_AGENT_TOKEN_ is used if it is
	set.

*--allow-unauthenticated-remote-control*
	Accept anybody who can reach the listen address. Only for networks where
	you trust everybody.

*--allowed-host* _NAMES_
	Comma-separated list of names by which clients address this agent. As a
	protection against web pages, an agent without credentials refuses
	requests to other names than _localhost_ and that of the machine. IP
	addresses are always accepted. Web pages from these hosts may use the
	agent. Requests that came through a proxy are refused as well.

mTLS needs all three of *--tls-ca*, *--tls-cert*, and *--tls-key*. It is an error
if only some of them are given.

*--tls-ca* _PATH_
	Path to the CA certificate PEM. Used to verify leader certificates.

*--tls-cert* _PATH_
	Path to this agent's certificate PEM.

*--tls-key* _PATH_
	Path to this agent's private key PEM.

*--trusted-san* _NAMES_
	Comma-separated list of names in leader certificates. Only clients whose
	certificate is for one of these host names or IP addresses may use
	the agent. The case of host names does not matter; there are no
	wildcards, and names of other kinds in the certificate do not count.
	Without this option, every certificate of the CA is good for that, unless
	it is for servers only. Requires TLS to be enabled. Example value:
	_leader.test.example.com,backup-leader.test.example.com_. Not for
	certificates of *netanvil-cli-certs*(1), which have no such names. If that
	command has made the CA, all of them are for servers only, except those for
	leaders.

# METRICS OPTIONS

*--metrics-port* _PORT_
	Plain HTTP port for Prometheus metrics scraping, on all interfaces.
	Exposes only _/metrics_ and _/metrics/prometheus_, to everybody unless
	there is a metrics token. They show the ID of this agent, which contains
	its host name unless *--node-id* is used. Omit to disable.

*--metrics-token-file* _PATH_
	File with a token that is only good for reading metrics, on both ports.
	Without this option, the environment variable _NETANVIL_METRICS_TOKEN_ is
	used if it is set. It must differ from the token of the agent.

# ENVIRONMENT

*NETANVIL_AGENT_TOKEN*, *NETANVIL_METRICS_TOKEN*
	Tokens, if the options for their files are not used.
	Prefer the file: all child processes inherit the variable, and
	service managers and crash reports show it.

*RUST_LOG*
	Log verbosity. See *netanvil-cli*(1).

# EXAMPLES

Agent for a leader on the same machine, default port:

	netanvil-cli agent

Agent on a specific interface with 16 workers:

	netanvil-cli agent --listen 10.0.0.2:9090 --agent-token-file netanvil.token --cores 16 --isolate-cpus

Agent with mTLS and a Prometheus scrape port:

	netanvil-cli agent --listen 0.0.0.0:9090 --tls-ca /etc/netanvil/ca.pem --tls-cert /etc/netanvil/agent.pem --tls-key /etc/netanvil/agent.key --trusted-san leader.internal --metrics-port 9100

Under a typical systemd unit, _ExecStart_ would be:

	/usr/bin/netanvil-cli agent --listen 0.0.0.0:9090 --isolate-cpus --tls-ca /etc/netanvil/ca.pem --tls-cert /etc/netanvil/agent.pem --tls-key /etc/netanvil/agent.key --trusted-san leader.internal

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-leader*(1), *netanvil-cli-leader-server*(1),
*netanvil-cli-certs*(1), *netanvil-cli-test*(1)
