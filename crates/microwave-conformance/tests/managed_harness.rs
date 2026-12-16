//! Lifecycle tests for the managed conformance server harness.

use microwave_conformance::{
    artifacts_root, unique_name, ExternalTarget, HarnessError, ManagedServer, RunDir, ServerConfig,
    SignVersion, SigningOptions, World,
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
async fn world_from_env_managed_starts_hidden_server() {
    // With MW_CONFORMANCE_TARGET unset (the default) `World::from_env` starts a
    // private managed server and owns its lifecycle internally.
    let world = World::from_env().await.unwrap();
    let base_url = world.base_url().to_string();
    world
        .superuser()
        .get("/organizations")
        .await
        .unwrap()
        .assert_status(200);
    assert!(world.artifacts_dir().join("http.jsonl").exists());
    drop(world);

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let result = client
        .get(format!("{base_url}/_status"))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await;
    assert!(
        result.is_err(),
        "hidden managed server remained reachable after World drop"
    );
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

    let artifact_dir = find_artifact_dir_with_config(&root, &before, "not-an-address");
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
async fn world_initialization_failure_keeps_artifacts_and_reports_context() {
    let alternate = tempfile::tempdir().unwrap();
    let alternate_data = alternate.path().join("alternate-data");
    std::fs::create_dir_all(&alternate_data).unwrap();
    let alternate_data_display = alternate_data.display().to_string();

    let root = artifacts_root();
    let before = artifact_entries(&root);

    let result = ManagedServer::start(|config| {
        // Sending the server's data directory elsewhere makes the server ready
        // while the harness still looks for pivotal.pem in its own data dir.
        config.set_str("paths.data_dir", &alternate_data_display);
    })
    .await;
    let Err(HarnessError::Server(message)) = result else {
        panic!("expected world initialization to fail with HarnessError::Server");
    };
    assert!(
        message.contains("failed to initialize world"),
        "message: {message}"
    );
    assert!(message.contains("server.log"), "message: {message}");

    let artifact_dir = find_artifact_dir_with_config(&root, &before, &alternate_data_display);
    assert!(
        message.contains(&artifact_dir.display().to_string()),
        "message does not name artifact directory: {message}"
    );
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

#[tokio::test(flavor = "multi_thread")]
async fn seeds_org_client_and_user_with_keys() {
    let server = ManagedServer::start(|_| {}).await.unwrap();
    let world = server.world();

    let org_name = unique_name("seed");
    let org = world.create_org(&org_name).await.unwrap();
    assert_eq!(org.name, org_name);

    // The validator sits in the org's `clients` group, which can read nodes
    // even though it cannot read the organization object itself.
    org.validator
        .client()
        .get(&format!("/organizations/{org_name}/nodes"))
        .await
        .unwrap()
        .assert_status(200);

    let client = world
        .create_client(&org_name, "admin-client", false)
        .await
        .unwrap();
    client
        .client()
        .get(&format!("/organizations/{org_name}/nodes"))
        .await
        .unwrap()
        .assert_status(200);

    let user_name = unique_name("user");
    let user = world.create_user(&user_name, "foobar").await.unwrap();
    assert_eq!(user.name, user_name);

    let key_path = server
        .artifact_dir()
        .join("keys")
        .join(format!("{user_name}.pem"));
    assert!(key_path.exists(), "missing key file {}", key_path.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o600,
            "key file {} has mode {mode:o}",
            key_path.display()
        );
    }

    world
        .set_group(&org_name, "users", &[&user.name], &[], &[])
        .await
        .unwrap();

    let trace_path = server.artifact_dir().join("http.jsonl");
    let trace = std::fs::read_to_string(&trace_path).unwrap();
    assert!(
        !trace.contains("foobar"),
        "trace leaked the user password: {trace}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn org_creation_reports_http_errors() {
    let server = ManagedServer::start(|_| {}).await.unwrap();
    let key = std::fs::read_to_string(server.data_dir().join("pivotal.pem")).unwrap();

    let bogus_user = World::connect(ExternalTarget {
        base_url: server.base_url().to_string(),
        superuser_name: "bogus-superuser".to_string(),
        superuser_key: key.clone(),
        signing: SigningOptions::default(),
    })
    .await
    .unwrap();
    let error = bogus_user
        .create_org(&unique_name("bad"))
        .await
        .expect_err("bogus superuser must not create an organization");
    assert_http_status_error(error, &["401", "403"]);

    let (wrong_key, _) = microwave_crypto::generate_rsa_keypair().unwrap();
    let wrong_key_world = World::connect(ExternalTarget {
        base_url: server.base_url().to_string(),
        superuser_name: "pivotal".to_string(),
        superuser_key: wrong_key,
        signing: SigningOptions::default(),
    })
    .await
    .unwrap();
    let error = wrong_key_world
        .create_org(&unique_name("bad"))
        .await
        .expect_err("a wrong key must not create an organization");
    assert_http_status_error(error, &["401", "403"]);

    let malformed_key = World::connect(ExternalTarget {
        base_url: server.base_url().to_string(),
        superuser_name: "pivotal".to_string(),
        superuser_key: "not-a-key".to_string(),
        signing: SigningOptions::default(),
    })
    .await
    .unwrap();
    // A malformed PEM fails locally while signing, before any HTTP exchange,
    // so it cannot carry an HTTP status; it must still surface as an error.
    let error = malformed_key
        .create_org(&unique_name("bad"))
        .await
        .expect_err("an unparseable key must not create an organization");
    assert!(
        matches!(error, HarnessError::Crypto(_)),
        "expected a local crypto error for a malformed key, got {error:?}"
    );
}

fn assert_http_status_error(error: HarnessError, expected: &[&str]) {
    let message = match error {
        HarnessError::Server(message) | HarnessError::Protocol(message) => message,
        other => panic!("expected HarnessError::Server or Protocol, got {other:?}"),
    };
    assert!(
        expected.iter().any(|status| message.contains(status)),
        "error message does not name HTTP status {expected:?}: {message}"
    );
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

fn find_artifact_dir_with_config(root: &Path, before: &HashSet<PathBuf>, needle: &str) -> PathBuf {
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
        if config.contains(needle) {
            return path;
        }
    }
    panic!(
        "no artifact directory matching {needle:?} under {}",
        root.display()
    );
}
