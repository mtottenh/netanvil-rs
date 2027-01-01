netanvil-cli-test(1)

# NAME

netanvil-cli-test - run a single-node load test

# SYNOPSIS

*netanvil-cli* *test* [_OPTIONS_] _--url URL_ [_--url URL_ ...]++
*netanvil-cli* *test* [_OPTIONS_] _--plugin PATH_

# DESCRIPTION

Runs a load test from the local machine. Workers are spawned across I/O cores,
share nothing, and generate traffic against the target URL(s). Metrics are
collected via HDR histograms and emitted to stdout (text or JSON) at the end of
the test. Live metrics and mid-test rate changes can be exposed over an HTTP
control API (*--api-port*). To look at a test while it runs, use *--dashboard*.

For distributed tests across multiple nodes, see *netanvil-cli-leader*(1).

# TARGET OPTIONS

*--url* _URL_ (repeatable)
	Target URL. Required unless *--plugin* is specified. Pass multiple
	*--url* arguments for round-robin across targets. Scheme selects the
	protocol executor -- see *netanvil-protocols*(7).

*--plugin* _PATH_
	Path to a plugin script (_.lua_, _.rhai_, _.js_, _.py_) or WASM module (_.wasm_). The
	plugin generates the requests. It is given the *--url* targets, which
	also select the protocol. Without *--url*, the plugin has to return
	complete HTTP URLs of its own.

	To write a first plugin, in Lua or in WASM, see _docs/plugins.md_ in the
	source of the program.

*--plugin-type* _TYPE_
	_hybrid_ (Lua config -> native hot path), _lua_ (Lua per-request,
	compiled by LuaJIT), _rhai_ (Rhai per-request), _wasm_ (WASM per-request), _js_ (V8 JavaScript; requires *v8* feature),
	_python_ (Python per-request; requires *python* feature) or _auto_ (detect from extension). Default: _auto_.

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

# TEST DURATION AND RATE

*--rps* _N_
	Target requests per second (warmup RPS, at most 100, for *adaptive*
	mode, and an error in *step* mode). Default: _100_.

*--duration* _DURATION_
	Test duration: a number with the unit _ms_, _s_, _m_ or _h_, such as
	_500ms_, _10s_ or _1h_. Without a unit it is in seconds. Default: _10s_.

*--rate-mode* _MODE_
	Rate control mode: _static_, _step_ or _adaptive_. Default: _static_. See
	*netanvil-rate-control*(7) for the full flag set.

*--scheduler* _DISCIPLINE_
	_constant_, _poisson_ or _poisson:SEED_. Default: _constant_. See
	*netanvil-rate-control*(7).

The following rate-mode flags are documented in full in
*netanvil-rate-control*(7):

	*--steps*, *--min-rps*, *--max-rps*, *--limit*, *--latency-limit*,
	*--error-rate-limit*, *--setpoint*, *--latency-setpoint*, *--gains*,
	*--autotune-duration*, *--additive-increase*, *--ramp-warmup*,
	*--ramp-multiplier*, *--ramp-max-errors*, *--baseline-floor*,
	*--rate-config*, *--control-interval*, *--response-signal*,
	*--external-metrics-url*, *--external-metrics-field*, *--control-trace*

# WORKER AND TIMEOUT OPTIONS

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
	workers.

*--no-spin*
	Never poll while waiting for the next request. Without this, a worker wakes
	up shortly before a request is due and polls until then, for some 10 to 100
	microseconds, because requests would be late by the time it takes to wake
	up: with this option, typically by 10 to 40 microseconds instead of 1 or 2.
	It does not do so if there is a CPU quota that is not enough for all
	workers, and pauses when it has to wait for a CPU itself. It does not notice
	when others have to wait because of it. So use this option if the target or
	other work runs on the same CPUs or on their hyperthread siblings, if the
	machine is at its power limit, or to save energy.

*--timeout* _DURATION_
	Per-request timeout. A reply that has arrived by then still counts, also if
	this program only gets to it later. Default: _30s_ for HTTP, TCP and Redis,
	_5s_ for UDP and DNS.

*--max-in-flight* _LIMIT_
	Maximum concurrent requests per core: _auto_, _unlimited_ or a number.
	_0_ is the same as _auto_.
	Requests beyond the limit are not sent. They count as failed and as slow
	for *--require*, as earlier requests had no answer in time.
	_auto_ allows for as many as the rate and *--timeout* can produce, between
	1024 and 4096. Default: _auto_.
	Raise it for a slow server at a high rate: about rate × latency / cores
	requests are in flight on each core.

# END AND RESULT OF THE TEST

*--require* _CRITERION_ (repeatable)
	What the final result has to be like: a metric, one of _<_, _<=_, _>_ and
	_>=_, and a number. If it is not, the command ends with status 3. This
	does not influence the test itself; for that, see
	*netanvil-rate-control*(7). The metrics are:

	- _latency-pN_ and _service-time-pN_: any percentile, such as
	  _latency-p99.9_, in milliseconds. The service time does not include the
	  time that a request waited inside of the client, neither for its
	  start nor for a connection. But requests without an answer
	  count, even if all they did was wait, see below.
	- _error-rate_: failed requests in percent of all that were due
	- _rps_: completed requests per second
	- _throughput-send_, _throughput-recv_: in Mbps
	- _requests_, _successful-requests_, _failed-requests_, _timeouts_,
	  _dropped-requests_, _abandoned-requests_, _generator-errors_: numbers

	Every request that was due and did not succeed has failed, also if it was
	never sent. Only successful requests have a latency, and a request that got
	no answer counts as slower than any of them. Percentiles are about both
	together. If 4% got no answer, _latency-p95_ is at the slow end of those
	that did: it is higher than the 95th percentile of the report, which is only
	about successful requests, and the verdict says so. With 6%, there is no
	_latency-p95_, and a criterion about it is not met.

	These have failed and count as slow:

	- requests without an answer until *--timeout* or the end of the test
	- requests that were given up because they waited too long for one of
	  too few connections or sockets
	- requests not sent at the limit of *--max-in-flight*
	  (_dropped-requests_)

	The report has their number as _not included_ in the latencies, JSON as
	_unanswered_.

	These have failed, but do not count as slow, nor for the percentages above:

	- requests that the target turned down, with an error or by refusing the
	  connection
	- requests not sent because the load generator was too slow, or because
	  the plugin did not generate them

	But if more than half of the requests failed, no criterion about latency
	is met. Those of the last kind do not matter for that.

	The verdict lists how many there were of each kind. The _Error rate_ of
	the report above it, _error_ratio_ in JSON, is only about requests with an
	outcome.

	A test that keeps *--max-in-flight* requests waiting on purpose, at a rate
	that the target cannot reach, does not meet criteria for _error-rate_ or
	latency. Use _rps_, _timeouts_ or _abandoned-requests_ there.

	At least one successful request is always required.

*--warmup* _DURATION_
	Time at the beginning that does not count towards the result.

*--max-requests* _N_, *--max-errors* _N_, *--max-refused* _N_, *--max-bytes* _N_
	Stop the test before the end of *--duration* after this many requests,
	errors, failed attempts to connect, or received bytes, at least 1. The number of
	requests is exact. The others are checked while requests are in flight, so
	there can be more. This does not make the test fail; use *--require* for
	that.

*--drain-timeout* _DURATION_
	How long to wait for in-flight requests at the end of the test.
	Requests that are still unfinished then are reported as abandoned.
	Default: slightly more than *--timeout*, at most _10s_.

# PROTOCOL OPTIONS

Protocol-specific flags are documented in full in *netanvil-protocols*(7).
Summary:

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

# OBSERVABILITY OPTIONS

*--output* _FORMAT_
	_text_, for people, or _json_. Default: _text_. Both go to stdout. See
	*netanvil-cli*(1).

*--dashboard*
	Show the test on the whole terminal while it runs: whether the load is the one
	that was asked for, which side has the trouble if it is not, down to the thread,
	and the log. Keys can change the rate and stop the test. The usual output comes
	afterwards. Without a terminal, there is only that one. See
	*netanvil-dashboard*(7).

*--api-port* _PORT_
	Enable the HTTP control API on this port, on all interfaces. Allows
	mid-test rate changes, target updates, and live metrics polling via curl.
	See *CONTROL API* for the endpoints.
	It needs a certificate, _server.crt_ with the key _server.key_, and so do its
	clients: an _operator_ can do everything, others can only send a _signal_ or
	read _metrics_. The command *netanvil-cli certs init* makes all that is
	needed to use it on this machine, see *netanvil-cli-certs*(1).

	*POST /stop* ends the test, which then waits for its requests in flight
	until the drain timeout. A second *POST /stop* ends it at once. If the
	test has already come to its end by itself, the first one has no effect.
	While the test waits, all changes are refused with status 409.

	*PUT /targets* is refused with status 409 as well if a plugin would ignore
	new targets. The guide to plugins says when.

*--certs* _DIR_
	Directory with the certificates for the control API. The default is the one
	in the variable _NETANVIL_CERTS_, or else the first of these that exists:
	_~/.config/netanvil_ and _/etc/netanvil_.

*--event-log-dir* _DIR_
	Directory for per-request Arrow IPC event logs. Each I/O worker writes
	_events\_core\_N.arrow_ for post-test statistical analysis. The directory
	is created if necessary. A test is refused, before it sends anything, if
	the directory already has such files: use a new one for each test, or move
	or remove them.

	The log also has the requests of the warmup (*--warmup*), which the results
	leave out. They have _true_ in the column _warmup_, so leave out those rows
	before calculating percentiles to compare with the results. A request that
	failed is in the log as an error, also if its connection was refused. Not
	in it are requests that were never started, such as those dropped at the
	in-flight limit, and those that were abandoned because they were
	unfinished at the end. The results have the number of the latter as _abandoned\_requests_ ("Abandoned" in text). That
	does not include requests of the warmup.

	If the disk
	cannot keep up, events are left out. The results then say how many, and
	the command ends with status 1. If the disk is full, the file ends with
	the last batch that fit.

*--event-sample-rate* _FRACTION_
	Fraction (0.0-1.0) of requests to include in the event log. Default:
	_1.0_. Lower values reduce disk I/O at high RPS.

*--health-sample-rate* _FRACTION_
	Fraction (0.0-1.0) of HTTP socket reads after which to look at the
	connection: which CPU received the data (SO_INCOMING_CPU) and the state
	of TCP (TCP_INFO: round-trip time, retransmits). Default: _0.0_.

*--control-trace* _FILE_
	Record per-tick controller decisions to a JSONL file (adaptive mode
	only). See *netanvil-rate-control*(7). If it cannot be written
	completely, the command ends with status 1.

# CONTROL API

With *--api-port*, the test answers to:

- *GET /status* -- the state of the test and its most important numbers. The state is
  _running_, or _draining_ while the test waits for its last requests.
- *GET /metrics* -- all numbers as JSON, with the names that they have in the result.
  _window_ has those of the latest control interval. The messages in _first_errors_
  are _[hidden]_ for those who may not change the test.
- *GET /metrics/prometheus* -- the same for Prometheus.
- *PUT /hold* -- hold the rate, for example _{"rps": 500}_. 0 pauses the load.
  *PUT /rate* is an older name.
- *DELETE /hold* -- leave the rate to the controller again.
- *GET /controller* -- the rate controller, with the _editable_actions_ that it knows.
- *PUT /controller* -- change it, see *netanvil-rate-control*(7).
- *PUT /signal* -- give it an external signal, for example
  _{"name": "load", "value": 0.7}_.
- *PUT /targets* -- replace all targets, for example _{"targets": ["http://b:8080/"]}_.
- *PUT /headers* -- replace all headers, for example _{"headers": [["X-Load", "1"]]}_.
- *POST /stop* -- end the test, see *--api-port*.
- *GET /docs* -- a page for the browser about all of this, with the fields of most
  bodies and answers.

A request that is refused is answered with _{"ok": false, "error": "..."}_. The status
is 400 if the body is wrong, 403 if the certificate is not for this, and 409 if the test
has not started yet or sends no more requests. It is 413 if the body is larger than 64
KiB, or than 64 MiB with new targets, and 429 if there are more changes than the test
can take, or more than 600 of one client within a minute. *POST /stop* always works.

# SIGNALS

When it is interrupted with Ctrl-C or SIGTERM, *test* sends no more requests, waits
for outstanding ones until *--drain-timeout* and prints the result. If the load has
already ended by itself, it only goes on waiting, and the result is as if it had not
been interrupted. A second time, it stops waiting and prints the result. A third time,
or 2 seconds after the second one, it exits at once and without a result. It also does
so the first time if it has not started to send requests yet. A shell sees status 130 or
143, see *netanvil-cli*(1).

# EXIT STATUS

See *netanvil-cli*(1). In short: 0 if the test met all criteria, 3 if it did not,
1 if it could not be completed, 2 if the arguments are wrong.

# EXAMPLES

Fail a CI job if a release is too slow:

	netanvil-cli test --url http://target:8080/ --rps 500 --duration 2m --warmup 10s --require 'latency-p99 < 200' --require 'error-rate <= 0.1' --output json > result.json

Redis commands with a password:

	netanvil-cli test --url redis://target:6379 --redis-password-file redis.password --redis-command SET --redis-arg key --redis-arg value

Simple HTTP test at 1000 RPS for 30 seconds:

	netanvil-cli test --url http://target:8080/ --rps 1000 --duration 30s

The same, with a view of what happens:

	netanvil-cli test --url http://target:8080/ --rps 1000 --duration 30s --dashboard

Poisson arrivals against two targets, keepalive disabled:

	netanvil-cli test --url http://a.target:8080/ --url http://b.target:8080/ --scheduler poisson --connection-policy always-new --rps 500 --duration 1m

Adaptive with a latency ceiling and error cap:

	netanvil-cli test --url http://target:8080/ --rate-mode adaptive --latency-limit 500 --error-rate-limit 1.0 --duration 5m

PID holding p99 at 150ms, traces written for analysis:

	netanvil-cli test --url http://target:8080/ --rate-mode adaptive --latency-setpoint 150 --control-trace /tmp/trace.jsonl --duration 2m

TCP request-response against a netanvil test server:

	netanvil-cli test --url tcp://target:9000 --mode rr --request-size fixed:128 --response-size uniform:512,4096 --rps 2000 --duration 30s

Plugin-driven request generation with Lua:

	netanvil-cli test --plugin scripts/auth_flow.lua --rate-mode adaptive --latency-limit 300 --duration 1m

Live control API on port 8080 -- start the test in the background then poll:

	```
	cd ~/.config/netanvil
	netanvil-cli test --url http://target:8080/ --api-port 8080 --duration 1h &
	curl --cacert ca.crt --cert operator.crt --key operator.key https://localhost:8080/metrics
	curl --cacert ca.crt --cert operator.crt --key operator.key -X PUT https://localhost:8080/hold -H 'Content-Type: application/json' -d '{"rps": 5000}'
	```

The new rate applies at once, but _/metrics_ only shows it after the next control
interval.

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-leader*(1), *netanvil-dashboard*(7),
*netanvil-rate-control*(7), *netanvil-protocols*(7), *netanvil-test-server*(1)
