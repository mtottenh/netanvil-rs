netanvil-cli-certs(1)

# NAME

netanvil-cli-certs - make certificates for netanvil agents and leaders

# SYNOPSIS

*netanvil-cli* *certs* *init* [*--cluster* | *--ca* _DIR_]++
*netanvil-cli* *certs* *request* _ADDRESS_...++
*netanvil-cli* *certs* *request* *--as* *leader*++
*netanvil-cli* *certs* *sign* _FILE_ *--as* _KIND_ [*--name* _NAME_] [*--for* _LIFETIME_] [*--yes*]++
*netanvil-cli* *certs* *list*

# DESCRIPTION

With certificates (mTLS), a leader knows that it talks to the right agent, an
agent only obeys its leaders, and nobody else can read what they send. This
command makes these certificates. It needs no network and no other program.

A certificate is signed by a CA (certificate authority). Every machine has the
certificate of the CA, and believes what the CA has signed. *Whoever has the key of
the CA controls all these machines.* Each agent and each leader has a key of its
own, which never leaves its machine: it only sends a request to the CA, and gets
the certificate back. Neither of them is secret.

There are two kinds of certificates:

- *agent*: for the names and addresses of this agent. It is good for a server
  only, so nobody can use it to control another agent.
- *leader*: it can control every agent that trusts the CA.

There are none for the API of *netanvil-cli-leader-server*(1) and its users, nor
for programs that collect metrics.

# COMMANDS

*init*
	Without options, make everything for a try-out on this machine: a CA, and
	certificates for an agent and a leader here. Then show how to start both.
	The CA is only good for servers on this machine, which are _localhost_
	with all names below it, _127.0.0.0/8_, and _::1_. Its certificate says so,
	and programs like netanvil, OpenSSL and curl refuse any other server with a
	certificate of this CA.

*request* _ADDRESS_...
	Make a key for this machine, and a request for its certificate. An agent
	needs all names and IP addresses by which leaders reach it, without a
	port. A name can begin with _\*._ for all names with one more part. A leader
	has no address.

*sign* _FILE_
	Sign a request with the CA of this machine. Shows what the certificate will
	say and asks first. Only the key and the addresses come from the request.
	What else it asks for is left out. The certificate is written beside the
	request, with _.crt_ at the end of its name. The requests of all agents are
	called the same, so give each copy the name of its agent.
	Compare the key with the one that *request* has shown on the other machine.
	If they are the same, nobody has exchanged the request on its way. If this
	agent or leader already has a certificate, it is shown as well. One for
	another key can mean that somebody else uses the same name.

*list*
	Show the certificates that the CA of this machine has signed with *sign* and
	*init*: kind, name, last day, serial number, and addresses.

Nothing is ever replaced. If a file exists already, the command fails and
changes nothing.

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
	its certificate in _ca.crt_ and its key in _ca.key_, like one of
	_scripts/gen-certs.sh_. Machines that trust it keep their files. The key has
	to be in the form PKCS #8 without a passphrase, and the CA must not be
	signed by another one.
	What the CA has signed before stays valid. If that was not only for your
	leaders and, as servers, for your agents, make a new CA. See
	*USE WITH AGENTS AND LEADERS*.
	To move a CA that *init* has made, copy the whole directory instead. The list
	of the CA and the copies of its certificates belong to it.

*--as* _KIND_
	What the certificate is for: _agent_ or _leader_. Default: _agent_ (with
	*request*). With *sign* it has to be given, because the request does not
	decide it.

*--name* _NAME_
	With *sign*: what this agent or leader is called, in up to 64 characters out
	of _a-z_, _0-9_, _._, _\__ and _-_. Default for an agent: its first address.
	A leader needs one, for example the name of its machine or of the person
	who uses it.

*--for* _LIFETIME_
	With *sign*: how long the certificate is valid, as a number of days, hours
	or minutes, for example _30d_, _12h_ or _90m_. See *LIFETIMES*.

*--yes*
	With *sign*: do not ask. Needed if this is not run in a terminal.

# LIFETIMES

*--for* can shorten the life of a certificate, but not extend it:

- *agent*: at most 365 days, which is also the default
- *leader*: at most 90 days, which is also the default

A certificate never outlives its CA. Those made with *init* are valid for 1825
days (5 years). Certificates begin five minutes in the past, for machines whose
clocks are a little slow.

There is no way to take a certificate back before it ends. The CA has a list for
that, _crl.pem_, but it is empty, and agents and leaders do not read it. Use
*--for* to give a leader a certificate for a day or a week. If the key of a leader
got into wrong hands, make a new CA and new certificates for all machines.

# RENEWAL

A certificate that has ended is refused, so get the next one before that. *list*
shows when each of them ends. The key can stay the same, and so can the request.
On the machine with the CA, sign a copy of it that has another name, because the
certificate gets the name of the request and nothing is replaced:

	cp leader1.csr leader1-2.csr

	netanvil-cli certs sign leader1-2.csr --as leader --name leader1

Then replace _leader.crt_ on the machine of the leader, or _agent.crt_ on that of an
agent. Agents and *netanvil-cli-leader-server*(1) read it when they start, so
restart them.

For a new key, move the old key, its request and its certificate away and begin
with *request*.

# FILES

All of these are in the directory of *--certs*:

_ca.crt_
	Certificate of the CA. Every machine needs it.

_agent.key_, _agent.crt_
	Key and certificate of the agent on this machine.

_leader.key_, _leader.crt_
	The same for the leader.

_agent.csr_, _leader.csr_
	Requests made with *request*. Keep them for the next certificate, see
	*RENEWAL*. They are not secret.

_ca/_
	The CA itself, on one machine only: its key _ca.key_, its certificate, its
	list, and in _issued_ a copy of each certificate that it has signed. Keep a
	backup of this directory in a safe place. Without it, no machine can be
	added, and none can get a new certificate.

_crl.pem_
	The list of the CA, see *LIFETIMES*.

_.netanvil-new-\*_
	What is not finished yet. It can be left over if a command was killed: here,
	beside this directory, or beside a request. Delete it, as it can contain the
	key of a CA.

New files are only for the user who runs the command, so do this as the user of
the agent or the leader. The key of a CA is refused if others can read it, and so
are the certificate of a CA and the directory with it if others can write there.

# USE WITH AGENTS AND LEADERS

*netanvil-cli-agent*(1), *netanvil-cli-leader*(1) and
*netanvil-cli-leader-server*(1) do not look into the directory by themselves. They
need the options *--tls-ca*, *--tls-cert* and *--tls-key*, with which *init* and
*request* show how to start them.

Do not use *--trusted-san* for these agents. It compares host names, and a
certificate for a leader has none, so the agent would refuse it. Without the
option, an agent obeys everybody who has a certificate of its CA for a client, or
one that does not say what it is for.

If *init* has made the CA, these are only the leaders. One that was taken over
with *--ca* can have signed others before, for whatever purpose. All of them can
control the agents that trust this CA, and *list* does not show them. So make a new
CA unless you know that it has only signed for your agents, as servers, and for your
leaders.

Kind and name are in the certificate as a URI, for example
_netanvil:leader:leader1_. Agents and leaders do not look at it.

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

Try it with an agent and a leader on this machine:

	netanvil-cli certs init

A CA for a cluster, on a machine of its own:

	netanvil-cli certs init --cluster

On an agent, with a name and an address by which its leaders reach it:

	netanvil-cli certs request agent1.example.com 10.0.0.2

On a leader:

	netanvil-cli certs request --as leader

Copy the requests to the machine with the CA, and sign them there:

	netanvil-cli certs sign agent1.csr --as agent --name agent1

	netanvil-cli certs sign leader1.csr --as leader --name leader1

Copy each certificate back as _agent.crt_ or _leader.crt_, together with _ca.crt_.
Then start the agent, here with files in _/etc/netanvil_:

	netanvil-cli agent --listen 9090 --tls-ca /etc/netanvil/ca.crt --tls-cert /etc/netanvil/agent.crt --tls-key /etc/netanvil/agent.key

A certificate for a leader that is only needed today:

	netanvil-cli certs sign ann.csr --as leader --name ann --for 12h

Go on with a CA of _scripts/gen-certs.sh_. The first command has to say "TLS Web
Server Authentication" for each certificate of an agent, and nothing else.
Otherwise, create a new CA:

	openssl x509 -noout -ext extendedKeyUsage -in certs/agent-10.0.0.2.crt

	netanvil-cli certs init --ca certs

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-agent*(1), *netanvil-cli-leader*(1),
*netanvil-cli-leader-server*(1)
