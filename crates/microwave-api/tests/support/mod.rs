#![allow(
    dead_code,
    reason = "shared by every integration test binary, each of which uses only a subset"
)]

use axum::body::Body;
use axum::http::Request;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use microwave_api::{router, AppState};
use microwave_config::Config;
use microwave_crypto::{generate_rsa_keypair, sign_request, CanonicalRequest, SignVersion};
use microwave_objectstore::{LocalObjectStore, ObjectStore};
use microwave_store::{ActorType, Admin, Org, SqliteStore, User};
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

pub(crate) const PRIVATE_KEY: &str =
    include_str!("../../../microwave-crypto/tests/fixtures/test_key.pem");
pub(crate) const PUBLIC_KEY: &str =
    include_str!("../../../microwave-crypto/tests/fixtures/test_key_pub.pem");

pub(crate) mod mock_opensearch;

pub(crate) fn state_with_pivotal() -> AppState {
    state_with_config(Config::default())
}

/// Build state for most tests with background key generation disabled.
///
/// Integration tests create many app states; pre-generating RSA keys in every
/// one of them would make the suite needlessly slow. API paths still generate
/// on demand, and tests that exercise the cache use [`state_with_keygen`].
pub(crate) fn state_with_config(mut config: Config) -> AppState {
    disable_keygen(&mut config);
    build_state(config)
}

/// Build state that keeps the keygen cache settings from `config`.
pub(crate) fn state_with_keygen(config: Config) -> AppState {
    build_state(config)
}

/// Disable background/pre-generated key generation for test fixtures that do
/// not exercise the cache. API paths still fall back to on-demand generation.
pub(crate) fn disable_keygen(config: &mut Config) {
    config.keygen.size = 0;
    config.keygen.workers = 0;
    config.keygen.warm_up = false;
}

fn build_state(mut config: Config) -> AppState {
    let store = Arc::new(SqliteStore::open_in_memory().expect("open in-memory SQLite store"));
    let user = store
        .create_user(
            "pivotal",
            "pivotal@example.com",
            "bcrypt",
            "h",
            "s",
            Admin::Yes,
        )
        .expect("create pivotal user");
    store
        .add_actor_key(&user.id, ActorType::User, "default", PUBLIC_KEY)
        .expect("add pivotal actor key");
    // Mirror the bootstrap's platform ACL graph; `create_user` seeds the
    // `users` container, and organization creation needs its sibling.
    store
        .ensure_global_container("organizations")
        .expect("ensure organizations container");
    config
        .object_store
        .secret
        .get_or_insert_with(|| "test-secret".into());
    let secret = config
        .object_store
        .secret
        .clone()
        .expect("object-store secret inserted above");
    let scheme = if config.server.tls.is_enabled() {
        "https"
    } else {
        "http"
    };
    let object_store: Arc<dyn ObjectStore + Send + Sync> = Arc::new(LocalObjectStore::new(
        std::env::temp_dir().join(format!("mw-test-{}", Uuid::new_v4())),
        &secret,
        format!("{scheme}://{}", config.server.bind),
    ));
    AppState::from_sqlite(store, Arc::new(config), object_store).expect("build app state")
}

pub(crate) fn app(state: AppState) -> axum::Router {
    router(state)
}

static WEBUI_KEYPAIR: OnceLock<(String, String)> = OnceLock::new();

/// A keypair distinct from the shared test key, generated once per test binary.
pub(crate) fn webui_keypair() -> &'static (String, String) {
    WEBUI_KEYPAIR.get_or_init(|| generate_rsa_keypair().expect("generate webui keypair"))
}

/// State with `auth.webui_key = true` and the matching public key loaded.
pub(crate) fn state_with_webui_key() -> AppState {
    let mut config = Config::default();
    config.auth.webui_key = true;
    state_with_config(config).with_webui_key(webui_keypair().1.clone())
}

/// State with `auth.webui_key = true` but no loaded public key.
pub(crate) fn state_with_webui_key_missing() -> AppState {
    let mut config = Config::default();
    config.auth.webui_key = true;
    state_with_config(config)
}

/// Add a user with the shared test key and a default profile derived from the
/// username. The `admin` flag is global metadata; organization-level admin
/// behavior is driven by org group membership.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the flag is the store's global-admin argument and every existing caller passes a literal"
)]
pub(crate) fn add_user(state: &AppState, username: &str, email: &str, admin: bool) -> User {
    let user = state
        .sqlite()
        .create_user(username, email, "bcrypt", "h", "s", Admin::from(admin))
        .expect("create test user");
    state
        .sqlite()
        .add_actor_key(&user.id, ActorType::User, "default", PUBLIC_KEY)
        .expect("add test user actor key");
    user
}

pub(crate) async fn add_org(state: &AppState, name: &str) -> Org {
    let creator = state
        .sqlite()
        .find_user("pivotal")
        .expect("look up pivotal")
        .expect("pivotal exists");
    microwave_authz::create_organization(
        state.sqlite(),
        name,
        name,
        &creator.id,
        &creator.authz_id,
        None,
    )
    .await
    .expect("create test organization")
}

pub(crate) fn associate(state: &AppState, org: &Org, user: &User) {
    state
        .sqlite()
        .add_user_to_org(&org.id, &user.id)
        .expect("associate user with organization");
}

pub(crate) fn signed_request(
    method: &str,
    path: &str,
    body: &[u8],
    version: SignVersion,
    user_id: &str,
) -> Request<Body> {
    signed_request_with_key_and_api_version(method, path, body, version, user_id, PRIVATE_KEY, "2")
}

pub(crate) fn signed_request_with_api_version(
    method: &str,
    path: &str,
    body: &[u8],
    version: SignVersion,
    user_id: &str,
    api_version: &str,
) -> Request<Body> {
    signed_request_with_key_and_api_version(
        method,
        path,
        body,
        version,
        user_id,
        PRIVATE_KEY,
        api_version,
    )
}

pub(crate) fn signed_request_with_key(
    method: &str,
    path: &str,
    body: &[u8],
    version: SignVersion,
    user_id: &str,
    private_key: &str,
) -> Request<Body> {
    signed_request_with_key_and_api_version(method, path, body, version, user_id, private_key, "2")
}

fn signed_request_with_key_and_api_version(
    method: &str,
    path: &str,
    body: &[u8],
    version: SignVersion,
    user_id: &str,
    private_key: &str,
    api_version: &str,
) -> Request<Body> {
    signed_request_with_key_api_version_and_signed_path(
        method,
        path,
        path,
        body,
        body,
        version,
        user_id,
        private_key,
        api_version,
    )
}

/// Sign a request for a path other than the URI it is sent to.
///
/// The signature validation endpoint (`/organizations/:org/validate/*`) is
/// signed for the real resource path, not for the validation URL.
pub(crate) fn signed_request_with_signed_path(
    method: &str,
    path: &str,
    signed_path: &str,
    body: &[u8],
    version: SignVersion,
    user_id: &str,
) -> Request<Body> {
    signed_request_with_key_api_version_and_signed_path(
        method,
        path,
        signed_path,
        body,
        body,
        version,
        user_id,
        PRIVATE_KEY,
        "2",
    )
}

/// Sign `signed_body` and `signed_path` but send `body` to `path`.
///
/// Used to prove that signatures are bound to the body actually sent: the
/// validation endpoint must reject a valid signature for another body.
pub(crate) fn signed_request_with_signed_path_and_body(
    method: &str,
    path: &str,
    signed_path: &str,
    signed_body: &[u8],
    body: &[u8],
    version: SignVersion,
    user_id: &str,
) -> Request<Body> {
    signed_request_with_key_api_version_and_signed_path(
        method,
        path,
        signed_path,
        signed_body,
        body,
        version,
        user_id,
        PRIVATE_KEY,
        "2",
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "single signing primitive behind the smaller wrappers; splitting it would duplicate the header assembly"
)]
fn signed_request_with_key_api_version_and_signed_path(
    method: &str,
    path: &str,
    signed_path: &str,
    signed_body: &[u8],
    body: &[u8],
    version: SignVersion,
    user_id: &str,
    private_key: &str,
    api_version: &str,
) -> Request<Body> {
    let canonical_path = signed_path.split('?').next().unwrap_or(signed_path);
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let request = CanonicalRequest {
        method,
        path: canonical_path,
        body: signed_body,
        user_id,
        timestamp: &timestamp,
        api_version: Some(api_version),
        version,
    };
    let signed = sign_request(private_key, &request).expect("sign test request");
    let sign = match version {
        SignVersion::V1_0 => "algorithm=sha1;version=1.0;",
        SignVersion::V1_1 => "algorithm=sha1;version=1.1;",
        SignVersion::V1_3 => "algorithm=sha256;version=1.3;",
    };
    let encoded = STANDARD.encode(signed.signature);
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    for (name, value) in [
        ("x-ops-sign", sign.to_string()),
        ("x-ops-userid", user_id.to_string()),
        ("x-ops-timestamp", signed.timestamp),
        ("x-ops-content-hash", signed.content_hash),
        ("x-ops-server-api-version", api_version.to_string()),
    ] {
        builder = builder.header(name, value);
    }
    for (index, chunk) in encoded.as_bytes().chunks(60).enumerate() {
        builder = builder.header(
            format!("x-ops-authorization-{}", index + 1),
            String::from_utf8(chunk.to_vec()).expect("authorization chunks are base64 ASCII"),
        );
    }
    builder
        .body(Body::from(body.to_vec()))
        .expect("build test request")
}

/// Read a response body without interpreting it, for tests that care about the
/// exact bytes the server sends.
pub(crate) async fn response_bytes(response: axum::response::Response) -> Vec<u8> {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read response body")
        .to_vec()
}

pub(crate) async fn response_json(response: axum::response::Response) -> serde_json::Value {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read response body");
    serde_json::from_slice(&body).expect("response body is JSON")
}

#[derive(Clone, Default)]
pub(crate) struct RecordingMailer {
    pub messages: Arc<std::sync::Mutex<Vec<microwave_mail::MailMessage>>>,
    pub enabled: bool,
    pub fail: bool,
}

#[async_trait::async_trait]
impl microwave_mail::Mailer for RecordingMailer {
    fn is_enabled(&self) -> bool {
        self.enabled
    }
    async fn send(
        &self,
        message: &microwave_mail::MailMessage,
    ) -> Result<(), microwave_mail::MailError> {
        if self.fail {
            return Err(microwave_mail::MailError::Transport("test failure".into()));
        }
        self.messages
            .lock()
            .expect("recording mailer mutex")
            .push(message.clone());
        Ok(())
    }
}
