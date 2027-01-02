use super::*;
use crate::testing::TestEngine;
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

#[tokio::test]
async fn only_verified_complete_payloads_in_our_directory_start() {
    let server = MockServer::start().await;
    let test = TestEngine::with_settings(rdc_model::settings::Settings::default())
        .await
        .expect("engine");
    let config = Config {
        url: server.uri(),
        root: test.tempdir.path().to_string_lossy().into_owned(),
        category: "rd-seeding".into(),
        sources: "radarr".into(),
        api_key: "test-key".into(),
        ..Config::default()
    };
    let job = Uuid::new_v4();
    let client = Client::connect(&config).await.expect("API client");
    let data = Path::new(&config.root).join(job.to_string()).join("data");
    let row = |state: &str, completed: u64, save: &Path| {
        json!([{
            "hash": HASH, "infohash_v1": HASH, "infohash_v2": "", "category": "rd-seeding",
            "save_path": save, "state": state, "total_size": 8, "completed": completed,
            "amount_left": 0, "progress": 1.0
        }])
    };
    for value in [
        row("stoppedUP", 8, Path::new(&config.root)),
        row("stoppedUP", 7, &data),
        row("checkingUP", 8, &data),
        row("stoppedUP", 8, &data),
        row("stalledUP", 8, &data),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(value))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/start"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let mut phase = Phase::Checking {
        requested: Instant::now(),
        observed: true,
    };
    for i in 0..5 {
        let outcome = advance(&test.engine, &client, &config, job, HASH, &mut phase)
            .await
            .expect("progress");
        match i {
            0 => assert!(matches!(outcome, Outcome::Foreign)),
            1 => assert!(matches!(outcome, Outcome::Stopped(_))),
            2 => assert!(
                matches!(outcome, Outcome::Pending) && matches!(phase, Phase::Checking { .. })
            ),
            3 => {
                assert!(matches!(outcome, Outcome::Pending) && matches!(phase, Phase::Starting(_)));
            }
            _ => assert!(matches!(outcome, Outcome::Seeding)),
        }
    }
    test.engine.shutdown().await;
}

#[test]
fn never_feed_a_monitored_category_or_print_secrets() {
    let temp = tempfile::tempdir().expect("folder");
    let mut config = Config {
        url: "http://localhost:8080".into(),
        category: "Radarr".into(),
        sources: "radarr".into(),
        root: temp.path().to_string_lossy().into_owned(),
        api_key: "never-print".into(),
        password: "never-print".into(),
        ..Config::default()
    };
    assert!(config.validate(&Config::default(), true).is_err());
    "seed".clone_into(&mut config.category);
    config
        .validate(&Config::default(), true)
        .expect("separate category");
    assert!(!format!("{config:?}").contains("never-print"));
}
