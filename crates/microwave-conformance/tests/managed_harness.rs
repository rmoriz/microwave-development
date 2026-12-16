//! Lifecycle tests for the managed conformance server harness.

use microwave_conformance::{
    artifacts_root, ExternalTarget, HarnessError, ManagedServer, RunDir, ServerConfig, SignVersion,
    SigningOptions, World,
};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[tokio::test(flavor = "multi_thread")]
async fn starts_server_and_restarts_on_the_same_data() {
    let mut server = ManagedServer::start(|_| {}).await.unwrap();

    let status = reqwest::get(format!("{}/_status", server.base_url()))
        .await
        .unwrap()
        .status();
    assert_eq!(status.as_u16(), 200);
    assert!(server.data_dir().join("pivotal.pem").exists());

    let before_pid = server.pid();
    assert_ne!(before_pid, 0);

    server.restart().await.unwrap();

    assert_ne!(server.pid(), 0);
    let status = reqwest::get(format!("{}/_status", server.base_url()))
        .await
        .unwrap()
        .status();
    assert_eq!(status.as_u16(), 200);
    assert!(server.data_dir().join("pivotal.pem").exists());
    server
        .world()
        .superuser()
        .get("/organizations")
        .await
        .unwrap()
        .assert_status(200);
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_config_overrides_and_reports_startup_failure() {
    let mut config = ServerConfig::new(43123, Path::new("/tmp/conformance-render"));
    config.set_bool("mcp.enabled", true);
    let rendered = config.render();
    assert!(rendered.contains("[mcp]"), "rendered config: {rendered}");
    assert!(
        rendered.contains("enabled = true"),
        "rendered config: {rendered}"
    );

    let root = artifacts_root();
    let before = artifact_entries(&root);

    let result = ManagedServer::start(|c| c.set_str("server.bind", "not-an-address")).await;
    let Err(HarnessError::Server(message)) = result else {
        panic!("expected startup to fail with HarnessError::Server");
    };
    assert!(message.contains("server.log"), "message: {message}");

    let artifact_dir = find_failed_artifact_dir(&root, &before);
    assert!(
        artifact_dir.join("microwave.toml").exists(),
        "missing config in {}",
        artifact_dir.display()
    );
    assert!(
        artifact_dir.join("server.log").exists(),
        "missing log in {}",
        artifact_dir.display()
    );
    assert!(
        message.contains(&artifact_dir.display().to_string()),
        "message does not name artifact directory: {message}"
    );

    std::fs::remove_dir_all(&artifact_dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn run_dir_keep_persists_and_default_drop_removes() {
    let mut kept = RunDir::create("keep-test").unwrap();
    let kept_path = kept.path().to_path_buf();
    kept.keep();
    drop(kept);
    assert!(kept_path.exists());
    std::fs::remove_dir_all(&kept_path).unwrap();

    let dropped = RunDir::create("drop-test").unwrap();
    let dropped_path = dropped.path().to_path_buf();
    drop(dropped);
    assert!(!dropped_path.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn signed_superuser_request_and_redacted_trace() {
    let server = ManagedServer::start(|_| {}).await.unwrap();
    let resp = server
        .world()
        .superuser()
        .get("/organizations")
        .await
        .unwrap();
    assert_eq!(resp.status, 200);
    // Chef's GET /organizations returns a map of organization name to URL.
    assert!(resp.json().unwrap().is_object());

    let trace_path = server.artifact_dir().join("http.jsonl");
    let trace = std::fs::read_to_string(&trace_path).unwrap();
    assert!(trace.contains("\"GET\""), "trace: {trace}");
    assert!(trace.contains("\"/organizations\""), "trace: {trace}");
    assert!(trace.contains("\"status\":200"), "trace: {trace}");

    let key = std::fs::read_to_string(server.data_dir().join("pivotal.pem")).unwrap();
    assert!(!trace.contains(key.trim()), "trace leaked private key");
    for line in key.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("-----") {
            continue;
        }
        assert!(!trace.contains(line), "trace leaked private key line");
    }
    assert!(
        !trace.contains("BEGIN PRIVATE KEY"),
        "trace leaked key header"
    );
    assert!(
        !trace.contains("X-Ops-Authorization"),
        "trace leaked signing header"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn external_target_defaults_and_missing_url() {
    let target = ExternalTarget::from_lookup(|key| match key {
        "MW_CONFORMANCE_URL" => Some("http://127.0.0.1:9/".to_string()),
        "MW_CONFORMANCE_SUPERUSER_KEY" => Some("dummy-key".to_string()),
        _ => None,
    })
    .unwrap();
    assert_eq!(target.base_url, "http://127.0.0.1:9");
    assert_eq!(target.superuser_name, "pivotal");
    assert_eq!(target.signing.version, SignVersion::V1_3);
    assert_eq!(target.signing.chef_version, "18.10.17");
    assert_eq!(target.signing.api_version, "0");

    let missing_url = ExternalTarget::from_lookup(|key| {
        (key == "MW_CONFORMANCE_SUPERUSER_KEY").then(|| "dummy-key".to_string())
    });
    let Err(HarnessError::Config(message)) = missing_url else {
        panic!("expected HarnessError::Config for missing URL");
    };
    assert!(message.contains("MW_CONFORMANCE_URL"), "message: {message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn external_connect_uses_standard_signed_api() {
    let server = ManagedServer::start(|_| {}).await.unwrap();
    let key = std::fs::read_to_string(server.data_dir().join("pivotal.pem")).unwrap();

    let target = ExternalTarget {
        base_url: server.base_url().to_string(),
        superuser_name: "pivotal".to_string(),
        superuser_key: key.clone(),
        signing: SigningOptions::default(),
    };
    let world = World::connect(target).await.unwrap();
    world
        .superuser()
        .get("/organizations")
        .await
        .unwrap()
        .assert_status(200);

    let unsupported_user = ExternalTarget {
        base_url: server.base_url().to_string(),
        superuser_name: "nobody".to_string(),
        superuser_key: key,
        signing: SigningOptions::default(),
    };
    let world = World::connect(unsupported_user).await.unwrap();
    world
        .superuser()
        .get("/organizations")
        .await
        .unwrap()
        .assert_status(401);
}

fn artifact_entries(root: &Path) -> HashSet<PathBuf> {
    match std::fs::read_dir(root) {
        Ok(entries) => entries
            .map(|entry| entry.expect("read artifact entry").path())
            .collect(),
        Err(error) if error.kind() == ErrorKind::NotFound => HashSet::new(),
        Err(error) => panic!("read artifact root {}: {error}", root.display()),
    }
}

fn find_failed_artifact_dir(root: &Path, before: &HashSet<PathBuf>) -> PathBuf {
    let entries = std::fs::read_dir(root)
        .unwrap_or_else(|error| panic!("read artifact root {}: {error}", root.display()));
    for entry in entries {
        let path = entry.expect("read artifact entry").path();
        if before.contains(&path) {
            continue;
        }
        let Ok(config) = std::fs::read_to_string(path.join("microwave.toml")) else {
            continue;
        };
        if config.contains("not-an-address") {
            return path;
        }
    }
    panic!(
        "no artifact directory for the failed startup under {}",
        root.display()
    );
}
