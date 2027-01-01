netanvil-dashboard(7)

# NAME

netanvil-dashboard - the view of a running load test in the terminal

# DESCRIPTION

With *--dashboard*, *netanvil-cli test* and *netanvil-cli leader* show a test on the
whole terminal while it runs, and *netanvil-cli watch* shows one of a
*netanvil-cli-leader-server*(1) in the same way. The first screen answers whether the
load is the one that was asked for, whether the target copes, and whether this side does.
Below that is what is wrong, worst first. *Enter* opens the agent or thread that has the
trouble and says why it has it and what helps, *l* shows its log, and *Esc* goes back.

The view only looks at the test. With *test*, its thread has the lowest priority and
stays away from the CPUs of the threads that measure, if there is any other. The test
never waits for it or for the terminal, not even after Ctrl-S. After the view, the usual
output is on the terminal: warnings and errors, the last 1000 other lines of the log, and
the result.

There are new figures once per *--control-interval*, and with agents at least every 3
seconds. How old they are is at the top right. If nothing new comes for much longer than
that, *NO NEWS* is there, too. Then everything that was fine has a question mark, because
nobody knows whether it still is.

# PLACES AND SCREENS

There are up to three levels: the test, an agent, and a thread, which is an I/O worker
or the timer thread. A test on one machine begins at that machine. The line at the top
says where you are.

*1* Overview
	What is wrong, charts of the rate and the latency, and the agents or threads.
	For a thread: what it does with its time, the CPUs it may use and who else uses
	them, and how it compares with the other workers.

*2* Agents, or Threads
	All of them. *o* sorts them in another order, */* finds some by their names.

*3* Latency
	p50, p90 and p99, from the time that requests were due, and what the target took of
	that. The rest is time that they have waited in the client: because they started
	late, or for a free connection or socket. How long they waited for what is only
	known on average, so the charts divide the rest in that proportion. Two lines say
	how many requests wait for a connection right now, and how many got no answer,
	because the percentiles include neither. If a test does not wait for answers, such
	as one with *--no-response*, this is the time until a request was sent.

*4* Failures
	How many requests failed, for each reason, and which agents see that. Like the
	result, the totals leave out the warm-up.

*5* Control
	The rate and its limits. In adaptive mode, which limit holds the rate back.

*6* Log
	What the program has to say, with the agent and the thread that said it. _watch_ is
	the program in front of you, if the leader is another one. */* searches: each word
	has to occur in a line, and *!word* must not. *e*, *w*, *i* and *d* choose the
	least level. Lines that come at the same time and differ only in their numbers
	are in one, until *f* unfolds them. If the leader says the same about several
	agents, that line has their number instead of a name.

# WORDS AND SIGNS

*LOST?*
	An agent does not answer, or has had nothing new to say for a few seconds. Nobody
	knows what it does. Its part is missing in the figures of the test, and the first
	line says so.

*LOST*
	That went on for longer than it may. The other agents take over its share of the
	rate.

*STUCK*
	A thread has not reported.

*FAILS*
	More than 5% of the requests fail.

*SLOW*
	Answers take more than 5 seconds at the 99th percentile, or do not come, or too
	many requests are in flight, or the target answers less than 90% of the requests. If
	its answers take 2 seconds, these are the requests of 2 seconds before. It takes at
	least three intervals to see that, and more at a low rate, to tell it from chance.
	For the same reason, the word stays longer than the trouble: some seconds, up to
	half a minute with less than ten requests per second, and a minute or more with
	one or two.

*LATE*
	More than 10% of the requests start more than 1 ms late (at least ten, or half of
	them), or they start more than 5 ms late on average, or a busy worker drops more
	than 1% of them. The timer thread is late if it hands them out more than 1 ms late
	on average. This side is the reason, not the target. The load is late if far more is
	sent than asked for: these are requests that should have gone out before.

*WAITS*
	More than 10% of the requests in flight wait for a free connection, or for a free
	socket with UDP and DNS, and more than chance explains. Or those that are done have
	waited for longer than the target then took. If there is only one target,
	the view says how long a request needs it and how many more of them the rate needs.
	Whether the target or *--max-connections* should change is for you to say. For UDP,
	that option is *--udp-max-sockets*. The limit on open files can allow fewer than
	such an option does, and then the view says that.
	With HTTP/2, the server says how many requests a connection takes at a time. Nobody
	knows how many wait for that, and it is a part of the time of the target. Only
	waits for the connection itself are counted.

*LOW*
	Less than 99% of the rate that was asked for is sent, and none of the above says why.
	If something does, only the line about the load says *LOW*. At a low rate, or if
	requests come at random times, it takes a few intervals to tell it from chance.

A question mark or a dash is something that is not known, which is not the same as 0. So
the load has a question mark if some requests may never have been sent, because they still
wait or have ended while others waited. And the target has one if the test does not wait
for its answers.

What is lightly shaded should not be there: in a chart of the rate, requests that were
asked for and not done, and in one of the latency, time that requests have waited in the
client before they started. What is shaded more strongly there is their wait for a free
connection, which may be the fault of either side. A dashed line instead of it means less than half a line of
the chart.

The view applies these limits to each interval, agent and thread. If most threads have
the same trouble, it is one of their agent, and if most agents have it, one of the test.
The result says whether the client or the server was saturated during the whole test. It
has nearly the same limits, but for the rate it is 90%. So trouble that was
short, or that only some of the threads had, can be missing there.

# KEYS

*Up*, *Down*, *PgUp*, *PgDn*, *Home*, *End*
	Choose something in a list. *k*, *j*, *g* and *G* are the same as *Up*, *Down*,
	*Home* and *End*.

*Enter*
	Open it.

*Esc*, *Backspace*
	One step back. Never leaves the view.

*1* to *6*, *Tab*
	Another screen of the same place.

*[*, *]*
	The agent or thread before, after.

*l*
	The log of what is chosen, or has the trouble.

*/*
	Find agents or threads. In the log, search.

*e*, *w*, *i*, *d*, *f*
	In the log: the least level, and unfold lines.

*o*
	Sort in another order.

*Space*, *Left*, *Right*
	Stand still, and go through the past. Space goes on again.

*b*
	Back to when the chosen problem began.

*z*
	Charts of the whole test instead of the last figures.

*p*
	Pause: send nothing, apart from requests that already wait for a connection. Again:
	go on as before the pause. Asks first, and says what the rate will be then.

*h*
	Hold at a rate, which you type in: _1500_, _1,500_ and _1.5k_ are the same.

*r*
	Release: the rate is again what the test asks for. Asks first.

*s*
	Stop. Waits for the last requests and writes the result. Asks first.

*S*
	Stop at once. Gives up the requests in flight and writes the result. Asks first.

*q*
	Leave the view. The test goes on with the usual output. That of a leader-server
	goes on without anybody here.

*?*
	Help.

*Ctrl-L*
	Draw everything again, for example after another program has written to the
	terminal.

*Ctrl-C*
	See below.

*Ctrl-\\*
	End the program at once, as without the view. There is no result.

*Ctrl-Z*
	Stop the process, with everything it does: the test stands still, and requests
	that were due meanwhile are late. After *fg*, a warning says for how long.
	Agents of a *leader* that stands still go on for some seconds. Then they end the
	test, and it has failed.

What changes the test does so for all of it, also on the screen of an agent, and at
once. The figures show it with the next interval. If somebody has paused the test or held
its rate, a note in the result says so, because its figures are also about that time.

# CTRL-C

It never asks, and does what it does without the view. The first one stops the test, waits
for the requests in flight, and writes the result. The second one does not wait for them
any more. The third one ends the program without a result, and so does the time if it has
not ended 2 seconds after the second one. Whoever holds the key down has pressed it once,
but once more after every 2 seconds. A result of a test that was stopped is incomplete and
says so. Afterwards, the program ends itself with the signal, and a script that has
started it ends as well, see *netanvil-cli*(1).

Without the view, the terminal sends the signal to everything in front of it at once. In
the view, the others only get it when the program ends: the script, and whoever reads the
result from a pipe, such as *jq*, which has half a second to work with it before that. If
the pipe belongs to a script, too, as in *./tests.sh | jq*, a reader that waits for its
end gets the signal first, and has no output. A file does not have this problem.

*watch* only shows a test: there, Ctrl-C leaves the view as *q* does, and the test goes on.

SIGTERM does the same as Ctrl-C, but it closes the view at once. Whoever sends it may
kill the program some seconds later, and then nobody could restore the terminal. SIGHUP
and SIGQUIT end the program at once, as without the view.

# WHAT AGENTS TELL

While somebody looks at a test of a *leader* or *leader-server*, its agents tell it more
than usual: what each of their threads does with its time, the CPUs it may use, and which
programs have used the same CPUs, with their names but never with their arguments. Their
log comes as well, with what plugins print. An agent keeps the last 1000 lines of it in
memory, so what it said since the test began is there too, even if nobody looked then.

Whoever may look at the tests of a leader-server can see all of this for every agent. But
what a test sends is only for those who may change it. For all others, each text that
could say so is _[hidden]_. If the test has a plugin, that is every error and every line
of the log. If not, it is only the lines of the log below the level _info_.

# THE TERMINAL

The view needs 80 columns and 24 lines to show everything. With less it leaves out the
charts first, and then the least important columns. Below 40 columns or 8 lines, one
line is left. It works without colours if *NO_COLOR* is set, and with simpler signs if
the locale does not have UTF-8.

It uses the terminal of the process, and neither stdin nor stdout nor stderr. So both of
the last two can go to files:

	netanvil-cli test --dashboard --url http://target:8080/ --duration 10m --output json > result.json 2> log.txt

If there is no terminal, if it cannot show the view (*TERM=dumb*), or if the program
runs in the background, a warning says so, and the output is the usual one.

After an error, a panic or a signal, the terminal is as it was before. It is not if the
process is killed with SIGKILL or crashes in compiled code of a plugin, or if a signal
ends it while the terminal takes nothing, as behind a connection that hangs. Then type
*reset; tput rmcup*, even if you do not see it.

# EXAMPLES

Look at a test that runs for an hour, and keep its result:

	netanvil-cli test --dashboard --url http://target:8080/ --rps 5000 --duration 1h --output json > result.json

The same on two machines:

	netanvil-cli leader --dashboard --workers agent1:9090,agent2:9090 --url http://target:8080/ --rps 5000 --duration 1h --output json > result.json

Look at the test that a leader-server runs, from a machine on which you have logged in there
(*netanvil-cli-login*(1)):

	netanvil-cli watch --leader leader.example:8080

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-test*(1), *netanvil-cli-leader*(1),
*netanvil-cli-watch*(1), *netanvil-rate-control*(7)
