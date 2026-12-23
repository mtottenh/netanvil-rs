//! Shared secrets.

use std::path::Path;

use subtle::ConstantTimeEq;

/// Shorter ones could be guessed.
const MIN_LENGTH: usize = 16;

/// A secret that a client has to know. Its value never appears in `Debug`
/// output, and there is no `Display`.
#[derive(Clone)]
pub struct Token(String);

impl Token {
    /// Check a secret. White space around it is not part of it.
    pub fn new(secret: &str) -> Result<Self, String> {
        let secret = secret.trim();
        if secret.is_empty() {
            return Err("the token is empty".into());
        }
        if secret.len() < MIN_LENGTH {
            return Err(format!("the token has less than {MIN_LENGTH} characters"));
        }
        // It has to fit in a header.
        if !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("the token has characters other than visible ASCII ones".into());
        }
        Ok(Self(secret.into()))
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let error = |e: String| format!("{}: {e}", path.display());
        let secret = std::fs::read_to_string(path).map_err(|e| error(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).map(|m| m.permissions().mode());
            if mode.is_ok_and(|mode| mode & 0o004 != 0) {
                tracing::warn!("every user of this machine can read the token in {path:?}");
            }
        }
        Self::new(&secret).map_err(error)
    }

    /// The secret in this file, or else in this environment variable. A variable
    /// that is set to nothing is a mistake, and not the same as none.
    pub fn from_file_or_env(file: Option<&Path>, variable: &str) -> Result<Option<Self>, String> {
        if let Some(path) = file {
            return Self::from_file(path).map(Some);
        }
        match std::env::var(variable) {
            Ok(secret) => Self::new(&secret)
                .map(Some)
                .map_err(|e| format!("{variable}: {e}")),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(format!("{variable}: not text")),
        }
    }

    /// Takes the same time wherever the first difference is.
    pub fn matches(&self, given: &str) -> bool {
        self.0.as_bytes().ct_eq(given.as_bytes()).into()
    }

    /// The secret itself, to be sent to a server.
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token([hidden])")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = "an-example-and-not-a-secret";

    #[test]
    fn unusable_tokens_are_refused_without_repeating_them() {
        for bad in [
            "",
            " \n",
            "short",
            "with a space inside it",
            "ümlaut-ümlaut-ümlaut",
        ] {
            let error = Token::new(bad).unwrap_err();
            assert!(
                bad.trim().is_empty() || !error.contains(bad.trim()),
                "{error}"
            );
        }
        assert!(Token::new(&format!("{EXAMPLE}\n"))
            .unwrap()
            .matches(EXAMPLE));
    }

    #[test]
    fn only_the_whole_token_matches() {
        let token = Token::new(EXAMPLE).unwrap();
        assert!(token.matches(EXAMPLE));
        for other in ["", "an-example", "an-example-and-not-a-secreT"] {
            assert!(!token.matches(other));
        }
        assert!(!token.matches(&format!("{EXAMPLE}x")));
    }

    #[test]
    fn a_token_is_not_shown() {
        let shown = format!("{:?}", Some(Token::new(EXAMPLE).unwrap()));
        assert_eq!(shown, "Some(Token([hidden]))");
    }

    #[test]
    fn a_file_is_preferred_and_errors_name_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let read = |file| Token::from_file_or_env(file, "NETANVIL_TEST_UNSET");
        assert!(read(None).unwrap().is_none());
        assert!(read(Some(&path)).unwrap_err().contains("token: "));
        std::fs::write(&path, "").unwrap();
        assert!(read(Some(&path)).unwrap_err().contains("is empty"));
        std::fs::write(&path, format!("{EXAMPLE}\n")).unwrap();
        assert!(read(Some(&path)).unwrap().unwrap().matches(EXAMPLE));
    }
}
