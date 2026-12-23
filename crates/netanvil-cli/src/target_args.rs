//! Options for connecting to the target, shared by `test` and `leader`.

use anyhow::{Context, Result};

use netanvil_types::{ConnectionConfig, DnsMode, TestConfig, TlsClientConfig};

use crate::parsing::parse_duration;

#[derive(clap::Args)]
#[command(next_help_heading = "Connections to the target")]
pub struct TargetArgs {
    /// Limit on opening an HTTP connection: name resolution, TCP connect and
    /// TLS handshake together [default: 5s]
    #[arg(long)]
    connect_timeout: Option<String>,

    /// Connections per core and target. Further requests wait for one, and the
    /// wait counts as latency. 0 = unlimited [default: unlimited for HTTP, 100
    /// for TCP and Redis]
    #[arg(long)]
    max_connections: Option<usize>,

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
}

impl TargetArgs {
    /// Files are read here, so that agents do not need them.
    pub fn apply(self, config: &mut TestConfig) -> Result<()> {
        let connections = &mut config.connections;
        connections.connect_timeout = match self.connect_timeout {
            Some(s) => parse_duration(&s).context("invalid --connect-timeout")?,
            None => ConnectionConfig::default().connect_timeout,
        };
        connections.max_connections_per_core = self.max_connections;
        connections.dns_mode = self.dns_mode;

        let is_set = self.target_ca.is_some()
            || self.target_cert.is_some()
            || self.target_sni.is_some()
            || self.target_insecure;
        if is_set {
            let mut tls = TlsClientConfig {
                ca_cert: self.target_ca,
                client_cert: self.target_cert,
                client_key: self.target_key,
                sni_override: self.target_sni,
                verify_server: !self.target_insecure,
                ..Default::default()
            };
            tls.embed_files().map_err(|e| {
                anyhow::anyhow!("invalid --target-ca, --target-cert or --target-key: {e}")
            })?;
            config.tls_client = Some(tls);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::time::Duration;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        target: TargetArgs,
    }

    fn apply(args: &[&str]) -> Result<TestConfig> {
        let args = [&["test"], args].concat();
        let mut config = TestConfig::default();
        Command::try_parse_from(args)?.target.apply(&mut config)?;
        Ok(config)
    }

    #[test]
    fn nothing_changes_without_arguments() {
        let config = apply(&[]).unwrap();
        let expected = TestConfig::default();
        assert_eq!(format!("{config:?}"), format!("{expected:?}"));
    }

    #[test]
    fn connection_arguments() {
        let args = ["--connect-timeout", "250ms", "--max-connections", "7"];
        let connections = apply(&args).unwrap().connections;
        assert_eq!(connections.connect_timeout, Duration::from_millis(250));
        assert_eq!(connections.max_connections_per_core, Some(7));
        let config = apply(&["--dns-mode", "prefer-v6"]).unwrap();
        assert!(matches!(
            config.connections.dns_mode,
            Some(DnsMode::PreferV6)
        ));
        assert!(apply(&["--dns-mode", "v5"]).is_err());
        assert!(apply(&["--connect-timeout", "soon"]).is_err());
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
        assert_eq!(tls.ca_cert.as_deref(), Some("-----BEGIN CA-----"));
        assert_eq!(tls.client_cert.as_deref(), Some("-----BEGIN CERT-----"));
        assert_eq!(tls.client_key.as_deref(), Some("-----BEGIN KEY-----"));
        assert_eq!(tls.sni_override.as_deref(), Some("a.b"));
        assert!(tls.verify_server);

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
