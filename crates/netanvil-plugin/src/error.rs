//! Plugin error types.

#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("WASM error: {0}")]
    Wasm(String),

    #[error("Lua error: {0}")]
    Lua(String),

    #[error("Rhai error: {0}")]
    Rhai(String),

    #[error("V8/JS error: {0}")]
    V8(String),

    #[error("Python error: {0}")]
    Python(String),

    #[error("{call} took longer than the limit of {limit:?}")]
    TimeLimit {
        call: &'static str,
        limit: std::time::Duration,
    },

    #[error("plugin returned invalid response: {0}")]
    InvalidResponse(String),

    #[error("plugin initialization failed: {0}")]
    Init(String),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

impl From<PluginError> for netanvil_types::GenerateError {
    fn from(error: PluginError) -> Self {
        Self(shorten(error))
    }
}

pub type Result<T> = std::result::Result<T, PluginError>;

/// Plugins write parts of the messages, and those can be of any size.
const MAX_MESSAGE_BYTES: usize = 1000;

/// The start of a message.
pub fn shorten(message: impl std::fmt::Display) -> String {
    use std::fmt::Write;

    /// Stops the formatting when it is full.
    struct Start(String);

    impl Write for Start {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let mut len = s.len().min(MAX_MESSAGE_BYTES - self.0.len());
            while !s.is_char_boundary(len) {
                len -= 1;
            }
            self.0.push_str(&s[..len]);
            if len == s.len() {
                Ok(())
            } else {
                Err(std::fmt::Error)
            }
        }
    }

    let mut start = Start(String::new());
    if write!(start, "{message}").is_err() {
        start.0.push_str("...");
    }
    start.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_messages_are_cut() {
        assert_eq!(shorten("short"), "short");
        let whole = "x".repeat(MAX_MESSAGE_BYTES);
        assert_eq!(shorten(&whole), whole);
        assert_eq!(shorten(format!("{whole}y")), format!("{whole}..."));
        // Never in the middle of a character.
        let cut = shorten("\u{20ac}".repeat(100_000));
        assert_eq!(cut.len(), 999 + 3);
    }
}
