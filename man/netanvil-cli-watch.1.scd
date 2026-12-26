netanvil-cli-watch(1)

# NAME

netanvil-cli-watch - look at a test of a leader daemon in the terminal

# SYNOPSIS

*netanvil-cli* *watch* *--leader* _HOST:PORT_ [*--test* _ID_] [*--certs* _DIR_]

# DESCRIPTION

Shows a test that *netanvil-cli-leader-server*(1) runs on the whole terminal of any
machine that can reach its API. It is the view that *--dashboard* shows of other tests:
whether the load is the one that was asked for, whether the target copes, and what each
agent and each of its threads does, with their logs. *netanvil-dashboard*(7) explains
the screens, the signs and the keys.

The test does not depend on the view. It goes on when you leave that, which *q* and
Ctrl-C do without a question, and several people can look at the same test. Whoever
changes it with one of the keys does so for all of them. Those keys are only there if your
certificate allows it, see *--certs*.

The view stays when the test is over, so that you can go back to what has happened in it.
After you leave, the last line on the terminal says what became of the test, and where its
result is.

If the leader does not answer, the view keeps what it has, says for how long there has
been nothing new, and tries again until you leave. If you leave just after you have
paused the test or changed something else, this waits a few seconds for the leader's
answer to that, and says so. Ctrl-C ends it without.

# OPTIONS

*--leader* _HOST:PORT_
	Address of the API of the leader daemon, which is its *--listen*. Its
	certificate has to be valid for this host. Required.

*--test* _ID_
	The test to look at. Default: the one that runs, or else the next one.

	This waits for a test that has not begun yet. One that is over can be looked at
	until the next one begins or the daemon ends. Whoever looks at it already sees
	its end in any case. *POST /tests* answers with the ID of the test, and *GET
	/tests* lists all of them.

*--certs* _DIR_
	Directory with your certificate, such as _viewer.crt_, its key _viewer.key_, and
	the CA in _ca.crt_. *netanvil-cli-certs*(1) makes them. The default is the
	directory in the variable _NETANVIL_CERTS_, or else the first of these that
	exists: _~/.config/netanvil_ and _/etc/netanvil_.

	That of a _viewer_ is enough to look at every test. With that of a _submitter_,
	you can also hold the rate of your own tests and stop them, and with that of an
	_operator_ do so with all tests. If there are several, the last of these counts.
	What a test sends, and what its plugin prints, is hidden if you may not change it.

	This reads the files again every 10 seconds, so a new certificate of the same kind,
	a new CA or a list of revoked certificates (_crl.pem_) needs no restart. If one of
	them cannot be used, the log of the view says why, with _watch_ in front of it.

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
	refuses the certificate, or it does not have this test any more.

*2*
	The arguments are wrong, or there is no certificate.

SIGTERM, SIGINT, SIGHUP and SIGQUIT end it as they end other programs, with the terminal
in order. They have no effect on the test.

# ENVIRONMENT

*NETANVIL_CERTS*
	Directory with the certificates if there is no *--certs*.

*NO_COLOR*
	If it is set, there are no colours.

# EXAMPLES

Look at whatever runs, or runs next:

	netanvil-cli watch --leader leader:8080

At a certain test, with certificates from a directory of your own:

	netanvil-cli watch --leader leader:8080 --test t-20261224-101500-3f2a --certs ~/netanvil

# SEE ALSO

*netanvil-dashboard*(7), *netanvil-cli*(1), *netanvil-cli-leader-server*(1),
*netanvil-cli-certs*(1)
