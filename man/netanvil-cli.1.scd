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

*NETANVIL_REDIS_PASSWORD*
	Password for Redis targets, unless *--redis-password-file* is given. All
	child processes inherit it, so prefer the file.

*RUST_LOG*
	Controls log verbosity via the tracing-subscriber crate. Takes
	precedence over *--debug*. Examples: *RUST_LOG=info*,
	*RUST_LOG=netanvil_core=debug,netanvil_http=info*.

# RESULTS

*test* and *leader* write the result to stdout, and everything else, such as the
log and the progress, to stderr. With *--output json*, stdout has exactly one JSON
document, also if the arguments are wrong or the test cannot run. In addition to
the measurements it has:

*verdict*
	Whether the test was completed and has _passed_, and the _criteria_ with
	the measured _actual_ values. If there is none, _reason_ says why.
	_failures_ has the number of requests that count as failed, by what became
	of them, and _notes_ explain those that were never sent. Missing if there
	is no result.

*error*
	Why the test could not be started, or why the result is not complete.
	Missing if there is no such problem.

*leader* stops its agents and writes the result when it is interrupted for the
first time, with Ctrl-C or SIGTERM. The second time, it ends at once with only an
_error_. A signal while it writes the result ends it without another word. One
that arrives when the test is ending anyway, within about its last 40 milliseconds,
can be too late to stop it: the result is then complete, and the exit status is that
of a test that was not interrupted. *test* ends at once and writes nothing.

# EXIT STATUS

*0*
	The test was completed and met all criteria. The other commands ended
	normally.

*1*
	The test could not be started or completed, or the result could not be
	written. If there is a result, it is not that of the test that was asked
	for, for example because an agent was lost, the test was stopped, or the
	event log or control trace has gaps.

*2*
	The arguments or the configuration are wrong. Nothing was sent to the
	target. This includes tests that the agents refuse, for example because
	of an error in a plugin, unless an agent has another problem as well.

*3*
	The test was completed, but did not meet a criterion of *--require*, or not
	a single request succeeded.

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
