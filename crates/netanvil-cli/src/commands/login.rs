//! `netanvil-cli login` and `logout`: certificates from a leader daemon, also for other
//! commands that use one.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::SystemTime;

use anyhow::{anyhow, bail, ensure, Context, Result};
use netanvil_certs::files::{self, quoted};
use netanvil_certs::{utc, Clock, Details, Fingerprint, LeaderCa, LoginDir, NewKey, Visitor};
use netanvil_distributed::LeaderClient;
use netanvil_login::{about_clocks, Leader, LoginError, SshKeygen};
use netanvil_serve::{Kind, Mark, Name, Port};
use netanvil_types::text::printable;
use serde::{Deserialize, Serialize};

use super::certs::request_for_curl;
use crate::access::UNWATCHED;
use crate::output::{print, Failure};

/// Where a leader daemon listens if nobody has said anything else.
pub const PORT: u16 = 8080;

#[derive(clap::Args)]
pub struct LoginArgs {
    #[command(flatten)]
    at: At,

    /// What the list of users of the leader calls you. This option and the following
    /// ones are only needed for the first time
    #[arg(long)]
    name: Option<Name>,

    /// Your SSH key. The file with its public part is enough if an SSH agent has the key
    #[arg(long, value_name = "FILE")]
    ssh_key: Option<PathBuf>,

    /// The CA that has signed the certificate of the leader (PEM)
    #[arg(long, value_name = "FILE", conflicts_with = "ca_fingerprint")]
    ca: Option<PathBuf>,

    /// The fingerprint of that CA. 'netanvil-cli users add' shows it on the machine of
    /// the leader
    #[arg(long, value_name = "FINGERPRINT")]
    ca_fingerprint: Option<Fingerprint>,
}

#[derive(clap::Args)]
pub struct LogoutArgs {
    #[command(flatten)]
    at: At,
}

/// Which login somebody means.
#[derive(clap::Args)]
struct At {
    #[arg(value_name = "LEADER", value_parser = parse_leader, help = help_on_leaders())]
    leader: Option<Leader>,

    #[arg(long, value_name = "DIR", help = help_on_places())]
    out: Option<PathBuf>,
}

pub fn parse_leader(text: &str) -> Result<Leader, String> {
    Leader::parse(text, PORT)
}

pub fn help_on_leader() -> String {
    format!("Where the leader daemon listens: HOST, or HOST:PORT if that is not {PORT}")
}

fn help_on_leaders() -> String {
    format!(
        "{}. Not needed if there is only one login",
        help_on_leader()
    )
}

fn help_on_places() -> String {
    format!(
        "Directory for the certificate and its key [default: one for each leader in ~/{}]",
        LoginDir::PLACE
    )
}

/// What the next login needs again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Memory {
    leader: String,
    name: String,
    ssh_key: PathBuf,
}

impl Memory {
    fn read(dir: &LoginDir) -> Result<Option<Self>> {
        let Some(memory) = dir.memory()? else {
            return Ok(None);
        };
        let memory = serde_json::from_slice(&memory).map_err(|e| {
            let dir = quoted(dir.path());
            anyhow!(
                "cannot use what is in {dir} from the last login: {e}. Remove it: netanvil-cli \
                 logout --out {dir}"
            )
        })?;
        Ok(Some(memory))
    }
}

impl At {
    /// The directory of the login, whether there was one or not.
    fn dir(&self) -> Result<LoginDir> {
        if let Some(out) = &self.out {
            return Ok(LoginDir::at(out.clone()));
        }
        if let Some(leader) = &self.leader {
            return Ok(LoginDir::of_leader(&leader.host(), leader.port())?);
        }
        let all = LoginDir::all()?;
        match &all[..] {
            [one] => Ok(one.clone()),
            [] => bail!(
                "nobody has logged in here yet, so name the leader. On its machine, \
                 'netanvil-cli users add' shows the whole command"
            ),
            several => bail!(
                "there are several logins, so name the leader: {}",
                leaders(several)
            ),
        }
    }
}

/// Where somebody has logged in, as far as that is known.
fn leaders(logins: &[LoginDir]) -> String {
    let names = logins.iter().map(|dir| match Memory::read(dir) {
        Ok(Some(memory)) => memory.leader,
        _ => dir.path().display().to_string(),
    });
    names.collect::<Vec<_>>().join(", ")
}

pub fn log_in(args: LoginArgs) -> Result<ExitCode, Failure> {
    print(&args.run()?)?;
    Ok(ExitCode::SUCCESS)
}

impl LoginArgs {
    fn run(self) -> Result<String> {
        let dir = self.at.dir()?;
        let last = Memory::read(&dir)?;
        let leader = match (self.at.leader, &last) {
            (Some(leader), _) => leader,
            (None, Some(last)) => parse_leader(&last.leader)
                .map_err(|e| anyhow!("cannot use the leader {:?} again: {e}", last.leader))?,
            (None, None) => bail!(
                "nobody has logged in with {} yet, so name the leader",
                dir.path().display()
            ),
        };
        // What was said about another one does not count.
        let last = last.filter(|last| last.leader == leader.to_string());
        let ca = match (self.ca, self.ca_fingerprint) {
            (Some(file), _) => LeaderCa::read(&file)?,
            (_, Some(fingerprint)) => LeaderCa::Fingerprint(fingerprint),
            _ if last.is_some() => LeaderCa::read(&dir.files().trusted)?,
            _ => bail!(
                "nobody could tell whether {leader} is the right one or somebody who only claims \
                 to be. Ask its administrator for the fingerprint of its CA, and use \
                 --ca-fingerprint, or --ca with a file"
            ),
        };
        let last_name = last.as_ref().map(|last| last.name.clone());
        let name = self.name.map(|name| name.to_string()).or(last_name);
        let name = name.context(
            "this needs a --name for the first time: that in the list of users of the leader",
        )?;
        let is_key_of_last_time = self.ssh_key.is_none();
        let ssh_key = match (self.ssh_key, last) {
            // It has to be found from another directory as well.
            (Some(key), _) => std::path::absolute(&key).context("cannot use --ssh-key")?,
            (None, Some(last)) => last.ssh_key,
            (None, None) => bail!(
                "this needs an --ssh-key for the first time: the one whose public part the \
                 leader has"
            ),
        };
        if !files::exists(&ssh_key)? {
            let mut public = ssh_key.clone().into_os_string();
            public.push(".pub");
            let public = PathBuf::from(public);
            let hint = match files::exists(&public)? {
                true => format!(
                    "If an SSH agent has it, use the public part: --ssh-key {}",
                    quoted(&public)
                ),
                false => "Use --ssh-key if it is somewhere else".into(),
            };
            bail!("there is no SSH key {}. {hint}", ssh_key.display());
        }

        let visitor = Visitor::new(ca, Clock::system());
        let key = NewKey::new()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed to create tokio runtime")?;
        let mut prover = SshKeygen::new(ssh_key.clone());
        let certificate = leader.log_in(&visitor, &name, key.request()?, &mut prover);
        let certificate = runtime.block_on(certificate);
        let certificate = certificate.map_err(|LoginError { is_refused, why }| {
            let why = printable(&why);
            match is_refused && is_key_of_last_time {
                true => anyhow!(
                    "{why}. This was with {} again. If you have another SSH key now, name it with \
                     --ssh-key",
                    ssh_key.display()
                ),
                false => anyhow!("{why}"),
            }
        })?;
        let memory = Memory {
            leader: leader.to_string(),
            name,
            ssh_key,
        };
        let memory = serde_json::to_string_pretty(&memory).context("cannot store the login")?;
        let details = dir.store(key, &certificate, &visitor.ca(), memory)?;
        if let Some(warning) = about_clocks(&details, SystemTime::now()) {
            tracing::warn!("{warning}");
        }
        let Mark { kind, name } = &details.mark;
        let request =
            request_for_curl(&dir.files(), Port::LeaderServer, *kind, &leader.to_string());
        let hint = match kind {
            Kind::Signal => "ID is that of a test, which whoever submits it gets.\n",
            _ => "",
        };
        Ok(format!(
            "{name} is logged in as {kind} at {leader} until {}. Use it like this:\n  \
             {request}\n{hint}",
            utc(details.until),
        ))
    }
}

/// Of other commands.
pub fn help_on_login() -> String {
    format!(
        "Directory of your login there, if that was one of your own (login --out) [default: the \
         one for this leader in ~/{}]",
        LoginDir::PLACE
    )
}

/// The API of a leader daemon, for whoever has logged in there. `dir` is where that login is
/// if somebody has named one. An error if it is over.
pub fn client(leader: &Leader, dir: Option<PathBuf>) -> Result<LeaderClient> {
    let (dir, again) = match dir {
        Some(dir) => {
            let again = format!("netanvil-cli login --out {}", quoted(&dir));
            (LoginDir::at(dir), again)
        }
        None => {
            let dir = LoginDir::of_leader(&leader.host(), leader.port())?;
            check_usual(leader, &dir)?;
            (dir, format!("netanvil-cli login {leader}"))
        }
    };
    let files = dir.files();
    ensure!(
        files::exists(&files.certificate)?,
        "there is no login in {}. 'netanvil-cli login --out' makes one there",
        dir.path().display()
    );
    let details = dir.details()?;
    ensure!(
        SystemTime::now() < details.until,
        "your login at {leader} ended at {}, so log in again: {again}",
        utc(details.until)
    );
    let tls = files.client(details.mark.kind, Kind::Server, Clock::system());
    let tls = tls.context("cannot use your login")?;
    // The next login counts without a restart.
    tls.keep_fresh().context(UNWATCHED)?;
    LeaderClient::new(&leader.to_string(), again, tls).map_err(|e| anyhow!(e))
}

/// An error if nobody has logged in at this leader, for whom the directory is.
fn check_usual(leader: &Leader, dir: &LoginDir) -> Result<()> {
    const HOW: &str = "On its machine, 'netanvil-cli users add' shows the whole command for \
                       that. If you have used --out with it, name the directory with --login";
    if files::exists(&dir.files().certificate)? {
        return Ok(());
    }
    match &LoginDir::all()?[..] {
        [] => bail!("you have not logged in at {leader} yet. {HOW}"),
        others => bail!(
            "you have not logged in at {leader}, only at {}. {HOW}",
            leaders(others)
        ),
    }
}

pub fn log_out(args: LogoutArgs) -> Result<ExitCode, Failure> {
    print(&args.run()?)?;
    Ok(ExitCode::SUCCESS)
}

impl LogoutArgs {
    fn run(self) -> Result<String> {
        let dir = self.at.dir()?;
        let path = dir.path().to_owned();
        ensure!(
            files::exists(&dir.files().key)?,
            "nobody is logged in with {}",
            path.display()
        );
        let details = dir.details().ok();
        dir.delete()?;
        Ok(format!(
            "The certificate in {} and its key are deleted.{}\n",
            path.display(),
            details.as_ref().map(about_copies).unwrap_or_default()
        ))
    }
}

/// The leader does not hear about it.
fn about_copies(details: &Details) -> String {
    format!(
        " A copy of both would be good until {}. If somebody could have one, this ends it on the \
         machine of the leader:\n  netanvil-cli users set {} --end-logins",
        utc(details.until),
        details.mark.name
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_is_that_of_the_daemon() {
        let command = <crate::Cli as clap::CommandFactory>::command();
        let daemon = command.find_subcommand("leader-server").unwrap();
        let listen = daemon.get_arguments().find(|arg| arg.get_id() == "listen");
        let default = listen.unwrap().get_default_values();
        assert_eq!(default, [PORT.to_string().as_str()]);
    }
}
