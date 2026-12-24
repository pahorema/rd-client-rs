//! Errors returned by the DSM client.

use std::fmt;
use std::ops::RangeInclusive;

use crate::api::{AUTH_API, TASK_API};
use crate::codes;

/// DSM error codes meaning the session is gone: 106 (timeout), 107 (interrupted by a
/// duplicate login) and 119 (SID not found). Logging in again usually fixes them.
pub const SESSION_ERROR_CODES: [i64; 3] = [106, 107, 119];

/// Task API codes for a task id that does not exist; see [`Error::is_task_not_found`].
const TASK_NOT_FOUND_CODES: [i64; 2] = [404, 544];

/// DSM error codes meaning the network is unstable or the system is busy.
const BUSY_CODES: [i64; 5] = [109, 110, 111, 117, 118];

/// Codes with which `SYNO.API.Auth` refuses an account, its password or this host (wrong
/// password, disabled account, 2-step verification, blocked address, expired password).
const LOGIN_REFUSED_CODES: RangeInclusive<i64> = 400..=410;

/// Failure of a DSM Web API call.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The DSM URL is blank or not an absolute HTTP(S) URL.
    #[error("invalid Synology URL {0:?}")]
    InvalidUrl(String),
    /// A required argument is missing or malformed; nothing was sent.
    #[error("{0}")]
    InvalidArgument(&'static str),
    /// The HTTP client could not be constructed.
    #[error("failed to build the HTTP client: {0}")]
    ClientBuild(#[source] reqwest::Error),
    /// The request could not be sent or the response could not be read. The request URL
    /// is stripped because its query carries the session id.
    // The message already carries the causes, so they are not repeated as a source.
    #[error("request to Synology failed: {}", describe(.0))]
    Transport(reqwest::Error),
    /// DSM answered with an HTTP status other than 200.
    #[error("received unexpected response status {0}")]
    UnexpectedStatus(u16),
    /// The response body is longer than any DSM answer.
    #[error("the response from Synology is too long")]
    TooLong,
    /// DSM answered `success: false`.
    #[error(transparent)]
    Api(#[from] ApiError),
    /// The response body is not the expected JSON shape.
    #[error("unable to parse the Synology response: {body}")]
    Decode {
        /// Parse failure.
        #[source]
        source: serde_json::Error,
        /// Start of the response body (at most 300 characters); withheld when it may hold a
        /// session id.
        body: String,
    },
    /// A task lookup answered successfully but without the task.
    #[error("Download Station task {0} not found")]
    TaskNotFound(String),
}

impl Error {
    /// The DSM error code when DSM itself rejected the call.
    pub fn api_code(&self) -> Option<i64> {
        match self {
            Self::Api(error) => Some(error.code),
            _ => None,
        }
    }

    /// Whether DSM rejected the call because the session expired or was replaced
    /// (codes in [`SESSION_ERROR_CODES`]); a fresh login and one retry is the remedy.
    pub fn is_session_error(&self) -> bool {
        self.api_code()
            .is_some_and(|code| SESSION_ERROR_CODES.contains(&code))
    }

    /// Whether asking again later can succeed without any change: the request or its answer
    /// got lost, something other than the API answered (a proxy, a starting DSM), or DSM
    /// reported that it is busy.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Transport(_) | Self::UnexpectedStatus(_) | Self::Decode { .. } => true,
            Self::Api(error) => BUSY_CODES.contains(&error.code),
            _ => false,
        }
    }

    /// Whether the task asked for does not exist (or belongs to another account): DSM
    /// answered without it ([`Error::TaskNotFound`]), or the task API rejected its id with
    /// code 404 ("Invalid task id") or the undocumented 544 that DSM 7 returns for task ids
    /// the account cannot see.
    pub fn is_task_not_found(&self) -> bool {
        match self {
            Self::TaskNotFound(_) => true,
            Self::Api(error) => error.api == TASK_API && TASK_NOT_FOUND_CODES.contains(&error.code),
            _ => false,
        }
    }
}

impl ApiError {
    /// Whether DSM refused the login itself, so that repeating it cannot succeed before the
    /// account changes, and too many repetitions get this host blocked.
    pub(crate) fn is_login_refused(&self) -> bool {
        self.api == AUTH_API && LOGIN_REFUSED_CODES.contains(&self.code)
    }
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

/// Error reported by DSM in a `success: false` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    /// Name of the API that failed, for example `SYNO.API.Auth`.
    pub api: &'static str,
    /// Method that failed, for example `login`.
    pub method: &'static str,
    /// API version used for the call.
    pub version: u32,
    /// DSM error code.
    pub code: i64,
    /// Description of `code`; empty when the code is not documented.
    pub description: &'static str,
    /// Per-item details (for example one entry per path a file operation failed on).
    pub errors: Vec<ErrorDetail>,
}

/// One entry of the `errors` array of a DSM error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorDetail {
    /// DSM error code for this item.
    pub code: i64,
    /// Description of `code`; empty when the code is not documented.
    pub description: &'static str,
    /// Path the error refers to, when given.
    pub path: Option<String>,
}

impl ApiError {
    /// An error with code `code` reported by `api`/`method`, described from the DSM
    /// documentation.
    pub fn new(api: &'static str, method: &'static str, version: u32, code: i64) -> Self {
        Self {
            api,
            method,
            version,
            code,
            description: codes::describe(api, code),
            errors: Vec::new(),
        }
    }

    /// Adds one per-item detail with code `code`, optionally about `path`.
    #[must_use]
    pub fn with_detail(mut self, code: i64, path: Option<String>) -> Self {
        self.errors.push(ErrorDetail {
            code,
            description: codes::describe(self.api, code),
            path,
        });
        self
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{} (version {}) failed with error {}",
            self.api, self.method, self.version, self.code
        )?;
        if !self.description.is_empty() {
            write!(f, ": {}", self.description)?;
        }
        for detail in &self.errors {
            write!(f, "; [{}]", detail.code)?;
            if !detail.description.is_empty() {
                write!(f, " {}", detail.description)?;
            }
            if let Some(path) = &detail.path {
                write!(f, " ({path})")?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_codes_are_detected() {
        for code in [106, 107, 119] {
            let error = Error::from(ApiError::new("SYNO.DownloadStation2.Task", "list", 1, code));

            assert!(error.is_session_error(), "{code}");
        }
    }

    #[test]
    fn other_codes_are_not_session_errors() {
        let api = Error::from(ApiError::new("SYNO.DownloadStation2.Task", "list", 1, 105));
        let status = Error::UnexpectedStatus(502);

        assert!(!api.is_session_error());
        assert!(!status.is_session_error());
        assert_eq!(status.api_code(), None);
    }

    #[test]
    fn only_lost_or_postponed_answers_are_transient() {
        let api = |code| Error::from(ApiError::new(TASK_API, "get", 1, code));

        for error in [api(109), api(117), Error::UnexpectedStatus(502)] {
            assert!(error.is_transient(), "{error}");
        }
        for error in [
            api(105),
            api(119),
            api(404),
            Error::TaskNotFound("dbid_1".to_owned()),
            Error::InvalidArgument("missing"),
        ] {
            assert!(!error.is_transient(), "{error}");
        }
    }

    #[test]
    fn only_a_missing_task_is_task_not_found() {
        let task = |code| Error::from(ApiError::new(TASK_API, "get", 2, code));

        assert!(Error::TaskNotFound("dbid_1".to_owned()).is_task_not_found());
        assert!(task(404).is_task_not_found());
        assert!(task(544).is_task_not_found());
        assert!(!task(105).is_task_not_found());
        assert!(!task(119).is_task_not_found());
        assert!(!Error::from(ApiError::new("SYNO.API.Auth", "login", 6, 404)).is_task_not_found());
        assert!(!Error::UnexpectedStatus(404).is_task_not_found());
    }

    #[test]
    fn display_includes_api_code_description_and_details() {
        let error = ApiError::new("SYNO.FileStation.CreateFolder", "create", 2, 1100)
            .with_detail(408, Some("/test/:".to_owned()));

        assert_eq!(
            error.to_string(),
            "SYNO.FileStation.CreateFolder.create (version 2) failed with error 1100: Failed to create a folder. \
             More information in <errors> object; [408] No such file or directory (/test/:)"
        );
    }

    #[test]
    fn display_omits_an_unknown_description() {
        let error = ApiError::new("SYNO.DownloadStation.Info", "getconfig", 2, 499);

        assert_eq!(
            error.to_string(),
            "SYNO.DownloadStation.Info.getconfig (version 2) failed with error 499"
        );
    }
}
