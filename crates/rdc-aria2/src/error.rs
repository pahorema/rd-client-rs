//! Errors returned by the aria2 client.

/// Longest part of a response body kept in an error.
const BODY_EXCERPT_CHARS: usize = 300;

/// Failure of an aria2 RPC call.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The configured RPC URL does not point at the JSON-RPC endpoint.
    #[error("The URL must end with /jsonrpc")]
    InvalidUrl,
    /// `aria2.addUri` was called without any URI.
    #[error("the URI list cannot be empty")]
    EmptyUriList,
    /// The HTTP client could not be constructed.
    #[error("failed to build the HTTP client: {0}")]
    ClientBuild(#[source] reqwest::Error),
    /// The request could not be sent or the response could not be read (after all retries).
    // The message already carries the causes, so they are not repeated as a source.
    #[error("request to aria2 failed: {}", describe(.0))]
    Transport(reqwest::Error),
    /// aria2 answered with a JSON-RPC error object.
    #[error("aria2 error {code}: {message}")]
    Rpc {
        /// Error code reported by aria2.
        code: i64,
        /// Error message reported by aria2.
        message: String,
    },
    /// aria2 answered with a non-success HTTP status and no JSON-RPC error object.
    #[error("unexpected HTTP status {status} from aria2: {body}")]
    Status {
        /// HTTP status code of the response.
        status: u16,
        /// Start of the response body (at most 300 characters).
        body: String,
    },
    /// The response body is longer than any aria2 answer.
    #[error("the response from aria2 is too long")]
    TooLong,
    /// The response carried neither a result nor an error.
    #[error("no response received from aria2")]
    EmptyResponse,
    /// The response body is not the expected JSON shape.
    #[error("unable to parse the aria2 response: {body}")]
    Decode {
        /// Parse failure.
        #[source]
        source: serde_json::Error,
        /// Start of the response body (at most 300 characters).
        body: String,
    },
}

impl Error {
    /// The aria2 error code when aria2 itself rejected the call.
    pub fn rpc_code(&self) -> Option<i64> {
        match self {
            Self::Rpc { code, .. } => Some(*code),
            _ => None,
        }
    }

    /// Whether aria2 rejected the call because the RPC secret is missing or wrong. aria2 has
    /// no error code for it, only the message.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Rpc { message, .. } if message == "Unauthorized")
    }
}

/// The start of `body`, for quoting an unexpected response: a whole one may hold megabytes of
/// download links.
pub(crate) fn excerpt(body: &str) -> String {
    let end = body
        .char_indices()
        .nth(BODY_EXCERPT_CHARS)
        .map_or(body.len(), |(end, _)| end);
    body[..end].to_owned()
}

/// Joins an error and its sources into one line.
fn describe(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}
