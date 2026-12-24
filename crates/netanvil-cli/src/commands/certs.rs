//! `netanvil-cli certs`: the certificates that every service and its clients need.

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use netanvil_certs::{
    files, utc, Address, Ca, Delivery, Details, Dir, Error, Lifetime, Places, Request, Scope,
};
use netanvil_serve::{Kind, Mark, Name, Usage};

use crate::access::{help_on_places, quoted};
use crate::output::{note, print, Failure};

/// Whom certificates are made for. No service would accept those of others.
pub const KINDS: [Kind; 6] = [
    Kind::Agent,
    Kind::Server,
    Kind::Leader,
    Kind::Operator,
    Kind::Signal,
    Kind::Metrics,
];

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
    /// The request has to be signed where the CA is. The key stays here.
    Request {
        /// Names and IP addresses by which others reach this agent or server,
        /// without a port. Not for clients
        #[arg(value_name = "ADDRESS")]
        addresses: Vec<Address>,

        /// Whom the certificate is for. server is for the APIs and metrics of
        /// leaders and tests, all others but agent are clients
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

    /// Put a signed certificate in its place beside its key
    ///
    /// Takes the files that came from the machine with the CA, in any order. Checks
    /// that they fit the key, shows what they say, and asks before this machine
    /// trusts another CA. What was there before is kept as FILE.old.
    Install {
        /// The certificate that sign has made, and ca.crt if this machine does not
        /// have it yet
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,

        /// Do not ask before trusting a CA. Necessary if nobody can answer because
        /// this is not run in a terminal
        #[arg(long)]
        yes: bool,
    },

    /// List the certificates of this machine, and those that its CA has signed
    List,
}

fn kind() -> impl TypedValueParser<Value = Kind> {
    PossibleValuesParser::new(KINDS.map(Kind::as_str))
        .map(|word| word.parse().expect("one of KINDS"))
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
        match self.action {
            Action::Sign {
                kind, name: None, ..
            } if kind.usage() == Usage::Client => bail!(
                "a certificate of kind {kind} needs a --name, for example that of a machine or a \
                 person"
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
                request(&places.for_new_files()?, kind, &addresses, &directory)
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
            Action::List => {
                let dir = places.existing()?.with_context(|| {
                    format!(
                        "there are no certificates in {places}. Use --certs if they are in \
                         another directory"
                    )
                })?;
                list(&dir, now)
            }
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

/// Everything for a test on this machine. `directory` is the option that says where.
fn try_out(dir: &Dir, now: SystemTime, directory: &str) -> Result<String> {
    let ca = Ca::new(Scope::ThisMachine, now)?;
    fill(dir, &ca, &FOR_A_TRY_OUT, now)?;
    const LOAD: &str = "--url http://localhost:8080 --rps 100 --duration 10s";
    Ok(format!(
        "The certificates in {} are only good for servers on this machine.\n\n\
         An agent, and a test that uses it:\n  \
         netanvil-cli agent --listen 127.0.0.1:9090{directory}\n  \
         netanvil-cli leader --workers localhost:9090{directory} {LOAD}\n\
         A test with an API, and a request to it:\n  \
         netanvil-cli test --api-port 8081{directory} {LOAD}\n  \
         curl {} https://localhost:8081/status\n",
        dir.path().display(),
        options_of_curl(dir, Kind::Operator),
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
            "The key in {} is not needed any more.\n\n\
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
        writeln!(said, "  {}{directory}", command_to_sign(kind, None))?;
    }
    writeln!(
        said,
        "Where the request comes from, with a copy of the result and of {}:\n  {}\n\
         This shows the fingerprint of the CA before that machine trusts it.",
        dir.trusted().display(),
        command_to_install("NAME", ""),
    )?;
    Ok(said)
}

/// `name` is that of the copy of the request.
fn command_to_install(name: &str, directory: &str) -> String {
    format!("netanvil-cli certs install {name}.crt ca.crt{directory}")
}

fn request(dir: &Dir, kind: Kind, addresses: &[Address], directory: &str) -> Result<String> {
    let fingerprint = dir.new_request(kind, addresses)?;
    let name = name_after(addresses).ok();
    let (stem, copy) = match &name {
        Some(name) => (name.as_str(), format!("{name}.csr")),
        None => ("NAME", format!("NAME.csr, with a name for this {kind},")),
    };
    Ok(format!(
        "The key is {}. It has to stay on this machine.\n\n\
         Copy {} to the machine with the CA as {copy} and sign it there:\n  {}\n\
         This has to show the same key:\n  {fingerprint}\n\n\
         Then copy the result and ca.crt from there to this machine, and put them in their \
         places:\n  {}\n",
        dir.key(kind).display(),
        dir.request(kind).display(),
        command_to_sign(kind, name.as_ref()),
        command_to_install(stem, directory),
    ))
}

/// What a certificate of this kind is good for, once it is in its place.
fn how_to_use(dir: &Dir, kind: Kind, directory: &str) -> String {
    let command = match kind {
        Kind::Agent => "agent",
        Kind::Leader => "leader --workers ...",
        Kind::Server => "leader-server --workers ...",
        // Everybody else uses the APIs.
        _ => {
            return format!(
                "Use it like this:\n  curl {} ...",
                options_of_curl(dir, kind)
            )
        }
    };
    format!("Use it like this:\n  netanvil-cli {command}{directory}")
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

/// How other programs are told who they are.
fn options_of_curl(dir: &Dir, kind: Kind) -> String {
    format!(
        "--cacert {} --cert {} --key {}",
        quoted(&dir.trusted()),
        quoted(&dir.certificate(kind)),
        quoted(&dir.key(kind)),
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
    let to = file.with_extension("crt");
    dir.issue(certificate, &to)?;
    Ok(format!(
        "The certificate is {}. Copy it to the machine with the key, together with {}, and put \
         them in their places there:\n  {}\n\
         If that machine does not trust the CA yet, this has to show the same one:\n  {}\n",
        to.display(),
        dir.trusted().display(),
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
    let kind = delivery.details().mark.kind;
    let changes = changes_of_trust(&delivery);
    note(format_args!("{}{changes}", summary(delivery.details(), "")));
    if !changes.is_empty() && !yes {
        ensure!(confirm("Is this the right CA?")?, "nothing was changed");
    }
    delivery.install()?;
    Ok(format!(
        "The certificate is {}. {}\n",
        dir.certificate(kind).display(),
        how_to_use(dir, kind, directory)
    ))
}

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
    let mut others = dir.issued()?;
    others.retain(|other| other.mark == *mark && other.until > now);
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

/// What somebody has to look at before signing.
fn describe(details: &Details, ca: &Ca, left_out: &[&str], others: &[Details]) -> String {
    let Mark { kind, name } = &details.mark;
    let mut said = match details.until == ca.until() {
        true => summary(details, ", when the CA ends"),
        false => summary(details, ""),
    };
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
    let rights = kind.permissions().iter().map(|p| p.what_for());
    rights.collect::<Vec<_>>().join(", ")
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

fn list(dir: &Dir, now: SystemTime) -> Result<String> {
    let mut said = String::new();
    let (mut own, mut problems) = (Vec::new(), Vec::new());
    for one in dir.own()? {
        match one {
            Ok(details) => own.push(details),
            Err(problem) => problems.push(problem),
        }
    }
    let path = dir.path().display();
    if !own.is_empty() {
        said += &format!("Certificates in {path}:\n{}", table(&own, now));
    }
    for problem in problems {
        writeln!(said, "{problem}")?;
    }
    for (ca, until) in dir.trusted_cas()? {
        writeln!(said, "Trusted CA, until {}: {ca}", utc(until))?;
    }
    if files::exists(&dir.of_ca())? {
        let (ca, issued) = (dir.of_ca(), dir.issued()?);
        said += &format!(
            "Signed by the CA in {}:\n{}",
            ca.display(),
            table(&issued, now)
        );
    }
    if said.is_empty() {
        writeln!(said, "There is nothing in {path} yet.")?;
    }
    Ok(said)
}

/// One line for each certificate.
fn table(all: &[Details], now: SystemTime) -> String {
    let width = |text: fn(&Details) -> &str| all.iter().map(|one| text(one).len()).max();
    let kinds = width(|one| one.mark.kind.as_str()).unwrap_or_default();
    let names = width(|one| one.mark.name.as_str()).unwrap_or_default();
    let mut table = String::new();
    for details in all {
        let Mark { kind, name } = &details.mark;
        let state = match details.until > now {
            true => "until",
            false => "ended",
        };
        let line = format!(
            "  {:<kinds$}  {:<names$}  {state} {}  {}  {}",
            kind.as_str(),
            name.as_str(),
            utc(details.until),
            details.serial,
            addresses(details)
        );
        table += line.trim_end();
        table.push('\n');
    }
    table
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use netanvil_certs::PublicKey;
    use netanvil_serve::Port;

    use super::*;

    /// All others would find that theirs is of no use.
    #[test]
    fn everybody_who_counts_somewhere_can_get_a_certificate() {
        let ports = [Port::Agent, Port::Test, Port::LeaderServer];
        for kind in Kind::ALL {
            let counts = ports.iter().any(|port| !port.permissions(*kind).is_empty());
            let is_known = counts || kind.usage() == Usage::Server;
            assert_eq!(KINDS.contains(kind), is_known, "{kind}");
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
            let rights = rights(kind);
            if !rights.is_empty() {
                has(format!("- *{kind}*: can {rights}. "));
            }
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
