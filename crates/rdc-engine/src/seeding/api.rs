//! qBittorrent Web API v2 (qBittorrent 5.x).

use std::io;
use std::time::Duration;

use data_encoding::BASE64;
use reqwest::header::{AUTHORIZATION, COOKIE, HeaderName, HeaderValue, SET_COOKIE};
use reqwest::multipart::{Form, Part};
use reqwest::{Method, RequestBuilder, Response, StatusCode, redirect};
use serde::{Deserialize, de::DeserializeOwned};
use url::Url;

use super::{Config, File};

pub(super) struct Client {
    http: reqwest::Client,
    base: Url,
    auth: Option<(HeaderName, HeaderValue)>,
    category: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct Info {
    pub(super) hash: String,
    pub(super) state: String,
    pub(super) progress: f64,
    pub(super) amount_left: i64,
    pub(super) save_path: String,
    pub(super) category: String,
    pub(super) total_size: i64,
    pub(super) completed: i64,
    infohash_v1: Option<String>,
    infohash_v2: Option<String>,
}

impl Info {
    fn matches(&self, hash: &str, id: &str) -> bool {
        let v1 = self.infohash_v1.as_deref().unwrap_or_default();
        let v2 = self.infohash_v2.as_deref().unwrap_or_default();
        if hash.len() == 64 {
            // Never ignore a conflicting full hash just because the 160-bit ID matches.
            return v2.eq_ignore_ascii_case(hash)
                || (v2.is_empty()
                    && v1.is_empty()
                    && (self.hash.eq_ignore_ascii_case(hash)
                        || self.hash.eq_ignore_ascii_case(id)));
        }
        self.hash.eq_ignore_ascii_case(hash)
            || v1.eq_ignore_ascii_case(hash)
            || v2
                .get(..40)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(hash))
    }
}

// qBittorrent addresses torrents by a 160-bit ID. In particular, never pass
// the special selector "all" or a pipe-separated list to a mutation endpoint.
fn torrent_id(hash: &str) -> io::Result<&str> {
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("Invalid qBittorrent torrent hash"));
    }
    Ok(&hash[..40])
}

impl Client {
    pub(super) async fn connect(config: &Config) -> io::Result<Self> {
        let invalid_url = || io::Error::other("Invalid qBittorrent Web UI URL");
        let mut base = Url::parse(config.url.trim()).map_err(|_| invalid_url())?;
        if !matches!(base.scheme(), "http" | "https")
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(invalid_url());
        }
        base.path_segments_mut()
            .map_err(|()| invalid_url())?
            .pop_if_empty()
            .extend(["api", "v2", ""]);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| io::Error::other("Cannot initialize qBittorrent client"))?;
        let mut client = Self {
            http,
            base,
            auth: None,
            category: config.category.clone(),
        };
        let (name, mut value) = if !config.api_key.is_empty() {
            let bearer = HeaderValue::from_str(&format!("Bearer {}", config.api_key))
                .map_err(|_| io::Error::other("Invalid qBittorrent API key"))?;
            (AUTHORIZATION, bearer)
        } else if !config.username.is_empty() || !config.password.is_empty() {
            (COOKIE, client.login(config).await?)
        } else {
            return Ok(client);
        };
        value.set_sensitive(true);
        client.auth = Some((name, value));
        Ok(client)
    }

    fn request(&self, method: Method, endpoint: &'static str) -> RequestBuilder {
        let url = self
            .base
            .join(endpoint)
            .expect("fixed relative API endpoint");
        let request = self.http.request(method, url);
        if let Some((name, value)) = &self.auth {
            request.header(name, value)
        } else {
            request
        }
    }

    async fn login(&self, config: &Config) -> io::Result<HeaderValue> {
        let request = self.request(Method::POST, "auth/login").form(&[
            ("username", &config.username),
            ("password", &config.password),
        ]);
        let response = send(request).await?;
        let rejected = || io::Error::other("qBittorrent login failed");
        if !matches!(response.status(), StatusCode::OK | StatusCode::NO_CONTENT) {
            return Err(rejected());
        }
        let cookie = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .find_map(session_cookie)
            .ok_or_else(rejected)?;
        acknowledge(response, "auth/login").await?;
        Ok(cookie)
    }

    async fn get<T: DeserializeOwned>(
        &self,
        endpoint: &'static str,
        filter: (&str, &str),
    ) -> io::Result<T> {
        send(self.request(Method::GET, endpoint).query(&[filter]))
            .await?
            .json()
            .await
            .map_err(|_| io::Error::other(format!("Invalid qBittorrent {endpoint} response")))
    }

    pub(super) async fn test(&self) -> io::Result<()> {
        // Version endpoints can be public. Categories require an authenticated session.
        let response = send(self.request(Method::GET, "torrents/categories")).await?;
        response
            .json::<serde_json::Map<String, serde_json::Value>>()
            .await
            .map_err(|_| io::Error::other("Expected qBittorrent Web API categories"))?;
        Ok(())
    }

    pub(super) async fn info(&self, hash: &str) -> io::Result<Option<Info>> {
        let id = torrent_id(hash)?;
        // The hashes filter only matches canonical IDs. A hybrid's ID can
        // change when metadata arrives; look for aliases in our category only.
        for filter in [("hashes", id), ("category", self.category.as_str())] {
            let rows: Vec<Info> = self.get("torrents/info", filter).await?;
            if let Some(info) = rows.into_iter().find(|row| row.matches(hash, id)) {
                return Ok(Some(info));
            }
        }
        Ok(None)
    }

    pub(super) async fn files(&self, hash: &str) -> io::Result<Vec<File>> {
        self.get("torrents/files", ("hash", torrent_id(hash)?))
            .await
    }

    pub(super) async fn add(
        &self,
        source: &str,
        is_file: bool,
        save_path: &str,
        category: &str,
    ) -> io::Result<()> {
        let form = Form::new()
            .text("savepath", save_path.to_owned())
            .text("category", category.to_owned())
            .text("contentLayout", "Original")
            .text("autoTMM", "false")
            .text("useDownloadPath", "false")
            .text("seedMode", "false")
            .text("skip_checking", "false"); // qBittorrent 5.0 and 5.1
        let form = if is_file {
            let bytes = BASE64
                .decode(source.as_bytes())
                .map_err(|_| io::Error::other("Invalid stored torrent file"))?;
            let torrent = Part::bytes(bytes)
                .file_name("source.torrent")
                .mime_str("application/x-bittorrent")
                .expect("fixed torrent MIME type");
            form.text("stopped", "true").part("torrents", torrent)
        } else {
            // The urls field accepts a newline-separated list, not just magnets.
            let magnet = source.trim();
            if !magnet
                .get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("magnet:"))
                || magnet.contains(['\r', '\n'])
            {
                return Err(io::Error::other("Invalid stored magnet"));
            }
            form.text("stopped", "false")
                .text("stopCondition", "MetadataReceived")
                .text("urls", magnet.to_owned())
        };
        let response = send(self.request(Method::POST, "torrents/add").multipart(form)).await?;
        acknowledge(response, "torrents/add").await
    }

    async fn command(&self, endpoint: &'static str, hash: &str) -> io::Result<()> {
        let request = self
            .request(Method::POST, endpoint)
            .form(&[("hashes", torrent_id(hash)?)]);
        acknowledge(send(request).await?, endpoint).await
    }

    pub(super) async fn recheck(&self, hash: &str) -> io::Result<()> {
        self.command("torrents/recheck", hash).await
    }

    pub(super) async fn start(&self, hash: &str) -> io::Result<()> {
        self.command("torrents/start", hash).await
    }

    pub(super) async fn stop(&self, hash: &str) -> io::Result<()> {
        self.command("torrents/stop", hash).await
    }
}

fn session_cookie(header: &HeaderValue) -> Option<HeaderValue> {
    let pair = header.to_str().ok()?.split(';').next()?.trim();
    let (name, value) = pair.split_once('=')?;
    let session = name == "SID"
        || name == "QBT_SID"
        || name
            .strip_prefix("QBT_SID_")
            .is_some_and(|port| port.parse::<u16>().is_ok());
    if !session || value.trim_matches('"').is_empty() || value.contains([' ', '\t', ',']) {
        return None;
    }
    HeaderValue::from_str(pair).ok()
}

// reqwest errors can include the URL; API errors can echo inputs. Report neither.
async fn send(request: RequestBuilder) -> io::Result<Response> {
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            io::Error::new(io::ErrorKind::TimedOut, "qBittorrent request timed out")
        } else {
            io::Error::other("qBittorrent request failed")
        }
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(io::Error::other(format!(
            "qBittorrent returned HTTP {status}"
        )));
    }
    Ok(response)
}

async fn acknowledge(response: Response, endpoint: &str) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Added {
        #[serde(rename = "success_count")]
        accepted: u32,
        #[serde(rename = "pending_count")]
        pending: u32,
        #[serde(rename = "failure_count")]
        rejected: u32,
    }

    let body = response
        .bytes()
        .await
        .map_err(|_| io::Error::other("Cannot read qBittorrent response"))?;
    let body = body.trim_ascii();
    // Older versions return HTTP 200 even for "Fails."; 5.2+ reports add counts.
    if matches!(body, b"" | b"Ok.")
        || (endpoint == "torrents/add"
            && serde_json::from_slice::<Added>(body).is_ok_and(|added| {
                added.rejected == 0 && (added.accepted > 0 || added.pending > 0)
            }))
    {
        return Ok(());
    }
    Err(io::Error::other(format!("qBittorrent rejected {endpoint}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{bearer_token, body_string, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    fn config(server: &MockServer) -> Config {
        Config {
            url: format!("{}/qb", server.uri()),
            category: "seed".into(),
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn login_forwards_only_the_first_session_cookie() {
        for (status, session) in [(200, "SID=old"), (204, "QBT_SID_8080=new==")] {
            let server = MockServer::start().await;
            let response = ResponseTemplate::new(status)
                .append_header("set-cookie", "route=proxy; Path=/")
                .append_header("set-cookie", "SID=; Max-Age=0")
                .append_header("set-cookie", format!("{session}; HttpOnly; Path=/"))
                .append_header("set-cookie", "SID=other");
            Mock::given(method("POST"))
                .and(path("/qb/api/v2/auth/login"))
                .and(body_string("username=user&password=a%26b"))
                .respond_with(if status == 200 {
                    response.set_body_string("Ok.")
                } else {
                    response
                })
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/qb/api/v2/torrents/files"))
                .and(query_param("hash", HASH))
                .and(header("cookie", session))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!([{"name":"a", "size":12}])),
                )
                .mount(&server)
                .await;
            let client = Client::connect(&Config {
                username: "user".into(),
                password: "a&b".into(),
                ..config(&server)
            })
            .await
            .expect("login");
            assert_eq!(client.files(HASH).await.expect("files")[0].size, 12);
        }
    }

    #[tokio::test]
    async fn login_rejects_non_session_cookies_and_legacy_failure() {
        for (cookie, body) in [("otherSID=proxy", "Ok."), ("SID=old", "Fails.")] {
            let server = MockServer::start().await;
            Mock::given(path("/qb/api/v2/auth/login"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .append_header("set-cookie", cookie)
                        .set_body_string(body),
                )
                .mount(&server)
                .await;
            assert!(
                Client::connect(&Config {
                    username: "user".into(),
                    ..config(&server)
                })
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn adds_stopped_files_and_metadata_only_magnets_with_bearer_auth() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/qb/api/v2/torrents/add"))
            .and(bearer_token("example"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success_count": 1, "pending_count": 0, "failure_count": 0
            })))
            .mount(&server)
            .await;
        let client = Client::connect(&Config {
            api_key: "example".into(),
            username: "ignored".into(),
            ..config(&server)
        })
        .await
        .expect("client");
        let bytes = b"d4:info1:\xffe";
        let magnet = format!("magnet:?xt=urn:btih:{HASH}");
        client
            .add(&BASE64.encode(bytes), true, "/data", "seed")
            .await
            .expect("file");
        client
            .add(&magnet, false, "/data", "seed")
            .await
            .expect("magnet");
        let requests = server.received_requests().await.expect("requests");
        let field = |key: &str, value: &str| format!("name=\"{key}\"\r\n\r\n{value}\r\n");
        for request in &requests {
            let body = String::from_utf8_lossy(&request.body);
            for (name, value) in [
                ("savepath", "/data"),
                ("category", "seed"),
                ("contentLayout", "Original"),
                ("autoTMM", "false"),
                ("useDownloadPath", "false"),
                ("seedMode", "false"),
                ("skip_checking", "false"),
            ] {
                assert!(body.contains(&field(name, value)), "{name}");
            }
        }
        let file = String::from_utf8_lossy(&requests[0].body);
        assert!(file.contains("name=\"torrents\"; filename=\"source.torrent\""));
        assert!(
            requests[0]
                .body
                .windows(bytes.len())
                .any(|part| part == bytes)
        );
        assert!(file.contains(&field("stopped", "true")));
        let url = String::from_utf8_lossy(&requests[1].body);
        assert!(url.contains(&field("urls", &magnet)));
        assert!(url.contains(&field("stopped", "false")));
        assert!(url.contains(&field("stopCondition", "MetadataReceived")));
    }

    #[tokio::test]
    async fn full_hash_conflicts_are_not_matches_but_hybrid_aliases_are() {
        let server = MockServer::start().await;
        let hash = format!("{HASH}aaaaaaaaaaaaaaaaaaaaaaaa");
        let alias = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let row = |id: &str, v2: &str| {
            json!({
                "hash": id, "infohash_v2": v2, "state": "stoppedUP", "progress": 1,
                "amount_left": 0, "save_path": "/data", "category": "seed", "total_size": 12, "completed": 12
            })
        };
        for (key, value, info) in [
            (
                "hashes",
                HASH,
                row(HASH, &format!("{HASH}cccccccccccccccccccccccc")),
            ),
            ("category", "seed", row(alias, &hash)),
        ] {
            Mock::given(path("/qb/api/v2/torrents/info"))
                .and(query_param(key, value))
                .respond_with(ResponseTemplate::new(200).set_body_json([info]))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = Client::connect(&config(&server)).await.expect("client");
        let info = client.info(&hash).await.expect("info").expect("match");
        assert_eq!(info.hash, alias);
    }

    #[tokio::test]
    async fn rejects_failed_adds_without_exposing_http_bodies() {
        for (status, body) in [(200, "Fails."), (403, "secret body")] {
            let server = MockServer::start().await;
            Mock::given(path("/qb/api/v2/torrents/add"))
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let client = Client::connect(&config(&server)).await.expect("client");
            let error = client
                .add("ZGU=", true, "/data", "seed")
                .await
                .expect_err("add failed");
            assert!(!format!("{error:?}").contains(body));
        }
    }
}
