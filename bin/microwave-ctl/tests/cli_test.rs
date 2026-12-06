//! End-to-end coverage for the `microwave-ctl` command-line surface.
//!
//! Each test drives the built `microwave-ctl` binary against a temporary SQLite
//! installation and asserts on its exit status and output.

use assert_cmd::Command;
use microwave_crypto::{
    generate_rsa_keypair, parse_private_key_pem, sign_request, verify_password, verify_request,
    CanonicalRequest, PasswordHash, SignVersion,
};
use microwave_store::{ActorType, Admin, SqliteStore, Validator};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

fn ctl(dir: &Path) -> Command {
    let mut command = Command::cargo_bin("microwave-ctl").expect("locate microwave-ctl binary");
    command
        .env_remove("MW_CONFIG")
        .env_remove("MW_DATABASE__DRIVER")
        .env_remove("MW_DATABASE__URL")
        .env_remove("MW_AUTH__SUPERUSER_NAME")
        .env_remove("MW_SERVER_BIN")
        .env_remove("MW_SERVICE_FOREGROUND")
        .env("MW_PATHS__DATA_DIR", dir);
    command
}

fn run(dir: &Path, args: &[&str]) -> Output {
    ctl(dir).args(args).output().expect("run microwave-ctl")
}

/// The `chef-server-ctl` alias ships as a symlink to `microwave-ctl`; build the
/// same shape here so `argv[0]` carries the alias name.
#[cfg(unix)]
fn ctl_alias(dir: &Path, bin_dir: &Path) -> Command {
    use std::os::unix::fs::symlink;

    let alias = bin_dir.join("chef-server-ctl");
    if !alias.exists() {
        symlink(assert_cmd::cargo::cargo_bin("microwave-ctl"), &alias)
            .expect("create chef-server-ctl symlink");
    }
    let mut command = Command::new(alias);
    command
        .env_remove("MW_CONFIG")
        .env_remove("MW_DATABASE__DRIVER")
        .env_remove("MW_DATABASE__URL")
        .env_remove("MW_AUTH__SUPERUSER_NAME")
        .env_remove("MW_SERVER_BIN")
        .env_remove("MW_SERVICE_FOREGROUND")
        .env("MW_PATHS__DATA_DIR", dir);
    command
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed\nstdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

#[test]
fn version_prints_a_semver() {
    let output = Command::cargo_bin("microwave-ctl")
        .unwrap()
        .arg("version")
        .output()
        .unwrap();
    assert_success(&output);
    assert!(stdout(&output).contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn user_create_list_show_and_delete() {
    let dir = tempfile::tempdir().unwrap();

    let created = run(
        dir.path(),
        &[
            "user-create",
            "alice",
            "--email",
            "alice@example.com",
            "--password",
            "hunter2",
            "--admin",
        ],
    );
    assert_success(&created);
    assert!(stdout(&created).contains("alice"));

    let listed = run(dir.path(), &["user-list"]);
    assert_success(&listed);
    assert!(stdout(&listed).contains("alice"));

    let shown = run(dir.path(), &["user-show", "alice"]);
    assert_success(&shown);
    let text = stdout(&shown);
    assert!(text.contains("username: alice"));
    assert!(text.contains("email: alice@example.com"));
    assert!(text.contains("admin: true"));
    assert!(!text.contains("password_hash"));

    let deleted = run(dir.path(), &["user-delete", "alice"]);
    assert_success(&deleted);

    let listed = run(dir.path(), &["user-list"]);
    assert_success(&listed);
    assert!(!stdout(&listed).contains("alice"));

    let missing = run(dir.path(), &["user-show", "alice"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("not found"));
}

#[test]
fn org_create_list_show_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "bob", "--password", "bob-password"],
    ));

    let created = run(
        dir.path(),
        &[
            "org-create",
            "acme",
            "--full-name",
            "Acme Corp",
            "--creator",
            "bob",
        ],
    );
    assert_success(&created);

    let listed = run(dir.path(), &["org-list"]);
    assert_success(&listed);
    assert!(stdout(&listed).contains("acme"));

    let shown = run(dir.path(), &["org-show", "acme"]);
    assert_success(&shown);
    let text = stdout(&shown);
    assert!(text.contains("name: acme"));
    assert!(text.contains("full_name: Acme Corp"));
    assert!(text.contains("bob"));

    let deleted = run(dir.path(), &["org-delete", "acme"]);
    assert_success(&deleted);

    let listed = run(dir.path(), &["org-list"]);
    assert_success(&listed);
    assert!(!stdout(&listed).contains("acme"));

    let missing = run(dir.path(), &["org-show", "acme"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("not found"));
}

/// Strict tenant map that does not mention `acme` at all.
fn write_unmapped_strict_config(dir: &Path) -> PathBuf {
    let config = dir.join("microwave-unmapped.toml");
    std::fs::write(
        &config,
        "[object_store]\n\
         backend = \"s3\"\n\
         endpoint = \"http://127.0.0.1:3900\"\n\
         health_bucket = \"mw-health\"\n\
         require_org_bucket = true\n",
    )
    .expect("write strict config");
    config
}

/// Strict tenant map that already maps `acme`, without credentials.
fn write_mapped_strict_config(dir: &Path) -> PathBuf {
    let config = dir.join("microwave-mapped.toml");
    std::fs::write(
        &config,
        "[object_store]\n\
         backend = \"s3\"\n\
         endpoint = \"http://127.0.0.1:3900\"\n\
         health_bucket = \"mw-health\"\n\
         require_org_bucket = true\n\n\
         [object_store.organizations.acme]\n\
         bucket = \"mw-acme\"\n",
    )
    .expect("write strict config");
    config
}

fn create_superuser(dir: &Path) {
    assert_success(&run(
        dir,
        &["user-create", "pivotal", "--password", "pivotal-password"],
    ));
}

/// The org id is printed on stdout as a hex UUID.
fn assert_printed_id(output: &Output) {
    let text = stdout(output);
    let id = text
        .lines()
        .find_map(|line| line.strip_prefix("id: "))
        .unwrap_or_else(|| panic!("no id line in stdout: {text}"));
    assert_eq!(id.len(), 32, "id is not an undashed UUID: {id}");
    assert!(
        id.chars().all(|c| c.is_ascii_hexdigit()),
        "id carries non-hex characters: {id}"
    );
}

#[test]
fn org_create_prints_the_id_and_tenant_guidance_on_a_strict_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_unmapped_strict_config(dir.path());
    create_superuser(dir.path());

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "org-create", "acme"])
        .output()
        .unwrap();
    assert_success(&output);
    assert_printed_id(&output);

    let text = stderr(&output);
    assert!(
        text.contains("[object_store.organizations.\"acme\"]"),
        "stderr: {text}"
    );
    assert!(
        text.contains("microwave-ctl set-secret object_store acme.access_key"),
        "stderr: {text}"
    );
    assert!(
        text.contains("microwave-ctl set-secret object_store acme.secret_key"),
        "stderr: {text}"
    );
    assert!(text.contains("microwave-ctl reload"), "stderr: {text}");
    assert!(text.contains("not usable yet"), "stderr: {text}");
}

#[test]
fn org_create_stays_quiet_without_a_strict_config() {
    let dir = tempfile::tempdir().unwrap();
    create_superuser(dir.path());

    let output = run(dir.path(), &["org-create", "acme"]);
    assert_success(&output);
    assert_printed_id(&output);

    let text = stderr(&output);
    assert!(
        !text.contains("object_store.organizations"),
        "stderr: {text}"
    );
    assert!(!text.contains("set-secret"), "stderr: {text}");
    assert!(!text.contains("not usable yet"), "stderr: {text}");
    assert!(!text.contains("microwave-ctl reload"), "stderr: {text}");
}

#[test]
fn org_create_ignores_an_unknown_org_entry_in_a_non_strict_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("microwave-ghost.toml");
    std::fs::write(
        &config,
        "[object_store]\n\
         backend = \"s3\"\n\
         bucket = \"mw-shared\"\n\
         endpoint = \"http://127.0.0.1:3900\"\n\n\
         [object_store.organizations.ghost]\n\
         bucket = \"mw-ghost\"\n",
    )
    .unwrap();
    create_superuser(dir.path());

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "org-create", "acme"])
        .output()
        .unwrap();
    assert_success(&output);
    assert_printed_id(&output);
    assert_eq!(stderr(&output), "", "stderr: {}", stderr(&output));
}

#[test]
fn org_create_only_lists_missing_credentials_for_a_mapped_org() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_mapped_strict_config(dir.path());
    create_superuser(dir.path());

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "org-create", "acme"])
        .output()
        .unwrap();
    assert_success(&output);

    let text = stderr(&output);
    assert!(
        text.contains("microwave-ctl set-secret object_store acme.access_key"),
        "stderr: {text}"
    );
    assert!(
        text.contains("microwave-ctl set-secret object_store acme.secret_key"),
        "stderr: {text}"
    );
    assert!(
        !text.contains("[object_store.organizations."),
        "the entry exists already: {text}"
    );
}

#[test]
fn org_user_add_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "bob", "--password", "bob-password"],
    ));
    assert_success(&run(
        dir.path(),
        &["user-create", "carol", "--password", "carol-password"],
    ));
    assert_success(&run(
        dir.path(),
        &["org-create", "acme", "--creator", "bob"],
    ));

    let added = run(dir.path(), &["org-user-add", "acme", "carol"]);
    assert_success(&added);
    assert!(stdout(&added).contains("carol"));

    let shown = run(dir.path(), &["org-show", "acme"]);
    assert_success(&shown);
    assert!(stdout(&shown).contains("carol"));

    let store = SqliteStore::open(&dir.path().join("microwave.db")).unwrap();
    let org = store.find_org("acme").unwrap().unwrap();
    assert_eq!(store.list_org_users(&org.id).unwrap().len(), 2);
    drop(store);

    let removed = run(dir.path(), &["org-user-remove", "acme", "carol"]);
    assert_success(&removed);

    let shown = run(dir.path(), &["org-show", "acme"]);
    assert_success(&shown);
    assert!(!stdout(&shown).contains("carol"));

    let removed_again = run(dir.path(), &["org-user-remove", "acme", "carol"]);
    assert!(!removed_again.status.success());
    assert!(stderr(&removed_again).contains("not found"));
}

#[test]
fn password_reset_prints_a_working_password() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "alice", "--password", "original-password"],
    ));

    let reset = run(dir.path(), &["password", "alice"]);
    assert_success(&reset);
    let text = stdout(&reset);
    let prefix = "New password for alice: ";
    let password = text
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .expect("password output line")
        .trim()
        .to_string();
    assert_ne!(password, "");
    assert_ne!(password, "original-password");

    let store = SqliteStore::open(&dir.path().join("microwave.db")).unwrap();
    let user = store.find_user("alice").unwrap().unwrap();
    let stored = PasswordHash {
        hash: user.password_hash,
        salt: user.password_salt,
        hash_type: user.hash_type,
    };
    assert!(verify_password(&password, &stored));
    assert!(!verify_password("original-password", &stored));
}

#[test]
fn backup_and_restore_round_trip() {
    let data = tempfile::tempdir().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let backup_path = backups.path().join("snapshot");

    assert_success(&run(
        data.path(),
        &[
            "user-create",
            "persisted",
            "--password",
            "persisted-password",
        ],
    ));
    let bookshelf = data.path().join("bookshelf");
    std::fs::create_dir_all(&bookshelf).unwrap();
    std::fs::write(bookshelf.join("blob"), b"cookbook-bytes").unwrap();

    let backed_up = run(data.path(), &["backup", backup_path.to_str().unwrap()]);
    assert_success(&backed_up);
    assert!(backup_path.join("microwave.db").is_file());
    assert!(backup_path.join("bookshelf").join("blob").is_file());

    assert_success(&run(
        data.path(),
        &[
            "user-create",
            "transient",
            "--password",
            "transient-password",
        ],
    ));
    std::fs::write(bookshelf.join("blob"), b"mutated").unwrap();
    std::fs::write(bookshelf.join("extra"), b"extra").unwrap();

    let refused = run(data.path(), &["restore", backup_path.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("--yes"));
    assert!(stdout(&refused).contains("Restore target:"));

    let restored = run(
        data.path(),
        &["restore", backup_path.to_str().unwrap(), "--yes"],
    );
    assert_success(&restored);

    let listed = run(data.path(), &["user-list"]);
    assert_success(&listed);
    let text = stdout(&listed);
    assert!(text.contains("persisted"));
    assert!(!text.contains("transient"));
    assert_eq!(
        std::fs::read(bookshelf.join("blob")).unwrap(),
        b"cookbook-bytes"
    );
    assert!(!bookshelf.join("extra").exists());

    assert!(SqliteStore::verify_database(&data.path().join("microwave.db")).is_ok());
}

#[cfg(unix)]
#[test]
fn chef_server_ctl_alias_uses_the_same_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let bins = tempfile::tempdir().unwrap();
    let alias = || ctl_alias(dir.path(), bins.path());

    let help = alias().arg("--help").output().unwrap();
    assert_success(&help);
    assert!(stdout(&help).contains("chef-server-ctl"));

    let version = alias().arg("version").output().unwrap();
    assert_success(&version);
    assert!(stdout(&version).contains(env!("CARGO_PKG_VERSION")));

    let created = alias()
        .args(["user-create", "alias-user", "--password", "alias-password"])
        .output()
        .unwrap();
    assert_success(&created);

    let listed = run(dir.path(), &["user-list"]);
    assert_success(&listed);
    assert!(stdout(&listed).contains("alias-user"));
}

#[test]
fn status_reports_storage_and_superuser_state() {
    let dir = tempfile::tempdir().unwrap();

    let fresh = run(dir.path(), &["status"]);
    assert_success(&fresh);
    let text = stdout(&fresh);
    assert!(text.contains("data_dir:"));
    assert!(text.contains("database:"));
    assert!(text.contains("database_readable: false"));
    assert!(text.contains("superuser: pivotal (absent)"));

    assert_success(&run(
        dir.path(),
        &[
            "user-create",
            "pivotal",
            "--password",
            "pivotal-password",
            "--admin",
        ],
    ));

    let ready = run(dir.path(), &["status"]);
    assert_success(&ready);
    let text = stdout(&ready);
    assert!(text.contains("database_readable: true"));
    assert!(text.contains("superuser: pivotal (present)"));
}

struct MockSearchServer {
    base_url: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockSearchServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock search server");
        let address = listener.local_addr().expect("read mock search address");
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let handle = thread::spawn(move || loop {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if flag.load(Ordering::SeqCst) {
                break;
            }
            let (header, body) = read_http_request(&mut stream);
            let path = header
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or_default();
            match path {
                "/chef" => write_http_response(&mut stream, "200 OK", "{}"),
                "/chef/_delete_by_query" => write_http_response(
                    &mut stream,
                    "200 OK",
                    r#"{"timed_out":false,"total":0,"deleted":0,"version_conflicts":0,"noops":0,"failures":[]}"#,
                ),
                "/_bulk" => write_http_response(&mut stream, "200 OK", &bulk_response(&body)),
                "/chef/_refresh" => write_http_response(
                    &mut stream,
                    "200 OK",
                    r#"{"_shards":{"total":1,"successful":1,"failed":0}}"#,
                ),
                _ => write_http_response(&mut stream, "404 Not Found", r#"{"error":"not found"}"#),
            }
        });
        Self {
            base_url: format!("http://{address}"),
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for MockSearchServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let address = self.base_url.trim_start_matches("http://");
        let _ = TcpStream::connect(address);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> (String, String) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }

        let Some(header_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let header = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let content_length = header
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if !name.eq_ignore_ascii_case("content-length") {
                    return None;
                }
                value.trim().parse::<usize>().ok()
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            }
        }
        let body_end = (body_start + content_length).min(buffer.len());
        return (
            header,
            String::from_utf8_lossy(&buffer[body_start..body_end]).to_string(),
        );
    }
    (String::new(), String::new())
}

fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn bulk_response(body: &str) -> String {
    let ids: Vec<&str> = body
        .lines()
        .step_by(2)
        .filter_map(|line| {
            let start = line.find("\"_id\":\"")? + "\"_id\":\"".len();
            let rest = &line[start..];
            let end = rest.find('"')?;
            Some(&rest[..end])
        })
        .collect();
    let items = ids
        .iter()
        .map(|id| format!(r#"{{"index":{{"_index":"chef","_id":"{id}","status":201}}}}"#))
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"{{"errors":false,"items":[{items}]}}"#)
}

#[test]
fn reindex_purge_reports_completed_remote_work() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "bob", "--password", "bob-password"],
    ));
    assert_success(&run(
        dir.path(),
        &["org-create", "acme", "--creator", "bob"],
    ));
    create_client(dir.path(), "acme", "web");

    let server = MockSearchServer::start();
    let config = dir.path().join("opensearch.toml");
    std::fs::write(
        &config,
        format!(
            "[search]\nbackend = \"opensearch\"\nurl = \"{}\"\n",
            server.base_url
        ),
    )
    .unwrap();
    let output = ctl(dir.path())
        .args([
            "--config",
            config.to_str().unwrap(),
            "reindex",
            "--org",
            "acme",
            "--purge",
        ])
        .output()
        .unwrap();

    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("search_backend: opensearch"));
    assert!(text.contains("organization: acme"));
    assert!(text.contains("purged_organizations: 1"));
    assert!(text.contains("documents_acknowledged: 3"));
    assert!(text.contains("completed without reported delete failures"));
    assert!(text.contains("verify search results"));
}

#[test]
fn reindex_reports_relational_authority_for_the_embedded_backend() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "bob", "--password", "bob-password"],
    ));
    assert_success(&run(
        dir.path(),
        &["org-create", "acme", "--creator", "bob"],
    ));
    create_client(dir.path(), "acme", "web");

    let output = run(dir.path(), &["reindex"]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("search_backend: embedded"));
    assert!(text.contains("relational search is authoritative"));
    assert!(text.contains("organizations: 1"));
    assert!(text.contains("clients: 2"));
    assert!(!text.contains("not implemented"));

    let scoped = run(dir.path(), &["reindex", "--org", "acme"]);
    assert_success(&scoped);
    assert!(stdout(&scoped).contains("organization: acme"));
    assert!(stdout(&scoped).contains("documents_acknowledged: 3"));

    // `--purge` is accepted for the embedded backend, but there is no remote
    // index to delete or refresh, so no purge is claimed.
    let purged = run(dir.path(), &["reindex", "--org", "acme", "--purge"]);
    assert_success(&purged);
    let purged_text = stdout(&purged);
    assert!(purged_text.contains("relational search is authoritative"));
    assert!(!purged_text.contains("purged_organizations:"));
    assert!(!purged_text.contains("--purge deleted"));

    let missing = run(dir.path(), &["reindex", "--org", "missing"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("does not exist"));
}

#[test]
fn reindex_fails_loudly_when_a_remote_backend_is_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "bob", "--password", "bob-password"],
    ));
    assert_success(&run(
        dir.path(),
        &["org-create", "acme", "--creator", "bob"],
    ));

    let config = dir.path().join("opensearch.toml");
    std::fs::write(
        &config,
        "[search]\nbackend = \"opensearch\"\nurl = \"http://127.0.0.1:1\"\n",
    )
    .unwrap();
    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "reindex"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("reindex failed"));
    assert!(!stdout(&output).contains("documents_acknowledged"));
}

#[test]
fn reconfigure_validates_initializes_and_preserves_existing_data() {
    let dir = tempfile::tempdir().unwrap();

    let first = run(dir.path(), &["reconfigure"]);
    assert_success(&first);
    let text = stdout(&first);
    assert!(text.contains("configuration is valid"));
    assert!(text.contains("database_driver: sqlite"));
    assert!(text.contains("search_backend: embedded"));
    assert!(text.contains("object_store_backend: local"));
    assert!(text.contains("users: 0"));
    assert!(text.contains("organizations: 0"));
    assert!(text.contains("not restarted"));
    assert!(dir.path().join("microwave.db").is_file());

    assert_success(&run(
        dir.path(),
        &["user-create", "alice", "--password", "alice-password"],
    ));

    let second = run(dir.path(), &["reconfigure"]);
    assert_success(&second);
    assert!(stdout(&second).contains("users: 1"));

    let listed = run(dir.path(), &["user-list"]);
    assert_success(&listed);
    assert!(stdout(&listed).contains("alice"));

    let bad = dir.path().join("bad.toml");
    std::fs::write(&bad, "[server]\nbind = \"not-an-address\"\n").unwrap();
    let refused = ctl(dir.path())
        .args(["--config", bad.to_str().unwrap(), "reconfigure"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("server.bind"));
    assert!(!stdout(&refused).contains("metadata backend is ready"));
}

#[test]
fn reconfigure_with_bad_config_does_not_create_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.toml");
    std::fs::write(&bad, "[server]\nbind = \"not-an-address\"\n").unwrap();

    let output = ctl(dir.path())
        .args(["--config", bad.to_str().unwrap(), "reconfigure"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("server.bind"));
    assert!(
        !dir.path().join("microwave.db").exists(),
        "a failed reconfigure must not initialize the database"
    );
}

#[test]
fn tar_backup_and_restore_round_trip() {
    let data = tempfile::tempdir().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let archive = backups.path().join("snapshot.tar");

    assert_success(&run(
        data.path(),
        &[
            "user-create",
            "persisted",
            "--password",
            "persisted-password",
        ],
    ));
    let bookshelf = data.path().join("bookshelf");
    std::fs::create_dir_all(&bookshelf).unwrap();
    std::fs::write(bookshelf.join("blob"), b"cookbook-bytes").unwrap();

    let backed_up = run(
        data.path(),
        &["backup", archive.to_str().unwrap(), "--format", "tar"],
    );
    assert_success(&backed_up);
    assert!(archive.is_file());
    let contents = std::fs::read(&archive).unwrap();
    assert_ne!(
        contents,
        Vec::<u8>::new(),
        "backup archive must not be empty"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&archive).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // A second backup must not silently replace an existing archive.
    let again = run(
        data.path(),
        &["backup", archive.to_str().unwrap(), "--format", "tar"],
    );
    assert!(!again.status.success());
    assert!(stderr(&again).contains("already exists"));

    assert_success(&run(
        data.path(),
        &[
            "user-create",
            "transient",
            "--password",
            "transient-password",
        ],
    ));
    std::fs::write(bookshelf.join("blob"), b"mutated").unwrap();
    std::fs::write(bookshelf.join("extra"), b"extra").unwrap();

    let refused = run(data.path(), &["restore", archive.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("--yes"));
    assert!(stdout(&refused).contains("Restore target:"));

    // The refused restore must not have removed or replaced live data.
    let listed = run(data.path(), &["user-list"]);
    assert_success(&listed);
    assert!(stdout(&listed).contains("transient"));
    assert_eq!(std::fs::read(bookshelf.join("blob")).unwrap(), b"mutated");

    let restored = run(
        data.path(),
        &["restore", archive.to_str().unwrap(), "--yes"],
    );
    assert_success(&restored);
    let listed = run(data.path(), &["user-list"]);
    assert_success(&listed);
    let text = stdout(&listed);
    assert!(text.contains("persisted"));
    assert!(!text.contains("transient"));
    assert_eq!(
        std::fs::read(bookshelf.join("blob")).unwrap(),
        b"cookbook-bytes"
    );
    assert!(!bookshelf.join("extra").exists());
    assert!(SqliteStore::verify_database(&data.path().join("microwave.db")).is_ok());
}

#[test]
fn tar_restore_rejects_unexpected_archive_entries() {
    let data = tempfile::tempdir().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let archive = backups.path().join("hostile.tar");

    let file = std::fs::File::create(&archive).unwrap();
    let mut builder = tar::Builder::new(file);
    let mut header = tar::Header::new_gnu();
    header.set_size(4);
    header.set_mode(0o600);
    header.set_cksum();
    builder
        .append_data(&mut header, "pivotal.pem", &b"evil"[..])
        .unwrap();
    builder.finish().unwrap();

    let output = run(
        data.path(),
        &["restore", archive.to_str().unwrap(), "--yes"],
    );
    assert!(!output.status.success());
    assert!(stderr(&output).contains("unexpected entry"));
    assert!(!data.path().join("pivotal.pem").exists());

    let unknown_extension = backups.path().join("unknown.bin");
    std::fs::write(&unknown_extension, b"not a tar archive").unwrap();
    let output = run(
        data.path(),
        &[
            "restore",
            unknown_extension.to_str().unwrap(),
            "--yes",
            "--format",
            "tar",
        ],
    );
    assert!(!output.status.success());
    assert!(!stdout(&output).contains("Restored from"));
}

#[test]
fn help_lists_the_operational_surface() {
    let output = Command::cargo_bin("microwave-ctl")
        .unwrap()
        .arg("--help")
        .output()
        .unwrap();
    assert_success(&output);
    let text = stdout(&output);
    for command in ["reconfigure", "reindex", "pedant", "service", "backup"] {
        assert!(text.contains(command), "help is missing {command}: {text}");
    }
}

#[test]
fn service_help_documents_foreground_and_the_config_path() {
    let output = Command::cargo_bin("microwave-ctl")
        .unwrap()
        .args(["service", "start", "--help"])
        .output()
        .unwrap();
    assert_success(&output);
    let text = stdout(&output);
    for expected in ["--foreground", "--config", "--unit", "start"] {
        assert!(
            text.contains(expected),
            "service help is missing {expected}: {text}"
        );
    }
}

#[cfg(unix)]
mod operational_process_tests {
    use super::{assert_success, ctl, run, stderr, stdout};
    use std::ffi::CString;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    fn fake_tool(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(
            &path,
            "#!/bin/sh\n\
             if [ -n \"$MW_TEST_LOG\" ]; then\n\
               printf '%s\\n' \"$@\" >> \"$MW_TEST_LOG\"\n\
             fi\n\
             exit \"${MW_TEST_EXIT:-0}\"\n",
        )
        .expect("write fake tool script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make fake tool executable");
        path
    }

    /// A fake systemctl whose `reload` writes the request token into a status
    /// template, so the poll sees the server's answer.
    fn fake_reload_systemctl(dir: &Path) -> PathBuf {
        let path = dir.join("systemctl");
        std::fs::write(
            &path,
            "#!/bin/sh\n\
             if [ -n \"$MW_TEST_LOG\" ]; then\n\
               printf '%s\\n' \"$@\" >> \"$MW_TEST_LOG\"\n\
             fi\n\
             case \"$1\" in\n\
               is-active) exit \"${MW_TEST_ACTIVE_EXIT:-0}\";;\n\
               reload)\n\
                 token=$(cat \"$MW_PATHS__DATA_DIR/objectstore.reload.request\")\n\
                 if [ -n \"$MW_TEST_TOKEN_FILE\" ]; then printf '%s' \"$token\" > \"$MW_TEST_TOKEN_FILE\"; fi\n\
                 sed -e \"s/@TOKEN@/$token/g\" -e \"s/@BOOT@/$MW_TEST_BOOT/g\" \"$MW_TEST_TEMPLATE\" > \"$MW_PATHS__DATA_DIR/objectstore.reload\"\n\
                 exit \"${MW_TEST_RELOAD_EXIT:-0}\"\n\
                 ;;\n\
             esac\n\
             exit 0\n",
        )
        .expect("write fake systemctl script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make fake systemctl executable");
        path
    }

    /// A strict tenant-map config with acme mapped to its own bucket.
    fn write_strict_config(dir: &Path) -> PathBuf {
        let config = dir.join("microwave.toml");
        std::fs::write(
            &config,
            "[object_store]\n\
             backend = \"s3\"\n\
             endpoint = \"http://127.0.0.1:3900\"\n\
             health_bucket = \"mw-health\"\n\
             require_org_bucket = true\n\n\
             [object_store.organizations.acme]\n\
             bucket = \"mw-acme\"\n",
        )
        .expect("write strict config");
        config
    }

    /// A strict config that does not map acme.
    fn write_unmapped_strict_config(dir: &Path) -> PathBuf {
        let config = dir.join("microwave-unmapped.toml");
        std::fs::write(
            &config,
            "[object_store]\n\
             backend = \"s3\"\n\
             endpoint = \"http://127.0.0.1:3900\"\n\
             health_bucket = \"mw-health\"\n\
             require_org_bucket = true\n",
        )
        .expect("write strict config");
        config
    }

    fn create_org(dir: &Path) {
        assert_success(
            &ctl(dir)
                .args(["user-create", "pivotal", "--password", "pivotal-password"])
                .output()
                .expect("run user-create"),
        );
        assert_success(
            &ctl(dir)
                .args(["org-create", "acme"])
                .output()
                .expect("run org-create"),
        );
    }

    fn create_mapped_org(dir: &Path) {
        create_org(dir);
        for (name, value) in [
            ("acme.access_key", "acme-access"),
            ("acme.secret_key", "acme-secret"),
        ] {
            assert_success(
                &ctl(dir)
                    .args(["set-secret", "object_store", name, value])
                    .output()
                    .expect("run set-secret"),
            );
        }
    }

    fn write_status(dir: &Path, boot_id: &str, token: Option<&str>, at: &str, outcome: &str) {
        let token = token.map_or_else(|| "null".to_string(), |token| format!("\"{token}\""));
        std::fs::write(
            dir.join("objectstore.reload"),
            format!(
                "{{\"boot_id\":\"{boot_id}\",\"token\":{token},\"trigger\":\"boot\",\"at\":\"{at}\",\"outcome\":\"{outcome}\",\"message\":null}}"
            ),
        )
        .expect("write reload status");
    }

    fn status_template(dir: &Path, outcome: &str, message: Option<&str>) -> PathBuf {
        let template = dir.join("status.json");
        let message = message.map_or_else(|| "null".to_string(), |text| format!("\"{text}\""));
        std::fs::write(
            &template,
            format!(
                "{{\"boot_id\":\"@BOOT@\",\"token\":\"@TOKEN@\",\"trigger\":\"sighup\",\"at\":\"2026-11-07T00:00:01Z\",\"outcome\":\"{outcome}\",\"message\":{message}}}"
            ),
        )
        .expect("write status template");
        template
    }

    fn pedant_tags(log: &Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn pedant_passes_tags_as_separate_arguments_and_propagates_the_status() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_tool(dir.path(), "run-pedant.sh");
        let log = dir.path().join("pedant.log");

        let output = ctl(dir.path())
            .env("MW_PEDANT_SCRIPT", &script)
            .env("MW_TEST_LOG", &log)
            .env("MW_TEST_EXIT", "3")
            .args(["pedant", "users", "nodes", "core", "two words; rm -rf /"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(
            pedant_tags(&log),
            vec![
                "users".to_string(),
                "nodes".to_string(),
                "core".to_string(),
                "two words; rm -rf /".to_string(),
            ]
        );

        let success = ctl(dir.path())
            .env("MW_PEDANT_SCRIPT", &script)
            .env("MW_TEST_LOG", &log)
            .arg("pedant")
            .output()
            .unwrap();
        assert_success(&success);

        let missing = ctl(dir.path())
            .env("MW_PEDANT_SCRIPT", dir.path().join("missing.sh"))
            .arg("pedant")
            .output()
            .unwrap();
        assert!(!missing.status.success());
        assert!(stderr(&missing).contains("MW_PEDANT_SCRIPT"));
    }

    #[test]
    fn service_delegates_to_systemctl_with_direct_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let systemctl = fake_tool(dir.path(), "systemctl");
        let log = dir.path().join("systemctl.log");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_TEST_LOG", &log)
            .args(["service", "restart", "--unit", "demo.service"])
            .output()
            .unwrap();
        assert_success(&output);
        assert_eq!(
            pedant_tags(&log),
            vec!["restart".to_string(), "demo.service".to_string()]
        );

        let failed = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_TEST_LOG", &log)
            .env("MW_TEST_EXIT", "5")
            .args(["service", "status", "--unit", "demo.service"])
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(5));
        assert_eq!(stdout(&failed), "");

        let unavailable = ctl(dir.path())
            .env("MW_SYSTEMCTL", "/definitely/not/here/systemctl")
            .args(["service", "start"])
            .output()
            .unwrap();
        assert!(!unavailable.status.success());
        let text = stderr(&unavailable);
        assert!(text.contains("no systemd service manager"));
        assert!(text.contains("microwave-server serve"));
        assert!(text.contains("service start --foreground"));
    }

    #[test]
    fn service_rejects_option_like_units_before_running_systemctl() {
        let dir = tempfile::tempdir().unwrap();
        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", "/definitely/not/here/systemctl")
            .env("MW_SERVICE_UNIT", "-injected.service")
            .args(["service", "start"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let text = stderr(&output);
        assert!(text.contains("must not start with '-'"), "stderr: {text}");
        assert!(!text.contains("no systemd service manager"));
    }

    #[test]
    fn service_tail_uses_journalctl_without_requiring_systemctl() {
        let dir = tempfile::tempdir().unwrap();
        let journalctl = fake_tool(dir.path(), "journalctl");
        let log = dir.path().join("journalctl.log");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", "/definitely/not/here/systemctl")
            .env("MW_JOURNALCTL", &journalctl)
            .env("MW_TEST_LOG", &log)
            .args([
                "service",
                "tail",
                "--unit",
                "demo.service",
                "--lines",
                "5",
                "--follow",
            ])
            .output()
            .unwrap();
        assert_success(&output);
        assert_eq!(
            pedant_tags(&log),
            vec![
                "-u".to_string(),
                "demo.service".to_string(),
                "-n".to_string(),
                "5".to_string(),
                "-f".to_string()
            ]
        );

        let invalid = ctl(dir.path())
            .env("MW_SYSTEMCTL", "/definitely/not/here/systemctl")
            .env("MW_JOURNALCTL", &journalctl)
            .args(["service", "tail", "--lines", "0"])
            .output()
            .unwrap();
        assert!(!invalid.status.success());
        assert!(stderr(&invalid).contains("greater than zero"));
    }

    #[test]
    fn service_start_foreground_execs_the_server_with_direct_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let server = fake_tool(dir.path(), "microwave-server");
        let log = dir.path().join("server.log");
        // A space in the path proves the config is passed as one argument
        // rather than concatenated into a shell command.
        let config = dir.path().join("config with space.toml");
        std::fs::write(&config, "[server]\nbind = \"127.0.0.1:8000\"\n").unwrap();

        let output = ctl(dir.path())
            .env("MW_SERVER_BIN", &server)
            .env("MW_TEST_LOG", &log)
            .args([
                "service",
                "start",
                "--foreground",
                "--config",
                config.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_success(&output);
        assert_eq!(
            pedant_tags(&log),
            vec![
                "serve".to_string(),
                format!("--config={}", config.display())
            ]
        );

        // The CLI execs the fake server, so its exit status is the command's.
        let failed = ctl(dir.path())
            .env("MW_SERVER_BIN", &server)
            .env("MW_TEST_LOG", &log)
            .env("MW_TEST_EXIT", "7")
            .args([
                "service",
                "start",
                "--foreground",
                "--config",
                config.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(7));
        assert_eq!(stdout(&failed), "");
    }

    #[test]
    fn service_start_foreground_accepts_a_config_path_starting_with_a_dash() {
        let dir = tempfile::tempdir().unwrap();
        let server = fake_tool(dir.path(), "microwave-server");
        let log = dir.path().join("server.log");
        let config_name = "-microwave.toml";
        std::fs::write(
            dir.path().join(config_name),
            "[server]\nbind = \"127.0.0.1:8000\"\n",
        )
        .unwrap();

        // The global --config accepts a hyphen-leading value and the CLI
        // forwards it as one attached `--config=<path>` argument.
        let output = ctl(dir.path())
            .current_dir(dir.path())
            .env("MW_SERVER_BIN", &server)
            .env("MW_TEST_LOG", &log)
            .args(["service", "start", "--foreground", "--config", config_name])
            .output()
            .unwrap();
        assert_success(&output);
        assert_eq!(
            pedant_tags(&log),
            vec!["serve".to_string(), format!("--config={config_name}")]
        );
    }

    #[test]
    fn service_start_honours_the_foreground_environment_alternative() {
        let dir = tempfile::tempdir().unwrap();
        let server = fake_tool(dir.path(), "microwave-server");
        let log = dir.path().join("server.log");
        let config = dir.path().join("microwave.toml");
        std::fs::write(&config, "[server]\nbind = \"127.0.0.1:8000\"\n").unwrap();

        let output = ctl(dir.path())
            .env("MW_SERVER_BIN", &server)
            .env("MW_SERVICE_FOREGROUND", "1")
            .env("MW_TEST_LOG", &log)
            .args(["--config", config.to_str().unwrap(), "service", "start"])
            .output()
            .unwrap();
        assert_success(&output);
        assert_eq!(
            pedant_tags(&log),
            vec![
                "serve".to_string(),
                format!("--config={}", config.display())
            ]
        );
    }

    #[test]
    fn service_foreground_is_rejected_for_non_start_actions() {
        let dir = tempfile::tempdir().unwrap();
        let systemctl = fake_tool(dir.path(), "systemctl");
        let server = fake_tool(dir.path(), "microwave-server");
        let log = dir.path().join("tool.log");

        for action in ["stop", "restart", "status", "tail"] {
            let output = ctl(dir.path())
                .env("MW_SYSTEMCTL", &systemctl)
                .env("MW_SERVER_BIN", &server)
                .env("MW_SERVICE_FOREGROUND", "1")
                .env("MW_TEST_LOG", &log)
                .args(["service", action, "--foreground"])
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "{action} --foreground should fail: {}",
                stdout(&output)
            );
            assert!(
                stderr(&output).contains("only valid for `service start`"),
                "unexpected stderr for {action}: {}",
                stderr(&output)
            );
        }
        assert!(
            !log.exists(),
            "no tool should run when --foreground is rejected"
        );

        // The environment alternative is scoped to `start`, so setting it in a
        // container image must not break systemd control commands.
        let status = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_SERVICE_FOREGROUND", "1")
            .env("MW_TEST_LOG", &log)
            .args(["service", "status", "--unit", "demo.service"])
            .output()
            .unwrap();
        assert_success(&status);
        assert_eq!(
            pedant_tags(&log),
            vec!["status".to_string(), "demo.service".to_string()]
        );
    }

    #[test]
    fn service_foreground_reports_bad_server_binary_and_config_paths() {
        let dir = tempfile::tempdir().unwrap();
        let server = fake_tool(dir.path(), "microwave-server");
        let log = dir.path().join("server.log");

        let missing_binary = ctl(dir.path())
            .env("MW_SERVER_BIN", "/definitely/not/here/microwave-server")
            .env("MW_TEST_LOG", &log)
            .args(["service", "start", "--foreground"])
            .output()
            .unwrap();
        assert!(!missing_binary.status.success());
        assert!(stderr(&missing_binary).contains("MW_SERVER_BIN"));

        let missing_config = ctl(dir.path())
            .env("MW_SERVER_BIN", &server)
            .env("MW_TEST_LOG", &log)
            .args([
                "service",
                "start",
                "--foreground",
                "--config",
                dir.path().join("missing.toml").to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(!missing_config.status.success());
        assert!(stderr(&missing_config).contains("cannot read --config"));
        assert!(
            !log.exists(),
            "the server must not start with an unreadable config"
        );

        let unit = ctl(dir.path())
            .env("MW_SERVER_BIN", &server)
            .env("MW_TEST_LOG", &log)
            .args(["service", "start", "--foreground", "--unit", "demo.service"])
            .output()
            .unwrap();
        assert!(!unit.status.success());
        assert!(stderr(&unit).contains("--unit is not valid"));
    }

    #[test]
    fn reload_rejects_a_missing_tenant_entry_before_signalling() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_unmapped_strict_config(dir.path());
        create_org(dir.path());
        let systemctl = fake_tool(dir.path(), "systemctl");
        let log = dir.path().join("systemctl.log");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_TEST_LOG", &log)
            .args(["--config", config.to_str().unwrap(), "reload"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let text = stderr(&output);
        assert!(
            text.contains("no object_store.organizations entry"),
            "stderr: {text}"
        );
        assert!(text.contains("issue(s)"), "stderr: {text}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap_or_default(),
            "",
            "systemctl must not run before the tenant map is valid"
        );
    }

    #[test]
    fn reload_exits_four_when_the_service_is_inactive() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_strict_config(dir.path());
        create_mapped_org(dir.path());
        write_status(dir.path(), "boot-1", None, "2026-11-07T00:00:00Z", "ok");
        let systemctl = fake_reload_systemctl(dir.path());
        let log = dir.path().join("systemctl.log");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_TEST_LOG", &log)
            .env("MW_TEST_ACTIVE_EXIT", "3")
            .env("MW_RELOAD_TIMEOUT_MS", "200")
            .args(["--config", config.to_str().unwrap(), "reload"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(4));
        assert!(stderr(&output).contains("not running"));
        assert_eq!(
            pedant_tags(&log),
            vec![
                "is-active".to_string(),
                "--quiet".to_string(),
                "microwave-server".to_string()
            ]
        );
    }

    #[test]
    fn reload_exits_four_when_systemctl_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_strict_config(dir.path());
        create_mapped_org(dir.path());
        write_status(dir.path(), "boot-1", None, "2026-11-07T00:00:00Z", "ok");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", "/definitely/not/here/systemctl")
            .env("MW_RELOAD_TIMEOUT_MS", "200")
            .args(["--config", config.to_str().unwrap(), "reload"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(4));
        assert!(stderr(&output).contains("no systemd service manager"));
        assert!(
            !dir.path().join("objectstore.reload.request").exists(),
            "our request file must be cleaned up"
        );
    }

    #[test]
    fn reload_exits_four_when_systemctl_refuses_the_signal() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_strict_config(dir.path());
        create_mapped_org(dir.path());
        write_status(dir.path(), "boot-1", None, "2026-11-07T00:00:00Z", "ok");
        let template = status_template(dir.path(), "ok", None);
        let systemctl = fake_reload_systemctl(dir.path());
        let log = dir.path().join("systemctl.log");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_TEST_LOG", &log)
            .env("MW_TEST_BOOT", "boot-1")
            .env("MW_TEST_TEMPLATE", &template)
            .env("MW_TEST_RELOAD_EXIT", "6")
            .env("MW_RELOAD_TIMEOUT_MS", "200")
            .args(["--config", config.to_str().unwrap(), "reload"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(4));
        assert!(stderr(&output).contains("refused the signal"));
        assert!(
            !dir.path().join("objectstore.reload.request").exists(),
            "our request file must be cleaned up"
        );
    }

    #[test]
    fn reload_reports_a_successful_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_strict_config(dir.path());
        create_mapped_org(dir.path());
        write_status(dir.path(), "boot-1", None, "2026-11-07T00:00:00Z", "ok");
        let template = status_template(dir.path(), "ok", None);
        let systemctl = fake_reload_systemctl(dir.path());
        let log = dir.path().join("systemctl.log");
        let token_file = dir.path().join("token");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_TEST_LOG", &log)
            .env("MW_TEST_BOOT", "boot-1")
            .env("MW_TEST_TEMPLATE", &template)
            .env("MW_TEST_TOKEN_FILE", &token_file)
            .env("MW_RELOAD_TIMEOUT_MS", "200")
            .args(["--config", config.to_str().unwrap(), "reload"])
            .output()
            .unwrap();
        assert_success(&output);
        assert!(stdout(&output).contains("reloaded the object store tenant map"));
        assert!(!stdout(&output).contains("acme-secret"));
        assert!(!stderr(&output).contains("acme-secret"));

        let token = std::fs::read_to_string(&token_file).unwrap();
        let status = std::fs::read_to_string(dir.path().join("objectstore.reload")).unwrap();
        assert!(
            status.contains(&format!("\"token\":\"{token}\"")),
            "status must echo our token: {status}"
        );
        assert!(
            !dir.path().join("objectstore.reload.request").exists(),
            "our request file must be cleaned up"
        );
    }

    #[test]
    fn reload_times_out_when_the_server_never_answers() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_strict_config(dir.path());
        create_mapped_org(dir.path());
        write_status(dir.path(), "boot-1", None, "2026-11-07T00:00:00Z", "ok");
        // This systemctl succeeds everywhere but its `reload` writes no status.
        let systemctl = fake_tool(dir.path(), "systemctl");
        let log = dir.path().join("systemctl.log");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_TEST_LOG", &log)
            .env("MW_RELOAD_TIMEOUT_MS", "50")
            .args(["--config", config.to_str().unwrap(), "reload"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(stderr(&output).contains("timed out after 50 ms"));
        assert!(
            !dir.path().join("objectstore.reload.request").exists(),
            "our request file must be cleaned up"
        );
    }

    #[test]
    fn reload_is_superseded_by_another_token() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_strict_config(dir.path());
        create_mapped_org(dir.path());
        write_status(dir.path(), "boot-1", None, "2026-11-07T00:00:00Z", "ok");
        let template = dir.path().join("status.json");
        std::fs::write(
            &template,
            "{\"boot_id\":\"@BOOT@\",\"token\":\"someone-else\",\"trigger\":\"sighup\",\
             \"at\":\"2026-11-07T00:00:05Z\",\"outcome\":\"ok\",\"message\":null}",
        )
        .unwrap();
        let systemctl = fake_reload_systemctl(dir.path());
        let log = dir.path().join("systemctl.log");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_TEST_LOG", &log)
            .env("MW_TEST_BOOT", "boot-1")
            .env("MW_TEST_TEMPLATE", &template)
            .env("MW_RELOAD_TIMEOUT_MS", "200")
            .args(["--config", config.to_str().unwrap(), "reload"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert!(stderr(&output).contains("another reload answered first"));

        let status = std::fs::read_to_string(dir.path().join("objectstore.reload")).unwrap();
        assert!(
            status.contains("\"token\":\"someone-else\""),
            "status: {status}"
        );
    }

    #[test]
    fn reload_reports_a_rejected_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_strict_config(dir.path());
        create_mapped_org(dir.path());
        write_status(dir.path(), "boot-1", None, "2026-11-07T00:00:00Z", "ok");
        let template = status_template(
            dir.path(),
            "rejected",
            Some("bucket mw-acme is unreachable"),
        );
        let systemctl = fake_reload_systemctl(dir.path());
        let log = dir.path().join("systemctl.log");

        let output = ctl(dir.path())
            .env("MW_SYSTEMCTL", &systemctl)
            .env("MW_TEST_LOG", &log)
            .env("MW_TEST_BOOT", "boot-1")
            .env("MW_TEST_TEMPLATE", &template)
            .env("MW_RELOAD_TIMEOUT_MS", "200")
            .args(["--config", config.to_str().unwrap(), "reload"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(stderr(&output).contains("bucket mw-acme is unreachable"));
        assert!(!stdout(&output).contains("acme-secret"));
        assert!(!stderr(&output).contains("acme-secret"));
    }

    #[test]
    fn tar_backup_rejects_symlinked_bookshelf_content() {
        let data = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("outside-secret");
        std::fs::write(&secret, b"do-not-archive").unwrap();

        let bookshelf = data.path().join("bookshelf");
        std::fs::create_dir_all(&bookshelf).unwrap();
        std::os::unix::fs::symlink(&secret, bookshelf.join("leaked")).unwrap();
        let archive = backups.path().join("booked.tar");

        let mut command = ctl(data.path());
        command.timeout(Duration::from_secs(30)).args([
            "backup",
            archive.to_str().unwrap(),
            "--tar",
        ]);
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(stderr(&output).contains("refusing to copy symlink"));
        assert!(!archive.exists());

        // The target must still be intact and was not archived anywhere.
        assert_eq!(std::fs::read(&secret).unwrap(), b"do-not-archive");
    }

    #[test]
    fn tar_backup_rejects_a_fifo_without_blocking() {
        let data = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let bookshelf = data.path().join("bookshelf");
        std::fs::create_dir_all(&bookshelf).unwrap();
        let fifo = bookshelf.join("pipe");
        let fifo_c = CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `fifo_c` is a valid, NUL-terminated path for the process lifetime.
        let result = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );
        let archive = backups.path().join("booked.tar");

        let mut command = ctl(data.path());
        command.timeout(Duration::from_secs(30)).args([
            "backup",
            archive.to_str().unwrap(),
            "--tar",
        ]);
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(stderr(&output).contains("not a regular file or directory"));
        assert!(!archive.exists());
    }

    /// Create live data, take a directory backup, then mutate the live
    /// installation so a failed restore would be visible.
    fn seeded_directory_backup(data: &Path, backups: &Path) -> PathBuf {
        let bookshelf = data.join("bookshelf");
        std::fs::create_dir_all(&bookshelf).expect("create bookshelf directory");
        std::fs::write(bookshelf.join("blob"), b"live-original").expect("write live blob");
        assert_success(&run(
            data,
            &[
                "user-create",
                "persisted",
                "--password",
                "persisted-password",
            ],
        ));

        let backup = backups.join("snapshot");
        let backup_arg = backup.to_str().expect("backup path is valid UTF-8");
        assert_success(&run(data, &["backup", backup_arg]));

        assert_success(&run(
            data,
            &[
                "user-create",
                "transient",
                "--password",
                "transient-password",
            ],
        ));
        std::fs::write(bookshelf.join("blob"), b"live-mutated").expect("mutate live blob");
        std::fs::write(bookshelf.join("extra"), b"live-extra").expect("write extra live blob");
        backup
    }

    fn assert_live_data_unchanged(data: &Path) {
        let listed = run(data, &["user-list"]);
        assert_success(&listed);
        let text = stdout(&listed);
        assert!(text.contains("persisted"), "stdout: {text}");
        assert!(text.contains("transient"), "stdout: {text}");

        let bookshelf = data.join("bookshelf");
        assert_eq!(
            std::fs::read(bookshelf.join("blob")).expect("read live blob"),
            b"live-mutated",
            "live blob must keep the mutated contents"
        );
        assert_eq!(
            std::fs::read(bookshelf.join("extra")).expect("read extra live blob"),
            b"live-extra",
            "live extra blob must survive"
        );
        assert!(
            !bookshelf.join("leaked").exists(),
            "restore must not create a leaked file"
        );
    }

    #[test]
    fn directory_restore_rejects_a_symlink_before_touching_live_data() {
        let data = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("outside-secret");
        std::fs::write(&secret, b"do-not-restore").unwrap();

        let backup = seeded_directory_backup(data.path(), backups.path());
        std::os::unix::fs::symlink(&secret, backup.join("bookshelf").join("leaked")).unwrap();

        let mut command = ctl(data.path());
        command.timeout(Duration::from_secs(30)).args([
            "restore",
            backup.to_str().unwrap(),
            "--yes",
        ]);
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("refusing to copy symlink"),
            "stderr: {}",
            stderr(&output)
        );

        assert_live_data_unchanged(data.path());
        assert_eq!(std::fs::read(&secret).unwrap(), b"do-not-restore");
    }

    #[test]
    fn directory_restore_rejects_a_fifo_before_touching_live_data() {
        let data = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let backup = seeded_directory_backup(data.path(), backups.path());
        let fifo = backup.join("bookshelf").join("pipe");
        let fifo_c = CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `fifo_c` is a valid, NUL-terminated path for the process lifetime.
        let result = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );

        let mut command = ctl(data.path());
        command.timeout(Duration::from_secs(30)).args([
            "restore",
            backup.to_str().unwrap(),
            "--yes",
        ]);
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("not a regular file or directory"),
            "stderr: {}",
            stderr(&output)
        );

        assert_live_data_unchanged(data.path());
    }
}

#[test]
fn migrate_from_legacy_imports_a_snapshot() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&source.path().join("microwave.db")).unwrap();
    let user = store
        .create_user(
            "legacy",
            "legacy@example.com",
            "sha1+bcrypt",
            "legacy-hash",
            "legacy-salt",
            Admin::Yes,
        )
        .unwrap();
    drop(store);

    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("migration.json");
    microwave_migrate::export(source.path(), &snapshot).unwrap();

    let target = tempfile::tempdir().unwrap();
    let refused = run(
        target.path(),
        &["migrate-from-legacy", "--input", snapshot.to_str().unwrap()],
    );
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("--yes"));
    assert!(!target.path().join("microwave.db").exists());

    let imported = run(
        target.path(),
        &[
            "migrate-from-legacy",
            "--input",
            snapshot.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_success(&imported);
    assert!(stdout(&imported).contains("Imported migration snapshot"));

    let restored = SqliteStore::open(&target.path().join("microwave.db")).unwrap();
    let restored_user = restored.find_user("legacy").unwrap().unwrap();
    assert_eq!(restored_user.id, user.id);
    assert_eq!(restored_user.password_hash, "legacy-hash");
    assert_eq!(restored_user.hash_type, "sha1+bcrypt");
    assert!(restored_user.admin);
}

fn create_client(dir: &Path, org_name: &str, client_name: &str) {
    let store = SqliteStore::open(&dir.join("microwave.db")).expect("open test database");
    let org = store
        .find_org(org_name)
        .expect("query organization")
        .expect("organization exists");
    store
        .create_client(&org.id, client_name, Validator::No, Admin::No)
        .expect("create client");
}

fn extract_private_key(output: &str) -> String {
    const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
    const END: &str = "-----END PRIVATE KEY-----";
    let start = output.find(BEGIN).expect("private key start marker");
    let end = output[start..].find(END).expect("private key end marker") + start + END.len();
    output[start..end].to_string()
}

#[test]
fn server_admin_permissions_can_be_granted_listed_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "alice", "--password", "alice-password"],
    ));
    assert_success(&run(
        dir.path(),
        &["user-create", "pivotal", "--password", "pivotal-password"],
    ));

    let empty = run(dir.path(), &["list-server-admins"]);
    assert_success(&empty);
    assert!(!stdout(&empty).contains("alice"));

    let granted = run(dir.path(), &["grant-server-admin-permissions", "alice"]);
    assert_success(&granted);
    assert!(stdout(&granted).contains("alice"));
    assert!(stdout(&granted).contains("server-admins"));

    let listed = run(dir.path(), &["list-server-admins"]);
    assert_success(&listed);
    assert!(stdout(&listed).lines().any(|line| line.trim() == "alice"));

    let shown = run(dir.path(), &["user-show", "alice"]);
    assert_success(&shown);
    assert!(stdout(&shown).contains("admin: true"));

    let removed = run(dir.path(), &["remove-server-admin-permissions", "alice"]);
    assert_success(&removed);
    assert!(stdout(&removed).contains("alice"));

    let listed = run(dir.path(), &["list-server-admins"]);
    assert_success(&listed);
    assert!(!stdout(&listed).contains("alice"));

    let removed_again = run(dir.path(), &["remove-server-admin-permissions", "alice"]);
    assert!(!removed_again.status.success());
    assert!(stderr(&removed_again).contains("not a member of server-admins"));

    assert_success(&run(
        dir.path(),
        &["grant-server-admin-permissions", "pivotal"],
    ));
    let refused = run(dir.path(), &["remove-server-admin-permissions", "pivotal"]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("cannot remove"));

    let missing = run(dir.path(), &["grant-server-admin-permissions", "nobody"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("not found"));
}

#[test]
fn client_keys_can_be_created_listed_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "bob", "--password", "bob-password"],
    ));
    assert_success(&run(
        dir.path(),
        &["org-create", "acme", "--creator", "bob"],
    ));
    create_client(dir.path(), "acme", "web");

    let created = run(
        dir.path(),
        &["add-client-key", "acme", "web", "--key-name", "deploy"],
    );
    assert_success(&created);
    let text = stdout(&created);
    assert!(text.contains("Created key deploy for client web in organization acme"));
    assert!(text.contains("not saved in the database"));
    assert!(!text.contains("BEGIN PUBLIC KEY"));
    let private_pem = extract_private_key(&text);
    parse_private_key_pem(&private_pem).unwrap();

    let store = SqliteStore::open(&dir.path().join("microwave.db")).unwrap();
    let org = store.find_org("acme").unwrap().unwrap();
    let client = store.find_client(&org.id, "web").unwrap().unwrap();
    let stored = store
        .find_actor_key(&client.id, ActorType::Client, "deploy")
        .unwrap()
        .unwrap();
    drop(store);

    let request = CanonicalRequest {
        method: "GET",
        path: "/organizations/acme/clients/web",
        body: b"",
        user_id: "web",
        timestamp: "2026-10-24T12:00:00Z",
        api_version: Some("1"),
        version: SignVersion::V1_3,
    };
    let headers = sign_request(&private_pem, &request).unwrap();
    verify_request(&stored.public_key, &headers, &request).unwrap();

    let listed = run(dir.path(), &["list-client-keys", "acme", "web"]);
    assert_success(&listed);
    let text = stdout(&listed);
    assert!(text.contains("name: deploy"));
    assert!(text.contains("expired: false"));
    assert!(!text.contains("BEGIN PUBLIC KEY"));

    let verbose = run(
        dir.path(),
        &["list-client-keys", "acme", "web", "--verbose"],
    );
    assert_success(&verbose);
    let text = stdout(&verbose);
    assert!(text.contains("name: deploy"));
    assert!(text.contains("expiration_date: infinity"));
    assert!(text.contains("BEGIN PUBLIC KEY"));

    let deleted = run(dir.path(), &["delete-client-key", "acme", "web", "deploy"]);
    assert_success(&deleted);
    assert!(stdout(&deleted).contains("Deleted key deploy"));

    let listed = run(dir.path(), &["list-client-keys", "acme", "web"]);
    assert_success(&listed);
    assert!(!stdout(&listed).contains("name: deploy"));

    let deleted_again = run(dir.path(), &["delete-client-key", "acme", "web", "deploy"]);
    assert!(!deleted_again.status.success());
    assert!(stderr(&deleted_again).contains("not found"));

    let missing_client = run(dir.path(), &["add-client-key", "acme", "ghost"]);
    assert!(!missing_client.status.success());
    assert!(stderr(&missing_client).contains("not found"));

    // Without --key-name the key name defaults to the public key fingerprint.
    let generated = run(dir.path(), &["add-client-key", "acme", "web"]);
    assert_success(&generated);
    let text = stdout(&generated);
    assert!(text.contains("Created key "));
    let generated_name = text
        .lines()
        .find_map(|line| line.strip_prefix("Created key "))
        .and_then(|line| line.split(" for client").next())
        .expect("generated key name")
        .to_string();
    assert!(generated_name.contains(':'));

    let listed = run(dir.path(), &["list-client-keys", "acme", "web"]);
    assert_success(&listed);
    assert_eq!(stdout(&listed).matches("name: ").count(), 1);
    assert!(stdout(&listed).contains(&format!("name: {generated_name}")));

    let duplicate = run(
        dir.path(),
        &[
            "add-client-key",
            "acme",
            "web",
            "--key-name",
            &generated_name,
        ],
    );
    assert!(!duplicate.status.success());
    assert!(stderr(&duplicate).contains("already exists"));
}

#[test]
fn client_keys_can_be_imported_from_a_public_key_file() {
    let dir = tempfile::tempdir().unwrap();
    let keys = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "bob", "--password", "bob-password"],
    ));
    assert_success(&run(
        dir.path(),
        &["org-create", "acme", "--creator", "bob"],
    ));
    create_client(dir.path(), "acme", "web");

    let (_, public_key) = generate_rsa_keypair().unwrap();
    let public_path = keys.path().join("web.pub");
    std::fs::write(&public_path, &public_key).unwrap();

    let created = run(
        dir.path(),
        &[
            "add-client-key",
            "acme",
            "web",
            "--key-name",
            "imported",
            "--public-key-path",
            public_path.to_str().unwrap(),
        ],
    );
    assert_success(&created);
    assert!(!stdout(&created).contains("PRIVATE KEY"));

    let verbose = run(
        dir.path(),
        &["list-client-keys", "acme", "web", "--verbose"],
    );
    assert_success(&verbose);
    assert!(stdout(&verbose).contains("name: imported"));
    assert!(stdout(&verbose).contains(public_key.trim()));
}

#[test]
fn client_key_expiration_is_listed() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "bob", "--password", "bob-password"],
    ));
    assert_success(&run(
        dir.path(),
        &["org-create", "acme", "--creator", "bob"],
    ));
    create_client(dir.path(), "acme", "web");

    assert_success(&run(
        dir.path(),
        &[
            "add-client-key",
            "acme",
            "web",
            "--key-name",
            "future",
            "--expiration-date",
            "2050-12-24T21:00:00Z",
        ],
    ));
    assert_success(&run(
        dir.path(),
        &[
            "add-client-key",
            "acme",
            "web",
            "--key-name",
            "past",
            "--expiration-date",
            "2012-12-24T21:00:00Z",
        ],
    ));

    let verbose = run(
        dir.path(),
        &["list-client-keys", "acme", "web", "--verbose"],
    );
    assert_success(&verbose);
    assert!(stdout(&verbose).contains("name: future"));
    assert!(stdout(&verbose).contains("expiration_date: 2050-12-24T21:00:00Z"));
    assert!(stdout(&verbose).contains("name: past"));

    let simple = run(dir.path(), &["list-client-keys", "acme", "web"]);
    assert_success(&simple);
    let text = stdout(&simple);
    assert!(text.contains("name: past\nexpired: true"));

    let invalid = run(
        dir.path(),
        &[
            "add-client-key",
            "acme",
            "web",
            "--key-name",
            "bad",
            "--expiration-date",
            "tomorrow",
        ],
    );
    assert!(!invalid.status.success());
    assert!(stderr(&invalid).contains("expiration-date"));
}

#[test]
fn user_keys_can_be_created_listed_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "alice", "--password", "alice-password"],
    ));

    let created = run(
        dir.path(),
        &["add-user-key", "alice", "--key-name", "laptop"],
    );
    assert_success(&created);
    let text = stdout(&created);
    assert!(text.contains("Created key laptop for user alice"));
    assert!(text.contains("BEGIN PRIVATE KEY"));

    let listed = run(dir.path(), &["list-user-keys", "alice"]);
    assert_success(&listed);
    assert!(stdout(&listed).contains("name: laptop"));
    assert!(stdout(&listed).contains("expired: false"));

    let verbose = run(dir.path(), &["list-user-keys", "alice", "--verbose"]);
    assert_success(&verbose);
    assert!(stdout(&verbose).contains("expiration_date: infinity"));
    assert!(stdout(&verbose).contains("BEGIN PUBLIC KEY"));

    let deleted = run(dir.path(), &["delete-user-key", "alice", "laptop"]);
    assert_success(&deleted);
    assert!(stdout(&deleted).contains("Deleted key laptop"));

    let listed = run(dir.path(), &["list-user-keys", "alice"]);
    assert_success(&listed);
    assert!(!stdout(&listed).contains("name: laptop"));

    let missing = run(dir.path(), &["add-user-key", "nobody"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("not found"));
}

#[test]
fn secrets_can_be_set_shown_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let secret = "s3cr3t-bookshelf-hmac";

    let set = run(
        dir.path(),
        &["set-secret", "object_store", "secret", secret],
    );
    assert_success(&set);
    assert!(!stdout(&set).contains(secret));
    assert!(stdout(&set).contains("object_store.secret"));

    let shown = run(dir.path(), &["show-secret", "object_store", "secret"]);
    assert_success(&shown);
    assert_eq!(stdout(&shown).trim(), secret);

    assert_success(&run(
        dir.path(),
        &["set-secret", "bookshelf", "access_key_id", "access-key"],
    ));
    assert_success(&run(
        dir.path(),
        &["set-secret", "bookshelf", "secret_access_key", "secret-key"],
    ));
    let shown = run(dir.path(), &["show-secret", "bookshelf", "access_key_id"]);
    assert_success(&shown);
    assert_eq!(stdout(&shown).trim(), "access-key");

    let overwritten = run(
        dir.path(),
        &["set-secret", "object_store", "secret", "rotated-value"],
    );
    assert_success(&overwritten);
    let shown = run(dir.path(), &["show-secret", "object_store", "secret"]);
    assert_success(&shown);
    assert_eq!(stdout(&shown).trim(), "rotated-value");

    let removed = run(dir.path(), &["remove-secret", "object_store", "secret"]);
    assert_success(&removed);
    assert!(stdout(&removed).contains("object_store.secret"));

    let shown = run(dir.path(), &["show-secret", "object_store", "secret"]);
    assert!(!shown.status.success());
    assert!(stderr(&shown).contains("not found"));

    let unknown = run(dir.path(), &["set-secret", "bogus", "value", "x"]);
    assert!(!unknown.status.success());
    assert!(stderr(&unknown).contains("unknown credential"));

    let unknown_name = run(dir.path(), &["set-secret", "object_store", "nope", "x"]);
    assert!(!unknown_name.status.success());
    assert!(stderr(&unknown_name).contains("unknown credential"));
}

#[test]
fn maintenance_mode_can_be_turned_on_and_off() {
    let dir = tempfile::tempdir().unwrap();

    let status = run(dir.path(), &["maintenance", "status"]);
    assert_success(&status);
    assert!(
        stdout(&status).contains("maintenance: off"),
        "maintenance status must report off"
    );
    assert!(!stdout(&status).contains("not implemented"));

    let on = run(dir.path(), &["maintenance", "on"]);
    assert_success(&on);
    assert!(stdout(&on).contains("enabled"));
    assert!(!stdout(&on).contains("not implemented"));

    let status = run(dir.path(), &["maintenance", "status"]);
    assert_success(&status);
    assert!(
        stdout(&status).contains("maintenance: on"),
        "maintenance status must report on"
    );

    let off = run(dir.path(), &["maintenance", "off"]);
    assert_success(&off);
    assert!(stdout(&off).contains("disabled"));

    let status = run(dir.path(), &["maintenance", "status"]);
    assert_success(&status);
    assert!(
        stdout(&status).contains("maintenance: off"),
        "maintenance status must report off"
    );

    let invalid = run(dir.path(), &["maintenance", "sideways"]);
    assert!(!invalid.status.success());
    assert!(stderr(&invalid).contains("invalid value"));
}

fn smtp_check_config(
    dir: &Path,
    security: &str,
    from: &str,
    reply_to: Option<&str>,
    ca_path: Option<&Path>,
) -> std::path::PathBuf {
    let config = dir.join("microwave.toml");
    let reply_to = reply_to
        .map(|value| format!("reply_to = {value:?}\n"))
        .unwrap_or_default();
    let ca_path = ca_path
        .map(|value| format!("tls_ca_path = {:?}\n", value.to_string_lossy()))
        .unwrap_or_default();
    std::fs::write(
        &config,
        format!(
            "[server]\npublic_url = \"https://localhost\"\n\n\
             [mail]\nenabled = true\nhost = \"localhost\"\nsecurity = {security:?}\n\
             auth = \"none\"\nfrom = {from:?}\n{reply_to}{ca_path}"
        ),
    )
    .expect("write SMTP config");
    config
}

#[test]
fn check_config_rejects_missing_or_invalid_smtp_ca() {
    for invalid_ca in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("private-ca.pem");
        if invalid_ca {
            std::fs::write(&ca, "not a PEM certificate").unwrap();
        }
        let config = smtp_check_config(dir.path(), "tls", "chef@example.com", None, Some(&ca));
        let output = ctl(dir.path())
            .args(["--config", config.to_str().unwrap(), "check-config"])
            .output()
            .unwrap();
        eprintln!(
            "DEBUG invalid_ca={} status={} stderr={}",
            invalid_ca,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "invalid CA was accepted");
        assert!(
            stderr(&output).contains("mail.tls_ca_path"),
            "unexpected error: {}",
            stderr(&output)
        );
    }
}

#[test]
fn check_config_rejects_malformed_mail_addresses() {
    for (from, reply_to, expected) in [
        ("not-a-mailbox", None, "mail.from"),
        (
            "chef@example.com",
            Some("also-not-a-mailbox"),
            "mail.reply_to",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = smtp_check_config(dir.path(), "none", from, reply_to, None);
        let output = ctl(dir.path())
            .args(["--config", config.to_str().unwrap(), "check-config"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "invalid mailbox was accepted");
        assert!(
            stderr(&output).contains(expected),
            "unexpected error: {}",
            stderr(&output)
        );
    }
}

#[test]
fn check_config_reports_valid_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(dir.path(), &["check-config"]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("ok: data_dir"));
    assert!(text.contains("ok: database"));
    assert!(text.contains("ok: database.pool_size 10"));
    assert!(text.contains("ok: server.bind"));
    assert!(text.contains("ok: tls disabled"));
    assert!(text.contains("ok: auth.superuser_name"));
}

#[test]
fn check_config_rejects_incomplete_external_backends() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(
        &config,
        "[server]\nbind = \"not-an-address\"\n\n[object_store]\nbackend = \"s3\"\n",
    )
    .unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.contains("server.bind"));
    assert!(text.contains("object_store.endpoint"));
}

#[test]
fn check_config_rejects_invalid_data_collector_settings() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(
        &config,
        "[data_collector]\nroot_url = \"ftp://automate.example.com/ingest\"\ntimeout = 0\n",
    )
    .unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    // `timeout = 0` is rejected while loading the config, before check-config
    // can aggregate the invalid root_url.
    let text = stderr(&output);
    assert!(text.contains("data_collector.timeout"));
}

#[test]
fn check_config_rejects_invalid_data_collector_root_url() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(
        &config,
        "[data_collector]\nroot_url = \"ftp://automate.example.com/ingest\"\ntimeout = 30000\n",
    )
    .unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("data_collector.root_url"));
}

#[test]
fn check_config_rejects_required_recipe_without_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(&config, "[required_recipe]\nenabled = true\n").unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("required_recipe.path"));
}

#[test]
fn check_config_rejects_missing_required_recipe_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(
        &config,
        format!(
            "[required_recipe]\nenabled = true\npath = {:?}\n",
            dir.path().join("missing.rb")
        ),
    )
    .unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("required_recipe.path"));
    assert!(stderr(&output).contains("cannot read file"));
}

#[cfg(unix)]
#[test]
fn check_config_rejects_group_or_world_writable_required_recipe_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("required_recipe.rb");
    std::fs::write(&recipe, "# recipe\n").unwrap();
    std::fs::set_permissions(&recipe, std::fs::Permissions::from_mode(0o666)).unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(
        &config,
        format!("[required_recipe]\nenabled = true\npath = {recipe:?}\n"),
    )
    .unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("group- or world-writable"));
}

#[test]
fn check_config_accepts_a_safe_required_recipe_file() {
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("required_recipe.rb");
    std::fs::write(&recipe, "# recipe\n").unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(
        &config,
        format!("[required_recipe]\nenabled = true\npath = {recipe:?}\n"),
    )
    .unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();
    assert_success(&output);
    assert!(stdout(&output).contains("required_recipe.path"));
}

#[test]
fn check_config_redacts_data_collector_userinfo() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(
        &config,
        "[data_collector]\nroot_url = \"https://user:supersecret@automate.example.com/ingest\"\n",
    )
    .unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("https://automate.example.com"));
    assert!(!text.contains("supersecret"));
    assert!(!text.contains("user:"));
}

#[test]
fn check_config_rejects_hostless_data_collector_urls() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(&config, "[data_collector]\nroot_url = \"http://?foo\"\n").unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("data_collector.root_url"));
}

#[test]
fn check_config_accepts_a_postgres_url_without_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let output = ctl(dir.path())
        .env("MW_DATABASE__DRIVER", "postgres")
        .env(
            "MW_DATABASE__URL",
            "postgres://microwave:secret@localhost/microwave",
        )
        .arg("check-config")
        .output()
        .unwrap();
    assert_success(&output);
    assert!(stdout(&output).contains("ok: database"));
    assert!(stdout(&output).contains("ok: database.pool_size 10"));
}

#[test]
fn ha_status_reports_a_single_node() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(dir.path(), &["ha-status"]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("mode: standalone"));
    assert!(text.contains("nodes: 1"));
    assert!(text.contains("not implemented"));
}

#[test]
fn psql_executes_against_the_configured_sqlite_database() {
    if std::process::Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping psql test: sqlite3 is not installed");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    assert_success(&run(
        dir.path(),
        &["user-create", "alice", "--password", "alice-password"],
    ));

    let output = ctl(dir.path())
        .args(["psql", "select count(*) from users;"])
        .output()
        .unwrap();
    assert_success(&output);
    assert_eq!(stdout(&output).trim(), "1");
}

#[cfg(unix)]
#[test]
fn chef_server_ctl_alias_exposes_the_new_commands() {
    let dir = tempfile::tempdir().unwrap();
    let bins = tempfile::tempdir().unwrap();
    let output = ctl_alias(dir.path(), bins.path())
        .args(["maintenance", "status"])
        .output()
        .unwrap();
    assert_success(&output);
    assert!(stdout(&output).contains("maintenance: off"));
}

#[test]
fn migrate_from_legacy_rejects_unsupported_snapshots() {
    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("future.json");
    std::fs::write(
        &snapshot,
        r#"{"format":"microwave-server-snapshot","version":99,"generated_at":"2026-10-24T00:00:00Z","source":{"kind":"local-store"},"data":{}}"#,
    )
    .unwrap();

    let target = tempfile::tempdir().unwrap();
    let imported = run(
        target.path(),
        &[
            "migrate-from-legacy",
            "--input",
            snapshot.to_str().unwrap(),
            "--yes",
        ],
    );
    assert!(!imported.status.success());
    assert!(stderr(&imported).contains("unsupported snapshot version 99"));
}

// ---------------------------------------------------------------------------
// PostgreSQL-gated CLI coverage
// ---------------------------------------------------------------------------

fn postgres_url() -> Option<String> {
    let url = std::env::var("MICROWAVE_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())?;
    Some(url)
}

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after the Unix epoch")
        .as_nanos();
    format!("{prefix}-{}-{nanos}", std::process::id())
}

fn pg_ctl(dir: &Path, url: &str) -> Command {
    let mut command = ctl(dir);
    command
        .env("MW_DATABASE__DRIVER", "postgres")
        .env("MW_DATABASE__URL", url);
    command
}

fn run_pg(dir: &Path, url: &str, args: &[&str]) -> Output {
    pg_ctl(dir, url)
        .args(args)
        .output()
        .expect("run microwave-ctl against PostgreSQL")
}

fn pg_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

/// Require a host PostgreSQL client tool when the test database is configured.
///
/// Missing tools are a hard failure so the PostgreSQL suite cannot silently
/// report success while skipping backup/restore/psql coverage. Set
/// `MICROWAVE_TEST_SKIP_PG_CLIENT_TOOLS=1` to opt out explicitly on a host
/// that only has Docker.
#[expect(
    clippy::print_stderr,
    reason = "the skip notice belongs in the captured test log"
)]
fn pg_client_tool_available(tool: &str) -> bool {
    if std::process::Command::new(tool)
        .arg("--version")
        .output()
        .is_ok()
    {
        return true;
    }
    if std::env::var("MICROWAVE_TEST_SKIP_PG_CLIENT_TOOLS").as_deref() == Ok("1") {
        eprintln!(
            "SKIP: {tool} is not installed and MICROWAVE_TEST_SKIP_PG_CLIENT_TOOLS=1 was set explicitly"
        );
        return false;
    }
    panic!(
        "{tool} is required for the PostgreSQL CLI tests; install the PostgreSQL client tools \
         or set MICROWAVE_TEST_SKIP_PG_CLIENT_TOOLS=1 to skip backup/restore/psql coverage explicitly"
    );
}

/// Create a uniquely named database from the configured test server and return
/// its URL. The configured database is used only as the administrative
/// connection; tests that import snapshots or restore dumps need an empty
/// target so global groups and ids cannot collide with other tests.
fn scratch_database(base_url: &str, prefix: &str) -> (String, String) {
    let name = unique(prefix).replace('-', "_");
    let runtime = pg_runtime();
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
    let runtime = pg_runtime();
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

#[test]
fn postgres_status_and_user_lifecycle() {
    let Some(url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let superuser = unique("pg-super");
    let username = unique("pg-user");
    // Ensure the schema exists so `status` reports a readable database; status
    // itself is read-only and does not create tables.
    pg_runtime()
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect to configured PostgreSQL");
    let status = || {
        pg_ctl(dir.path(), &url)
            .env("MW_AUTH__SUPERUSER_NAME", &superuser)
            .arg("status")
            .output()
            .unwrap()
    };

    let fresh = status();
    assert_success(&fresh);
    let text = stdout(&fresh);
    assert!(text.contains("database_driver: postgresql"));
    assert!(text.contains("database_readable: true"));
    assert!(text.contains(&format!("superuser: {superuser} (absent)")));

    let created = run_pg(
        dir.path(),
        &url,
        &[
            "user-create",
            &username,
            "--email",
            &format!("{username}@example.com"),
            "--password",
            "postgres-password",
            "--admin",
        ],
    );
    assert_success(&created);

    let listed = run_pg(dir.path(), &url, &["user-list"]);
    assert_success(&listed);
    assert!(stdout(&listed).contains(&username));

    let shown = run_pg(dir.path(), &url, &["user-show", &username]);
    assert_success(&shown);
    assert!(stdout(&shown).contains("admin: true"));

    let superuser_create = run_pg(
        dir.path(),
        &url,
        &["user-create", &superuser, "--password", "super-password"],
    );
    assert_success(&superuser_create);
    let ready = status();
    assert_success(&ready);
    assert!(stdout(&ready).contains(&format!("superuser: {superuser} (present)")));

    let deleted = run_pg(dir.path(), &url, &["user-delete", &username]);
    assert_success(&deleted);
    let missing = run_pg(dir.path(), &url, &["user-show", &username]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("not found"));
}

#[test]
fn postgres_organization_membership_and_server_admins() {
    let Some(url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let creator = unique("pg-org-creator");
    let member = unique("pg-org-member");
    let org = unique("pg-org");

    assert_success(&run_pg(
        dir.path(),
        &url,
        &["user-create", &creator, "--password", "creator-password"],
    ));
    assert_success(&run_pg(
        dir.path(),
        &url,
        &["user-create", &member, "--password", "member-password"],
    ));
    assert_success(&run_pg(
        dir.path(),
        &url,
        &[
            "org-create",
            &org,
            "--full-name",
            "PostgreSQL Org",
            "--creator",
            &creator,
        ],
    ));

    let shown = run_pg(dir.path(), &url, &["org-show", &org]);
    assert_success(&shown);
    assert!(stdout(&shown).contains("full_name: PostgreSQL Org"));
    assert!(stdout(&shown).contains(&creator));

    let added = run_pg(dir.path(), &url, &["org-user-add", &org, &member]);
    assert_success(&added);
    let shown = run_pg(dir.path(), &url, &["org-show", &org]);
    assert_success(&shown);
    assert!(stdout(&shown).contains(&member));

    let removed = run_pg(dir.path(), &url, &["org-user-remove", &org, &member]);
    assert_success(&removed);
    let shown = run_pg(dir.path(), &url, &["org-show", &org]);
    assert_success(&shown);
    assert!(!stdout(&shown).contains(&member));

    let granted = run_pg(
        dir.path(),
        &url,
        &["grant-server-admin-permissions", &member],
    );
    assert_success(&granted);
    let admins = run_pg(dir.path(), &url, &["list-server-admins"]);
    assert_success(&admins);
    assert!(stdout(&admins).lines().any(|line| line.trim() == member));
    let revoked = run_pg(
        dir.path(),
        &url,
        &["remove-server-admin-permissions", &member],
    );
    assert_success(&revoked);

    let deleted = run_pg(dir.path(), &url, &["org-delete", &org]);
    assert_success(&deleted);
    let missing = run_pg(dir.path(), &url, &["org-show", &org]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("not found"));
}

#[test]
fn postgres_keys_secrets_maintenance_and_check_config() {
    use microwave_store::IdentityRepository;

    let Some(url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let owner = unique("pg-key-owner");
    let org = unique("pg-key-org");
    let client = unique("pg-key-client");
    let secret_value = unique("pg-secret-value");

    assert_success(&run_pg(
        dir.path(),
        &url,
        &["user-create", &owner, "--password", "owner-password"],
    ));
    assert_success(&run_pg(
        dir.path(),
        &url,
        &["org-create", &org, "--creator", &owner],
    ));

    let runtime = pg_runtime();
    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect to configured PostgreSQL");
    let org_row = runtime
        .block_on(store.find_org(&org))
        .expect("find org")
        .expect("org exists");
    runtime
        .block_on(store.create_client(&org_row.id, &client, Validator::No, Admin::No))
        .expect("create client");

    pg_assert_client_key_lifecycle(dir.path(), &url, &org, &client);
    pg_assert_secret_lifecycle(dir.path(), &url, &secret_value);
    pg_assert_maintenance_lifecycle(dir.path(), &url);
    pg_assert_check_config_resolves_secrets(dir.path(), &url);
}

/// Round-trip one client key and assert the private key is returned on create
/// but not needed afterwards.
fn pg_assert_client_key_lifecycle(dir: &Path, url: &str, org: &str, client: &str) {
    let created = run_pg(
        dir,
        url,
        &["add-client-key", org, client, "--key-name", "deploy"],
    );
    assert_success(&created);
    assert!(
        stdout(&created).contains("BEGIN PRIVATE KEY"),
        "add-client-key must print the private key once"
    );
    let listed = run_pg(dir, url, &["list-client-keys", org, client]);
    assert_success(&listed);
    assert!(
        stdout(&listed).contains("name: deploy"),
        "list-client-keys must list the created key"
    );
    let deleted = run_pg(dir, url, &["delete-client-key", org, client, "deploy"]);
    assert_success(&deleted);
}

/// Set, read and remove one database secret.
fn pg_assert_secret_lifecycle(dir: &Path, url: &str, secret_value: &str) {
    let set = run_pg(
        dir,
        url,
        &["set-secret", "data_collector", "token", secret_value],
    );
    assert_success(&set);
    let shown = run_pg(dir, url, &["show-secret", "data_collector", "token"]);
    assert_success(&shown);
    assert_eq!(
        stdout(&shown).trim(),
        secret_value,
        "show-secret must return the stored value"
    );
    let removed = run_pg(dir, url, &["remove-secret", "data_collector", "token"]);
    assert_success(&removed);
}

/// Toggle maintenance mode on and off and check the reported status.
fn pg_assert_maintenance_lifecycle(dir: &Path, url: &str) {
    assert_success(&run_pg(dir, url, &["maintenance", "on"]));
    let status = run_pg(dir, url, &["maintenance", "status"]);
    assert_success(&status);
    assert!(
        stdout(&status).contains("maintenance: on"),
        "maintenance status must report on"
    );
    assert_success(&run_pg(dir, url, &["maintenance", "off"]));
    let status = run_pg(dir, url, &["maintenance", "status"]);
    assert_success(&status);
    assert!(
        stdout(&status).contains("maintenance: off"),
        "maintenance status must report off"
    );
}

/// check-config resolves object-store credentials from PostgreSQL when they are
/// absent from the config file.
fn pg_assert_check_config_resolves_secrets(dir: &Path, url: &str) {
    let access = unique("pg-access");
    let secret = unique("pg-secret");
    assert_success(&run_pg(
        dir,
        url,
        &["set-secret", "bookshelf", "access_key_id", &access],
    ));
    assert_success(&run_pg(
        dir,
        url,
        &["set-secret", "bookshelf", "secret_access_key", &secret],
    ));
    let config = dir.join("pg.toml");
    std::fs::write(
        &config,
        format!(
            "[database]\ndriver = \"postgres\"\nurl = \"{url}\"\n\n\
             [object_store]\nbackend = \"s3\"\nendpoint = \"http://minio:9000\"\n\
             bucket = \"chef-cookbooks\"\n"
        ),
    )
    .expect("write PostgreSQL config");
    let checked = ctl(dir)
        .args([
            "--config",
            config.to_str().expect("config path is valid UTF-8"),
            "check-config",
        ])
        .output()
        .expect("run check-config");
    assert_success(&checked);
    assert!(
        stdout(&checked).contains("ok: object_store s3"),
        "check-config must resolve the object store from PostgreSQL"
    );
    assert_success(&run_pg(
        dir,
        url,
        &["remove-secret", "bookshelf", "access_key_id"],
    ));
    assert_success(&run_pg(
        dir,
        url,
        &["remove-secret", "bookshelf", "secret_access_key"],
    ));
}

#[test]
fn postgres_migrate_from_legacy_imports_a_sqlite_snapshot() {
    use microwave_store::IdentityRepository;

    let Some(base_url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    let (scratch, url) = scratch_database(&base_url, "ctl-import-db");
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&source.path().join("microwave.db")).unwrap();
    let username = unique("pg-legacy");
    let user = store
        .create_user(
            &username,
            &format!("{username}@example.com"),
            "bcrypt",
            "legacy-hash",
            "legacy-salt",
            Admin::Yes,
        )
        .unwrap();
    drop(store);

    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("migration.json");
    microwave_migrate::export(source.path(), &snapshot).unwrap();

    let target = tempfile::tempdir().unwrap();
    let imported = run_pg(
        target.path(),
        &url,
        &[
            "migrate-from-legacy",
            "--input",
            snapshot.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_success(&imported);
    assert!(stdout(&imported).contains("configured PostgreSQL database"));

    let runtime = pg_runtime();
    let restored = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect to configured PostgreSQL");
    let restored_user = runtime
        .block_on(restored.find_user(&username))
        .expect("find imported user")
        .expect("imported user exists");
    assert_eq!(restored_user.id, user.id);
    assert_eq!(restored_user.password_hash, "legacy-hash");
    assert!(restored_user.admin);
    drop_scratch_database(&base_url, &scratch);
}

#[test]
fn postgres_psql_passes_queries_through() {
    let Some(url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    if !pg_client_tool_available("psql") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let output = run_pg(
        dir.path(),
        &url,
        &["psql", "-tA", "-c", "select count(*) >= 0 from users;"],
    );
    assert_success(&output);
    assert_eq!(stdout(&output).trim(), "t");
}

#[test]
fn postgres_backup_and_restore_round_trip() {
    use microwave_store::IdentityRepository;

    let Some(base_url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    if !pg_client_tool_available("pg_dump") || !pg_client_tool_available("pg_restore") {
        return;
    }

    let (scratch, url) = scratch_database(&base_url, "ctl-backup-db");
    let runtime = pg_runtime();
    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect to scratch PostgreSQL");
    let persisted = unique("pg-backup-persisted");
    runtime
        .block_on(store.create_user(
            &persisted,
            &format!("{persisted}@example.com"),
            "bcrypt",
            "hash",
            "salt",
            Admin::No,
        ))
        .expect("create persisted user");
    drop(store);

    let data = tempfile::tempdir().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let path = backups.path().join("pg-backup");
    let output = run_pg(data.path(), &url, &["backup", path.to_str().unwrap()]);
    assert_success(&output);
    assert!(path.join("microwave.dump").is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path.join("microwave.dump"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("reconnect to scratch PostgreSQL");
    let transient = unique("pg-backup-transient");
    runtime
        .block_on(store.create_user(
            &transient,
            &format!("{transient}@example.com"),
            "bcrypt",
            "hash",
            "salt",
            Admin::No,
        ))
        .expect("create transient user");
    drop(store);

    let refused = run_pg(data.path(), &url, &["restore", path.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("--yes"));
    let text = stdout(&refused);
    assert!(text.contains("Restore target:"));
    assert!(!text.contains("microwave:microwave"));

    // A refused confirmation must not have dropped the live objects.
    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect after refused restore");
    assert!(runtime
        .block_on(store.find_user(&transient))
        .expect("find transient user after refused restore")
        .is_some());
    drop(store);

    let restored = run_pg(
        data.path(),
        &url,
        &["restore", path.to_str().unwrap(), "--yes"],
    );
    assert_success(&restored);
    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect after restore");
    assert!(runtime
        .block_on(store.find_user(&persisted))
        .expect("find restored user")
        .is_some());
    assert!(runtime
        .block_on(store.find_user(&transient))
        .expect("find transient user")
        .is_none());
    drop(store);

    drop_scratch_database(&base_url, &scratch);
}

#[test]
fn postgres_reconfigure_initializes_and_reports_the_running_backend() {
    let Some(base_url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    let (scratch, url) = scratch_database(&base_url, "ctl-reconfigure-db");
    let dir = tempfile::tempdir().unwrap();

    let output = run_pg(dir.path(), &url, &["reconfigure"]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("database_driver: postgresql"));
    assert!(text.contains("database: PostgreSQL"));
    assert!(text.contains("not restarted"));
    assert!(!text.contains("microwave:microwave"));

    // A second run is idempotent and still reports the same backend.
    let output = run_pg(dir.path(), &url, &["reconfigure"]);
    assert_success(&output);
    assert!(stdout(&output).contains("database_driver: postgresql"));

    drop_scratch_database(&base_url, &scratch);
}

#[test]
fn postgres_tar_backup_and_restore_round_trip() {
    use microwave_store::IdentityRepository;

    let Some(base_url) = postgres_url() else {
        eprintln!("SKIP: MICROWAVE_TEST_POSTGRES_URL is not set");
        return;
    };
    if !pg_client_tool_available("pg_dump") || !pg_client_tool_available("pg_restore") {
        return;
    }

    let (scratch, url) = scratch_database(&base_url, "ctl-tar-db");
    let runtime = pg_runtime();
    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect to scratch PostgreSQL");
    let persisted = unique("pg-tar-persisted");
    runtime
        .block_on(store.create_user(
            &persisted,
            &format!("{persisted}@example.com"),
            "bcrypt",
            "hash",
            "salt",
            Admin::No,
        ))
        .expect("create persisted user");
    drop(store);

    let data = tempfile::tempdir().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let archive = backups.path().join("pg-backup.tar");
    let output = run_pg(
        data.path(),
        &url,
        &["backup", archive.to_str().unwrap(), "--tar"],
    );
    assert_success(&output);
    assert!(archive.is_file());

    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("reconnect to scratch PostgreSQL");
    let transient = unique("pg-tar-transient");
    runtime
        .block_on(store.create_user(
            &transient,
            &format!("{transient}@example.com"),
            "bcrypt",
            "hash",
            "salt",
            Admin::No,
        ))
        .expect("create transient user");
    drop(store);

    let refused = run_pg(data.path(), &url, &["restore", archive.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("--yes"));

    let restored = run_pg(
        data.path(),
        &url,
        &["restore", archive.to_str().unwrap(), "--yes"],
    );
    assert_success(&restored);

    let store = runtime
        .block_on(microwave_store_postgres::PostgresStore::connect(&url))
        .expect("connect after tar restore");
    assert!(runtime
        .block_on(store.find_user(&persisted))
        .expect("find restored user")
        .is_some());
    assert!(runtime
        .block_on(store.find_user(&transient))
        .expect("find transient user")
        .is_none());
    drop(store);

    drop_scratch_database(&base_url, &scratch);
}

fn write_tls_pair(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .expect("generate self-signed certificate");
    let cert_path = dir.join("tls.crt");
    let key_path = dir.join("tls.key");
    std::fs::write(&cert_path, certified.cert.pem()).expect("write TLS certificate");
    std::fs::write(&key_path, certified.signing_key.serialize_pem()).expect("write TLS key");
    (cert_path, key_path)
}

#[test]
fn check_config_accepts_a_tls_pair_without_printing_key_material() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_tls_pair(dir.path());
    let secret = std::fs::read_to_string(&key)
        .unwrap()
        .lines()
        .find(|line| !line.starts_with("-----"))
        .unwrap()
        .to_string();
    let config = dir.path().join("microwave.toml");
    std::fs::write(
        &config,
        format!("[server.tls]\ncert_path = {cert:?}\nkey_path = {key:?}\n"),
    )
    .unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();

    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("ok: tls "), "stdout: {text}");
    assert!(!text.contains(&secret));
    assert!(!text.contains("PRIVATE KEY"));
}

#[test]
fn check_config_rejects_a_missing_tls_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("tls.key");
    std::fs::write(&key, "not used").unwrap();
    let config = dir.path().join("microwave.toml");
    std::fs::write(
        &config,
        format!(
            "[server.tls]\ncert_path = {:?}\nkey_path = {:?}\n",
            dir.path().join("missing.crt"),
            key
        ),
    )
    .unwrap();

    let output = ctl(dir.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(
        text.contains("failed to read TLS certificate file"),
        "stderr: {text}"
    );
}

#[test]
fn check_config_rejects_a_mismatched_tls_pair() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let (cert, _first_key) = write_tls_pair(first.path());
    let (_second_cert, key) = write_tls_pair(second.path());
    let config = first.path().join("microwave.toml");
    std::fs::write(
        &config,
        format!("[server.tls]\ncert_path = {cert:?}\nkey_path = {key:?}\n"),
    )
    .unwrap();

    let output = ctl(first.path())
        .args(["--config", config.to_str().unwrap(), "check-config"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(stderr(&output).contains("matching pair"));
}

/// Strict tenant map that maps `acme-prod` with its own region and path style.
#[cfg(unix)]
fn write_tenant_dump_strict_config(dir: &Path) -> PathBuf {
    let config = dir.join("microwave-tenant.toml");
    std::fs::write(
        &config,
        "[object_store]\n\
         backend = \"s3\"\n\
         endpoint = \"http://127.0.0.1:3900\"\n\
         health_bucket = \"mw-health\"\n\
         require_org_bucket = true\n\n\
         [object_store.organizations.\"acme-prod\"]\n\
         bucket = \"mw-acme-prod\"\n\
         region = \"eu-west-1\"\n\
         path_style = false\n",
    )
    .expect("write tenant config");
    config
}

#[cfg(unix)]
fn set_tenant_credentials(dir: &Path, config: &Path) {
    create_superuser(dir);
    let config_arg = config.to_str().expect("tenant config path is valid UTF-8");
    for (name, value) in [
        ("acme-prod.access_key", "acme-access"),
        ("acme-prod.secret_key", "acme-secret"),
    ] {
        assert_success(&run(
            dir,
            &[
                "--config",
                config_arg,
                "set-secret",
                "object_store",
                name,
                value,
            ],
        ));
    }
}

#[cfg(unix)]
fn extract_log_archive(archive: &Path, dir: &Path) -> toml::Value {
    let status = std::process::Command::new("tar")
        .args([
            "-xzf",
            archive.to_str().expect("archive path is valid UTF-8"),
            "-C",
            dir.to_str().expect("extract directory is valid UTF-8"),
        ])
        .status()
        .expect("run tar");
    assert!(
        status.success(),
        "tar failed to extract {}",
        archive.display()
    );
    let text =
        std::fs::read_to_string(dir.join("config.toml")).expect("read extracted config.toml");
    toml::from_str(&text).expect("config.toml parses as TOML")
}

#[cfg(unix)]
#[test]
fn gather_logs_tenant_map_carries_buckets_without_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_tenant_dump_strict_config(dir.path());
    set_tenant_credentials(dir.path(), &config);

    let archive = dir.path().join("logs.tar.gz");
    assert_success(&run(
        dir.path(),
        &[
            "--config",
            config.to_str().unwrap(),
            "gather-logs",
            "--output",
            archive.to_str().unwrap(),
        ],
    ));

    let extracted = tempfile::tempdir().unwrap();
    let parsed = extract_log_archive(&archive, extracted.path());
    let raw = std::fs::read_to_string(extracted.path().join("config.toml")).unwrap();
    let org_header = "[object_store.organizations.\"acme-prod\"]";
    assert!(raw.contains(org_header), "config.toml: {raw}");
    assert!(!raw.contains("acme-access"));
    assert!(
        raw.find("require_org_bucket = true").unwrap() < raw.find(org_header).unwrap(),
        "shared scalars must precede the tenant sub-tables: {raw}"
    );
    let object_store = parsed.get("object_store").expect("object_store table");
    assert_eq!(
        object_store
            .get("require_org_bucket")
            .and_then(toml::Value::as_bool),
        Some(true)
    );
    let entry = object_store
        .get("organizations")
        .and_then(|organizations| organizations.get("acme-prod"))
        .expect("acme-prod tenant table");
    assert_eq!(
        entry.get("bucket").and_then(toml::Value::as_str),
        Some("mw-acme-prod")
    );
    assert_eq!(
        entry.get("region").and_then(toml::Value::as_str),
        Some("eu-west-1")
    );
    assert_eq!(
        entry.get("path_style").and_then(toml::Value::as_bool),
        Some(false)
    );
    assert!(entry.get("access_key").is_none());
    assert!(entry.get("secret_key").is_none());
}

#[cfg(unix)]
#[test]
fn config_backup_tenant_map_carries_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_tenant_dump_strict_config(dir.path());
    set_tenant_credentials(dir.path(), &config);

    let backup = dir.path().join("backup");
    assert_success(&run(
        dir.path(),
        &[
            "--config",
            config.to_str().unwrap(),
            "backup",
            backup.to_str().unwrap(),
            "--config-only",
            "--yes",
        ],
    ));

    let text = std::fs::read_to_string(backup.join("microwave-config.json")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let object_store = &value["object_store"];
    assert_eq!(object_store["require_org_bucket"], true);
    let entry = &object_store["organizations"]["acme-prod"];
    assert_eq!(entry["bucket"], "mw-acme-prod");
    assert_eq!(entry["access_key"], "acme-access");
    assert_eq!(entry["secret_key"], "acme-secret");
}

#[cfg(unix)]
#[test]
fn config_only_backup_without_a_tenant_map_needs_no_store() {
    let data = tempfile::tempdir().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let backup = backups.path().join("config-only");

    assert_success(&run(
        data.path(),
        &["backup", backup.to_str().unwrap(), "--config-only", "--yes"],
    ));

    assert!(!data.path().join("microwave.db").exists());
    let text = std::fs::read_to_string(backup.join("microwave-config.json")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        value["object_store"]["organizations"],
        serde_json::json!({})
    );
}

#[cfg(unix)]
#[test]
fn gather_logs_without_a_tenant_map_still_parses() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("logs.tar.gz");
    assert_success(&run(
        dir.path(),
        &["gather-logs", "--output", archive.to_str().unwrap()],
    ));

    let extracted = tempfile::tempdir().unwrap();
    let parsed = extract_log_archive(&archive, extracted.path());
    let organizations = parsed
        .get("object_store")
        .and_then(|object_store| object_store.get("organizations"));
    assert!(
        organizations.is_none_or(|organizations| organizations
            .as_table()
            .is_some_and(toml::map::Map::is_empty)),
        "a config without a tenant map must not gain an organizations table"
    );
}

#[test]
fn verify_blobs_reports_missing_mismatched_and_orphaned_blobs() {
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    create_superuser(dir.path());
    assert_success(&run(dir.path(), &["org-create", "acme"]));

    let store = SqliteStore::open(&dir.path().join("microwave.db")).unwrap();
    let org = store.find_org("acme").unwrap().expect("acme exists");
    // md5("hello")
    let checksum = "5d41402abc4b2a76b9719d911017c592";
    store
        .ensure_checksums(&org.id, &[checksum.to_string()])
        .unwrap();
    let blob_dir = dir
        .path()
        .join("bookshelf")
        .join(format!("organization-{}", org.id));
    fs::create_dir_all(&blob_dir).unwrap();
    let blob = blob_dir.join(format!("checksum-{checksum}"));

    let output = run(dir.path(), &["verify-blobs"]);
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("missing_blobs: 1"),
        "{}",
        stdout(&output)
    );

    fs::write(&blob, b"hello").unwrap();
    assert_success(&run(dir.path(), &["verify-blobs"]));

    fs::write(&blob, b"tampered").unwrap();
    assert_success(&run(dir.path(), &["verify-blobs"]));
    let output = run(dir.path(), &["verify-blobs", "--content"]);
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("checksum_mismatches: 1"),
        "{}",
        stdout(&output)
    );

    fs::write(
        blob_dir.join("checksum-00000000000000000000000000000000"),
        b"orphan",
    )
    .unwrap();
    let output = run(dir.path(), &["verify-blobs", "--orphans"]);
    assert_success(&output);
    assert!(
        stdout(&output).contains("orphaned_blobs: 1"),
        "{}",
        stdout(&output)
    );
}
