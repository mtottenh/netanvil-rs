//! Arguments about certificates. Every service needs one, and so does each of its
//! clients.

use std::fs::File;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{anyhow, bail, Context, Result};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use netanvil_certs::files::{self, quoted};
use netanvil_certs::{utc, Clock, Files, Places, UserCa};
use netanvil_login::{Entrance, SshKey};
use netanvil_serve::{Access, Audit, ClientTls, Kind, Usage};

pub fn help_on_places() -> String {
    format!(
        "Directory with the certificates of this machine. Default: that of the variable {}, or \
         else the first of ~/{} and {} that exists",
        Places::VARIABLE,
        Places::OF_THE_USER,
        Places::OF_THE_MACHINE,
    )
}

/// Files for connections between a leader and its agents, which are not in the
/// directory or have other names there. Together, so that nothing gets mixed.
#[derive(clap::Args)]
pub struct ClusterFiles {
    /// The CAs of the other side (PEM), instead of ca.crt in --certs
    #[arg(long, value_name = "PATH", requires_all = ["tls_cert", "tls_key"])]
    tls_ca: Option<PathBuf>,

    /// The certificate of this agent or leader (PEM), followed by those between it
    /// and the CA if there are any
    #[arg(long, value_name = "PATH", requires_all = ["tls_ca", "tls_key"])]
    tls_cert: Option<PathBuf>,

    /// The key of --tls-cert (PEM)
    #[arg(long, value_name = "PATH", requires_all = ["tls_ca", "tls_cert"])]
    tls_key: Option<PathBuf>,
}

impl ClusterFiles {
    fn files(self) -> Option<Files> {
        together(self.tls_ca, self.tls_cert, self.tls_key)
    }
}

/// The same for the API of a leader, and its metrics.
#[derive(clap::Args)]
pub struct ApiFiles {
    /// The CA that has signed --api-tls-cert (PEM), instead of ca.crt in --certs.
    /// Whoever logs in gets it, to recognise the leader. Nobody gets in with a
    /// certificate of this CA
    #[arg(long, value_name = "PATH", requires_all = ["api_tls_cert", "api_tls_key"])]
    api_tls_ca: Option<PathBuf>,

    /// The certificate of the HTTP API (PEM), followed by those between it and the
    /// CA if there are any
    #[arg(long, value_name = "PATH", requires_all = ["api_tls_ca", "api_tls_key"])]
    api_tls_cert: Option<PathBuf>,

    /// The key of --api-tls-cert (PEM)
    #[arg(long, value_name = "PATH", requires_all = ["api_tls_ca", "api_tls_cert"])]
    api_tls_key: Option<PathBuf>,
}

impl ApiFiles {
    fn files(self) -> Option<Files> {
        together(self.api_tls_ca, self.api_tls_cert, self.api_tls_key)
    }
}

/// All or none are given.
fn together(ca: Option<PathBuf>, cert: Option<PathBuf>, key: Option<PathBuf>) -> Option<Files> {
    Some(Files {
        trusted: ca?,
        certificate: cert?,
        key: key?,
    })
}

/// Where a leader daemon keeps what it needs again after a restart.
#[derive(clap::Args)]
pub struct DaemonFiles {
    /// Directory for storing test results. The CA for the certificates of users is there
    /// as well
    #[arg(long, global = true, value_name = "DIR", default_value = Places::OF_THE_DAEMON)]
    results_dir: PathBuf,

    /// File with the list of users, for whom 'netanvil-cli users' is [default: users.json
    /// in --results-dir]
    #[arg(long, global = true, value_name = "FILE")]
    users: Option<PathBuf>,
}

impl DaemonFiles {
    pub fn results(&self) -> &Path {
        &self.results_dir
    }

    /// Two daemons with one directory would run each other's tests. So this process has it
    /// alone, until the result is dropped or the process has ended, however that happens.
    pub fn occupy(&self, listen: &str) -> Result<File> {
        let host = hostname::get().map(|name| name.to_string_lossy().into_owned());
        let me = format!(
            "process {} on {}, --listen {listen}, since {}",
            std::process::id(),
            host.unwrap_or_else(|_| "an unknown host".into()),
            utc(SystemTime::now())
        );
        let place = self.results_dir.join("daemon");
        files::occupy(&place, &me)?.map_err(|other| {
            anyhow!(
                "another leader daemon uses --results-dir {}: {other}. Each of them needs a \
                 directory of its own",
                self.results_dir.display()
            )
        })
    }

    /// The list of users.
    pub fn list(&self) -> PathBuf {
        let given = self.users.clone();
        given.unwrap_or_else(|| self.results_dir.join("users.json"))
    }

    /// The directory of the CA for users.
    pub fn ca(&self) -> PathBuf {
        self.results_dir.join(UserCa::DIR)
    }

    /// An error if nobody could log in anyway.
    pub fn check(&self) -> Result<()> {
        let list = self.list();
        if !files::exists(&list)? {
            bail!(
                "nobody can use the leader yet, as there is no list of users {}. For the first \
                 one: netanvil-cli users add{} NAME --as operator --ssh-key FILE.pub",
                list.display(),
                self.options()
            );
        }
        Ok(())
    }

    /// Where people log in, and whom the API lets in for that. `api` are its certificates.
    pub fn entrance(&self, api: &Files, audit: Audit) -> Result<Arc<Entrance>> {
        let methods = vec![Box::new(SshKey) as _];
        let (list, ca) = (self.list(), self.ca());
        let entrance = Entrance::new(api, &list, &ca, methods, audit, Clock::system());
        let entrance = entrance.context("cannot let anybody in")?;
        entrance.keep_fresh().context(UNWATCHED)?;
        Ok(entrance)
    }

    /// What another command needs to use the same ones, with a space in front.
    pub fn options(&self) -> String {
        let mut options = String::new();
        if self.results_dir != Path::new(Places::OF_THE_DAEMON) {
            options += &format!(" --results-dir {}", quoted(&self.results_dir));
        }
        if let Some(list) = &self.users {
            options += &format!(" --users {}", quoted(list));
        }
        options
    }
}

/// The certificates of this machine.
pub struct Certificates {
    places: Places,
    /// `--certs` for other commands, if it was given.
    option: String,
}

impl Certificates {
    /// `dir` is that of `--certs`.
    pub fn new(dir: Option<PathBuf>) -> Result<Self> {
        let option = match &dir {
            Some(dir) => format!(" --certs {}", quoted(dir)),
            None => String::new(),
        };
        let places = Places::new(dir)?;
        Ok(Self { places, option })
    }

    pub fn agent(&self, files: ClusterFiles, exposure: Exposure) -> Result<Access> {
        self.service("the agent", Kind::Agent, files.files(), exposure)
    }

    /// For the API of a leader daemon, which has users of its own.
    pub fn api(&self, files: ApiFiles) -> Result<Files> {
        self.files("the API of the leader", Kind::Server, files.files())
    }

    /// For what a single test offers. `what` it is, is for people.
    pub fn of_a_test(&self, what: &str) -> Result<Access> {
        self.service(what, Kind::Server, None, Exposure::default())
    }

    fn service(
        &self,
        what: &str,
        kind: Kind,
        files: Option<Files>,
        exposure: Exposure,
    ) -> Result<Access> {
        let files = self.files(what, kind, files)?;
        let tls = files.server(kind, Clock::system()).context(UNUSABLE)?;
        tls.keep_fresh().context(UNWATCHED)?;
        Ok(Access {
            tls,
            allowed_hosts: exposure.allowed_host,
        })
    }

    /// For a leader that uses agents.
    pub fn leader(&self, files: ClusterFiles) -> Result<Arc<dyn ClientTls>> {
        let files = self.files("the leader", Kind::Leader, files.files())?;
        let tls = files.client(Kind::Leader, Kind::Agent, Clock::system());
        let tls = tls.context(UNUSABLE)?;
        tls.keep_fresh().context(UNWATCHED)?;
        Ok(tls)
    }

    fn files(&self, what: &str, kind: Kind, given: Option<Files>) -> Result<Files> {
        if let Some(files) = given {
            return Ok(files);
        }
        let dir = self.places.existing()?;
        let Some(dir) = &dir else {
            bail!(
                "{what} needs certificates; there are none in {}\n  \
                 To try it on this machine:  netanvil-cli certs init{}\n{}",
                self.places,
                self.option,
                self.how_to_request(kind)
            );
        };
        let certificate = dir.certificate(kind);
        if files::exists(&certificate)? {
            return Ok(dir.files(kind));
        }
        let missing = certificate.display();
        if let Some(waiting) = dir.waiting(kind)? {
            bail!(
                "{what} needs certificates; there is no {missing} yet. Have {} signed where the \
                 CA is, and put the result in its place with 'netanvil-cli certs install'",
                waiting.request.display()
            );
        }
        let hint = match files::exists(&dir.key(kind))? {
            true => {
                ", but a key. If its certificate has another name, give it this one. Otherwise:"
            }
            false => "",
        };
        Err(anyhow!(
            "{what} needs certificates; there is no {missing}{hint}\n{}",
            self.how_to_request(kind)
        ))
    }

    fn how_to_request(&self, kind: Kind) -> String {
        let mut request = format!("netanvil-cli certs request{}", self.option);
        if kind != Kind::Agent {
            request += &format!(" --as {kind}");
        }
        if kind.usage() == Usage::Server {
            request += " <name or address of this machine>";
        }
        format!(
            "  In a cluster:               {request}\n                              \
             and have the result signed where the CA is"
        )
    }
}

const UNUSABLE: &str = "cannot use the certificates";
pub const UNWATCHED: &str = "cannot look whether the certificates change";

/// What the services that others can control have in common.
#[derive(clap::Args, Default)]
pub struct Exposure {
    /// Host names of web sites whose pages may use this service from the browser of
    /// somebody with a certificate. Comma-separated.
    #[arg(long, value_name = "NAMES", value_delimiter = ',')]
    pub allowed_host: Vec<String>,

    /// Directory in which submitted tests may create files (control traces and
    /// event logs). Without it, tests that ask for one are refused.
    #[arg(long, value_name = "DIR")]
    artifact_dir: Option<PathBuf>,

    /// Also tell everybody who can reach this address whether a restart would
    /// help, and nothing else: for Kubernetes and load balancers, which have no
    /// certificate. GET /health is answered with 200 or 503, over plain HTTP
    #[arg(long, value_name = "IP:PORT", value_parser = complete_address)]
    pub health_listen: Option<SocketAddr>,
}

/// Whoever opens a port for everybody has to say where.
fn complete_address(address: &str) -> Result<SocketAddr, String> {
    let example = "it takes an IP address and a port, for example 0.0.0.0:8081";
    address.parse().map_err(|_| example.into())
}

impl Exposure {
    /// The directory for files, which exists afterwards.
    pub fn artifact_dir(&self) -> Result<Option<PathBuf>> {
        let Some(dir) = &self.artifact_dir else {
            return Ok(None);
        };
        let create = || {
            std::fs::create_dir_all(dir)?;
            dir.canonicalize()
        };
        let dir = create().with_context(|| format!("cannot use --artifact-dir {dir:?}"))?;
        Ok(Some(dir))
    }
}

/// Instead of tokens, which older programs had.
const INSTEAD_OF_TOKENS: &str = "there are no tokens any more, as each client has a certificate. \
                                 To make some: netanvil-cli certs --help. Whoever uses a leader \
                                 daemon logs in there: netanvil-cli users --help";

/// Options of older programs, and what there is instead.
const GONE: [(&str, &str); 7] = [
    ("--agent-token-file", INSTEAD_OF_TOKENS),
    ("--api-token-file", INSTEAD_OF_TOKENS),
    ("--metrics-token-file", INSTEAD_OF_TOKENS),
    (
        "--allow-unauthenticated-remote-control",
        "each client needs a certificate. To try something on this machine: netanvil-cli certs \
         init",
    ),
    (
        "--trusted-san",
        "the certificate of a leader says what it is. To sign one: netanvil-cli certs sign FILE \
         --as leader --name NAME",
    ),
    (
        "--api-trusted-san",
        "the list of users says who may do what. To add somebody: netanvil-cli users add NAME \
         --as operator --ssh-key FILE.pub",
    ),
    (
        "--allow-unencrypted-target-key",
        "it is not needed, as all connections to agents are encrypted",
    ),
];

/// What to say about an option that existed once, if the error is about one.
pub fn about_old_option(error: &clap::Error) -> Option<String> {
    let Some(ContextValue::String(option)) = error.get(ContextKind::InvalidArg) else {
        return None;
    };
    let (_, instead) = GONE.iter().find(|(gone, _)| gone == option)?;
    let is_unknown = error.kind() == ErrorKind::UnknownArgument;
    is_unknown.then(|| format!("{option} does not exist any more, so remove it: {instead}"))
}

/// The variables of older programs with tokens for agents, APIs and metrics.
pub const AGENT_TOKEN: &str = "NETANVIL_AGENT_TOKEN";
pub const API_TOKEN: &str = "NETANVIL_API_TOKEN";
pub const METRICS_TOKEN: &str = "NETANVIL_METRICS_TOKEN";

/// Whoever has set one of these relies on something that does not exist any more.
pub fn refuse_tokens(variables: &[&str]) -> Result<()> {
    let is_set = |name: &&&str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    match variables.iter().find(is_set) {
        Some(name) => Err(anyhow!(
            "{name} is set, and does not exist any more, so remove it: {INSTEAD_OF_TOKENS}"
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use netanvil_certs::Address;

    use super::*;

    /// Nobody opens a port for everybody without saying so, and where.
    #[test]
    fn a_health_port_is_there_if_somebody_names_its_address() {
        #[derive(clap::Parser)]
        struct Args {
            #[command(flatten)]
            exposure: Exposure,
        }
        let health = |args: &[&str]| {
            let args = <Args as clap::Parser>::try_parse_from([&["agent"], args].concat());
            args.map(|args| args.exposure.health_listen)
        };
        assert_eq!(health(&[]).unwrap(), None);
        let given = health(&["--health-listen", "0.0.0.0:8081"]).unwrap();
        assert_eq!(given, "0.0.0.0:8081".parse().ok());
        for half in ["8081", "0.0.0.0", ":8081", "localhost:8081"] {
            let error = health(&["--health-listen", half]).unwrap_err().to_string();
            assert!(error.contains("for example 0.0.0.0:8081"), "{error}");
        }
    }

    /// What somebody without the certificate is told.
    fn advice(certificates: &Certificates, kind: Kind) -> String {
        let error = certificates.files("this", kind, None).unwrap_err();
        error.to_string()
    }

    #[test]
    fn whoever_has_no_certificates_is_told_how_to_get_some() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("my certs");
        let certificates = Certificates::new(Some(path.clone())).unwrap();
        let option = format!(" --certs {}", quoted(&path));
        for (kind, words) in [
            (Kind::Agent, " <name or address of this machine>"),
            (
                Kind::Server,
                " --as server <name or address of this machine>",
            ),
            (Kind::Leader, " --as leader"),
        ] {
            let request = format!("netanvil-cli certs request{option}{words}\n");
            let said = advice(&certificates, kind);
            assert!(said.contains("there are none in"), "{said}");
            assert!(said.contains(&format!("certs init{option}\n")), "{said}");
            assert!(said.contains(&request), "{said}");

            // There is something, but not this. Another `init` would fail.
            std::fs::create_dir(&path).unwrap();
            let said = advice(&certificates, kind);
            assert!(said.contains(&format!("/{kind}.crt\n")), "{said}");
            assert!(said.contains(&request), "{said}");
            assert!(!said.contains("certs init"), "{said}");

            // The key of somebody else, who gives other names to certificates.
            let key = path.join(format!("{kind}.key"));
            std::fs::write(&key, "").unwrap();
            let said = advice(&certificates, kind);
            assert!(said.contains(&format!("/{kind}.crt, but a key")), "{said}");
            assert!(said.contains(&request), "{said}");
            assert!(!said.contains(".csr"), "{said}");
            std::fs::remove_file(&key).unwrap();

            // Another request would not help.
            let dir = Places::new(Some(path.clone())).unwrap();
            let addresses = match kind.usage() {
                Usage::Server => Address::this_machine(),
                Usage::Client => Vec::new(),
            };
            let dir = dir.for_new_files().unwrap();
            dir.new_request(kind, &addresses).unwrap();
            let said = advice(&certificates, kind);
            assert!(said.contains(&format!("/{kind}.csr signed")), "{said}");
            assert!(!said.contains("certs request"), "{said}");
            std::fs::remove_dir_all(&path).unwrap();
        }
    }
}
