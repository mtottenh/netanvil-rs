//! `netanvil-cli certs`: the certificates that every service and its clients need.

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use netanvil_certs::files::{self, quoted};
use netanvil_certs::{
    utc, Address, Ca, Delivery, Details, Dir, Error, Lifetime, Places, Request, Scope, Unsigned,
};
use netanvil_serve::{Kind, Mark, Name, Usage};

use crate::access::help_on_places;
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
    /// The request has to be signed where the CA is. The key stays here. If there is a
    /// certificate of this kind already, that stays in use until install replaces it.
    Request {
        #[arg(value_name = "ADDRESS", help = help_on_addresses())]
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

    /// Get the next certificate before the present one ends
    ///
    /// The same as request, for the addresses that the present certificate has. If the
    /// CA is on this machine, it signs at once, and nothing is left to do.
    Renew {
        /// The certificates of this machine to renew
        #[arg(value_name = "KIND", required = true, value_parser = kind())]
        kinds: Vec<Kind>,

        #[arg(long = "for", value_name = "LIFETIME", help = help_on_lifetimes())]
        lifetime: Option<Lifetime>,
    },

    /// List the certificates of this machine, and those that its CA has signed
    List,
}

fn kind() -> impl TypedValueParser<Value = Kind> {
    PossibleValuesParser::new(KINDS.map(Kind::as_str))
        .map(|word| word.parse().expect("one of KINDS"))
}

fn help_on_addresses() -> String {
    format!(
        "Names and IP addresses by which others reach this agent or server, without a port. At \
         most {}. Not for clients",
        Request::MAX_ADDRESSES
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
            Action::Renew { kinds, lifetime } => {
                renew(&existing(&places)?, &kinds, lifetime, now, &directory)
            }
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

fn fill(dir: &Dir, ca: &Ca, kinds: &[Kind], now: SystemTime, directory: &str) -> Result<()> {
    let Err(error) = dir.init(ca, kinds, now) else {
        return Ok(());
    };
    let Error::Exists(path) = &error else {
        return Err(error.into());
    };
    let mut said = format!("{error}. For another CA, use --certs with another directory");
    // Those of the first time may have ended.
    let has = |kind: &Kind| files::exists(&dir.certificate(*kind)).unwrap_or(false);
    let own: Vec<_> = KINDS
        .iter()
        .copied()
        .filter(has)
        .map(Kind::as_str)
        .collect();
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
        let command = command_to_sign(kind, "NAME", Some("NAME"));
        writeln!(said, "  {command}{directory}")?;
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

/// `copy` is the name of the copy of the request.
fn command_to_install(copy: &str, directory: &str) -> String {
    format!("netanvil-cli certs install {copy}.crt ca.crt{directory}")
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
        None => ("NAME", format!(", with a name for this {kind},")),
    };
    let is_usual = name.is_some() && name == usual.as_ref().map(Name::as_str);
    let mut copy = word.to_owned();
    if unsigned.is_next {
        // That machine can still have the files of the last time.
        copy += &format!("-{}", utc(now).split(' ').next().unwrap_or_default());
    }
    format!(
        "Copy {} to the machine with the CA as {copy}.csr{hint} and sign it there:\n  {}\n\
         This has to show the same key:\n  {}\n\n\
         Then copy the result and ca.crt from there to this machine, and put them in their \
         places:\n  {}\n",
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

/// What is left to do when certificates of these kinds were replaced.
fn start_again(dir: &Dir, kinds: &[Kind]) -> String {
    let old = kinds.iter().map(|kind| dir.old_key(*kind));
    let old = old.filter(|key| files::exists(key).unwrap_or(false));
    let old: Vec<_> = old.map(|key| quoted(&key)).collect();
    // Services read them when they start.
    let mut said = String::from("What runs with an old certificate has to be started again.");
    if !old.is_empty() {
        said += &format!(
            " After that, delete the old keys, as each is good until its certificate ends:\n  rm {}",
            old.join(" ")
        );
    }
    said + "\n"
}

/// The next certificates of this machine.
fn renew(
    dir: &Dir,
    kinds: &[Kind],
    lifetime: Option<Lifetime>,
    now: SystemTime,
    directory: &str,
) -> Result<String> {
    // What the CA of this machine has signed, and what is left to do for others.
    let (mut signed, mut summaries, mut requests) = (Vec::new(), String::new(), Vec::new());
    let mut one = |kind| -> Result<()> {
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
    let mut kinds = KINDS.into_iter().filter(|kind| kinds.contains(kind));
    let result = kinds.try_for_each(&mut one);
    if !signed.is_empty() {
        summaries += &start_again(dir, &signed);
        requests.insert(0, summaries);
    }
    let said = requests.join("\n");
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

/// For a `copy` of the request with a name of its own, as the requests of all agents are
/// called the same.
fn command_to_sign(kind: Kind, copy: &str, name: Option<&str>) -> String {
    let name = name.map_or_else(String::new, |name| format!(" --name {name}"));
    format!("netanvil-cli certs sign {copy}.csr --as {kind}{name}")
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
    let of_another_ca = about_another_ca(dir, &delivery.of_another_ca()?, directory);
    note(format_args!(
        "{}{of_another_ca}{changes}",
        summary(delivery.details(), "")
    ));
    if !changes.is_empty() && !yes {
        ensure!(confirm("Is this the right CA?")?, "nothing was changed");
    }
    let certificate = dir.certificate(kind);
    let is_first = !files::exists(&certificate)?;
    delivery.install()?;
    let next = match is_first {
        true => format!("{}\n", how_to_use(dir, kind, directory)),
        false => start_again(dir, &[kind]),
    };
    Ok(format!(
        "The certificate is {}. {next}",
        certificate.display()
    ))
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
    if !own.is_empty() {
        said += &format!("Certificates in {path}:\n{}", table(&own, now));
    }
    let ended = own.iter().filter(|details| details.until <= now);
    let ended: Vec<_> = ended.map(|details| details.mark.kind.as_str()).collect();
    if !ended.is_empty() {
        let ended = ended.join(" ");
        writeln!(
            said,
            "For new ones: netanvil-cli certs renew {ended}{directory}"
        )?;
    }
    for problem in problems {
        writeln!(said, "{problem}")?;
    }
    said += &about_another_ca(dir, &dir.of_another_ca()?, directory);
    for (ca, until) in dir.trusted_cas()? {
        let state = state(until, now);
        writeln!(said, "Trusted CA, {state} {}: {ca}", utc(until))?;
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

/// What stands before the end of a certificate.
fn state(until: SystemTime, now: SystemTime) -> &'static str {
    match until > now {
        true => "until",
        false => "ended",
    }
}

/// One line for each certificate.
fn table(all: &[Details], now: SystemTime) -> String {
    let width = |text: fn(&Details) -> &str| all.iter().map(|one| text(one).len()).max();
    let kinds = width(|one| one.mark.kind.as_str()).unwrap_or_default();
    let names = width(|one| one.mark.name.as_str()).unwrap_or_default();
    let mut table = String::new();
    for details in all {
        let Mark { kind, name } = &details.mark;
        let line = format!(
            "  {:<kinds$}  {:<names$}  {} {}  {}  {}",
            kind.as_str(),
            name.as_str(),
            state(details.until, now),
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
        let said = list(&dir, last_days, "").unwrap();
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
