//! HTTP-route parity matrix: identical signed requests against SQLite and
//! PostgreSQL.
//!
//! Every scenario below runs twice, once against an in-memory SQLite store and
//! once against the PostgreSQL store named by `MICROWAVE_TEST_POSTGRES_URL`.
//! The recorded status, selected headers and (normalized) response body of
//! every step must match. Only genuinely volatile values are normalized:
//! generated ids, timestamps, key material, OAuth secrets/tokens, and the
//! organization id/token embedded in bookshelf URLs.
//!
//! The PostgreSQL half skips only when the variable is unset. A configured but
//! unreachable database fails loudly. Names are unique per run and PostgreSQL
//! rows created by the harness are removed afterwards.

mod support;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use microwave_api::AppState;
use microwave_config::{Config, DatabaseDriver};
use microwave_crypto::SignVersion;
use microwave_objectstore::{LocalObjectStore, ObjectStore};
use microwave_store::{
    ActorType, Admin, Confidential, Frozen, MetadataStore, RefreshToken, SqliteStore, StoreError,
};
use microwave_store_postgres::PostgresStore;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once, OnceLock};
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;

const BASE_URL: &str = "http://0.0.0.0:8000";
const HELLO_CHECKSUM: &str = "5d41402abc4b2a76b9719d911017c592";
const WORLD_CHECKSUM: &str = "7d793037a0760186574b0282f2f435e7";
const MISSING_CHECKSUM: &str = "00000000000000000000000000000000";
const ARTIFACT_ID: &str = "1111111111111111111111111111111111111111";

fn unique_run() -> String {
    format!("hp{}", &Uuid::new_v4().simple().to_string()[..10])
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    run: String,
    app: Router,
    store: Arc<dyn MetadataStore>,
    cleanup_guard: CleanupGuard,
    _object_dir: TempDir,
}

/// Panic-safe PostgreSQL cleanup.
///
/// Normal test completion calls [`Harness::cleanup`], which asserts every
/// deletion and disarms this guard. If a scenario panics first, `Drop` opens a
/// fresh runtime on a dedicated thread, reconnects to the test database and
/// removes the run's rows instead of leaving them for the next suite.
struct CleanupGuard {
    run: String,
    postgres_url: Option<String>,
    armed: AtomicBool,
}

impl CleanupGuard {
    fn new(run: String, postgres_url: Option<String>) -> Self {
        Self {
            run,
            postgres_url,
            armed: AtomicBool::new(true),
        }
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

impl Drop for CleanupGuard {
    #[expect(
        clippy::print_stderr,
        reason = "panic-path cleanup diagnostics must reach the test log; no subscriber is guaranteed"
    )]
    fn drop(&mut self) {
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        let Some(url) = self.postgres_url.clone() else {
            return;
        };
        let run = self.run.clone();
        let cleanup_run = run.clone();
        let result = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("build panic-cleanup runtime: {error}"))?;
            runtime.block_on(async move {
                let store = PostgresStore::connect_existing(&url)
                    .await
                    .map_err(|error| format!("connect for panic cleanup: {error}"))?;
                cleanup_store(&store, &cleanup_run).await
            })
        })
        .join();
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("WARNING: panic cleanup for {run} failed: {error}"),
            Err(_) => eprintln!("WARNING: panic cleanup thread for {run} panicked"),
        }
    }
}

impl Harness {
    fn sqlite(run: String) -> Self {
        let sqlite = Arc::new(SqliteStore::open_in_memory().expect("open in-memory SQLite store"));
        let pivotal = sqlite
            .create_user(
                "pivotal",
                "pivotal@example.com",
                "bcrypt",
                "h",
                "s",
                Admin::Yes,
            )
            .expect("create pivotal");
        sqlite
            .add_actor_key(&pivotal.id, ActorType::User, "default", support::PUBLIC_KEY)
            .expect("add pivotal key");

        let mut config = base_config(DatabaseDriver::Sqlite);
        config.object_store.secret = Some("http-parity-secret".into());
        let object_dir = tempfile::tempdir().expect("create object-store temp dir");
        let object_store = object_store(&object_dir, &config);
        let state = AppState::from_sqlite(Arc::clone(&sqlite), Arc::new(config), object_store)
            .expect("build SQLite app state");
        let store: Arc<dyn MetadataStore> = sqlite;

        let cleanup_guard = CleanupGuard::new(run.clone(), None);
        Self {
            run,
            app: microwave_api::router(state),
            store,
            cleanup_guard,
            _object_dir: object_dir,
        }
    }

    async fn postgres(run: String) -> Option<Self> {
        let url = test_postgres_url()?;
        ensure_postgres_schema(&url);
        let postgres = PostgresStore::connect_existing(&url)
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "MICROWAVE_TEST_POSTGRES_URL is set but connecting to the migrated \
                     test database failed: {error}"
                )
            });

        let store: Arc<dyn MetadataStore> = Arc::new(postgres.clone());
        let pivotal = prepare_pivotal(store.as_ref()).await;
        let keys = store
            .find_actor_keys(&pivotal.id, ActorType::User)
            .await
            .expect("list pivotal keys");
        if !keys
            .iter()
            .any(|key| key.public_key.trim() == support::PUBLIC_KEY.trim())
        {
            let name = format!("parity-{run}");
            store
                .add_actor_key(&pivotal.id, ActorType::User, &name, support::PUBLIC_KEY)
                .await
                .expect("add pivotal parity key");
        }

        let mut config = base_config(DatabaseDriver::Postgres);
        config.object_store.secret = Some("http-parity-secret".into());
        let object_dir = tempfile::tempdir().expect("create object-store temp dir");
        let object_store = object_store(&object_dir, &config);
        let state = AppState::new(Arc::clone(&store), Arc::new(config), object_store)
            .expect("build PostgreSQL app state");

        let cleanup_guard = CleanupGuard::new(run.clone(), Some(url));
        Some(Self {
            run,
            app: microwave_api::router(state),
            store,
            cleanup_guard,
            _object_dir: object_dir,
        })
    }

    fn name(&self, suffix: &str) -> String {
        format!("{}_{suffix}", self.run)
    }

    fn org(&self) -> String {
        self.name("acme")
    }

    async fn send(&self, label: &str, method: &str, path: &str, body: &[u8], user: &str) -> Step {
        self.send_api(label, method, path, body, user, "2").await
    }

    async fn send_api(
        &self,
        label: &str,
        method: &str,
        path: &str,
        body: &[u8],
        user: &str,
        api_version: &str,
    ) -> Step {
        let response = self
            .app
            .clone()
            .oneshot(support::signed_request_with_api_version(
                method,
                path,
                body,
                SignVersion::V1_3,
                user,
                api_version,
            ))
            .await
            .expect("router handles signed request");
        Step::from_response(label, response).await
    }

    async fn send_signed_path(
        &self,
        label: &str,
        method: &str,
        path: &str,
        signed_path: &str,
        body: &[u8],
        user: &str,
    ) -> Step {
        let response = self
            .app
            .clone()
            .oneshot(support::signed_request_with_signed_path(
                method,
                path,
                signed_path,
                body,
                SignVersion::V1_3,
                user,
            ))
            .await
            .expect("router handles signed validation request");
        Step::from_response(label, response).await
    }

    /// Sign the body of another request while sending an empty validation
    /// body. This must fail signature verification.
    async fn send_signed_path_with_mismatched_body(
        &self,
        label: &str,
        method: &str,
        path: &str,
        signed_path: &str,
        signed_body: &[u8],
        user: &str,
    ) -> Step {
        let response = self
            .app
            .clone()
            .oneshot(support::signed_request_with_signed_path_and_body(
                method,
                path,
                signed_path,
                signed_body,
                b"",
                SignVersion::V1_3,
                user,
            ))
            .await
            .expect("router handles mismatched signed validation request");
        Step::from_response(label, response).await
    }

    async fn send_anon(
        &self,
        label: &str,
        method: &str,
        path: &str,
        body: &[u8],
        content_type: &str,
        headers: &[(&str, String)],
    ) -> Step {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, content_type);
        for (name, value) in headers {
            builder = builder.header(*name, value);
        }
        let response = self
            .app
            .clone()
            .oneshot(
                builder
                    .body(Body::from(body.to_vec()))
                    .expect("build anonymous test request"),
            )
            .await
            .expect("router handles anonymous request");
        Step::from_response(label, response).await
    }

    /// Unsigned bookshelf transfer (blob upload or download).
    async fn transfer(&self, label: &str, method: &str, path: &str, body: &[u8]) -> Step {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::from(body.to_vec()))
                    .expect("build bookshelf test request"),
            )
            .await
            .expect("router handles bookshelf request");
        Step::from_response(label, response).await
    }

    async fn cleanup(&self) {
        cleanup_store(self.store.as_ref(), &self.run)
            .await
            .unwrap_or_else(|error| panic!("cleanup for {} failed: {error}", self.run));
        self.cleanup_guard.disarm();
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one linear cleanup pass over every collection whose order must stay visible"
)]
async fn cleanup_store(store: &dyn MetadataStore, run: &str) -> Result<(), String> {
    let orgs = store
        .list_orgs()
        .await
        .map_err(|error| format!("list organizations: {error}"))?;
    for org in orgs.into_iter().filter(|org| org.name.starts_with(run)) {
        // Fetch the client keys before the org cascades. PostgreSQL
        // `delete_org` now removes them too, while SQLite still relies on
        // this explicit pass.
        let clients = store
            .list_clients(&org.id)
            .await
            .map_err(|error| format!("list clients for {}: {error}", org.name))?;
        let mut keys = Vec::new();
        for client in clients {
            for key in store
                .find_actor_keys(&client.id, ActorType::Client)
                .await
                .map_err(|error| format!("list keys for client {}: {error}", client.name))?
            {
                keys.push((client.id.clone(), key.key_name));
            }
        }
        store
            .delete_org(&org.id)
            .await
            .map_err(|error| format!("delete organization {}: {error}", org.name))?;
        for (actor_id, key_name) in keys {
            match store
                .delete_actor_key(&actor_id, ActorType::Client, &key_name)
                .await
            {
                Ok(()) | Err(StoreError::NotFound(_)) => {}
                Err(error) => {
                    return Err(format!(
                        "delete client key {key_name} for {actor_id}: {error}"
                    ))
                }
            }
            let remaining = store
                .find_actor_keys(&actor_id, ActorType::Client)
                .await
                .map_err(|error| format!("verify client keys for {actor_id}: {error}"))?;
            if !remaining.is_empty() {
                return Err(format!(
                    "client {actor_id} still has {} keys after cleanup",
                    remaining.len()
                ));
            }
        }
    }

    let users = store
        .list_users()
        .await
        .map_err(|error| format!("list users: {error}"))?;
    for user in users
        .into_iter()
        .filter(|user| user.username.starts_with(run))
    {
        store
            .delete_user(&user.username)
            .await
            .map_err(|error| format!("delete user {}: {error}", user.username))?;
    }

    let applications = store
        .list_oauth_applications()
        .await
        .map_err(|error| format!("list oauth applications: {error}"))?;
    for application in applications
        .into_iter()
        .filter(|application| application.name.starts_with(run))
    {
        store
            .delete_oauth_application(application.id)
            .await
            .map_err(|error| format!("delete oauth application {}: {error}", application.id))?;
    }

    if let Some(pivotal) = store
        .find_user("pivotal")
        .await
        .map_err(|error| format!("find pivotal: {error}"))?
    {
        match store
            .delete_actor_key(&pivotal.id, ActorType::User, &format!("parity-{run}"))
            .await
        {
            Ok(()) | Err(StoreError::NotFound(_)) => {}
            Err(error) => return Err(format!("delete pivotal parity key: {error}")),
        }
    }

    // Org creation bootstraps `<org>_read_access_group` as a global group and
    // grants it ACL rows. Production `delete_org` removes that group, but an
    // organization deleted through the API before this cleanup pass is not in
    // `list_orgs` any more, so sweep every run-named global group directly.
    let global_groups = store
        .list_global_groups()
        .await
        .map_err(|error| format!("list global groups: {error}"))?;
    for group in global_groups
        .iter()
        .filter(|group| group.name.starts_with(run))
    {
        store
            .delete_global_group(&group.name)
            .await
            .map_err(|error| format!("delete global group {}: {error}", group.name))?;
    }

    // Postcondition: nothing scoped to this run may survive. Every collection
    // is re-read rather than trusted from the deletion pass.
    let remaining_orgs = store
        .list_orgs()
        .await
        .map_err(|error| format!("verify organizations: {error}"))?
        .into_iter()
        .filter(|org| org.name.starts_with(run))
        .count();
    let remaining_users = store
        .list_users()
        .await
        .map_err(|error| format!("verify users: {error}"))?
        .into_iter()
        .filter(|user| user.username.starts_with(run))
        .count();
    let remaining_apps = store
        .list_oauth_applications()
        .await
        .map_err(|error| format!("verify oauth applications: {error}"))?
        .into_iter()
        .filter(|application| application.name.starts_with(run))
        .count();
    let remaining_groups = store
        .list_global_groups()
        .await
        .map_err(|error| format!("verify global groups: {error}"))?
        .into_iter()
        .filter(|group| group.name.starts_with(run))
        .count();
    if remaining_orgs > 0 || remaining_users > 0 || remaining_apps > 0 || remaining_groups > 0 {
        return Err(format!(
            "cleanup postcondition failed for {run}: \
             orgs={remaining_orgs}, users={remaining_users}, \
             oauth_apps={remaining_apps}, global_groups={remaining_groups}"
        ));
    }

    Ok(())
}

fn base_config(driver: DatabaseDriver) -> Config {
    let mut config = Config::default();
    support::disable_keygen(&mut config);
    config.database.driver = driver;
    config
}

fn object_store(object_dir: &TempDir, config: &Config) -> Arc<dyn ObjectStore + Send + Sync> {
    let secret = config
        .object_store
        .secret
        .clone()
        .expect("object-store secret configured");
    Arc::new(LocalObjectStore::new(
        object_dir.path().join("bookshelf"),
        &secret,
        BASE_URL,
    ))
}

#[expect(
    clippy::print_stderr,
    reason = "the skip notice is the visible test result when no PostgreSQL URL is configured"
)]
fn test_postgres_url() -> Option<String> {
    static WARN: Once = Once::new();
    let required = std::env::var("MICROWAVE_REQUIRE_POSTGRES")
        .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    let Some(value) = std::env::var_os("MICROWAVE_TEST_POSTGRES_URL") else {
        assert!(
            !required,
            "MICROWAVE_REQUIRE_POSTGRES is set but MICROWAVE_TEST_POSTGRES_URL is \
             missing; provide a PostgreSQL URL or unset the requirement"
        );
        WARN.call_once(|| {
            eprintln!(
                "SKIP: MICROWAVE_TEST_POSTGRES_URL is not set; the SQLite half of \
                 the HTTP parity matrix still runs. Use scripts/run-postgres-tests.sh \
                 for PostgreSQL parity."
            );
        });
        return None;
    };
    let url = value
        .into_string()
        .expect("MICROWAVE_TEST_POSTGRES_URL must be valid UTF-8");
    assert!(
        !url.trim().is_empty(),
        "MICROWAVE_TEST_POSTGRES_URL is set but empty; unset it to skip PostgreSQL \
         or provide a connection URL"
    );
    Some(url)
}

/// Apply the embedded schema exactly once per test binary.
///
/// Each `#[tokio::test]` owns its runtime, so a shared pool cannot be reused
/// across tests. A process-wide `OnceLock` keeps migration DDL from running
/// concurrently with another test's DML, which can deadlock on PostgreSQL.
fn ensure_postgres_schema(url: &str) {
    static MIGRATED: OnceLock<Result<(), String>> = OnceLock::new();
    let result = MIGRATED.get_or_init(|| {
        let url = url.to_string();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("build migration runtime: {error}"))?;
            runtime.block_on(async move {
                PostgresStore::connect(&url)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
        })
        .join()
        .unwrap_or_else(|_| Err("PostgreSQL migration thread panicked".to_string()))
    });
    if let Err(error) = result {
        panic!(
            "MICROWAVE_TEST_POSTGRES_URL is set but connecting or migrating the \
             test database failed: {error}"
        );
    }
}

async fn prepare_pivotal(store: &dyn MetadataStore) -> microwave_store::User {
    match store.find_user("pivotal").await.expect("find superuser") {
        Some(user) => user,
        None => match store
            .create_user(
                "pivotal",
                "pivotal@example.com",
                "bcrypt",
                "h",
                "s",
                Admin::Yes,
            )
            .await
        {
            Ok(user) => user,
            Err(_) => store
                .find_user("pivotal")
                .await
                .expect("find superuser after race")
                .expect("superuser created concurrently"),
        },
    }
}

// ---------------------------------------------------------------------------
// Recorded responses
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum RecordedBody {
    Json(Value),
    Text(String),
    Empty,
}

#[derive(Debug, Clone)]
struct Step {
    label: String,
    status: StatusCode,
    location: Option<String>,
    content_type: Option<String>,
    body: RecordedBody,
}

impl Step {
    async fn from_response(label: &str, response: axum::response::Response) -> Self {
        let status = response.status();
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read response body");
        let body = if bytes.is_empty() {
            RecordedBody::Empty
        } else {
            match serde_json::from_slice(&bytes) {
                Ok(value) => RecordedBody::Json(value),
                Err(_) => RecordedBody::Text(String::from_utf8_lossy(&bytes).into_owned()),
            }
        };
        Self {
            label: label.to_string(),
            status,
            location,
            content_type,
            body,
        }
    }

    fn expect_status(self, expected: StatusCode) -> Self {
        assert_eq!(
            self.status, expected,
            "step '{}' returned {}: {:?}",
            self.label, self.status, self.body
        );
        self
    }

    fn expect_ok(self) -> Self {
        assert!(
            self.status.is_success(),
            "step '{}' returned {}: {:?}",
            self.label,
            self.status,
            self.body
        );
        self
    }

    fn json(&self) -> &Value {
        match &self.body {
            RecordedBody::Json(value) => value,
            other => panic!("step '{}' is not JSON: {other:?}", self.label),
        }
    }

    fn map_json(self, map: impl FnOnce(&Value) -> Value) -> Self {
        let body = match &self.body {
            RecordedBody::Json(value) => RecordedBody::Json(map(value)),
            other => panic!("step '{}' is not JSON: {other:?}", self.label),
        };
        Self { body, ..self }
    }

    fn map_text(self, map: impl FnOnce(&str) -> Value) -> Self {
        let body = match &self.body {
            RecordedBody::Text(text) => RecordedBody::Json(map(text)),
            other => panic!("step '{}' is not text: {other:?}", self.label),
        };
        Self { body, ..self }
    }

    fn normalized(&self) -> Value {
        let body = match &self.body {
            RecordedBody::Json(value) => normalize_value(value, None),
            // Text and empty bodies stay visibly distinct from JSON strings
            // and JSON null so body-shape regressions cannot hide.
            RecordedBody::Text(text) => json!({ "text": normalize_string(text) }),
            RecordedBody::Empty => json!({ "empty": true }),
        };
        json!({
            "status": self.status.as_u16(),
            "location": self.location.as_deref().map(normalize_string),
            "content_type": self.content_type,
            "body": body,
        })
    }
}

fn compare_transcripts(test: &str, sqlite: &[Step], postgres: &[Step]) {
    assert!(
        !sqlite.is_empty(),
        "{test}: SQLite half produced no observations"
    );
    assert_eq!(
        sqlite.len(),
        postgres.len(),
        "{test}: different number of observed HTTP steps"
    );
    for (left, right) in sqlite.iter().zip(postgres) {
        assert_eq!(
            left.label, right.label,
            "{test}: step ordering differs at '{}' vs '{}'",
            left.label, right.label
        );
        let normalized_left = left.normalized();
        let normalized_right = right.normalized();
        assert_eq!(
            normalized_left,
            normalized_right,
            "{test}: HTTP parity mismatch for step '{}'\nSQLite: {}\nPostgreSQL: {}",
            right.label,
            serde_json::to_string_pretty(&normalized_left).expect("format SQLite transcript"),
            serde_json::to_string_pretty(&normalized_right).expect("format PostgreSQL transcript")
        );
    }
}

fn normalize_value(value: &Value, key: Option<&str>) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            let mut id_keys = 0usize;
            for (name, value) in map {
                let normalized_name = if is_hex_id(name) {
                    id_keys += 1;
                    format!("<id:{id_keys}>")
                } else {
                    name.clone()
                };
                out.insert(normalized_name, normalize_value(value, Some(name)));
            }
            Value::Object(out)
        }
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| normalize_value(value, None))
                .collect(),
        ),
        Value::String(text) => Value::String(normalize_scalar(text, key)),
        Value::Number(_) if key == Some("id") => Value::String("<id>".into()),
        Value::Number(_) if matches!(key, Some("create_time" | "created_at" | "updated_at")) => {
            Value::String("<timestamp>".into())
        }
        other => other.clone(),
    }
}

fn normalize_scalar(text: &str, key: Option<&str>) -> String {
    match key {
        Some("private_key") if text.contains("BEGIN") => "<private_key>".into(),
        Some("public_key") if text.contains("BEGIN") => "<public_key>".into(),
        Some("secret") => "<secret>".into(),
        Some("uid") => "<uid>".into(),
        Some("access_token" | "refresh_token") => "<token>".into(),
        Some("create_time" | "created_at" | "updated_at") => "<timestamp>".into(),
        Some("sandbox_id" | "guid") => "<id>".into(),
        Some("id") if is_hex_id(text) => "<id>".into(),
        _ => normalize_string(text),
    }
}

fn normalize_string(text: &str) -> String {
    if text.contains("BEGIN PRIVATE KEY") {
        return "<private_key>".into();
    }
    let mut text = replace_path_id(text, "/bookshelf/organizations/");
    text = replace_path_id(&text, "/sandboxes/");
    text = replace_path_id(&text, "/association_requests/");
    text = replace_path_id(&text, "/groups/");
    text = replace_path_id(&text, "sandbox ");
    text = normalize_numeric_ids(&text);
    for name in [
        "token",
        "exp",
        "X-Amz-Signature",
        "X-Amz-Date",
        "X-Amz-Credential",
        "X-Amz-Security-Token",
    ] {
        text = replace_query_value(&text, name);
    }
    text
}

fn replace_path_id(text: &str, marker: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(index) = rest.find(marker) {
        let end = index + marker.len();
        out.push_str(&rest[..end]);
        let after = &rest[end..];
        let length = after.bytes().take_while(u8::is_ascii_hexdigit).count();
        if length == 32 {
            out.push_str("<id>");
            rest = &after[length..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn replace_query_value(text: &str, name: &str) -> String {
    let needle = format!("{name}=");
    let mut out = String::new();
    let mut rest = text;
    while let Some(index) = rest.find(&needle) {
        let end = index + needle.len();
        out.push_str(&rest[..end]);
        out.push_str("<value>");
        let after = &rest[end..];
        let length = after
            .bytes()
            .take_while(|byte| *byte != b'&' && *byte != b'#' && *byte != b',')
            .count();
        rest = &after[length..];
    }
    out.push_str(rest);
    out
}

/// Error messages embed numeric OAuth application ids (for example
/// `oauth application 6`); the concrete id is allocated by the backend.
fn normalize_numeric_ids(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(index) = rest.find("oauth application ") {
        let end = index + "oauth application ".len();
        out.push_str(&rest[..end]);
        let after = &rest[end..];
        let length = after.bytes().take_while(u8::is_ascii_digit).count();
        if length > 0 {
            out.push_str("<id>");
            rest = &after[length..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn is_hex_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Parse Prometheus text into metric-name/value pairs, masking only the
/// counter/gauge values. Metric names and label sets stay comparable.
///
/// The pool gauges are skipped: only the PostgreSQL backend has a pool, so the
/// backends legitimately differ here. Their shape is pinned by the unit tests in
/// `lib.rs`; [`scenario_ops`] asserts whether they appear at all.
fn prometheus_metrics(text: &str) -> Value {
    let mut metrics = Map::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, _value)) = line.rsplit_once(' ') else {
            continue;
        };
        if name.starts_with("microwave_server_db_pool_") {
            continue;
        }
        metrics.insert(name.to_string(), json!("<number>"));
    }
    Value::Object(metrics)
}

// ---------------------------------------------------------------------------
// Shared request helpers
// ---------------------------------------------------------------------------

async fn create_org(h: &Harness, org: &str) -> Step {
    let body = json!({ "name": org, "full_name": format!("Parity {org}") });
    let step = h
        .send(
            "create organization",
            "POST",
            "/organizations",
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["name"],
        org,
        "created organization does not echo its name"
    );
    assert_eq!(
        step.json()["clientname"],
        format!("{org}-validator"),
        "organization creation does not provision the validator client"
    );
    step
}

async fn create_user(h: &Harness, username: &str) -> Step {
    let body = json!({
        "username": username,
        "email": format!("{username}@example.test"),
        "display_name": username,
        "first_name": "Parity",
        "last_name": "User",
        "password": "secret",
        "public_key": support::PUBLIC_KEY,
    });
    let step = h
        .send(
            "create user",
            "POST",
            "/users",
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["uri"],
        format!("{BASE_URL}/users/{username}"),
        "created user URI"
    );
    step
}

async fn add_user_to_org(h: &Harness, org: &str, username: &str) -> Step {
    let body = json!({ "username": username });
    h.send(
        "add organization member",
        "POST",
        &format!("/organizations/{org}/users"),
        &serde_json::to_vec(&body).expect("serialize test request body"),
        "pivotal",
    )
    .await
    .expect_status(StatusCode::CREATED)
}

async fn create_node(h: &Harness, org: &str, name: &str, environment: &str) -> Step {
    let body = json!({
        "name": name,
        "chef_environment": environment,
        "run_list": ["recipe[apache]"],
        "normal": { "role": "web", "platform": "ubuntu" },
        "automatic": { "os": "linux" },
    });
    let step = h
        .send(
            "create node",
            "POST",
            &format!("/organizations/{org}/nodes"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["uri"],
        format!("{BASE_URL}/organizations/{org}/nodes/{name}"),
        "created node URI"
    );
    step
}

async fn put_cookbook(h: &Harness, org: &str, name: &str, version: &str, manifest: Value) -> Step {
    h.send_api(
        "put cookbook",
        "PUT",
        &format!("/organizations/{org}/cookbooks/{name}/{version}"),
        &serde_json::to_vec(&manifest).expect("serialize cookbook manifest"),
        "pivotal",
        "2",
    )
    .await
}

fn cookbook_manifest(name: &str, version: &str, dependencies: &Value, files: &Value) -> Value {
    json!({
        "name": format!("{name}-{version}"),
        "cookbook_name": name,
        "version": version,
        "json_class": "Chef::CookbookVersion",
        "chef_type": "cookbook_version",
        "frozen?": false,
        "metadata": {
            "name": name,
            "version": version,
            "description": "HTTP parity cookbook",
            "dependencies": dependencies,
        },
        "all_files": files,
    })
}

// ---------------------------------------------------------------------------
// Scenario: users, organizations, clients and keys
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "one ordered HTTP transcript; the recorded step order is what the parity check compares"
)]
async fn scenario_identity(h: &Harness) -> Vec<Step> {
    let org = h.org();
    let alice = h.name("alice");
    let alice_renamed = h.name("alice2");
    let mut steps = Vec::new();

    let step = create_user(h, &alice).await;
    assert_eq!(
        step.json()["chef_key"]["public_key"]
            .as_str()
            .expect("created user public key is a string")
            .trim(),
        support::PUBLIC_KEY.trim(),
        "created user does not carry the submitted public key"
    );
    steps.push(step);

    // The filtered user list only contains this run's user.
    let step = h
        .send(
            "list filtered users",
            "GET",
            &format!("/users?email={alice}@example.test"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({ alice.clone(): format!("{BASE_URL}/users/{alice}") }),
        "filtered user list does not contain exactly this run's user"
    );
    steps.push(step);

    let step = h
        .send(
            "read user",
            "GET",
            &format!("/users/{alice}"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["username"],
        alice,
        "read user does not return the created username"
    );
    assert_eq!(
        step.json()["first_name"],
        "Parity",
        "read user does not return the created first name"
    );
    steps.push(step);

    let body = json!({
        "username": alice_renamed,
        "email": format!("{alice}@example.test"),
        "display_name": "Alice Renamed",
        "first_name": "Alice",
        "last_name": "Liddell",
    });
    let step = h
        .send(
            "rename user",
            "PUT",
            &format!("/users/{alice}"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.location.as_deref(),
        Some(format!("{BASE_URL}/users/{alice_renamed}").as_str()),
        "rename does not return a Location header for the new name"
    );
    assert_eq!(
        step.json()["uri"],
        format!("{BASE_URL}/users/{alice_renamed}"),
        "rename does not return the new user URI"
    );
    steps.push(step);

    let step = h
        .send(
            "read renamed-away user",
            "GET",
            &format!("/users/{alice}"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    let step = h
        .send(
            "read renamed user",
            "GET",
            &format!("/users/{alice_renamed}"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["username"],
        alice_renamed,
        "renamed user is still readable under the old username"
    );
    assert_eq!(
        step.json()["display_name"],
        "Alice Renamed",
        "rename did not persist the display name"
    );
    steps.push(step);

    let body = json!({
        "name": "alt",
        "public_key": support::PUBLIC_KEY,
        "expiration_date": "infinity",
    });
    let step = h
        .send(
            "create user key",
            "POST",
            &format!("/users/{alice_renamed}/keys"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.location.as_deref(),
        Some(format!("{BASE_URL}/users/{alice_renamed}/keys/alt").as_str()),
        "key creation does not return the new key location"
    );
    assert_eq!(
        step.json(),
        &json!({ "uri": format!("{BASE_URL}/users/{alice_renamed}/keys/alt") }),
        "key creation does not return the new key URI"
    );
    steps.push(step);

    let step = h
        .send(
            "read user key",
            "GET",
            &format!("/users/{alice_renamed}/keys/alt"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        "alt",
        "read key does not return the key name"
    );
    assert_eq!(
        step.json()["public_key"]
            .as_str()
            .expect("stored public key is a string")
            .trim(),
        support::PUBLIC_KEY.trim(),
        "read key does not return the submitted public key"
    );
    steps.push(step);

    let step = h
        .send(
            "list user keys",
            "GET",
            &format!("/users/{alice_renamed}/keys"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    let mut names: Vec<&str> = step
        .json()
        .as_array()
        .expect("key list is an array")
        .iter()
        .map(|key| key["name"].as_str().expect("key name is a string"))
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["alt", "default"],
        "key list does not contain both configured keys"
    );
    steps.push(step);

    let step = h
        .send(
            "rename user key",
            "PUT",
            &format!("/users/{alice_renamed}/keys/alt"),
            br#"{"name":"renamed","expiration_date":"2050-12-24T21:00:00Z"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.location.as_deref(),
        Some(format!("{BASE_URL}/users/{alice_renamed}/keys/renamed").as_str()),
        "key rename does not return the renamed key location"
    );
    assert_eq!(
        step.json(),
        &json!({ "name": "renamed", "expiration_date": "2050-12-24T21:00:00Z" }),
        "key rename response"
    );
    steps.push(step);

    let step = h
        .send(
            "update user key expiration",
            "PUT",
            &format!("/users/{alice_renamed}/keys/renamed"),
            br#"{"expiration_date":"infinity"}"#,
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({ "expiration_date": "infinity" }),
        "key expiration update response"
    );
    steps.push(step);

    let step = h
        .send(
            "delete user key",
            "DELETE",
            &format!("/users/{alice_renamed}/keys/renamed"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        "renamed",
        "key delete does not return the deleted key name"
    );
    steps.push(step);

    let alice_id = h
        .store
        .find_user(&alice_renamed)
        .await
        .expect("find user before delete")
        .expect("user exists")
        .id;
    assert_eq!(
        h.store
            .find_actor_keys(&alice_id, ActorType::User)
            .await
            .expect("list user keys before delete")
            .len(),
        1,
        "user had more than the one remaining key before delete"
    );

    let step = h
        .send(
            "delete user",
            "DELETE",
            &format!("/users/{alice_renamed}"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({}),
        "user delete does not return an empty object"
    );
    assert!(
        h.store
            .find_actor_keys(&alice_id, ActorType::User)
            .await
            .expect("list user keys after delete")
            .is_empty(),
        "deleted user still has actor keys"
    );
    steps.push(step);

    let step = h
        .send(
            "read deleted user",
            "GET",
            &format!("/users/{alice_renamed}"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    // Organization CRUD and the provisioned validator client.
    steps.push(create_org(h, &org).await);

    let step = h
        .send(
            "read organization",
            "GET",
            &format!("/organizations/{org}"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        org,
        "read organization does not return its name"
    );
    assert_eq!(
        step.json()["full_name"],
        format!("Parity {org}"),
        "read organization does not return its full name"
    );
    steps.push(step);

    let body = json!({ "name": org, "full_name": "Parity Organization Updated" });
    let step = h
        .send(
            "update organization",
            "PUT",
            &format!("/organizations/{org}"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &body,
        "organization update response does not echo the submitted document"
    );
    steps.push(step);

    let body = json!({
        "name": "web1",
        "validator": false,
        "public_key": support::PUBLIC_KEY,
    });
    let step = h
        .send(
            "create client",
            "POST",
            &format!("/organizations/{org}/clients"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["uri"],
        format!("{BASE_URL}/organizations/{org}/clients/web1"),
        "created client URI"
    );
    assert_eq!(
        step.json()["chef_key"]["public_key"]
            .as_str()
            .expect("created client public key is a string")
            .trim(),
        support::PUBLIC_KEY.trim(),
        "created client does not carry the submitted public key"
    );
    steps.push(step);

    let step = h
        .send(
            "list clients",
            "GET",
            &format!("/organizations/{org}/clients"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    let clients = step.json().as_object().expect("client list is an object");
    assert!(
        clients.contains_key("web1"),
        "client list is missing the created client: {clients:?}"
    );
    assert!(
        clients.contains_key(&format!("{org}-validator")),
        "client list is missing the provisioned validator: {clients:?}"
    );
    steps.push(step);

    let step = h
        .send(
            "read client",
            "GET",
            &format!("/organizations/{org}/clients/web1"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        "web1",
        "read client does not return its name"
    );
    assert_eq!(
        step.json()["orgname"],
        org,
        "read client does not return its organization"
    );
    steps.push(step);

    let body = json!({
        "name": "alt",
        "public_key": support::PUBLIC_KEY,
        "expiration_date": "infinity",
    });
    let step = h
        .send(
            "create client key",
            "POST",
            &format!("/organizations/{org}/clients/web1/keys"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.location.as_deref(),
        Some(format!("{BASE_URL}/organizations/{org}/clients/web1/keys/alt").as_str()),
        "client key creation does not return the new key location"
    );
    steps.push(step);

    let step = h
        .send(
            "list client keys",
            "GET",
            &format!("/organizations/{org}/clients/web1/keys"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()
            .as_array()
            .expect("client key list is an array")
            .len(),
        2,
        "client key list does not contain the default and added key"
    );
    steps.push(step);

    let step = h
        .send(
            "delete client key",
            "DELETE",
            &format!("/organizations/{org}/clients/web1/keys/alt"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        "alt",
        "client key delete does not return the deleted key name"
    );
    steps.push(step);

    let step = h
        .send(
            "rename client",
            "PUT",
            &format!("/organizations/{org}/clients/web1"),
            br#"{"name":"web2","validator":false}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["name"],
        "web2",
        "client rename does not return the new name"
    );
    assert_eq!(
        step.json()["private_key"],
        false,
        "client rename must not hand out the private key"
    );
    steps.push(step);

    let step = h
        .send(
            "read renamed-away client",
            "GET",
            &format!("/organizations/{org}/clients/web1"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    let step = h
        .send(
            "delete client",
            "DELETE",
            &format!("/organizations/{org}/clients/web2"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        "web2",
        "client delete does not return the deleted client name"
    );
    steps.push(step);

    // Credential verification and system recovery run through the same
    // superuser-only handlers on both backends.
    let recover = h.name("recover");
    let body = json!({
        "username": recover,
        "email": format!("{recover}@example.test"),
        "display_name": "Recovery User",
        "password": "secret",
        "recovery_authentication_enabled": true,
    });
    let step = h
        .send(
            "create recovery user",
            "POST",
            "/users",
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json(),
        &json!({ "uri": format!("{BASE_URL}/users/{recover}") }),
        "recovery user creation response"
    );
    steps.push(step);

    let body = json!({ "username": recover, "password": "secret" });
    let step = h
        .send(
            "authenticate user",
            "POST",
            "/authenticate_user",
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["status"],
        "linked",
        "authentication did not link the user"
    );
    assert_eq!(
        step.json()["user"]["username"],
        recover,
        "authentication response does not name the user"
    );
    steps.push(step);

    let body = json!({ "username": recover, "password": "wrong-password" });
    let step = h
        .send(
            "authenticate user with bad password",
            "POST",
            "/authenticate_user",
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    steps.push(step);

    let body = json!({ "username": recover, "password": "secret" });
    let step = h
        .send(
            "system recovery",
            "POST",
            "/system_recovery",
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["username"],
        recover,
        "system recovery does not return the recovered user"
    );
    assert!(
        step.json().get("public_key").is_none(),
        "system recovery must not expose the public key: {}",
        step.json()
    );
    steps.push(step);

    let body = json!({ "username": recover, "password": "wrong-password" });
    let step = h
        .send(
            "system recovery with bad password",
            "POST",
            "/system_recovery",
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    steps.push(step);

    steps
}

// ---------------------------------------------------------------------------
// Scenario: nodes, roles, environments, data bags and search
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "one ordered HTTP transcript; the recorded step order is what the parity check compares"
)]
async fn scenario_objects(h: &Harness) -> Vec<Step> {
    let org = h.org();
    let mut steps = vec![create_org(h, &org).await];

    // Nodes.
    steps.push(create_node(h, &org, "web1", "production").await);
    steps.push(create_node(h, &org, "web2", "staging").await);

    let step = h
        .send(
            "list nodes",
            "GET",
            &format!("/organizations/{org}/nodes"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["web1"],
        format!("{BASE_URL}/organizations/{org}/nodes/web1"),
        "node list is missing web1"
    );
    assert_eq!(
        step.json()["web2"],
        format!("{BASE_URL}/organizations/{org}/nodes/web2"),
        "node list is missing web2"
    );
    steps.push(step);

    let step = h
        .send(
            "read node",
            "GET",
            &format!("/organizations/{org}/nodes/web1"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["chef_environment"],
        "production",
        "read node does not return its environment"
    );
    assert_eq!(
        step.json()["normal"]["role"],
        "web",
        "read node does not return its normal attributes"
    );
    steps.push(step);

    // Roles.
    let body = json!({
        "name": "web",
        "run_list": ["recipe[apache]"],
        "default_attributes": { "tier": "frontend" },
    });
    let step = h
        .send(
            "create role",
            "POST",
            &format!("/organizations/{org}/roles"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["uri"],
        format!("{BASE_URL}/organizations/{org}/roles/web"),
        "created role URI"
    );
    steps.push(step);

    let step = h
        .send(
            "read role",
            "GET",
            &format!("/organizations/{org}/roles/web"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["json_class"],
        "Chef::Role",
        "read role does not return the Chef role class"
    );
    assert_eq!(
        step.json()["run_list"],
        json!(["recipe[apache]"]),
        "read role does not return its run list"
    );
    steps.push(step);

    let step = h
        .send(
            "list roles",
            "GET",
            &format!("/organizations/{org}/roles"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert!(
        step.json()["web"].is_string(),
        "role list does not link the created role: {}",
        step.json()
    );
    steps.push(step);

    let step = h
        .send(
            "update role",
            "PUT",
            &format!("/organizations/{org}/roles/web"),
            br#"{"name":"web","run_list":["recipe[base]"]}"#,
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["run_list"],
        json!(["recipe[base]"]),
        "role update did not persist the new run list"
    );
    steps.push(step);

    // Environments.
    let step = h
        .send(
            "create environment",
            "POST",
            &format!("/organizations/{org}/environments"),
            br#"{"name":"production","description":"prod","cookbook_versions":{}}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    let step = h
        .send(
            "create staging environment",
            "POST",
            &format!("/organizations/{org}/environments"),
            br#"{"name":"staging","description":"staging","cookbook_versions":{}}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    let step = h
        .send(
            "list environments",
            "GET",
            &format!("/organizations/{org}/environments"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert!(
        step.json()["_default"].is_string(),
        "environment list is missing _default: {}",
        step.json()
    );
    assert!(
        step.json()["production"].is_string(),
        "environment list is missing production: {}",
        step.json()
    );
    steps.push(step);

    let step = h
        .send(
            "read environment",
            "GET",
            &format!("/organizations/{org}/environments/production"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["description"],
        "prod",
        "read environment does not return its description"
    );
    steps.push(step);

    let step = h
        .send(
            "update environment",
            "PUT",
            &format!("/organizations/{org}/environments/production"),
            br#"{"name":"production","description":"updated","cookbook_versions":{}}"#,
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["description"],
        "updated",
        "environment update did not persist the description"
    );
    steps.push(step);

    let step = h
        .send(
            "update default environment",
            "PUT",
            &format!("/organizations/{org}/environments/_default"),
            br#"{"name":"_default"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::METHOD_NOT_ALLOWED);
    steps.push(step);

    let step = h
        .send(
            "list environment nodes",
            "GET",
            &format!("/organizations/{org}/environments/production/nodes"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert!(
        step.json()["web1"].is_string(),
        "production environment node list is missing web1: {}",
        step.json()
    );
    assert!(
        step.json().get("web2").is_none(),
        "production environment node list must not contain the staging node: {}",
        step.json()
    );
    steps.push(step);

    // Data bags and items.
    let step = h
        .send(
            "create data bag",
            "POST",
            &format!("/organizations/{org}/data"),
            br#"{"name":"secrets"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["uri"],
        format!("{BASE_URL}/organizations/{org}/data/secrets"),
        "created data bag URI"
    );
    steps.push(step);

    let step = h
        .send(
            "create data bag item",
            "POST",
            &format!("/organizations/{org}/data/secrets"),
            br#"{"id":"database","password":"one"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["id"],
        "database",
        "created data bag item does not return its id"
    );
    assert_eq!(
        step.json()["password"],
        "one",
        "created data bag item does not return its data"
    );
    steps.push(step);

    let step = h
        .send(
            "list data bag items",
            "GET",
            &format!("/organizations/{org}/data/secrets"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["database"],
        format!("{BASE_URL}/organizations/{org}/data/secrets/database"),
        "data bag item list is missing the created item"
    );
    steps.push(step);

    let step = h
        .send(
            "read data bag item",
            "GET",
            &format!("/organizations/{org}/data/secrets/database"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["password"],
        "one",
        "read data bag item does not return its data"
    );
    steps.push(step);

    let step = h
        .send(
            "update data bag item",
            "PUT",
            &format!("/organizations/{org}/data/secrets/database"),
            br#"{"id":"database","password":"two"}"#,
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["password"],
        "two",
        "data bag item update did not persist the new data"
    );
    steps.push(step);

    // Search indexes and queries, while all objects exist.
    let step = h
        .send(
            "list search indexes",
            "GET",
            &format!("/organizations/{org}/search"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    for index in ["client", "environment", "node", "role", "secrets"] {
        assert!(
            step.json()[index].is_string(),
            "missing search index {index}"
        );
    }
    steps.push(step);

    let step = h
        .send(
            "search all nodes",
            "GET",
            &format!("/organizations/{org}/search/node?q=*:*"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["total"],
        2,
        "searching all nodes does not return both nodes"
    );
    steps.push(step);

    let step = h
        .send(
            "search nodes by environment",
            "GET",
            &format!("/organizations/{org}/search/node?q=chef_environment:production"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["total"],
        1,
        "environment search does not return exactly the production node"
    );
    assert_eq!(
        step.json()["rows"][0]["name"],
        "web1",
        "environment search returns the wrong node"
    );
    steps.push(step);

    let step = h
        .send(
            "search nodes by attribute",
            "GET",
            &format!("/organizations/{org}/search/node?q=platform:ubuntu"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["total"],
        2,
        "attribute search does not return both nodes"
    );
    steps.push(step);

    let step = h
        .send(
            "search data bag items",
            "GET",
            &format!("/organizations/{org}/search/secrets?q=*:*"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["total"],
        1,
        "data bag item search does not return exactly the one item"
    );
    assert_eq!(
        step.json()["rows"][0]["raw_data"]["password"],
        "two",
        "data bag item search returns stale item data"
    );
    steps.push(step);

    let step = h
        .send(
            "partial search nodes",
            "POST",
            &format!("/organizations/{org}/search/node?q=*:*"),
            br#"{"name":["name"],"environment":["chef_environment"]}"#,
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["total"],
        2,
        "partial search does not return both nodes"
    );
    steps.push(step);

    // Updates and deletes.
    let step = h
        .send(
            "update node",
            "PUT",
            &format!("/organizations/{org}/nodes/web1"),
            br#"{"name":"web1","chef_environment":"staging","run_list":[],"normal":{"role":"db"}}"#,
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["chef_environment"],
        "staging",
        "node update did not persist the environment"
    );
    steps.push(step);

    let step = h
        .send(
            "list staging nodes",
            "GET",
            &format!("/organizations/{org}/environments/staging/nodes"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()
            .as_object()
            .expect("environment node list is an object")
            .len(),
        2,
        "staging environment does not contain the updated and staged nodes"
    );
    steps.push(step);

    let step = h
        .send(
            "delete node",
            "DELETE",
            &format!("/organizations/{org}/nodes/web2"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        "web2",
        "node delete does not return the deleted node name"
    );
    steps.push(step);

    let step = h
        .send(
            "read deleted node",
            "GET",
            &format!("/organizations/{org}/nodes/web2"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    let step = h
        .send(
            "delete role",
            "DELETE",
            &format!("/organizations/{org}/roles/web"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({
            "name": "web",
            "json_class": "Chef::Role",
            "chef_type": "role",
            "default_attributes": {},
            "override_attributes": {},
            "run_list": ["recipe[base]"],
            "env_run_lists": {}
        }),
        "role delete does not return the full role document"
    );
    steps.push(step);

    let step = h
        .send(
            "delete environment",
            "DELETE",
            &format!("/organizations/{org}/environments/production"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({
            "name": "production",
            "description": "updated",
            "json_class": "Chef::Environment",
            "chef_type": "environment",
            "cookbook_versions": {},
            "default_attributes": {},
            "override_attributes": {}
        }),
        "environment delete does not return the full environment document"
    );
    steps.push(step);

    let step = h
        .send(
            "delete data bag item",
            "DELETE",
            &format!("/organizations/{org}/data/secrets/database"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        "data_bag_item_secrets_database",
        "data bag item delete does not return the item name"
    );
    assert_eq!(
        step.json()["raw_data"]["password"],
        "two",
        "data bag item delete does not return the item data"
    );
    steps.push(step);

    let step = h
        .send(
            "delete data bag",
            "DELETE",
            &format!("/organizations/{org}/data/secrets"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        "secrets",
        "data bag delete does not return the data bag name"
    );
    steps.push(step);

    let step = h
        .send(
            "read deleted data bag",
            "GET",
            &format!("/organizations/{org}/data/secrets"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    steps
}

// ---------------------------------------------------------------------------
// Scenario: groups and containers
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "one ordered HTTP transcript; the recorded step order is what the parity check compares"
)]
async fn scenario_groups_containers(h: &Harness) -> Vec<Step> {
    let org = h.org();
    let member = h.name("member");
    let mut steps = vec![create_org(h, &org).await];

    steps.push(create_user(h, &member).await);
    steps.push(add_user_to_org(h, &org, &member).await);

    let body = json!({
        "name": "worker",
        "validator": false,
        "public_key": support::PUBLIC_KEY,
    });
    let step = h
        .send(
            "create group member client",
            "POST",
            &format!("/organizations/{org}/clients"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    // Groups.
    let step = h
        .send(
            "list groups",
            "GET",
            &format!("/organizations/{org}/groups"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["admins"],
        format!("{BASE_URL}/organizations/{org}/groups/admins"),
        "group list is missing the admins group"
    );
    assert!(
        step.json()["users"].is_string(),
        "group list is missing the users group: {}",
        step.json()
    );
    steps.push(step);

    let step = h
        .send(
            "create group",
            "POST",
            &format!("/organizations/{org}/groups"),
            br#"{"id":"parity-group"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["uri"],
        format!("{BASE_URL}/organizations/{org}/groups/parity-group"),
        "created group URI"
    );
    steps.push(step);

    let step = h
        .send(
            "read empty group",
            "GET",
            &format!("/organizations/{org}/groups/parity-group"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["users"],
        json!([]),
        "new group should start without users"
    );
    steps.push(step);

    let body = json!({
        "groupname": "parity-group",
        "actors": {
            "users": [member],
            "clients": ["worker"],
            "groups": ["users"],
        },
    });
    let step = h
        .send(
            "replace group members",
            "PUT",
            &format!("/organizations/{org}/groups/parity-group"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["users"],
        json!([member]),
        "group replacement did not persist the user"
    );
    assert_eq!(
        step.json()["clients"],
        json!(["worker"]),
        "group replacement did not persist the client"
    );
    assert_eq!(
        step.json()["groups"],
        json!(["users"]),
        "group replacement did not persist the nested group"
    );
    steps.push(step);

    let step = h
        .send(
            "read group members",
            "GET",
            &format!("/organizations/{org}/groups/parity-group"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["actors"],
        json!(["worker", member]),
        "group read does not flatten nested actors"
    );
    steps.push(step);

    let step = h
        .send(
            "rename group",
            "PUT",
            &format!("/organizations/{org}/groups/parity-group"),
            br#"{"groupname":"renamed-group"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["name"],
        "renamed-group",
        "group rename does not return the new name"
    );
    steps.push(step);

    let step = h
        .send(
            "read renamed-away group",
            "GET",
            &format!("/organizations/{org}/groups/parity-group"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    let step = h
        .send(
            "delete default group",
            "DELETE",
            &format!("/organizations/{org}/groups/admins"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::FORBIDDEN);
    steps.push(step);

    let step = h
        .send(
            "delete group",
            "DELETE",
            &format!("/organizations/{org}/groups/renamed-group"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        "renamed-group",
        "group delete does not return the deleted group name"
    );
    steps.push(step);

    let step = h
        .send(
            "read deleted group",
            "GET",
            &format!("/organizations/{org}/groups/renamed-group"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    // Containers.
    let step = h
        .send(
            "list containers",
            "GET",
            &format!("/organizations/{org}/containers"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()
            .as_object()
            .expect("container list is an object")
            .len(),
        12,
        "container list does not contain the twelve default containers"
    );
    assert_eq!(
        step.json()["clients"],
        format!("{BASE_URL}/organizations/{org}/containers/clients"),
        "container list is missing the clients container"
    );
    steps.push(step);

    let step = h
        .send(
            "create container",
            "POST",
            &format!("/organizations/{org}/containers"),
            br#"{"id":"parity-container","containerpath":"/"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["uri"],
        format!("{BASE_URL}/organizations/{org}/containers/parity-container"),
        "created container URI"
    );
    steps.push(step);

    let step = h
        .send(
            "read container",
            "GET",
            &format!("/organizations/{org}/containers/parity-container"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({
            "containername": "parity-container",
            "containerpath": "parity-container",
        }),
        "read container does not return the path derived at creation"
    );
    steps.push(step);

    let step = h
        .send(
            "delete default container",
            "DELETE",
            &format!("/organizations/{org}/containers/clients"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::FORBIDDEN);
    steps.push(step);

    let step = h
        .send(
            "delete container",
            "DELETE",
            &format!("/organizations/{org}/containers/parity-container"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["containername"],
        "parity-container",
        "container delete does not return the deleted container name"
    );
    steps.push(step);

    let step = h
        .send(
            "read deleted container",
            "GET",
            &format!("/organizations/{org}/containers/parity-container"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    steps
}

// ---------------------------------------------------------------------------
// Scenario: sandboxes, cookbooks, artifacts and depsolver
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "one ordered HTTP transcript; the recorded step order is what the parity check compares"
)]
async fn scenario_content(h: &Harness) -> Vec<Step> {
    let org = h.org();
    let mut steps = vec![create_org(h, &org).await];

    // Sandbox validation.
    let step = h
        .send(
            "create empty sandbox",
            "POST",
            &format!("/organizations/{org}/sandboxes"),
            br"{}",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        step.json(),
        &json!({"error": ["Field 'checksums' missing"]}),
        "empty sandbox is not rejected with the missing-checksums error"
    );
    steps.push(step);

    let step = h
        .send(
            "create malformed sandbox",
            "POST",
            &format!("/organizations/{org}/sandboxes"),
            br#"{"checksums":{}}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        step.json(),
        &json!({"error": ["Bad checksums!"]}),
        "malformed sandbox is not rejected with the bad-checksums error"
    );
    steps.push(step);

    let body = json!({
        "checksums": { HELLO_CHECKSUM: Value::Null, WORLD_CHECKSUM: Value::Null }
    });
    let created = h
        .send(
            "create sandbox",
            "POST",
            &format!("/organizations/{org}/sandboxes"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        created.json()["checksums"][HELLO_CHECKSUM]["needs_upload"],
        true,
        "new sandbox does not ask for the hello blob upload"
    );
    assert_eq!(
        created.json()["checksums"][WORLD_CHECKSUM]["needs_upload"],
        true,
        "new sandbox does not ask for the world blob upload"
    );
    assert!(
        created.json()["checksums"][HELLO_CHECKSUM]["url"].is_string(),
        "new sandbox does not hand out an upload URL: {}",
        created.json()
    );
    let sandbox_id = created.json()["sandbox_id"]
        .as_str()
        .expect("sandbox id is a string")
        .to_string();
    assert_eq!(
        created.json()["uri"],
        format!("{BASE_URL}/organizations/{org}/sandboxes/{sandbox_id}"),
        "created sandbox URI does not embed its id"
    );
    let hello_url = created.json()["checksums"][HELLO_CHECKSUM]["url"]
        .as_str()
        .expect("hello upload URL is a string")
        .to_string();
    let world_url = created.json()["checksums"][WORLD_CHECKSUM]["url"]
        .as_str()
        .expect("world upload URL is a string")
        .to_string();
    steps.push(created);

    let step = h
        .send(
            "commit unknown sandbox",
            "PUT",
            &format!("/organizations/{org}/sandboxes/{MISSING_CHECKSUM}"),
            br#"{"is_completed":true}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    let step = h
        .send(
            "commit incomplete sandbox",
            "PUT",
            &format!("/organizations/{org}/sandboxes/{sandbox_id}"),
            br#"{"is_completed":true}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::SERVICE_UNAVAILABLE);
    let message = step.json()["error"][0]
        .as_str()
        .expect("commit error is a string");
    assert!(
        message.contains(HELLO_CHECKSUM),
        "commit error does not name the missing hello checksum: {message}"
    );
    assert!(
        message.contains(WORLD_CHECKSUM),
        "commit error does not name the missing world checksum: {message}"
    );
    steps.push(step);

    for (label, url, contents) in [
        ("upload hello blob", &hello_url, "hello"),
        ("upload world blob", &world_url, "world"),
    ] {
        let path = url
            .strip_prefix(BASE_URL)
            .expect("upload URL is absolute for BASE_URL");
        let step = h
            .transfer(label, "PUT", path, contents.as_bytes())
            .await
            .expect_ok();
        steps.push(step);
    }

    let step = h
        .send(
            "commit sandbox",
            "PUT",
            &format!("/organizations/{org}/sandboxes/{sandbox_id}"),
            br#"{"is_completed":true}"#,
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["guid"],
        sandbox_id,
        "committed sandbox does not return its id as guid"
    );
    assert_eq!(
        step.json()["name"],
        sandbox_id,
        "committed sandbox does not return its id as name"
    );
    assert_eq!(
        step.json()["is_completed"],
        true,
        "committed sandbox is not marked complete"
    );
    assert_eq!(
        step.json()["checksums"]
            .as_array()
            .expect("sandbox checksums are an array")
            .len(),
        2,
        "committed sandbox does not list both checksums"
    );
    let step = step.map_json(|value| {
        let mut value = value.clone();
        // The sandbox document repeats its generated id under `name`; mask
        // that one known generated field rather than every 32-hex `name`.
        value["name"] = json!("<sandbox_id>");
        value
    });
    steps.push(step);

    let step = h
        .send(
            "reuse committed checksums",
            "POST",
            &format!("/organizations/{org}/sandboxes"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["checksums"][HELLO_CHECKSUM],
        json!({"needs_upload": false}),
        "committed sandbox does not reuse the hello checksum"
    );
    assert_eq!(
        step.json()["checksums"][WORLD_CHECKSUM],
        json!({"needs_upload": false}),
        "committed sandbox does not reuse the world checksum"
    );
    steps.push(step);

    // Cookbooks, including a version with a real blob.
    let files = json!([{
        "name": "recipes/default.rb",
        "path": "recipes/default.rb",
        "checksum": HELLO_CHECKSUM,
        "specificity": "default",
    }]);
    let mut apache = cookbook_manifest("apache", "1.0.0", &json!({ "dep": "~> 1.0" }), &files);
    apache["metadata"]["description"] = json!("A fabulous new cookbook");

    let step = put_cookbook(h, &org, "apache", "1.0.0", apache)
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    for version in ["1.0.0", "2.0.0"] {
        let manifest = cookbook_manifest("dep", version, &json!({}), &json!([]));
        let step = put_cookbook(h, &org, "dep", version, manifest)
            .await
            .expect_status(StatusCode::CREATED);
        steps.push(step);
    }

    let step = h
        .send(
            "list cookbooks",
            "GET",
            &format!("/organizations/{org}/cookbooks"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["apache"]["versions"][0]["version"],
        "1.0.0",
        "cookbook list is missing the uploaded apache version"
    );
    assert_eq!(
        step.json()["dep"]["versions"]
            .as_array()
            .expect("cookbook versions are an array")
            .len(),
        1,
        "cookbook list collapses the dep versions"
    );
    assert_eq!(
        step.json()["dep"]["versions"][0]["version"],
        "2.0.0",
        "cookbook list returns the wrong dep version"
    );
    steps.push(step);

    let step = h
        .send_api(
            "read cookbook v2",
            "GET",
            &format!("/organizations/{org}/cookbooks/apache/1.0.0"),
            b"",
            "pivotal",
            "2",
        )
        .await
        .expect_ok();
    let blob_url = step.json()["all_files"][0]["url"]
        .as_str()
        .expect("cookbook file URL is a string")
        .to_string();
    assert_eq!(
        step.json()["all_files"][0]["checksum"],
        HELLO_CHECKSUM,
        "read cookbook does not return the uploaded file checksum"
    );
    steps.push(step);

    let step = h
        .send_api(
            "read cookbook v0",
            "GET",
            &format!("/organizations/{org}/cookbooks/apache/1.0.0"),
            b"",
            "pivotal",
            "0",
        )
        .await
        .expect_ok();
    assert!(
        step.json().get("all_files").is_none(),
        "v0 cookbook response must not expose all_files: {}",
        step.json()
    );
    assert!(
        step.json()["recipes"][0]["url"]
            .as_str()
            .expect("v0 recipe URL is a string")
            .contains("/bookshelf/organizations/"),
        "v0 cookbook recipe URL is not a bookshelf URL: {}",
        step.json()
    );
    steps.push(step);

    let path = blob_url
        .strip_prefix(BASE_URL)
        .expect("blob URL is absolute for BASE_URL");
    let step = h
        .transfer("download cookbook blob", "GET", path, b"")
        .await
        .expect_ok();
    assert_eq!(
        step.body_text(),
        "hello",
        "downloaded cookbook blob does not match the upload"
    );
    steps.push(step);

    let step = h
        .send(
            "cookbook universe",
            "GET",
            &format!("/organizations/{org}/universe"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["apache"]["1.0.0"]["dependencies"]["dep"],
        "~> 1.0",
        "universe does not expose the cookbook dependency"
    );
    steps.push(step);

    // Depsolver reads the cookbook graph through either backend.
    let step = h
        .send_api(
            "solve cookbook dependencies",
            "POST",
            &format!("/organizations/{org}/environments/_default/cookbook_versions"),
            br#"{"run_list":["recipe[apache]"]}"#,
            "pivotal",
            "2",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["apache"]["version"],
        "1.0.0",
        "depsolver did not pick the constrained apache version"
    );
    assert_eq!(
        step.json()["dep"]["version"],
        "1.0.0",
        "depsolver did not pick the apache dependency version"
    );
    steps.push(step);

    let step = h
        .send_api(
            "solve missing cookbook",
            "POST",
            &format!("/organizations/{org}/environments/_default/cookbook_versions"),
            br#"{"run_list":["recipe[missing]"]}"#,
            "pivotal",
            "2",
        )
        .await
        .expect_status(StatusCode::PRECONDITION_FAILED);
    assert_eq!(
        step.json()["error"][0]["non_existent_cookbooks"],
        json!(["missing"]),
        "depsolver does not name the missing cookbook"
    );
    steps.push(step);

    // Cookbook artifacts.
    let artifact = json!({
        "name": "parity_book",
        "identifier": ARTIFACT_ID,
        "version": "1.0.0",
        "chef_type": "cookbook_version",
        "frozen?": false,
        "all_files": [],
        "metadata": { "version": "1.0.0", "name": "parity_book" },
    });
    let artifact_path =
        format!("/organizations/{org}/cookbook_artifacts/parity_book/{ARTIFACT_ID}");
    let step = h
        .send_api(
            "create cookbook artifact",
            "PUT",
            &artifact_path,
            &serde_json::to_vec(&artifact).expect("serialize cookbook artifact"),
            "pivotal",
            "2",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    let step = h
        .send_api(
            "list cookbook artifacts",
            "GET",
            &format!("/organizations/{org}/cookbook_artifacts"),
            b"",
            "pivotal",
            "2",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["parity_book"]["versions"][0]["identifier"],
        ARTIFACT_ID,
        "artifact list is missing the created artifact"
    );
    steps.push(step);

    let step = h
        .send_api(
            "read cookbook artifact",
            "GET",
            &artifact_path,
            b"",
            "pivotal",
            "2",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["identifier"],
        ARTIFACT_ID,
        "read artifact does not return its identifier"
    );
    steps.push(step);

    let step = h
        .send_api(
            "delete cookbook artifact",
            "DELETE",
            &artifact_path,
            b"",
            "pivotal",
            "2",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["identifier"],
        ARTIFACT_ID,
        "artifact delete does not return the deleted identifier"
    );
    steps.push(step);

    let step = h
        .send_api(
            "read deleted cookbook artifact",
            "GET",
            &artifact_path,
            b"",
            "pivotal",
            "2",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    // Keep a cookbook and an artifact that reference an uploaded checksum,
    // then delete the organization. PostgreSQL must clear the RESTRICT
    // checksum links and version rows before the org cascade.
    let kept_artifact = json!({
        "name": "parity_keep",
        "identifier": ARTIFACT_ID,
        "version": "1.0.0",
        "chef_type": "cookbook_version",
        "frozen?": false,
        "all_files": [{
            "name": "recipes/default.rb",
            "path": "recipes/default.rb",
            "checksum": HELLO_CHECKSUM,
            "specificity": "default",
        }],
        "metadata": { "version": "1.0.0", "name": "parity_keep" },
    });
    let step = h
        .send_api(
            "create checksum-backed cookbook artifact",
            "PUT",
            &format!("/organizations/{org}/cookbook_artifacts/parity_keep/{ARTIFACT_ID}"),
            &serde_json::to_vec(&kept_artifact).expect("serialize kept cookbook artifact"),
            "pivotal",
            "2",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    let org_id = h
        .store
        .find_org(&org)
        .await
        .expect("find org before delete")
        .expect("org exists")
        .id;
    let read_group_name = format!("{org}_read_access_group");
    let read_group_authz_id = h
        .store
        .find_global_group(&read_group_name)
        .await
        .expect("find org read access group")
        .expect("org read access group exists")
        .authz_id;
    let clients = h
        .store
        .list_clients(&org_id)
        .await
        .expect("list org clients before delete");
    let mut client_keys = Vec::new();
    for client in clients {
        for key in h
            .store
            .find_actor_keys(&client.id, ActorType::Client)
            .await
            .expect("list client keys before delete")
        {
            client_keys.push((client.id.clone(), key.key_name));
        }
    }
    assert!(!client_keys.is_empty(), "expected the validator client key");

    let step = h
        .send(
            "delete organization with checksums",
            "DELETE",
            &format!("/organizations/{org}"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({}),
        "organization delete does not return an empty object"
    );
    steps.push(step);

    // Production delete_org must remove the org's global read-access group
    // and every dependent row, not just the org row itself.
    assert!(
        h.store
            .find_org(&org)
            .await
            .expect("find deleted org")
            .is_none(),
        "organization row survived deletion"
    );
    assert!(
        h.store
            .find_global_group(&read_group_name)
            .await
            .expect("find deleted read access group")
            .is_none(),
        "global read-access group survived organization deletion"
    );
    match h.store.get_acl_entries(&read_group_authz_id).await {
        Ok(entries) => assert!(
            entries.is_empty(),
            "global group ACL rows survived org deletion: {entries:?}"
        ),
        Err(StoreError::NotFound(_)) => {
            // The authz entity is gone, which is the expected postcondition.
        }
        Err(error) => panic!("read access group ACL rows: {error}"),
    }
    assert_eq!(
        h.store
            .list_cookbook_versions(&org_id)
            .await
            .expect("list cookbook versions after delete"),
        Vec::<microwave_store::StoredCookbookVersion>::new(),
        "cookbook versions survived organization deletion"
    );
    assert_eq!(
        h.store
            .list_cookbook_artifacts(&org_id)
            .await
            .expect("list cookbook artifacts after delete"),
        Vec::<microwave_store::StoredCookbookArtifact>::new(),
        "cookbook artifacts survived organization deletion"
    );
    assert!(
        !h.store
            .checksum_exists(&org_id, HELLO_CHECKSUM)
            .await
            .expect("checksum after delete"),
        "sandbox checksum survived organization deletion"
    );
    assert_eq!(
        h.store
            .list_org_users(&org_id)
            .await
            .expect("org members after delete"),
        Vec::<microwave_store::User>::new(),
        "organization members survived organization deletion"
    );
    assert_eq!(
        h.store
            .list_nodes(&org_id)
            .await
            .expect("nodes after delete"),
        Vec::<microwave_store::StoredNode>::new(),
        "nodes survived organization deletion"
    );
    for (actor_id, _) in &client_keys {
        assert!(
            h.store
                .find_actor_keys(actor_id, ActorType::Client)
                .await
                .expect("client keys after delete")
                .is_empty(),
            "deleted org still has client keys for {actor_id}"
        );
    }
    assert!(
        !h.store
            .sandbox_exists(&org_id, &sandbox_id)
            .await
            .expect("sandbox after delete"),
        "sandbox row survived organization deletion"
    );
    assert_eq!(
        h.store
            .sandbox_checksums(&org_id, &sandbox_id)
            .await
            .expect("sandbox checksums after delete"),
        Vec::<String>::new(),
        "sandbox checksums survived organization deletion"
    );
    assert!(
        h.store
            .find_global_group("server-admins")
            .await
            .expect("find server-admins")
            .is_some(),
        "server-admins must survive org deletion"
    );

    let step = h
        .send(
            "read deleted organization",
            "GET",
            &format!("/organizations/{org}"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    steps
}

impl Step {
    fn body_text(&self) -> &str {
        match &self.body {
            RecordedBody::Text(text) => text,
            other => panic!("step '{}' is not text: {other:?}", self.label),
        }
    }
}

// ---------------------------------------------------------------------------
// Scenario: policies, policy groups and ACLs
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "one ordered HTTP transcript; the recorded step order is what the parity check compares"
)]
async fn scenario_policies_acls(h: &Harness) -> Vec<Step> {
    let org = h.org();
    let other = h.name("other");
    let reader = h.name("reader");
    let mut steps = vec![create_org(h, &org).await, create_org(h, &other).await];

    steps.push(create_user(h, &reader).await);
    steps.push(add_user_to_org(h, &org, &reader).await);

    steps.push(create_node(h, &org, "web1", "_default").await);

    let step = h
        .send(
            "create acl environment",
            "POST",
            &format!("/organizations/{org}/environments"),
            br#"{"name":"acltest","description":"acl","cookbook_versions":{}}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    let step = h
        .send(
            "create acl client",
            "POST",
            &format!("/organizations/{org}/clients"),
            &serde_json::to_vec(&json!({
                "name": "worker",
                "validator": false,
                "public_key": support::PUBLIC_KEY,
            }))
            .expect("serialize acl client body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    let step = put_cookbook(
        h,
        &org,
        "aclbook",
        "1.0.0",
        cookbook_manifest("aclbook", "1.0.0", &json!({}), &json!([])),
    )
    .await
    .expect_status(StatusCode::CREATED);
    steps.push(step);

    let step = h
        .send(
            "create acl data bag",
            "POST",
            &format!("/organizations/{org}/data"),
            br#"{"name":"aclbag"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    let artifact = json!({
        "name": "aclartifact",
        "identifier": ARTIFACT_ID,
        "version": "1.0.0",
        "chef_type": "cookbook_version",
        "frozen?": false,
        "all_files": [],
        "metadata": { "version": "1.0.0", "name": "aclartifact" },
    });
    let step = h
        .send_api(
            "create acl cookbook artifact",
            "PUT",
            &format!("/organizations/{org}/cookbook_artifacts/aclartifact/{ARTIFACT_ID}"),
            &serde_json::to_vec(&artifact).expect("serialize cookbook artifact"),
            "pivotal",
            "2",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    let revision = br#"{"name":"app","revision_id":"rev1","run_list":["recipe[app::default]"],"cookbook_locks":{"app":{"identifier":"abc123","version":"1.0.0"}}}"#;
    let step = h
        .send(
            "create policy revision",
            "POST",
            &format!("/organizations/{org}/policies/app/revisions"),
            revision,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json(),
        &serde_json::from_slice::<Value>(revision).expect("parse policy revision literal"),
        "create policy revision does not echo the submitted document"
    );
    steps.push(step);

    let step = h
        .send(
            "duplicate policy revision",
            "POST",
            &format!("/organizations/{org}/policies/app/revisions"),
            revision,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CONFLICT);
    steps.push(step);

    let step = h
        .send(
            "list policies",
            "GET",
            &format!("/organizations/{org}/policies"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["app"]["uri"],
        format!("{BASE_URL}/organizations/{org}/policies/app"),
        "policy list is missing the created policy"
    );
    assert_eq!(
        step.json()["app"]["revisions"]["rev1"],
        json!({}),
        "policy list is missing the created revision"
    );
    steps.push(step);

    let step = h
        .send(
            "read policy",
            "GET",
            &format!("/organizations/{org}/policies/app"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["revisions"]["rev1"],
        json!({}),
        "read policy does not list the created revision"
    );
    steps.push(step);

    let step = h
        .send(
            "read policy revision",
            "GET",
            &format!("/organizations/{org}/policies/app/revisions/rev1"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["policy_group_list"],
        json!([]),
        "new revision should not belong to a policy group yet"
    );
    steps.push(step);

    let step = h
        .send(
            "create policy group",
            "POST",
            &format!("/organizations/{org}/policy_groups"),
            br#"{"name":"prod"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["uri"],
        format!("{BASE_URL}/organizations/{org}/policy_groups/prod"),
        "created policy group URI"
    );
    steps.push(step);

    let step = h
        .send(
            "associate policy group",
            "PUT",
            &format!("/organizations/{org}/policy_groups/prod/policies/app"),
            revision,
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &serde_json::from_slice::<Value>(revision).expect("parse policy revision literal"),
        "policy group association does not echo the revision"
    );
    steps.push(step);

    let step = h
        .send(
            "list policy groups",
            "GET",
            &format!("/organizations/{org}/policy_groups"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["prod"]["policies"]["app"]["revision_id"],
        "rev1",
        "policy group list does not link the associated revision"
    );
    steps.push(step);

    let step = h
        .send(
            "read policy group",
            "GET",
            &format!("/organizations/{org}/policy_groups/prod"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["policies"]["app"]["revision_id"],
        "rev1",
        "read policy group does not link the associated revision"
    );
    steps.push(step);

    let step = h
        .send(
            "read policy revision with group",
            "GET",
            &format!("/organizations/{org}/policies/app/revisions/rev1"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["policy_group_list"],
        json!(["prod"]),
        "revision does not list its policy group after association"
    );
    steps.push(step);

    // One ACL target per object type. The reader must gain read access.
    let targets = [
        (
            format!("/organizations/{org}/nodes/web1/_acl"),
            format!("/organizations/{org}/nodes/web1"),
        ),
        (
            format!("/organizations/{org}/environments/acltest/_acl"),
            format!("/organizations/{org}/environments/acltest"),
        ),
        (
            format!("/organizations/{org}/clients/worker/_acl"),
            format!("/organizations/{org}/clients/worker"),
        ),
        (
            format!("/organizations/{org}/cookbooks/aclbook/_acl"),
            format!("/organizations/{org}/cookbooks/aclbook/1.0.0"),
        ),
        (
            format!("/organizations/{org}/policies/app/_acl"),
            format!("/organizations/{org}/policies/app"),
        ),
        (format!("/users/{reader}/_acl"), format!("/users/{reader}")),
        (
            format!("/organizations/{org}/organizations/_acl"),
            format!("/organizations/{org}"),
        ),
        (
            format!("/organizations/{org}/data/aclbag/_acl"),
            format!("/organizations/{org}/data/aclbag"),
        ),
        (
            format!("/organizations/{org}/cookbook_artifacts/aclartifact/_acl"),
            format!("/organizations/{org}/cookbook_artifacts/aclartifact/{ARTIFACT_ID}"),
        ),
    ];

    for (acl_path, object_path) in &targets {
        let body = json!({ "actors": [reader], "groups": [] });
        let step = h
            .send(
                "write acl",
                "PUT",
                &format!("{acl_path}/read"),
                &serde_json::to_vec(&body).expect("serialize test request body"),
                "pivotal",
            )
            .await
            .expect_ok();
        assert_eq!(
            step.json(),
            &json!({}),
            "acl write for {acl_path} does not return an empty object"
        );
        steps.push(step);

        let step = h
            .send("read acl", "GET", acl_path, b"", "pivotal")
            .await
            .expect_ok();
        assert!(
            step.json()["read"]["actors"]
                .as_array()
                .expect("acl actors are an array")
                .contains(&json!(reader)),
            "{} does not contain reader: {}",
            acl_path,
            step.json()
        );
        steps.push(step);

        let step = h
            .send(
                "read acl-protected object",
                "GET",
                object_path,
                b"",
                &reader,
            )
            .await
            .expect_ok();
        steps.push(step);
    }

    let step = h
        .send(
            "read granular acl",
            "GET",
            &format!("/organizations/{org}/nodes/web1/_acl?detail=granular"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["read"]["actors"],
        json!([]),
        "granular acl read still lists the direct actors"
    );
    assert!(
        step.json()["read"]["users"]
            .as_array()
            .expect("granular acl users are an array")
            .contains(&json!(reader)),
        "granular acl read does not expand the reader user: {}",
        step.json()
    );
    steps.push(step);

    // Non-local group ACEs survive the round trip through either backend.
    let body = json!({
        "actors": [],
        "groups": ["::server-admins", format!("{other}::admins")],
    });
    let step = h
        .send(
            "write group acl",
            "PUT",
            &format!("/organizations/{org}/nodes/web1/_acl/read"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_ok();
    steps.push(step);

    let step = h
        .send(
            "read group acl",
            "GET",
            &format!("/organizations/{org}/nodes/web1/_acl"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    let groups = step.json()["read"]["groups"]
        .as_array()
        .expect("acl groups are an array");
    assert!(
        groups.contains(&json!("::server-admins")),
        "non-local server-admins group did not survive the round trip: {groups:?}"
    );
    assert!(
        groups.contains(&json!(format!("{other}::admins"))),
        "non-local organization group did not survive the round trip: {groups:?}"
    );
    steps.push(step);

    // Policy group teardown.
    let step = h
        .send(
            "remove policy group association",
            "DELETE",
            &format!("/organizations/{org}/policy_groups/prod/policies/app"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &serde_json::from_slice::<Value>(revision).expect("parse policy revision literal"),
        "removing the association does not echo the revision"
    );
    steps.push(step);

    let step = h
        .send(
            "delete policy group",
            "DELETE",
            &format!("/organizations/{org}/policy_groups/prod"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({
            "uri": format!("{BASE_URL}/organizations/{org}/policy_groups/prod"),
            "policies": {}
        }),
        "policy group delete does not return the emptied group"
    );
    steps.push(step);

    let step = h
        .send(
            "read deleted policy group",
            "GET",
            &format!("/organizations/{org}/policy_groups/prod"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    let step = h
        .send(
            "delete policy",
            "DELETE",
            &format!("/organizations/{org}/policies/app"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({ "revisions": { "rev1": {} } }),
        "policy delete does not return the deleted revisions"
    );
    steps.push(step);

    let step = h
        .send(
            "read deleted policy",
            "GET",
            &format!("/organizations/{org}/policies/app"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    steps
}

// ---------------------------------------------------------------------------
// Scenario: membership and invitations
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "one ordered HTTP transcript; the recorded step order is what the parity check compares"
)]
async fn scenario_membership(h: &Harness) -> Vec<Step> {
    let org = h.org();
    let bob = h.name("bob");
    let mut steps = vec![create_org(h, &org).await];

    steps.push(create_user(h, &bob).await);

    let body = json!({ "user": bob });
    let step = h
        .send(
            "create invitation",
            "POST",
            &format!("/organizations/{org}/association_requests"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["organization"]["name"],
        org,
        "invitation does not name the organization"
    );
    assert_eq!(
        step.json()["organization_user"]["username"],
        "pivotal",
        "invitation does not name the inviting user"
    );
    assert_eq!(
        step.json()["user"]["email"],
        format!("{bob}@example.test"),
        "invitation does not carry the invited user's email"
    );
    assert_eq!(
        step.json()["user"]["first_name"],
        "Parity",
        "invitation does not carry the invited user's first name"
    );
    let invitation_id = step.json()["uri"]
        .as_str()
        .expect("invitation URI is a string")
        .rsplit('/')
        .next()
        .expect("invitation URI has a last segment")
        .to_string();
    steps.push(step);

    let step = h
        .send(
            "list organization invitations",
            "GET",
            &format!("/organizations/{org}/association_requests"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!([{ "id": invitation_id, "username": bob }]),
        "organization invitation list does not match the created invitation"
    );
    steps.push(step);

    let step = h
        .send(
            "list user invitations",
            "GET",
            &format!("/users/{bob}/association_requests"),
            b"",
            &bob,
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!([{ "id": invitation_id, "orgname": org }]),
        "user invitation list does not match the created invitation"
    );
    steps.push(step);

    let step = h
        .send(
            "count user invitations",
            "GET",
            &format!("/users/{bob}/association_requests/count"),
            b"",
            &bob,
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({ "value": 1 }),
        "invitation count does not report the pending invitation"
    );
    steps.push(step);

    let step = h
        .send(
            "accept invitation",
            "PUT",
            &format!("/users/{bob}/association_requests/{invitation_id}"),
            br#"{"response":"accept"}"#,
            &bob,
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["organization"]["name"],
        org,
        "accepted invitation does not return the organization"
    );
    assert_eq!(
        step.json()["orgname"],
        org,
        "accepted invitation does not return the organization name"
    );
    steps.push(step);

    let step = h
        .send(
            "count accepted invitations",
            "GET",
            &format!("/users/{bob}/association_requests/count"),
            b"",
            &bob,
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({ "value": 0 }),
        "invitation count does not drop after accepting"
    );
    steps.push(step);

    // OAuth v1 identity reads use the same membership data through a bearer
    // token instead of X-Ops signing.
    let bob_user = h
        .store
        .find_user(&bob)
        .await
        .expect("find bob")
        .expect("bob exists");
    let application = h
        .store
        .create_oauth_application(
            &format!("{}-member", h.run),
            "https://parity.example/member",
            "read",
            Confidential::Yes,
        )
        .await
        .expect("create member oauth application");
    let token = h
        .store
        .create_oauth_access_token(
            &bob_user.id,
            application.id,
            "read",
            Some(3600),
            RefreshToken::Omit,
        )
        .await
        .expect("create member token");
    let bearer = format!("Bearer {}", token.token);

    let step = h
        .send_anon(
            "oauth v1 me",
            "GET",
            "/id/v1/me",
            b"",
            "",
            &[(header::AUTHORIZATION.as_str(), bearer.clone())],
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["username"],
        bob,
        "oauth /id/v1/me does not return the bearer user"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "oauth v1 me organizations",
            "GET",
            "/id/v1/me/organizations",
            b"",
            "",
            &[(header::AUTHORIZATION.as_str(), bearer.clone())],
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()
            .as_array()
            .expect("oauth organization list is an array")
            .len(),
        1,
        "oauth me organizations does not return the accepted membership"
    );
    assert_eq!(
        step.json()[0]["name"],
        org,
        "oauth me organizations returns the wrong organization"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "oauth v1 user",
            "GET",
            &format!("/id/v1/users/{bob}"),
            b"",
            "",
            &[(header::AUTHORIZATION.as_str(), bearer.clone())],
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["id"],
        bob,
        "oauth user lookup by name does not return the user id"
    );
    assert_eq!(
        step.json()["username"],
        bob,
        "oauth user lookup by name does not return the username"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "oauth v1 user by id",
            "GET",
            &format!("/id/v1/users/{}", bob_user.id),
            b"",
            "",
            &[(header::AUTHORIZATION.as_str(), bearer.clone())],
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["id"],
        bob,
        "oauth user lookup by id does not return the user id"
    );
    assert_eq!(
        step.json()["username"],
        bob,
        "oauth user lookup by id does not return the username"
    );
    steps.push(step);

    let step = h
        .send(
            "list organization members",
            "GET",
            &format!("/organizations/{org}/users"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    let members = step
        .json()
        .as_array()
        .expect("organization member list is an array");
    assert!(
        members
            .iter()
            .any(|entry| entry["user"]["username"] == "pivotal"),
        "organization member list is missing the creator: {members:?}"
    );
    assert!(
        members
            .iter()
            .any(|entry| entry["user"]["username"] == bob.as_str()),
        "organization member list is missing the accepted member: {members:?}"
    );
    steps.push(step);

    let step = h
        .send(
            "read member",
            "GET",
            &format!("/organizations/{org}/users/{bob}"),
            b"",
            &bob,
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["username"],
        bob,
        "read member does not return the member"
    );
    steps.push(step);

    let step = h
        .send(
            "list member organizations",
            "GET",
            &format!("/users/{bob}/organizations"),
            b"",
            &bob,
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()[0]["organization"]["name"],
        org,
        "member organization list is missing the joined organization"
    );
    assert_eq!(
        step.json()[0]["organization"]["full_name"],
        format!("Parity {org}"),
        "member organization list does not return the full name"
    );
    steps.push(step);

    let step = h
        .send(
            "remove member",
            "DELETE",
            &format!("/organizations/{org}/users/{bob}"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["username"],
        bob,
        "member removal does not return the removed member"
    );
    steps.push(step);

    let step = h
        .send(
            "list organizations after removal",
            "GET",
            &format!("/users/{bob}/organizations"),
            b"",
            &bob,
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!([]),
        "removed member still sees the organization"
    );
    steps.push(step);

    // Re-invite, then delete the invitation instead of accepting it.
    let step = h
        .send(
            "create second invitation",
            "POST",
            &format!("/organizations/{org}/association_requests"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    let second_id = step.json()["uri"]
        .as_str()
        .expect("invitation URI is a string")
        .rsplit('/')
        .next()
        .expect("invitation URI has a last segment")
        .to_string();
    steps.push(step);

    let step = h
        .send(
            "delete invitation",
            "DELETE",
            &format!("/organizations/{org}/association_requests/{second_id}"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["id"],
        second_id,
        "invitation delete does not return the deleted invitation id"
    );
    assert_eq!(
        step.json()["orgname"],
        org,
        "invitation delete does not return the organization name"
    );
    steps.push(step);

    let step = h
        .send(
            "count invitations after delete",
            "GET",
            &format!("/users/{bob}/association_requests/count"),
            b"",
            &bob,
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({ "value": 0 }),
        "invitation count does not drop after deleting the invitation"
    );
    steps.push(step);

    // Direct membership add, duplicate conflict and removal.
    let body = json!({ "username": bob });
    let step = h
        .send(
            "add member directly",
            "POST",
            &format!("/organizations/{org}/users"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED);
    steps.push(step);

    let step = h
        .send(
            "add duplicate member",
            "POST",
            &format!("/organizations/{org}/users"),
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CONFLICT);
    assert_eq!(
        step.json(),
        &json!({"error": "The association already exists."}),
        "duplicate membership does not return the conflict error"
    );
    steps.push(step);

    let step = h
        .send(
            "remove direct member",
            "DELETE",
            &format!("/organizations/{org}/users/{bob}"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    steps.push(step);

    steps
}

// ---------------------------------------------------------------------------
// Scenario: OAuth identity surface
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "one ordered HTTP transcript; the recorded step order is what the parity check compares"
)]
async fn scenario_oauth(h: &Harness) -> Vec<Step> {
    let mut steps = Vec::new();
    let redirect = "https://parity.example/callback";

    let step = h
        .send_anon("oauth status", "GET", "/id/v1/status", b"", "", &[])
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({
            "status": "ok",
            "erchef": { "status": "reachable" },
            "postgres": { "status": "reachable" }
        }),
        "oauth status does not report both backends as reachable"
    );
    steps.push(step);

    let step = h
        .send_anon("oauth me unauthenticated", "GET", "/id/v1/me", b"", "", &[])
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    steps.push(step);

    let step = h
        .send_anon(
            "oauth applications unauthenticated",
            "GET",
            "/id/oauth/applications",
            b"",
            "",
            &[],
        )
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    steps.push(step);

    let step = h
        .send_anon(
            "oauth authorize unknown client",
            "GET",
            "/id/oauth/authorize?client_id=missing&redirect_uri=https%3A%2F%2Fparity.example%2Fcallback&response_type=code",
            b"",
            "",
            &[],
        )
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    assert_eq!(
        step.json()["error"],
        "invalid_client",
        "authorize with an unknown client does not return invalid_client"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "oauth token missing credentials",
            "POST",
            "/id/oauth/token",
            b"grant_type=authorization_code",
            "application/x-www-form-urlencoded",
            &[],
        )
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    steps.push(step);

    // Seed one application and an admin bearer token through the store; the
    // requests below still exercise the real OAuth HTTP surface.
    let application = h
        .store
        .create_oauth_application(
            &format!("{}-bootstrap", h.run),
            redirect,
            "read",
            Confidential::Yes,
        )
        .await
        .expect("create bootstrap oauth application");
    let pivotal = h
        .store
        .find_user("pivotal")
        .await
        .expect("find pivotal")
        .expect("pivotal exists");
    let admin_token = h
        .store
        .create_oauth_access_token(
            &pivotal.id,
            application.id,
            "read",
            Some(3600),
            RefreshToken::Omit,
        )
        .await
        .expect("create admin token");
    let bearer = format!("Bearer {}", admin_token.token);

    let step = h
        .send_anon(
            "oauth token unknown client",
            "POST",
            "/id/oauth/token",
            b"grant_type=authorization_code&client_id=missing&client_secret=nope",
            "application/x-www-form-urlencoded",
            &[],
        )
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    assert_eq!(
        step.json()["error"],
        "invalid_client",
        "token exchange with an unknown client does not return invalid_client"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "oauth token bad secret",
            "POST",
            "/id/oauth/token",
            format!(
                "grant_type=authorization_code&client_id={}&client_secret=wrong",
                application.uid
            )
            .as_bytes(),
            "application/x-www-form-urlencoded",
            &[],
        )
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    assert_eq!(
        step.json()["error"],
        "invalid_client",
        "token exchange with a bad secret does not return invalid_client"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "oauth token unsupported grant",
            "POST",
            "/id/oauth/token",
            format!(
                "grant_type=password&client_id={}&client_secret={}",
                application.uid, application.secret
            )
            .as_bytes(),
            "application/x-www-form-urlencoded",
            &[],
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        step.json()["error"],
        "unsupported_grant_type",
        "the password grant does not report itself as unsupported"
    );
    steps.push(step);

    // Application CRUD through the admin bearer token.
    let body = json!({
        "name": format!("{}-supermarket", h.run),
        "redirect_uri": "https://supermarket.example/cb",
        "scopes": "read",
    });
    let step = h
        .send_anon(
            "create oauth application",
            "POST",
            "/id/oauth/applications",
            &serde_json::to_vec(&body).expect("serialize test request body"),
            "application/json",
            &[
                (header::AUTHORIZATION.as_str(), bearer.clone()),
                (header::ACCEPT.as_str(), "application/json".into()),
            ],
        )
        .await
        .expect_status(StatusCode::CREATED);
    assert_eq!(
        step.json()["name"],
        body["name"],
        "created oauth application does not echo the requested name"
    );
    assert_eq!(
        step.json()["confidential"],
        true,
        "created oauth application is not confidential"
    );
    let application_id = step.json()["id"]
        .as_i64()
        .expect("oauth application id is an integer");
    steps.push(step);

    let step = h
        .send_anon(
            "list oauth applications",
            "GET",
            "/id/oauth/applications",
            b"",
            "",
            &[
                (header::AUTHORIZATION.as_str(), bearer.clone()),
                (header::ACCEPT.as_str(), "application/json".into()),
            ],
        )
        .await
        .expect_ok();
    let filtered = filter_oauth_applications(step.json(), &h.run);
    assert_eq!(
        filtered
            .as_array()
            .expect("filtered oauth application list is an array")
            .len(),
        2,
        "oauth application list does not contain both run applications"
    );
    steps.push(step.map_json(|_| filtered));

    let step = h
        .send_anon(
            "read oauth application",
            "GET",
            &format!("/id/oauth/applications/{application_id}"),
            b"",
            "",
            &[
                (header::AUTHORIZATION.as_str(), bearer.clone()),
                (header::ACCEPT.as_str(), "application/json".into()),
            ],
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["id"],
        application_id,
        "read oauth application does not return the created application"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "update oauth application",
            "PUT",
            &format!("/id/oauth/applications/{application_id}"),
            &serde_json::to_vec(&json!({ "name": format!("{}-renamed", h.run) }))
                .expect("serialize oauth application update"),
            "application/json",
            &[
                (header::AUTHORIZATION.as_str(), bearer.clone()),
                (header::ACCEPT.as_str(), "application/json".into()),
            ],
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["name"],
        format!("{}-renamed", h.run),
        "oauth application update did not persist the new name"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "delete oauth application",
            "DELETE",
            &format!("/id/oauth/applications/{application_id}"),
            b"",
            "",
            &[
                (header::AUTHORIZATION.as_str(), bearer.clone()),
                (header::ACCEPT.as_str(), "application/json".into()),
            ],
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!({}),
        "oauth application delete does not return an empty object"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "read deleted oauth application",
            "GET",
            &format!("/id/oauth/applications/{application_id}"),
            b"",
            "",
            &[
                (header::AUTHORIZATION.as_str(), bearer.clone()),
                (header::ACCEPT.as_str(), "application/json".into()),
            ],
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    steps.push(step);

    // Full authorization-code exchange and refresh through the token route.
    let grant = h
        .store
        .create_oauth_access_grant(&pivotal.id, application.id, redirect, "read", 300)
        .await
        .expect("create oauth grant");
    let step = h
        .send_anon(
            "oauth exchange authorization code",
            "POST",
            "/id/oauth/token",
            format!(
                "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&client_secret={}",
                grant.token, redirect, application.uid, application.secret
            )
            .as_bytes(),
            "application/x-www-form-urlencoded",
            &[],
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["token_type"],
        "bearer",
        "authorization-code exchange does not return a bearer token"
    );
    assert_eq!(
        step.json()["scope"],
        "read",
        "authorization-code exchange does not return the granted scope"
    );
    let refresh_token = step.json()["refresh_token"]
        .as_str()
        .expect("refresh token is a string")
        .to_string();
    steps.push(step);

    let step = h
        .send_anon(
            "oauth refresh access token",
            "POST",
            "/id/oauth/token",
            format!(
                "grant_type=refresh_token&refresh_token={refresh_token}&client_id={}&client_secret={}",
                application.uid, application.secret
            )
            .as_bytes(),
            "application/x-www-form-urlencoded",
            &[],
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json()["token_type"],
        "bearer",
        "refresh exchange does not return a bearer token"
    );
    steps.push(step);

    let step = h
        .send_anon(
            "oauth revoke refresh token",
            "POST",
            "/id/oauth/revoke",
            format!(
                "token={refresh_token}&client_id={}&client_secret={}",
                application.uid, application.secret
            )
            .as_bytes(),
            "application/x-www-form-urlencoded",
            &[],
        )
        .await
        .expect_ok();
    steps.push(step);

    let step = h
        .send_anon(
            "oauth reuse revoked refresh token",
            "POST",
            "/id/oauth/token",
            format!(
                "grant_type=refresh_token&refresh_token={refresh_token}&client_id={}&client_secret={}",
                application.uid, application.secret
            )
            .as_bytes(),
            "application/x-www-form-urlencoded",
            &[],
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        step.json()["error"],
        "invalid_grant",
        "reusing a revoked refresh token does not return invalid_grant"
    );
    steps.push(step);

    steps
}

fn filter_oauth_applications(value: &Value, prefix: &str) -> Value {
    // Preserve the server's order: both backends list by allocation order, so
    // filtering must not hide a real ordering difference.
    Value::Array(
        value
            .as_array()
            .expect("oauth application list")
            .iter()
            .filter(|application| {
                application["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with(prefix))
            })
            .cloned()
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Scenario: license, status and stats
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "one ordered HTTP transcript; the recorded step order is what the parity check compares"
)]
async fn scenario_ops(h: &Harness) -> Vec<Step> {
    let org = h.org();
    let mut steps = Vec::new();

    let before_license = h
        .send("license baseline", "GET", "/license", b"", "pivotal")
        .await
        .expect_ok();
    let before_license_nodes = before_license.json()["node_count"]
        .as_u64()
        .expect("license node_count is an integer");
    let before_license_limit = before_license.json()["limit_exceeded"]
        .as_bool()
        .expect("license limit_exceeded is a bool");
    let before_license_node_license = before_license.json()["node_license"]
        .as_u64()
        .expect("license node_license is an integer");
    assert_eq!(
        before_license_limit,
        before_license_nodes > before_license_node_license,
        "license limit_exceeded does not follow from node_count and node_license"
    );
    steps.push(before_license.map_json(|value| {
        json!({
            "limit_exceeded": value["limit_exceeded"],
            "node_license": value["node_license"],
            "node_count_present": value["node_count"].is_u64(),
            "upgrade_url": value["upgrade_url"],
        })
    }));

    let before_stats = h
        .send(
            "stats baseline",
            "GET",
            "/_stats?format=json",
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    let before_stats_nodes = before_stats.json()["nodes"]
        .as_u64()
        .expect("stats nodes is an integer");
    assert!(
        before_stats.json()["uptime_seconds"].is_u64(),
        "stats do not report integer uptime_seconds: {}",
        before_stats.json()
    );
    assert!(
        before_stats.json()["requests"]["total"].is_u64(),
        "stats do not report an integer request total: {}",
        before_stats.json()
    );
    steps.push(before_stats.map_json(|value| {
        json!({
            "uptime_seconds": "<seconds>",
            "requests": {
                "total": "<count>",
                "responses": {
                    "2xx": "<count>",
                    "4xx": "<count>",
                    "5xx": "<count>",
                },
                "authentication_failures": "<count>",
            },
            "maintenance": value["maintenance"],
            "nodes_present": value["nodes"].is_u64(),
        })
    }));

    steps.push(create_org(h, &org).await);
    for node in ["web1", "web2", "web3"] {
        steps.push(create_node(h, &org, node, "_default").await);
    }

    let step = h
        .send("license after nodes", "GET", "/license", b"", "pivotal")
        .await
        .expect_ok();
    let after_license_nodes = step.json()["node_count"]
        .as_u64()
        .expect("license node_count is an integer");
    assert_eq!(
        after_license_nodes,
        before_license_nodes + 3,
        "license node_count does not grow with the three created nodes"
    );
    let node_license = step.json()["node_license"]
        .as_u64()
        .expect("license node_license is an integer");
    let limit_exceeded = after_license_nodes > node_license;
    assert_eq!(
        step.json()["limit_exceeded"],
        limit_exceeded,
        "license limit_exceeded does not follow from node_count and node_license"
    );
    let after_license_nodes_u64 = after_license_nodes;
    steps.push(step.map_json(|value| {
        json!({
            "limit_exceeded": limit_exceeded,
            "node_license": value["node_license"],
            "node_count_delta": after_license_nodes_u64 - before_license_nodes,
            "upgrade_url": value["upgrade_url"],
        })
    }));

    let step = h
        .send(
            "stats after nodes",
            "GET",
            "/_stats?format=json",
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    let after_stats_nodes = step.json()["nodes"]
        .as_u64()
        .expect("stats nodes is an integer");
    assert_eq!(
        after_stats_nodes,
        before_stats_nodes + 3,
        "stats node count does not grow with the three created nodes"
    );
    assert!(
        step.json()["uptime_seconds"].is_u64(),
        "stats do not report integer uptime_seconds: {}",
        step.json()
    );
    assert!(
        step.json()["requests"]["total"].is_u64(),
        "stats do not report an integer request total: {}",
        step.json()
    );
    steps.push(step.map_json(|value| {
        json!({
            "uptime_seconds": "<seconds>",
            "requests": {
                "total": "<count>",
                "responses": {
                    "2xx": "<count>",
                    "4xx": "<count>",
                    "5xx": "<count>",
                },
                "authentication_failures": "<count>",
            },
            "maintenance": value["maintenance"],
            "nodes_delta": after_stats_nodes - before_stats_nodes,
        })
    }));

    let step = h
        .send(
            "stats prometheus",
            "GET",
            "/_stats?format=prometheus",
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    let pool_gauges = step
        .body_text()
        .contains("microwave_server_db_pool_connections{state=\"idle\"}");
    assert_eq!(
        pool_gauges,
        h.cleanup_guard.postgres_url.is_some(),
        "prometheus pool gauges do not match the backend (only PostgreSQL has a pool)"
    );
    let step = step.map_text(prometheus_metrics);
    assert!(
        step.json()["microwave_server_nodes"].is_string(),
        "prometheus output is missing the node gauge: {}",
        step.json()
    );
    assert!(
        step.json()["microwave_server_requests_total"].is_string(),
        "prometheus output is missing the request counter: {}",
        step.json()
    );
    steps.push(step);

    let step = h
        .send("server status", "GET", "/_status", b"", "pivotal")
        .await
        .expect_ok();
    assert_eq!(
        step.json()["status"],
        "pong",
        "server status does not report pong"
    );
    assert_eq!(
        step.json()["indexing"]["mode"],
        "embedded",
        "server status does not report the embedded indexer"
    );
    steps.push(step);

    let step = h
        .send(
            "server api version",
            "GET",
            "/server_api_version",
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    steps.push(step);

    steps
}

// ---------------------------------------------------------------------------
// Scenario: internal identifiers, validation, controls and env/role reads
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "one ordered HTTP transcript; the recorded step order is what the parity check compares"
)]
async fn scenario_internal_compat(h: &Harness) -> Vec<Step> {
    let org = h.org();
    let mut steps = vec![create_org(h, &org).await];

    // Node identifiers.
    steps.push(create_node(h, &org, "web1", "_default").await);
    let step = h
        .send(
            "node identifiers",
            "GET",
            &format!("/organizations/{org}/nodes/web1/_identifiers"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    let json = step.json();
    for key in ["id", "authz_id", "org_id"] {
        let value = json[key].as_str().expect("identifier is a string");
        assert_eq!(value.len(), 32, "{key} is a 32-character id");
        assert!(
            value.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{key} is not hexadecimal: {value}"
        );
    }
    steps.push(step.map_json(|_| json!({ "id": "<id>", "authz_id": "<id>", "org_id": "<id>" })));

    let step = h
        .send(
            "missing node identifiers",
            "GET",
            &format!("/organizations/{org}/nodes/missing/_identifiers"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    assert_eq!(
        step.json(),
        &json!({ "error": ["No such 'nodes': 'missing'."] }),
        "missing node identifiers do not return the not-found error"
    );
    steps.push(step);

    let step = h
        .send(
            "unsupported identifiers type",
            "GET",
            &format!("/organizations/{org}/search/bad_object/_identifiers"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    assert_eq!(
        step.json(),
        &json!({ "error": ["Unsupported object type: 'search'."] }),
        "identifiers on a search path do not return the unsupported-type error"
    );
    steps.push(step);

    // Environments and a role with per-environment run lists.
    for environment in ["prod", "undeclared"] {
        let body = json!({ "name": environment, "cookbook_versions": {} });
        steps.push(
            h.send(
                "create environment for roles",
                "POST",
                &format!("/organizations/{org}/environments"),
                &serde_json::to_vec(&body).expect("serialize test request body"),
                "pivotal",
            )
            .await
            .expect_status(StatusCode::CREATED),
        );
    }
    let role = json!({
        "name": "envy",
        "run_list": ["recipe[base]"],
        "env_run_lists": { "prod": ["recipe[prod]"], "ghost": [] },
    });
    steps.push(
        h.send(
            "create role with env run lists",
            "POST",
            &format!("/organizations/{org}/roles"),
            &serde_json::to_vec(&role).expect("serialize role document"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED),
    );

    let step = h
        .send(
            "role environments",
            "GET",
            &format!("/organizations/{org}/roles/envy/environments"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!(["_default", "ghost", "prod"]),
        "role environment list does not merge the declared and default environments"
    );
    steps.push(step);

    for (label, path, expected) in [
        (
            "role default run list",
            format!("/organizations/{org}/roles/envy/environments/_default"),
            json!({ "run_list": ["recipe[base]"] }),
        ),
        (
            "role environment run list",
            format!("/organizations/{org}/roles/envy/environments/prod"),
            json!({ "run_list": ["recipe[prod]"] }),
        ),
        (
            "role environment without run list",
            format!("/organizations/{org}/roles/envy/environments/undeclared"),
            json!({ "run_list": null }),
        ),
        (
            "environment role default run list",
            format!("/organizations/{org}/environments/_default/roles/envy"),
            json!({ "run_list": ["recipe[base]"] }),
        ),
        (
            "environment role run list",
            format!("/organizations/{org}/environments/prod/roles/envy"),
            json!({ "run_list": ["recipe[prod]"] }),
        ),
    ] {
        let step = h
            .send(label, "GET", &path, b"", "pivotal")
            .await
            .expect_ok();
        assert_eq!(step.json(), &expected, "{label}");
        steps.push(step);
    }

    for (label, path, message) in [
        (
            "role environments missing role",
            format!("/organizations/{org}/roles/missing/environments"),
            "Cannot load role missing",
        ),
        (
            "role environment missing environment",
            format!("/organizations/{org}/roles/envy/environments/missing"),
            "Cannot load environment missing",
        ),
        (
            "role environment nonexistent declared environment",
            format!("/organizations/{org}/roles/envy/environments/ghost"),
            "Cannot load environment ghost",
        ),
        (
            "environment role missing role",
            format!("/organizations/{org}/environments/prod/roles/missing"),
            "Cannot load role missing",
        ),
        (
            "environment role missing environment",
            format!("/organizations/{org}/environments/missing/roles/envy"),
            "Cannot load environment missing",
        ),
    ] {
        let step = h
            .send(label, "GET", &path, b"", "pivotal")
            .await
            .expect_status(StatusCode::NOT_FOUND);
        assert_eq!(step.json(), &json!({ "error": [message] }), "{label}");
        steps.push(step);
    }

    // Signed-request validation. The signature belongs to `/nodes`, while the
    // request is sent to the validation path with an empty body. The signature
    // is still bound to the actual (empty) body.
    for method in ["GET", "POST", "PUT", "DELETE"] {
        let step = h
            .send_signed_path(
                "validate signature",
                method,
                &format!("/organizations/{org}/validate/organizations/{org}/nodes"),
                &format!("/organizations/{org}/nodes"),
                b"",
                "pivotal",
            )
            .await
            .expect_ok();
        assert_eq!(
            step.json(),
            &json!({ "requestor_name": "pivotal", "requestor_type": "user" }),
            "validation of the signed {method} request does not return the signer"
        );
        steps.push(step);
    }

    let step = h
        .send_signed_path_with_mismatched_body(
            "validate mismatched body",
            "POST",
            &format!("/organizations/{org}/validate/organizations/{org}/nodes"),
            &format!("/organizations/{org}/nodes"),
            br#"{"foo":"bar"}"#,
            "pivotal",
        )
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    steps.push(step);

    let step = h
        .send_signed_path(
            "validate wrong path",
            "POST",
            &format!("/organizations/{org}/validate/dog"),
            &format!("/organizations/{org}/nodes"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::UNAUTHORIZED);
    steps.push(step);

    // Analytics controls are gone for every method.
    for method in ["POST", "GET"] {
        let step = h
            .send(
                "controls gone",
                method,
                &format!("/organizations/{org}/controls"),
                b"",
                "pivotal",
            )
            .await
            .expect_status(StatusCode::GONE);
        assert_eq!(
            step.json(),
            &json!({ "error": "Resource gone, analytics is no longer supported by Chef Server" }),
            "controls are not reported as gone for {method}"
        );
        steps.push(step);
    }

    // Environment recipes read the best matching cookbook version.
    let constraint = json!({
        "name": "recipes_env",
        "cookbook_versions": { "apache": "= 1.0.0" },
    });
    steps.push(
        h.send(
            "create recipes environment",
            "POST",
            &format!("/organizations/{org}/environments"),
            &serde_json::to_vec(&constraint).expect("serialize environment document"),
            "pivotal",
        )
        .await
        .expect_status(StatusCode::CREATED),
    );

    let org_id = h
        .store
        .find_org(&org)
        .await
        .expect("find org for cookbook seed")
        .expect("org exists")
        .id;
    let creator = h
        .store
        .find_user("pivotal")
        .await
        .expect("find pivotal for cookbook seed")
        .expect("pivotal exists")
        .authz_id;
    for (name, version, recipes) in [
        ("apache", "1.0.0", vec!["default", "one"]),
        ("apache", "2.0.0", vec!["default", "two"]),
        ("nginx", "1.0.0", vec!["default"]),
    ] {
        let files: Vec<Value> = recipes
            .iter()
            .map(|recipe| json!({ "name": format!("recipes/{recipe}.rb") }))
            .collect();
        let manifest = json!({
            "name": format!("{name}-{version}"),
            "cookbook_name": name,
            "version": version,
            "json_class": "Chef::CookbookVersion",
            "chef_type": "cookbook_version",
            "frozen?": false,
            "all_files": files,
            "metadata": { "name": name, "version": version },
        });
        h.store
            .create_cookbook_version(
                &org_id,
                name,
                version,
                &serde_json::to_string(&manifest).expect("serialize seeded cookbook manifest"),
                &[],
                Frozen::No,
                &creator,
            )
            .await
            .expect("seed cookbook version");
    }

    let step = h
        .send(
            "environment recipes",
            "GET",
            &format!("/organizations/{org}/environments/recipes_env/recipes"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!(["apache", "apache::one", "nginx"]),
        "recipes environment does not honour the cookbook version constraint"
    );
    steps.push(step);

    let step = h
        .send(
            "default environment recipes",
            "GET",
            &format!("/organizations/{org}/environments/_default/recipes"),
            b"",
            "pivotal",
        )
        .await
        .expect_ok();
    assert_eq!(
        step.json(),
        &json!(["apache", "apache::two", "nginx"]),
        "default environment recipes do not use the newest cookbook version"
    );
    steps.push(step);

    let step = h
        .send(
            "missing environment recipes",
            "GET",
            &format!("/organizations/{org}/environments/missing/recipes"),
            b"",
            "pivotal",
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
    assert_eq!(
        step.json(),
        &json!({ "error": ["Cannot load environment missing"] }),
        "recipes for a missing environment do not return the load error"
    );
    steps.push(step);

    steps
}

// ---------------------------------------------------------------------------
// Test registration
// ---------------------------------------------------------------------------

/// Scenarios run one at a time so global observability endpoints such as
/// `/license` and `/_stats` see a stable node count while they are compared.
static PARITY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

macro_rules! parity_test {
    ($test:ident, $scenario:ident) => {
        #[tokio::test]
        async fn $test() {
            let _guard = PARITY_LOCK.lock().await;
            let run = unique_run();
            let sqlite = Harness::sqlite(run.clone());
            let sqlite_steps = $scenario(&sqlite).await;

            let Some(postgres) = Harness::postgres(run).await else {
                eprintln!(
                    "SKIP: PostgreSQL half of {}; SQLite scenario passed",
                    stringify!($test)
                );
                sqlite.cleanup().await;
                return;
            };
            let postgres_steps = $scenario(&postgres).await;
            compare_transcripts(stringify!($test), &sqlite_steps, &postgres_steps);

            sqlite.cleanup().await;
            postgres.cleanup().await;
        }
    };
}

parity_test!(identity_users_orgs_clients_keys_match, scenario_identity);
parity_test!(
    objects_nodes_roles_environments_data_bags_search_match,
    scenario_objects
);
parity_test!(
    internal_identifiers_validate_controls_environment_roles_match,
    scenario_internal_compat
);
parity_test!(groups_containers_match, scenario_groups_containers);
parity_test!(
    content_sandboxes_cookbooks_artifacts_depsolver_match,
    scenario_content
);
parity_test!(policies_policy_groups_acls_match, scenario_policies_acls);
parity_test!(membership_invitations_match, scenario_membership);
parity_test!(oauth_surface_matches, scenario_oauth);
parity_test!(license_status_stats_match, scenario_ops);
