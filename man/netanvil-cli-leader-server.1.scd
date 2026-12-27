netanvil-cli-leader-server(1)

# NAME

netanvil-cli-leader-server - run a persistent netanvil leader daemon

# SYNOPSIS

*netanvil-cli* *leader-server* _--workers HOST:PORT,..._ [_OPTIONS_]

# DESCRIPTION

Runs a long-lived leader daemon that exposes an HTTP API for queueing, starting,
and inspecting distributed tests. Unlike *netanvil-cli-leader*(1) which runs a
single test and exits, *leader-server* accepts tests over HTTP,
executes them in sequence against a fixed pool of agents, and persists results
to disk.

This mode is intended for long-running deployments (systemd service, container
workload) where an external scheduler or UI drives test execution.
*netanvil-cli-watch*(1) shows the running test on any terminal.

# REQUIRED OPTIONS

*--workers* _HOSTS_
	Comma-separated list of agent addresses (_host:port_). The daemon
	contacts them at the start of every test.

# SERVER OPTIONS

*--listen* _ADDR_
	Listen address of the HTTP API: a bare port (_8080_) or _addr:port_. When
	only a port is given, it binds to all interfaces. Default: _8080_.

*--results-dir* _DIR_
	Directory where tests and their results are stored, each as one JSON
	file, which only the user who runs the daemon can read, as tests can
	contain credentials. The list of users and the CA for their certificates are there
	as well, see *netanvil-cli-users*(1), so a directory that others can change is refused.
	In a volume of a container, name one that does not exist yet, such as _/results/netanvil_.
	Kubernetes lets the group change it at the next start of a pod, unless that has
	_fsGroupChangePolicy: OnRootMismatch_.
	After a restart, the daemon runs the tests that
	were still queued and marks one that was running as failed. The files _leader-id_,
	_unwanted_, _last-uses_ and _complete-since_ let it recognize and end its earlier tests
	on the agents. If a test cannot be stored,
	for example because the disk is full, it is not accepted or not started. The result of
	one that was already running is only kept until the daemon ends, and _not_stored_ in
	the answers of the API says why. Default: _/opt/netanvil-rs/results_.

	Each daemon needs a directory of its own, as two of them would both run the tests that
	wait there. So a second one does not start, and names the process that has the directory
	already. This is what _daemon.lock_ is for. The file stays when the daemon has ended, but
	then it does not count any more, even if the process was killed. On a network file
	system, that can take a minute or two after a machine has crashed. If its server never
	notices that the machine is gone for good, delete the file.

*--max-results* _N_
	How many tests are kept after their end, with their results. That includes
	those that were cancelled before they began. If there are more, whoever has
	the most loses the one that ended first. So many tests of one person or
	program do not push out the results of those who have fewer. Tests that
	belong to nobody, because older releases have stored them, count as those of
	one more person. Default: _100_.

*--users* _FILE_
	The list of those who can log in, if it is somewhere else, for example in a volume of
	Kubernetes. The daemon does not start without a list. Default: _users.json_ in
	*--results-dir*.

*--audit-log* _FILE_
	File to which the daemon adds a line for each login, for each change that a client
	makes, and for clients that it refuses, see *AUDIT LOG*. Default: _audit.jsonl_ in
	*--results-dir*.

*--artifact-dir* _DIR_
	Directory in which submitted tests may create files, which is created if
	necessary. The _control_trace_ of a test is then the name of a new file
	in it. Without this option, tests that have one are refused. Event logs
	are written by the agents, each to its own *--artifact-dir*.

*--no-submitted-metrics-url*
	Refuse tests that have an _external_metrics_. The leader would poll
	it, so a submitter could reach what only the leader can, although all that
	is made of the answer is one number.

# SIGNALS

When it is interrupted with Ctrl-C or SIGTERM, *leader-server* cancels the running
test, unless that has sent all its requests, waits for outstanding requests until the test's drain timeout, stores the
result and exits with status 0. Queued tests run when it is started again. A second
time, it exits at once with status 1, and the agents stop when they notice that it
is gone. Signals within 0.2 seconds of the first one count as the same one, and one
that is ignored when it starts stays ignored.

systemd kills a service that takes longer to stop than _TimeoutStopSec=_, 90 seconds
by default. The running test then counts as failed, and its result is lost. Make it
at least 16 seconds longer than the longest drain timeout of your tests, and with
plugins by their time to load and three calls as well.

# USERS

Whoever uses the API has to be in the list of users, which *netanvil-cli-users*(1) changes on
this machine, and to log in with *netanvil-cli-login*(1). Then there is a certificate from the
daemon for a short time. No other certificate is accepted, also not one from the CA of the
agents. What users can do depends on their role in the list:

- An _operator_ can do everything. That includes plugins, any load on all agents, and
  the tests of others.
- A _submitter_ can submit tests without a plugin, and change and stop the own ones.
  That also means any load on all agents.
- A _viewer_ can see all tests and results, but change nothing.
- As a _signal_, a program can use *PUT /tests/{id}/signal*, and nothing else.
- With _metrics_, a program can read _/metrics/prometheus_ and _/health_, and nothing
  else.

What a test sends is only shown to operators and to the one who has submitted it. In
place of values of headers, bodies, payloads, the code of a plugin and what a URL asks
for after a _?_, all others see _[hidden]_. The same goes for the _first_errors_ of all tests
and every error of a test with a plugin, which can quote what is sent or its code, and for
what the daemon and the agents write to their logs about failed requests, or during a test
with a plugin. Everybody who can see tests sees the path of a URL, so no secret belongs
there.

The daemon reads the list again every 10 seconds, and twice for each new test, before and
after it is stored. Whoever is not in it any more, has another role, or has logged in with an
SSH key that was removed, is refused from then on, also on a connection that is already open.
Tests that were accepted before go on, whoever has submitted them. If the list is damaged,
everybody is refused with the status 503, and the log says why.

To log in, somebody needs no certificate and can say one thing: who they are, and how that
can be verified. At most 100 logins can wait for something else, 4 of them from one address,
and none for longer than 15 minutes.

# CERTIFICATES

All connections use certificates (mTLS), those to the agents as well as those to the
API. *netanvil-cli-certs*(1) makes them for services. The daemon needs two and does not start
without them:

- _leader.crt_ with the key _leader.key_, to use the agents. Each of them needs one
  that is signed by the CA in _ca.crt_ and valid for its address in *--workers*.
- _server.crt_ with the key _server.key_ for the API and the metrics. Whoever logs in
  recognizes the leader by the CA that has signed it.

The daemon reads its files again every 10 seconds, also during a test, so a new
certificate, CA or list of revoked certificates (_crl.pem_) needs no restart. Each
request is checked against the present ones, and so is each agent. Both certificates end
after 90 days. The daemon warns when it is time for the next one, also about those of the
agents of a test, see *RENEWAL* in *netanvil-cli-certs*(1). A test that would take longer
than one of these certificates is valid fails when its turn comes, and names the command
that helps, unless no certificate could last that long. The answer to *POST /tests* already
has this in _warnings_.

Every 60 seconds, also between tests, the daemon looks at all of its agents. One with an
older list of revoked certificates gets that of the daemon. Each agent also tells about the
last test that somebody has brought with the name of this leader. If that was not the daemon
itself, there may be a copy of its key, see *REVOKING* in *netanvil-cli-certs*(1). A warning
about it is in the log, in *GET /agents* and in the result of the next test, and
_netanvil_node_unknown_uses_total_ counts it. The tests of *netanvil-cli leader* with the
same certificate look like that, too.

*--certs* _DIR_
	Directory with these files. The default is the one in the variable
	_NETANVIL_CERTS_, or else the first of these that exists:
	_~/.config/netanvil_ and _/etc/netanvil_.

*--tls-ca* _PATH_, *--tls-cert* _PATH_, *--tls-key* _PATH_
	CA, certificate and key (PEM) for the agents, if they have other names or
	are somewhere else. It is an error if only some of the three are given. The
	list of revoked certificates is then _crl.pem_ beside the file of the CA.

*--api-tls-ca* _PATH_, *--api-tls-cert* _PATH_, *--api-tls-key* _PATH_
	The same for the API and the metrics. The CA is that of the certificate, for those who
	log in. It does not let anybody in.

*--allowed-host* _NAMES_
	Comma-separated list of host names. Web pages from these hosts may use the
	API from the browser of somebody with a certificate for it. All others are
	refused.

A proxy in front of the API has to pass on the connections as they are. If it ends
TLS itself, the API only sees the certificate of the proxy, so all its users can do
the same. Nobody can log in through such a proxy, as what the SSH key signs belongs to
one connection.

If a proxy or a tunnel runs on this machine, everybody who comes through it has a loopback
address, for which the daemon has no limit. So let the proxy limit how many connections one
address can have and open. Otherwise a single stranger can keep all others from logging in.

Strangers with thousands of addresses can open so many connections that the daemon has no time
for all, and closes some before they are open. That hardly concerns anybody from whose address
somebody has logged in or shown a certificate since the daemon was started (it remembers 1024
of them). Everybody else has to try again. *netanvil-cli login* and *netanvil-cli watch* do that
by themselves for 10 seconds. With another program, first repeat a request that only reads
something, until there is an answer:

	curl --cacert ca.crt --cert client.crt --key client.key --connect-timeout 2 --retry 20 --retry-delay 1 --retry-all-errors https://leader:8080/tests

On the machine on which this was measured, every second connection from a new address got
through with 1,500 new ones per second, and every fifth with 5,000. A firewall that only lets
through the networks of your users prevents all of that.

# AUDIT LOG

The daemon writes down who changes something. For each change, one line of JSON is
added to the file of *--audit-log*, which only the user of the daemon can read. The
same line is in the log of the daemon after _audit:_. This cannot be turned off, and
without the file the daemon does not start. If it cannot be written to later, the log
says so.

A line has the _time_ in UTC, _name_, _kind_ and _serial_ number of the certificate
that the client has shown, the ID of the _user_, its _address_, the _permission_ that it
needed, _method_ and _path_ of the request, the ID of the _test_, the name of the _signal_
if it is one, and the _status_ of the answer with its _error_. *netanvil-cli users list*
shows the same IDs.

Each login has a line as well. Its _proof_ says with which SSH key that was. If the line
cannot be written, nobody gets a certificate. If a login is refused, the reason is only
there, and not in the answer.

There are also lines for clients that are refused, with the status 403. Somebody who
does not even get a connection, because a certificate has ended or comes from another
CA, is there with _address_ and _error_ only. Requests that only read something, or
that were not possible, are not in the file. They are in the log with
*RUST_LOG*=_debug_.

Refusals and signals can come in any number. If the same one comes again and again, there
is at most one line per minute: for the first one at once, and for the last one at the
end of the minute, so it can come after others with a later _time_. _left\_out_ says how
many there were in between. A signal with another name or for another test is not the
same. If there are more than 100 different ones of one person within a minute, with however
many certificates, all further signals share one line per minute, and so do all further
refusals. So signals and refusals of one person add at most 130 MB a day. Refused logins
from one network always count as the same, as everybody can send one. The lines that still
wait for the end of a minute are written when the daemon is stopped, and are lost if it is
killed.

Every other change has a line of its own, so one person can make 600 changes within a
minute. The next one is answered with 429, and _Retry-After_ says in how many seconds there
is room again. Signals have no such limit. A test, or the hold of its rate, can always be
ended, and that has a line as well. There is none if nothing changes with it, for example
because nobody holds the rate.

The file grows with each change and with each login. Many jobs can share one entry in the
list, but it is only good for 600 logins within a minute. The file can be moved away at
any time, without a signal to the daemon: it then begins a new one, which only its user can
read. For example, with this configuration logrotate(8) keeps the last 90 days, if the
daemon runs as _netanvil_:

	```
	/var/lib/netanvil/results/audit.jsonl {
		daily
		rotate 90
		missingok
		notifempty
		nocreate
		compress
		delaycompress
		su netanvil netanvil
	}
	```

With _copytruncate_, lines that are written between the copy and the end of the old file
are lost.

In addition, *GET /tests/{id}* says who has submitted and stopped a test, and shows the
first 100 changes, at most 20 of them signals.

# METRICS OPTIONS

*--metrics-port* _PORT_
	Another port for Prometheus, on all interfaces. Exposes the same aggregated
	metrics as one-shot mode, so Prometheus scrape configuration is
	identical regardless of which leader variant is running. Clients need a
	certificate here as well, for example one for _metrics_, and get it by logging in
	at *--listen*. Omit to disable.

# HEALTH OPTIONS

*--health-listen* _IP:PORT_
	Another port, for Kubernetes and load balancers, which have no certificate.
	Everybody who can reach it can ask with *GET /health*, over plain HTTP,
	whether a restart would help, and nothing else. Omit to disable.

	The status is 200 if the daemon works. It is 503 if an error in the program
	keeps it from looking at its certificates or its list of users: until it is
	started again, it refuses everybody then, or starts no test. If Kubernetes
	does that, a running test ends, as whenever the daemon is stopped. If the
	daemon hangs, there is no answer. A restart would not help against anything
	else, such as agents that cannot be reached, or a disk that does not answer.
	The address has to be complete: _0.0.0.0:8081_ stands for all interfaces.
	For the settings of a probe, see *netanvil-cli-agent*(1).

# EXTERNAL METRICS

*--external-metrics-url* _URL_
	URL (http or https) to poll for external metrics during tests that do not
	have _external_metrics_ of their own. Requires
	*--external-metrics-field*.

*--external-metrics-field* _FIELD_
	JSON field name to extract from *--external-metrics-url* responses.

# HTTP API

The daemon has a REST-style API on *--listen*:

- *POST /tests* -- submit a new test (JSON). Required are
  _targets_, _duration_ and _rate_. Everything that *netanvil-cli-leader*(1) can
  do has a field. Unknown fields are errors, as are options that have no effect on
  the test. See *FIELDS OF A TEST*. The answer has the test, and _warnings_ if it would
  fail now, because of an agent that the daemon could not use when it looked last, or of a
  certificate that ends too early.
- *GET /tests* -- list all tests. The _status_ is _queued_, _running_,
  _completed_, _failed_ or _cancelled_. _completed_ means that every agent ran
  the test to its end.
- *GET /tests/{id}* -- fetch the status and metrics of a specific test. For a
  test that failed, _error_ says why, for example which agent rejected it.
  _submitted_by_ says whose test it is, _stopped_by_ who has cancelled it, and
  _changes_ what was done to it while it ran, each with the name and the ID of a user and
  the serial number of the certificate. _plugin_sha256_ says which plugin it has.
- *DELETE /tests/{id}* -- cancel a queued test or abort a running one, which then
  waits for its requests in flight. A second one ends that wait. Agents that do
  not confirm it within 4 seconds count as lost. The _action_ in the answer is
  _cancelled_ or _stopping_. If the load has already ended by itself, or the test
  has failed, it is _waiting_, and the first one has no effect. The status is 409
  once the test is over, and 500 if a cancelled test may run when the daemon is
  started again. Whoever does not know whether somebody else has sent the first one
  says what they want: _?now=true_ ends the wait or does not begin it, and
  _?now=false_ never ends it.
- *GET /tests/{id}/result* -- fetch the result, also that of a test which was
  cancelled or during which an agent failed. It has the state of each agent
  with _warnings_ about the limits of its machine (see *netanvil-cli*(1)), and in
  _verdict_ whether the test has passed its _criteria_. A test that did not is
  _completed_ nevertheless.
- *GET /tests/{id}/live* -- how the test and each of its agents are, for
  *netanvil-cli-watch*(1). While somebody asks for this, the agents also tell what
  their threads do and what is in their logs, see *netanvil-dashboard*(7). The daemon
  has it from the beginning of its latest test until the next one begins, in memory.
  Other programs should not rely on its form, which can change with every release.
- *GET /tests/{id}/metrics* -- the latest numbers of a running test, with the names
  that they have in the result. _window_ has those of the latest control interval.
- *PUT /tests/{id}/hold* -- hold the rate of a running test, for example _{"rps": 500}_.
  0 pauses the load. *PUT /tests/{id}/rate* is an older name.
- *DELETE /tests/{id}/hold* -- leave the rate to the controller again.
- *GET /tests/{id}/controller* -- the rate controller of a running test, with the
  _editable_actions_ that it knows.
- *PUT /tests/{id}/controller* -- change it, see *netanvil-rate-control*(7).
- *PUT /tests/{id}/signal* -- give it an external signal, for example
  _{"name": "load", "value": 0.7}_.
- *GET /agents* -- the agents as last seen, with _Idle_, _Running_ or
  _Unreachable_ as _state_, the name in the _certificate_ of each, and
  _certificate_until_, when that ends. _error_ says why an agent cannot be used,
  _last_uses_ which test each leader has brought last, _revocation_lists_ which
  certificates it refuses, and _warnings_ what should be looked at.
- *GET /metrics/prometheus* -- the numbers of the latest test for Prometheus, also with
  *--metrics-port*.
- *GET /health* -- always _ok_. Probes have no certificate, so *--health-listen* is for
  them.
- *GET /docs* -- a page for the browser about all of this, with the fields of most bodies
  and answers.

A request that is refused is answered with _{"ok": false, "error": "..."}_. The status
is 400 if the path, the query or the body is wrong, 403 if the certificate is not for
this, 404 if there is no such test, and 409 if it is not running or sends no more
requests. It is 413 if the body is too large, which can have up to 64 KiB, and up to 64
MiB and 2,000,000 values if it is a test, which can also have at most 500,000 targets. A
program should submit its test again later if the status is 429, as only 1,000 tests of
the same person can wait, which take up to 128 MiB of memory together, or 503, as only
some large ones are received at a time. A signal or another change is answered with 429
if there are more than the test can take, and so are more than 600 changes of one person
within a minute, see *AUDIT LOG*. A test without a _Content-Length_ counts as a
large one, however small it is. Whoever does not read a long answer, such as that of
*GET /tests*, gets the next one only after it, or 503 after 60 seconds. If nothing of the
long one could be sent for 3 seconds, it is cut off for the next one.

# FIELDS OF A TEST

The same JSON is the body of *POST /test/start* on an agent. Fields have the names
of options, and durations are text, such as _"30s"_. Fields that are left out have
the defaults of the options.

[[ *Field*
:- *Option*
|  _targets_, _plugin_, _cores_, _scheduler_
:  *--url*, *--plugin*, *--cores*, *--scheduler*
|  _rate_, _control_interval_
:  those of *netanvil-rate-control*(7)
|  _method_, _headers_, _body_
:  *--method*, *--header*, *--payload*. The body is text, or _{"base64": "..."}_
|  _error_threshold_, _tracked_response_headers_, _check_md5_
:  *--error-threshold*, *--track-header*, *--check-md5*
|  _protocol_
:  the options for TCP, UDP, DNS and Redis. Required for these targets
|  _http_version_, _timeout_, _max_in_flight_, _bandwidth_
:  the same
|  _connections_
:  an object with _connection_policy_, _connect_timeout_, _max_connections_,
   _dns_mode_ and _tcp_fast_open_
|  _tls_client_
:  *--target-\**. Certificates and keys are PEM text, not paths
|  _criteria_, _warmup_
:  *--require*, *--warmup*
|  _max_requests_, _max_errors_, _max_refused_, _max_bytes_, _drain_timeout_
:  the same
|  _spin_
:  _false_ is the same as *--no-spin*
|  _external_metrics_
:  _{"url": "...", "field": "..."}_, as *--external-metrics-url* and
   *--external-metrics-field*
|  _response_signal_headers_
:  *--response-signal*
|  _event_log_, _control_trace_, _health_sample_rate_
:  *--event-log-dir*, *--control-trace*, *--health-sample-rate*

_plugin_ is an object with the file of the plugin in Base64 as _source_ and its
_plugin_type_, for example _"Lua"_. _docs/plugins.md_ in the source of the program has a
complete test with one.

_max_requests_ is the exact number of requests of all agents together. Only if an
agent is lost there can be more, because the others replace what it did not
report. The other limits for the whole test are checked whenever the agents have
reported, which is once per control interval and at least every 3 seconds. Until
then the load goes on, so the result can exceed them.

Passwords for Redis, private keys in _tls_client_, and an
_external_metrics_ with a password in the URL are only kept in memory. What is stored and
returned has _[not stored]_ in their place. If the daemon is restarted while such
a test is queued, the test fails and has to be submitted again. _headers_ and
_body_ are stored as they are, even if they contain credentials.

# ENVIRONMENT

*NETANVIL_CERTS*
	Directory with the certificates if there is no *--certs*.

*RUST_LOG*
	Log verbosity. See *netanvil-cli*(1).

# EXAMPLES

Minimal deployment with two agents and a results directory, and certificates from
one of the usual directories:

	netanvil-cli leader-server --workers agent1:9090,agent2:9090 --results-dir /var/lib/netanvil/results

With a port of its own for Prometheus:

	netanvil-cli leader-server --workers agent1:9090,agent2:9090 --certs /etc/netanvil --results-dir /var/lib/netanvil/results --max-results 500 --metrics-port 9500

Before the first start, somebody has to be able to log in:

	netanvil-cli users add ann --as operator --ssh-key ann.pub --results-dir /var/lib/netanvil/results

Submit a test via curl, in the directory with the certificate of a login:

	curl --cacert ca.crt --cert client.crt --key client.key -X POST https://leader:8080/tests -H 'Content-Type: application/json' -d '{"targets": ["http://target:8080/"], "duration": "5m", "rate": {"type": "Static", "rps": 1000}, "criteria": ["latency-p99 < 200"]}'

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-users*(1), *netanvil-cli-login*(1),
*netanvil-cli-watch*(1), *netanvil-cli-leader*(1), *netanvil-cli-agent*(1),
*netanvil-cli-certs*(1), *netanvil-rate-control*(7), *netanvil-protocols*(7)
