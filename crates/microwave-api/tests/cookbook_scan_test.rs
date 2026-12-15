//! Credential scanning of cookbook uploads: off, warning and strict modes.

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use flate2::write::GzEncoder;
use flate2::Compression;
use microwave_api::AppState;
use microwave_config::{Config, CookbookScanMode};
use microwave_crypto::SignVersion;
use microwave_objectstore::md5_hex;
use serde_json::{json, Value};
use std::io::Write;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use tracing_subscriber::fmt::MakeWriter;

/// Dummy stripe test token from the trufflepig fixture set, split so
/// repository secret scanners do not flag this fixture itself.
const STRIPE_TOKEN: &str = concat!(
    "rk_live_",
    "HUOlkIKhNEYOPS0oDSwGw",
    "JHbg4xGaXNeJZ2CdvDGeVZQHljoq5TuFwQHgME3W"
);
const CLEAN_RECIPE: &str = "package 'nginx'\n";

fn secret_recipe() -> String {
    format!("default['token'] = '{STRIPE_TOKEN}'\n")
}

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl Write for LogCapture {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("test mutex is not poisoned")
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogCapture {
    type Writer = LogCapture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn config(mode: CookbookScanMode) -> Config {
    let mut config = Config::default();
    config.cookbook_scan.mode = mode;
    config
}

async fn create_org(app: &axum::Router) {
    let response = app
        .clone()
        .oneshot(support::signed_request(
            "POST",
            "/organizations",
            br#"{"name":"acme","full_name":"Acme Corp"}"#,
            SignVersion::V1_3,
            "pivotal",
        ))
        .await
        .expect("router accepts the signed request");
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "organization create"
    );
}

async fn upload_blob(app: &axum::Router, contents: &[u8]) -> String {
    let checksum = md5_hex(contents);
    let body = format!(r#"{{"checksums":{{"{checksum}":null}}}}"#);
    let response = app
        .clone()
        .oneshot(support::signed_request(
            "POST",
            "/organizations/acme/sandboxes",
            body.as_bytes(),
            SignVersion::V1_3,
            "pivotal",
        ))
        .await
        .expect("router accepts the signed request");
    assert_eq!(response.status(), StatusCode::CREATED, "sandbox create");
    let created = support::response_json(response).await;
    let url = created["checksums"][&checksum]["url"]
        .as_str()
        .expect("sandbox upload carries a url");
    let path = url
        .strip_prefix("http://0.0.0.0:8000")
        .expect("sandbox url uses the test base url");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(path)
                .body(Body::from(contents.to_vec()))
                .expect("request body is valid"),
        )
        .await
        .expect("router accepts the sandbox upload");
    assert_eq!(response.status(), StatusCode::OK, "blob PUT");
    let sandbox_id = created["sandbox_id"]
        .as_str()
        .expect("sandbox carries an id");
    let response = app
        .clone()
        .oneshot(support::signed_request(
            "PUT",
            &format!("/organizations/acme/sandboxes/{sandbox_id}"),
            br#"{"is_completed":true}"#,
            SignVersion::V1_3,
            "pivotal",
        ))
        .await
        .expect("router accepts the signed request");
    assert_eq!(response.status(), StatusCode::OK, "sandbox commit");
    checksum
}

fn manifest_for(cookbook: &str, version: &str, files: &[(&str, &str)]) -> Value {
    let all_files: Vec<Value> = files
        .iter()
        .map(|(path, checksum)| {
            json!({
                "name": path,
                "path": path,
                "checksum": checksum,
                "specificity": "default"
            })
        })
        .collect();
    json!({
        "name": format!("{cookbook}-{version}"),
        "cookbook_name": cookbook,
        "version": version,
        "json_class": "Chef::CookbookVersion",
        "chef_type": "cookbook_version",
        "frozen?": false,
        "metadata": {"version": version},
        "all_files": all_files
    })
}

fn manifest(checksum: &str, path: &str) -> Value {
    manifest_for("apache", "1.0.0", &[(path, checksum)])
}

async fn put_manifest_for(
    app: &axum::Router,
    cookbook: &str,
    version: &str,
    manifest: &Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(support::signed_request_with_api_version(
            "PUT",
            &format!("/organizations/acme/cookbooks/{cookbook}/{version}"),
            &serde_json::to_vec(manifest).expect("manifest serializes"),
            SignVersion::V1_3,
            "pivotal",
            "2",
        ))
        .await
        .expect("router accepts the signed request");
    let status = response.status();
    (status, support::response_json(response).await)
}

async fn put_manifest(app: &axum::Router, manifest: &Value) -> (StatusCode, Value) {
    put_manifest_for(app, "apache", "1.0.0", manifest).await
}

async fn cookbook_versions(app: &axum::Router) -> Value {
    let response = app
        .clone()
        .oneshot(support::signed_request_with_api_version(
            "GET",
            "/organizations/acme/cookbooks",
            b"",
            SignVersion::V1_3,
            "pivotal",
            "2",
        ))
        .await
        .expect("router accepts the signed request");
    assert_eq!(response.status(), StatusCode::OK, "cookbook list");
    support::response_json(response).await
}

#[tokio::test]
async fn off_mode_accepts_a_cookbook_with_a_credential() {
    let app = support::app(support::state_with_config(config(CookbookScanMode::Off)));
    create_org(&app).await;
    let checksum = upload_blob(&app, secret_recipe().as_bytes()).await;

    let (status, _) = put_manifest(&app, &manifest(&checksum, "recipes/default.rb")).await;
    assert_eq!(status, StatusCode::CREATED);
    let versions = cookbook_versions(&app).await;
    assert_eq!(versions["apache"]["versions"][0]["version"], "1.0.0");
}

#[tokio::test]
async fn warning_mode_accepts_and_logs_findings_without_the_secret() {
    let capture = LogCapture::default();
    let writer = capture.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .try_init()
        .ok();

    let app = support::app(support::state_with_config(config(
        CookbookScanMode::Warning,
    )));
    create_org(&app).await;
    let checksum = upload_blob(&app, secret_recipe().as_bytes()).await;

    let (status, _) = put_manifest(&app, &manifest(&checksum, "recipes/default.rb")).await;
    assert_eq!(status, StatusCode::CREATED);
    let versions = cookbook_versions(&app).await;
    assert_eq!(versions["apache"]["versions"][0]["version"], "1.0.0");

    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let line = logs
        .lines()
        .find(|line| line.contains("cookbook upload contains potential credentials"))
        .unwrap_or_else(|| panic!("scan warning missing from {logs:?}"));
    assert!(line.contains("organization=acme"), "log line: {line}");
    assert!(line.contains("cookbook=apache"), "log line: {line}");
    assert!(line.contains("version=1.0.0"), "log line: {line}");
    assert!(line.contains("findings=1"), "log line: {line}");
    assert!(
        !logs.contains(STRIPE_TOKEN),
        "secret leaked into logs: {logs:?}"
    );
}

#[tokio::test]
async fn strict_mode_rejects_a_cookbook_with_a_credential() {
    let state = support::state_with_config(config(CookbookScanMode::Strict));
    let app = support::app(state.clone());
    create_org(&app).await;
    let checksum = upload_blob(&app, secret_recipe().as_bytes()).await;

    let (status, body) = put_manifest(&app, &manifest(&checksum, "recipes/default.rb")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["error"][0].as_str().unwrap_or_default();
    assert!(message.contains("recipes/default.rb"), "{message}");
    assert!(message.contains("stripe"), "{message}");
    assert!(message.contains("line 1"), "{message}");
    assert!(!message.contains(STRIPE_TOKEN), "{message}");
    let versions = cookbook_versions(&app).await;
    assert!(versions.get("apache").is_none(), "{versions}");

    let org = state
        .store
        .find_org("acme")
        .await
        .expect("org lookup succeeds")
        .expect("organization exists");
    assert!(
        !state.object_store.exists(&org.id, &checksum),
        "the unreferenced rejected blob should be deleted"
    );
    let remaining = state
        .store
        .existing_checksums(&org.id, &[checksum])
        .await
        .expect("checksum lookup succeeds");
    assert!(remaining.is_empty(), "checksum row should be released");
}

#[tokio::test]
async fn strict_mode_keeps_checksums_referenced_by_another_cookbook() {
    let off_state = support::state_with_config(config(CookbookScanMode::Off));
    let off_app = support::app(off_state.clone());
    create_org(&off_app).await;

    let shared = upload_blob(&off_app, secret_recipe().as_bytes()).await;
    let legacy_manifest = manifest_for("legacy", "1.0.0", &[("recipes/default.rb", &shared)]);
    let (status, _) = put_manifest_for(&off_app, "legacy", "1.0.0", &legacy_manifest).await;
    assert_eq!(status, StatusCode::CREATED, "legacy version is stored");

    let mut strict_config = config(CookbookScanMode::Strict);
    support::disable_keygen(&mut strict_config);
    let strict_state = AppState::new(
        Arc::clone(&off_state.store),
        Arc::new(strict_config),
        Arc::clone(&off_state.object_store),
    )
    .expect("strict state builds on the shared backends");
    let strict_app = support::app(strict_state);

    let fresh_recipe = format!("{}\n# fresh\n", secret_recipe());
    let fresh = upload_blob(&off_app, fresh_recipe.as_bytes()).await;
    assert_ne!(shared, fresh, "fixtures use distinct content");
    let rejected = manifest_for(
        "apache",
        "1.0.0",
        &[("recipes/shared.rb", &shared), ("recipes/fresh.rb", &fresh)],
    );
    let (status, _) = put_manifest(&strict_app, &rejected).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let org = off_state
        .store
        .find_org("acme")
        .await
        .expect("org lookup succeeds")
        .expect("organization exists");
    assert!(
        off_state.object_store.exists(&org.id, &shared),
        "a checksum referenced by another cookbook version must survive"
    );
    assert!(
        !off_state.object_store.exists(&org.id, &fresh),
        "an unreferenced checksum from the rejected manifest is deleted"
    );
    let remaining = off_state
        .store
        .existing_checksums(&org.id, &[shared.clone(), fresh.clone()])
        .await
        .expect("checksum lookup succeeds");
    assert_eq!(remaining, vec![shared], "only the referenced row survives");
}

#[tokio::test]
async fn strict_mode_accepts_a_clean_cookbook() {
    let app = support::app(support::state_with_config(config(CookbookScanMode::Strict)));
    create_org(&app).await;
    let checksum = upload_blob(&app, CLEAN_RECIPE.as_bytes()).await;

    let (status, _) = put_manifest(&app, &manifest(&checksum, "recipes/default.rb")).await;
    assert_eq!(status, StatusCode::CREATED);
    let versions = cookbook_versions(&app).await;
    assert_eq!(versions["apache"]["versions"][0]["version"], "1.0.0");
}

#[tokio::test]
async fn strict_mode_keeps_the_old_version_when_an_update_is_rejected() {
    let state = support::state_with_config(config(CookbookScanMode::Strict));
    let app = support::app(state.clone());
    create_org(&app).await;
    let clean = upload_blob(&app, CLEAN_RECIPE.as_bytes()).await;
    let (status, _) = put_manifest(&app, &manifest(&clean, "recipes/default.rb")).await;
    assert_eq!(status, StatusCode::CREATED);

    let secret = upload_blob(&app, secret_recipe().as_bytes()).await;
    let (status, _) = put_manifest(&app, &manifest(&secret, "recipes/default.rb")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let response = app
        .clone()
        .oneshot(support::signed_request_with_api_version(
            "GET",
            "/organizations/acme/cookbooks/apache/1.0.0",
            b"",
            SignVersion::V1_3,
            "pivotal",
            "2",
        ))
        .await
        .expect("router accepts the signed request");
    assert_eq!(response.status(), StatusCode::OK);
    let stored = support::response_json(response).await;
    assert_eq!(stored["all_files"][0]["checksum"], clean);

    let org = state
        .store
        .find_org("acme")
        .await
        .expect("org lookup succeeds")
        .expect("organization exists");
    assert!(
        state.object_store.exists(&org.id, &clean),
        "the stored version's blob must survive the rejected update"
    );
    assert!(
        !state.object_store.exists(&org.id, &secret),
        "the rejected update's new blob is deleted"
    );
}

#[tokio::test]
async fn strict_mode_scans_gzip_compressed_files() {
    let app = support::app(support::state_with_config(config(CookbookScanMode::Strict)));
    create_org(&app).await;

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(secret_recipe().as_bytes())
        .expect("gzip compresses in memory");
    let compressed = encoder.finish().expect("gzip finishes in memory");
    let checksum = upload_blob(&app, &compressed).await;

    let (status, body) = put_manifest(
        &app,
        &manifest(&checksum, "templates/default/secret.erb.gz"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["error"][0].as_str().unwrap_or_default();
    assert!(
        message.contains("templates/default/secret.erb.gz"),
        "{message}"
    );
    assert!(message.contains("stripe"), "{message}");
    assert!(!message.contains(STRIPE_TOKEN), "{message}");
}
