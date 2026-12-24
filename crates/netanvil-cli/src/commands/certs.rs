//! `netanvil-cli certs`: certificates for agents and leaders.

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use netanvil_certs::{utc, Address, Ca, Details, Dir, Error, Lifetime, Places, Request, Scope};
use netanvil_serve::{Kind, Mark, Name, Usage};

use crate::output::{note, print, Failure};

/// Whom certificates are made for. The services let every client with a
/// certificate do everything, so other kinds would promise too much.
pub const KINDS: [Kind; 2] = [Kind::Agent, Kind::Leader];

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,

    #[arg(long, global = true, value_name = "DIR", help = help_on_places())]
    certs: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
enum Action {
    /// Make a CA, which signs certificates
    ///
    /// Without options it is for a try-out: it comes with certificates for an
    /// agent and a leader on this machine, and is not good for servers on other
    /// machines.
    Init {
        /// Make a CA for servers on all machines, and nothing else. Do this on a
        /// machine that is neither an agent nor a leader
        #[arg(long)]
        cluster: bool,

        /// Take over the CA in this directory (ca.crt and ca.key) instead of
        /// making one. Machines that trust it keep their files. Clients for
        /// which it has signed before can control the agents
        #[arg(long, value_name = "DIR", conflicts_with = "cluster")]
        ca: Option<PathBuf>,
    },

    /// Make a key for this machine, and a request for a certificate
    ///
    /// The request has to be signed where the CA is. The key stays here.
    Request {
        /// Names and IP addresses by which leaders reach this agent, without a
        /// port. For an agent only
        #[arg(value_name = "ADDRESS")]
        addresses: Vec<Address>,

        /// What this machine is
        #[arg(long = "as", value_name = "KIND", default_value = "agent", value_parser = kind())]
        kind: Kind,
    },

    /// Sign a request with the CA of this machine
    ///
    /// Shows what the certificate will say, and asks before signing it.
    Sign {
        /// The request. The certificate gets the same name, but ends with .crt
        file: PathBuf,

        /// What the machine with the key is. The request does not decide this
        #[arg(long = "as", value_name = "KIND", value_parser = kind())]
        kind: Kind,

        /// What the machine or its leader is called. Default for an agent: its
        /// first address
        #[arg(long)]
        name: Option<Name>,

        #[arg(long = "for", value_name = "LIFETIME", help = help_on_lifetimes())]
        lifetime: Option<Lifetime>,

        /// Do not ask before signing. Necessary if nobody can answer because
        /// this is not run in a terminal
        #[arg(long)]
        yes: bool,
    },

    /// List the certificates that the CA of this machine has signed
    List,
}

fn kind() -> impl TypedValueParser<Value = Kind> {
    PossibleValuesParser::new(KINDS.map(Kind::as_str))
        .map(|word| word.parse().expect("one of KINDS"))
}

fn help_on_places() -> String {
    format!(
        "Directory with the certificates of this machine. Default: that of the variable {}, or \
         else the first of ~/{} and {} that exists",
        Places::VARIABLE,
        Places::OF_THE_USER,
        Places::OF_THE_MACHINE,
    )
}

fn help_on_lifetimes() -> String {
    let longest = KINDS.map(|kind| format!("{} for {kind}", Lifetime::longest(kind)));
    format!(
        "How long the certificate is valid, such as 30d, 12h or 90m. Default and maximum: {}",
        longest.join(", ")
    )
}

impl Args {
    /// What can be said without looking at any file.
    pub fn check(&self) -> Result<()> {
        if let Action::Sign {
            kind: Kind::Leader,
            name: None,
            ..
        } = self.action
        {
            bail!("a leader needs a --name, for example that of its machine or of a person");
        }
        Ok(())
    }

    fn run(self) -> Result<String> {
        // For the commands that are left to do.
        let directory = match &self.certs {
            Some(dir) => format!(" --certs {}", quoted(dir)),
            None => String::new(),
        };
        let places = Places::new(self.certs)?;
        let now = SystemTime::now();
        match self.action {
            Action::Init {
                cluster: false,
                ca: None,
            } => try_out(&places.for_new_files()?, now),
            Action::Init { cluster: _, ca } => {
                let dir = places.for_new_files()?;
                init(&dir, ca.as_deref(), now, &directory)
            }
            Action::Request { addresses, kind } => {
                request(&places.for_new_files()?, kind, &addresses)
            }
            Action::Sign {
                file,
                kind,
                name,
                lifetime,
                yes,
            } => {
                let dir = places.with_ca()?;
                let request = Request::read(&file)?;
                request.check(kind)?;
                let name = match name {
                    Some(name) => name,
                    None => name_after(&request.addresses)?,
                };
                sign(
                    &dir,
                    &file,
                    request,
                    Mark { kind, name },
                    lifetime,
                    yes,
                    now,
                )
            }
            Action::List => list(&places.with_ca()?, now),
        }
    }
}

pub fn run(args: Args) -> Result<ExitCode, Failure> {
    args.check().map_err(Failure::usage)?;
    print(&args.run()?)?;
    Ok(ExitCode::SUCCESS)
}

fn fill(dir: &Dir, ca: &Ca, kinds: &[Kind], now: SystemTime) -> Result<()> {
    dir.init(ca, kinds, now).map_err(|error| match error {
        Error::Exists(_) => anyhow!("{error}. For another CA, use --certs with another directory"),
        _ => error.into(),
    })
}

/// Everything for a test on this machine.
fn try_out(dir: &Dir, now: SystemTime) -> Result<String> {
    fill(dir, &Ca::new(Scope::ThisMachine, now)?, &KINDS, now)?;
    Ok(format!(
        "The certificates in {} are only good for servers on this machine.\n\n\
         An agent:\n  netanvil-cli agent --listen 127.0.0.1:9090 {}\n\
         A test:\n  netanvil-cli leader --workers localhost:9090 {} --url http://localhost:8080 \
         --rps 100 --duration 10s\n",
        dir.path().display(),
        options(dir, Kind::Agent),
        options(dir, Kind::Leader),
    ))
}

/// The CA of a cluster, without anything for this machine. `old` is the
/// directory of one that exists.
fn init(dir: &Dir, old: Option<&Path>, now: SystemTime, directory: &str) -> Result<String> {
    let ca = match old {
        Some(old) => Ca::take_over(old)?,
        None => Ca::new(Scope::Cluster, now)?,
    };
    fill(dir, &ca, &[], now)?;
    let mut said = format!(
        "The CA is in {}, and valid until {}.\n\
         Whoever has its key controls every machine that trusts it. Keep it on this machine only, \
         with a backup in a safe place.\n",
        dir.of_ca().display(),
        utc(ca.until()),
    );
    if ca.is_for_this_machine() {
        said += "It is only good for servers on this machine.\n";
    }
    if let Some(old) = old {
        writeln!(
            said,
            "The key in {} is not needed any more.\n\n\
             What this CA has signed before stays valid. Agents without --trusted-san obey \
             everybody who has a certificate of it for a client, or one that does not say what \
             it is for. If these are not only your leaders, make a new CA instead:\n  \
             netanvil-cli certs init --cluster --certs DIR",
            old.display()
        )?;
    }
    said += "\nOn each agent, with the names and addresses by which leaders reach it:\n  \
             netanvil-cli certs request ADDRESS...\n\
             On each machine with a leader:\n  netanvil-cli certs request --as leader\n\
             Here, with a copy of the file that this makes, named after the agent or the leader:\n";
    for kind in KINDS {
        writeln!(said, "  {}{directory}", command_to_sign(kind, None))?;
    }
    Ok(said)
}

fn request(dir: &Dir, kind: Kind, addresses: &[Address]) -> Result<String> {
    let fingerprint = dir.new_request(kind, addresses)?;
    let name = name_after(addresses).ok();
    let copy = match &name {
        Some(name) => format!("{name}.csr"),
        None => format!("NAME.csr, with a name for this {kind},"),
    };
    Ok(format!(
        "The key is {}. It has to stay on this machine.\n\n\
         Copy {} to the machine with the CA as {copy} and sign it there:\n  {}\n\
         This has to show the same key:\n  {fingerprint}\n\n\
         Then copy the certificate here as {}, and that of the CA as {}.\n\
         Options for the {kind}:\n  {}\n",
        dir.key(kind).display(),
        dir.request(kind).display(),
        command_to_sign(kind, name.as_ref()),
        dir.certificate(kind).display(),
        dir.trusted().display(),
        options(dir, kind),
    ))
}

/// For a copy of the request with a name of its own, as the requests of all
/// agents are called the same.
fn command_to_sign(kind: Kind, name: Option<&Name>) -> String {
    match name {
        // It gets this name anyway, see `name_after`.
        Some(name) => format!("netanvil-cli certs sign {name}.csr --as {kind}"),
        None => format!("netanvil-cli certs sign NAME.csr --as {kind} --name NAME"),
    }
}

/// How an agent or a leader is told where its certificates are.
fn options(dir: &Dir, kind: Kind) -> String {
    format!(
        "--tls-ca {} --tls-cert {} --tls-key {}",
        quoted(&dir.trusted()),
        quoted(&dir.certificate(kind)),
        quoted(&dir.key(kind)),
    )
}

/// A path as a shell understands it.
fn quoted(path: &Path) -> String {
    let path = path.display().to_string();
    let is_plain = |c: char| c.is_alphanumeric() || "/._-+:,@%".contains(c);
    match !path.is_empty() && path.chars().all(is_plain) {
        true => path,
        false => format!("'{}'", path.replace('\'', r"'\''")),
    }
}

/// A server is called like its first address if nobody has said otherwise.
fn name_after(addresses: &[Address]) -> Result<Name> {
    let first = addresses.first().context("this needs a --name")?;
    let name = first.to_string().parse();
    name.map_err(|_| anyhow!("{first} cannot be a name, so this needs a --name"))
}

fn sign(
    dir: &Dir,
    file: &Path,
    request: Request,
    mark: Mark,
    lifetime: Option<Lifetime>,
    yes: bool,
    now: SystemTime,
) -> Result<String> {
    let ca = dir.ca()?;
    let others = others(dir, &mark, now)?;
    // Nobody has it before it was confirmed. So what is shown is what it says,
    // and not what was asked for.
    let certificate = ca.sign(mark, &request.addresses, &request.key, lifetime, now)?;
    let details = certificate.details();
    let kind = details.mark.kind;
    note(format_args!(
        "{}",
        describe(details, &ca, &request.left_out, &others)
    ));
    if !yes {
        ensure!(
            std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
            "nobody can confirm this here. If it is right, use --yes"
        );
        ensure!(confirm("Sign it?")?, "not signed");
    }
    let to = file.with_extension("crt");
    dir.issue(certificate, &to)?;
    let name = dir.certificate(kind);
    Ok(format!(
        "The certificate is {}. Copy it to the directory of its key as {}, together with {}.\n",
        to.display(),
        name.file_name().unwrap_or_default().display(),
        dir.trusted().display(),
    ))
}

/// The certificates that an agent or a leader with this name can use already.
fn others(dir: &Dir, mark: &Mark, now: SystemTime) -> Result<Vec<Details>> {
    let mut others = dir.issued()?;
    others.retain(|other| other.mark == *mark && other.until > now);
    Ok(others)
}

/// What somebody has to look at before signing.
fn describe(details: &Details, ca: &Ca, left_out: &[&str], others: &[Details]) -> String {
    let Mark { kind, name } = &details.mark;
    let mut said = format!("Certificate for the {kind} {name}\n");
    let mut line = |what: &str, value: &str| said += &format!("  {what:<13}{value}\n");
    if !details.addresses.is_empty() {
        line("addresses:", &addresses(details));
    }
    let limit = match details.until == ca.until() {
        true => ", when the CA ends",
        false => "",
    };
    line("valid until:", &format!("{}{limit}", utc(details.until)));
    line("key:", &details.key.to_string());
    if kind.usage() == Usage::Client {
        said += "  Whoever has this key controls every agent that trusts the CA.\n";
    }
    if !left_out.is_empty() {
        let left_out = left_out.join(", ");
        said += &format!("  The request asks for more, which is left out: {left_out}.\n");
    }
    if !others.is_empty() {
        said += &format!("  The {kind} {name} already has:\n");
    }
    for other in others {
        // With another key it could be somebody else, by mistake or not.
        let key = match other.key == details.key {
            true => "the same key".into(),
            false => format!("the key {}", other.key),
        };
        let (until, serial) = (utc(other.until), &other.serial);
        said += &format!("    a certificate until {until} for {key}, serial number {serial}\n");
    }
    said
}

fn addresses(details: &Details) -> String {
    let addresses = details.addresses.iter().map(Address::to_string);
    addresses.collect::<Vec<_>>().join(", ")
}

/// Ask somebody. Everything but a clear yes means no.
fn confirm(question: &str) -> Result<bool> {
    note(format_args!("{question} [y/N] "));
    let mut answer = String::new();
    let read = std::io::stdin().lock().read_line(&mut answer);
    read.context("cannot read the answer")?;
    Ok(["y", "yes"].contains(&answer.trim().to_ascii_lowercase().as_str()))
}

fn list(dir: &Dir, now: SystemTime) -> Result<String> {
    let issued = dir.issued()?;
    let names = issued
        .iter()
        .map(|details| details.mark.name.as_str().len());
    let width = names.max().unwrap_or_default();
    let mut said = String::new();
    for details in issued {
        let Mark { kind, name } = &details.mark;
        let state = match details.until > now {
            true => "until",
            false => "ended",
        };
        let line = format!(
            "{:<8}{:<width$}  {state} {}  {}  {}",
            kind.as_str(),
            name.as_str(),
            utc(details.until),
            details.serial,
            addresses(&details)
        );
        writeln!(said, "{}", line.trim_end())?;
    }
    let (ca, until) = (dir.of_ca(), utc(dir.ca()?.until()));
    writeln!(said, "The CA in {} is valid until {until}.", ca.display())?;
    Ok(said)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use netanvil_certs::PublicKey;

    use super::*;

    #[test]
    fn a_shell_gets_the_same_path_back() {
        for (path, expected) in [
            ("/etc/netanvil/ca.crt", "/etc/netanvil/ca.crt"),
            ("certs", "certs"),
            ("my certs", "'my certs'"),
            ("~/certs", "'~/certs'"),
            ("$HOME", "'$HOME'"),
            ("it's", r"'it'\''s'"),
        ] {
            assert_eq!(quoted(Path::new(path)), expected);
        }
    }

    #[test]
    fn whoever_signs_sees_what_it_means() {
        let tmp = tempfile::tempdir().unwrap();
        let machine = |name: &str| {
            let places = Places::new(Some(tmp.path().join(name))).unwrap();
            places.for_new_files().unwrap()
        };
        let key = |name: &str| {
            let machine = machine(name);
            machine.new_request(Kind::Leader, &[]).unwrap();
            let request = Request::read(&machine.request(Kind::Leader));
            request.unwrap().key
        };
        let start = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let days = |days: u32| Duration::from_secs(24 * 60 * 60) * days;
        let ca = Ca::new(Scope::Cluster, start).unwrap();
        let dir = machine("cluster");
        dir.init(&ca, &[], start).unwrap();
        // What is shown for this owner, and the certificate afterwards.
        let sign = |mark: &str, addresses: &[Address], key: &PublicKey, now| {
            let mark: Mark = mark.parse().unwrap();
            let others = others(&dir, &mark, now).unwrap();
            let certificate = ca.sign(mark, addresses, key, None, now).unwrap();
            let details = certificate.details().clone();
            let to = tmp.path().join(details.serial.to_string());
            dir.issue(certificate, &to).unwrap();
            (describe(&details, &ca, &[], &others), details)
        };

        let [first_key, second_key] = ["first", "second"].map(key);
        let ann = "netanvil:leader:ann";
        let power = "controls every agent";
        let (said, first) = sign(ann, &[], &first_key, start);
        assert!(said.contains(power), "{said}");
        assert!(!said.contains("already has"), "{said}");
        assert!(!said.contains("left out"), "{said}");
        let said = describe(&first, &ca, &["attributes", "a name of its own"], &[]);
        let left_out = "which is left out: attributes, a name of its own.";
        assert!(said.contains(left_out), "{said}");
        let agent = ["ann".parse().unwrap()];
        let (said, _) = sign("netanvil:agent:ann", &agent, &second_key, start);
        assert!(!said.contains(power), "{said}");
        assert!(!said.contains("already has"), "{said}");
        assert!(!said.contains("when the CA ends"), "{said}");

        // For the same leader again: with the same key, or that of somebody else.
        let (said, second) = sign(ann, &[], &second_key, start + days(1));
        for part in [
            "already has",
            &utc(first.until),
            &first.key.to_string(),
            &first.serial.to_string(),
        ] {
            assert!(said.contains(part), "{said}");
        }
        let (said, _) = sign(ann, &[], &second_key, start + days(2));
        let lines: Vec<_> = said.lines().filter(|l| l.contains("serial")).collect();
        assert_eq!(lines.len(), 2, "{said}");
        assert!(lines[0].contains(&first.key.to_string()), "{said}");
        assert!(lines[1].contains("the same key"), "{said}");
        assert!(lines[1].contains(&second.serial.to_string()), "{said}");
        let (said, _) = sign("netanvil:leader:bob", &[], &first_key, start + days(2));
        assert!(!said.contains("already has"), "{said}");

        // All of these have ended by then, and the list says so.
        let last_days = ca.until() - days(10);
        let (said, _) = sign(ann, &[], &first_key, last_days);
        assert!(!said.contains("already has"), "{said}");
        assert!(said.contains("when the CA ends"), "{said}");
        let said = list(&dir, last_days).unwrap();
        let count = |state| said.lines().filter(|line| line.contains(state)).count();
        assert_eq!((count("  ended "), count("  until ")), (5, 1), "{said}");
    }

    /// That is written by hand.
    #[test]
    fn the_manual_page_has_the_same_values() {
        let page = include_str!("../../../../man/netanvil-cli-certs.1.scd");
        // Where a line ends does not matter.
        let page = page.split_whitespace().collect::<Vec<_>>().join(" ");
        let has = |what: String| assert!(page.contains(&what), "the page lacks {what:?}");

        let name = |path: PathBuf| path.file_name().unwrap().to_str().unwrap().to_owned();
        let places = Places::new(Some("certs".into())).unwrap();
        let dir = places.for_new_files().unwrap();
        for kind in KINDS {
            let longest = Lifetime::longest(kind);
            has(format!("- *{kind}*: at most {longest}, "));
            let (key, certificate) = (name(dir.key(kind)), name(dir.certificate(kind)));
            has(format!("_{key}_, _{certificate}_"));
            has(format!("_{}_", name(dir.request(kind))));
        }
        for file in [dir.trusted(), dir.revoked()] {
            has(format!(" _{}_ ", name(file)));
        }
        has(format!(" _{}/_ The CA itself", name(dir.of_ca())));
        has(format!("are valid for {}", Lifetime::CA));
        has(format!("in the variable _{}_", Places::VARIABLE));
        has(format!(
            "exists: _~/{}_ and _{}_.",
            Places::OF_THE_USER,
            Places::OF_THE_MACHINE
        ));
    }
}
