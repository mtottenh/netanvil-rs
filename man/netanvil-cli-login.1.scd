netanvil-cli-login(1)

# NAME

netanvil-cli-login, netanvil-cli-logout - get a certificate for the API of a netanvil leader daemon

# SYNOPSIS

*netanvil-cli* *login* _LEADER_ *--name* _NAME_ *--ssh-key* _FILE_ *--ca-fingerprint* _FINGERPRINT_ [*--out* _DIR_]++
*netanvil-cli* *login* _LEADER_ *--name* _NAME_ *--ssh-key* _FILE_ *--ca* _FILE_ [*--out* _DIR_]++
*netanvil-cli* *login* [_LEADER_] [*--out* _DIR_]++
*netanvil-cli* *logout* [_LEADER_] [*--out* _DIR_]

# DESCRIPTION

The API of *netanvil-cli-leader-server*(1) only serves clients with a certificate that the
daemon itself has given to them. *login* gets one for a short time, and *logout* deletes it.
How long it lasts depends on the role that the user has there, see *netanvil-cli-users*(1), for
example 1 day for an _operator_ and 8 hours for a CI job (_submitter_).

An SSH key proves who somebody is. The administrator of the daemon has added its public part
with *netanvil-cli users add*, and has got the first command from that, which is complete
except for the file with the key. From then on, this machine remembers what was in it, so
this is enough for the next certificate:

	netanvil-cli login

If the leader does not answer, or closes the connection because it has too many of them,
*login* tries others for 10 seconds.

Each login makes a new key for the certificate, which never leaves this machine.
*netanvil-cli-watch*(1) finds both by itself. For other programs, *login* shows how to use
them.

# THE SSH KEY

*ssh-keygen*(1) makes the proof, so it has to be installed (OpenSSH 8.2 or newer). It asks for the
passphrase of the key, or for a touch if the key is in hardware, and for a PIN if it was made with
_-O verify-required_. If an SSH agent has the key, the file with its public part is enough. This
program never sees the key.

Another key has to be added by the administrator first (*netanvil-cli users set*
*--add-ssh-key*). Then name it once, and the next logins use it:

	netanvil-cli login leader.example --ssh-key ~/.ssh/new_ed25519

What the key signs is only good for this connection to this leader and for this certificate, and
for nothing else, such as a login with *ssh*(1). A leader that is not what it claims to be can
do nothing with it.

*Do not forward an SSH agent* (*ssh -A*) to a machine for this: whoever administers it could log
in with your key as long as you are connected. Log in on your own machine instead.

If an SSH key without a passphrase is beside the certificate, as in a CI job, then whoever can
copy the one can also copy the other, and the short life of the certificate protects
nothing. Such an entry should have the role _submitter_, _metrics_ or _signal_, an SSH key that is
used for nothing else, and a last day (*users add --until*).

# WHICH LEADER THIS IS

Before anything is said to a leader, this program checks its certificate, which has to be for its
address, and from the right CA. For the first time, one of two options says which CA that is.
The administrator can give a fingerprint to everybody in a message, but it has to come in a
way that nobody else can change. There is no way to do without it: whoever could pose as the
leader would get all tests, with the credentials in them.

The CA of the leader is stored with the certificate. If the leader has got another one,
the next login fails. Ask the administrator whether this is right, and then use one of the
options again:

	netanvil-cli login leader.example --ca-fingerprint sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08

This program does not know which certificates the CA has revoked. If the key of a leader was
stolen, the administrator gives it another address. Then do not log in at the old one any
more, and send nothing there, even if it answers as before. *logout* deletes what this
machine remembers of it.

# OPTIONS

_LEADER_
	Where the daemon listens, as _HOST_ or _HOST:PORT_. The port is _8080_ if there is none.
	It has to be one of the addresses in the certificate of the daemon. It can be left out
	if this machine has only one login.

*--name* _NAME_
	What the list of users of the leader calls you.

*--ssh-key* _FILE_
	Your SSH key, for example _~/.ssh/id\_ed25519_. The file with the public part is enough if
	an SSH agent has the key.

*--ca-fingerprint* _FINGERPRINT_
	The CA that has signed the certificate of the leader. *netanvil-cli users add* and *netanvil-cli
	certs list* show it on the machine of the leader (_sha256:..._).

*--ca* _FILE_
	The same CA as a file (PEM), if you have that already.

*--out* _DIR_
	Directory for the certificate, for programs that expect it in a certain place. Default: one
	for each leader in _~/.config/netanvil-logins_. That of _leader.example:8080_ is called
	_leader.example\_8080_.

These are only needed for the first time, except for *--out*.

# FILES

These are in the directory of a login, which only you can open:

_client.crt_, _client.key_
	The certificate and its key, for example for *curl*(1). *login* replaces both, and shows how
	to use them.

_ca.crt_
	The CA of the leader, for programs that have to check its certificate.

_login.json_
	What the next login needs again: the leader, the name, and where the SSH key is.

*logout* deletes these files. The leader does not hear about it: a copy of the certificate and
its key would be good until it ends. If somebody could have one, the administrator can end that
with *netanvil-cli users set* _NAME_ *--end-logins*.

# PROGRAMS

A certificate for a program, such as Prometheus, lasts 30 days with the roles _metrics_ and
_signal_. Let a timer of the machine get the next one each week, with *--out* and as the user of
the program. Most programs read the files again when they need them. *examples/prometheus.yml* in
the source shows all of it.

A CI job logs in at its beginning, with the SSH key and the fingerprint among its secrets:

	netanvil-cli login leader.example --name ci --ssh-key ci-key --ca-fingerprint sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 --out certs

A test that is waiting or running does not need the certificate of whoever has submitted it.

# EXIT STATUS

*0*
	Done.

*1*
	It could not be done. The message says why.

*2*
	The arguments are wrong.

A leader does not say why it refuses a login. The reason is in its audit log, so ask its
administrator.

# EXAMPLES

For the first time, with the command that the administrator has sent:

	netanvil-cli login leader.example --name ann --ssh-key ~/.ssh/id_ed25519 --ca-fingerprint sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08

The next morning:

	netanvil-cli login

Look at the test that is running:

	netanvil-cli watch --leader leader.example

Get the list of all tests:

	curl --cacert ~/.config/netanvil-logins/leader.example_8080/ca.crt --cert ~/.config/netanvil-logins/leader.example_8080/client.crt --key ~/.config/netanvil-logins/leader.example_8080/client.key https://leader.example:8080/tests

At the end of a CI job:

	netanvil-cli logout --out certs

# SEE ALSO

*netanvil-cli*(1), *netanvil-cli-users*(1), *netanvil-cli-leader-server*(1),
*netanvil-cli-watch*(1), *curl*(1), *ssh-keygen*(1)
