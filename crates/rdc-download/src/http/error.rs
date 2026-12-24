//! Failures of the internal HTTP engine.

use std::error::Error as _;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use reqwest::StatusCode;

use crate::engine::CANCELLED_MESSAGE;

/// Why a transfer (or one attempt of a chunk) failed; the message is shown to the user.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TransferError {
    #[error(
        "Response status code does not indicate success: {} ({}).",
        .status.as_u16(),
        .status.canonical_reason().unwrap_or("Unknown")
    )]
    Status {
        status: StatusCode,
        /// The wait the server asked for, zero when it did not.
        retry_after: Duration,
    },
    // The message already carries the causes, so they are not repeated as a source.
    #[error("{}", describe(.0))]
    Http(reqwest::Error),
    #[error("No data was received for {} ms.", .0.as_millis())]
    ReadTimeout(Duration),
    #[error("The server did not respond within {} ms.", .0.as_millis())]
    HeaderTimeout(Duration),
    #[error("The download ended prematurely: received {received} of {expected} bytes of a chunk.")]
    Incomplete { received: u64, expected: u64 },
    #[error("The server sent {actual} bytes instead of the file of {expected} bytes.")]
    WrongSize { expected: u64, actual: u64 },
    #[error("The server ignored the requested byte range.")]
    RangeIgnored,
    #[error(
        "The server sent the wrong byte range: asked from byte {offset}, got {}.",
        .content_range.as_deref().unwrap_or("no Content-Range")
    )]
    RangeMismatch {
        offset: u64,
        content_range: Option<String>,
    },
    #[error("The file changed on the server during the download.")]
    FileChanged,
    #[error(transparent)]
    ProviderSize(#[from] crate::VerifyFileSizeError),
    #[error("The download was interrupted: {0}")]
    Interrupted(String),
    #[error("Invalid proxy server {proxy}: {}", describe(.error))]
    Proxy {
        proxy: String,
        error: reqwest::Error,
    },
    #[error("Invalid bind address {0:?}: it is not an IP address.")]
    InvalidBindAddress(String),
    #[error("Unable to write {}: {source}", .path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{CANCELLED_MESSAGE}")]
    Cancelled,
}

/// Links carry access tokens, and this message is stored, shown and logged.
impl From<reqwest::Error> for TransferError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

impl TransferError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Whether the failure is a passing transport or server condition worth another try.
    pub(crate) fn is_transient(&self) -> bool {
        match self {
            Self::Status { status, .. } => is_transient_status(*status),
            Self::Http(error) => {
                !error.is_builder() && error.status().is_none_or(is_transient_status)
            }
            Self::ReadTimeout(_) | Self::HeaderTimeout(_) => true,
            Self::Incomplete { .. }
            | Self::WrongSize { .. }
            | Self::RangeIgnored
            | Self::RangeMismatch { .. }
            | Self::FileChanged
            | Self::ProviderSize(_)
            | Self::Proxy { .. }
            | Self::InvalidBindAddress(_)
            | Self::Io { .. }
            | Self::Interrupted(_)
            | Self::Cancelled => false,
        }
    }

    /// Whether a chunk may retry after this failure (given it can continue where it stopped).
    pub(crate) fn is_retryable(&self) -> bool {
        self.is_transient() || matches!(self, Self::Incomplete { .. } | Self::WrongSize { .. })
    }

    /// Whether the server refuses the address: a signed one may have expired.
    pub(crate) fn is_refusal(&self) -> bool {
        matches!(self, Self::Status { status, .. } if matches!(status.as_u16(), 401 | 403 | 404 | 410))
    }

    /// Whether the data received before this failure is still good, so a later attempt may
    /// continue it.
    pub(crate) fn spares_data(&self) -> bool {
        match self {
            Self::Status { .. }
            | Self::Http(_)
            | Self::ReadTimeout(_)
            | Self::HeaderTimeout(_)
            | Self::Incomplete { .. }
            | Self::WrongSize { .. }
            | Self::ProviderSize(_)
            | Self::Proxy { .. }
            | Self::InvalidBindAddress(_)
            | Self::Cancelled => true,
            Self::RangeIgnored
            | Self::RangeMismatch { .. }
            | Self::FileChanged
            | Self::Interrupted(_)
            | Self::Io { .. } => false,
        }
    }

    /// How long the server asked to wait before the next request; zero when it did not.
    pub(crate) fn retry_after(&self) -> Duration {
        match self {
            Self::Status { retry_after, .. } => *retry_after,
            _ => Duration::ZERO,
        }
    }
}

/// Statuses that signal overload, throttling, a failing server or a redirect rather than a
/// permanent refusal.
pub(crate) fn is_transient_status(status: StatusCode) -> bool {
    matches!(
        status.as_u16(),
        300..=303 | 307 | 308 | 408 | 428 | 429 | 500 | 502..=504
    )
}

/// Joins an error and its sources into one line.
fn describe(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(status: StatusCode) -> TransferError {
        TransferError::Status {
            status,
            retry_after: Duration::ZERO,
        }
    }

    #[test]
    fn status_message_names_code_and_reason() {
        assert_eq!(
            status(StatusCode::NOT_FOUND).to_string(),
            "Response status code does not indicate success: 404 (Not Found)."
        );
    }

    #[test]
    fn overload_statuses_are_transient_and_client_errors_are_not() {
        for code in [408, 428, 429, 500, 502, 503, 504, 301, 302, 307] {
            let status = StatusCode::from_u16(code).expect("status");
            assert!(is_transient_status(status), "code {code}");
        }
        for code in [400, 401, 403, 404, 416, 501, 505] {
            let status = StatusCode::from_u16(code).expect("status");
            assert!(!is_transient_status(status), "code {code}");
        }
    }

    #[test]
    fn incomplete_chunks_are_retried_but_not_transient() {
        let error = TransferError::Incomplete {
            received: 1,
            expected: 2,
        };
        assert!(error.is_retryable());
        assert!(!error.is_transient());
        assert!(TransferError::ReadTimeout(Duration::from_secs(1)).is_retryable());
        assert!(status(StatusCode::SERVICE_UNAVAILABLE).is_transient());
        assert!(!status(StatusCode::NOT_FOUND).is_retryable());
        assert!(!TransferError::Cancelled.is_retryable());
    }

    #[test]
    fn cancellation_uses_the_cancelled_message() {
        assert_eq!(TransferError::Cancelled.to_string(), CANCELLED_MESSAGE);
    }
}
