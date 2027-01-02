//! Error taxonomy. The CLI turns these into its documented exit codes.

use thiserror::Error;

pub type Result<T> = std::result::Result<T, ArkError>;

#[derive(Debug, Error)]
pub enum ArkError {
    /// Malformed or unsupported input found while reading an archive.
    #[error("{0}")]
    Message(String),
    /// The server answered a Range request with something other than 206.
    #[error("{0}")]
    RangeUnsupported(String),
    /// The server sent 206, but not for the bytes that were asked for.
    #[error("{0}")]
    RangeIgnored(String),
    /// A non-206 status in the middle of a session, or a link that is gone or forbidden.
    #[error("{message}")]
    HttpStatus { status: u16, message: String },
    /// The connection closed before the whole range arrived.
    #[error("truncated range response (wanted {wanted} bytes, got {got})")]
    Truncated { wanted: usize, got: usize },
    /// The download was cancelled by the user; partial output has been removed.
    #[error("download cancelled")]
    Cancelled,
    #[error("network error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
}

impl ArkError {
    pub fn msg(text: impl Into<String>) -> Self {
        Self::Message(text.into())
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Http(_) | Self::Truncated { .. } => true,
            Self::HttpStatus { status, .. } => matches!(status, 429 | 500 | 502 | 503 | 504),
            _ => false,
        }
    }

    pub fn is_network(&self) -> bool {
        matches!(self, Self::Http(_) | Self::Truncated { .. } | Self::HttpStatus { .. })
    }

    pub fn is_range(&self) -> bool {
        matches!(self, Self::RangeUnsupported(_) | Self::RangeIgnored(_))
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}
