netanvil-rate-control(7)

# NAME

netanvil-rate-control - rate control modes for netanvil-cli

# DESCRIPTION

*netanvil-cli* supports three rate control modes, selected via *--rate-mode*.
Each mode decides, at every control interval (default 3s), how many
requests-per-second the I/O workers should target for the next interval. This
page documents the conceptual model and all rate-related flags; see
*netanvil-cli-test*(1) and *netanvil-cli-leader*(1) for the per-command
invocation.

# MODES

*static* (default)
	Hold a constant target rate for the duration of the test. The rate is
	set by *--rps* and never changes. Use for steady-state throughput
	measurement.

*step*
	Transition through a series of rate/time waypoints defined by *--steps*.
	Each waypoint takes effect at its offset from test start. Use for
	staircase load profiles.

*adaptive*
	Constraint arbitration. Composes multiple constraints (latency ceiling,
	error rate cap, PID setpoint, external signals) and picks the RPS that
	satisfies all of them. See *CONSTRAINT ARBITRATION* below.

The former modes _pid_ and _ramp_ are rejected with an error. *adaptive* covers
both: *--setpoint* does what _pid_ did, and *adaptive* without a latency
option uses a multiple of the warmup baseline as the limit, as _ramp_ did.

# COMMON FLAGS

*--rps* _N_
	Target requests per second. For *static*, this is the held rate. For
	*adaptive*, this is the warmup rate, limited to 100 and to the range set by
	*--min-rps* and *--max-rps*. An error for *step*. Default: _100_.

*--rate-mode* _MODE_
	Rate control mode. One of _static_, _step_, _adaptive_.
	Default: _static_.

*--scheduler* _DISCIPLINE_
	Arrival-time scheduling discipline. _constant_ spaces requests at fixed
	intervals (lowest jitter). _poisson_ samples exponential interarrivals
	(realistic bursty load), and _poisson:SEED_ the same ones in every test.
	Default: _constant_.

*--control-interval* _DURATION_
	How often the rate is adjusted, from 1s to 60s. Default: _3s_.

*--rate-config* _FILE_
	Load a complete rate configuration from a JSON file. The file should
	contain a serialized *RateConfig::Adaptive* object. Used with *--rate-mode
	adaptive* and the _Adaptive_ configuration only, together with no other
	rate flag. Use for complex
	constraint arrangements that are tedious to express on the command line.
	Unknown fields and values that make no sense are errors. See *RATE
	CONFIGURATION FILE*.

# STEP MODE

*--steps* _SPEC_
	Step waypoints in the format _offset1:rps1,offset2:rps2,..._ where
	each _offset_ is relative to test start. For example, the value
	_0s:100,5s:500,10s:200_ starts at 100 RPS, jumps to 500 RPS at t=5s,
	and drops to 200 RPS at t=10s. Offsets accept duration syntax
	(_s_, _ms_, _m_).
	A rate of 0 pauses the load until the next step.

	The rate changes at these times, whatever *--control-interval* is. With
	*netanvil-cli-leader*(1), each agent changes its rate when the message of
	the leader arrives, so that is late by the latency of the network. An
	agent that does not answer can delay a change for the others by up to two
	seconds, until the leader gives it up. One that always answers just in
	time, after almost a second, does so for the whole test. One that misses the message gets the next within a few seconds.

# ADAPTIVE MODE

Adaptive mode raises the rate until a constraint objects. Each constraint
compares one metric with one limit or target, and the lowest rate that any of
them asks for is used. Without further options it limits p99 latency to a
multiple of what was measured during warmup.

*--min-rps* _N_
	Lowest rate. Default: _10_. With _0_ the controller still sends 1 request
	per second, because without requests it could not notice that the target
	has recovered.

*--max-rps* _N_
	Highest rate. Default: _10000_.

*--latency-limit* _MS_
	Threshold constraint: keep p99 latency below this value.

*--limit* _"METRIC < VALUE"_ (repeatable)
	Threshold constraint: keep any metric below this value. The metrics are
	_latency-p50_, _latency-p90_, _latency-p99_ (ms), _error-rate_ (percent),
	_throughput-send_, _throughput-recv_ (Mbps) and _external:NAME_, see
	*EXTERNAL SIGNALS*. For a signal of which low values are bad, use
	_"external:NAME > VALUE"_. A limit on a latency or on the error rate takes
	the place of the default one.

*--setpoint* _METRIC=VALUE_
	Setpoint (PID) constraint: keep a metric at this value. The metrics are the
	same. An external signal is expected to rise with the rate. If it falls,
	such as idle time or free memory, append _,falls_:
	_external:idle=20,falls_.

*--latency-setpoint* _MS_
	The same as *--setpoint* _latency-p99=MS_.

*--gains* _KP,KI,KD_
	Gains for the setpoint, see *Setpoint constraints*. Without them, they are
	tuned automatically.

*--error-rate-limit* _PERCENT_
	Threshold constraint: keep the error rate below this value. Takes the place
	of *--ramp-max-errors*.

*--ramp-warmup* _DURATION_
	Duration of the warmup phase, during which the rate is held and the baseline
	latency is measured. Default: _10s_.

*--ramp-multiplier* _FACTOR_
	Latency limit as a multiple of the baseline, unless there is another limit
	on a latency or a setpoint. Default: _3.0_.

*--baseline-floor* _MS_
	Lowest baseline to assume. Prevents sub-millisecond services from getting
	limits below the OS jitter envelope. Default: _4_. That is enough for
	kernels with a 100 Hz timer tick.

*--ramp-max-errors* _PERCENT_
	Maximum error rate. Default: _5.0_.

*--additive-increase* _RPS_
	Growth per 3 seconds as long as no limit is near, instead of 10%. The
	limit of 20% per 3 seconds still applies, so at low rates the growth is
	less. _rate_change_limits_ in *--rate-config* changes that.

*--autotune-duration* _DURATION_
	How long automatic tuning may wait for the target to respond to a change of
	the rate. It ends earlier when the response is complete, and is raised to 12
	control intervals, to 36s and to 3 feedback delays if it is shorter. If
	the target has begun to respond but has not settled by then, it is observed
	for up to 4 times as long. Default: _3s_.

These options can be combined. For example,
_--rate-mode adaptive --latency-limit 500 --error-rate-limit 1.0_ composes a
latency limit with an error cap. A limit of 1% on timeouts and on requests
dropped at the in-flight limit is always added.

For more complex arrangements (custom smoothing, backoff, persistence), write a
JSON config and pass it with *--rate-config*. Options that have no effect on the
rate mode or in combination with others are errors.

# RATE CONFIGURATION FILE

A file for *--rate-config* holds the whole configuration of adaptive mode. This
one keeps the p99 latency below three times what it is during the warmup, and the
error rate, timeouts and dropped requests below 1% each. Durations are text such as
_"10s"_, and metrics have the names _LatencyP50_, _LatencyP90_, _LatencyP99_,
_ErrorRate_, _ThroughputSend_, _ThroughputRecv_, _TimeoutFraction_ and
_InFlightDropFraction_.

; json: RateConfig
	```
	{
	  "type": "Adaptive",
	  "bounds": { "min_rps": 10, "max_rps": 20000 },
	  "warmup": { "rps": 100, "duration": "10s" },
	  "constraints": [
	    {
	      "type": "Threshold",
	      "id": "latency",
	      "metric": "LatencyP99",
	      "threshold_from_baseline": { "multiplier": 3.0 },
	      "persistence": 2
	    },
	    {
	      "type": "Threshold",
	      "id": "errors",
	      "metric": "ErrorRate",
	      "threshold": 1.0
	    },
	    {
	      "type": "Threshold",
	      "id": "timeouts",
	      "metric": "TimeoutFraction",
	      "threshold": 0.01
	    },
	    {
	      "type": "Threshold",
	      "id": "drops",
	      "metric": "InFlightDropFraction",
	      "threshold": 0.01
	    }
	  ]
	}
	```

_ErrorRate_ is in percent, the other two are fractions: 0.01 is 1%.

The limits on timeouts and dropped requests that the command line adds are not
added to a file. Keep the last one if *--max-in-flight* can be reached. A latency
limit or setpoint alone does not stop the rate there: the requests that are sent
can be fast enough while the others are dropped, however many these are.

# CONSTRAINT ARBITRATION

Settings that count ticks refer to ticks of 3 seconds, the default control
interval, whatever the actual interval is. A shorter interval makes the
controller react sooner; it does not change what a configuration means.

A longer interval makes it react later. Nothing is measured between two updates,
so one update never raises the rate by more than one tick's growth. But a sudden
loss of capacity shows only in the next window, and a setpoint waits for a second
window to be sure. With an interval of 10s, a target can be overloaded for 20s
or more. Use 3s or less if that matters.

## Threshold constraints

A threshold is a limit, enforced at exactly the configured value. Growth slows
down from 70% of the limit and stops at 95%. When the limit is reached for
_persistence_ ticks, the rate is cut: by 10%, by 25% or by 50% depending on the
severity (_backoff_). A smoothed value of more than three times the limit is
acted on at once, and so are two windows above the limit in a row, the second of
them with more than three times the limit. A single window above the limit, before
smoothing, only stops the growth.

The rate does not grow after a window in which fewer than half of the requests that
were due have completed, whatever their latency.

After a cut, the next one has to wait until the metrics can show the effect of
the first. This feedback delay is the control interval plus the p99 latency plus
the lag of the smoother; _cooldown.feedback_delay_ overrides it for targets that
react more slowly. Only if a metric is twice as bad as what the first cut was made
for, for two windows in a row, the second cut comes earlier. That is also the case
if smoothing still hid at the first cut how bad the metric was.

If somebody lowers the rate with a lower maximum, or with a hold that is released
soon after, the controller waits as long before it judges the new rate. Whoever
lowers it by more than 5% in every window therefore puts off the cuts. The wait ends
early if fewer than 80% of the requests that are due succeed in two windows in a row
(more with only a few requests per window): then it is not only the old requests that
are slow. A target that always fails many requests can therefore get a cut because of
the old ones. So can any target if those take more than 60s.

A limit given as _threshold_from_baseline_ needs a warmup and a latency metric.
If the warmup yields too few samples, the rate is held until there are enough.
Only latencies measured at the warmup rate count.

Error rate, timeouts and dropped requests are fractions of a number of requests. For
timeouts, that is the number of those that did not fail inside the client. Requests
that gave up waiting for a connection are errors, but say nothing about how often the
target answers. If every request fails inside the client, nothing is known about
timeouts, and the rate is held. The timeouts do not show that there are too few
connections, so a file needs a limit on _ErrorRate_ too, as the command line adds.
Without one, the rate only stops growing when more than half of the requests fail
inside the client.
At a low rate, one failed request is a large fraction of a window but proves
little. The controller therefore combines recent windows until the requests show
that the limit is, or is not, exceeded, and holds the rate until then. An outage
is conclusive within a window or two.

Only successful requests have a latency. For a latency constraint, requests that
waited in vain (timeouts, broken connections, no connection to spare) count as
slower than those: if they are more than 1%, the p99 limit is exceeded, and if
they are fewer, the p99 is higher than that of the successful requests, which the
progress shows. Requests not sent at the limit of *--max-in-flight* also raise the
p99, but not above the slowest successful request. How many of them are acceptable
is up to a constraint for _InFlightDropFraction_, which the command line adds with
a limit of 1%, but a file has to contain.

*--require* follows the same rule, except that dropped requests count like all
others that waited in vain. So a rate that is within all limits can still fail
_latency-p99_: if 0.7% time out and 0.7% are dropped, 1.4% have waited in vain. The
same can happen with fewer drops if the target turns down many requests, as the
fraction of drops is that of all requests, and the p99 is not about those that were
turned down. Use lower limits in a file if a test has to meet both.

Requests that the target turned down, with an error or by refusing the
connection, are not counted as long as they are at most half of all requests. How
many of them are acceptable is up to an error rate constraint, so add one if the
target sheds load that way. If more than half of all requests fail, every latency
limit is exceeded. With few requests per window, it takes several to tell.

## Setpoint constraints

A setpoint is a target that the metric is kept at. The controller works on the
logarithm of the rate and on the relative error
_e = (target - value) / target_:

	change of ln(rate) = kp \* (change of e) + ki \* e \* dt + kd \* (change of de/dt)

Gains therefore depend neither on the unit of the metric nor on the rate:

- _kp_ has no unit. With 0.05, a metric that moves away from the target by 10% of
  the target changes the rate by 0.5%.
- _ki_ is per second. With 0.005, a metric 10% below the target raises the rate by
  0.05% every second. It must not be zero.
- _kd_ is in seconds. 0 is a good choice for most metrics, which are noisy.

In JSON, for *--rate-config* or a submitted test, their names have the units:
_"gains": {"kp": 0.05, "ki_per_s": 0.005, "kd_s": 0}_.

If more than 1% of the requests got no answer, there is no p99, only a time that it
is longer than. _e_ is then -2, its limit, but only for intervals in which such
requests ended. (Automatic tuning uses an average of the latency, so a single such
interval gives a smaller error.) After these intervals, the rate is held until so
many others were answered that this cannot have gone on: 3 requests divided by the
fraction that got none, or a single one if none was answered before. So a short
pause of the target lowers the rate once, and a target that is really down gets less
load with every interval.

If pauses come again and again, the rate grows between them. A setpoint only
balances the two, so many more than 1% of the requests can be without an answer. It
is the limit on timeouts that prevents this. The command line adds it, but a
configuration file with a setpoint has to contain it: a threshold of 0.01 for
_TimeoutFraction_, as in the example above.

Without better knowledge, use _kp_ = 0.05 and _ki_ = 0.005. They are steady for
the latency of an overloaded queue, which is hard to control: at its capacity, a
few percent more load can multiply the latency. That was simulated with one server
and with 20, for limits from 50 to 500ms, for intervals from 1 to 3s, and with a
leader. Higher gains such as 0.2 and 0.05 are for metrics that follow the rate
about in proportion and within one interval, such as CPU load. On queues, the
rate then swings between a quarter and 1.25 times the right one.

Low gains take their time. Far below the target, the rate grows by the factor _e_
(2.7) in 1 / _ki_ seconds, so it needs about 8 minutes for 10 times the rate with
_ki_ = 0.005. Automatic tuning is faster.

Without explicit gains, the controller first approaches the target. If the metric
overshoots, it learns from that how slowly the target reacts, returns to just
below the rate that was too high, and continues more slowly. Then it holds the
rate for about 12s, or longer if the metric is noisy, lowers it by 14 to 33
percent, and derives gains from the size and the delay of the response. If the
target is so close to the usual value that the metric does not respond yet, it
continues at a higher rate. If the metric does not respond or does not settle, or
if it goes past the target so suddenly that there is nothing to measure, it logs a
warning and uses cautious gains. It tries at most three times. If the metric is
noisy, the response is averaged for longer, and what remains uncertain makes the
gains lower.

Tuning takes about 1.5 to 3 minutes if the metric follows the rate within a few
seconds, also for the latency of queues. After an outage during the tuning, it can
take 5 to 10 minutes. It takes longer the slower the target is. In simulations it
took:

- up to 5.5 minutes with a dead time of 15s and a lag of 5s
- up to 7.5 minutes with a dead time of 15s and a lag of 10s
- up to 14 minutes with a dead time of 5s and a lag of 20s, if the metric depends
  only weakly on the rate
- up to 12 minutes with a dead time of 30s and a lag of 5s

The worst case is a noisy metric with a target close to the value without load.
With a p99 of 75ms without load, a target of 110ms, noise of 30% and an interval of
3s, the rate needed between 6 and 38 minutes to get near the right one. Noise alone
then reaches the target again and again, so little can be learned at low rates. In
such a case:

- keep more distance between the target and the value without load,
- use a longer interval or more smoothing,
- or give the gains explicitly.

A target below the value without load cannot be reached at all: the rate goes down
to _min_rps_.

The result has a note if the last rate need not be the answer to the question which
rate the target can take:

- if the gains were still being tuned at the end of the test,
- if the metric was better than its target by more than 10% on average over the last
  minutes, and nearly all the time, although the rate was below its highest value,
- if it was worse in the same way, or by 5% if it had never been better,
- if another constraint kept the rate lower than the setpoint would have. The note
  names it.

There is no such note if the rate is held at the end. A metric that varies so much
that it crosses the target now and then can also hide a rate that is too low. That
was the case with a target of 50ms, 38ms without load and noise of 40%.

Make the test longer than the tuning takes, set _cooldown.feedback_delay_ to the known delay
to avoid an overshoot, or give the gains explicitly. With gains from a metric
that varies by 20% from window to window at an interval of 3s, it typically takes
2 to 3 minutes, and up to 11, to follow a capacity that halves or doubles.

## Policies

These apply to the result of all constraints:

- _increase_: growth per tick, by a factor (default 1.10) or by a fixed amount.
  By default it slows down near the rate at which the limit was last exceeded.
- _cooldown_: no increase for _min_ticks_ after a cut (default 2), or longer if
  the target has needed longer to recover.
- _rate_change_limits_: largest change per tick (default: +20%, -50%).
- _floor_: a cut stops at a fraction (default 0.8) of the highest rate that has
  proven healthy. If the limit is still exceeded there, the floor is given up.
  It never applies to timeouts, dropped requests or a severity above three.
  _null_ disables it.
- During the first half of the test, a ceiling that rises towards _max_rps_
  limits growth.

## Missing data

The rate never rises without evidence that the target is healthy:

- If requests are outstanding and none completes, the rate is held for 9s, or for
  two feedback delays if that is longer, and then halved repeatedly. Until the
  first request completes, the request timeout is waited for instead.
- If a metric is missing for less than _stale_after_ticks_ (default 3), the rate
  is held. After that, _on_missing_ decides: _Hold_ (default) prevents
  increases, _Backoff_ cuts the rate repeatedly, and _Ignore_ leaves the
  decision to the other constraints: the rate can then grow as if there were no
  limit for this metric. The log and the notes to the result say how long a
  signal was missing.
- With _Hold_, if the signal was beyond its limit or target at last, by the median of
  its last three values, the rate is first lowered once, by the factor by which that
  value was too high, but at most by half. There will be no other value that would
  lower it.
- A signal may have values less often than there are control intervals. If they
  usually come more than a tick apart, _stale_after_ticks_ counts these
  distances instead. The rate follows such a signal more slowly.
- During warmup, only timeouts and dropped requests can lower the rate.

## Holding the rate

*PUT /hold* on the control API holds the rate at a value and suspends the
controller. After *DELETE /hold*, an adaptive rate continues from the held one, or
from the nearest of its bounds, for example from the lowest after a pause (_0_). A
static rate returns to its value, and steps to the one that is due by then. The notes
to the result say at which rates somebody held it, and for how long, because the
figures are also about that time.

This and changes with *PUT /controller* take effect at once. */metrics* and
*/status* show the target rate of the last control interval until the next one.

## Accepted values

Durations are limited to 365 days, numbers to 1e15, and weights such as _alpha_
and _smoothing_ to the range from 0.001 to 1.

## Distributed tests

The leader runs the controller on what all agents together have measured since
their last reports. Percentiles are those of all requests of all agents. If no
agent has reported anything new, the rate stays as it is. Agents measure in
windows of one second, so the leader assumes that metrics are two seconds older
than in a local test.
It therefore reacts more slowly. If the metrics of a target arrive two control
intervals late or more, expect the rate to need 200 to 400 seconds to settle at
the new limit after a sudden loss of capacity.

# EXTERNAL SIGNALS

The controller can consume signals from HTTP response headers as an additional
metric source. A limit or setpoint for a signal that nothing provides is an
error. With *--api-port*, it is only a warning, as the signal can be pushed.

*--response-signal* _SPEC_ (repeatable)
	Extract a numeric value from a response header. Format: _Name_ or
	_Name:aggregation_ where aggregation is _mean_ (default), _max_, or
	_last_. *--limit* and *--setpoint* use it as _external:X-Load_. A
	constraint in *--rate-config* uses it as
	_"metric": { "name": "X-Load" }_, with
	_"direction": "LowerIsWorse"_ if low values are the bad ones. So does a
	test that is submitted to a leader.

*--external-metrics-url* _URL_, *--external-metrics-field* _FIELD_
	Poll a JSON object and use this field of it, as _external:FIELD_. For
	*netanvil-cli test*(1), the URL has to be http://. A leader also accepts
	https://. Proxy settings such as _http_proxy_ are not used, and redirects
	are not followed. Only a complete answer with a status from 200 to 299 counts.
	Otherwise the signal is missing.

A signal must be known to rise or to fall when the rate rises. *--limit* tells
from _<_ or _>_, and *--setpoint* from _,falls_. If that is wrong, the rate goes to
*--min-rps* or *--max-rps* and stays there. When that happens and the signal has
moved away from its limit or target, or at the lowest rate has hardly moved, there
is a warning in the log and in the notes to the result, 30 seconds after the rate
has got there. To _--max-rps_ that can take
half of the test because of the ceiling, and longer with a setpoint that has low
gains. In a shorter test, a wrong direction goes unnoticed. There is also a note if
the signal was beyond its limit or target at the end even at the lowest rate.

Signals can also be pushed with *PUT /signal* on the control API. A pushed value
is used until it is replaced, for at most 9 seconds. A source that stops pushing
is then treated as described in *Missing data*. The name of a signal can have up to
256 bytes, and 100 different ones can be pushed to a test within that time.

# CONTROL TRACE

*--control-trace* _FILE_
	Record per-tick controller decisions to a structured JSONL file. Each
	line captures the metrics summary, each constraint's output, the
	composition result, and the final rate decision. Only active in
	*adaptive* mode. Used for post-hoc controller analysis.

# EXAMPLES

The following fragments are flag sets to combine with *netanvil-cli test*(1)
or *netanvil-cli leader*(1) invocations.

Static rate for steady-state throughput:

	netanvil-cli test --rate-mode static --rps 5000 [...]

Step profile -- warm up, spike, recover:

	netanvil-cli test --rate-mode step --steps 0s:500,30s:5000,60s:500 [...]

Track p99 at 200ms:

	netanvil-cli test --rate-mode adaptive --latency-setpoint 200 [...]

Adaptive with latency ceiling and error cap:

	netanvil-cli test --rate-mode adaptive --latency-limit 500 --error-rate-limit 1.0 [...]

Keep the queue of the target at 50 entries, as it reports in a header:

	netanvil-cli test --rate-mode adaptive --response-signal X-Queue --setpoint external:X-Queue=50 [...]

Keep the target idle for 20% of the time:

	netanvil-cli test --rate-mode adaptive --response-signal X-Idle --setpoint external:X-Idle=20,falls [...]

Full adaptive config from JSON:

	netanvil-cli test --rate-mode adaptive --rate-config rate.json [...]

# SEE ALSO

*netanvil-cli-test*(1), *netanvil-cli-leader*(1), *netanvil-protocols*(7)
