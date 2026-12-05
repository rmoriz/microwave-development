//! End-to-end coverage of the `microwave-migrate` snapshots, archives and
//! crawls. The PostgreSQL cases skip themselves unless
//! `MICROWAVE_TEST_POSTGRES_URL` is set.

use assert_cmd::Command;
use microwave_store::{Admin, Confidential, NewNode, SqliteStore};
use std::collections::HashMap;
use std::path::Path;
use std::process::Output;
use std::sync::Arc;

const PRIVATE_KEY: &str =
    include_str!("../../../crates/microwave-crypto/tests/fixtures/test_key.pem");

fn migrate() -> Command {
    let mut command = Command::cargo_bin("microwave-migrate")
        .expect("microwave-migrate is built for the test suite");
    // Keep the suite independent of the developer/CI environment. Tests that
    // need an override pass `--compression`/`--config` explicitly.
    command
        .env_remove("MW_STORAGE__COMPRESSION")
        .env_remove("MW_CONFIG");
    command
}

fn run(args: &[&str]) -> Output {
    migrate()
        .args(args)
        .output()
        .expect("microwave-migrate runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn database(dir: &Path) -> std::path::PathBuf {
    dir.join("microwave.db")
}

fn seed_node(store: &SqliteStore, suffix: &str) -> (String, String, String) {
    let org = store
        .create_org(&format!("import-org-{suffix}"), "Import Org")
        .expect("create the seed organization");
    let creator = store.create_actor().expect("create the seed actor");
    store
        .create_container_for_org_with_acl(&org.id, "nodes", &creator)
        .expect("create the seed nodes container");
    let name = format!("import-node-{suffix}");
    let body = format!(r#"{{"name":"{name}","run_list":[]}}"#);
    store
        .create_node(
            &org.id,
            NewNode {
                name: &name,
                body: &body,
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &creator,
            },
        )
        .expect("create the seed node");
    (org.id, name, body)
}

#[test]
fn export_and_import_round_trip_through_the_cli() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    let user = store
        .create_user(
            "legacy",
            "legacy@example.com",
            "bcrypt",
            "legacy-hash",
            "legacy-salt",
            Admin::Yes,
        )
        .unwrap();
    drop(store);

    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("migration.json");
    let exported = run(&[
        "export",
        "--data-dir",
        source.path().to_str().unwrap(),
        "--output",
        snapshot.to_str().unwrap(),
    ]);
    assert!(
        exported.status.success(),
        "export failed: {}",
        stderr(&exported)
    );
    assert!(stdout(&exported).contains("Exported snapshot"));
    assert!(snapshot.is_file());

    let target = tempfile::tempdir().unwrap();
    let refused = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--input",
        snapshot.to_str().unwrap(),
    ]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("--yes"));
    assert!(!database(target.path()).exists());

    let imported = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--input",
        snapshot.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        imported.status.success(),
        "import failed: {}",
        stderr(&imported)
    );
    assert!(stdout(&imported).contains("Imported snapshot"));

    let restored = SqliteStore::open(&database(target.path())).unwrap();
    let restored_user = restored.find_user("legacy").unwrap().unwrap();
    assert_eq!(restored_user.id, user.id);
    assert_eq!(restored_user.password_hash, "legacy-hash");
    assert!(restored_user.admin);
}

#[test]
fn archive_export_and_import_round_trip_bookshelf_and_snapshot() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    let org = store.create_org("archive-cli", "Archive CLI").unwrap();
    store
        .create_user(
            "archive-user",
            "archive@example.com",
            "bcrypt",
            "archive-hash",
            "archive-salt",
            Admin::No,
        )
        .unwrap();
    drop(store);

    let blob_dir = source
        .path()
        .join("bookshelf")
        .join(format!("organization-{}", org.id));
    std::fs::create_dir_all(&blob_dir).unwrap();
    std::fs::write(blob_dir.join("checksum-feedface"), b"blob").unwrap();

    let archive = source.path().join("migration.tar.gz");
    let exported = run(&[
        "export",
        "--data-dir",
        source.path().to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
    ]);
    assert!(
        exported.status.success(),
        "archive export failed: {}",
        stderr(&exported)
    );
    assert!(stdout(&exported).contains("Exported archive"));
    assert!(stdout(&exported).contains("Secrets: excluded"));
    assert!(archive.is_file());

    let target = tempfile::tempdir().unwrap();
    let refused = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
    ]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("--yes"));
    assert!(!database(target.path()).exists());

    let imported = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        imported.status.success(),
        "archive import failed: {}",
        stderr(&imported)
    );
    assert!(stdout(&imported).contains("Imported archive"));
    assert!(stderr(&imported).contains("secrets_included=false"));

    let restored = SqliteStore::open(&database(target.path())).unwrap();
    assert!(restored.find_user("archive-user").unwrap().is_some());
    assert_eq!(
        std::fs::read(
            target
                .path()
                .join("bookshelf")
                .join(format!("organization-{}", org.id))
                .join("checksum-feedface")
        )
        .unwrap(),
        b"blob"
    );
}

#[test]
fn export_include_secrets_controls_kvpair_content() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store
        .set_secret("bookshelf", "secret_access_key", "cli-secret-value")
        .unwrap();
    drop(store);

    let snapshots = tempfile::tempdir().unwrap();
    let safe = snapshots.path().join("safe.json");
    let full = snapshots.path().join("full.json");
    let exported = run(&[
        "export",
        "--data-dir",
        source.path().to_str().unwrap(),
        "--output",
        safe.to_str().unwrap(),
    ]);
    assert!(exported.status.success(), "{}", stderr(&exported));
    let safe_text = std::fs::read_to_string(&safe).unwrap();
    assert!(!safe_text.contains("cli-secret-value"));
    assert!(safe_text.contains("\"secrets_included\": false"));

    let exported = run(&[
        "export",
        "--data-dir",
        source.path().to_str().unwrap(),
        "--output",
        full.to_str().unwrap(),
        "--include-secrets",
    ]);
    assert!(exported.status.success(), "{}", stderr(&exported));
    assert!(stdout(&exported).contains("Secrets: included"));
    let full_text = std::fs::read_to_string(&full).unwrap();
    assert!(full_text.contains("cli-secret-value"));
    assert!(full_text.contains("\"secrets_included\": true"));
}

fn write_private_fixture(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("fixture directory");
    }
    std::fs::write(path, contents).expect("fixture writes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("fixture is private");
    }
}

fn archive_entries(path: &Path) -> Vec<(String, Vec<u8>, u32)> {
    use std::io::Read;
    let file = std::fs::File::open(path).expect("archive opens");
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut entries = Vec::new();
    for entry in archive.entries().expect("archive entries") {
        let mut entry = entry.expect("archive entry reads");
        let name = entry
            .path()
            .expect("archive entry has a path")
            .to_string_lossy()
            .into_owned();
        let mode = entry.header().mode().expect("archive entry has a mode");
        let mut data = Vec::new();
        entry
            .read_to_end(&mut data)
            .expect("archive entry body reads");
        entries.push((name, data, mode));
    }
    entries
}

/// Export a keyless and a private-key archive from `source` and assert what each
/// one carries. Returns the archive with the private keys included.
fn export_private_archives(source: &Path) -> std::path::PathBuf {
    let source_dir = source.to_str().expect("source path is utf-8");

    let safe = source.join("safe.tar.gz");
    let exported = run(&[
        "export",
        "--data-dir",
        source_dir,
        "--archive",
        safe.to_str().expect("archive path is utf-8"),
    ]);
    assert!(exported.status.success(), "{}", stderr(&exported));
    assert!(
        stdout(&exported).contains("Private keys: excluded"),
        "keyless export must say the private keys were left out"
    );
    let entries = archive_entries(&safe);
    assert!(
        !entries
            .iter()
            .any(|(name, _, _)| name.starts_with("secrets/")),
        "a keyless archive must not carry a secrets/ tree"
    );
    let safe_bytes = entries
        .iter()
        .flat_map(|(_, data, _)| data.iter().copied())
        .collect::<Vec<_>>();
    let safe_payload = String::from_utf8_lossy(&safe_bytes);
    assert!(
        !safe_payload.contains("CLI-KEY-MARKER"),
        "a keyless archive must not carry the pivotal key"
    );

    let full = source.join("full.tar.gz");
    let exported = run(&[
        "export",
        "--data-dir",
        source_dir,
        "--archive",
        full.to_str().expect("archive path is utf-8"),
        "--include-private-keys",
    ]);
    assert!(exported.status.success(), "{}", stderr(&exported));
    assert!(
        stdout(&exported).contains("Private keys: included"),
        "private export must say the private keys were added"
    );
    let entries = archive_entries(&full);
    let key_entry = entries
        .iter()
        .find(|(name, _, _)| name.starts_with("secrets/files/") && name.ends_with("pivotal.pem"))
        .expect("pivotal.pem is in the private archive");
    assert_eq!(key_entry.1, b"CLI-KEY-MARKER", "pivotal.pem body");
    assert_eq!(key_entry.2, 0o600, "pivotal.pem mode");
    assert!(
        entries
            .iter()
            .any(|(name, _, _)| name == "secrets/manifest.json"),
        "a private archive must describe its secrets in secrets/manifest.json"
    );
    assert!(
        !entries
            .iter()
            .any(|(name, _, _)| name.ends_with("notes.txt")),
        "a non-key file must not be promoted into the secrets tree"
    );
    full
}

#[test]
fn archive_private_keys_require_the_flag_and_force_on_import() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store.create_org("private-cli", "Private CLI").unwrap();
    drop(store);
    write_private_fixture(&source.path().join("pivotal.pem"), b"CLI-KEY-MARKER");
    write_private_fixture(
        &source.path().join("private-chef-secrets.json"),
        b"CLI-CHEF-SECRET-MARKER",
    );
    write_private_fixture(&source.path().join("notes.txt"), b"NOT-A-KEY");

    let full = export_private_archives(source.path());

    let target = tempfile::tempdir().unwrap();
    let imported = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--archive",
        full.to_str().unwrap(),
        "--yes",
    ]);
    assert!(imported.status.success(), "{}", stderr(&imported));
    assert_eq!(
        std::fs::read(target.path().join("pivotal.pem")).unwrap(),
        b"CLI-KEY-MARKER"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(target.path().join("pivotal.pem"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let refused = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--archive",
        full.to_str().unwrap(),
        "--yes",
    ]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("--force"));
    assert_eq!(
        std::fs::read(target.path().join("pivotal.pem")).unwrap(),
        b"CLI-KEY-MARKER"
    );

    let forced = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--archive",
        full.to_str().unwrap(),
        "--yes",
        "--force",
    ]);
    assert!(forced.status.success(), "{}", stderr(&forced));

    let secrets_target = tempfile::tempdir().unwrap();
    let separate_data = tempfile::tempdir().unwrap();
    let imported = run(&[
        "import",
        "--data-dir",
        separate_data.path().to_str().unwrap(),
        "--archive",
        full.to_str().unwrap(),
        "--secrets-dir",
        secrets_target.path().to_str().unwrap(),
        "--yes",
    ]);
    assert!(imported.status.success(), "{}", stderr(&imported));
    assert_eq!(
        std::fs::read(secrets_target.path().join("pivotal.pem")).unwrap(),
        b"CLI-KEY-MARKER"
    );
    assert!(!separate_data.path().join("pivotal.pem").exists());
}

#[test]
fn archive_private_keys_use_configured_tls_paths() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store
        .create_org("private-tls-cli", "Private TLS CLI")
        .unwrap();
    drop(store);
    write_private_fixture(&source.path().join("pivotal.pem"), b"CLI-PIVOTAL-MARKER");
    let source_tls = tempfile::tempdir().unwrap();
    let source_cert = source_tls.path().join("certs/site.crt");
    let source_key = source_tls.path().join("certs/site.key");
    write_private_fixture(&source_cert, b"CLI-CERT-MARKER");
    write_private_fixture(&source_key, b"CLI-TLS-KEY-MARKER");
    let source_config = source.path().join("source.toml");
    std::fs::write(
        &source_config,
        format!(
            "[server.tls]\ncert_path = {:?}\nkey_path = {:?}\n",
            source_cert.display().to_string(),
            source_key.display().to_string()
        ),
    )
    .unwrap();

    let archive = source.path().join("tls.tar.gz");
    let exported = run(&[
        "export",
        "--data-dir",
        source.path().to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
        "--include-private-keys",
        "--config",
        source_config.to_str().unwrap(),
    ]);
    assert!(exported.status.success(), "{}", stderr(&exported));
    let entries = archive_entries(&archive);
    for expected in ["site.crt", "site.key", "pivotal.pem"] {
        assert!(entries.iter().any(|(name, _, _)| {
            name.starts_with("secrets/files/") && name.ends_with(expected)
        }));
    }

    let target_data = tempfile::tempdir().unwrap();
    let target_tls = tempfile::tempdir().unwrap();
    let target_cert = target_tls.path().join("restored/site.crt");
    let target_key = target_tls.path().join("restored/site.key");
    let target_config = source.path().join("target.toml");
    std::fs::write(
        &target_config,
        format!(
            "[server.tls]\ncert_path = {:?}\nkey_path = {:?}\n",
            target_cert.display().to_string(),
            target_key.display().to_string()
        ),
    )
    .unwrap();
    let imported = run(&[
        "import",
        "--data-dir",
        target_data.path().to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
        "--config",
        target_config.to_str().unwrap(),
        "--yes",
    ]);
    assert!(imported.status.success(), "{}", stderr(&imported));
    assert_eq!(std::fs::read(target_cert).unwrap(), b"CLI-CERT-MARKER");
    assert_eq!(std::fs::read(target_key).unwrap(), b"CLI-TLS-KEY-MARKER");
    assert_eq!(
        std::fs::read(target_data.path().join("pivotal.pem")).unwrap(),
        b"CLI-PIVOTAL-MARKER"
    );
}

#[test]
fn safe_import_warns_about_a_partial_secret_restore() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store
        .set_secret("bookshelf", "secret_access_key", "warning-secret")
        .unwrap();
    drop(store);

    let snapshots = tempfile::tempdir().unwrap();
    let safe = snapshots.path().join("safe.json");
    let full = snapshots.path().join("full.json");
    assert!(run(&[
        "export",
        "--data-dir",
        source.path().to_str().unwrap(),
        "--output",
        safe.to_str().unwrap(),
    ])
    .status
    .success());
    assert!(run(&[
        "export",
        "--data-dir",
        source.path().to_str().unwrap(),
        "--output",
        full.to_str().unwrap(),
        "--include-secrets",
    ])
    .status
    .success());

    let safe_target = tempfile::tempdir().unwrap();
    let imported = run(&[
        "import",
        "--data-dir",
        safe_target.path().to_str().unwrap(),
        "--input",
        safe.to_str().unwrap(),
        "--yes",
    ]);
    assert!(imported.status.success(), "{}", stderr(&imported));
    assert!(stderr(&imported).contains("secrets_included=false"));
    assert!(stderr(&imported).contains("--include-secrets"));

    let full_target = tempfile::tempdir().unwrap();
    let imported = run(&[
        "import",
        "--data-dir",
        full_target.path().to_str().unwrap(),
        "--input",
        full.to_str().unwrap(),
        "--yes",
    ]);
    assert!(imported.status.success(), "{}", stderr(&imported));
    assert!(!stderr(&imported).contains("secrets_included=false"));
}

#[test]
fn import_with_compression_none_stores_plain_serialized_objects() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    let (_org_id, name, body) = seed_node(&store, "none");
    drop(store);

    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("migration.json");
    let exported = run(&[
        "export",
        "--data-dir",
        source.path().to_str().unwrap(),
        "--output",
        snapshot.to_str().unwrap(),
    ]);
    assert!(
        exported.status.success(),
        "export failed: {}",
        stderr(&exported)
    );

    let target = tempfile::tempdir().unwrap();
    let imported = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--input",
        snapshot.to_str().unwrap(),
        "--compression",
        "none",
        "--yes",
    ]);
    assert!(
        imported.status.success(),
        "import failed: {}",
        stderr(&imported)
    );
    assert!(stdout(&imported).contains("Import compression: none"));

    let connection = rusqlite::Connection::open(database(target.path())).unwrap();
    let raw: String = connection
        .query_row(
            "SELECT serialized_object FROM nodes WHERE name = ?1",
            [&name],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(raw, body);
    assert!(!raw.starts_with("mwz1:"));
}

#[test]
fn import_compression_defaults_from_config_file() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    let (_org_id, name, _body) = seed_node(&store, "config");
    drop(store);

    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("migration.json");
    run(&[
        "export",
        "--data-dir",
        source.path().to_str().unwrap(),
        "--output",
        snapshot.to_str().unwrap(),
    ]);

    let config = snapshots.path().join("microwave.toml");
    std::fs::write(&config, "[storage]\ncompression = \"none\"\n").unwrap();

    let target = tempfile::tempdir().unwrap();
    let imported = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--input",
        snapshot.to_str().unwrap(),
        "--config",
        config.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        imported.status.success(),
        "import failed: {}",
        stderr(&imported)
    );
    assert!(stdout(&imported).contains("Import compression: none"));

    let connection = rusqlite::Connection::open(database(target.path())).unwrap();
    let raw: String = connection
        .query_row(
            "SELECT serialized_object FROM nodes WHERE name = ?1",
            [&name],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!raw.starts_with("mwz1:"));
}

#[test]
fn import_rejects_an_unsupported_snapshot_version() {
    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("future.json");
    std::fs::write(
        &snapshot,
        r#"{"format":"microwave-server-snapshot","version":2,"generated_at":"2026-10-24T00:00:00Z","source":{"kind":"local-store"},"data":{}}"#,
    )
    .unwrap();

    let target = tempfile::tempdir().unwrap();
    let output = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--input",
        snapshot.to_str().unwrap(),
        "--yes",
    ]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("unsupported snapshot version 2"));
    assert!(!database(target.path()).exists());
}

#[test]
fn from_api_reports_a_missing_key_without_writing_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("snapshot.json");
    let result = run(&[
        "from-api",
        "--url",
        "https://chef.example.com",
        "--client-name",
        "migration",
        "--key",
        dir.path().join("migration.pem").to_str().unwrap(),
        "--output",
        output.to_str().unwrap(),
    ]);
    assert!(!result.status.success());
    let message = stderr(&result);
    assert!(message.contains("migration.pem"));
    assert!(!output.exists());
}

/// Serve a tiny metadata-only legacy API for the CLI crawl test.
///
/// The real test suite validates request signatures separately; this server
/// only needs to return JSON and blob bytes over HTTP.
fn start_mock_legacy_server(routes: Vec<(&'static str, Vec<u8>)>) -> String {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("mock server binds");
    let address = listener.local_addr().expect("mock server address");
    let routes: Arc<HashMap<String, Vec<u8>>> = Arc::new(
        routes
            .into_iter()
            .map(|(path, body)| (path.to_string(), body))
            .collect(),
    );
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        request.extend_from_slice(&chunk[..read]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            let request = String::from_utf8_lossy(&request);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .map_or("/", |target| target.split('?').next().unwrap_or(target));
            let (status, body) = match routes.get(path) {
                Some(body) => ("200 OK", body.clone()),
                None => ("404 Not Found", br#"{"error":"not found"}"#.to_vec()),
            };
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
    });
    format!("http://{address}")
}

#[test]
fn from_api_downloads_cookbook_blobs_into_bookshelf_dir() {
    const BLOB: &[u8] = b"cli cookbook blob\n";
    // MD5 of the blob above.
    const BLOB_CHECKSUM: &str = "cdeca7093b5660802bcc96f48c90aabd";
    let version = serde_json::json!({
        "name": "app-1.2.3",
        "cookbook": "app",
        "version": "1.2.3",
        "frozen?": false,
        "metadata": {"name": "app", "version": "1.2.3"},
        "files": [{
            "name": "cli.txt",
            "path": "files/cli.txt",
            "checksum": BLOB_CHECKSUM,
            "url": "/blobs/cli"
        }]
    })
    .to_string();
    let cookbook = serde_json::json!({
        "url": "/organizations/acme/cookbooks/app",
        "versions": {
            "1.2.3": [
                {"version": "1.2.3", "url": "/organizations/acme/cookbooks/app/1.2.3"}
            ]
        }
    });
    let cookbooks = serde_json::json!({"app": cookbook}).to_string();
    let server = start_mock_legacy_server(vec![
        (
            "/organizations/acme",
            br#"{"name":"acme","full_name":"Acme","guid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#
                .to_vec(),
        ),
        ("/organizations/acme/cookbooks", cookbooks.into_bytes()),
        (
            "/organizations/acme/cookbooks/app",
            cookbook.to_string().into_bytes(),
        ),
        (
            "/organizations/acme/cookbooks/app/1.2.3",
            version.into_bytes(),
        ),
        ("/blobs/cli", BLOB.to_vec()),
    ]);

    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("migrator.pem");
    std::fs::write(&key, PRIVATE_KEY).unwrap();
    let output = dir.path().join("snapshot.json");
    let bookshelf = dir.path().join("bookshelf");
    let args = [
        "from-api",
        "--url",
        server.as_str(),
        "--client-name",
        "migrator",
        "--key",
        key.to_str().unwrap(),
        "--org",
        "acme",
        "--output",
        output.to_str().unwrap(),
        "--bookshelf-dir",
        bookshelf.to_str().unwrap(),
    ];

    let first = run(&args);
    assert!(first.status.success(), "{}", stderr(&first));
    let text = stdout(&first);
    assert!(text.contains(&format!("Bookshelf: {}", bookshelf.display())));
    assert!(text.contains("Cookbook blobs: 1 downloaded, 0 already present"));
    let blob = bookshelf
        .join("organization-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .join(format!("checksum-{BLOB_CHECKSUM}"));
    assert_eq!(std::fs::read(&blob).unwrap(), BLOB);

    let second = run(&args);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(stdout(&second).contains("Cookbook blobs: 0 downloaded, 1 already present"));
    assert_eq!(std::fs::read(&blob).unwrap(), BLOB);
}

#[test]
fn import_help_lists_compression_options() {
    let output = run(&["import", "--help"]);
    assert!(output.status.success());
    let message = stdout(&output);
    assert!(message.contains("--compression"));
    assert!(message.contains("--config"));
    assert!(message.contains("--secrets-dir"));
    assert!(message.contains("--force"));
    assert!(message.contains("zlib"));
    assert!(message.contains("none"));
}

#[test]
fn export_help_lists_private_key_options() {
    let output = run(&["export", "--help"]);
    assert!(output.status.success());
    let message = stdout(&output);
    assert!(message.contains("--include-secrets"));
    assert!(message.contains("--include-private-keys"));
    assert!(message.contains("--archive"));
    assert!(message.contains("--bookshelf-dir"));
}

#[test]
fn from_goiardi_requires_url_key_org_and_output() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("admin.pem");
    let snapshot = dir.path().join("snapshot.json");
    let key = key.to_str().unwrap();
    let snapshot = snapshot.to_str().unwrap();
    std::fs::write(key, PRIVATE_KEY).unwrap();
    let required = [
        "--url",
        "http://127.0.0.1:1",
        "--client-name",
        "admin",
        "--key",
        key,
        "--org",
        "acme",
        "--output",
        snapshot,
    ];

    let output = run(&["from-goiardi"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("--url"));

    // `args` starts with the subcommand, so every flag index shifts by one.
    for (index, flag) in [(1, "--url"), (5, "--key"), (7, "--org"), (9, "--output")] {
        let mut args = vec!["from-goiardi"];
        args.extend_from_slice(&required);
        args.drain(index..index + 2);
        let output = run(&args);
        assert!(!output.status.success(), "{flag} is required");
        assert!(stderr(&output).contains(flag), "{}", stderr(&output));
    }
}

#[test]
fn from_goiardi_rejects_bad_org_and_socks() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("admin.pem");
    let snapshot = dir.path().join("snapshot.json");
    let key = key.to_str().unwrap();
    let snapshot = snapshot.to_str().unwrap();
    std::fs::write(key, PRIVATE_KEY).unwrap();
    let common = [
        "from-goiardi",
        "--url",
        "http://127.0.0.1:1",
        "--client-name",
        "admin",
        "--key",
        key,
        "--output",
        snapshot,
    ];

    let mut bad_org = common.to_vec();
    bad_org.extend(["--org", "Acme_1"]);
    let output = run(&bad_org);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("invalid organization"),
        "{}",
        stderr(&output)
    );

    let mut bad_socks = common.to_vec();
    bad_socks.extend(["--org", "acme", "--socks5", "localhost"]);
    let output = run(&bad_socks);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("--socks5"));
}

/// Run a `from-goiardi` dry run and assert that it names the bookshelf it did
/// not fill and leaves no snapshot behind.
fn assert_goiardi_dry_run(server: &str, key: &Path, dir: &Path) {
    let dry_run_output = dir.join("dry-run.json");
    let dry_run_bookshelf = dir.join("dry-run-bookshelf");
    let dry_run = run(&[
        "from-goiardi",
        "--url",
        server,
        "--client-name",
        "migrator",
        "--key",
        key.to_str().expect("key path is utf-8"),
        "--org",
        "acme",
        "--output",
        dry_run_output.to_str().expect("snapshot path is utf-8"),
        "--bookshelf-dir",
        dry_run_bookshelf.to_str().expect("bookshelf path is utf-8"),
        "--dry-run",
    ]);
    assert!(dry_run.status.success(), "{}", stderr(&dry_run));
    assert_eq!(
        stdout(&dry_run).trim(),
        dry_run_output.display().to_string(),
        "a dry run reports the snapshot path it would have written"
    );
    assert!(
        stderr(&dry_run).contains(&format!(
            "Bookshelf: {} (not copied on a dry run)",
            dry_run_bookshelf.display()
        )),
        "{}",
        stderr(&dry_run)
    );
    assert!(
        !dry_run_output.exists(),
        "a dry run must not write the snapshot"
    );
}

#[test]
fn from_goiardi_writes_a_snapshot_and_reports_the_bookshelf() {
    let server = start_mock_legacy_server(
        [
            "/users",
            "/clients",
            "/roles",
            "/environments",
            "/nodes",
            "/data",
            "/cookbooks",
        ]
        .into_iter()
        .map(|path| (path, b"{}".to_vec()))
        .collect(),
    );

    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("migrator.pem");
    std::fs::write(&key, PRIVATE_KEY).unwrap();
    let output = dir.path().join("snapshot.json");
    let bookshelf = dir.path().join("bookshelf");
    let args = [
        "from-goiardi",
        "--url",
        server.as_str(),
        "--client-name",
        "migrator",
        "--key",
        key.to_str().unwrap(),
        "--org",
        "acme",
        "--org-full-name",
        "Acme",
        "--output",
        output.to_str().unwrap(),
        "--bookshelf-dir",
        bookshelf.to_str().unwrap(),
        "--skip-orphan-clients",
    ];

    let crawled = run(&args);
    assert!(crawled.status.success(), "{}", stderr(&crawled));
    let text = stdout(&crawled);
    let path = output.display().to_string();
    // The crawler owns stdout: one line, the bare snapshot path.
    assert_eq!(text.trim(), path);
    assert_eq!(text.matches(&path).count(), 1, "{text}");
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(
        stderr(&crawled).contains(&format!("Bookshelf: {}", bookshelf.display())),
        "{}",
        stderr(&crawled)
    );
    let snapshot = microwave_migrate::read_snapshot(&output).unwrap();
    assert_eq!(snapshot.source.layout.as_deref(), Some("goiardi"));
    assert_eq!(snapshot.data.orgs[0].name, "acme");
    assert_eq!(snapshot.data.orgs[0].full_name, "Acme");
    // The zero-user source still produces an importable admin user.
    let admin = snapshot
        .data
        .users
        .iter()
        .find(|user| user.username == "admin")
        .expect("synthesized admin");
    assert!(admin.admin);

    let target = tempfile::tempdir().unwrap();
    let imported = run(&[
        "import",
        "--data-dir",
        target.path().to_str().unwrap(),
        "--input",
        output.to_str().unwrap(),
        "--yes",
    ]);
    assert!(imported.status.success(), "{}", stderr(&imported));
    let store = SqliteStore::open(&database(target.path())).unwrap();
    assert!(store.find_user("admin").unwrap().unwrap().admin);

    assert_goiardi_dry_run(&server, &key, dir.path());
}

#[test]
fn from_api_help_lists_org_and_api_version() {
    let output = run(&["from-api", "--help"]);
    assert!(output.status.success());
    let message = stdout(&output);
    assert!(message.contains("--org"));
    assert!(message.contains("--api-version"));
    assert!(message.contains("--bookshelf-dir"));
    assert!(message.contains("--ca-file"));
    assert!(message.contains("--insecure"));
    assert!(message.contains("Crawl a live legacy Chef Infra Server"));
}

#[test]
fn from_api_rejects_ca_file_together_with_insecure() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(&[
        "from-api",
        "--url",
        "https://chef.example.com",
        "--client-name",
        "migration",
        "--key",
        dir.path().join("migration.pem").to_str().unwrap(),
        "--output",
        dir.path().join("snapshot.json").to_str().unwrap(),
        "--insecure",
        "--ca-file",
        dir.path().join("ca.pem").to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("cannot be used with"));
}

// ---------------------------------------------------------------------------
// PostgreSQL-gated snapshot coverage
// ---------------------------------------------------------------------------

fn postgres_url() -> Option<String> {
    std::env::var("MICROWAVE_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
}

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is past the unix epoch")
        .as_nanos();
    format!("{prefix}-{}-{nanos}", std::process::id())
}

/// Assert that the import left the OAuth sequence past the imported ids, so a
/// later insert cannot collide, and that a fresh application gets a new id.
fn assert_oauth_sequence_advanced(
    runtime: &tokio::runtime::Runtime,
    target: &microwave_store_postgres::PostgresStore,
    imported_id: i64,
) {
    use microwave_store::OAuthRepository;

    let max: i64 = runtime
        .block_on(
            sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM oauth_applications")
                .fetch_one(target.pool()),
        )
        .expect("read imported OAuth max id");
    assert!(
        max >= imported_id,
        "imported OAuth application id {imported_id} must survive, got max {max}"
    );
    let next: i64 = runtime
        .block_on(
            sqlx::query_scalar(
                "SELECT nextval(pg_get_serial_sequence('oauth_applications', 'id'))",
            )
            .fetch_one(target.pool()),
        )
        .expect("read OAuth sequence");
    assert!(
        next > max,
        "fresh target sequence must advance beyond imported max id {max}, got {next}"
    );
    let application = runtime
        .block_on(target.create_oauth_application(
            &unique("pg-oauth-after-import"),
            "https://example.com/callback",
            "",
            Confidential::Yes,
        ))
        .expect("create OAuth application after snapshot import");
    assert!(
        application.id > max,
        "a post-import application must get an id beyond {max}, got {}",
        application.id
    );
}

#[test]
fn postgres_export_and_import_round_trip_through_the_cli() {
    use microwave_store::{IdentityRepository, OAuthRepository};

    let Some(url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect to configured PostgreSQL");
    let username = unique("pg-migrate-user");
    let user = runtime
        .block_on(store.create_user(
            &username,
            &format!("{username}@example.com"),
            "bcrypt",
            "pg-hash",
            "pg-salt",
            Admin::Yes,
        ))
        .expect("create user");
    let source_application = runtime
        .block_on(store.create_oauth_application(
            &unique("pg-oauth-source"),
            "https://example.com/source",
            "",
            Confidential::Yes,
        ))
        .expect("create source OAuth application");
    drop(store);

    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("pg-snapshot.json");
    let exported = run(&[
        "export",
        "--database-url",
        &url,
        "--output",
        snapshot.to_str().unwrap(),
    ]);
    assert!(
        exported.status.success(),
        "export failed: {}",
        stderr(&exported)
    );
    assert!(stdout(&exported).contains("Exported snapshot"));
    assert!(snapshot.is_file());

    // Import into a fresh database so a missing sequence reset is detectable:
    // the source database's sequences are already past the exported ids.
    let scratch_suffix = unique("target");
    let (scratch_name, target_url) = scratch_database(&url, &scratch_suffix);
    for attempt in 0..2 {
        let imported = run(&[
            "import",
            "--database-url",
            &target_url,
            "--input",
            snapshot.to_str().unwrap(),
            "--yes",
        ]);
        assert!(
            imported.status.success(),
            "import attempt {attempt} failed: {}",
            stderr(&imported)
        );
        assert!(stdout(&imported).contains("Imported snapshot"));
    }

    let target = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(
            &target_url,
        ))
        .expect("connect to fresh target");
    let restored = runtime
        .block_on(target.find_user(&username))
        .expect("find imported user")
        .expect("imported user exists");
    assert_eq!(restored.id, user.id);
    assert_eq!(restored.password_hash, "pg-hash");
    assert!(restored.admin);

    assert_oauth_sequence_advanced(&runtime, &target, source_application.id);
    drop(target);
    drop_scratch_database(&url, &scratch_name);
}

#[test]
fn postgres_import_with_compression_none_stores_plain_serialized_objects() {
    use microwave_store::{AuthzRepository, IdentityRepository, ObjectRepository};

    let Some(url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect to configured PostgreSQL");
    let suffix = unique("pg-plain");
    let org = runtime
        .block_on(store.create_org(&format!("org-{suffix}"), "Plain Import Org"))
        .expect("create org");
    let creator = runtime
        .block_on(store.create_actor())
        .expect("create actor");
    runtime
        .block_on(store.create_container_for_org(&org.id, "nodes"))
        .expect("create nodes container");
    let name = format!("node-{suffix}");
    let body = format!(r#"{{"name":"{name}","run_list":[]}}"#);
    runtime
        .block_on(store.create_node(
            &org.id,
            NewNode {
                name: &name,
                body: &body,
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &creator,
            },
        ))
        .expect("create node");
    drop(store);

    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("pg-plain.json");
    let exported = run(&[
        "export",
        "--database-url",
        &url,
        "--output",
        snapshot.to_str().unwrap(),
    ]);
    assert!(
        exported.status.success(),
        "export failed: {}",
        stderr(&exported)
    );

    let (scratch_name, target_url) = scratch_database(&url, &suffix);
    let imported = run(&[
        "import",
        "--database-url",
        &target_url,
        "--input",
        snapshot.to_str().unwrap(),
        "--compression",
        "none",
        "--yes",
    ]);
    assert!(
        imported.status.success(),
        "import failed: {}",
        stderr(&imported)
    );
    assert!(stdout(&imported).contains("Import compression: none"));

    let target = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(
            &target_url,
        ))
        .expect("connect to plain import target");
    let raw: String = runtime
        .block_on(
            sqlx::query_scalar(
                "SELECT serialized_object FROM nodes WHERE org_id = $1 AND name = $2",
            )
            .bind(&org.id)
            .bind(&name)
            .fetch_one(target.pool()),
        )
        .expect("read raw imported value");
    assert_eq!(raw, body);
    assert!(!raw.starts_with("mwz1:"));
    let node = runtime
        .block_on(target.find_node(&org.id, &name))
        .expect("find imported node")
        .expect("imported node exists");
    assert_eq!(node.serialized_object, body);

    drop(target);
    drop_scratch_database(&url, &scratch_name);
}

#[test]
fn postgres_archive_export_and_import_round_trip_bookshelf() {
    use microwave_store::IdentityRepository;

    let Some(url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect to configured PostgreSQL");
    let username = unique("pg-archive-user");
    let user = runtime
        .block_on(store.create_user(
            &username,
            &format!("{username}@example.com"),
            "bcrypt",
            "pg-archive-hash",
            "pg-archive-salt",
            Admin::No,
        ))
        .expect("create archive user");
    drop(store);

    let source = tempfile::tempdir().unwrap();
    let bookshelf = source.path().join("bookshelf");
    let blob_dir = bookshelf.join("organization-archive");
    std::fs::create_dir_all(&blob_dir).unwrap();
    std::fs::write(blob_dir.join("checksum-feedface"), b"pg-blob").unwrap();
    let archive = source.path().join("pg-archive.tar.gz");
    let exported = run(&[
        "export",
        "--database-url",
        &url,
        "--bookshelf-dir",
        bookshelf.to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
    ]);
    assert!(
        exported.status.success(),
        "archive export failed: {}",
        stderr(&exported)
    );
    assert!(archive.is_file());

    let suffix = unique("pg-archive-target");
    let (scratch_name, target_url) = scratch_database(&url, &suffix);
    let target_root = tempfile::tempdir().unwrap();
    let target_bookshelf = target_root.path().join("bookshelf");
    let imported = run(&[
        "import",
        "--database-url",
        &target_url,
        "--bookshelf-dir",
        target_bookshelf.to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        imported.status.success(),
        "archive import failed: {}",
        stderr(&imported)
    );

    let target = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(
            &target_url,
        ))
        .expect("connect to archive target");
    let restored = runtime
        .block_on(target.find_user(&username))
        .expect("find archive user")
        .expect("archive user exists");
    assert_eq!(restored.id, user.id);
    assert_eq!(
        std::fs::read(
            target_bookshelf
                .join("organization-archive")
                .join("checksum-feedface")
        )
        .unwrap(),
        b"pg-blob"
    );
    drop(target);
    drop_scratch_database(&url, &scratch_name);
}

#[test]
fn postgres_snapshot_source_flag_is_required() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("unused.json");
    let output = run(&["export", "--output", output.to_str().unwrap()]);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("--data-dir") || message.contains("--database-url"));
}

fn database_url_with_name(url: &str, name: &str) -> String {
    let (base, query) = match url.split_once('?') {
        Some((base, query)) => (base, format!("?{query}")),
        None => (url, String::new()),
    };
    let prefix = match base.rfind('/') {
        Some(index) => &base[..=index],
        None => base,
    };
    format!("{prefix}{name}{query}")
}

fn scratch_database(base_url: &str, suffix: &str) -> (String, String) {
    let name = format!("migrate_{suffix}").replace('-', "_");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a test runtime");
    runtime.block_on(async {
        let pool = sqlx::PgPool::connect(base_url)
            .await
            .expect("connect to configured PostgreSQL");
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&pool)
            .await
            .expect("create scratch database");
        pool.close().await;
    });
    let url = database_url_with_name(base_url, &name);
    (name, url)
}

fn drop_scratch_database(base_url: &str, name: &str) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a test runtime");
    runtime.block_on(async {
        let pool = sqlx::PgPool::connect(base_url)
            .await
            .expect("connect to configured PostgreSQL");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE \"{name}\" WITH (FORCE)"
        )))
        .execute(&pool)
        .await
        .expect("drop scratch database");
        pool.close().await;
    });
}
