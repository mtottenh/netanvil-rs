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
*netanvil-cli* *certs* *revoke* _NAME_|_SERIAL_... [*--yes*]++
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
  change the rate of a test, change and stop all tests and see everything in them. For
  whoever uses *netanvil-cli test --api-port*.
- *viewer*: can read metrics, see all tests and their results. For people who only
  want to look at such a test, and for dashboards. What it sends is hidden from them.
- *signal*: can send signals that change the rate of a test. For a program that
  measures something that netanvil cannot.
- *metrics*: can read metrics. For Prometheus and other programs that collect them from
  agents, from such a test, and from *netanvil-cli leader --metrics-port*.

Nobody can do anything else. Whoever has the key of an agent or another service can pose as
this service at its address, but cannot use any other.

*None of these is good for the API of a leader daemon.* Whoever uses that logs in there with
*netanvil-cli-login*(1), and the daemon itself makes a certificate for a short time, see
*netanvil-cli-users*(1). So the CA is only needed for machines, and not whenever somebody
comes or leaves.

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
	name that *request* shows.
	Compare the key with the one that *request* has shown on the other machine.
	If they are the same, nobody has exchanged the request on its way. If
	somebody with this kind and name already has a certificate, it is shown as
	well. One for another key can mean that somebody else uses the same name.

*install* _FILE_...
	Put what comes from the machine with the CA in its place: the certificate that
	*sign* has made, _ca.crt_, _crl.pem_, or all of them. The certificate has to be
	for a key of this machine, the CA must have signed it, and it must not have ended.
	The CA must have signed the list as well, and one that is older than the present
	one is refused. If anything is wrong, nothing changes.
	_ca.crt_ decides who controls this machine. So if there is another CA in it than
	before, or the first one, this shows its fingerprint and asks. The machine with
	the CA shows the same one with *init*, *sign* and *list*.
	A certificate and a key that were there before get the ending _.old_. If this is
	interrupted, do it again.

*renew* _KIND_...
	Ask for the next certificate before the present one ends. This is the same as
	*request* with the addresses of the present certificate. If the CA is on this
	machine, as in a try-out, it signs at once, and the result is put in its place.
	A request that waits already is used. If this is interrupted, do it again. With
	_ca_ instead of a kind, the CA itself gets another life. See *RENEWAL*.

*revoke* _NAME_|_SERIAL_...
	Take certificates away from their owners before they end, see *REVOKING*. A
	name means all certificates that it has, of every kind.

*list*
	Show the certificates of this machine, and the CAs that it trusts, with their
	fingerprints and lists. If a CA of its own is there, also show what this has
	signed with *sign*, *renew* and *init*. For each certificate, there are the kind,
	name, last day, serial number, and addresses. One that has ended, that was
	revoked, or that none of these CAs has signed, is of no use. *list* names the
	command for the next one.

Only *install* and *renew* replace a certificate or a key, and they keep what was there
before. *sign*, *renew* and *revoke* also write a new list of revoked certificates. No
other command changes a file that exists.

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
	_viewer_, _signal_ or _metrics_. Default: _agent_. With *sign* it has to be given,
	because the request does not decide it.

*--name* _NAME_
	With *sign*: what this machine, person or program is called, in up to 64
	characters out of _a-z_, _0-9_, _._, _\__ and _-_. Default for an agent or a
	server: its first address. All others need one.

*--for* _LIFETIME_
	With *sign*, and with *renew* where the CA is: how long the certificate is
	valid, as a number of days, hours or minutes, for example _30d_, _12h_ or
	_90m_. See *LIFETIMES*.

*--yes*
	With *sign*, *install* and *revoke*: do not ask. Needed if this is not run in a
	terminal.

# LIFETIMES

*--for* can shorten the life of a certificate, but not extend it:

- *agent*: at most 365 days, which is also the default
- *server*: at most 90 days, which is also the default
- *leader*: at most 90 days, which is also the default
- *operator*: at most 30 days, which is also the default
- *viewer*: at most 30 days, which is also the default
- *signal*: at most 30 days, which is also the default
- *metrics*: at most 30 days, which is also the default

A certificate never outlives its CA. Those made with *init* are valid for 1825
days (5 years). Certificates begin 5 minutes in the past, for machines whose clocks
are a little slow.

# RENEWAL

A certificate that has ended is refused, so get the next one before that. In the last
third of the life of a certificate, but at most 30 days before it ends, a service or a
leader that uses it says so in its log once a day. A leader also says it about the
certificates of its agents. *list* shows when each of them ends, and the metric
_netanvil_certificate_end_timestamp_seconds_ has the time for programs that watch it. At a
leader, _netanvil_node_certificate_end_timestamp_seconds_ has the same for its agents.

On the machine that needs the next certificate:

	netanvil-cli certs renew leader

A leader daemon has two that end at the same time, so there it is *renew leader server*.
There is then a new key and a request for it beside the present ones, which stay in
use. As for the first certificate, copy the request to the machine with the CA, and
the result back. The command shows how, for example:

	netanvil-cli certs sign leader1-leader-2027-03-01.csr --as leader --name leader1

	netanvil-cli certs install leader1-leader-2027-03-01.crt ca.crt crl.pem

After a try-out with *init* alone, the CA is on the same machine. Then this is all:

	netanvil-cli certs renew agent server leader operator

What runs reads its files again every 10 seconds, so nothing has to be started again,
and a test goes on. Files that do not fit together change nothing, and the log says why.
When the new certificate is in use, delete the old key, such as _leader.key.old_: nobody
needs it any more, but it is good until its certificate ends.

If an agent or a server gets another address, use *request* with all of its addresses
instead of *renew*. The rest is the same. A machine that was switched off until its
certificate had ended gets the next one in the same way. Nothing accepts the old one any
more, not even to renew it.

The CA ends as well. Give it another life where it is:

	netanvil-cli certs renew ca

Then *install* the new _ca.crt_ on every machine. The CA keeps its key, so the order does
not matter: the machines with the old and those with the new one trust each other until
the old one ends.

# REVOKING

If a key could have got into wrong hands, or somebody should not have access any more,
take the certificates away where the CA is:

	netanvil-cli certs revoke leader1

This shows what the name has, and asks. Then it writes a new list, _crl.pem_, with
everything that the CA has revoked so far. *Copy it to every machine with a leader*, and
put it in its place there:

	netanvil-cli certs install crl.pem

From then on, these machines refuse the certificate, also on connections that are already
open, and they give the list to all of their agents: a leader daemon looks every 60
seconds whether each agent has it, whether there is a test or not, and *netanvil-cli
leader* does so before its test and while that runs. Agents believe the CA and not the
leader, so it does not matter which leader comes first, nor who else has a test there. If
the certificate is on the list with which somebody controls that test, the agent ends it at
once. To end one without a list, see the examples in *netanvil-cli-agent*(1).

A machine without the new list still accepts the certificate. *GET /agents* of a leader
daemon shows in _revocation_lists_ what each agent goes by, and _warnings_ if one could not
be told. Each list has a number, and one machine never goes back to a lower one: if somebody
puts an older file there, a service puts its newer list back and says so in its log. *list*
shows the number of the machine on which you use it.

An agent writes a new list into its own _crl.pem_, so that it also counts after a restart. If
it cannot, for example because the directory is read-only, its log says so.

Somebody with a copy of a leader's key looks like this leader to every agent. So an agent
tells its leaders about the last test that somebody has brought with the name of each of
them: the serial number of the certificate, from where, when, and which test that was.
*netanvil-cli leader* shows this before its test. A leader daemon knows its own tests, so it
warns if somebody else has used its name, see *CERTIFICATES* in
*netanvil-cli-leader-server*(1). Then revoke that certificate, and get another one for the
leader with *renew*. This also ends a test that this leader is running. To keep it, *renew*
first, wait until the log of the leader says that it uses the new certificate, and then
revoke the old one by its serial number: the name would stand for both.

A list with a new date also comes along with each certificate that the CA signs. If a
list has not been replaced by the day that it names, there is a warning in the log, and it
still counts.

For a serial number instead of a name, only this certificate is revoked. That also works
for one of which the CA has no copy, because it was signed before *init* *--ca* took over
the CA.

The clients of a server do not get the list: neither *netanvil-cli login* nor *curl*(1)
notices that a certificate was revoked. So if the key of a server got into wrong hands, give
the service another address as well. *revoke* shows until when somebody could pose as the old
one.

# AFTER A BREAK-IN

Whoever has controlled a machine may have copied its keys. Switch it off, and do the
following before it is set up again with new keys. What there is to do depends on what the
machine was.

*An agent.* Its key does not control anything, but somebody could pose as this agent.
Revoke it, and replace the credentials for targets in the tests that this agent has got.

*A leader.* Its key controls all agents, and with that for its API (_server.key_), somebody
can pose as this leader daemon.

. Revoke all certificates of the leader. A daemon has two, and the one for its API can have
  another name: *netanvil-cli certs list* shows both where the CA is. Install the list on the
  machine of the next leader, which needs another address if it is a daemon. Start that one,
  and it gives the list to the agents. They end whatever somebody still runs with a revoked
  certificate.
. Tell all users of the daemon the new address, and that they must neither log in nor send a
  test at the old one any more, even if it answers as before. They do not get the list, so
  whoever has the old key could answer there until its certificate ends, which can take 90
  days, and would get their tests with the credentials in them. *revoke* shows that day. Do
  not give a leader the old address before that. *netanvil-cli logout* _LEADER_ deletes what
  the machine of a user remembers of the old one.
. Look at each agent with *GET /agents*, or at what *netanvil-cli leader* says before a
  test. Install the list by hand on every agent that does not have the new one.
. If somebody has used an agent in the name of the leader since then, and nobody knows that
  test, set up this agent again as well, because the test can have had a plugin. The log of
  the agent has a line for each test.
. Before the next leader daemon gets the list of users of the old one, look with
  *netanvil-cli users list* who is in it and what was changed when. Do not take over the
  CA for users, or replace it with *netanvil-cli users reset-ca*.
. Replace the credentials for targets in the tests that are stored there.

*The machine with the CA.* Its key can make certificates for everybody, so no list helps.
Stop all agents, make a new CA and new certificates for all machines, and replace _ca.crt_
everywhere before they start again.

*The computer of a user.* Remove the SSH key with *netanvil-cli users set*, see
*netanvil-cli-users*(1). That also ends every login with this key.

If a CA is only lost, everything goes on, but nothing can be renewed or revoked any more, so
do not wait until a certificate ends. Make a new CA, put its certificate and that of the old
one into one file, and *install* this file with the list of the new CA on every machine. Then
*renew* all certificates, let the new CA sign them, and at last *install* the _ca.crt_ of the
new CA alone.

The users of a leader daemon recognize it by its CA. If that is another one than before, each
of them needs the new fingerprint, which *list* shows, for the next login:

	netanvil-cli login leader1.example.com --ca-fingerprint sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08

# AN AGENT BESIDE A LEADER

Agents run the code of plugins. If a plugin ever got out of its limits, it could read
whatever the agent can read. With the key of a leader, an operator or a CA, it could control
all machines. So an agent refuses every test with a plugin as long as it can read a private
key that is not its own, and names the file. Its own keys are the one that it uses, and all
with the names _agent.key_, _agent.new.key_ and _agent.key.old_.

It looks for others in the directory of its own files, in that of _NETANVIL_CERTS_, in
_~/.config/netanvil_, in _/etc/netanvil_, in _~/.config/netanvil-logins_, where a login puts
its key, and in all directories below these, each time that it gets a plugin. It also looks
for the CA for the users of a leader daemon in _/opt/netanvil-rs/results_. It knows keys in
PEM format by their content, and files of PKCS #12 by their names, which end with _.p12_ or
_.pfx_. If there are more than 1000 files in all these directories, it runs no plugins
either, so do not put the files of the agent straight into a home directory. *It does not
find keys in other places or formats.* Those are up to you. Tests without a plugin run all
the same.

If both have to be on one machine, let the agent run as another user than the leader, with a
directory of its own, and keep that of the leader closed for it:

	netanvil-cli agent --certs /var/lib/netanvil-agent/certs

	netanvil-cli leader-server --workers localhost:9090 --certs /var/lib/netanvil-leader/certs

An agent that runs as root can read every key, so there it never runs a plugin beside one.

A try-out (*init* without *--cluster*) has all keys in one directory, and plugins run
there. Its keys are of no use for other machines, as its CA can only vouch for servers on
the machine itself. The agent looks at what the CAs in the _ca.crt_ in the directory of a
key can sign, and all of them have to be of this kind.

# FILES

All of these are in the directory of *--certs*:

_ca.crt_
	Certificate of the CA. Every machine needs it, and it decides who controls the
	machine. It can have the certificates of several CAs, and counts for
	everything in this directory. For an agent in one cluster and a leader in
	another, use two directories.

_agent.key_, _agent.crt_
	Key and certificate of the agent on this machine. If there are other CAs
	between one in _ca.crt_ and this certificate, those of the CAs come after it in
	the same file. There can be at most 3 other certificates in it. The one in
	_ca.crt_ is not needed there, nor is an older one of a CA that has been renewed.

_server.key_, _server.crt_
	The same for the APIs of a leader and of tests, and for the metrics of a
	leader.

_leader.key_, _leader.crt_
	The same for the leader, which shows it to agents.

_operator.key_, _operator.crt_, _viewer.key_, _viewer.crt_, _signal.key_, _signal.crt_, _metrics.key_, _metrics.crt_
	The same for people and programs that use these services, for example with
	*curl*(1).

_agent.csr_, _server.csr_, _leader.csr_, _operator.csr_, _viewer.csr_, _signal.csr_, _metrics.csr_
	Requests made with *request*. They are not secret, and not needed any more
	when the certificate is there.

_agent.new.key_, _agent.new.csr_, _agent.new.crt_ and so on
	The key for the next certificate, the request for it, and the certificate if
	that was signed on this machine, until *install* puts them in their places.

_crl.pem_
	What the CAs in _ca.crt_ have revoked, with one list for each of them, see
	*REVOKING*. Everybody can read it. A CA without a list cannot revoke anything
	here, and there is a warning about it. Services replace it when a leader brings a
	newer one.

	If there are other CAs between one of these and its certificates, add their lists
	to this file yourself, for example with *cat J.crl >> crl.pem*: *install* only
	takes lists of the CAs in _ca.crt_. A leader passes on those of the CAs that are
	in its own certificate file, and an agent takes those of the CAs that one in
	_ca.crt_ has signed itself. Lists of CAs further below, and lists that are only
	for some of the certificates of a CA, have to be on each machine.

	A list of such a CA that comes from a leader may have 128 KiB, and it is only
	taken if the lists of all these CAs fit into 512 KiB, with those that you have
	added. If they need more, add all of them on each machine yourself.

_ca/_
	The CA itself, on one machine only: its key _ca.key_, its certificate, its
	list, and in _issued_ a copy of each certificate that it has signed. Keep a
	backup of this directory in a safe place. Without it, no machine can be
	added, none can get a new certificate, and nothing can be revoked. If you
	have to go back to a backup, put the newest _crl.pem_ of any machine into it.
	Otherwise the CA would not know what it has revoked since.

_ca.crt.old_, _agent.crt.old_, _agent.key.old_ and so on
	What *install* or *renew* has replaced last. Nothing uses it any more. Delete
	the keys, see *RENEWAL*.

_certs.lock_
	Is empty. While one command adds, replaces or revokes something, others wait.

_.netanvil-new-\*_
	What is not finished yet. It can be left over if a command was killed: here,
	beside this directory, or beside a request. It can contain the key of a CA. The
	next command that writes something there deletes it.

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
	certificates it has not signed. A leader daemon only accepts what it has signed
	itself, so log in there with *netanvil-cli-login*(1).

_certificate expired_
	By the clock of the service, the certificate of the client has ended, or its
	time has not come yet. Compare the clocks, and see *RENEWAL*.

_certificate revoked_
	The CA has revoked the certificate of the client, see *REVOKING*.

_unsupported certificate_
	The client has shown the certificate of an agent or a server.

_certificate unknown_
	The client has shown something else that is of no use for it, for example the
	certificate of the CA, or its own together with more than 3 others.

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

For Prometheus, which reads the metrics of the agents, on its machine:

	netanvil-cli certs request --as metrics

Copy the requests to the machine with the CA, and sign them there:

	netanvil-cli certs sign agent1-agent.csr --as agent --name agent1

	netanvil-cli certs sign leader1-leader.csr --as leader --name leader1

	netanvil-cli certs sign leader1-server.csr --as server --name leader1

	netanvil-cli certs sign prometheus-metrics.csr --as metrics --name prometheus

Copy each certificate back to the machine with its key, together with _ca.crt_ and
_crl.pem_, and put them in their places. That of the agent:

	netanvil-cli certs install agent1-agent.crt ca.crt crl.pem

Both that of the leader and that of its API:

	netanvil-cli certs install leader1-leader.crt ca.crt crl.pem

	netanvil-cli certs install leader1-server.crt

Then the services find what they need:

	netanvil-cli agent

	netanvil-cli leader-server --workers agent1.example.com:9090

A certificate for a leader that is only needed today:

	netanvil-cli certs sign bob-leader.csr --as leader --name bob --for 12h

Three weeks before the certificate of an agent ends, on this agent:

	netanvil-cli certs renew agent

When a leader is not needed any more:

	netanvil-cli certs revoke leader1

Go on with a CA that has signed certificates for agents before:

	netanvil-cli certs init --ca certs

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-agent*(1), *netanvil-cli-leader*(1),
*netanvil-cli-leader-server*(1), *netanvil-cli-login*(1), *netanvil-cli-test*(1),
*netanvil-cli-users*(1)
