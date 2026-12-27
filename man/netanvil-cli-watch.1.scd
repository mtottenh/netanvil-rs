netanvil-cli-watch(1)

# NAME

netanvil-cli-watch - look at a test of a leader daemon in the terminal

# SYNOPSIS

*netanvil-cli* *watch* *--leader* _HOST:PORT_ [*--test* _ID_] [*--login* _DIR_]

# DESCRIPTION

Shows a test that *netanvil-cli-leader-server*(1) runs on the whole terminal of any
machine that can reach its API. It is the view that *--dashboard* shows of other tests:
whether the load is the one that was asked for, whether the target copes, and what each
agent and each of its threads does, with their logs. *netanvil-dashboard*(7) explains
the screens, the signs and the keys.

You have to be a user of the daemon, and to have logged in there from this machine
(*netanvil-cli-login*(1)). A _viewer_ can look at every test. A _submitter_ can also hold the
rate of the own tests and stop them, and an _operator_ do so with all tests. The keys for
that are only there if you may do it. What a test sends, and what its plugin prints, is
hidden if you may not change it.

The test does not depend on the view. It goes on when you leave that, which *q* and
Ctrl-C do without a question, and several people can look at the same test. Whoever
changes it with one of the keys does so for all of them.

The view stays when the test is over, so that you can go back to what has happened in it.
After you leave, the last line on the terminal says what became of the test, and where its
result is.

If the leader does not answer at the beginning, or closes the connection because it has too
many of them, this tries others for 10 seconds. Later, the view keeps what it has, says for how
long there has been nothing new, and tries again until you leave. If you leave just after you have
paused the test or changed something else, this waits up to 15 seconds for the leader's
answer to that, and says so. Ctrl-C ends it without.

# OPTIONS

*--leader* _HOST:PORT_
	Where the leader daemon listens, as you have named it to *netanvil-cli login*. The port is
	_8080_ if there is none. Required.

*--test* _ID_
	The test to look at. Default: the one that runs, or else the next one.

	This waits for a test that has not begun yet. One that is over can be looked at
	until the next one begins or the daemon ends. Whoever looks at it already sees
	its end in any case. *POST /tests* answers with the ID of the test, and *GET
	/tests* lists all of them.

*--login* _DIR_
	The directory of your login there, if that is one of your own (*netanvil-cli login*
	*--out*). Default: the one for this leader in _~/.config/netanvil-logins_.

	This reads the files again every 10 seconds. If your login ends meanwhile, the view
	says so with the command for the next one, and goes on as soon as you have used that
	on another terminal. The log of the view warns you before that, with _watch_ in front of
	the line.

# WHAT IT COSTS

This asks the leader once a second, over one connection. As long as somebody looks at a
test, its agents tell the leader more than usual, see *netanvil-dashboard*(7). Their
threads that measure have nothing to do with that.

# EXIT STATUS

*0*
	You have left the view. This says nothing about the test: for that, see the
	_verdict_ in its result.

*1*
	There was nothing to show: this is not a terminal, the leader does not answer or
	refuses the login, or it does not have this test any more.

*2*
	The arguments are wrong, or you have not logged in at this leader, or the login has
	ended.

SIGTERM, SIGINT, SIGHUP and SIGQUIT end it as they end other programs, with the terminal
in order. They have no effect on the test.

# ENVIRONMENT

*NO_COLOR*
	If it is set, there are no colours.

# EXAMPLES

Look at whatever runs, or runs next:

	netanvil-cli watch --leader leader.example:8080

At a certain test, with a login from a directory of your own:

	netanvil-cli watch --leader leader.example --test t-20261224-101500-3f2a --login ~/netanvil

# SEE ALSO

*netanvil-dashboard*(7), *netanvil-cli*(1), *netanvil-cli-leader-server*(1),
*netanvil-cli-login*(1), *netanvil-cli-users*(1)
