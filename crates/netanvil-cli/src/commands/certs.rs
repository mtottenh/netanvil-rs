//! `netanvil-cli certs`: the certificates that every service and its clients need.

use std::fmt::{Display, Write as _};
use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use netanvil_certs::files::{self, quoted};
use netanvil_certs::{
    utc, Address, Ca, Delivery, Details, Dir, Error, Files, Lifetime, List, Places, Request, Scope,
    TrustedCa, Unsigned,
};
use netanvil_serve::{Kind, Mark, Name, Permission, Port, Serial, Usage};

use crate::access::help_on_places;
use crate::output::{columns, note, print, Failure};

/// What one machine needs to try everything.
const FOR_A_TRY_OUT: [Kind; 4] = [Kind::Agent, Kind::Server, Kind::Leader, Kind::Operator];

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
    /// agent, a leader, APIs and an operator on this machine, and is not good for
    /// servers on other machines.
    Init {
        /// Make a CA for servers on all machines, and nothing else. Do this on a
        /// machine that is neither an agent nor a leader
        #[arg(long)]
        cluster: bool,

        /// Take over the CA in this directory (ca.crt and ca.key) instead of
        /// making one. Agents that trust it keep their files. Leaders and other
        /// clients need new certificates that say what they are
        #[arg(long, value_name = "DIR", conflicts_with = "cluster")]
        ca: Option<PathBuf>,
    },

    /// Make a key for this machine, and a request for a certificate
    ///
    /// The request has to be signed where the CA is. The key stays here. If there is a
    /// certificate of this kind already, that stays in use until install replaces it.
    Request {
        #[arg(value_name = "ADDRESS", help = help_on_addresses())]
        addresses: Vec<Address>,

        /// Whom the certificate is for. server is for the APIs and metrics of
        /// leaders and tests, all others but agent are clients. The users of a leader
        /// daemon need none from here: they log in there
        #[arg(long = "as", value_name = "KIND", default_value = "agent", value_parser = kind())]
        kind: Kind,
    },

    /// Sign a request with the CA of this machine
    ///
    /// Shows what the certificate will say, and asks before signing it.
    Sign {
        /// The request. The certificate gets the same name, but ends with .crt
        file: PathBuf,

        /// Whom the certificate is for, which decides what its owner may do. The
        /// request does not
        #[arg(long = "as", value_name = "KIND", value_parser = kind())]
        kind: Kind,

        /// What the machine, person or program is called. Default for an agent or
        /// a server: its first address
        #[arg(long)]
        name: Option<Name>,

        #[arg(long = "for", value_name = "LIFETIME", help = help_on_lifetimes())]
        lifetime: Option<Lifetime>,

        /// Do not ask before signing. Necessary if nobody can answer because
        /// this is not run in a terminal
        #[arg(long)]
        yes: bool,
    },

    /// Put what came from the machine with the CA in its place
    ///
    /// Takes the files in any order. Checks that the certificate fits its key, and that
    /// a CA which this machine trusts has signed all of it. Shows what is new, and asks
    /// before this machine trusts another CA. A certificate that was there before is
    /// kept as FILE.old.
    Install {
        /// The certificate that sign has made, ca.crt, or crl.pem, or all of them
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,

        /// Do not ask before trusting a CA. Necessary if nobody can answer because
        /// this is not run in a terminal
        #[arg(long)]
        yes: bool,
    },

    /// Get the next certificate before the present one ends
    ///
    /// The same as request, for the addresses that the present certificate has. If the
    /// CA is on this machine, it signs at once, and nothing is left to do.
    Renew {
        /// The certificates of this machine to renew. ca is the CA itself, which keeps
        /// its key: whatever it has signed stays good
        #[arg(value_name = "KIND", required = true, value_parser = renewable())]
        what: Vec<Renewable>,

        #[arg(long = "for", value_name = "LIFETIME", help = help_on_lifetimes())]
        lifetime: Option<Lifetime>,
    },

    /// Take certificates away before they end
    ///
    /// Shows what these names have, and asks. Then the CA of this machine writes a new
    /// list of all that it has revoked. That has to be copied to every machine with a
    /// leader, and leaders give it to their agents.
    Revoke {
        /// Names, for all certificates that they have, or serial numbers as list shows
        /// them
        #[arg(value_name = "NAME|SERIAL", required = true)]
        what: Vec<String>,

        /// Do not ask before revoking. Necessary if nobody can answer because this is
        /// not run in a terminal
        #[arg(long)]
        yes: bool,
    },

    /// List the certificates of this machine, and those that its CA has signed
    List,
}

/// What can get another life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Renewable {
    Ca,
    Own(Kind),
}

/// The word for the CA, which is not one of the kinds.
const CA: &str = "ca";

/// Where the certificates count that the CA of a cluster signs. Whoever uses a leader daemon
/// logs in there instead.
fn ports() -> impl Iterator<Item = Port> {
    Port::ALL.into_iter().filter(|port| !port.has_users())
}

/// Whom this CA signs certificates for.
pub(crate) fn kinds() -> impl Iterator<Item = Kind> {
    let counts = |kind| ports().any(|port| !port.permissions(kind).is_empty());
    let all = Kind::ALL.iter().copied();
    all.filter(move |kind| kind.usage() == Usage::Server || counts(*kind))
}

fn renewable() -> impl TypedValueParser<Value = Renewable> {
    let words = words().chain([PossibleValue::new(CA)]);
    PossibleValuesParser::new(words).try_map(|word| match word == CA {
        true => Ok(Renewable::Ca),
        false => signed(&word).map(Renewable::Own),
    })
}

fn kind() -> impl TypedValueParser<Value = Kind> {
    PossibleValuesParser::new(words()).try_map(|word| signed(&word))
}

/// The words for all kinds. Only those that can be signed here are shown.
fn words() -> impl Iterator<Item = PossibleValue> {
    let all = Kind::ALL.iter();
    all.map(|kind| PossibleValue::new(kind.as_str()).hide(signed(kind.as_str()).is_err()))
}

/// The kind with this name, if the CA of a cluster signs certificates for it.
fn signed(word: &str) -> Result<Kind, String> {
    let kind = word.parse()?;
    match kinds().any(|signed| signed == kind) {
        true => Ok(kind),
        false => Err(format!(
            "only a leader daemon has use for a {kind}, and gives the certificate itself to those \
             in its list of users. There: netanvil-cli users add. Here: netanvil-cli login"
        )),
    }
}

fn help_on_addresses() -> String {
    format!(
        "Names and IP addresses by which others reach this agent or server, without a port. At \
         most {}. Not for clients",
        Request::MAX_ADDRESSES
    )
}

fn help_on_lifetimes() -> String {
    let longest = kinds().map(|kind| format!("{} for {kind}", Lifetime::longest(kind)));
    let longest: Vec<_> = longest.collect();
    format!(
        "How long the certificate is valid, such as 30d, 12h or 90m. Default and maximum: {}",
        longest.join(", ")
    )
}

impl Args {
    /// What can be said without looking at any file.
    pub fn check(&self) -> Result<()> {
        match self.action {
            Action::Sign {
                kind, name: None, ..
            } if kind.usage() == Usage::Client => bail!(
                "a certificate of kind {kind} needs a --name, for example that of a machine or a \
                 person"
            ),
            Action::Renew {
                ref what,
                lifetime: Some(_),
            } if what.contains(&Renewable::Ca) => bail!(
                "--for is not for the CA, which always gets {}. Renew it first, and then the \
                 others",
                Lifetime::CA
            ),
            _ => Ok(()),
        }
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
            } => try_out(&places.for_new_files()?, now, &directory),
            Action::Init { cluster: _, ca } => {
                let dir = places.for_new_files()?;
                init(&dir, ca.as_deref(), now, &directory)
            }
            Action::Request { addresses, kind } => {
                let dir = places.for_new_files()?;
                let unsigned = dir.new_request(kind, &addresses);
                let unsigned = unsigned.map_err(|e| or_go_on(e, &dir, now, &directory))?;
                Ok(describe_request(&unsigned, now, &directory))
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
            Action::Install { files, yes } => {
                let dir = places.for_new_files()?;
                install(&dir, &files, yes, now, &directory)
            }
            Action::Renew { what, lifetime } => {
                let dir = match what.contains(&Renewable::Ca) {
                    true => places.with_ca()?,
                    false => existing(&places)?,
                };
                renew(&dir, &what, lifetime, now, &directory)
            }
            Action::Revoke { what, yes } => revoke(&places.with_ca()?, &what, yes, now),
            Action::List => list(&existing(&places)?, now, &directory),
        }
    }
}

fn existing(places: &Places) -> Result<Dir> {
    places.existing()?.with_context(|| {
        format!(
            "there are no certificates in {places}. Use --certs if they are in another directory"
        )
    })
}

pub fn run(args: Args) -> Result<ExitCode, Failure> {
    args.check().map_err(Failure::usage)?;
    print(&args.run()?)?;
    Ok(ExitCode::SUCCESS)
}

fn fill(dir: &Dir, ca: &Ca, wanted: &[Kind], now: SystemTime, directory: &str) -> Result<()> {
    let Err(error) = dir.init(ca, wanted, now) else {
        return Ok(());
    };
    let Error::Exists(path) = &error else {
        return Err(error.into());
    };
    let mut said = format!("{error}. For another CA, use --certs with another directory");
    // Those of the first time may have ended.
    let has = |kind: &Kind| files::exists(&dir.certificate(*kind)).unwrap_or(false);
    let own = kinds().filter(has);
    let own: Vec<_> = own.map(Kind::as_str).collect();
    if *path == dir.of_ca() && !own.is_empty() {
        let own = own.join(" ");
        said += &format!(
            ". For new certificates from this one: netanvil-cli certs renew {own}{directory}"
        );
    }
    Err(anyhow!(said))
}

/// Everything for a test on this machine. `directory` is the option that says where.
fn try_out(dir: &Dir, now: SystemTime, directory: &str) -> Result<String> {
    let ca = Ca::new(Scope::ThisMachine, now)?;
    fill(dir, &ca, &FOR_A_TRY_OUT, now, directory)?;
    const LOAD: &str = "--url http://localhost:8080 --rps 100 --duration 10s";
    let (files, kind) = (dir.files(Kind::Operator), Kind::Operator);
    let request = request_for_curl(&files, Port::Test, kind, "localhost:8081");
    Ok(format!(
        "The certificates in {} are only good for servers on this machine.\n\n\
         An agent, and a test that uses it:\n  \
         netanvil-cli agent --listen 127.0.0.1:9090{directory}\n  \
         netanvil-cli leader --workers localhost:9090{directory} {LOAD}\n\
         A test with an API, and a request to it:\n  \
         netanvil-cli test --api-port 8081{directory} {LOAD}\n  \
         {request}\n",
        dir.path().display(),
    ))
}

/// The CA of a cluster, without anything for this machine. `old` is the
/// directory of one that exists.
fn init(dir: &Dir, old: Option<&Path>, now: SystemTime, directory: &str) -> Result<String> {
    let ca = match old {
        Some(old) => Ca::take_over(old)?,
        None => Ca::new(Scope::Cluster, now)?,
    };
    fill(dir, &ca, &[], now, directory)?;
    let fingerprint = ca.fingerprint();
    let mut said = format!(
        "The CA is in {}, and valid until {}. Its fingerprint:\n  {fingerprint}\n\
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
            "The key in {} is not needed any more. Delete it, and all copies of it: the script of \
             netanvil-rs 0.1.36 put ca.key into the same directory as the files for agents and \
             leaders, so it can be on each of their machines. If somebody else could have read \
             it there, make a new CA with 'netanvil-cli certs init --cluster' instead.\n\n\
             Agents go on with the certificates that they have from it. Leaders need new ones, \
             which say that they are for a leader: a client whose certificate does not say what \
             it is may do nothing.",
            old.display()
        )?;
    }
    said += "\nOn each agent, with the names and addresses by which leaders reach it:\n  \
             netanvil-cli certs request ADDRESS...\n\
             On each machine with a leader:\n  netanvil-cli certs request --as leader\n\
             There as well, if it has an API or metrics, with its own names and addresses:\n  \
             netanvil-cli certs request --as server ADDRESS...\n\
             For each person who uses these APIs:\n  netanvil-cli certs request --as operator\n\
             Here, with a copy of the file that this makes, named after its owner:\n";
    for kind in FOR_A_TRY_OUT {
        let command = command_to_sign(kind, &name_of_copy("NAME", kind), Some("NAME"));
        writeln!(said, "  {command}{directory}")?;
    }
    writeln!(
        said,
        "Where the request comes from, with a copy of the result, of {} and of {}:\n  {}\n\
         This shows the fingerprint of the CA before that machine trusts it.",
        dir.trusted().display(),
        dir.revoked().display(),
        command_to_install(&name_of_copy("NAME", "KIND"), ""),
    )?;
    Ok(said)
}

/// What a request is called where the CA is, without its ending. An agent and a server can
/// have the same name, as they can be on one machine.
fn name_of_copy(name: &str, kind: impl Display) -> String {
    format!("{name}-{kind}")
}

/// `copy` is the name of the copy of the request.
fn command_to_install(copy: &str, directory: &str) -> String {
    format!("netanvil-cli certs install {copy}.crt ca.crt crl.pem{directory}")
}

/// A new key, and how to get its certificate. `directory` is the option that says where
/// all of this is.
fn describe_request(unsigned: &Unsigned, now: SystemTime, directory: &str) -> String {
    let key = unsigned.key.display();
    let about_the_present = match unsigned.is_next {
        true => " What is there now stays in use until the certificate for it is in its place.",
        false => "",
    };
    let steps = next_steps(unsigned, now, directory);
    format!("The key is {key}. It has to stay on this machine.{about_the_present}\n\n{steps}")
}

/// How to get the certificate for a request.
fn next_steps(unsigned: &Unsigned, now: SystemTime, directory: &str) -> String {
    let kind = unsigned.kind;
    // It gets this name if none is given.
    let usual = name_after(&unsigned.addresses).ok();
    let owner = unsigned.owner.as_ref().map(|owner| &owner.name);
    let name = owner.or(usual.as_ref()).map(Name::as_str);
    let (word, hint) = match name {
        Some(name) => (name, String::new()),
        None => ("NAME", ", with a name for its owner,".into()),
    };
    let is_usual = name.is_some() && name == usual.as_ref().map(Name::as_str);
    let mut copy = name_of_copy(word, kind);
    if unsigned.is_next {
        // That machine can still have the files of the last time.
        copy += &format!("-{}", utc(now).split(' ').next().unwrap_or_default());
    }
    format!(
        "Copy {} to the machine with the CA as {copy}.csr{hint} and sign it there:\n  {}\n\
         This has to show the same key:\n  {}\n\n\
         Then copy the result, ca.crt and crl.pem from there to this machine, and put them in \
         their places:\n  {}\n",
        unsigned.request.display(),
        command_to_sign(kind, &copy, (!is_usual).then_some(word)),
        unsigned.fingerprint,
        command_to_install(&copy, directory),
    )
}

/// Whoever asks for a certificate twice may not know how to go on with the first request.
fn or_go_on(error: Error, dir: &Dir, now: SystemTime, directory: &str) -> anyhow::Error {
    let Error::Waiting(unsigned) = &error else {
        return error.into();
    };
    // Somebody else may have made it, for a service that uses the key.
    let elsewhere = match unsigned.is_next {
        true => String::new(),
        false => format!(
            " If that is here and has another name, change it to {}. Otherwise:",
            dir.certificate(unsigned.kind).display()
        ),
    };
    anyhow!(
        "{error}.{elsewhere}\n\n{}\nTo begin again, remove {} and {} first",
        next_steps(unsigned, now, directory),
        unsigned.request.display(),
        unsigned.key.display()
    )
}

/// Nobody has to start anything again when certificates of these kinds were replaced, or
/// what this machine knows about CAs.
fn now_in_use(dir: &Dir, kinds: &[Kind]) -> String {
    let old = kinds.iter().map(|kind| dir.old_key(*kind));
    let old = old.filter(|key| files::exists(key).unwrap_or(false));
    let old: Vec<_> = old.map(|key| quoted(&key)).collect();
    let mut said = format!(
        "Services and leaders that run with the certificates in {} go by this in a few seconds.",
        dir.path().display()
    );
    if !old.is_empty() {
        said += &format!(
            " After that, delete the old keys, as each is good until its certificate ends:\n  rm {}",
            old.join(" ")
        );
    }
    said + "\n"
}

/// The next certificates of this machine, or another life for its CA.
fn renew(
    dir: &Dir,
    what: &[Renewable],
    lifetime: Option<Lifetime>,
    now: SystemTime,
    directory: &str,
) -> Result<String> {
    let mut said = Vec::new();
    // First of all, as what it signs then can last longer.
    if what.contains(&Renewable::Ca) {
        said.push(renew_ca(dir, now)?);
    }
    // What the CA of this machine has signed, and what is left to do for others.
    let (mut signed, mut summaries, mut requests) = (Vec::new(), String::new(), Vec::new());
    let one = |kind| -> Result<()> {
        if let Some(ca) = dir.ca_of(kind)? {
            let details = dir.renew_here(&ca, kind, lifetime, now);
            let details = details.map_err(|e| or_go_on(e, dir, now, directory))?;
            signed.push(kind);
            summaries += &summary(&details, when_the_ca_ends(&details, &ca));
            return Ok(());
        }
        ensure!(
            lifetime.is_none(),
            "--for belongs to the command that signs the request, as the CA is not here"
        );
        let unsigned = dir.renew(kind);
        let unsigned = unsigned.map_err(|e| or_go_on(e, dir, now, directory))?;
        requests.push(describe_request(&unsigned, now, directory));
        Ok(())
    };
    let is_wanted = |kind: &Kind| what.contains(&Renewable::Own(*kind));
    let result = kinds().filter(is_wanted).try_for_each(one);
    if !signed.is_empty() {
        summaries += &now_in_use(dir, &signed);
        said.push(summaries);
    }
    said.extend(requests);
    let said = said.join("\n");
    if let Err(error) = result {
        // Others were renewed all the same.
        print(&said)?;
        return Err(error);
    }
    Ok(said)
}

/// What a certificate of this kind is good for, once it is in its place.
fn how_to_use(dir: &Dir, kind: Kind, directory: &str) -> String {
    let command = match kind {
        Kind::Agent => "agent",
        Kind::Leader => "leader --workers ...",
        Kind::Server => "leader-server --workers ...",
        // Everybody else asks others.
        _ => {
            let (port, at, host) = match kind {
                Kind::Metrics => (Port::Agent, "HOST:9090", "an agent"),
                _ => (
                    Port::Test,
                    "HOST:8081",
                    "a machine with 'netanvil-cli test --api-port 8081'",
                ),
            };
            let request = request_for_curl(&dir.files(kind), port, kind, at);
            return format!(
                "Use it like this:\n  {request}\nHOST is {host}, called as in its certificate."
            );
        }
    };
    format!("Use it like this:\n  netanvil-cli {command}{directory}")
}

/// For a `copy` of the request with a name of its own, as the requests of all agents are
/// called the same.
fn command_to_sign(kind: Kind, copy: &str, name: Option<&str>) -> String {
    let name = name.map_or_else(String::new, |name| format!(" --name {name}"));
    format!("netanvil-cli certs sign {copy}.csr --as {kind}{name}")
}

/// How somebody with these files can ask the service at this port for something that a
/// client of this kind may have.
pub fn request_for_curl(files: &Files, port: Port, kind: Kind, address: &str) -> String {
    let Files {
        trusted,
        certificate,
        key,
    } = files;
    let may = |permission| port.permissions(kind).contains(&permission);
    let (tests, test) = match port {
        Port::LeaderServer => ("/tests", "/tests/ID"),
        // There is only one.
        Port::Agent | Port::Test => ("/status", ""),
    };
    let request = if may(Permission::ReadTests) {
        format!("https://{address}{tests}")
    } else if may(Permission::ReadMetrics) {
        format!("https://{address}/metrics/prometheus")
    } else {
        format!(
            "-X PUT https://{address}{test}/signal -H 'Content-Type: application/json' -d \
             '{{\"name\": \"load\", \"value\": 0.7}}'"
        )
    };
    format!(
        "curl --cacert {} --cert {} --key {} {request}",
        quoted(trusted),
        quoted(certificate),
        quoted(key),
    )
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
    let to = file.with_extension("crt");
    // Before anybody has to answer.
    ensure!(
        !files::exists(&to)?,
        "{} exists already, so nothing was changed. The certificate gets the name of the \
         request, so give a copy of that another name",
        to.display()
    );
    let ca = dir.ca()?;
    let others = others(dir, &mark, now)?;
    // Nobody has it before it was confirmed. So what is shown is what it says,
    // and not what was asked for.
    let certificate = ca.sign(mark, &request.addresses, &request.key, lifetime, now)?;
    note(format_args!(
        "{}",
        describe(certificate.details(), &ca, &request.left_out, &others)
    ));
    if !yes {
        ensure!(confirm("Sign it?")?, "not signed");
    }
    dir.issue(&ca, certificate, &to, now)?;
    Ok(format!(
        "The certificate is {}. Copy it to the machine with the key, together with {} and {}, \
         and put them in their places there:\n  {}\n\
         If that machine does not trust the CA yet, this has to show the same one:\n  {}\n",
        to.display(),
        dir.trusted().display(),
        dir.revoked().display(),
        command_to_install(&file.file_stem().unwrap_or_default().to_string_lossy(), ""),
        ca.fingerprint(),
    ))
}

fn install(
    dir: &Dir,
    files: &[PathBuf],
    yes: bool,
    now: SystemTime,
    directory: &str,
) -> Result<String> {
    let delivery = dir.delivery(files, now)?;
    let certificate = delivery.details();
    let changes = changes_of_trust(&delivery);
    let news = format!(
        "{}{}",
        certificate.map_or_else(String::new, |details| summary(details, "")),
        news_of_known_cas(&delivery)
    );
    let of_another_ca = about_another_ca(dir, &delivery.of_another_ca()?, directory);
    note(format_args!("{news}{of_another_ca}{changes}"));
    if !changes.is_empty() && !yes {
        ensure!(confirm("Is this the right CA?")?, "nothing was changed");
    }
    let is_new = !(news.is_empty() && changes.is_empty());
    let kind = certificate.map(|details| details.mark.kind);
    let is_first = match kind {
        Some(kind) => !files::exists(&dir.certificate(kind))?,
        None => false,
    };
    delivery.install()?;
    Ok(match kind {
        Some(kind) => {
            let next = match is_first {
                true => format!("{}\n", how_to_use(dir, kind, directory)),
                false => now_in_use(dir, &[kind]),
            };
            format!(
                "The certificate is {}. {next}",
                dir.certificate(kind).display()
            )
        }
        None if is_new => now_in_use(dir, &[]),
        None => format!("{} has all of this already.\n", dir.path().display()),
    })
}

/// Certificates that are of no use with the CAs of a machine. Empty if there are none.
fn about_another_ca(dir: &Dir, kinds: &[Kind], directory: &str) -> String {
    let about = kinds.iter().map(|kind| {
        format!(
            "{}: no CA in {} has signed this, so whoever trusts the same ones does not accept \
             it. To have one of them sign the next: netanvil-cli certs renew {kind}{directory}\n",
            dir.certificate(*kind).display(),
            dir.trusted().file_name().unwrap_or_default().display()
        )
    });
    about.collect()
}

/// What a machine learns from those whom it trusts already.
fn news_of_known_cas(delivery: &Delivery) -> String {
    let mut said = String::new();
    for ca in delivery.renewed_cas() {
        let until = utc(ca.until);
        said += &format!("The CA {} is valid until {until}\n", ca.fingerprint);
    }
    for list in delivery.new_lists() {
        said += &format!("The CA has a new list: {list}\n");
    }
    said
}

/// Another life for the CA of this machine.
fn renew_ca(dir: &Dir, now: SystemTime) -> Result<String> {
    let ca = dir.ca()?.renewed(now)?;
    dir.renew_ca(&ca)?;
    Ok(format!(
        "The CA is valid until {}. Its key is the same, so whatever it has signed stays good. \
         Copy {} to every machine that trusts the CA, and put it in its place there:\n  \
         netanvil-cli certs install ca.crt\n\
         What has the old one goes on until that ends.\n",
        utc(ca.until()),
        dir.trusted().display(),
    ))
}

/// Take certificates of the CA of this machine away from their owners.
fn revoke(dir: &Dir, what: &[String], yes: bool, now: SystemTime) -> Result<String> {
    let ca = dir.ca()?;
    let (issued, list) = (dir.issued()?, dir.list()?);
    let mut found: Vec<Serial> = Vec::new();
    for word in what {
        found.extend(certificates_of(word, &issued, &list, now)?);
    }
    let is_known = |serial: &Serial| issued.iter().any(|one| one.serial == *serial);
    let known: Vec<_> = issued
        .iter()
        .filter(|one| found.contains(&one.serial))
        .collect();
    let about_servers = about_servers(&known);
    let mut shown = table(known, now, [&list]);
    for serial in found.iter().filter(|serial| !is_known(serial)) {
        shown += &format!("  {serial}, of which this CA has no copy\n");
    }
    note(format_args!("This revokes:\n{shown}"));
    if !yes {
        ensure!(confirm("Revoke all of this?")?, "nothing was changed");
    }
    let list = dir.revoke(&ca, &found, now)?;
    Ok(format!(
        "The new list is {}: {list}. {}\
         Copy it to every machine with a leader, and put it in its place there:\n  \
         netanvil-cli certs install crl.pem\n\
         Each leader gives it to its agents, a daemon within about a minute and 'netanvil-cli \
         leader' with its next test. Whoever does not have it yet still accepts these \
         certificates.\n{about_servers}",
        dir.revoked().display(),
        now_in_use(dir, &[]),
    ))
}

/// What the list does not help against.
fn about_servers(revoked: &[&Details]) -> String {
    let servers = revoked.iter().filter(|one| one.mark.kind == Kind::Server);
    let servers = servers.map(|one| format!("  {} until {}\n", addresses(one), utc(one.until)));
    match servers.collect::<String>() {
        none if none.is_empty() => none,
        servers => format!(
            "\nThe users of a server do not get this list. So whoever has a copy of its key could \
             still answer there:\n{servers}If that can be, give the server another address and \
             tell its users, see AFTER A BREAK-IN in netanvil-cli-certs(1).\n"
        ),
    }
}

/// What a name has now, or the one with this serial number.
fn certificates_of(
    word: &str,
    issued: &[Details],
    list: &List,
    now: SystemTime,
) -> Result<Vec<Serial>> {
    let serial: Option<Serial> = word.parse().ok();
    let is_in_use = |one: &&Details| one.until > now && !list.has(&one.serial);
    if let Some(one) = issued
        .iter()
        .find(|one| Some(&one.serial) == serial.as_ref())
    {
        ensure!(!list.has(&one.serial), "{word} is revoked already");
        return Ok(vec![one.serial.clone()]);
    }
    let all: Vec<_> = issued
        .iter()
        .filter(|one| one.mark.name.as_str() == word)
        .collect();
    let in_use: Vec<_> = all.iter().copied().filter(is_in_use).collect();
    ensure!(
        all.is_empty() || !in_use.is_empty(),
        "all certificates of {word} have ended or are revoked already"
    );
    if !in_use.is_empty() {
        return Ok(in_use.iter().map(|one| one.serial.clone()).collect());
    }
    match serial {
        // Of a CA that was taken over, for example. Shorter ones are typing errors.
        Some(serial) if serial.as_bytes().len() >= SHORTEST_UNKNOWN_SERIAL => {
            ensure!(!list.has(&serial), "{word} is revoked already");
            Ok(vec![serial])
        }
        _ => bail!(
            "this CA has signed no certificate for {word:?}, nor one with this serial number. \
             'netanvil-cli certs list' shows all of them"
        ),
    }
}

/// Of a certificate that only somebody else knows, in bytes.
const SHORTEST_UNKNOWN_SERIAL: usize = 8;

/// Whom a machine would trust, and whom not any more. Empty if nothing changes.
fn changes_of_trust(delivery: &Delivery) -> String {
    let (new, lost) = (delivery.new_cas(), delivery.lost_cas());
    let mut said = String::new();
    for ca in &new {
        said += &format!("  This machine would trust the CA:     {ca}\n");
    }
    for ca in &lost {
        said += &format!("  It would not trust this one any more: {ca}\n");
    }
    if !new.is_empty() {
        said += "  Whoever has the key of a CA controls every machine that trusts it. Compare the \
                 fingerprint: where the CA is, 'netanvil-cli certs list' shows it.\n";
    }
    said
}

/// The certificates that an agent or a leader with this name can use already.
fn others(dir: &Dir, mark: &Mark, now: SystemTime) -> Result<Vec<Details>> {
    let (mut others, list) = (dir.issued()?, dir.list()?);
    others.retain(|one| one.mark == *mark && one.until > now && !list.has(&one.serial));
    Ok(others)
}

/// What a certificate says. The `remark` is about its end.
fn summary(details: &Details, remark: &str) -> String {
    let Mark { kind, name } = &details.mark;
    let mut said = format!("Certificate for the {kind} {name}\n");
    let mut line = |what: &str, value: &str| said += &format!("  {what:<13}{value}\n");
    if !details.addresses.is_empty() {
        line("addresses:", &addresses(details));
    }
    line("valid until:", &format!("{}{remark}", utc(details.until)));
    line("key:", &details.key.to_string());
    said
}

/// A remark for a certificate that is not valid for as long as it could be.
fn when_the_ca_ends(details: &Details, ca: &Ca) -> &'static str {
    match details.until == ca.until() {
        true => ", when the CA ends",
        false => "",
    }
}

/// What somebody has to look at before signing.
fn describe(details: &Details, ca: &Ca, left_out: &[&str], others: &[Details]) -> String {
    let Mark { kind, name } = &details.mark;
    let mut said = summary(details, when_the_ca_ends(details, ca));
    let rights = rights(*kind);
    if !rights.is_empty() {
        said += &format!("  Wherever this CA is trusted, whoever has this key can {rights}.\n");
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

/// What somebody with a certificate of this kind can do. Nothing for services.
fn rights(kind: Kind) -> String {
    let there: Vec<_> = ports().flat_map(|port| port.permissions(kind)).collect();
    let rights = kind.permissions().iter().filter(|p| there.contains(p));
    let rights: Vec<_> = rights.map(|p| p.what_for()).collect();
    rights.join(", ")
}

fn addresses(details: &Details) -> String {
    let addresses = details.addresses.iter().map(Address::to_string);
    addresses.collect::<Vec<_>>().join(", ")
}

/// Ask somebody. Everything but a clear yes means no.
fn confirm(question: &str) -> Result<bool> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        "nobody can confirm this here. If it is right, use --yes"
    );
    note(format_args!("{question} [y/N] "));
    let mut answer = String::new();
    let read = std::io::stdin().lock().read_line(&mut answer);
    read.context("cannot read the answer")?;
    Ok(["y", "yes"].contains(&answer.trim().to_ascii_lowercase().as_str()))
}

fn list(dir: &Dir, now: SystemTime, directory: &str) -> Result<String> {
    let mut said = String::new();
    let (mut own, mut problems) = (Vec::new(), Vec::new());
    for one in dir.own()? {
        match one {
            Ok(details) => own.push(details),
            Err(problem) => problems.push(problem),
        }
    }
    let path = dir.path().display();
    let cas = dir.trusted_cas()?;
    let lists = || cas.iter().filter_map(TrustedCa::list);
    if !own.is_empty() {
        let table = table(&own, now, lists());
        said += &format!("Certificates in {path}:\n{table}");
    }
    let is_revoked = |one: &Details| lists().any(|list| list.has(&one.serial));
    let of_no_use = own.iter().filter(|one| one.until <= now || is_revoked(one));
    let of_no_use: Vec<_> = of_no_use.map(|one| one.mark.kind.as_str()).collect();
    if !of_no_use.is_empty() {
        let kinds = of_no_use.join(" ");
        writeln!(
            said,
            "For new ones: netanvil-cli certs renew {kinds}{directory}"
        )?;
    }
    for problem in problems {
        writeln!(said, "{problem}")?;
    }
    said += &about_another_ca(dir, &dir.of_another_ca()?, directory);
    for ca in &cas {
        let list = match ca.list() {
            Some(list) => format!("Its list is {list}"),
            None => "It has no list, so whatever it has revoked is still accepted".into(),
        };
        let (id, until) = (ca.fingerprint(), ca.until());
        let state = state(until, now);
        writeln!(said, "Trusted CA, {state} {}: {id}\n  {list}", utc(until))?;
    }
    if files::exists(&dir.of_ca())? {
        let (ca, issued, list) = (dir.of_ca(), dir.issued()?, dir.list());
        said += &format!(
            "Signed by the CA in {}:\n{}",
            ca.display(),
            table(&issued, now, &list)
        );
        if let Err(problem) = list {
            writeln!(said, "{problem}")?;
        }
    }
    if said.is_empty() {
        writeln!(said, "There is nothing in {path} yet.")?;
    }
    Ok(said)
}

/// What stands before the end of a certificate.
fn state(until: SystemTime, now: SystemTime) -> &'static str {
    match until > now {
        true => "until",
        false => "ended",
    }
}

/// One line for each certificate.
fn table<'a>(
    all: impl IntoIterator<Item = &'a Details>,
    now: SystemTime,
    lists: impl IntoIterator<Item = &'a List>,
) -> String {
    let revoked: Vec<_> = lists.into_iter().flat_map(List::revoked).collect();
    let validity = |one: &Details| {
        let revoked = revoked.iter().find(|revoked| revoked.serial == one.serial);
        match revoked {
            Some(revoked) => format!("revoked {}", utc(revoked.since)),
            None => format!("{} {}", state(one.until, now), utc(one.until)),
        }
    };
    let line = |one: &Details| {
        let Mark { kind, name } = &one.mark;
        let (kind, serial) = (kind.as_str().to_owned(), one.serial.to_string());
        vec![
            kind,
            name.to_string(),
            validity(one),
            serial,
            addresses(one),
        ]
    };
    columns(&all.into_iter().map(line).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::{Duration, UNIX_EPOCH};

    use netanvil_certs::PublicKey;

    use super::*;

    /// Written down once more.
    #[test]
    fn nobody_gets_a_certificate_that_is_of_no_use() {
        let signed: HashSet<_> = kinds().map(Kind::as_str).collect();
        let expected = "agent server leader metrics viewer signal operator";
        assert_eq!(signed, expected.split(' ').collect());
        // It is not said that an operator could submit anything there.
        assert_eq!(
            rights(Kind::Operator),
            "read metrics, see all tests and their results, send signals that change the rate of a \
             test, change and stop all tests and see everything in them"
        );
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
            dir.issue(&ca, certificate, &to, now).unwrap();
            (describe(&details, &ca, &[], &others), details)
        };

        let [first_key, second_key] = ["first", "second"].map(key);
        let ann = "netanvil:leader:ann";
        let power = "control every agent";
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

        // Nobody can use this one any more.
        revoke(&dir, &[first.serial.to_string()], true, start + days(3)).unwrap();
        let (said, _) = sign(ann, &[], &second_key, start + days(3));
        assert!(!said.contains(&first.serial.to_string()), "{said}");
        assert!(said.contains(&second.serial.to_string()), "{said}");

        // All of these have ended by then, and the list says so.
        let last_days = ca.until() - days(10);
        let (said, _) = sign(ann, &[], &first_key, last_days);
        assert!(!said.contains("already has"), "{said}");
        assert!(said.contains("when the CA ends"), "{said}");
        let said = list(&dir, last_days, "").unwrap();
        let count = |state| said.lines().filter(|line| line.contains(state)).count();
        let counts = ["  ended ", "  until ", "  revoked 20"].map(count);
        assert_eq!(counts, [5, 1, 1], "{said}");
        assert!(said.contains("with 1 revoked certificate\n"), "{said}");
    }

    /// Whoever revokes a name relies on it that nothing is left.
    #[test]
    fn a_name_means_all_that_it_can_still_use() {
        let tmp = tempfile::tempdir().unwrap();
        let places = Places::new(Some(tmp.path().join("cluster"))).unwrap();
        let dir = places.for_new_files().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let days = |days: u32| Duration::from_secs(24 * 60 * 60) * days;
        let ca = Ca::new(Scope::Cluster, start).unwrap();
        dir.init(&ca, &[], start).unwrap();
        dir.new_request(Kind::Leader, &[]).unwrap();
        let key = Request::read(&dir.request(Kind::Leader)).unwrap().key;
        let sign = |mark: &str, now| {
            let certificate = ca.sign(mark.parse().unwrap(), &[], &key, None, now);
            let certificate = certificate.unwrap();
            let serial = certificate.details().serial.clone();
            let to = tmp.path().join(serial.to_string());
            dir.issue(&ca, certificate, &to, now).unwrap();
            serial
        };
        let find = |word: &str, now| {
            let (issued, list) = (dir.issued().unwrap(), dir.list().unwrap());
            certificates_of(word, &issued, &list, now).map_err(|e| e.to_string())
        };

        let leader = sign("netanvil:leader:ann", start);
        let operator = sign("netanvil:operator:ann", start + days(1));
        let bob = sign("netanvil:leader:bob", start + days(1));
        let both = vec![leader.clone(), operator.clone()];
        assert_eq!(find("ann", start + days(1)).unwrap(), both);
        assert_eq!(find("bob", start + days(1)).unwrap(), [bob]);
        // That of the operator has ended by then.
        assert_eq!(
            find("ann", start + days(40)).unwrap(),
            std::slice::from_ref(&leader)
        );

        // One of them, as list shows it or as openssl does.
        let number = leader.to_string();
        let now = start + days(2);
        assert_eq!(
            find(&number.to_uppercase(), now).unwrap(),
            std::slice::from_ref(&leader)
        );
        revoke(&dir, &[number.clone(), number.clone()], true, now).unwrap();
        assert_eq!(dir.list().unwrap().revoked().len(), 1);
        assert_eq!(find("ann", now).unwrap(), [operator]);
        let error = find(&number, now).unwrap_err();
        assert!(error.contains("is revoked already"), "{error}");
        let error = find("ann", start + days(40)).unwrap_err();
        assert!(error.contains("have ended or are revoked"), "{error}");

        // From before this CA kept copies.
        let unknown = "0123456789ABCDEF";
        assert_eq!(find(unknown, now).unwrap(), [unknown.parse().unwrap()]);
        revoke(&dir, &[unknown.into()], true, now).unwrap();
        let error = find(unknown, now).unwrap_err();
        assert!(error.contains("is revoked already"), "{error}");
        for mistake in ["an", "ANN", "0123456789abcd", ""] {
            let error = find(mistake, now).unwrap_err();
            assert!(error.contains("certs list"), "{mistake}: {error}");
        }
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
        for kind in kinds() {
            let (key, certificate) = (name(dir.key(kind)), name(dir.certificate(kind)));
            has(format!("_{key}_, _{certificate}_"));
            has(format!("_{}_", name(dir.request(kind))));
            let rights = rights(kind);
            if !rights.is_empty() {
                has(format!("- *{kind}*: can {rights}. "));
            }
        }
        for file in [dir.trusted(), dir.revoked()] {
            has(format!(" _{}_ ", name(file)));
        }
        has(format!(" _{}/_ The CA itself", name(dir.of_ca())));
        has(format!("in the variable _{}_", Places::VARIABLE));
        has(format!(
            "exists: _~/{}_ and _{}_.",
            Places::OF_THE_USER,
            Places::OF_THE_MACHINE
        ));
    }
}
