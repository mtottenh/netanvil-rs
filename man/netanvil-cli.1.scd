netanvil-cli(1)

# NAME

netanvil-cli - high-performance network load testing

# SYNOPSIS

*netanvil-cli* [_--debug_] _COMMAND_ [_OPTIONS_]

# DESCRIPTION

*netanvil-cli* is a high-performance network load generator built on a
thread-per-core architecture backed by io_uring via the compio async runtime.
It supports HTTP/1.1, HTTP/2, TCP, UDP, DNS, and Redis targets, with pluggable
rate control (static, step, adaptive constraint arbitration), plugin
runtimes (Lua, Rhai, WASM, JavaScript, Python), and distributed execution across multiple
agent nodes.

These subcommands run tests:

- *test* runs a single-node load test from the local machine.
- *agent* runs the node as a remotely controllable worker for a distributed test.
- *leader* drives a one-shot distributed test across a fleet of agents.
- *leader-server* runs a persistent leader daemon with an HTTP API and result
  queue, suitable for deployment as a systemd service. *watch* shows its tests.

# COMMANDS

*test*
	Run a single-node load test. See *netanvil-cli-test*(1).

*agent*
	Run as a remotely controllable agent node. See *netanvil-cli-agent*(1).

*leader*
	Coordinate a one-shot distributed test across agents.
	See *netanvil-cli-leader*(1).

*leader-server*
	Run a persistent HTTP-API-driven leader daemon.
	See *netanvil-cli-leader-server*(1).

*watch*
	Show a test of a leader daemon on the whole terminal, from any machine.
	See *netanvil-cli-watch*(1).

*certs*
	Make the certificates that agents, leaders, APIs and their clients need.
	See *netanvil-cli-certs*(1).

*users*
	Say who can log in at a leader daemon, and what for.
	See *netanvil-cli-users*(1).

*login*, *logout*
	Get a certificate for the API of a leader daemon, or delete it.
	See *netanvil-cli-login*(1).

# GLOBAL OPTIONS

*--debug*
	Enable debug/trace logging. Equivalent to *RUST_LOG=debug*.

*-h*, *--help*
	Print help.

*-V*, *--version*
	Print version.

# ENVIRONMENT

*NETANVIL_REDIS_PASSWORD*
	Password for Redis targets, unless *--redis-password-file* is given. All
	child processes inherit it, so prefer the file.

*RUST_LOG*
	Controls log verbosity via the tracing-subscriber crate. Takes
	precedence over *--debug*. Examples: *RUST_LOG=info*,
	*RUST_LOG=netanvil_core=debug,netanvil_http=info*. A line of the log has up to
	8 KiB. After 1,000 lines of the same kind within a minute, the log says that the
	others are left out, except for those of the audit log and at the level _debug_.

# RESULTS

*test* and *leader* write the result to stdout, and everything else, such as the
log and the progress, to stderr. If the terminal takes nothing for a while, as after
Ctrl-S, the test goes on, and what was said meanwhile is written later. With *--output
json*, stdout has exactly one JSON document, also if the arguments are wrong or the test
cannot run. Both commands
write the same fields, and _null_ for what is not known. A name says the unit: _\_ms_,
_\_secs_, _\_rps_, _\_mbps_, and _\_ratio_ from 0 to 1. In addition to the
measurements there are:

*format_version*
	2. It goes up when a field is renamed or removed.

*first_errors*
	The first message of each kind of error, at most 200 characters long. The report has
	them after _first_, and the log has each of them once. Of a plugin, a message
	can be about anything that the plugin has access to.

*agents*
	With *leader*, the same measurements for each agent. If one was lost, the
	totals of the test only have what is known of it, and its own
	_abandoned_requests_, _unanswered_ and _stuck_threads_ are _null_.

*verdict*
	Whether the test was completed and has _passed_, and the _criteria_ with
	the measured _actual_ values. If there is none, _reason_ says why.
	_failures_ has the number of requests that count as failed, by what became
	of them, and _notes_ explain those that were never sent, and say if
	somebody held the rate. Missing if there is no result.

*notes*
	What went wrong with the control of the rate, and whether somebody held it, in
	the result of an agent that was asked for a test itself. Such a result has no
	_verdict_, whose _notes_ would say it. Missing if there is nothing to say.

*error*
	Why the test could not be started, or why the result is not complete.
	Missing if there is no such problem.

*warnings*
	Limits of the machine that may have influenced the test, see *LIMITS OF THE
	MACHINE*. With *leader*, each of the _agents_ has those of its machine.
	Missing if there are none.

Both commands stop the load, wait for the requests in flight and write the result when
they are interrupted with Ctrl-C or SIGTERM. The second time, they do not wait for these
requests any longer, but still write the result. The third time, or if they have not
ended 2 seconds after the second one, they end at once with only an _error_, and so
they do if the test has not started yet. A signal while they write the result ends
them without another word. Signals within 0.2 seconds of the first one count as the
same one. In the view of *--dashboard*, the key Ctrl-C does the same, see
*netanvil-dashboard*(7).

A signal that is ignored when a command starts stays ignored: SIGHUP with *nohup*, or Ctrl-C
for a command that a script has started in the background.

If the load has already ended by itself, the first signal cuts nothing off: they say
that they are waiting for the last requests, and the result is that of a test that was
not interrupted.

Whoever sends SIGTERM and kills the process some time later, such as a CI runner or
*docker stop* after 10 seconds, only gets a result if the test ends before that. Give a
shorter *--drain-timeout* then.

# EXIT STATUS

*0*
	The test was completed and met all criteria. The other commands ended
	normally.

*1*
	The test could not be started or completed, or the result could not be
	written. If there is a result, it is not that of the test that was asked
	for, for example because an agent was lost, the test was stopped through the
	control API, or the event log or control trace has gaps.

*2*
	The arguments or the configuration are wrong, or the machine cannot run
	the test, see *LIMITS OF THE MACHINE*. Nothing was sent to the target.
	Missing or unusable certificates are part of the configuration, for all
	commands.
	This includes tests that the agents refuse, for example because of an
	error in a plugin, unless an agent has another problem as well.

*3*
	The test was completed, but did not meet a criterion of *--require*, or not
	a single request succeeded.

*130*, *143*
	*test* or *leader* was interrupted by Ctrl-C (SIGINT) or SIGTERM. That is what
	a shell makes of a command that was ended by a signal, which these commands
	do to themselves after they have written the result. So Ctrl-C also ends a
	script or a loop that runs them.

	These take the place of _0_, _1_ and _3_, so only the result says whether the
	test has passed: _passed_ of the _verdict_ in JSON. That can be the case if
	the signal came when the load had ended by itself. The result is then
	complete and has no _error_.

	Other programs may show something else. *timeout* exits with 124 if it has
	sent the signal, and *make* deletes the file that the interrupted command was
	to make, which may be the result.

# LIMITS OF THE MACHINE

Before a test, each machine that generates load compares it with some limits of
its kernel. If no request could be sent at all, because there are not enough open
files for the workers and a connection, or no local ports, the test is refused.
Everything else is a warning, because it depends on the target or on an estimate.
After the test, there can be warnings about what the kernel counted meanwhile.

Warnings are in the log and in the result, with the name of the agent in a
distributed test. What the kernel does not tell, for example in a container, is not
mentioned. *netanvil-cli* never changes any of these settings.

*Local ports*
	Every TCP connection to the same address and port needs a local port of
	its own. By default there are 28232 (_net.ipv4.ip_local_port_range_). The
	side that closes a connection first cannot use its port again for 60
	seconds. If that is this machine, a test with a new connection for each
	request cannot do more than 470 per second to one address and port for
	longer than a minute. For loopback targets, the kernel only waits for a
	second.

	Reuse connections (*--connection-policy* _keepalive_), use more target
	addresses, ports or agents, or widen the range
	(*sysctl -w net.ipv4.ip_local_port_range="1024 65535"*). If services on
	this machine listen on ports in the new range, reserve those with
	_net.ipv4.ip_local_reserved_ports_. Or let the kernel reuse ports after a
	second (*sysctl -w net.ipv4.tcp_tw_reuse=1*).

*Open files*
	Every connection is an open file, and each worker needs four more, or
	five with an event log. A test needs seven for its control API, and one
	each for its control trace and its external metrics. An agent needs three
	for its leader and its certificates. The soft limit is raised to the hard
	limit at startup. Raise that one with _LimitNOFILE=_ for a systemd
	service, the ulimit _nofile_ of a container, or in _/etc/security/limits.conf_.

*CPU quota*
	A container with a CPU limit is stopped for the rest of each period, of
	usually 100 ms, in which it has used up its share. There is a warning if
	the timer thread alone would do that. Workers do not poll while they wait
	(see *--no-spin* of *netanvil-cli-test*(1)) if the quota is not more CPUs
	than there are workers. Do not limit the CPU of a load generator; reserve
	whole CPUs for it instead.

*Network card*
	This is only about high rates, and targets that are reached through a
	hardware device.

	The device can interrupt the CPU of the timer thread. Move its interrupts
	to other CPUs (_/proc/irq/N/smp_affinity_list_), or the test (*taskset*).

	It can have fewer receive queues than there are workers. Use more of them
	(*ethtool -L*), or let the kernel spread the work
	(_/sys/class/net/DEV/queues/rx-\*/rps_cpus_).

	Responses can arrive on another CPU than that of the worker that waits
	for them. This is only measured with *--health-sample-rate*. Use aRFS
	(*ethtool -K DEV ntuple on*) or RFS (_net.core.rps_sock_flow_entries_).

	Workers can be in another NUMA domain than the network card, so that all
	packets have to cross between them. A server with several sockets has
	several domains. Linux calls them nodes, and the one of the card is in
	_/sys/class/net/DEV/device/numa_node_. If it has enough cores for all
	workers and two more, start the test there with
	*numactl -N N -m N*, where _N_ is its number, or use its CPUs in
	*--cpu-layout*.

One more thing can matter, but is not checked:

*Idle CPUs*
	A CPU that sleeps deeply between two requests takes up to some hundred
	microseconds to wake up, which is part of low latencies. To compare, use
	*cpupower idle-set -D 10* before a test, and *cpupower idle-set -E*
	after it.

# CONCEPTS

The rate control system and protocol-specific flags are documented separately
since they are shared across *test*, *leader*, and (for rate control) the
*leader-server* HTTP API:

- *netanvil-rate-control*(7) covers static, step, and adaptive
  rate modes, constraint arbitration, and PID autotuning.
- *netanvil-protocols*(7) covers URL scheme dispatch (http://, tcp://, udp://,
  dns://, redis://), payload and framing flags, and protocol-specific modes.

# EXAMPLES

Simple HTTP load test at 1000 RPS for 30 seconds:

	netanvil-cli test --url http://target:8080/ --rps 1000 --duration 30s

Adaptive test with a latency ceiling of 200ms:

	netanvil-cli test --url http://target:8080/ --rate-mode adaptive --latency-limit 200

Distributed test across three agents:

	netanvil-cli leader --workers agent1:9090,agent2:9090,agent3:9090 --url http://target:8080/ --rps 5000 --duration 1m

# SEE ALSO

*netanvil-cli-test*(1), *netanvil-cli-agent*(1), *netanvil-cli-leader*(1),
*netanvil-cli-leader-server*(1), *netanvil-cli-watch*(1), *netanvil-cli-certs*(1),
*netanvil-cli-users*(1), *netanvil-cli-login*(1), *netanvil-dashboard*(7),
*netanvil-rate-control*(7), *netanvil-protocols*(7), *netanvil-test-server*(1)

Project: https://github.com/mtottenh/netanvil-rs

# AUTHORS

NetAnvil-RS Contributors.

# BUGS

Report bugs at https://github.com/mtottenh/netanvil-rs/issues.
