//! Text that must not end up in a log.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

/// A password, or something that may have a private key in it. It prints as
/// `[redacted]`, and the error about something else in its place does not repeat that.
///
/// It is written to JSON as it is, since agents need it. What is stored has nothing in
/// its place, see [`TestConfig::withhold_secrets`](crate::TestConfig::withhold_secrets).
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn reveal(&self) -> &str {
        &self.0
    }

    pub(crate) fn text_mut(&mut self) -> &mut String {
        &mut self.0
    }
}

impl<T: Into<String>> From<T> for Secret {
    fn from(text: T) -> Self {
        Self(text.into())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // serde quotes what it does not expect.
        let text = String::deserialize(deserializer);
        text.map(Self)
            .map_err(|_| serde::de::Error::custom("invalid value, expected a string"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_only_shown_on_request() {
        let secret = Secret::from("hunter2");
        assert_eq!(format!("{:?}", Some(&secret)), "Some([redacted])");
        assert_eq!(secret.reveal(), "hunter2");
        let json = serde_json::to_string(&secret).unwrap();
        assert_eq!(json, "\"hunter2\"");
        assert_eq!(serde_json::from_str::<Secret>(&json).unwrap(), secret);
        for wrong in ["4711", "[\"4711\"]", "{\"4711\": 1}", "null"] {
            let error = serde_json::from_str::<Secret>(wrong).unwrap_err();
            let error = error.to_string();
            assert!(error.contains("expected a string"), "{error}");
            assert!(!error.contains("4711"), "{error}");
        }
    }
}
