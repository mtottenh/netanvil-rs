netanvil-cli-certs(1)

# NAME

netanvil-cli-certs - make certificates for netanvil services and their clients

# SYNOPSIS

*netanvil-cli* *certs* *init* [*--cluster* | *--ca* _DIR_]++
*netanvil-cli* *certs* *request* _ADDRESS_...++
*netanvil-cli* *certs* *request* *--as* _KIND_ [_ADDRESS_...]++
*netanvil-cli* *certs* *sign* _FILE_ *--as* _KIND_ [*--name* _NAME_] [*--for* _LIFETIME_] [*--yes*]++
*netanvil-cli* *certs* *install* _FILE_... [*--yes*]++
*netanvil-cli* *certs* *renew* _KIND_... [*--for* _LIFETIME_]++
*netanvil-cli* *certs* *list*

# DESCRIPTION

Every service of netanvil has a certificate, and only serves clients that have one
(mTLS). So a client knows that it talks to the right machine, the service knows who
the client is, and nobody else can read what they send. This command makes these
certificates. It needs no network and no other program.

A certificate is signed by a CA (certificate authority). Every machine has the
certificate of the CA, and believes what the CA has signed. *Whoever has the key of
the CA controls all these machines.* Each service and each client has a key of its
own, which never leaves its machine: it only sends a request to the CA, and gets
the certificate back. Neither of them is secret.

# KINDS OF CERTIFICATES

Each certificate says what its owner is, and that decides what the owner may do.
There are two kinds for services, which are found by the names and IP addresses in
their certificates:

- *agent*: for *netanvil-cli-agent*(1).
- *server*: for the API of *netanvil-cli-leader-server*(1), the control API of
  *netanvil-cli-test*(1), and the metrics of *netanvil-cli-leader*(1).

These are for clients. They have a name, but no address:

- *leader*: can control every agent. For a machine that runs
  *netanvil-cli-leader*(1) or *netanvil-cli-leader-server*(1).
- *operator*: can read metrics, see all tests and their results, send signals that
  change the rate of a test, submit tests, submit plugins that all agents then run,
  change and stop own tests, change and stop all tests and see everything in them. For
  people who look after a leader.
- *submitter*: can read metrics, see all tests and their results, submit tests,
  change and stop own tests. For people who only need this, and for CI jobs. Their own
  tests are those that somebody with the same name has submitted, so give each one a
  name of its own.
- *viewer*: can read metrics, see all tests and their results. For people who only
  want to look, also with *netanvil-cli-watch*(1), and for dashboards. What a test sends
  is hidden from them, and from submitters if it is not their own test.
- *signal*: can send signals that change the rate of a test. For a program that
  measures something that netanvil cannot.
- *metrics*: can read metrics. For Prometheus and other programs that collect them.

Nobody can do anything else. An operator uses agents only through the API of a
leader, and a leader can do nothing at that API. Whoever has the key of an agent or
another service can pose as this service at its address, but cannot use any other.

# COMMANDS

*init*
	Without options, make everything for a try-out on this machine: a CA, and
	certificates for an agent, for APIs, for a leader and for an operator. Then
	show how to use them.
	The CA is only good for servers on this machine, which are _localhost_
	with all names below it, _127.0.0.0/8_, and _::1_. Its certificate says so,
	and programs like netanvil, OpenSSL and curl refuse any other server with a
	certificate of this CA.

*request* [_ADDRESS_...]
	Make a key for this machine, and a request for its certificate. An agent
	or a server needs all names and IP addresses by which others reach it,
	without a port, and at most 100 of them. A name can begin with _\*._ for all
	names with one more part. Clients have no address.
	If there is a key or a certificate of this kind already, they stay in use
	until *install* replaces them. So an agent can get a certificate with other
	addresses while it runs. A second request of the same kind is refused as long
	as the first one waits for its certificate, and the message says how to go on.

*sign* _FILE_
	Sign a request with the CA of this machine. Shows what the certificate will
	say, and what its owner can do then, and asks first. Only the key and the
	addresses come from the request. What else it asks for is left out. The
	certificate is written beside the request, with _.crt_ at the end of its
	name. The requests of all agents are called the same, so give each copy the
	name of its agent.
	Compare the key with the one that *request* has shown on the other machine.
	If they are the same, nobody has exchanged the request on its way. If
	somebody with this kind and name already has a certificate, it is shown as
	well. One for another key can mean that somebody else uses the same name.

*install* _FILE_...
	Put a certificate that was signed for this machine in its place beside its
	key. Name the file that *sign* has made, together with _ca.crt_ if this
	machine does not have that yet. The certificate has to be for this key, the CA
	must have signed it, and it must not have ended. Otherwise nothing changes.
	_ca.crt_ decides who controls this machine. So if the one that comes along is
	another than before, or the first, this shows its fingerprint and asks. The
	machine with the CA shows the same one with *init*, *sign* and *list*.
	What was there before gets the ending _.old_. If this is interrupted, do it
	again.

*renew* _KIND_...
	Ask for the next certificate before the present one ends. This is the same as
	*request* with the addresses of the present certificate. If the CA is on this
	machine, as in a try-out, it signs at once, and the result is put in its place.
	A request that waits already is used. If this is interrupted, do it again. See
	*RENEWAL*.

*list*
	Show the certificates of this machine, and the fingerprints of the CAs that it
	trusts. If a CA of its own is there, also show what this has signed with *sign*
	and *init*. For each certificate, there are the kind, name, last day, serial
	number, and addresses. A certificate that has ended, or that none of these CAs
	has signed, is of no use. *list* names the command for the next one.

Only *install*, and *renew* where the CA is, replace something, and they keep what was
there before. No other command changes a file that exists.

# OPTIONS

*--certs* _DIR_
	Directory with the certificates of this machine. The default is the one in
	the variable _NETANVIL_CERTS_, or else the first of these that exists:
	_~/.config/netanvil_ and _/etc/netanvil_. If neither does, *init* and
	*request* create the first one.

*--cluster*
	With *init*: make a CA for servers on all machines, and nothing else. This
	is best done on a machine that is neither an agent nor a leader. Whoever
	takes over one of those then does not find the key of the CA.

*--ca* _DIR_
	With *init*: take over the CA in this directory instead, which has to have
	its certificate in _ca.crt_ and its key in _ca.key_. The key has to be in the
	form PKCS #8 without a passphrase, and the CA must not be signed by another
	one. Agents that trust it keep their files. Leaders and other clients need
	new certificates, see *CERTIFICATES OF OTHER PROGRAMS*.
	To move a CA that *init* has made, copy the whole directory instead. The list
	of the CA and the copies of its certificates belong to it.

*--as* _KIND_
	Whom the certificate is for: _agent_, _server_, _leader_, _operator_,
	_submitter_, _viewer_, _signal_ or _metrics_. Default: _agent_. With *sign* it
	has to be given, because the request does not decide it.

*--name* _NAME_
	With *sign*: what this machine, person or program is called, in up to 64
	characters out of _a-z_, _0-9_, _._, _\__ and _-_. Default for an agent or a
	server: its first address. All others need one.

*--for* _LIFETIME_
	With *sign*, and with *renew* where the CA is: how long the certificate is
	valid, as a number of days, hours or minutes, for example _30d_, _12h_ or
	_90m_. See *LIFETIMES*.

*--yes*
	With *sign* and *install*: do not ask. Needed if this is not run in a
	terminal.

# LIFETIMES

*--for* can shorten the life of a certificate, but not extend it:

- *agent*: at most 365 days, which is also the default
- *server*: at most 365 days, which is also the default
- *leader*: at most 90 days, which is also the default
- *operator*: at most 30 days, which is also the default
- *submitter*: at most 30 days, which is also the default
- *viewer*: at most 30 days, which is also the default
- *signal*: at most 30 days, which is also the default
- *metrics*: at most 30 days, which is also the default

A certificate never outlives its CA. Those made with *init* are valid for 1825
days (5 years). Certificates begin 5 minutes in the past, for machines whose clocks
are a little slow.

There is no way to take a certificate back before it ends. The CA has a list for
that, _crl.pem_, but it is empty, and no service reads it. Use *--for* to give
somebody a certificate for a day or a week. If the key of a leader got into wrong
hands, make a new CA and new certificates for all machines.

# RENEWAL

A certificate that has ended is refused, so get the next one before that. For now,
this is so for new connections: one that is open then can still be used. *list* shows
when each certificate ends. On the machine that needs it:

	netanvil-cli certs renew leader

There is then a new key and a request for it beside the present ones, which stay in
use. As for the first certificate, copy the request to the machine with the CA, and
the result back. The command shows how, for example:

	netanvil-cli certs sign leader1-2027-03-01.csr --as leader --name leader1

	netanvil-cli certs install leader1-2027-03-01.crt ca.crt

After a try-out with *init* alone, the CA is on the same machine. Then this is all:

	netanvil-cli certs renew agent server leader operator

Services read their certificates when they start, so restart them. That includes
*netanvil-cli-leader-server*(1) if it is about the certificate for its agents. After
that, delete the old key, such as _leader.key.old_: nobody needs it any more, but it is
good until its certificate ends.

If an agent or a server gets another address, use *request* with all of its addresses
instead of *renew*. The rest is the same.

# FILES

All of these are in the directory of *--certs*:

_ca.crt_
	Certificate of the CA. Every machine needs it, and it decides who controls the
	machine. It can have the certificates of several CAs, and counts for
	everything in this directory. For an agent in one cluster and a leader in
	another, use two directories.

_agent.key_, _agent.crt_
	Key and certificate of the agent on this machine.

_server.key_, _server.crt_
	The same for the APIs of a leader and of tests, and for the metrics of a
	leader.

_leader.key_, _leader.crt_
	The same for the leader, which shows it to agents.

_operator.key_, _operator.crt_, _submitter.key_, _submitter.crt_, _viewer.key_, _viewer.crt_, _signal.key_, _signal.crt_, _metrics.key_, _metrics.crt_
	The same for people and programs that use these services, for example with
	*curl*(1).

_agent.csr_, _server.csr_, _leader.csr_, _operator.csr_, _submitter.csr_, _viewer.csr_, _signal.csr_, _metrics.csr_
	Requests made with *request*. They are not secret, and not needed any more
	when the certificate is there.

_agent.new.key_, _agent.new.csr_, _agent.new.crt_ and so on
	The key for the next certificate, the request for it, and the certificate if
	that was signed on this machine, until *install* puts them in their places.

_ca/_
	The CA itself, on one machine only: its key _ca.key_, its certificate, its
	list, and in _issued_ a copy of each certificate that it has signed. Keep a
	backup of this directory in a safe place. Without it, no machine can be
	added, and none can get a new certificate.

_crl.pem_
	The list of the CA, see *LIFETIMES*.

_ca.crt.old_, _agent.crt.old_, _agent.key.old_ and so on
	What *install* or *renew* has replaced last. Nothing uses it any more. Delete
	the keys, see *RENEWAL*.

_certs.lock_
	Is empty. While one command adds or replaces something, others wait.

_.netanvil-new-\*_
	What is not finished yet. It can be left over if a command was killed: here,
	beside this directory, or beside a request. Delete it, as it can contain the
	key of a CA.

New files belong to the user who runs the command, so do this as the user of the
service or the client. A service does not start if others can read its key, or change
its certificate, that of the CA, or the directory. If one of the files is a symbolic
link, that also applies to the directory where it leads. The directories above these are
not checked: whoever can write into one of them can replace what is below it, and it is
up to the administrator of the machine who that is. A key that belongs to root may be
readable for a group, so that it can be shared with the user of a service, and then the
next one is for the same group. All can read the certificates that *install* writes, as
they are not secret.

# USE WITH OTHER PROGRAMS

*init* and *install* show the options for *curl*(1). A web browser needs key and
certificate in one file, which *openssl*(1) can make:

	openssl pkcs12 -export -in operator.crt -inkey operator.key -out operator.p12

Do not let a browser trust the CA for web sites: whoever has its key could then pose
as any of them.

Prometheus needs _scheme: https_, and in _tls_config_ the three files _ca_file_,
_cert_file_ and _key_file_.

In Kubernetes, the files can come from a secret. It needs _defaultMode: 0400_, because
a key that others can read is refused. For a program that does not run as root, set
_fsGroup_ in the _securityContext_ of the pod to the group of its user, who can then
read the files.

A proxy in front of a service has to pass on the connections as they are. If it ends
TLS itself, the service only sees the certificate of the proxy, so all its users can
do the same.

# WHEN A CONNECTION FAILS

*netanvil-cli* says what is wrong with a certificate and what helps. Others, such as
*curl*(1), only show a few words of OpenSSL. When the service has refused the client,
these are:

_certificate required_
	The client has shown none. For *curl*(1), see *USE WITH OTHER PROGRAMS*.

_unknown ca_
	Another CA has signed the certificate of the client than the one in _ca.crt_ of
	the service. On both machines, *list* shows the fingerprint of that, and which
	certificates it has not signed.

_certificate expired_
	By the clock of the service, the certificate of the client has ended, or its
	time has not come yet. Compare the clocks, and see *RENEWAL*.

_unsupported certificate_
	The client has shown the certificate of an agent or a server.

_certificate unknown_
	The client has shown something else that is of no use for it, for example the
	certificate of the CA.

When the client has refused the service, these are:

_unable to get local issuer certificate_
	The client does not know the CA of the service. It needs _ca.crt_ of that. For
	*curl*(1), see *USE WITH OTHER PROGRAMS*.

_no alternative certificate subject name matches_
	The certificate of the service is for other addresses. Use one of them, or get
	a certificate for this one as well.

Otherwise there is an answer that says more. Its status is 400 without _https_, and
403 if the certificate is good, but not for this.

The log of the service says whom it has refused, and why, in the lines with _audit:_.
There is at most one per minute that says the same. With *RUST_LOG*=_debug_, it has
every connection that failed.

# CERTIFICATES OF OTHER PROGRAMS

Services look for kind and name in a URI among the alternative names of a
certificate, for example _netanvil:leader:leader1_. A client is refused if there is
none, if there is more than one that begins with _netanvil:_, or if the certificate
does not say that it is for a client (extended key usage _clientAuth_).

So whatever a CA has signed for other purposes is of no use to a client. That also
goes for the certificates of leaders from *netanvil-rs* 0.1.36 and before: *init*
*--ca* goes on with their CA, but each leader needs a new certificate.

A leader accepts an agent whose certificate has no such URI if it is valid for the
address in *--workers*, and warns about it. So agents can keep what they have.
Another kind than _agent_ is refused.

# ENVIRONMENT

*NETANVIL_CERTS*
	Directory with the certificates if there is no *--certs*.

# EXIT STATUS

*0*
	Done.

*1*
	It could not be done, or somebody has answered no. The message says why.

*2*
	The arguments are wrong.

# EXAMPLES

Try everything on this machine. The output says how to go on:

	netanvil-cli certs init

A CA for a cluster, on a machine of its own:

	netanvil-cli certs init --cluster

On an agent, with a name and an address by which its leaders reach it:

	netanvil-cli certs request agent1.example.com 10.0.0.2

On a machine with *netanvil-cli-leader-server*(1), for its agents and for its API:

	netanvil-cli certs request --as leader

	netanvil-cli certs request --as server leader1.example.com 10.0.0.1

For somebody who uses this API, on the machine of that person:

	netanvil-cli certs request --as submitter

Copy the requests to the machine with the CA, and sign them there:

	netanvil-cli certs sign agent1.csr --as agent --name agent1

	netanvil-cli certs sign leader1.csr --as leader --name leader1

	netanvil-cli certs sign leader1-api.csr --as server --name leader1

	netanvil-cli certs sign ann.csr --as submitter --name ann

Copy each certificate back to the machine with its key, together with _ca.crt_, and put
them in their places. That of the agent:

	netanvil-cli certs install agent1.crt ca.crt

Both that of the leader and that of its API:

	netanvil-cli certs install leader1.crt ca.crt

	netanvil-cli certs install leader1-api.crt

Then the services find what they need:

	netanvil-cli agent

	netanvil-cli leader-server --workers agent1.example.com:9090

A certificate for a leader that is only needed today:

	netanvil-cli certs sign bob.csr --as leader --name bob --for 12h

Go on with a CA that has signed certificates for agents before:

	netanvil-cli certs init --ca certs

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-agent*(1), *netanvil-cli-leader*(1),
*netanvil-cli-leader-server*(1), *netanvil-cli-test*(1), *netanvil-cli-watch*(1)
