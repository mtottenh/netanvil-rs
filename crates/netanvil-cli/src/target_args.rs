//! Options for connecting to the target.

use std::time::Duration;

use anyhow::Result;

use netanvil_types::parse::{format_duration, parse_duration};
use netanvil_types::{
    ConnectionConfig, ConnectionPolicy, CountDistribution, DnsMode, HttpProtocolConfig,
    HttpVersion, InFlightCap, Secret, TlsClientConfig,
};

use crate::parsing::{distribution, parse_bandwidth, parse_http_version, ConnectionPolicyName};
use crate::test_args::default_by_protocol;

const PERSISTENT_RATIO: f64 = 0.7;

fn help_for_timeout() -> String {
    let default = default_by_protocol(|p| Some(format_duration(p.default_request_timeout)));
    format!("Limit on a whole request [default: {default}]")
}

fn help_for_connect_timeout() -> String {
    let default = format_duration(HttpProtocolConfig::default().connect_timeout);
    format!(
        "Limit on opening an HTTP connection: name resolution, TCP connect and TLS handshake \
         together [default: {default}]"
    )
}

fn help_for_max_connections() -> String {
    let default = default_by_protocol(|p| {
        p.default_max_connections.map(|n| match n {
            0 => "unlimited".into(),
            n => n.to_string(),
        })
    });
    format!(
        "Connections per core and target. Further requests wait for one, and the wait counts as \
         latency. 0 = unlimited [default: {default}]"
    )
}

fn help_for_max_in_flight() -> String {
    let (least, most) = InFlightCap::AUTO.into_inner();
    format!(
        "Maximum concurrent requests per core: \"auto\", \"unlimited\" or a number. Requests \
         beyond the limit are dropped and counted. Auto allows for the rate and timeout, between \
         {least} and {most}"
    )
}

fn help_for_persistent_ratio() -> String {
    format!(
        "For the mixed policy: fraction of requests that reuse connections (0.0-1.0) [default: \
         {PERSISTENT_RATIO}]"
    )
}

/// For all protocols.
#[derive(clap::Args)]
#[command(next_help_heading = "Connections to the target")]
pub struct LimitArgs {
    #[arg(long, value_parser = parse_duration, help = help_for_timeout())]
    pub timeout: Option<Duration>,

    #[arg(long, default_value = "auto", help = help_for_max_in_flight())]
    pub max_in_flight: InFlightCap,
}

/// For the protocols that have connections.
#[derive(clap::Args)]
#[command(next_help_heading = "Connections to the target")]
pub struct ConnectionArgs {
    #[arg(long, help = help_for_max_connections())]
    max_connections: Option<usize>,

    /// When connections are used again: "keepalive" (always), "always-new" (a
    /// connection per request), "no-reuse" (the same, but the old ones stay
    /// open), or "mixed"
    #[arg(long, default_value = "keepalive")]
    connection_policy: ConnectionPolicyName,

    #[arg(long, help = help_for_persistent_ratio())]
    persistent_ratio: Option<f64>,

    /// For the mixed policy: how many requests a connection is used for.
    /// "fixed:100", "uniform:50,200" or "normal:100,20" (mean, stddev)
    /// [default: unlimited]
    #[arg(long, value_parser = distribution::<u32>)]
    conn_lifetime: Option<CountDistribution>,

    /// Open connections with TCP Fast Open: the first request, or with TLS the
    /// start of the handshake, leaves together with the SYN if the target has
    /// handed out a cookie before
    #[arg(long)]
    tcp_fast_open: bool,
}

/// How HTTP connects.
#[derive(clap::Args)]
#[command(next_help_heading = "Connections to the target")]
pub struct HttpClientArgs {
    /// HTTP version: "1.1", "2" (over TLS), "2c" (without TLS), or "auto" to
    /// let the server choose
    #[arg(long, default_value = "1.1", value_parser = parse_http_version)]
    http_version: HttpVersion,

    #[arg(long, value_parser = parse_duration, help = help_for_connect_timeout())]
    connect_timeout: Option<Duration>,

    /// Limit on receiving from HTTP targets in bits per second, like a slow
    /// modem: "56k", "1.5m" or a plain number
    #[arg(long, value_parser = parse_bandwidth)]
    bandwidth: Option<u64>,

    /// Addresses of an HTTP target to use: "v4" or "v6" only, or "prefer-v4" or
    /// "prefer-v6" to try those first [default: as resolved]
    #[arg(long)]
    dns_mode: Option<DnsMode>,

    /// PEM file with the CA certificates to trust for https:// targets instead
    /// of the system's
    #[arg(long, conflicts_with = "target_insecure")]
    target_ca: Option<String>,

    /// PEM file with a client certificate for https:// targets
    #[arg(long, requires = "target_key")]
    target_cert: Option<String>,

    /// PEM file with the private key of the client certificate
    #[arg(long, requires = "target_cert")]
    target_key: Option<String>,

    /// Name to send as SNI and to expect in the certificate of https:// targets
    /// instead of the host in the URL
    #[arg(long)]
    target_sni: Option<String>,

    /// Do not verify the certificates of https:// targets
    #[arg(long)]
    target_insecure: bool,

    /// Cipher suites for https:// targets, in OpenSSL syntax
    #[arg(long, value_name = "LIST")]
    target_ciphers: Option<String>,

    /// Make a full TLS handshake for every connection to https:// targets
    #[arg(long)]
    target_no_resumption: bool,
}

impl ConnectionArgs {
    pub fn build(self) -> ConnectionConfig {
        ConnectionConfig {
            max_connections: self.max_connections,
            connection_policy: match self.connection_policy {
                ConnectionPolicyName::KeepAlive => ConnectionPolicy::KeepAlive,
                ConnectionPolicyName::AlwaysNew => ConnectionPolicy::AlwaysNew,
                ConnectionPolicyName::NoReuse => ConnectionPolicy::NoReuse,
                ConnectionPolicyName::Mixed => ConnectionPolicy::Mixed {
                    persistent_ratio: self.persistent_ratio.unwrap_or(PERSISTENT_RATIO),
                    connection_lifetime: self.conn_lifetime,
                },
            },
            tcp_fast_open: self.tcp_fast_open,
        }
    }
}

impl HttpClientArgs {
    /// Files are read here, so that agents do not need them.
    pub fn apply(self, http: &mut HttpProtocolConfig) -> Result<()> {
        http.http_version = self.http_version;
        if let Some(connect_timeout) = self.connect_timeout {
            http.connect_timeout = connect_timeout;
        }
        http.bandwidth = self.bandwidth;
        http.dns_mode = self.dns_mode;

        let is_set = self.target_ca.is_some()
            || self.target_cert.is_some()
            || self.target_sni.is_some()
            || self.target_ciphers.is_some()
            || self.target_no_resumption
            || self.target_insecure;
        if is_set {
            let mut tls = TlsClientConfig {
                ca_cert: self.target_ca.map(Secret::from),
                client_cert: self.target_cert.map(Secret::from),
                client_key: self.target_key.map(Secret::from),
                sni_override: self.target_sni,
                verify_server: !self.target_insecure,
                cipher_list: self.target_ciphers,
                disable_session_resumption: self.target_no_resumption,
            };
            tls.embed_files().map_err(|e| {
                anyhow::anyhow!("invalid --target-ca, --target-cert or --target-key: {e}")
            })?;
            http.tls_client = Some(tls);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        connections: ConnectionArgs,

        #[command(flatten)]
        client: HttpClientArgs,
    }

    fn apply(args: &[&str]) -> Result<HttpProtocolConfig> {
        let args = [&["test"], args].concat();
        let args = Command::try_parse_from(args)?;
        let mut http = HttpProtocolConfig {
            connections: args.connections.build(),
            ..Default::default()
        };
        args.client.apply(&mut http)?;
        Ok(http)
    }

    #[test]
    fn nothing_changes_without_arguments() {
        assert_eq!(apply(&[]).unwrap(), HttpProtocolConfig::default());
    }

    #[test]
    fn connection_arguments() {
        let args = ["--connect-timeout", "250ms", "--max-connections", "7"];
        let http = apply(&args).unwrap();
        assert_eq!(http.connect_timeout, Duration::from_millis(250));
        assert_eq!(http.connections.max_connections, Some(7));
        let config = apply(&["--dns-mode", "prefer-v6"]).unwrap();
        assert!(matches!(config.dns_mode, Some(DnsMode::PreferV6)));
        assert!(!config.connections.tcp_fast_open);
        let config = apply(&["--tcp-fast-open"]).unwrap();
        assert!(config.connections.tcp_fast_open);
        assert!(apply(&["--dns-mode", "v5"]).is_err());
        assert!(apply(&["--connect-timeout", "soon"]).is_err());
    }

    #[test]
    fn connection_policies() {
        let policy = |args: &[&str]| {
            let args = [&["--connection-policy"], args].concat();
            apply(&args).map(|c| c.connections.connection_policy)
        };
        assert!(matches!(
            policy(&["always-new"]),
            Ok(ConnectionPolicy::AlwaysNew)
        ));
        let args = ["mixed", "--persistent-ratio", "0.5"];
        let args = [&args[..], &["--conn-lifetime", "fixed:100"]].concat();
        let Ok(ConnectionPolicy::Mixed {
            persistent_ratio,
            connection_lifetime,
        }) = policy(&args)
        else {
            panic!("not mixed");
        };
        assert_eq!(persistent_ratio, 0.5);
        assert_eq!(connection_lifetime, Some(CountDistribution::Fixed(100)));
        assert!(policy(&["sometimes"]).is_err());
        assert!(policy(&["mixed", "--conn-lifetime", "fixed:x"]).is_err());
    }

    #[test]
    fn tls_arguments_embed_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("-----BEGIN {name}-----")).unwrap();
            path.to_str().unwrap().to_owned()
        };
        let (ca, cert, key) = (file("CA"), file("CERT"), file("KEY"));
        let args = ["--target-ca", &ca, "--target-cert", &cert];
        let args = [&args[..], &["--target-key", &key, "--target-sni", "a.b"]].concat();
        let tls = apply(&args).unwrap().tls_client.unwrap();
        assert_eq!(
            tls.ca_cert.as_ref().map(Secret::reveal),
            Some("-----BEGIN CA-----")
        );
        assert_eq!(
            tls.client_cert.as_ref().map(Secret::reveal),
            Some("-----BEGIN CERT-----")
        );
        assert_eq!(
            tls.client_key.as_ref().map(Secret::reveal),
            Some("-----BEGIN KEY-----")
        );
        assert_eq!(tls.sni_override.as_deref(), Some("a.b"));
        assert!(tls.verify_server);
        // What is not a path stays as it is.
        let mut again = tls.clone();
        again.embed_files().unwrap();
        assert_eq!(again, tls);

        let tls = apply(&["--target-insecure"]).unwrap().tls_client.unwrap();
        assert!(!tls.verify_server);

        // Certificate and key only make sense together, and trusting a CA is
        // the opposite of not verifying.
        assert!(apply(&["--target-cert", &cert]).is_err());
        assert!(apply(&["--target-ca", &ca, "--target-insecure"]).is_err());
        assert!(apply(&["--target-ca", "/does/not/exist"]).is_err());

        // Neither what is no PEM file nor what is no file at all is repeated.
        let secret = "MIIEvQIBADANBgkqhkiG9w0B";
        let raw = dir.path().join("RAW");
        std::fs::write(&raw, secret).unwrap();
        for given in [raw.to_str().unwrap(), secret] {
            let args = ["--target-cert", &cert, "--target-key", given];
            let e = format!("{:#}", apply(&args).unwrap_err());
            assert!(e.contains("client key"), "{e}");
            assert!(!e.contains(secret), "{e}");
        }
    }
}
