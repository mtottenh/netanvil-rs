//! Arguments about who may use the network services, and the credentials that
//! services and their clients need.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use netanvil_serve::{Access, Service, Token};
use netanvil_types::TlsConfig;

const AGENT_TOKEN: &str = "NETANVIL_AGENT_TOKEN";
const API_TOKEN: &str = "NETANVIL_API_TOKEN";
const METRICS_TOKEN: &str = "NETANVIL_METRICS_TOKEN";

fn token(file: Option<&Path>, variable: &str) -> Result<Option<Token>> {
    Token::from_file_or_env(file, variable)
        .map_err(anyhow::Error::msg)
        .context("cannot use the token")
}

/// Files that are only useful together. `prefix` is that of their arguments.
fn all_or_none(
    prefix: &str,
    ca: Option<String>,
    cert: Option<String>,
    key: Option<String>,
) -> Result<Option<TlsConfig>> {
    let missing: Vec<String> = [("ca", &ca), ("cert", &cert), ("key", &key)]
        .iter()
        .filter(|(_, path)| path.is_none())
        .map(|(name, _)| format!("--{prefix}-{name}"))
        .collect();
    match (ca, cert, key) {
        (Some(ca_cert), Some(cert), Some(key)) => Ok(Some(TlsConfig { ca_cert, cert, key })),
        (None, None, None) => Ok(None),
        _ => bail!(
            "--{prefix}-ca, --{prefix}-cert and --{prefix}-key are needed together. \
             Missing: {}",
            missing.join(", ")
        ),
    }
}

/// How a leader reaches its agents.
#[derive(clap::Args)]
pub struct AgentCredentials {
    /// Path to CA certificate PEM (enables mTLS for agent communication)
    #[arg(long)]
    tls_ca: Option<String>,

    /// Path to leader's certificate PEM
    #[arg(long)]
    tls_cert: Option<String>,

    /// Path to leader's private key PEM
    #[arg(long)]
    tls_key: Option<String>,

    /// File with the token that the agents require. Without it, the environment
    /// variable NETANVIL_AGENT_TOKEN is used if it is set.
    #[arg(long, value_name = "PATH")]
    agent_token_file: Option<PathBuf>,
}

impl AgentCredentials {
    /// `metrics_token` is the one for the metrics of this leader.
    pub fn load(
        self,
        workers: &[String],
        metrics_token: Option<&Token>,
    ) -> Result<(Option<Arc<rustls::ClientConfig>>, Option<Token>)> {
        let tls = all_or_none("tls", self.tls_ca, self.tls_cert, self.tls_key)?;
        let tls = tls.as_ref().map(netanvil_proto::build_client_config);
        let tls = tls
            .transpose()
            .map_err(anyhow::Error::msg)
            .context("cannot use the certificates")?;
        let token = token(self.agent_token_file.as_deref(), AGENT_TOKEN)?;
        if let (Some(control), Some(metrics)) = (&token, metrics_token) {
            ensure!(
                !control.matches(metrics.reveal()),
                "the token for metrics must not be the same as the one for the agents"
            );
        }
        let remote = workers.iter().find(|w| !is_local(w));
        if let (None, Some(_), Some(remote)) = (&tls, &token, remote) {
            let instead = "certificates (--tls-ca, --tls-cert and --tls-key)";
            warn_unencrypted(&format!("The agent token is sent to {remote}"), instead);
        }
        Ok((tls, token))
    }
}

/// Whether an agent is on this machine, as far as its address tells.
pub(crate) fn is_local(worker: &str) -> bool {
    let host = worker.rsplit_once(':').map_or(worker, |(host, _)| host);
    let ip = host.trim_matches(['[', ']']).parse();
    host == "localhost" || ip.is_ok_and(netanvil_serve::is_loopback)
}

/// `instead` is what can be used on networks with strangers.
pub fn warn_unencrypted(what: &str, instead: &str) {
    tracing::warn!(
        "{what} WITHOUT ENCRYPTION. Whoever can listen on the network can read and use it. \
         Use {instead} unless you trust everybody on that network"
    );
}

/// Who may read metrics.
#[derive(clap::Args)]
pub struct MetricsAccess {
    /// File with a token that is only good for reading metrics. Without it, the
    /// environment variable NETANVIL_METRICS_TOKEN is used if it is set.
    #[arg(long, value_name = "PATH")]
    metrics_token_file: Option<PathBuf>,
}

impl MetricsAccess {
    /// `port` is that of `--metrics-port`. Without one, a token has no effect.
    pub fn check_used(&self, port: Option<u16>) -> Result<()> {
        ensure!(
            port.is_some() || self.metrics_token_file.is_none(),
            "--metrics-token-file has no effect without --metrics-port"
        );
        Ok(())
    }

    pub fn load(self) -> Result<Option<Token>> {
        token(self.metrics_token_file.as_deref(), METRICS_TOKEN)
    }

    /// Listen on `--metrics-port`.
    pub fn listen(port: u16, token: Option<Token>) -> Result<Service> {
        let has_token = token.is_some();
        let service = Service::bind_metrics(&port.to_string(), token)
            .with_context(|| format!("cannot listen on --metrics-port {port}"))?;
        Self::announce(service.local_addr()?, has_token);
        Ok(service)
    }

    /// Say at the start who can read the metrics.
    pub fn announce(addr: SocketAddr, has_token: bool) {
        tracing::info!(%addr, "metrics listening");
        if !has_token && !netanvil_serve::is_loopback(addr.ip()) {
            tracing::warn!(
                "everybody who can reach {addr} can read the metrics: the progress of tests, and \
                 the names of agents, which contain their host names unless --node-id is used. \
                 With --metrics-token-file, only those who know a token can"
            );
        }
    }
}

/// What the services that others can control have in common.
#[derive(clap::Args)]
pub struct Exposure {
    /// Let anybody who can reach the listen address run tests and plugins,
    /// without any authentication. Only for networks where you trust everybody.
    #[arg(long)]
    allow_unauthenticated_remote_control: bool,

    /// More host names by which clients address this service. Only needed without
    /// authentication, for names other than localhost and that of this machine,
    /// and for web pages that use the service. Comma-separated.
    #[arg(long, value_name = "NAMES", value_delimiter = ',')]
    allowed_host: Vec<String>,

    /// Directory in which submitted tests may create files (control traces and
    /// event logs). Without it, tests that ask for one are refused.
    #[arg(long, value_name = "DIR")]
    artifact_dir: Option<PathBuf>,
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

    fn access(self, tls: Option<TlsConfig>, trusted_sans: Vec<String>) -> Result<Access> {
        let tls = tls.as_ref().map(netanvil_proto::build_server_config);
        Ok(Access {
            tls: tls
                .transpose()
                .map_err(anyhow::Error::msg)
                .context("cannot use the certificates")?,
            trusted_sans,
            allowed_hosts: self.allowed_host,
            allow_unauthenticated_remote_control: self.allow_unauthenticated_remote_control,
            ..Default::default()
        })
    }
}

/// Who may use an agent.
#[derive(clap::Args)]
pub struct AgentAccess {
    /// Path to CA certificate PEM (enables mTLS)
    #[arg(long)]
    tls_ca: Option<String>,

    /// Path to this agent's certificate PEM
    #[arg(long)]
    tls_cert: Option<String>,

    /// Path to this agent's private key PEM
    #[arg(long)]
    tls_key: Option<String>,

    /// Host names and IP addresses in leader certificates (Subject Alternative
    /// Names). When specified, only clients presenting a certificate with one of
    /// them are authorized. The case does not matter, and there are no wildcards.
    /// Comma-separated. Requires TLS to be enabled.
    #[arg(long, value_delimiter = ',')]
    trusted_san: Vec<String>,

    /// File with the token that a leader has to know. Without it, the environment
    /// variable NETANVIL_AGENT_TOKEN is used if it is set.
    #[arg(long, value_name = "PATH")]
    agent_token_file: Option<PathBuf>,
}

impl AgentAccess {
    pub fn load(self, exposure: Exposure, metrics_token: Option<Token>) -> Result<Access> {
        let tls = all_or_none("tls", self.tls_ca, self.tls_cert, self.tls_key)?;
        ensure!(
            tls.is_some() || self.trusted_san.is_empty(),
            "--trusted-san needs --tls-ca, --tls-cert and --tls-key"
        );
        if tls.is_some() && self.trusted_san.is_empty() {
            tracing::warn!(
                "every client with a certificate of the CA can control this agent. If \
                 'netanvil-cli certs init' has made the CA, these are only leaders. With one from \
                 elsewhere, also if it was taken over with --ca, name the leader with \
                 --trusted-san or make a new CA"
            );
        }
        Ok(Access {
            token: token(self.agent_token_file.as_deref(), AGENT_TOKEN)?,
            metrics_token,
            ..exposure.access(tls, self.trusted_san)?
        })
    }
}

/// Who may use the API of a leader daemon.
#[derive(clap::Args)]
pub struct ApiAccess {
    /// Path to the CA certificate PEM for clients of the HTTP API (enables mTLS
    /// for the API)
    #[arg(long)]
    api_tls_ca: Option<String>,

    /// Path to the certificate PEM of the HTTP API
    #[arg(long)]
    api_tls_cert: Option<String>,

    /// Path to the private key PEM of the HTTP API
    #[arg(long)]
    api_tls_key: Option<String>,

    /// Host names and IP addresses in the certificates whose owners may use the
    /// HTTP API (Subject Alternative Names). The case does not matter, and there
    /// are no wildcards. Required for mTLS. Comma-separated.
    #[arg(long, value_delimiter = ',')]
    api_trusted_san: Vec<String>,

    #[command(flatten)]
    token: ApiToken,
}

/// The token of an API for people.
#[derive(clap::Args)]
pub struct ApiToken {
    /// File with the token that clients of the HTTP API have to know. Without it,
    /// the environment variable NETANVIL_API_TOKEN is used if it is set.
    #[arg(long, value_name = "PATH")]
    api_token_file: Option<PathBuf>,
}

impl ApiToken {
    /// Without an API, a token has no effect.
    pub fn check_unused(&self) -> Result<()> {
        let is_given = self.api_token_file.is_some();
        ensure!(
            !is_given,
            "--api-token-file has no effect without --api-port"
        );
        Ok(())
    }

    pub fn load(self) -> Result<Option<Token>> {
        token(self.api_token_file.as_deref(), API_TOKEN)
    }
}

impl ApiAccess {
    pub fn load(self, exposure: Exposure, metrics_token: Option<Token>) -> Result<Access> {
        let tls = all_or_none(
            "api-tls",
            self.api_tls_ca,
            self.api_tls_cert,
            self.api_tls_key,
        )?;
        ensure!(
            tls.is_some() == !self.api_trusted_san.is_empty(),
            "--api-tls-ca, --api-tls-cert, --api-tls-key and --api-trusted-san are needed together"
        );
        Ok(Access {
            token: self.token.load()?,
            metrics_token,
            ..exposure.access(tls, self.api_trusted_san)?
        })
    }
}

/// Which service cannot be started, for the explanation of how it can.
#[derive(Clone, Copy)]
pub enum Kind {
    Agent,
    LeaderApi,
}

impl Kind {
    /// The arguments for them.
    fn certificates(self) -> &'static str {
        match self {
            Kind::Agent => "--tls-ca, --tls-cert, --tls-key and --trusted-san",
            Kind::LeaderApi => "--api-tls-ca, --api-tls-cert, --api-tls-key and --api-trusted-san",
        }
    }
}

/// Turn the refusal to listen without authentication into instructions.
pub fn explain(kind: Kind, listen: &str, error: std::io::Error) -> anyhow::Error {
    if error.kind() != std::io::ErrorKind::PermissionDenied || error.raw_os_error().is_some() {
        return anyhow::Error::new(error).context(format!("cannot listen on {listen}"));
    }
    anyhow::anyhow!("{error}.\n{}", instructions(kind, listen, None))
}

/// How to make a service available to other machines. `addr` is where it listens,
/// if it does.
fn instructions(kind: Kind, listen: &str, addr: Option<SocketAddr>) -> String {
    let port = match (addr, listen.rsplit(':').next()) {
        (Some(addr), _) => addr.port().to_string(),
        (None, Some("0") | None) => "<port>".into(),
        (None, Some(port)) => port.into(),
    };
    let (risk, start, clients) = match kind {
        Kind::Agent => (
            "could otherwise run code and generate load on this machine",
            format!("netanvil-cli agent --listen {listen} --agent-token-file netanvil.token"),
            format!(
                "Copy netanvil.token to the machine of the leader, and add it there as well:\n    \
                 netanvil-cli leader --workers <this machine>:{port} \
                 --agent-token-file netanvil.token ..."
            ),
        ),
        Kind::LeaderApi => (
            "could otherwise run code and generate load on all agents",
            format!(
                "netanvil-cli leader-server --listen {listen} --api-token-file netanvil.token ..."
            ),
            format!(
                "Clients then need the token, for example:\n    \
                 curl -H \"Authorization: Bearer $(cat netanvil.token)\" \
                 http://<this machine>:{port}/tests"
            ),
        ),
    };
    format!(
        "Others {risk}. To allow it only to those who know a token:\n    \
         (umask 077; openssl rand -hex 32 > netanvil.token)\n    \
         {start}\n\
         {clients}\n\
         A token is not encrypted on its way. If others can listen on the network, use \
         certificates instead ({}; scripts/gen-certs.sh creates some).\n\
         To let everybody in, use --allow-unauthenticated-remote-control.",
        kind.certificates()
    )
}

/// Say at the start who can use a service.
pub fn announce(kind: Kind, listen: &str, addr: SocketAddr, access: &Access) {
    let is_local = netanvil_serve::is_loopback(addr.ip());
    let name = match kind {
        Kind::Agent => "agent",
        Kind::LeaderApi => "leader API",
    };
    tracing::info!(
        %addr,
        mtls = access.tls.is_some(),
        token = access.token.is_some(),
        "{name} listening"
    );
    if !access.is_protected() {
        match is_local {
            // Whoever gives only a port may expect others to have access.
            true if listen.parse::<u16>().is_ok() => tracing::warn!(
                "without authentication, only programs on this machine can use the {name}. {}",
                instructions(kind, listen, Some(addr))
            ),
            true => {}
            false => tracing::warn!("ANYBODY who can reach {addr} can control the {name}"),
        }
    } else if access.tls.is_none() && !is_local {
        let instead = format!("certificates ({})", kind.certificates());
        warn_unencrypted(&format!("Clients send the token to {addr}"), &instead);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_of_the_certificate_arguments_is_an_error() {
        let path = |given: bool| given.then(|| "x.pem".to_string());
        for given in 0..8 {
            let [ca, cert, key] = [1, 2, 4].map(|bit| given & bit != 0);
            let config = all_or_none("tls", path(ca), path(cert), path(key));
            match given {
                0 => assert!(config.unwrap().is_none()),
                7 => assert!(config.unwrap().is_some()),
                _ => {
                    let error = config.err().unwrap().to_string();
                    let missing = error.split("Missing: ").nth(1).unwrap();
                    for (name, given) in [("ca", ca), ("cert", cert), ("key", key)] {
                        let named = missing.contains(&format!("--tls-{name}"));
                        assert_eq!(named, !given, "{error}");
                    }
                }
            }
        }
    }

    #[test]
    fn local_agents_are_recognized() {
        for local in [
            "localhost:9090",
            "127.0.0.1:9090",
            "[::1]:9090",
            "127.1.2.3:1",
        ] {
            assert!(is_local(local), "{local}");
        }
        for remote in [
            "agent:9090",
            "10.0.0.2:9090",
            "[2001:db8::1]:9090",
            "localhost.example:1",
        ] {
            assert!(!is_local(remote), "{remote}");
        }
    }
}
