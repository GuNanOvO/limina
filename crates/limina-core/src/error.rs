use std::fmt;

/// Errors shared by Limina crates.
#[derive(Debug)]
pub enum Error {
    /// Invalid or missing configuration.
    Config(String),
    /// Malformed or incompatible wire message.
    Protocol(String),
    /// Local I/O failure.
    Io(std::io::Error),
    /// Transport or authentication failure.
    Transport(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "config error: {msg}"),
            Self::Protocol(msg) => write!(f, "protocol error: {msg}"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Transport(msg) => write!(f, "transport error: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
