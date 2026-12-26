//! `netanvil-cli users`: who can log in at the leader daemon of this machine.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use netanvil_certs::files::{self, quoted};
use netanvil_certs::{utc, Error, Fingerprint, Lifetime, Places, UserCa};
use netanvil_distributed::{result_store, TestStatus};
use netanvil_login::{roles, Proof, SshKey, Time, User, Users};
use netanvil_serve::{Kind, Name};

use crate::access::{help_on_places, DaemonFiles};
use crate::output::{columns, print, Failure};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,

    #[command(flatten)]
    files: DaemonFiles,

    #[arg(long, global = true, value_name = "DIR", help = help_on_places())]
    certs: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
enum Action {
    /// Let a person or a program log in
    ///
    /// Shows the command for that. Whoever logs in gets a certificate for a short time.
    Add {
        /// What this person or program is called
        name: Name,

        #[arg(long = "as", value_name = "ROLE", value_parser = role(), help = help_on_roles())]
        role: Kind,

        /// The public part of the SSH key with which this user logs in, such as
        /// id_ed25519.pub. Can be given more than once
        #[arg(long, value_name = "FILE", required = true)]
        ssh_key: Vec<PathBuf>,

        /// The last day on which this user can do anything, such as 2027-03-31 (UTC)
        #[arg(long, value_name = "DATE", value_parser = LastDay::parse)]
        until: Option<LastDay>,
    },

    /// Change what a user can do, or how a user logs in
    ///
    /// A new role and a removed key end the certificates that do not fit any more. The
    /// tests of this user stay the same ones.
    Set {
        name: Name,

        #[arg(long = "as", value_name = "ROLE", value_parser = role(), help = help_on_roles())]
        role: Option<Kind>,

        /// The public part of one more SSH key. Can be given more than once
        #[arg(long, value_name = "FILE")]
        add_ssh_key: Vec<PathBuf>,

        /// An SSH key that does not count any more, as list shows it. Can be given more
        /// than once
        #[arg(long, value_name = "SHA256:...")]
        remove_ssh_key: Vec<String>,

        /// The last day on which this user can do anything, or never if there is none
        #[arg(long, value_name = "DATE", value_parser = LastDay::parse)]
        until: Option<LastDay>,

        /// End the certificates of all logins so far. The user can log in again. For the case
        /// that somebody could have a copy of one of them and its key
        #[arg(long)]
        end_logins: bool,
    },

    /// Take away all that these users can do
    ///
    /// This also ends the certificates that they have. Their tests go on, and are named.
    Remove {
        #[arg(value_name = "NAME", required = true)]
        names: Vec<Name>,
    },

    /// Show all users
    List,

    /// Make a new CA for the certificates of users
    ///
    /// Everybody has to log in again. Do this if somebody could have read its key.
    ResetCa,
}

/// How long a user is in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastDay {
    Never,
    Until(Time),
}

impl LastDay {
    fn parse(day: &str) -> Result<Self, String> {
        if day == "never" {
            return Ok(Self::Never);
        }
        // The first second of the next day would look like another date.
        let end = format!("{day}T23:59:59Z").parse();
        let end = end.map_err(|_| "it has to be a day like 2027-03-31, or never")?;
        Ok(Self::Until(end))
    }

    /// The end of this day, which must not be over: `remove` is for those who should have
    /// nothing any more.
    fn time(self, now: SystemTime) -> Result<Option<Time>> {
        let Self::Until(end) = self else {
            return Ok(None);
        };
        ensure!(
            end > now.into(),
            "the last day ended at {}, so this user could do nothing. To take everything away \
             from somebody: netanvil-cli users remove NAME",
            utc(end.into())
        );
        Ok(Some(end))
    }
}

fn role() -> impl TypedValueParser<Value = Kind> {
    PossibleValuesParser::new(roles().map(Kind::as_str))
        .map(|word| word.parse().expect("one of them"))
}

fn help_on_roles() -> String {
    let lives = roles().map(|role| {
        let life = Lifetime::by_login(role).expect("one of them");
        format!("{life} for {role}")
    });
    format!(
        "What this user may do. A login lasts: {}",
        lives.collect::<Vec<_>>().join(", ")
    )
}

pub fn run(args: Args) -> Result<ExitCode, Failure> {
    print(&args.run()?)?;
    Ok(ExitCode::SUCCESS)
}

impl Args {
    fn run(self) -> Result<String> {
        let Self {
            action,
            files,
            certs,
        } = self;
        let (list, now) = (files.list(), SystemTime::now());
        match action {
            Action::Add {
                name,
                role,
                ssh_key,
                until,
            } => {
                let [first, others @ ..] = &proofs(&ssh_key)?[..] else {
                    bail!("this needs a --ssh-key");
                };
                let mut user = User::new(name.clone(), role, first.clone(), now)?;
                for other in others {
                    user.add(other.clone())?;
                }
                if let Some(until) = until {
                    user.until = until.time(now)?;
                }
                let mut said = create(files::above(&list))?;
                change(&list, now, |users| {
                    if users.iter().any(|user| user.name == name) {
                        return Err(Error::Refused(format!(
                            "{name} is in the list of users already. To change something: \
                             netanvil-cli users set {name}"
                        )));
                    }
                    users.push(user.clone());
                    Ok(())
                })?;
                said += &format!(
                    "{} {role}{}.\n",
                    can_log_in(&name),
                    match user.until {
                        Some(until) => format!(" until {}", utc(until.into())),
                        None => String::new(),
                    }
                );
                said += &how_to_log_in(&Places::new(certs)?, &name, &ssh_key);
                Ok(said)
            }
            Action::Set {
                name,
                role,
                add_ssh_key,
                remove_ssh_key,
                until,
                end_logins,
            } => {
                let new = proofs(&add_ssh_key)?;
                let until = until.map(|until| until.time(now)).transpose()?;
                let is_nothing = role.is_none() && until.is_none() && !end_logins;
                ensure!(
                    !(is_nothing && new.is_empty() && remove_ssh_key.is_empty()),
                    "nothing to change: use --as, --add-ssh-key, --remove-ssh-key, --until or \
                     --end-logins"
                );
                let user = change(&list, now, |users| {
                    let user = user_of(users, &name)?;
                    for key in &remove_ssh_key {
                        let count = user.proofs.len();
                        user.proofs.retain(|known| known.proof.subject != *key);
                        if user.proofs.len() == count {
                            return Err(Error::Refused(format!(
                                "{name} has no SSH key {key:?}. 'netanvil-cli users list' shows \
                                 which there are"
                            )));
                        }
                    }
                    for proof in new {
                        user.add(proof)?;
                    }
                    user.role = role.unwrap_or(user.role);
                    user.until = until.unwrap_or(user.until);
                    if end_logins {
                        user.end_logins()?;
                    }
                    Ok(user.clone())
                })?;
                Ok(format!("{}\n{IN_USE}", table([&user])))
            }
            Action::Remove { names } => {
                let removed = change(&list, now, |users| {
                    let mut removed = Vec::new();
                    for name in &names {
                        let id = user_of(users, name)?.id();
                        let (gone, left) = std::mem::take(users)
                            .into_iter()
                            .partition(|user| user.id() == id);
                        *users = left;
                        removed.extend::<Vec<_>>(gone);
                    }
                    Ok(removed)
                })?;
                let mut said = String::new();
                for user in &removed {
                    said += &format!("{} was removed.\n", user.name);
                }
                said += "From now on, the leader daemon accepts no test from a user who was \
                         removed. Everything else ends in a few seconds.\n";
                said += &tests_of(&removed, files.results())?;
                Ok(said)
            }
            Action::List => {
                let users = Users::read(&list).with_context(|| no_list(&list))?;
                Ok(format!(
                    "Who can log in, by {}, which was last changed at {}:\n{}",
                    list.display(),
                    utc(users.changed().into()),
                    table(users.iter())
                ))
            }
            Action::ResetCa => {
                let ca = files.ca();
                check_owner(files::above(&ca))?;
                UserCa::reset(&ca, now)?;
                Ok(format!(
                    "There is a new CA for users in {}. Everybody has to log in again.\n{IN_USE}",
                    ca.display()
                ))
            }
        }
    }
}

const IN_USE: &str = "The leader daemon goes by this in a few seconds.\n";

fn can_log_in(name: &Name) -> String {
    format!("{name} can log in as")
}

fn no_list(list: &Path) -> String {
    format!(
        "there is no proper list of users at {}. Use --results-dir if the daemon has another one",
        list.display()
    )
}

/// What identifies the owners of these files with public keys.
fn proofs(keys: &[PathBuf]) -> Result<Vec<Proof>> {
    let proof = |path: &PathBuf| {
        let shown = path.display();
        let public = std::fs::read_to_string(path);
        let public = public.with_context(|| format!("cannot read {shown}"))?;
        // Nobody should send that to anybody.
        ensure!(
            !public.contains("PRIVATE KEY"),
            "{shown} is a private key, which only its owner may have. This needs the public part, \
             which is in a file with the same name and .pub at the end"
        );
        SshKey::proof(&public).map_err(|why| anyhow!("{shown}: {why}"))
    };
    keys.iter().map(proof).collect()
}

/// There need not have been a daemon before. But everything has to belong to its user.
fn create(dir: &Path) -> Result<String> {
    let is_missing = |dir: &&Path| !dir.as_os_str().is_empty() && !dir.exists();
    // Nobody but the owner gets through any of these.
    let Some(new) = dir.ancestors().take_while(is_missing).last() else {
        return Ok(String::new());
    };
    files::create_dir_all(dir).with_context(|| {
        format!(
            "cannot create the directory for the leader daemon. If only root can: sudo install -d \
             -o USER -m 700 {}, with the user of the daemon as USER",
            quoted(dir)
        )
    })?;
    Ok(format!(
        "{} is new. If the leader daemon runs as somebody else than you, it and all in it have to \
         belong to that user: chown -R USER {}\n",
        new.display(),
        quoted(new)
    ))
}

/// Change the list of users, as the user who runs the daemon.
fn change<T>(
    list: &Path,
    now: SystemTime,
    change: impl FnOnce(&mut Vec<User>) -> Result<T, Error>,
) -> Result<T> {
    check_owner(files::above(list))?;
    Ok(Users::change(list, now, change)?)
}

/// The daemon could not read what somebody else puts there, not even root.
fn check_owner(dir: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(dir);
    let metadata = metadata.with_context(|| format!("cannot use {}", dir.display()))?;
    // SAFETY: it has no conditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    let owner = metadata.uid();
    ensure!(
        me == owner,
        "{} belongs to the user with the number {owner}, as whom the daemon runs. Its files have \
         to belong to the same one, so begin the command with: sudo -u '#{owner}'",
        dir.display()
    );
    Ok(())
}

fn user_of<'a>(users: &'a mut [User], name: &Name) -> Result<&'a mut User, Error> {
    let user = users.iter_mut().find(|user| user.name == *name);
    user.ok_or_else(|| {
        Error::Refused(format!(
            "{name} is not in the list of users. 'netanvil-cli users list' shows who is"
        ))
    })
}

/// The command for a new user. What the certificates of this machine do not say, somebody has
/// to put in.
fn how_to_log_in(places: &Places, name: &Name, keys: &[PathBuf]) -> String {
    let (address, ca) = about_the_api(places).unwrap_or_else(|e| {
        // The user is in the list by now.
        tracing::warn!("cannot tell how the leader is recognised: {e:#}");
        (None, None)
    });
    let key = match keys {
        [key] => format!("the one that belongs to {}", quoted(key)),
        _ => "one of these".into(),
    };
    let mut missing = String::new();
    let leader = address.unwrap_or_else(|| {
        missing += "LEADER is the name of the machine with the daemon, as in its certificate.\n";
        "LEADER".into()
    });
    let ca = match ca {
        Some(ca) => format!("--ca-fingerprint {ca}"),
        None => {
            missing += "FILE is the one with the CA that has signed this certificate.\n";
            "--ca FILE".into()
        }
    };
    format!(
        "This is the command for that. KEY is the file with the SSH key, {key}:\n  \
         netanvil-cli login {leader} --name {name} --ssh-key KEY {ca}\n{missing}\
         If the daemon does not listen on port {}, add the port to the name: {leader}:PORT\n",
        super::login::PORT
    )
}

/// By which name and by which CA somebody recognises the daemon, if its certificate is here.
fn about_the_api(places: &Places) -> Result<(Option<String>, Option<Fingerprint>)> {
    let Some(dir) = places.existing()? else {
        return Ok((None, None));
    };
    let own = dir.own()?.into_iter().flatten();
    let own = own.filter(|details| details.mark.kind == Kind::Server);
    let addresses = own.flat_map(|details| details.addresses);
    let mut addresses: Vec<_> = addresses
        .map(|address| (address.is_this_machine(), address.to_string()))
        // Nobody can connect to all of them.
        .filter(|(_, address)| !address.starts_with('*'))
        .collect();
    // Others need one that is not only for this machine, if there is one.
    addresses.sort_by_key(|(is_this_machine, _)| *is_this_machine);
    let address = addresses.into_iter().map(|(_, address)| address).next();
    let files = dir.files(Kind::Server);
    let ca = match files::exists(&files.certificate)? && files::exists(&files.trusted)? {
        true => files.signer(Kind::Server)?,
        false => None,
    };
    Ok((address, ca))
}

/// One line for each of them.
fn table<'a>(users: impl IntoIterator<Item = &'a User>) -> String {
    let lines = users.into_iter().map(|user| {
        let until = match user.until {
            Some(until) => format!("until {}", utc(until.into())),
            None => String::new(),
        };
        let proofs: Vec<_> = user
            .proofs
            .iter()
            .map(|known| shown(&known.proof))
            .collect();
        vec![
            user.name.to_string(),
            user.role.to_string(),
            until,
            format!("changed {}", utc(user.changed().into())),
            user.id().to_string(),
            proofs.join(", "),
        ]
    });
    columns(&lines.collect::<Vec<_>>())
}

fn shown(proof: &Proof) -> String {
    format!("{} {}", proof.method, proof.subject)
}

/// Tests of these users that are waiting or running. Nobody stops them, because others may
/// need the results.
fn tests_of(users: &[User], results: &Path) -> Result<String> {
    if !results.is_dir() {
        return Ok(format!(
            "There is no {} here, so look at the leader whether tests of theirs are waiting or \
             running.\n",
            results.display()
        ));
    }
    let tests = result_store::unfinished(results);
    let tests = tests.with_context(|| format!("cannot read {}", results.display()))?;
    let mut said = String::new();
    for test in tests {
        let of = test.submitted_by.as_ref().and_then(|who| who.user.as_ref());
        let Some(user) = users.iter().find(|u| Some(&u.id().to_string()) == of) else {
            continue;
        };
        let state = match test.status {
            TestStatus::Queued => "is waiting",
            _ => "is running",
        };
        said += &format!("The test {} of {} {state}.\n", test.id, user.name);
    }
    if !said.is_empty() {
        said += "An operator can stop them.\n";
    }
    Ok(said)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_ends_at_midnight() {
        let at = |time: &str| -> SystemTime { time.parse::<Time>().unwrap().into() };
        let time = |day: &str| {
            let day = LastDay::parse(day)?.time(at("2027-03-01T00:00:00Z"));
            Ok::<_, String>(day.unwrap().unwrap().to_string())
        };
        assert_eq!(time("2027-03-31").unwrap(), "2027-03-31T23:59:59Z");
        assert_eq!(LastDay::parse("never"), Ok(LastDay::Never));
        assert_eq!(
            LastDay::Never.time(at("2027-03-01T00:00:00Z")).unwrap(),
            None
        );
        // The day itself is a part of it.
        let day = LastDay::parse("2027-03-31").unwrap();
        assert!(day.time(at("2027-03-31T23:59:58Z")).is_ok());
        let error = day.time(at("2027-03-31T23:59:59Z")).unwrap_err();
        let error = error.to_string();
        for part in ["ended at 2027-03-31 23:59 UTC", "netanvil-cli users remove"] {
            assert!(error.contains(part), "{error}");
        }
        for bad in [
            "",
            "2027-3-31",
            "31.03.2027",
            "2027-02-30",
            "2027-03-31T12:00:00Z",
        ] {
            assert!(
                time(bad).unwrap_err().contains("2027-03-31, or never"),
                "{bad}"
            );
        }
    }
}
