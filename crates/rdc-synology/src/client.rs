//! Connection to one DSM and the request/response envelope shared by every API.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::api::{AUTH_API, Api, ApiDescription, Apis};
use crate::{ApiError, Error, Session};

/// Request timeout used by [`Client::connect`].
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(100);

/// How long a connection to DSM may take. The request timeout leaves time for sleeping disks
/// to spin up; an unreachable NAS is noticed sooner.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest response body read into memory; the longest task lists stay well below it.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Longest part of a response body kept in an error.
const BODY_EXCERPT_CHARS: usize = 300;

/// Redirects followed before a request fails.
const MAX_REDIRECTS: usize = 10;

/// Connection to one DSM, with the API locations it reported.
///
/// Cheap to clone; clones share the connection pool. Log in with [`Client::login`] to call
/// the Download Station and File Station APIs.
#[derive(Debug, Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    /// `<dsm url>/webapi`, without a trailing slash.
    base: String,
    apis: Apis,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inner")
            .field("base", &without_user_info(&self.base))
            .field("apis", &self.apis)
            .finish_non_exhaustive()
    }
}

/// Response envelope of every DSM Web API call.
#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    success: bool,
    data: Option<Value>,
    error: Option<ErrorBody>,
}

#[derive(Default, Deserialize)]
struct ErrorBody {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    errors: Vec<ErrorDetailBody>,
}

#[derive(Deserialize)]
struct LoginData {
    sid: String,
}

#[derive(Deserialize)]
struct ErrorDetailBody {
    #[serde(default)]
    code: i64,
    path: Option<String>,
}

impl Client {
    /// Connects to the DSM at `url` (for example `http://nas:5000`) with
    /// [`DEFAULT_TIMEOUT`] and discovers where its APIs live.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidUrl`] for a blank or non-HTTP URL, or any [`Error`] of the
    /// `SYNO.API.Info` query.
    pub async fn connect(url: &str) -> Result<Self, Error> {
        Self::connect_with_timeout(url, DEFAULT_TIMEOUT).await
    }

    /// Like [`Client::connect`], with `timeout` applied to every request of this client.
    ///
    /// # Errors
    ///
    /// Same as [`Client::connect`].
    pub async fn connect_with_timeout(url: &str, timeout: Duration) -> Result<Self, Error> {
        let base = webapi_base(url)?;
        let http = reqwest::Client::builder()
            .user_agent(concat!("rd-client/", env!("CARGO_PKG_VERSION")))
            .timeout(timeout)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(same_host_redirects())
            .referer(false)
            .build()
            .map_err(Error::ClientBuild)?;
        let descriptions: HashMap<String, ApiDescription> = get(
            &http,
            &base,
            &Apis::info(),
            "query",
            &[("query", "all")],
            None,
        )
        .await?;
        let apis = Apis::discovered(&descriptions);
        tracing::debug!(
            base = without_user_info(&base),
            ?apis,
            "discovered Synology APIs"
        );
        Ok(Self {
            inner: Arc::new(Inner { http, base, apis }),
        })
    }

    /// Logs in with `SYNO.API.Auth` and returns the session. The credentials travel in a
    /// `POST` body, never in the URL.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a blank account or password, [`Error::Api`] when DSM
    /// refuses the login (for example code 400 for wrong credentials or 403 when 2-step
    /// verification is required), or any other [`Error`] of the round trip.
    pub async fn login(&self, account: &str, password: &str) -> Result<Session, Error> {
        if account.trim().is_empty() {
            return Err(Error::InvalidArgument("the Synology account is required"));
        }
        if password.trim().is_empty() {
            return Err(Error::InvalidArgument("the Synology password is required"));
        }
        let api = &self.inner.apis.auth;
        let params = [
            ("account", account),
            ("passwd", password),
            ("format", "sid"),
        ];
        let version = api.version.to_string();
        let form = request_params(api, "login", &version, &params, None);
        let response = self
            .inner
            .http
            .post(endpoint(&self.inner.base, api))
            .form(&form)
            .send()
            .await;
        let login: LoginData = finish(response, api, "login").await?;
        tracing::debug!(account, "logged in to Synology");
        Ok(Session::new(self.clone(), login.sid))
    }

    pub(crate) fn apis(&self) -> &Apis {
        &self.inner.apis
    }

    /// Calls `api`/`method` with `GET`, the common parameters, `params` and the session id.
    pub(crate) async fn get<T: DeserializeOwned>(
        &self,
        api: &Api,
        method: &'static str,
        params: &[(&str, &str)],
        sid: Option<&str>,
    ) -> Result<T, Error> {
        get(&self.inner.http, &self.inner.base, api, method, params, sid).await
    }
}

async fn get<T: DeserializeOwned>(
    http: &reqwest::Client,
    base: &str,
    api: &Api,
    method: &'static str,
    params: &[(&str, &str)],
    sid: Option<&str>,
) -> Result<T, Error> {
    let version = api.version.to_string();
    let query = request_params(api, method, &version, params, sid);
    let response = http.get(endpoint(base, api)).query(&query).send().await;
    finish(response, api, method).await
}

/// Common parameters in the order DSM documents them, then `params`, then the session.
fn request_params<'a>(
    api: &'a Api,
    method: &'a str,
    version: &'a str,
    params: &[(&'a str, &'a str)],
    sid: Option<&'a str>,
) -> Vec<(&'a str, &'a str)> {
    let mut query = Vec::with_capacity(params.len() + 5);
    query.extend([("api", api.name), ("version", version), ("method", method)]);
    query.extend_from_slice(params);
    if let Some(session) = api.session {
        query.push(("session", session));
    }
    if let Some(sid) = sid {
        query.push(("_sid", sid));
    }
    query
}

fn endpoint(base: &str, api: &Api) -> String {
    format!("{base}/{}", api.path.trim_start_matches('/'))
}

/// Checks the HTTP status, unwraps the envelope and decodes `data` into `T`.
async fn finish<T: DeserializeOwned>(
    response: Result<reqwest::Response, reqwest::Error>,
    api: &Api,
    method: &'static str,
) -> Result<T, Error> {
    let response = response.map_err(transport)?;
    let status = response.status();
    if status != StatusCode::OK {
        return Err(Error::UnexpectedStatus(status.as_u16()));
    }
    let body = read_body(response).await?;
    let envelope: Envelope =
        serde_json::from_str(&body).map_err(|source| undecodable(source, api, &body))?;
    if !envelope.success {
        let error = envelope.error.unwrap_or_default();
        let api_error = error.errors.into_iter().fold(
            ApiError::new(api.name, method, api.version, error.code),
            |api_error, detail| api_error.with_detail(detail.code, detail.path),
        );
        return Err(api_error.into());
    }
    // Calls without a result answer with no `data`; treat that as an empty object.
    let data = envelope.data.unwrap_or_else(|| Value::Object(Map::new()));
    serde_json::from_value(data).map_err(|source| undecodable(source, api, &body))
}

/// Reads a UTF-8 body of at most [`MAX_BODY_BYTES`].
async fn read_body(mut response: reqwest::Response) -> Result<String, Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if chunk.len() > MAX_BODY_BYTES - body.len() {
            return Err(Error::TooLong);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8(body)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

/// The error of an unexpected `body`, quoting its start unless it may hold a session id.
fn undecodable(source: serde_json::Error, api: &Api, body: &str) -> Error {
    let body = if api.name == AUTH_API && body.contains("sid") {
        "<withheld>".to_owned()
    } else {
        body.chars().take(BODY_EXCERPT_CHARS).collect()
    };
    Error::Decode { source, body }
}

/// Follows redirects on the same host only (DSM can redirect to its HTTPS port), and never
/// from HTTPS to HTTP: a redirect that keeps the method resends the login form.
fn same_host_redirects() -> Policy {
    Policy::custom(|attempt| {
        let hops = attempt.previous();
        if hops.len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let safe = hops.last().is_some_and(|from| {
            from.host_str() == attempt.url().host_str()
                && (from.scheme() != "https" || attempt.url().scheme() == "https")
        });
        if safe {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// `url` for logs and debug output, without the credentials a reverse proxy may need in it.
pub(crate) fn without_user_info(url: &str) -> String {
    let Ok(mut url) = Url::parse(url) else {
        return "<invalid URL>".to_owned();
    };
    // Both only fail for URLs without a host, which cannot hold credentials.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.into()
}

/// Wraps a request failure without its URL: the query carries the session id (`_sid`) and,
/// for created tasks, the download link, neither of which may reach logs or the user.
fn transport(error: reqwest::Error) -> Error {
    Error::Transport(error.without_url())
}

/// `<url>/webapi` for a DSM URL, rejecting anything that is not an absolute HTTP(S) URL.
fn webapi_base(url: &str) -> Result<String, Error> {
    let trimmed = url.trim();
    let valid = Url::parse(trimmed)
        .is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https") && parsed.has_host());
    if !valid {
        return Err(Error::InvalidUrl(url.to_owned()));
    }
    Ok(format!("{}/webapi", trimmed.trim_end_matches('/')))
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Client>();
    assert_send_sync::<Error>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webapi_base_appends_the_api_root() {
        assert_eq!(
            webapi_base("http://nas:5000").unwrap(),
            "http://nas:5000/webapi"
        );
        assert_eq!(
            webapi_base(" https://nas:5001/ ").unwrap(),
            "https://nas:5001/webapi"
        );
    }

    #[test]
    fn webapi_base_rejects_blank_and_non_http_urls() {
        for url in ["", "   ", "nas:5000", "ftp://nas", "not a url"] {
            assert!(
                matches!(webapi_base(url), Err(Error::InvalidUrl(_))),
                "{url:?}"
            );
        }
    }

    #[test]
    fn endpoint_joins_paths_with_one_slash() {
        let api = Apis::default().task;

        assert_eq!(
            endpoint("http://nas/webapi", &api),
            "http://nas/webapi/DownloadStation/task.cgi"
        );
    }
}
