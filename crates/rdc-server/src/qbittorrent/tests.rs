use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use rdc_engine::testing::{ProviderCall, ProviderOperation, TestEngine};
use rdc_model::{TorrentStatus, settings::Settings};
use serde_json::Value;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tower::ServiceExt;

use crate::{http::AppBuilder, logging};

struct Fixture {
    test: TestEngine,
    sessions: Sessions,
    disabled: Arc<AtomicBool>,
}

impl Fixture {
    async fn new(mut settings: Settings) -> Self {
        settings.general.tracker_enrichment_list = None;
        settings.provider.api_key = "test-token".to_owned();
        let test = TestEngine::with_settings(settings).await.unwrap();
        test.store
            .users()
            .create("alice", "Passw0rd!")
            .await
            .unwrap();
        let sessions = Sessions::open(test.store.clone(), &test.tempdir.path().join("key"))
            .await
            .unwrap();
        Self {
            test,
            sessions,
            disabled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn app(&self, base: &str) -> Router {
        let disabled = self.disabled.clone();
        let policy = AuthPolicy::new(
            self.sessions.clone(),
            Arc::new(move || disabled.load(Ordering::Relaxed)),
        );
        let (_, logs) = logging::subscriber(io::sink);
        AppBuilder::new(base, logs)
            .merge(
                router(self.test.engine.clone(), self.sessions.clone(), policy),
                PATHS,
            )
            .build(())
    }

    async fn login(&self, app: &Router, base: &str, prefix: &str) -> String {
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("{base}{prefix}/auth/login"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=alice&password=Passw0rd%21"))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(
            cookie.contains(&format!("Path={base}/"))
                || base.is_empty() && cookie.contains("Path=/")
        );
        cookie.split(';').next().unwrap().to_owned()
    }
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    cookie: Option<&str>,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> Response {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    if let Some(kind) = content_type {
        request = request.header(header::CONTENT_TYPE, kind);
    }
    app.clone()
        .oneshot(request.body(body.into()).unwrap())
        .await
        .unwrap()
}

async fn text(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 30_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}
async fn json_response(response: Response) -> Value {
    serde_json::from_str(&text(response).await).unwrap()
}

const MAGNET1: &str = "magnet:?xt=urn:btih:1111111111111111111111111111111111111111&dn=Movie1";
const MAGNET2: &str = "magnet:?xt=urn:btih:2222222222222222222222222222222222222222&dn=Movie2";
const FILE: &[u8] =
    b"d4:infod6:lengthi1e4:name5:Movie12:piece lengthi1e6:pieces20:abcdefghijklmnopqrstee";

#[tokio::test]
async fn login_cookie_authentication_and_unknown_paths_obey_base_path() {
    let fixture = Fixture::new(Settings::default()).await;
    for base in ["", "/rd"] {
        let app = fixture.app(base);
        assert_eq!(
            text(
                call(
                    &app,
                    Method::GET,
                    &format!("{base}/version/api"),
                    None,
                    None,
                    Body::empty()
                )
                .await
            )
            .await,
            "20"
        );
        for prefix in ["/api/v2", "/qbittorrent/api/v2"] {
            let protected = format!("{base}{prefix}/app/preferences");
            assert_eq!(
                call(&app, Method::GET, &protected, None, None, Body::empty())
                    .await
                    .status(),
                StatusCode::FORBIDDEN
            );
            let invalid = call(
                &app,
                Method::POST,
                &format!("{base}{prefix}/auth/login"),
                None,
                Some("application/x-www-form-urlencoded"),
                "username=alice&password=nope",
            )
            .await;
            assert_eq!(text(invalid).await, "Fails.");
            let cookie = fixture.login(&app, base, prefix).await;
            let response = call(
                &app,
                Method::POST,
                &protected,
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await;
            let preferences = json_response(response).await;
            assert_eq!(preferences["web_ui_username"], "alice");
            assert!(
                preferences["save_path"]
                    .as_str()
                    .unwrap()
                    .ends_with(std::path::MAIN_SEPARATOR)
            );
            assert_eq!(preferences["scan_dirs"], json!({}));
            for (path, expected) in [("app/version", "v4.3.2"), ("app/webapiVersion", "2.7")] {
                assert_eq!(
                    text(
                        call(
                            &app,
                            Method::GET,
                            &format!("{base}{prefix}/{path}"),
                            None,
                            None,
                            Body::empty()
                        )
                        .await
                    )
                    .await,
                    expected
                );
            }
            assert_eq!(
                json_response(
                    call(
                        &app,
                        Method::GET,
                        &format!("{base}{prefix}/app/buildInfo"),
                        None,
                        None,
                        Body::empty()
                    )
                    .await
                )
                .await["bitness"],
                64
            );
            let logout = call(
                &app,
                Method::POST,
                &format!("{base}{prefix}/auth/logout"),
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await;
            assert_eq!(logout.status(), StatusCode::OK);
            assert!(logout.headers().contains_key(header::SET_COOKIE));
        }
        assert_eq!(
            call(
                &app,
                Method::GET,
                &format!("{base}/qbittorrent/api/v2/nonexistent"),
                None,
                None,
                Body::empty()
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(
                &app,
                Method::GET,
                &format!("{base}/QBITTORRENT/other"),
                None,
                None,
                Body::empty()
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
    }
    fixture.disabled.store(true, Ordering::Relaxed);
    let app = fixture.app("");
    let login = call(
        &app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(login.status(), StatusCode::OK);
    assert!(!login.headers().contains_key(header::SET_COOKIE));
    assert_eq!(text(login).await, "Ok.");
    assert_eq!(
        call(
            &app,
            Method::GET,
            "/api/v2/app/preferences",
            None,
            None,
            Body::empty()
        )
        .await
        .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn additions_filters_models_mutations_and_deletion_work_for_both_prefixes() {
    for prefix in ["/api/v2", "/qbittorrent/api/v2"] {
        let mut settings = Settings::default();
        settings.integrations.default.category = Some("default".to_owned());
        let fixture = Fixture::new(settings).await;
        let app = fixture.app("");
        let cookie = fixture.login(&app, "", prefix).await;
        let add = call(
            &app,
            Method::POST,
            &format!("{prefix}/torrents/add"),
            Some(&cookie),
            Some("application/x-www-form-urlencoded"),
            format!(
                "urls={}%0D%0A{}&priority=7",
                url::form_urlencoded::byte_serialize(MAGNET1.as_bytes()).collect::<String>(),
                url::form_urlencoded::byte_serialize(MAGNET2.as_bytes()).collect::<String>()
            ),
        )
        .await;
        assert_eq!(text(add).await, "Ok.");
        let torrents = fixture.test.engine.torrents().await.unwrap();
        assert_eq!(torrents.len(), 2);
        assert!(
            torrents
                .iter()
                .all(|torrent| torrent.category.as_deref() == Some("default")
                    && torrent.priority == Some(7))
        );
        let hash = &torrents[0].hash;
        let filtered = json_response(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/info?FILTER=all&CATEGORY=default&HASHES={hash}"),
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await,
        )
        .await;
        assert_eq!(filtered.as_array().unwrap().len(), 1);
        assert_eq!(filtered[0]["hash"], hash.as_str());
        assert_eq!(filtered[0]["category"], "default");
        assert!(filtered[0]["progress"].is_number());
        let wrong = json_response(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/info?category=DEFAULT"),
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await,
        )
        .await;
        assert_eq!(wrong, json!([]));
        assert_eq!(
            json_response(
                call(
                    &app,
                    Method::GET,
                    &format!("{prefix}/torrents/count?filter=all"),
                    Some(&cookie),
                    None,
                    Body::empty()
                )
                .await
            )
            .await,
            2
        );
        let mut seeded = fixture
            .test
            .engine
            .torrent_by_hash(hash)
            .await
            .unwrap()
            .unwrap();
        seeded.set_files(&[
            rdc_model::RemoteFile {
                id: 7,
                path: "/good.mkv".to_owned(),
                bytes: 100,
                selected: true,
                download_link: None,
            },
            rdc_model::RemoteFile {
                id: 9,
                path: "/skip.exe".to_owned(),
                bytes: 200,
                selected: false,
                download_link: None,
            },
        ]);
        fixture
            .test
            .store
            .torrents()
            .update_rd_data(&seeded)
            .await
            .unwrap();
        let files = json_response(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/files?hash={hash}"),
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await,
        )
        .await;
        assert_eq!(files[0]["index"], 0);
        assert_eq!(files[0]["name"], "Movie1/good.mkv");
        assert_eq!(files[0]["priority"], 1);
        assert_eq!(files[1]["priority"], 0);
        assert_eq!(
            call(
                &app,
                Method::POST,
                &format!("{prefix}/torrents/filePrio"),
                Some(&cookie),
                Some("application/x-www-form-urlencoded"),
                format!("hash={hash}&id=1|bad&priority=1")
            )
            .await
            .status(),
            StatusCode::OK
        );
        let files = json_response(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/files?hash={hash}"),
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await,
        )
        .await;
        assert_eq!(files[1]["priority"], 1);
        let properties = json_response(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/properties?hash={hash}"),
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await,
        )
        .await;
        assert_eq!(properties["total_downloaded"], 0);
        assert_eq!(properties["created_by"], "rd-client");
        assert_eq!(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/files?hash=unknown"),
                Some(&cookie),
                None,
                Body::empty()
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        for endpoint in ["pause", "resume", "topPrio", "setCategory"] {
            let body = format!("hashes={hash}&category=changed");
            let response = call(
                &app,
                Method::POST,
                &format!("{prefix}/torrents/{endpoint}"),
                Some(&cookie),
                Some("application/x-www-form-urlencoded"),
                body,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{endpoint}");
        }
        assert_eq!(
            fixture
                .test
                .engine
                .torrent_by_hash(hash)
                .await
                .unwrap()
                .unwrap()
                .category
                .as_deref(),
            Some("changed")
        );
        let categories = json_response(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/categories"),
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await,
        )
        .await;
        assert!(categories["changed"]["savePath"].is_string());
        let create = call(
            &app,
            Method::POST,
            &format!("{prefix}/torrents/createCategory"),
            Some(&cookie),
            Some("application/x-www-form-urlencoded"),
            "category=Shows",
        )
        .await;
        assert_eq!(create.status(), StatusCode::OK);
        let categories = json_response(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/categories"),
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await,
        )
        .await;
        assert_eq!(categories["Shows"]["name"], "Shows");
        assert_eq!(
            call(
                &app,
                Method::POST,
                &format!("{prefix}/torrents/removeCategories"),
                Some(&cookie),
                Some("application/x-www-form-urlencoded"),
                "categories=Shows"
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            json_response(
                call(
                    &app,
                    Method::GET,
                    &format!("{prefix}/torrents/tags"),
                    Some(&cookie),
                    None,
                    Body::empty()
                )
                .await
            )
            .await,
            json!([])
        );
        assert!(
            json_response(
                call(
                    &app,
                    Method::GET,
                    &format!("{prefix}/sync/maindata"),
                    Some(&cookie),
                    None,
                    Body::empty()
                )
                .await
            )
            .await["torrents"][hash]
                .is_object()
        );
        let transfer = json_response(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/transfer/info"),
                Some(&cookie),
                None,
                Body::empty(),
            )
            .await,
        )
        .await;
        assert_eq!(
            transfer["dl_info_speed"],
            fixture.test.engine.active_download_speed_sum()
        );
        assert_eq!(
            transfer["dl_info_data"],
            fixture.test.engine.session_downloaded_bytes()
        );
        let local_root = &fixture.test.engine.settings().download_client.download_path;
        let removed = std::path::Path::new(local_root)
            .join("changed")
            .join(torrents[0].rd_name.as_deref().unwrap());
        let kept = std::path::Path::new(local_root)
            .join("default")
            .join(torrents[1].rd_name.as_deref().unwrap());
        std::fs::create_dir_all(&removed).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(removed.join("payload"), b"data").unwrap();
        std::fs::write(kept.join("payload"), b"data").unwrap();
        assert_eq!(
            call(
                &app,
                Method::POST,
                &format!("{prefix}/torrents/delete"),
                Some(&cookie),
                Some("application/x-www-form-urlencoded"),
                format!("hashes={hash}&deleteFiles=true")
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert!(!removed.exists());
        assert_eq!(
            call(
                &app,
                Method::POST,
                &format!("{prefix}/torrents/delete"),
                Some(&cookie),
                Some("application/x-www-form-urlencoded"),
                format!("hashes={}&deleteFiles=false", torrents[1].hash)
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert!(kept.join("payload").exists());
        assert!(
            fixture
                .test
                .engine
                .torrent_by_hash(hash)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            fixture
                .test
                .fake
                .calls()
                .iter()
                .any(|call| matches!(call, ProviderCall::Delete { .. }))
        );
    }
}

#[tokio::test]
async fn uploaded_files_use_priority_and_default_category() {
    let mut settings = Settings::default();
    settings.integrations.default.category = Some("media".to_owned());
    let fixture = Fixture::new(settings).await;
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let mut multipart = b"--boundary\r\nContent-Disposition: form-data; name=\"priority\"\r\n\r\n5\r\n--boundary\r\nContent-Disposition: form-data; name=\"torrents\"; filename=\"movie.torrent\"\r\nContent-Type: application/x-bittorrent\r\n\r\n".to_vec();
    multipart.extend_from_slice(FILE);
    multipart.extend_from_slice(b"\r\n--boundary--\r\n");
    let response = call(
        &app,
        Method::POST,
        "/api/v2/torrents/add",
        Some(&cookie),
        Some("multipart/form-data; boundary=boundary"),
        multipart,
    )
    .await;
    assert_eq!(text(response).await, "Ok.");
    let torrent = fixture.test.engine.torrents().await.unwrap().pop().unwrap();
    assert_eq!(torrent.priority, Some(5));
    assert_eq!(torrent.category.as_deref(), Some("media"));
    assert_eq!(torrent.rd_status, Some(TorrentStatus::Queued));
}

#[tokio::test]
async fn queued_add_returns_ok_after_bounded_provider_wait() {
    let fixture = Fixture::new(Settings::default()).await;
    fixture
        .test
        .engine
        .update_setting("Provider:ApiKey", Some(""))
        .await
        .unwrap();
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let response = call(
        &app,
        Method::POST,
        "/api/v2/torrents/add",
        Some(&cookie),
        Some("application/x-www-form-urlencoded"),
        format!(
            "urls={}",
            url::form_urlencoded::byte_serialize(MAGNET1.as_bytes()).collect::<String>()
        ),
    )
    .await;
    assert_eq!(text(response).await, "Ok.");
    let torrent = fixture.test.engine.torrents().await.unwrap().pop().unwrap();
    assert!(torrent.rd_id.is_none());
}

#[tokio::test]
async fn http_torrent_url_uses_requested_priority() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/movie"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(FILE))
        .mount(&server)
        .await;
    let fixture = Fixture::new(Settings::default()).await;
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("urls", &format!("{}/movie", server.uri()))
        .append_pair("priority", "3")
        .finish();
    let response = call(
        &app,
        Method::POST,
        "/api/v2/torrents/add",
        Some(&cookie),
        Some("application/x-www-form-urlencoded"),
        query,
    )
    .await;
    assert_eq!(text(response).await, "Ok.");
    let torrent = fixture.test.engine.torrents().await.unwrap().pop().unwrap();
    assert_eq!(torrent.priority, Some(3));
    assert!(torrent.is_file);
}

#[tokio::test]
async fn info_filters_by_hash_and_category_keep_list_positions() {
    let fixture = Fixture::new(Settings::default()).await;
    for (magnet, category) in [(MAGNET1, "movies"), (MAGNET2, "tv")] {
        fixture
            .test
            .engine
            .add_magnet(
                magnet,
                TorrentTemplate {
                    category: Some(category.to_owned()),
                    ..TorrentTemplate::default()
                },
            )
            .await
            .unwrap();
    }
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let get = |query: &'static str| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            json_response(
                call(
                    &app,
                    Method::GET,
                    &format!("/api/v2/torrents/info{query}"),
                    Some(&cookie),
                    None,
                    Body::empty(),
                )
                .await,
            )
            .await
        }
    };
    // Only stable fields: others carry the current time.
    let identities = |items: Value| {
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| (item["hash"].clone(), item["priority"].clone()))
            .collect::<Vec<_>>()
    };
    let all = get("").await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    assert_eq!(
        identities(get("?hashes=all").await),
        identities(all.clone())
    );
    let tv = all
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["category"] == "tv")
        .unwrap()
        .clone();
    let expected = identities(json!([tv]));
    assert_eq!(
        identities(get("?hashes=2222222222222222222222222222222222222222").await),
        expected
    );
    assert_eq!(identities(get("?category=tv").await), expected);
    assert_eq!(identities(get("?category=tv&hashes=ALL").await), expected);
    let hash = tv["hash"].as_str().unwrap().to_ascii_uppercase();
    let by_hash = json_response(
        call(
            &app,
            Method::GET,
            &format!("/api/v2/torrents/info?hashes=0000|{hash}"),
            Some(&cookie),
            None,
            Body::empty(),
        )
        .await,
    )
    .await;
    assert_eq!(identities(by_hash), expected);
    assert_eq!(get("?category=music").await, json!([]));
}

#[tokio::test]
async fn http_torrent_url_failures_are_capped_and_generic() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/huge"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'd'; 10 * 1024 * 1024 + 1]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/missing"))
        .respond_with(ResponseTemplate::new(404).set_body_string("secret internal page"))
        .mount(&server)
        .await;
    let fixture = Fixture::new(Settings::default()).await;
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    for name in ["huge", "missing"] {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("urls", &format!("{}/{name}?passkey=hidden", server.uri()))
            .finish();
        let response = call(
            &app,
            Method::POST,
            "/api/v2/torrents/add",
            Some(&cookie),
            Some("application/x-www-form-urlencoded"),
            form,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{name}");
        assert_eq!(text(response).await, "Cannot download the torrent file");
    }
    assert_eq!(fixture.test.engine.torrents().await.unwrap().len(), 0);
}

#[tokio::test]
async fn auxiliary_endpoints_and_binding_errors_keep_expected_statuses() {
    let fixture = Fixture::new(Settings::default()).await;
    let app = fixture.app("");
    for prefix in ["/api/v2", "/qbittorrent/api/v2"] {
        let cookie = fixture.login(&app, "", prefix).await;
        for (suffix, get) in [
            ("app/shutdown", StatusCode::OK),
            ("app/setPreferences", StatusCode::OK),
            ("torrents/setShareLimits", StatusCode::METHOD_NOT_ALLOWED),
            ("torrents/createTags", StatusCode::METHOD_NOT_ALLOWED),
            ("torrents/setForcestart", StatusCode::METHOD_NOT_ALLOWED),
        ] {
            for (method, status) in [(Method::GET, get), (Method::POST, StatusCode::OK)] {
                assert_eq!(
                    call(
                        &app,
                        method,
                        &format!("{prefix}/{suffix}"),
                        Some(&cookie),
                        None,
                        Body::empty()
                    )
                    .await
                    .status(),
                    status,
                    "{suffix}"
                );
            }
        }
        assert_eq!(
            text(
                call(
                    &app,
                    Method::GET,
                    &format!("{prefix}/app/defaultSavePath"),
                    Some(&cookie),
                    None,
                    Body::empty()
                )
                .await
            )
            .await,
            Root::new(&fixture.test.engine.settings()).path()
        );
        let unknown = json_response(
            call(
                &app,
                Method::POST,
                &format!("{prefix}/torrents/trackers"),
                Some(&cookie),
                Some("application/x-www-form-urlencoded"),
                "hash=missing",
            )
            .await,
        )
        .await;
        assert_eq!(unknown, json!([]));
        let invalid = [
            ("torrents/pause", "", StatusCode::BAD_REQUEST),
            (
                "torrents/filePrio",
                "hash=missing&id=abc&priority=1",
                StatusCode::BAD_REQUEST,
            ),
            (
                "torrents/createCategory",
                "category=",
                StatusCode::BAD_REQUEST,
            ),
            (
                "torrents/createCategory",
                "category=a%2Cb",
                StatusCode::BAD_REQUEST,
            ),
            ("torrents/add", "urls=", StatusCode::BAD_REQUEST),
            ("torrents/add", "category=tv", StatusCode::BAD_REQUEST),
            (
                "torrents/delete",
                "hashes=all&deleteFiles=maybe",
                StatusCode::BAD_REQUEST,
            ),
        ];
        for (suffix, form, status) in invalid {
            assert_eq!(
                call(
                    &app,
                    Method::POST,
                    &format!("{prefix}/{suffix}"),
                    Some(&cookie),
                    Some("application/x-www-form-urlencoded"),
                    form
                )
                .await
                .status(),
                status,
                "{suffix}"
            );
        }
        assert_eq!(fixture.test.engine.settings().general.categories, None);
        assert_eq!(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/createCategory?category=ignored"),
                Some(&cookie),
                None,
                Body::empty()
            )
            .await
            .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            call(
                &app,
                Method::GET,
                &format!("{prefix}/torrents/add"),
                Some(&cookie),
                None,
                Body::empty()
            )
            .await
            .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        for content_type in [None, Some("application/json")] {
            assert_eq!(
                call(
                    &app,
                    Method::POST,
                    &format!("{prefix}/torrents/add"),
                    Some(&cookie),
                    content_type,
                    Body::empty()
                )
                .await
                .status(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{content_type:?}"
            );
        }
    }
}

#[tokio::test]
async fn failed_provider_state_returns_fails_after_dequeue() {
    let fixture = Fixture::new(Settings::default()).await;
    let torrent = fixture
        .test
        .engine
        .add_magnet(MAGNET1, TorrentTemplate::default())
        .await
        .unwrap();
    fixture
        .test
        .fake
        .set_status(torrent.rd_id.unwrap(), TorrentStatus::Error);
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let response = call(
        &app,
        Method::POST,
        "/api/v2/torrents/add",
        Some(&cookie),
        Some("application/x-www-form-urlencoded"),
        format!(
            "urls={}",
            url::form_urlencoded::byte_serialize(MAGNET1.as_bytes()).collect::<String>()
        ),
    )
    .await;
    assert_eq!(text(response).await, "Fails.");
}

#[tokio::test]
async fn repeated_failed_logins_lock_the_name_out_even_with_the_right_password() {
    let fixture = Fixture::new(Settings::default()).await;
    let app = fixture.app("");
    let attempt = |password: &'static str| {
        call(
            &app,
            Method::POST,
            "/api/v2/auth/login",
            None,
            Some("application/x-www-form-urlencoded"),
            format!("username=alice&password={password}"),
        )
    };
    for _ in 0..5 {
        assert_eq!(text(attempt("guess").await).await, "Fails.");
    }
    let locked = attempt("Passw0rd%21").await;
    assert_eq!(locked.status(), StatusCode::FORBIDDEN);
    assert!(!locked.headers().contains_key(header::SET_COOKIE));
}

#[tokio::test]
async fn state_changes_need_a_same_origin_post() {
    let fixture = Fixture::new(Settings::default()).await;
    let torrent = fixture
        .test
        .engine
        .add_magnet(MAGNET1, TorrentTemplate::default())
        .await
        .unwrap();
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let delete = call(
        &app,
        Method::GET,
        &format!(
            "/api/v2/torrents/delete?hashes={}&deleteFiles=true",
            torrent.hash
        ),
        Some(&cookie),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(delete.status(), StatusCode::METHOD_NOT_ALLOWED);

    let set_category = |source: Option<(header::HeaderName, &'static str)>, category: &str| {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/api/v2/torrents/setCategory")
            .header(header::HOST, "rdclient.lan:6500")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some((name, value)) = source {
            request = request.header(name, value);
        }
        let body = format!("hashes={}&category={category}", torrent.hash);
        app.clone().oneshot(request.body(Body::from(body)).unwrap())
    };
    for source in [
        (header::ORIGIN, "http://evil.example"),
        (header::ORIGIN, "http://rdclient.lan:6501"),
        (header::ORIGIN, "null"),
        (header::REFERER, "http://evil.example/page"),
    ] {
        let response = set_category(Some(source.clone()), "planted").await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{source:?}");
    }
    let stored = fixture
        .test
        .engine
        .torrent(torrent.torrent_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.category, None, "rejected requests change nothing");

    for (source, category) in [
        (Some((header::ORIGIN, "http://rdclient.lan:6500")), "ui"),
        (
            Some((header::REFERER, "http://RDCLIENT.lan:6500/#/torrents")),
            "referred",
        ),
        (None, "sonarr"),
    ] {
        let response = set_category(source, category).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{category}");
        let stored = fixture
            .test
            .engine
            .torrent(torrent.torrent_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.category.as_deref(), Some(category));
    }
}

fn form(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// Posts a form to an endpoint and returns the status and text of the response.
async fn post_form(
    app: &Router,
    cookie: &str,
    endpoint: &str,
    pairs: &[(&str, &str)],
) -> (StatusCode, String) {
    let response = call(
        app,
        Method::POST,
        &format!("/api/v2/{endpoint}"),
        Some(cookie),
        Some("application/x-www-form-urlencoded"),
        form(pairs),
    )
    .await;
    (response.status(), text(response).await)
}

#[tokio::test]
async fn an_invalid_link_adds_nothing_and_blank_lines_are_ignored() {
    let fixture = Fixture::new(Settings::default()).await;
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let urls = format!("{MAGNET1}\nftp://example.com/x?passkey=hidden");
    let (status, body) = post_form(&app, &cookie, "torrents/add", &[("urls", &urls)]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.contains("hidden"), "{body}");
    assert_eq!(fixture.test.engine.torrents().await.unwrap().len(), 0);

    let urls = format!("\n{MAGNET1}\r\n\r\n  {MAGNET2}\n");
    let ok = (StatusCode::OK, "Ok.".to_owned());
    assert_eq!(
        post_form(&app, &cookie, "torrents/add", &[("urls", &urls)]).await,
        ok
    );
    assert_eq!(fixture.test.engine.torrents().await.unwrap().len(), 2);
}

#[tokio::test]
async fn refused_torrents_answer_fails_without_dropping_the_others() {
    let fixture = Fixture::new(Settings::default()).await;
    fixture
        .test
        .engine
        .update_setting("General:BannedTrackers", Some("banned.example"))
        .await
        .unwrap();
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let fails = (StatusCode::OK, "Fails.".to_owned());
    let banned = format!("{MAGNET2}&tr=http%3A%2F%2Fbanned.example%2Fhidden%2Fannounce");
    for refused in ["magnet:?xt=urn:btih:short", banned.as_str()] {
        assert_eq!(
            post_form(&app, &cookie, "torrents/add", &[("urls", refused)]).await,
            fails,
            "{refused}"
        );
    }
    assert_eq!(fixture.test.engine.torrents().await.unwrap().len(), 0);
    let urls = format!("{banned}\n{MAGNET1}");
    assert_eq!(
        post_form(&app, &cookie, "torrents/add", &[("urls", &urls)]).await,
        fails
    );
    let torrents = fixture.test.engine.torrents().await.unwrap();
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0].rd_name.as_deref(), Some("Movie1"));
}

#[tokio::test]
async fn indexer_links_may_redirect_to_a_magnet() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    let server = MockServer::start().await;
    for (from, to) in [
        ("/download", "/magnet"),
        ("/magnet", MAGNET1),
        ("/other", "ftp://example.com/x"),
    ] {
        Mock::given(method("GET"))
            .and(path(from))
            .respond_with(ResponseTemplate::new(302).insert_header("location", to))
            .mount(&server)
            .await;
    }
    let fixture = Fixture::new(Settings::default()).await;
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let url = format!("{}/other", server.uri());
    let (status, _) = post_form(&app, &cookie, "torrents/add", &[("urls", &url)]).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let url = format!("{}/download?passkey=private", server.uri());
    assert_eq!(
        post_form(&app, &cookie, "torrents/add", &[("urls", &url)]).await,
        (StatusCode::OK, "Ok.".to_owned())
    );
    let requests = server.received_requests().await.unwrap();
    let redirect = requests.iter().find(|r| r.url.path() == "/magnet").unwrap();
    assert!(!redirect.headers.contains_key("referer"));
    let torrent = fixture.test.engine.torrents().await.unwrap().pop().unwrap();
    assert_eq!(torrent.rd_name.as_deref(), Some("Movie1"));
    assert!(!torrent.is_file);
}

#[tokio::test]
async fn a_provider_cooldown_keeps_torrents_visible_and_removable() {
    let fixture = Fixture::new(Settings::default()).await;
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let limit = || {
        fixture
            .test
            .fake
            .queue_rate_limit(ProviderOperation::Refresh, Duration::from_secs(60));
    };
    // Refused both while the torrent is sent and when its state is read back.
    limit();
    limit();
    assert_eq!(
        post_form(&app, &cookie, "torrents/add", &[("urls", MAGNET1)]).await,
        (StatusCode::OK, "Ok.".to_owned())
    );
    let hash = "1111111111111111111111111111111111111111";
    for endpoint in ["properties", "files", "trackers"] {
        limit();
        let path = format!("/api/v2/torrents/{endpoint}?hash={hash}");
        let response = call(&app, Method::GET, &path, Some(&cookie), None, Body::empty()).await;
        assert_eq!(response.status(), StatusCode::OK, "{endpoint}");
    }
    limit();
    let (status, _) = post_form(
        &app,
        &cookie,
        "torrents/delete",
        &[("hashes", hash), ("deleteFiles", "1")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fixture.test.engine.torrents().await.unwrap().len(), 0);
}

#[tokio::test]
async fn actions_on_all_torrents_reach_every_one() {
    let fixture = Fixture::new(Settings::default()).await;
    let app = fixture.app("");
    let cookie = fixture.login(&app, "", "/api/v2").await;
    let urls = format!("{MAGNET1}\n{MAGNET2}");
    post_form(&app, &cookie, "torrents/add", &[("urls", &urls)]).await;
    for (endpoint, value) in [("setCategory", "tv"), ("topPrio", "")] {
        let (status, _) = post_form(
            &app,
            &cookie,
            &format!("torrents/{endpoint}"),
            &[("hashes", "all"), ("category", value)],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{endpoint}");
    }
    let torrents = fixture.test.engine.torrents().await.unwrap();
    assert_eq!(torrents.len(), 2);
    for torrent in &torrents {
        assert_eq!(torrent.category.as_deref(), Some("tv"));
        assert_eq!(torrent.priority, Some(1));
    }
    post_form(&app, &cookie, "torrents/delete", &[("hashes", "all")]).await;
    assert_eq!(fixture.test.engine.torrents().await.unwrap().len(), 0);
}
