netanvil-cli-users(1)

# NAME

netanvil-cli-users - say who can log in at a netanvil leader daemon

# SYNOPSIS

*netanvil-cli* *users* *add* _NAME_ *--as* _ROLE_ *--ssh-key* _FILE_ [*--until* _DATE_]++
*netanvil-cli* *users* *set* _NAME_ [*--as* _ROLE_] [*--add-ssh-key* _FILE_] [*--remove-ssh-key* _FINGERPRINT_] [*--until* _DATE_] [*--end-logins*]++
*netanvil-cli* *users* *remove* _NAME_...++
*netanvil-cli* *users* *list*++
*netanvil-cli* *users* *reset-ca*

# DESCRIPTION

Whoever uses the API of *netanvil-cli-leader-server*(1) has to log in there, with
*netanvil-cli-login*(1), and gets a certificate for a short time. The daemon has a list of
those who may do that: people, and programs such as CI jobs or Prometheus. This command
changes the list. It has to run on the machine of the daemon, as the same user, and needs no
network. There is no other way to change the list: nobody can do it through the API.

An entry has a name, a role, and the public parts of one or more SSH keys. These are not
secret. A user proves with the private part that the entry is for him or her, and that part
never leaves the machine of the user.

The daemon does not start without a list, so *add* somebody first. It reads the list again
every 10 seconds, and checks each request against it, also on connections that are
already open. So whatever is taken away here ends within that time. The daemon also reads the
list each time before it accepts a test, so whoever was removed cannot submit another one.

# ROLES

The role decides what a user can do at the API:

- _operator_: everything there is, including plugins and the tests of others.
- _submitter_: submit tests without a plugin, change and stop the own ones, and see all
  others. For people who only need this, and for CI jobs.
- _viewer_: see all tests and results, also with *netanvil-cli-watch*(1).
- _signal_: send signals that change the rate of a test, for a program that measures
  something that netanvil cannot.
- _metrics_: read metrics, for Prometheus and other programs that collect them.

A role also decides how long a login lasts:

- _operator_: 1 day
- _submitter_: 8 hours
- _viewer_: 1 day
- _signal_: 30 days
- _metrics_: 30 days

# COMMANDS

*add* _NAME_
	Let somebody log in. Shows the complete command for that, which has to get to the user in
	a way that nobody else can change: it has the fingerprint of the CA by which the user
	recognizes the daemon. It contains nothing secret.
	Give each person and each program an entry of its own. The name is in the audit log, and
	can have up to 64 characters out of _a-z_, _0-9_, _._, _\__ and _-_.
	If the directory of the daemon does not exist yet, this creates it.

*set* _NAME_
	Change the role, the SSH keys or the last day of a user. Certificates that no longer fit
	end: all of them if the role is another one, and those that somebody has got with a key
	that was removed. They stay without effect if the change is undone, or if the last day is
	moved after it was over: the user has to log in again. The tests of the user stay the same
	ones.

*remove* _NAME_...
	Take users out of the list. This ends their certificates as well. Their tests go on, and
	the command names all that are waiting or running, so that an operator can stop them: the
	daemon accepts no others once the list has changed. If somebody of the same name is added
	later, that is another user, who has nothing to do with the tests of the first one.

*list*
	Show all users with their role, last day, the time of the last change, their ID, and the
	fingerprints of their SSH keys, and when the list was last changed. The audit log and the
	stored tests of the daemon have the same IDs.

*reset-ca*
	Make a new CA for the certificates that users get when they log in. All certificates of
	users end with the old one, so everybody has to log in again. Do this if somebody could
	have read _user-ca/ca.key_: with this key, one can make a certificate for each user in the
	list. The daemon goes on, and agents are not affected.

# OPTIONS

*--as* _ROLE_
	What the user may do: _operator_, _submitter_, _viewer_, _signal_ or _metrics_. See
	*ROLES*.

*--ssh-key* _FILE_
	With *add*: the public part of the SSH key with which the user logs in, such as
	_id\_ed25519.pub_. Can be given more than once. Ed25519 and ECDSA with P-256 work, also in
	hardware (security keys), which then has to be touched for each login. SSH certificates
	(_-cert.pub_) do not: this list says who somebody is, not an SSH CA.

*--add-ssh-key* _FILE_
	With *set*: the public part of one more key. Can be given more than once.

*--remove-ssh-key* _FINGERPRINT_
	With *set*: a key that does not count any more, as *list* shows it (_SHA256:..._). Can be
	given more than once.

*--until* _DATE_
	The last day on which the user can do anything, such as _2027-03-31_. It ends at midnight
	UTC, and cannot be in the past: to end everything at once, use *remove*. With *set*,
	_never_ takes the date away.

*--end-logins*
	With *set*: end the certificates of all logins so far, for the case that somebody could have
	a copy of one of them and its key. The user can log in again. If somebody could have the SSH
	key as well, remove that one instead, which also ends the logins with it.

*--results-dir* _DIR_
	That of the daemon. The list of users and the CA for their certificates are in it.
	Default: _/opt/netanvil-rs/results_.

*--users* _FILE_
	The list of users, if the daemon has it somewhere else. Default: _users.json_ in
	*--results-dir*.

*--certs* _DIR_
	Directory with the certificate for the API of the daemon, for the command that *add*
	shows. The default is the one in the variable _NETANVIL\_CERTS_, or else the first of these
	that exists: _~/.config/netanvil_ and _/etc/netanvil_.

# FILES

These are in the directory of *--results-dir*:

_users.json_
	The list. *netanvil-cli users* is the only program that writes to it, and the daemon only
	reads it. If it is damaged or gone, the daemon refuses everybody until there is a proper one
	again, and does not start. Tests that are waiting or running go on. If somebody puts back
	an older one, certificates that have ended since could count again: use *reset-ca* then.

_user-ca/_
	The CA for the certificates of users, which the daemon makes at its first start: its key
	_ca.key_, which only the owner can read, and its certificate _ca.crt_. Only this daemon
	trusts it.

_users.lock_, _user-ca.lock_
	Are empty. While one command changes the list or the CA, others wait.

_.netanvil-new-\*_
	What is not finished yet. If a command or the daemon was killed, it can be left over, also
	with the key of a CA that nothing trusts. The next change deletes it.

A backup of the directory brings back people who were removed since, so compare *list* with
what should be there before the daemon starts with it. Leave out _user-ca_: whoever can read the
backup could make certificates with it. The daemon makes a new one, and everybody logs in
again.

# ENVIRONMENT

*NETANVIL_CERTS*
	Directory with the certificate for the API if there is no *--certs*.

# EXIT STATUS

*0*
	Done.

*1*
	Nothing was changed. The message says why.

*2*
	The arguments are wrong.

# EXAMPLES

The daemon runs as the user _netanvil_, and only root can make its usual directory:

	sudo install -d -o netanvil -m 700 /opt/netanvil-rs/results

Ann looks after it:

	sudo -u netanvil netanvil-cli users add ann --as operator --ssh-key ann.pub

CI jobs submit tests until the end of the quarter:

	sudo -u netanvil netanvil-cli users add ci --as submitter --ssh-key ci.pub --until 2027-03-31

Prometheus reads the metrics:

	sudo -u netanvil netanvil-cli users add prometheus --as metrics --ssh-key prometheus.pub

Ann has a new laptop, and the old one was stolen:

	sudo -u netanvil netanvil-cli users set ann --add-ssh-key new.pub --remove-ssh-key SHA256:uNiVztksCsDhcc0u9e8BrFCd8E4OAJrLpI2Hm+Lk1ZM

On the new one, she logs in as for the first time. Where she has logged in before, the new key
is enough:

	netanvil-cli login leader.example --ssh-key ~/.ssh/new_ed25519

She has logged in on a machine of others, and does not know who could have copied the files:

	sudo -u netanvil netanvil-cli users set ann --end-logins

Bob has left:

	sudo -u netanvil netanvil-cli users remove bob

# SEE ALSO

*netanvil-cli-leader-server*(1), *netanvil-cli-login*(1), *netanvil-cli-watch*(1),
*netanvil-cli-certs*(1), *ssh-keygen*(1)
