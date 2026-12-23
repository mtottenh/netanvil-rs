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
runtimes (Lua, WASM, JavaScript), and distributed execution across multiple
agent nodes.

Four operational modes are exposed as subcommands:

- *test* runs a single-node load test from the local machine.
- *agent* runs the node as a remotely controllable worker for a distributed test.
- *leader* drives a one-shot distributed test across a fleet of agents.
- *leader-server* runs a persistent leader daemon with an HTTP API and result
  queue, suitable for deployment as a systemd service.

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

# GLOBAL OPTIONS

*--debug*
	Enable debug/trace logging. Equivalent to *RUST_LOG=debug*.

*-h*, *--help*
	Print help.

*-V*, *--version*
	Print version.

# ENVIRONMENT

*RUST_LOG*
	Controls log verbosity via the tracing-subscriber crate. Takes
	precedence over *--debug*. Examples: *RUST_LOG=info*,
	*RUST_LOG=netanvil_core=debug,netanvil_http=info*.

# EXIT STATUS

*0*
	Test completed successfully.

*1*
	Configuration error, I/O failure, or test aborted.

# LIMITS OF THE MACHINE

Before a test, each machine that generates load compares it with some limits of
its kernel. If no request could be sent at all, because there are not enough open
files for the workers or no local ports, the test is refused. Everything else is
a warning, because it depends on the target or on an estimate. After the test,
there can be warnings about what the kernel counted meanwhile.

Warnings are written to the log, and are part of the result: at the end of the
text, and as _warnings_ in JSON, for each agent (_nodes_) in a distributed test.
What the kernel does not tell, for example in a container, is not mentioned.
*netanvil-cli* never changes any of these settings.

*Local ports*
	Every TCP connection to the same address and port needs a local port of
	its own. By default there are 28232 (_net.ipv4.ip_local_port_range_). The
	side that closes a connection first cannot use its port again for 60
	seconds. If that is this machine, a test with a new connection for each
	request cannot do more than 470 per second to one address and port for
	longer than a minute. Loopback targets do not have this problem.

	Reuse connections (*--connection-policy* _keepalive_), use more target
	addresses or ports or more agents, widen the range
	(*sysctl -w net.ipv4.ip_local_port_range="1024 65535"*; reserve the ports of services
	on this machine with _net.ipv4.ip_local_reserved_ports_), or allow ports
	to be reused after a second (*sysctl -w net.ipv4.tcp_tw_reuse=1*).

*Open files*
	Every connection is an open file, and each worker needs two more. The
	soft limit is raised to the hard limit at startup. Raise that one with
	_LimitNOFILE=_ for a systemd service, *--ulimit nofile=1048576* for a
	container, or in _/etc/security/limits.conf_.

*CPU quota*
	A container with a CPU limit is stopped for the rest of each period, of
	usually 100 ms, in which it has used up its share. The timer thread alone
	uses a full CPU from 20000 requests per second on. Do not limit the CPU
	of a load generator; reserve whole CPUs for it instead.

*Network card*
	Only for targets that are reached through a hardware device, and high
	rates. The device can interrupt the CPU of the timer thread: move its
	interrupts with _/proc/irq/N/smp_affinity_list_, or the test with
	*taskset*. It can have fewer receive queues than there are workers: use
	more (*ethtool -L*), or RPS (_/sys/class/net/DEV/queues/rx-\*/rps_cpus_).
	Responses can arrive on another CPU than that of the worker
	that waits for them, which is only measured if _health_sample_rate_ is set
	in the configuration: use aRFS or RFS.

The NUMA node of the network card is not checked. It is in
_/sys/class/net/DEV/device/numa_node_. If the workers fit on that node, start the
test with *numactl --cpunodebind=N --membind=N*.

Idle states of CPUs are not checked. If a CPU sleeps deeply between two requests,
it takes up to some hundred microseconds to wake up, which is part of low
latencies. To compare, run *cpupower idle-set -D 10* for the duration of the
test.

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

	netanvil-cli leader --workers agent1:9090,agent2:9090,agent3:9090 --agent-token-file netanvil.token --url http://target:8080/ --rps 5000 --duration 1m

# SEE ALSO

*netanvil-cli-test*(1), *netanvil-cli-agent*(1), *netanvil-cli-leader*(1),
*netanvil-cli-leader-server*(1), *netanvil-rate-control*(7),
*netanvil-protocols*(7), *netanvil-test-server*(1)

Project: https://github.com/mtottenh/netanvil-rs

# AUTHORS

NetAnvil-RS Contributors.

# BUGS

Report bugs at https://github.com/mtottenh/netanvil-rs/issues.
