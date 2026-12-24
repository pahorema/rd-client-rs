//! The qBittorrent API as Sonarr and Radarr use it, on the assembled application.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use rdc_engine::testing::TestEngine;
use rdc_model::{RemoteFile, Torrent, settings::Settings};
use rdc_server::{
    app,
    auth::{AuthPolicy, Sessions},
    logging,
};
use rdc_store::{NewTorrent, RetryOnError};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";
const MAGNET: &str = "magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567\
                      &dn=Show.S01E01.1080p&tr=http%3A%2F%2Ftracker.example%2Fannounce";

/// A media manager signed in to an isolated application.
struct Client {
    test: TestEngine,
    router: Router,
    cookie: String,
}

impl Client {
    async fn new(mut settings: Settings) -> Self {
        settings.general.tracker_enrichment_list = None;
        "test-token".clone_into(&mut settings.provider.api_key);
        let test = TestEngine::with_settings(settings).await.expect("engine");
        let users = test.store.users();
        users.create("sonarr", "Passw0rd!").await.expect("account");
        let sessions = Sessions::open(test.store.clone(), &test.tempdir.path().join("key"))
            .await
            .expect("sessions");
        let (_, logs) = logging::subscriber(std::io::sink);
        let router = app::build(
            app::Backend {
                engine: test.engine.clone(),
                store: test.store.clone(),
                policy: AuthPolicy::new(sessions.clone(), Arc::new(|| false)),
                sessions,
            },
            "",
            logs,
            CancellationToken::new(),
        );
        let mut client = Self {
            test,
            router,
            cookie: String::new(),
        };
        let login = [("username", "sonarr"), ("password", "Passw0rd!")];
        let request = client.form("auth/login", &login);
        let response = client.router.clone().oneshot(request).await;
        let response = response.expect("login response");
        let cookie = response.headers()[header::SET_COOKIE].to_str();
        let cookie = cookie.expect("text cookie").split(';').next();
        cookie.expect("SID pair").clone_into(&mut client.cookie);
        client
    }

    fn form(&self, endpoint: &str, pairs: &[(&str, &str)]) -> Request<Body> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish();
        Request::post(format!("/api/v2/{endpoint}"))
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .expect("form request")
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, String) {
        let response = self.router.clone().oneshot(request).await;
        let response = response.expect("response");
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await;
        let body = String::from_utf8(body.expect("body").to_vec());
        (status, body.expect("UTF-8 body"))
    }

    async fn get(&self, endpoint: &str) -> String {
        let request = Request::get(format!("/api/v2/{endpoint}"))
            .header(header::COOKIE, &self.cookie)
            .body(Body::empty())
            .expect("request");
        let (status, body) = self.send(request).await;
        assert_eq!(status, StatusCode::OK, "{endpoint}: {body}");
        body
    }

    async fn json(&self, endpoint: &str) -> Value {
        serde_json::from_str(&self.get(endpoint).await).expect("JSON body")
    }

    async fn post(&self, endpoint: &str, pairs: &[(&str, &str)]) -> String {
        let (status, body) = self.send(self.form(endpoint, pairs)).await;
        assert_eq!(status, StatusCode::OK, "{endpoint}: {body}");
        body
    }

    fn downloads(&self) -> PathBuf {
        PathBuf::from(&self.test.engine.settings().download_client.download_path)
    }

    /// Stores a finished torrent whose only file is `<name>/<name>.mkv`.
    async fn seed(&self, index: usize, name: &str, category: &str) {
        let torrents = self.test.store.torrents();
        let template = Torrent {
            category: Some(category.to_owned()),
            ..Torrent::default()
        };
        let mut torrent = torrents
            .add(&NewTorrent {
                rd_id: None,
                hash: &format!("{index:040x}"),
                payload: None,
                is_file: false,
                download_client: template.download_client,
                template: &template,
            })
            .await
            .expect("stored torrent");
        torrent.rd_name = Some(name.to_owned());
        torrent.rd_size = Some(4);
        torrent.set_files(&[RemoteFile {
            id: 1,
            path: format!("/{name}/{name}.mkv"),
            bytes: 4,
            selected: true,
            download_link: None,
        }]);
        let stored = torrents.update_rd_data(&torrent).await;
        stored.expect("stored provider data");
        self.complete(&torrent, None).await;
    }

    async fn complete(&self, torrent: &Torrent, error: Option<&str>) {
        let torrents = self.test.store.torrents();
        let now = Some(torrent.added);
        torrents
            .update_complete(torrent.torrent_id, error, now, RetryOnError::Skip)
            .await
            .expect("stored completion");
    }
}

fn write(path: &Path) {
    let directory = path.parent().expect("parent directory");
    std::fs::create_dir_all(directory).expect("directory");
    std::fs::write(path, b"data").expect("file");
}

#[tokio::test]
async fn a_media_manager_adds_imports_and_removes_a_torrent() {
    let mut settings = Settings::default();
    settings.download_client.mapped_path = "D:\\Media".to_owned();
    let client = Client::new(settings).await;

    // The connection test.
    assert_eq!(client.get("app/webapiVersion").await, "2.7");
    let preferences = client.json("app/preferences").await;
    assert_eq!(preferences["save_path"], "D:\\Media\\");
    assert_eq!(preferences["queueing_enabled"], true);
    assert_eq!(preferences["dht"], true);
    assert_eq!(preferences["max_ratio_enabled"], false);
    assert_eq!(client.json("torrents/categories").await, json!({}));
    client
        .post("torrents/createCategory", &[("category", "Sonarr")])
        .await;
    assert_eq!(
        client.json("torrents/categories").await,
        json!({"Sonarr": {"name": "Sonarr", "savePath": "D:\\Media\\Sonarr"}})
    );

    // A grab.
    let options = [
        ("urls", MAGNET),
        ("category", "Sonarr"),
        ("paused", "false"),
        ("sequentialDownload", "true"),
        ("contentLayout", "Original"),
    ];
    assert_eq!(client.post("torrents/add", &options).await, "Ok.");
    client
        .post(
            "torrents/topPrio",
            &[("hashes", HASH.to_uppercase().as_str())],
        )
        .await;
    let queue = client.json("torrents/info?category=Sonarr").await;
    assert_eq!(queue.as_array().unwrap().len(), 1);
    assert_eq!(queue[0]["hash"], HASH);
    assert_eq!(queue[0]["name"], "Show.S01E01.1080p");
    assert_eq!(queue[0]["state"], "queuedDL");
    assert_eq!(queue[0]["eta"], 8_640_000);

    // A finished download is imported from the path of the media manager.
    let torrent = client.test.engine.torrents().await.unwrap().remove(0);
    let content = client.downloads().join("Sonarr/Show.S01E01.1080p");
    write(&content.join("episode.mkv"));
    client.complete(&torrent, None).await;
    let finished = client.json("torrents/info?category=Sonarr").await[0].take();
    assert_eq!(finished["state"], "pausedUP");
    assert_eq!(finished["progress"], 1.0);
    assert_eq!(finished["save_path"], "D:\\Media\\Sonarr");
    assert_eq!(
        finished["content_path"],
        "D:\\Media\\Sonarr\\Show.S01E01.1080p\\"
    );
    assert_eq!(finished["ratio"], finished["ratio_limit"]);
    client
        .post(
            "torrents/setCategory",
            &[("hashes", HASH), ("category", "imported")],
        )
        .await;
    assert_eq!(
        client.json("torrents/info?category=Sonarr").await,
        json!([])
    );
    let imported = client.json("torrents/info?category=imported").await;
    assert_eq!(imported[0]["hash"], HASH);

    client
        .post(
            "torrents/delete",
            &[("hashes", HASH), ("deleteFiles", "true")],
        )
        .await;
    assert_eq!(client.json("torrents/info").await, json!([]));
    assert_eq!(client.test.fake.torrents().len(), 0);
}

#[tokio::test]
async fn failed_torrents_are_errors_rather_than_finished_downloads() {
    let client = Client::new(Settings::default()).await;
    client.seed(1, "Failed", "tv").await;
    client.seed(2, "Done", "tv").await;
    let torrents = client.test.engine.torrents().await.unwrap();
    let failed = torrents
        .iter()
        .find(|torrent| torrent.rd_name.as_deref() == Some("Failed"))
        .unwrap();
    client.complete(failed, Some("Transfer failed")).await;
    let errored = client.json("torrents/info?filter=errored").await;
    assert_eq!(errored.as_array().unwrap().len(), 1);
    assert_eq!(errored[0]["state"], "error");
    assert_eq!(errored[0]["completion_on"], -1);
    let completed = client.json("torrents/info?filter=completed").await;
    assert_eq!(completed.as_array().unwrap().len(), 1);
    assert_eq!(completed[0]["name"], "Done");
    assert_eq!(client.get("torrents/count?filter=completed").await, "1");
}

#[tokio::test]
async fn categories_created_at_the_same_time_are_all_kept() {
    let client = Client::new(Settings::default()).await;
    // A torrent's category must not hide one that differs in case.
    client.seed(1, "Film", "Movies").await;
    let names = ["movies", "tv", "anime", "music", "books", "tv"];
    let requests: Vec<_> = names
        .iter()
        .map(|name| {
            let request = client.form("torrents/createCategory", &[("category", name)]);
            tokio::spawn(client.router.clone().oneshot(request))
        })
        .collect();
    for request in requests {
        assert_eq!(request.await.unwrap().unwrap().status(), StatusCode::OK);
    }
    let categories = client.json("torrents/categories").await;
    let listed: Vec<_> = categories.as_object().unwrap().keys().collect();
    assert_eq!(
        listed,
        ["Movies", "anime", "books", "movies", "music", "tv"]
    );
}

#[tokio::test]
async fn large_libraries_are_filtered_sorted_and_changed_in_bulk() {
    const ROWS: usize = 300;
    let mut settings = Settings::default();
    settings.download_client.mapped_path = "/media".to_owned();
    let client = Client::new(settings).await;
    for index in 0..ROWS {
        let category = if index % 3 == 0 { "tv" } else { "movies" };
        let name = format!("Title {index:03}");
        client.seed(index, &name, category).await;
        // Some keep their files, some were renamed later, and the others were imported.
        let directory = match index % 4 {
            0 => name.clone(),
            1 => format!("{name} (old)/{name}"),
            _ => continue,
        };
        let path = client.downloads().join(category).join(directory);
        write(&path.join(format!("{name}.mkv")));
    }

    let tv = client.json("torrents/info?category=tv").await;
    let tv = tv.as_array().unwrap();
    assert_eq!(tv.len(), ROWS / 3);
    for item in tv {
        let name = item["name"].as_str().unwrap();
        let index: usize = name.strip_prefix("Title ").unwrap().parse().unwrap();
        let directory = if index % 4 == 1 {
            format!("{name} (old)")
        } else {
            name.to_owned()
        };
        assert_eq!(item["content_path"], format!("/media/tv/{directory}/"));
        assert_eq!(item["save_path"], "/media/tv");
    }

    let names = |items: Value| -> Vec<String> {
        let items = items.as_array().unwrap().iter();
        items
            .map(|item| item["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let page = "torrents/info?sort=name&reverse=true&limit=2&offset=1";
    assert_eq!(names(client.json(page).await), ["Title 298", "Title 297"]);
    let main = client.json("sync/maindata").await;
    assert_eq!(main["torrents"].as_object().unwrap().len(), ROWS);
    assert_eq!(main["tags"], json!([]));
    assert_eq!(main["server_state"]["connection_status"], "connected");

    // More hashes than fit in the 64 KiB other endpoints accept.
    let hashes: Vec<_> = (0..2_000).map(|index| format!("{index:040x}")).collect();
    let hashes = hashes.join("|");
    client
        .post(
            "torrents/setCategory",
            &[("hashes", &hashes), ("category", "")],
        )
        .await;
    let uncategorized = client.json("torrents/info?category=").await;
    assert_eq!(uncategorized.as_array().unwrap().len(), ROWS);
    client.post("torrents/delete", &[("hashes", &hashes)]).await;
    assert_eq!(client.get("torrents/count").await, "0");
}

#[tokio::test(flavor = "multi_thread")]
async fn polling_stays_consistent_while_torrents_change() {
    const ROWS: usize = 60;
    let client = Arc::new(Client::new(Settings::default()).await);
    for index in 0..ROWS {
        client.seed(index, &format!("Title {index}"), "tv").await;
    }
    let pollers: Vec<_> = (0..4)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move {
                for _ in 0..10 {
                    // Torrents with an even number are being deleted; the others must
                    // never disappear or change their state.
                    let list = client.json("torrents/info").await;
                    let main = client.json("sync/maindata").await;
                    for index in (1..ROWS).step_by(2) {
                        let hash = format!("{index:040x}");
                        let mut items = list.as_array().unwrap().iter();
                        let item = items.find(|item| item["hash"] == hash.as_str());
                        assert_eq!(item.unwrap()["state"], "pausedUP");
                        assert_eq!(main["torrents"][&hash]["state"], "pausedUP");
                    }
                }
            })
        })
        .collect();
    for index in 0..ROWS {
        let hash = format!("{index:040x}");
        let endpoint = if index % 2 == 0 {
            "torrents/delete"
        } else {
            "torrents/setCategory"
        };
        client
            .post(endpoint, &[("hashes", &hash), ("category", "imported")])
            .await;
    }
    for poller in pollers {
        poller.await.unwrap();
    }
    assert_eq!(client.json("torrents/info?category=tv").await, json!([]));
    let imported = client.json("torrents/info?category=imported").await;
    assert_eq!(imported.as_array().unwrap().len(), ROWS / 2);
}

/// Run with `cargo test --release -p rdc-server --test qbittorrent -- --ignored --nocapture`.
///
/// Uses only responses that did not change, so older revisions can run it too.
#[tokio::test]
#[ignore = "local SQLite and filesystem microbenchmark"]
async fn large_library_benchmark() {
    const ROWS: usize = 2_000;
    const SAMPLES: usize = 9;
    let client = Client::new(Settings::default()).await;
    for index in 0..ROWS {
        let name = format!("Title {index:04}");
        client.seed(index, &name, "tv").await;
        let directory = match index % 4 {
            0 => name.clone(),
            1 => format!("{name} (old)/{name}"),
            _ => continue,
        };
        let path = client.downloads().join("tv").join(directory);
        write(&path.join(format!("{name}.mkv")));
    }
    for endpoint in [
        "torrents/info?category=tv",
        "torrents/info?hashes=0000000000000000000000000000000000000001",
        "torrents/count?filter=completed",
        "sync/maindata",
        "torrents/categories",
    ] {
        let mut times = [Duration::ZERO; SAMPLES];
        let mut bytes = 0;
        for time in &mut times {
            let start = Instant::now();
            bytes = client.get(endpoint).await.len();
            *time = start.elapsed();
        }
        times.sort_unstable();
        println!("{endpoint}: median={:?}, {bytes} bytes", times[SAMPLES / 2]);
    }
}
