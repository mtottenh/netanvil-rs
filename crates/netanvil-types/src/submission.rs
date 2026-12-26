//! What a test may contain that was not written by the user of this machine.
//!
//! Somebody who may submit a test to an agent or a leader decides what is sent,
//! but must not choose files on that machine. [`SubmissionPolicy::check`] goes
//! through all fields.

use std::path::{Path, PathBuf};

use crate::config::{
    ConnectionConfig, DnsProtocolConfig, EventLogOutput, HttpProtocolConfig, ProtocolConfig,
    RedisProtocolConfig, TcpProtocolConfig, TlsClientConfig, UdpProtocolConfig,
};
use crate::{NetAnvilError, Result, Secret, TestConfig};

/// What the operator allows in submitted tests.
#[derive(Debug, Clone)]
pub struct SubmissionPolicy {
    /// Where tests may create files. `None`: nowhere.
    artifact_dir: Option<PathBuf>,
    /// Who asks for the external metrics of a test.
    metrics: Metrics,
    /// Whether event logs are written here, and not by agents, which have rules
    /// of their own.
    logs_events: bool,
    /// Whether results are compared with the criteria of the test.
    judges: bool,
}

#[derive(Debug, Clone, Copy)]
enum Metrics {
    /// This node.
    Node,
    /// This leader.
    Leader,
    /// Nobody: tests cannot have any.
    Refused,
}

fn refuse<T>(message: String) -> Result<T> {
    Err(NetAnvilError::Config(message))
}

impl SubmissionPolicy {
    /// For tests that this machine runs itself.
    pub fn for_agent(artifact_dir: Option<PathBuf>) -> Self {
        Self {
            artifact_dir,
            metrics: Metrics::Node,
            logs_events: true,
            judges: false,
        }
    }

    /// For tests that a leader passes on.
    pub fn for_leader(artifact_dir: Option<PathBuf>, allow_metrics_url: bool) -> Self {
        Self {
            artifact_dir,
            metrics: match allow_metrics_url {
                true => Metrics::Leader,
                false => Metrics::Refused,
            },
            logs_events: false,
            judges: true,
        }
    }

    /// Whether a submitted test may be run here.
    pub fn check(&self, config: &TestConfig) -> Result<()> {
        // Without `..`, so that a new field needs a decision. The comments say
        // why the others cannot select anything on this machine.
        let TestConfig {
            external_metrics,
            event_log,
            control_trace,
            protocol,

            // Where the requests go is up to the submitter.
            targets: _,
            // The code itself. What it may do is up to the plugin runtime.
            plugin: _,
            // Numbers and switches.
            duration: _,
            rate: _,
            scheduler: _,
            cores: _,
            timeout: _,
            max_in_flight: _,
            control_interval: _,
            warmup: _,
            max_requests: _,
            max_errors: _,
            max_refused: _,
            drain_timeout: _,
            spin: _,
            max_bytes: _,
            criteria,
        } = config;

        if !self.judges && !criteria.is_empty() {
            return refuse(
                "an agent does not check criteria; submit the test to a leader, or compare the \
                 result yourself"
                    .into(),
            );
        }

        // The field is a name that is looked up in the answer.
        if let Some(source) = external_metrics {
            match self.metrics {
                Metrics::Node => drop(source.url_for_node()?),
                Metrics::Leader => source.check()?,
                Metrics::Refused => {
                    return refuse(
                        "external metrics are not allowed in tests for this service".into(),
                    )
                }
            }
        }
        if let Some(name) = control_trace {
            self.artifact("control_trace", name)?;
        }
        if let Some(EventLogOutput {
            output_dir,
            sample_rate: _,
        }) = event_log
        {
            match self.logs_events {
                true => drop(self.artifact("event_log.output_dir", output_dir)?),
                false => check_name("event_log.output_dir", output_dir)?,
            }
        }
        // Numbers and switches, of every protocol that has them.
        let (None
        | Some(ConnectionConfig {
            max_connections: _,
            connection_policy: _,
            tcp_fast_open: _,
        })) = protocol.connections();
        match protocol {
            ProtocolConfig::Http(http) => check_http(http),
            // What to send, and numbers and switches for sending it. None is a
            // name of something on this machine.
            ProtocolConfig::Tcp(TcpProtocolConfig {
                mode: _,
                payload: _,
                framing: _,
                request_size: _,
                response_size: _,
                expect_response: _,
                max_response_bytes: _,
                latency_us: _,
                error_rate: _,
                connections: _,
            })
            | ProtocolConfig::Udp(UdpProtocolConfig {
                payload: _,
                expect_response: _,
                matching: _,
                max_sockets: _,
                loss_timeout: _,
            })
            | ProtocolConfig::Dns(DnsProtocolConfig {
                domains: _,
                query_type: _,
                recursion: _,
            })
            | ProtocolConfig::Redis(RedisProtocolConfig {
                password: _,
                db: _,
                command: _,
                args: _,
                connections: _,
            }) => Ok(()),
        }
    }

    /// Create the files that a checked test is about to write, and put their
    /// paths in its configuration.
    ///
    /// Each has to be new. The test then opens what was created here, so it
    /// cannot replace a file or follow a link. Keep what is returned until the
    /// test has ended.
    pub fn create_artifacts(&self, config: &mut TestConfig) -> Result<Artifacts> {
        let mut artifacts = Artifacts::default();
        if let Some(name) = &mut config.control_trace {
            let path = self.artifact("control_trace", name)?;
            let mut new = std::fs::OpenOptions::new();
            let created = new.write(true).create_new(true).open(&path).map(drop);
            artifacts.file = created.is_ok().then(|| path.clone());
            *name = created_path("control_trace", name, &path, created)?;
        }
        if let Some(log) = config.event_log.as_mut().filter(|_| self.logs_events) {
            let name = &mut log.output_dir;
            let path = self.artifact("event_log.output_dir", name)?;
            let created = std::fs::create_dir(&path);
            artifacts.dir = created.is_ok().then(|| path.clone());
            *name = created_path("event_log.output_dir", name, &path, created)?;
        }
        Ok(artifacts)
    }

    /// Where a test may write under this name.
    fn artifact(&self, field: &str, name: &str) -> Result<PathBuf> {
        let Some(dir) = &self.artifact_dir else {
            return refuse(format!(
                "{field}: submitted tests cannot write files here, \
                 because this service was started without --artifact-dir"
            ));
        };
        check_name(field, name)?;
        Ok(dir.join(name))
    }
}

/// What was created for a test. If nothing was written to it by the time this is
/// dropped, the test has not started, and nothing is left that would be in the
/// way of another attempt.
#[derive(Debug, Default)]
#[must_use]
pub struct Artifacts {
    file: Option<PathBuf>,
    dir: Option<PathBuf>,
}

impl Drop for Artifacts {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            if std::fs::symlink_metadata(file).is_ok_and(|m| m.is_file() && m.len() == 0) {
                let _ = std::fs::remove_file(file);
            }
        }
        if let Some(dir) = &self.dir {
            // Fails if there is something in it.
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn check_name(field: &str, name: &str) -> Result<()> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let is_name = name.starts_with(|c: char| c != '.' && allowed(c))
        && name.chars().all(allowed)
        && name.len() <= 200;
    if !is_name {
        return refuse(format!(
            "{field} has to be the name of a new file in the directory for such files, \
             with only letters, digits, '.', '_' and '-', but is {name:?}"
        ));
    }
    Ok(())
}

fn created_path(
    field: &str,
    name: &str,
    path: &Path,
    created: std::io::Result<()>,
) -> Result<String> {
    match (created, path.to_str()) {
        (Ok(()), Some(path)) => Ok(path.into()),
        (Ok(()), None) => refuse("--artifact-dir is not valid UTF-8".into()),
        (Err(e), _) if e.kind() == std::io::ErrorKind::AlreadyExists => refuse(format!(
            "{field}: {name:?} exists already on the machine that would write it; \
             use another name, or have it moved away there"
        )),
        (Err(e), _) => refuse(format!("{field}: cannot create {name:?}: {e}")),
    }
}

/// The only options of a protocol that can name files.
fn check_http(http: &HttpProtocolConfig) -> Result<()> {
    let HttpProtocolConfig {
        tls_client,

        // Sent as they are.
        method: _,
        headers: _,
        body: _,
        // Names that are looked up in responses.
        tracked_response_headers: _,
        response_signal_headers: _,
        // Numbers and switches.
        error_threshold: _,
        http_version: _,
        connect_timeout: _,
        connections: _,
        dns_mode: _,
        bandwidth: _,
        check_md5: _,
        health_sample_rate: _,
    } = http;
    let Some(tls) = tls_client else {
        return Ok(());
    };
    let TlsClientConfig {
        client_cert,
        client_key,
        ca_cert,
        verify_server: _,
        sni_override: _,
        cipher_list: _,
        disable_session_resumption: _,
    } = tls;
    check_pem("tls_client.client_cert", client_cert)?;
    check_pem("tls_client.client_key", client_key)?;
    check_pem("tls_client.ca_cert", ca_cert)
}

/// Certificates and keys have to be part of the test.
fn check_pem(field: &str, source: &Option<Secret>) -> Result<()> {
    match source {
        Some(source) if !TlsClientConfig::is_inline_pem(source.reveal()) => refuse(format!(
            "{field} has to be PEM text, as submitted tests cannot name files"
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MetricsSource;

    fn trace(name: &str) -> TestConfig {
        TestConfig {
            control_trace: Some(name.into()),
            ..Default::default()
        }
    }

    fn event_log(name: &str) -> TestConfig {
        TestConfig {
            event_log: Some(EventLogOutput {
                output_dir: name.into(),
                sample_rate: 1.0,
            }),
            ..Default::default()
        }
    }

    /// Nobody would tell whether the test has passed.
    #[test]
    fn agents_refuse_criteria() {
        let config = TestConfig {
            criteria: vec!["rps > 5".parse().unwrap()],
            ..Default::default()
        };
        let refused = SubmissionPolicy::for_agent(None).check(&config);
        assert!(refused.unwrap_err().to_string().contains("criteria"));
        SubmissionPolicy::for_leader(None, true)
            .check(&config)
            .unwrap();
    }

    #[test]
    fn files_need_a_directory_and_a_plain_name() {
        let nowhere = SubmissionPolicy::for_agent(None);
        let dir = SubmissionPolicy::for_agent(Some("/somewhere".into()));
        assert!(nowhere.check(&TestConfig::default()).is_ok());
        for test in [trace, event_log] {
            let error = nowhere.check(&test("run-1")).unwrap_err().to_string();
            assert!(error.contains("--artifact-dir"), "{error}");
            assert!(dir.check(&test("run-1_a.jsonl")).is_ok());
            let long = "x".repeat(201);
            for bad in [
                "", ".", "..", ".hidden", "../up", "a/b", "/etc/x", "a\\b", "a\0", "ä", "a b",
                &long,
            ] {
                assert!(dir.check(&test(bad)).is_err(), "{bad:?}");
            }
        }
    }

    #[test]
    fn artifacts_are_new_and_inside_the_directory() {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("artifacts");
        std::fs::create_dir(&dir).unwrap();
        let outside = parent.path().join("outside");
        for link in ["link", "dangling"] {
            let target = match link {
                "link" => outside.clone(),
                _ => parent.path().join("missing"),
            };
            std::os::unix::fs::symlink(target, dir.join(link)).unwrap();
        }
        std::fs::write(&outside, "precious").unwrap();
        std::fs::write(dir.join("old"), "precious").unwrap();

        let policy = SubmissionPolicy::for_agent(Some(dir.clone()));
        for test in [trace, event_log] {
            for taken in ["old", "link", "dangling"] {
                assert!(policy.create_artifacts(&mut test(taken)).is_err());
            }
        }
        assert_eq!(std::fs::read(&outside).unwrap(), b"precious");
        assert_eq!(std::fs::read(dir.join("old")).unwrap(), b"precious");
        assert!(!parent.path().join("missing").exists());

        let mut config = TestConfig {
            event_log: event_log("events").event_log,
            ..trace("trace")
        };
        let _artifacts = policy.create_artifacts(&mut config).unwrap();
        assert_eq!(config.control_trace.as_deref(), dir.join("trace").to_str());
        let log = config.event_log.unwrap().output_dir;
        assert!(dir.join("trace").is_file() && Path::new(&log).is_dir());
        assert!(policy.create_artifacts(&mut trace("trace")).is_err());
    }

    #[test]
    fn what_a_test_did_not_use_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SubmissionPolicy::for_agent(Some(dir.path().into()));
        let test = || TestConfig {
            event_log: event_log("events").event_log,
            ..trace("trace")
        };
        let exist = || ["trace", "events"].map(|name| dir.path().join(name).exists());
        drop(policy.create_artifacts(&mut test()).unwrap());
        assert_eq!(exist(), [false, false]);
        // Neither remains if only one can be created.
        std::fs::create_dir(dir.path().join("events")).unwrap();
        assert!(policy.create_artifacts(&mut test()).is_err());
        assert_eq!(exist(), [false, true]);
        std::fs::remove_dir(dir.path().join("events")).unwrap();

        let used = policy.create_artifacts(&mut test()).unwrap();
        std::fs::write(dir.path().join("trace"), "x").unwrap();
        std::fs::write(dir.path().join("events/1"), "x").unwrap();
        drop(used);
        assert_eq!(exist(), [true, true]);
    }

    /// The agents create it, each in its own directory.
    #[test]
    fn a_leader_passes_the_name_of_an_event_log_on() {
        let dir = tempfile::tempdir().unwrap();
        for own in [None, Some(dir.path().to_path_buf())] {
            let leader = SubmissionPolicy::for_leader(own, true);
            assert!(leader.check(&event_log("../up")).is_err());
            let mut config = event_log("events");
            leader.check(&config).unwrap();
            let _artifacts = leader.create_artifacts(&mut config).unwrap();
            assert_eq!(config.event_log.unwrap().output_dir, "events");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn certificates_are_part_of_the_test() {
        let policy = SubmissionPolicy::for_agent(Some("/somewhere".into()));
        let set: [fn(&mut TlsClientConfig, String); 3] = [
            |tls, s| tls.client_cert = Some(s.into()),
            |tls, s| tls.client_key = Some(s.into()),
            |tls, s| tls.ca_cert = Some(s.into()),
        ];
        for set in set {
            let with = |source: &str| {
                let mut tls = TlsClientConfig::default();
                set(&mut tls, source.into());
                TestConfig {
                    protocol: ProtocolConfig::Http(HttpProtocolConfig {
                        tls_client: Some(tls),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            };
            assert!(policy.check(&with("/etc/ssl/private/key.pem")).is_err());
            assert!(policy.check(&with("-----BEGIN CERTIFICATE-----\n")).is_ok());
        }
    }

    #[test]
    fn metrics_urls_are_for_the_web() {
        let with = |url: &str| TestConfig {
            external_metrics: Some(MetricsSource {
                url: url.into(),
                field: "load".into(),
            }),
            ..Default::default()
        };
        let agent = SubmissionPolicy::for_agent(None);
        let leader = SubmissionPolicy::for_leader(None, true);
        let strict = SubmissionPolicy::for_leader(None, false);
        for (url, by_agent, by_leader) in [
            ("http://127.0.0.1/load", true, true),
            ("http://me@127.0.0.1/load", false, true),
            ("https://target.example/load", false, true),
            ("file:///etc/hostname", false, false),
            ("load", false, false),
        ] {
            assert_eq!(agent.check(&with(url)).is_ok(), by_agent, "{url}");
            assert_eq!(leader.check(&with(url)).is_ok(), by_leader, "{url}");
            assert!(strict.check(&with(url)).is_err());
        }
    }
}
