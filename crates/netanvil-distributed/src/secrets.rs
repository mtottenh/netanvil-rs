//! Keeping secrets off unencrypted connections to agents.

use netanvil_types::TestConfig;

/// Fails if sending `config` to agents would expose a secret in it.
///
/// `encrypted` says whether the connections to the agents use TLS. There is no
/// exception for agents on this machine: a proxy from the environment may
/// carry even those connections elsewhere.
pub fn check_secrets(config: &TestConfig, encrypted: bool) -> Result<(), String> {
    let tls = config.tls_client.as_ref();
    if !encrypted && tls.is_some_and(|tls| tls.has_private_key()) {
        return Err(
            "the private key for the target would be sent to the agents unencrypted".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::TlsClientConfig;

    #[test]
    fn private_keys_need_encryption() {
        let mut config = TestConfig::default();
        assert!(check_secrets(&config, false).is_ok());
        config.tls_client = Some(TlsClientConfig::default());
        assert!(check_secrets(&config, false).is_ok());
        config.tls_client = Some(TlsClientConfig {
            client_key: Some("-----BEGIN PRIVATE KEY-----".into()),
            ..Default::default()
        });
        assert!(check_secrets(&config, false).is_err());
        assert!(check_secrets(&config, true).is_ok());
    }
}
