/// What to do if a process may open too few files.
pub const MORE_FILES: &str =
    "Raise the hard limit on open files (LimitNOFILE= of a systemd service, \
     --ulimit nofile= of a container, or /etc/security/limits.conf)";

/// Errors that can occur in the netanvil-rs framework.
#[derive(Debug, thiserror::Error)]
pub enum NetAnvilError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("HTTP error: {0}")]
    Http(String),

    #[error("request timeout")]
    Timeout,

    #[error("channel error: {0}")]
    Channel(String),

    /// A worker or the timer thread failed, so the measurements are unusable.
    #[error("engine failure: {0}")]
    Engine(String),

    /// A stop command came so early that there is no result.
    #[error("stopped before the test started")]
    StoppedEarly,

    #[error("{0}")]
    Other(String),
}

/// Result type alias for netanvil-rs operations.
pub type Result<T> = std::result::Result<T, NetAnvilError>;
