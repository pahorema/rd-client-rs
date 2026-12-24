//! Torrent-client HTTP endpoints for media-manager integrations.

mod binding;
mod locations;
mod models;
mod preferences;

#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rdc_engine::{DeleteOptions, Engine, EngineError, TorrentTemplate, WaitOutcome};
use rdc_model::{Torrent, TorrentFinishedAction, TorrentStatus};
use serde_json::json;
use tokio::{sync::Mutex, time::Instant};
use uuid::Uuid;

use crate::{
    app::internal,
    auth::{AuthPolicy, ClientIp, CookieScope, Login, RequestUser, Sessions, require_auth},
    http::{ApiError, UPLOAD_BODY_LIMIT},
};
use binding::{Params, bad_request};
use locations::Root;
use models::Query;

/// Request body limit of the signed-in endpoints, enough to name some 20,000 hashes.
const HASHES_BODY_LIMIT: usize = 1024 * 1024;

/// All registered templates, including both qBittorrent path prefixes and the version endpoint.
pub const PATHS: &[&str] = &[
    "/version/api",
    "/api/v2/auth/login",
    "/qbittorrent/api/v2/auth/login",
    "/api/v2/auth/logout",
    "/qbittorrent/api/v2/auth/logout",
    "/api/v2/app/version",
    "/qbittorrent/api/v2/app/version",
    "/api/v2/app/webapiversion",
    "/qbittorrent/api/v2/app/webapiversion",
    "/api/v2/app/buildinfo",
    "/qbittorrent/api/v2/app/buildinfo",
    "/api/v2/app/shutdown",
    "/qbittorrent/api/v2/app/shutdown",
    "/api/v2/app/preferences",
    "/qbittorrent/api/v2/app/preferences",
    "/api/v2/app/setpreferences",
    "/qbittorrent/api/v2/app/setpreferences",
    "/api/v2/app/defaultsavepath",
    "/qbittorrent/api/v2/app/defaultsavepath",
    "/api/v2/torrents/info",
    "/qbittorrent/api/v2/torrents/info",
    "/api/v2/torrents/count",
    "/qbittorrent/api/v2/torrents/count",
    "/api/v2/torrents/files",
    "/qbittorrent/api/v2/torrents/files",
    "/api/v2/torrents/properties",
    "/qbittorrent/api/v2/torrents/properties",
    "/api/v2/torrents/pause",
    "/qbittorrent/api/v2/torrents/pause",
    "/api/v2/torrents/resume",
    "/qbittorrent/api/v2/torrents/resume",
    "/api/v2/torrents/setsharelimits",
    "/qbittorrent/api/v2/torrents/setsharelimits",
    "/api/v2/torrents/delete",
    "/qbittorrent/api/v2/torrents/delete",
    "/api/v2/torrents/add",
    "/qbittorrent/api/v2/torrents/add",
    "/api/v2/torrents/fileprio",
    "/qbittorrent/api/v2/torrents/fileprio",
    "/api/v2/torrents/setcategory",
    "/qbittorrent/api/v2/torrents/setcategory",
    "/api/v2/torrents/categories",
    "/qbittorrent/api/v2/torrents/categories",
    "/api/v2/torrents/createcategory",
    "/qbittorrent/api/v2/torrents/createcategory",
    "/api/v2/torrents/removecategories",
    "/qbittorrent/api/v2/torrents/removecategories",
    "/api/v2/torrents/createtags",
    "/qbittorrent/api/v2/torrents/createtags",
    "/api/v2/torrents/tags",
    "/qbittorrent/api/v2/torrents/tags",
    "/api/v2/torrents/setforcestart",
    "/qbittorrent/api/v2/torrents/setforcestart",
    "/api/v2/torrents/topprio",
    "/qbittorrent/api/v2/torrents/topprio",
    "/api/v2/torrents/trackers",
    "/qbittorrent/api/v2/torrents/trackers",
    "/api/v2/sync/maindata",
    "/qbittorrent/api/v2/sync/maindata",
    "/api/v2/transfer/info",
    "/qbittorrent/api/v2/transfer/info",
];

#[derive(Clone)]
struct Context {
    engine: Engine,
    sessions: Sessions,
    policy: AuthPolicy,
    /// Serializes changes of the category list, which is stored as one setting.
    categories: Arc<Mutex<()>>,
}

/// Creates the qBittorrent routes, applying session protection to every non-public endpoint.
/// Merge this inside `AppBuilder` to retain base-path-aware session cookies.
///
/// Endpoints that change state, and the login carrying the password, accept POST only, so a
/// cross-site link or image cannot trigger them; read endpoints also accept GET with query
/// parameters.
pub fn router<S: Clone + Send + Sync + 'static>(
    engine: Engine,
    sessions: Sessions,
    policy: AuthPolicy,
) -> Router<S> {
    let state = Context {
        engine,
        sessions,
        policy: policy.clone(),
        categories: Arc::default(),
    };
    let mut public =
        Router::<Context>::new().route("/version/api", get(version_api).post(version_api));
    let mut protected = Router::<Context>::new();
    for prefix in ["/api/v2/", "/qbittorrent/api/v2/"] {
        public = public.route(&format!("{prefix}auth/login"), post(public_request));
        for name in ["app/version", "app/webapiversion", "app/buildinfo"] {
            public = public.route(
                &format!("{prefix}{name}"),
                get(public_request).post(public_request),
            );
        }
        let limit = DefaultBodyLimit::max(HASHES_BODY_LIMIT);
        for name in [
            "app/shutdown",
            "app/preferences",
            "app/setpreferences",
            "app/defaultsavepath",
            "torrents/info",
            "torrents/count",
            "torrents/files",
            "torrents/properties",
            "torrents/categories",
            "torrents/tags",
            "torrents/trackers",
            "sync/maindata",
            "transfer/info",
        ] {
            protected = protected.route(
                &format!("{prefix}{name}"),
                get(protected_request).post(protected_request).layer(limit),
            );
        }
        for name in [
            "auth/logout",
            "torrents/pause",
            "torrents/resume",
            "torrents/setsharelimits",
            "torrents/delete",
            "torrents/fileprio",
            "torrents/setcategory",
            "torrents/createcategory",
            "torrents/removecategories",
            "torrents/createtags",
            "torrents/setforcestart",
            "torrents/topprio",
        ] {
            protected = protected.route(
                &format!("{prefix}{name}"),
                post(protected_request).layer(limit),
            );
        }
        protected = protected.route(
            &format!("{prefix}torrents/add"),
            post(protected_request).layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        );
    }
    public
        .merge(protected.route_layer(middleware::from_fn_with_state(policy, require_auth)))
        .with_state(state)
}

fn endpoint(request: &Request) -> &str {
    request
        .uri()
        .path()
        .split_once("/api/v2/")
        .map_or("", |(_, end)| end)
}

async fn version_api() -> impl IntoResponse {
    "20"
}

async fn public_request(
    State(state): State<Context>,
    request: Request,
) -> Result<Response, ApiError> {
    let name = endpoint(&request).to_owned();
    match name.as_str() {
        "app/version" => Ok("v4.3.2".into_response()),
        "app/webapiversion" => Ok("2.7".into_response()),
        "app/buildinfo" => Ok(Json(json!({"bitness":64,"boost":"1.75.0","libtorrent":"1.2.11.0","openssl":"1.1.1i","qt":"5.15.2","zlib":"1.2.11"})).into_response()),
        "auth/login" => {
            let scope = CookieScope::of(request.extensions(), request.headers());
            let client = ClientIp::of(request.extensions());
            let params = Params::read(request).await?;
            if state.policy.is_disabled() { return Ok("Ok.".into_response()); }
            let user = params.get("username").unwrap_or_default();
            let pass = params.get("password").unwrap_or_default();
            match state.sessions.login(user,pass,client,&scope).await.map_err(internal)? {
                Login::SignedIn(cookie) => Ok(([(header::SET_COOKIE,cookie)],"Ok.").into_response()),
                Login::Throttled(_) => Ok((StatusCode::FORBIDDEN,"Your IP address has been banned after too many failed authentication attempts.").into_response()),
                _ => Ok("Fails.".into_response()),
            }
        }
        _ => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

/// Lower-case hashes of a `|`-separated list, each once.
fn split_hashes(list: &str) -> BTreeSet<String> {
    list.split('|')
        .map(|hash| hash.trim().to_ascii_lowercase())
        .filter(|hash| !hash.is_empty())
        .collect()
}

/// Hashes an action applies to; `None` when the request names `all` torrents.
fn targets(params: &Params) -> Result<Option<BTreeSet<String>>, ApiError> {
    let list = params.required("hashes")?;
    Ok((!list.trim().eq_ignore_ascii_case("all")).then(|| split_hashes(list)))
}

fn encoded(json: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], json).into_response()
}

async fn protected_request(
    State(state): State<Context>,
    request: Request,
) -> Result<Response, ApiError> {
    let name = endpoint(&request).to_owned();
    if name == "torrents/add"
        && !request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.starts_with("multipart/form-data")
                    || v.starts_with("application/x-www-form-urlencoded")
            })
    {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "A form content type is required",
        ));
    }
    let scope = CookieScope::of(request.extensions(), request.headers());
    let Some(user) = request.extensions().get::<RequestUser>().cloned() else {
        return Ok(StatusCode::FORBIDDEN.into_response());
    };
    let params = Params::read(request).await?;
    let engine = &state.engine;
    match name.as_str() {
        "auth/logout" => Ok((
            [(
                header::SET_COOKIE,
                state.sessions.logout(&scope).map_err(internal)?,
            )],
            StatusCode::OK,
        )
            .into_response()),
        "app/shutdown"
        | "app/setpreferences"
        | "torrents/setsharelimits"
        | "torrents/createtags"
        | "torrents/setforcestart" => Ok(StatusCode::OK.into_response()),
        "app/preferences" => Ok(Json(preferences::response(
            &engine.settings(),
            &state
                .sessions
                .user_name(&user)
                .await
                .map_err(internal)?
                .unwrap_or_default(),
        ))
        .into_response()),
        "app/defaultsavepath" => Ok(Root::new(&engine.settings())
            .path()
            .to_owned()
            .into_response()),
        "torrents/info" => {
            let mut query = Query {
                category: params.get("category").map(str::to_owned),
                queue: None,
                hashes: params
                    .get("hashes")
                    .filter(|value| !value.trim().eq_ignore_ascii_case("all"))
                    .map(split_hashes)
                    .unwrap_or_default(),
                filter: params
                    .get("filter")
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
                sort: params
                    .get("sort")
                    .filter(|field| !field.is_empty())
                    .map(str::to_owned),
                reverse: params.boolean("reverse")?,
                limit: params.integer("limit")?.unwrap_or_default(),
                offset: params.integer("offset")?.unwrap_or_default(),
            };
            let torrents = if query.hashes.len() == 1 {
                let hash = query.hashes.pop_first().expect("single hash");
                let (matches, queue) = engine.torrents_by_hash(&hash).await.map_err(internal)?;
                query.queue = Some(queue);
                matches
            } else {
                engine.torrents().await.map_err(internal)?
            };
            let engine = engine.clone();
            // Content paths look at the download directory, and encoding a large library
            // would hold up other requests.
            tokio::task::spawn_blocking(move || models::list(&torrents, &engine, &query))
                .await
                .map_err(internal)?
                .map(encoded)
                .map_err(internal)
        }
        "torrents/count" => {
            let filter = params
                .get("filter")
                .unwrap_or_default()
                .to_ascii_lowercase();
            let torrents = engine.torrents().await.map_err(internal)?;
            let engine = engine.clone();
            let count =
                tokio::task::spawn_blocking(move || models::count(&torrents, &engine, &filter))
                    .await
                    .map_err(internal)?;
            Ok(Json(count).into_response())
        }
        "torrents/files" | "torrents/properties" | "torrents/trackers" => {
            let torrent = find(engine, params.required("hash")?).await?;
            let Some(torrent) = torrent else {
                return if name == "torrents/trackers" {
                    Ok(Json(json!([])).into_response())
                } else {
                    Ok(StatusCode::NOT_FOUND.into_response())
                };
            };
            let value = match name.as_str() {
                "torrents/files" => models::files(&torrent),
                "torrents/properties" => models::properties(&torrent, engine, &engine.settings()),
                _ => models::trackers(&torrent),
            };
            Ok(Json(value).into_response())
        }
        "torrents/pause" | "torrents/resume" | "torrents/topprio" | "torrents/setcategory" => {
            let hashes = match targets(&params)? {
                Some(hashes) => hashes,
                None => engine
                    .torrents()
                    .await
                    .map_err(internal)?
                    .into_iter()
                    .map(|torrent| torrent.hash)
                    .collect(),
            };
            for hash in &hashes {
                match name.as_str() {
                    "torrents/pause" => engine.pause(hash).await,
                    "torrents/resume" => engine.resume(hash).await,
                    "torrents/topprio" => engine.set_priority(hash, Some(1)).await,
                    _ => {
                        let category = params.get("category").unwrap_or_default();
                        engine.set_category(hash, Some(category.to_owned())).await
                    }
                }
                .map_err(internal)?;
            }
            Ok(StatusCode::OK.into_response())
        }
        "torrents/delete" => delete(engine, &params).await,
        "torrents/add" => add(engine, params).await,
        "torrents/fileprio" => {
            let hash = params.required("hash")?;
            let ids = params
                .required("id")?
                .split('|')
                .filter_map(|v| v.parse::<usize>().ok())
                .collect::<Vec<_>>();
            if ids.is_empty() {
                return Err(bad_request("id must contain an integer"));
            }
            let priority = params
                .integer("priority")?
                .ok_or_else(|| bad_request("priority is required"))?;
            engine
                .update_file_selection(hash, &ids, priority > 0)
                .await
                .map_err(internal)?;
            Ok(StatusCode::OK.into_response())
        }
        "torrents/categories" => {
            let names = engine.torrent_categories().await.map_err(internal)?;
            Ok(Json(models::categories(
                names.iter().map(String::as_str),
                &engine.settings(),
            ))
            .into_response())
        }
        "torrents/createcategory" => {
            let name = params.get("category").unwrap_or_default().trim();
            if name.is_empty() {
                return Err(bad_request("category name is empty"));
            }
            // Categories are stored comma-separated.
            if name.contains(',') {
                return Err(bad_request("Invalid category name"));
            }
            let _guard = state.categories.lock().await;
            let settings = engine.settings();
            let mut categories: Vec<_> = models::configured_categories(&settings).collect();
            if !categories.contains(&name) {
                categories.push(name);
                engine
                    .update_setting("General:Categories", Some(&categories.join(",")))
                    .await
                    .map_err(internal)?;
            }
            Ok(StatusCode::OK.into_response())
        }
        "torrents/removecategories" => {
            let names: BTreeSet<_> = params
                .get("categories")
                .unwrap_or_default()
                .split('\n')
                .map(str::trim)
                .collect();
            let _guard = state.categories.lock().await;
            let settings = engine.settings();
            let (removed, kept): (Vec<_>, Vec<_>) =
                models::configured_categories(&settings).partition(|name| names.contains(name));
            if !removed.is_empty() {
                engine
                    .update_setting("General:Categories", Some(&kept.join(",")))
                    .await
                    .map_err(internal)?;
            }
            Ok(StatusCode::OK.into_response())
        }
        "torrents/tags" => Ok(Json(json!([])).into_response()),
        "sync/maindata" => {
            let torrents = engine.torrents().await.map_err(internal)?;
            let engine = engine.clone();
            tokio::task::spawn_blocking(move || models::sync(&torrents, &engine))
                .await
                .map_err(internal)?
                .map(encoded)
                .map_err(internal)
        }
        "transfer/info" => Ok(Json(models::transfer(engine)).into_response()),
        _ => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

/// The torrent with this hash. While the provider refuses to be asked about it, for example
/// during a cooldown, the torrent is returned as last seen instead of looking missing.
async fn find(engine: &Engine, hash: &str) -> Result<Option<Torrent>, ApiError> {
    match engine.torrent_by_hash(hash).await {
        Err(EngineError::Provider(_)) => {
            let torrents = engine.torrents().await.map_err(internal)?;
            Ok(torrents
                .into_iter()
                .find(|torrent| torrent.hash.eq_ignore_ascii_case(hash)))
        }
        result => result.map_err(internal),
    }
}

/// Deletes torrents as the finished action allows. One that cannot be deleted does not keep
/// the others; its error is returned at the end.
async fn delete(engine: &Engine, params: &Params) -> Result<Response, ApiError> {
    let local_files = params.boolean("deletefiles")?;
    let hashes = targets(params)?;
    let (data, provider) = match engine.settings().integrations.default.finished_action {
        TorrentFinishedAction::None => return Ok(StatusCode::OK.into_response()),
        TorrentFinishedAction::RemoveAllTorrents => (true, true),
        TorrentFinishedAction::RemoveProvider => (false, true),
        TorrentFinishedAction::RemoveClient => (true, false),
    };
    let options = DeleteOptions {
        data,
        provider,
        local_files,
    };
    let mut failure = None;
    for torrent in engine.torrents().await.map_err(internal)? {
        if hashes
            .as_ref()
            .is_none_or(|hashes| hashes.contains(&torrent.hash.to_ascii_lowercase()))
            && let Err(error) = engine.delete(torrent.torrent_id, options).await
        {
            let error = internal(error);
            failure.get_or_insert(error);
        }
    }
    failure.map_or_else(|| Ok(StatusCode::OK.into_response()), Err)
}

/// What `torrents/add` is asked to add.
enum Source {
    File(Bytes),
    Magnet(String),
    /// HTTP address of a torrent file, or of a redirect to a magnet link.
    Link(String),
}

/// Reads every source of the request, so that an invalid one is refused before any is added.
fn sources(params: &mut Params) -> Result<Vec<Source>, ApiError> {
    let files = std::mem::take(&mut params.files);
    let mut sources: Vec<_> = files.into_iter().map(Source::File).collect();
    for url in params.get("urls").unwrap_or_default().lines() {
        let url = url.trim();
        if url.is_empty() {
            continue;
        }
        let scheme = url.split_once(':').map_or("", |(scheme, _)| scheme);
        sources.push(if scheme.eq_ignore_ascii_case("magnet") {
            Source::Magnet(url.to_owned())
        } else if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            Source::Link(url.to_owned())
        } else {
            return Err(bad_request("Invalid torrent link format"));
        });
    }
    if sources.is_empty() {
        return Err(bad_request("urls or torrents is required"));
    }
    Ok(sources)
}

/// Adds every source, then answers `Fails.` if any was refused by rd-client or the provider.
async fn add(engine: &Engine, mut params: Params) -> Result<Response, ApiError> {
    let settings = engine.settings();
    let mut template = TorrentTemplate::from_defaults(
        &settings.integrations.default,
        settings.download_client.client,
    );
    template.finished_action = TorrentFinishedAction::None;
    if let Some(category) = params.get("category") {
        template.category = Some(category.trim().to_owned());
    }
    if let Some(priority) = params.integer("priority")? {
        template.priority = Some(priority);
    }
    let sources = sources(&mut params)?;
    // Shared by all sources: media managers give up on the request after 100 seconds.
    let deadline = Instant::now() + DEQUEUE_TIMEOUT;
    let mut added = Vec::with_capacity(sources.len());
    let mut refused = false;
    let mut failure = None;
    for source in sources {
        match add_source(engine, source, template.clone()).await {
            Ok(Some(id)) => added.push(id),
            Ok(None) => refused = true,
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    for id in added {
        match accepted(engine, id, deadline).await {
            Ok(accepted) => refused |= !accepted,
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    match failure {
        Some(error) => Err(error),
        None if refused => Ok("Fails.".into_response()),
        None => Ok("Ok.".into_response()),
    }
}

/// Queues one source and returns the torrent's id, or `None` when it is invalid or banned.
async fn add_source(
    engine: &Engine,
    source: Source,
    template: TorrentTemplate,
) -> Result<Option<Uuid>, ApiError> {
    let source = match source {
        Source::Link(url) => download_torrent_file(&url).await?,
        source => source,
    };
    let result = match &source {
        Source::File(bytes) => engine.add_torrent_file(bytes, template).await,
        Source::Magnet(link) | Source::Link(link) => engine.add_magnet(link, template).await,
    };
    match result {
        Ok(torrent) => Ok(Some(torrent.torrent_id)),
        Err(EngineError::Message(message)) => {
            // The message quotes the link or its trackers, which may carry a passkey.
            let reason = if message.starts_with("Cannot add torrent") {
                "banned tracker"
            } else {
                "invalid magnet link or torrent file"
            };
            tracing::warn!(reason, "Refused a torrent of the qBittorrent API");
            Ok(None)
        }
        Err(error) => Err(internal(error)),
    }
}

/// Largest `.torrent` file `torrents/add` downloads from a URL.
const TORRENT_FILE_LIMIT: usize = 10 * 1024 * 1024;

/// Client shared by every `torrents/add` URL download, built on first use.
static TORRENT_FILE_CLIENT: tokio::sync::OnceCell<reqwest::Client> =
    tokio::sync::OnceCell::const_new();

/// Downloads a `.torrent` file for `torrents/add`, answering 502 with a generic message on
/// failure; the cause is logged without the URL, which may carry a tracker passkey.
async fn download_torrent_file(url: &str) -> Result<Source, ApiError> {
    fetch_torrent_file(url).await.map_err(|error| {
        let host = url::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
        tracing::warn!(%host, error = format!("{error:#}"), "Cannot download a torrent file");
        ApiError::new(StatusCode::BAD_GATEWAY, "Cannot download the torrent file")
    })
}

/// Follows a link of an indexer, which leads to a torrent file or redirects to a magnet link.
async fn fetch_torrent_file(url: &str) -> anyhow::Result<Source> {
    let client = TORRENT_FILE_CLIENT
        .get_or_try_init(|| async {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::limited(5))
                // The indexer's download URL can include a private tracker key.
                .referer(false)
                .user_agent(concat!("rd-client/", env!("CARGO_PKG_VERSION")))
                .build()
        })
        .await?;
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)?;
    if response.status().is_redirection() {
        // The client follows only redirects to HTTP addresses.
        let magnet = response
            .headers()
            .get(header::LOCATION)
            .and_then(|location| location.to_str().ok())
            .filter(|location| {
                location
                    .split_once(':')
                    .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("magnet"))
            });
        return match magnet {
            Some(link) => Ok(Source::Magnet(link.to_owned())),
            None => anyhow::bail!("the response redirects to an unsupported address"),
        };
    }
    let limit = TORRENT_FILE_LIMIT as u64;
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        anyhow::bail!("the response is larger than {TORRENT_FILE_LIMIT} bytes");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if body.len() + chunk.len() > TORRENT_FILE_LIMIT {
            anyhow::bail!("the response is larger than {TORRENT_FILE_LIMIT} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Source::File(body.into()))
}

/// How long `torrents/add` waits for the provider to take the torrents.
#[cfg(not(test))]
const DEQUEUE_TIMEOUT: Duration = Duration::from_secs(90);
#[cfg(test)]
const DEQUEUE_TIMEOUT: Duration = Duration::from_millis(250);

/// Whether the provider took the torrent, or it is still queued at the deadline.
async fn accepted(engine: &Engine, id: Uuid, deadline: Instant) -> Result<bool, ApiError> {
    // Late torrents still get one look, since the provider may already have refused them.
    let left = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(100));
    match engine
        .wait_until_dequeued(id, left)
        .await
        .map_err(internal)?
    {
        WaitOutcome::TimedOut => Ok(true),
        WaitOutcome::Missing | WaitOutcome::Shutdown => Ok(false),
        WaitOutcome::Dequeued | WaitOutcome::Completed => match engine.torrent(id).await {
            Ok(torrent) => Ok(torrent.is_some_and(|torrent| {
                torrent.error.is_none() && torrent.rd_status != Some(TorrentStatus::Error)
            })),
            // The provider has the torrent and only refuses to report on it for now.
            Err(EngineError::Provider(_)) => Ok(true),
            Err(error) => Err(internal(error)),
        },
    }
}
