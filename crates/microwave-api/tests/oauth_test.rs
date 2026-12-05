//! The oc-id surface: sign-in, token exchange, authorized applications and the
//! browser-facing pages.

mod support;

use axum::body::Body;
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::Router;
use microwave_api::AppState;
use microwave_crypto::hash_password;
use microwave_store::{ActorType, Admin, Confidential, RefreshToken, SqliteStore, UserPatch};
use serde_json::Value;
use std::sync::Arc;
use tower::ServiceExt;

const PASSWORD: &str = "secret-password";

/// Whether the key-generation cache is warmed during fixture setup.
#[derive(Clone, Copy)]
enum WarmUp {
    /// Warm the cache synchronously so a test can take a keypair from it.
    Warm,
    /// Leave the cache empty.
    Cold,
}

struct Fixture {
    state: AppState,
    admin_id: String,
}

async fn fixture() -> Fixture {
    fixture_with_keygen(0, 0, WarmUp::Cold).await
}

async fn fixture_with_keygen(size: usize, workers: usize, warm_up: WarmUp) -> Fixture {
    let store = Arc::new(SqliteStore::open_in_memory().expect("the in-memory sqlite store opens"));
    let hash = hash_password(PASSWORD).expect("the fixture password hashes");
    let admin = store
        .create_user(
            "admin",
            "admin@example.com",
            &hash.hash_type,
            &hash.hash,
            &hash.salt,
            Admin::Yes,
        )
        .expect("the admin fixture user is created");
    let alice = store
        .create_user(
            "alice",
            "alice@example.com",
            &hash.hash_type,
            &hash.hash,
            &hash.salt,
            Admin::No,
        )
        .expect("the alice fixture user is created");
    store
        .add_actor_key(&admin.id, ActorType::User, "default", support::PUBLIC_KEY)
        .expect("the admin public key is attached");
    store
        .add_actor_key(&alice.id, ActorType::User, "default", support::PUBLIC_KEY)
        .expect("the alice public key is attached");
    let org = microwave_authz::create_organization(
        store.as_ref(),
        "acme",
        "Acme Corp",
        &admin.id,
        &admin.authz_id,
        None,
    )
    .await
    .expect("the acme fixture organization is created");
    store
        .add_user_to_org(&org.id, &alice.id)
        .expect("alice joins the acme fixture organization");

    let mut config = microwave_config::Config::default();
    support::disable_keygen(&mut config);
    config.keygen.size = size;
    config.keygen.workers = workers;
    config.keygen.warm_up = matches!(warm_up, WarmUp::Warm);
    config.auth.password_reset_token_in_response = true;
    config.object_store.secret = Some("test".into());
    let object_store: Arc<dyn microwave_objectstore::ObjectStore + Send + Sync> =
        Arc::new(microwave_objectstore::LocalObjectStore::new(
            std::env::temp_dir().join("mw-oauth-test"),
            "test",
            "http://0.0.0.0:8000",
        ));

    Fixture {
        state: AppState::from_sqlite(store, Arc::new(config), object_store)
            .expect("the test state builds from the sqlite store"),
        admin_id: admin.id,
    }
}

fn app(fixture: &Fixture) -> Router {
    support::app(fixture.state.clone())
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    content_type: &str,
    headers: &[(&str, String)],
) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, content_type);
    for (name, value) in headers {
        builder = builder.header(
            *name,
            HeaderValue::from_str(value).expect("the test header value is valid"),
        );
    }
    if matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
        builder = builder
            .header(header::HOST, "0.0.0.0:8000")
            .header(header::ORIGIN, "http://0.0.0.0:8000");
    }
    app.clone()
        .oneshot(
            builder
                .body(Body::from(body.to_string()))
                .expect("the request builder accepts the body"),
        )
        .await
        .expect("the router handles the request")
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body can be collected");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body can be collected");
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Extract the value of the `csrf-token` meta tag using the same shape Pedant
/// scrapes: `<meta name="csrf-token" content="..." />`.
fn csrf_token_from(html: &str) -> String {
    let marker = "<meta name=\"csrf-token\" content=\"";
    let start = html.find(marker).expect("csrf meta tag") + marker.len();
    let rest = &html[start..];
    let end = rest.find('"').expect("csrf token terminator");
    rest[..end].to_string()
}

/// GET /id/signin exactly like Pedant: scrape the pre-session cookie and the
/// CSRF token from the page.
async fn signin_page(app: &Router) -> (String, String, String) {
    let response = request(
        app,
        "GET",
        "/id/signin",
        "",
        "",
        &[("accept", "text/html".to_string())],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the signin page must answer 200"
    );
    let cookie = cookie_from(&response);
    let html = body_text(response).await;
    let token = csrf_token_from(&html);
    assert_ne!(token, "", "the signin page carries a CSRF token");
    (cookie, token, html)
}

/// Complete Pedant's sign-in helper: GET the form, then POST the credentials
/// and CSRF token to the callback route. Returns the authenticated cookie.
async fn pedant_signin(app: &Router, username: &str, password: &str) -> String {
    let (pre_session, token, _) = signin_page(app).await;
    let body = format!(
        "username={username}&password={password}&authenticity_token={token}&commit=Sign+In"
    );
    let response = request(
        app,
        "POST",
        "/id/auth/chef/callback",
        &body,
        "application/x-www-form-urlencoded",
        &[(header::COOKIE.as_str(), pre_session)],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "sign-in should redirect"
    );
    cookie_from(&response)
}

fn cookie_from(response: &axum::response::Response) -> String {
    response
        .headers()
        .get(header::SET_COOKIE)
        .expect("the response sets a cookie")
        .to_str()
        .expect("the session cookie is valid ASCII")
        .split(';')
        .next()
        .expect("the cookie header carries a name/value pair")
        .to_string()
}

async fn sign_in(
    app: &Router,
    username: &str,
    password: &str,
) -> (StatusCode, axum::response::Response) {
    let body = format!("username={username}&password={password}");
    let response = request(
        app,
        "POST",
        "/id/sessions",
        &body,
        "application/x-www-form-urlencoded",
        &[("accept", "application/json".to_string())],
    )
    .await;
    let status = response.status();
    (status, response)
}

fn admin_bearer(fixture: &Fixture) -> String {
    let application = fixture
        .state
        .sqlite()
        .create_oauth_application(
            "Bootstrap",
            "https://bootstrap.example/cb",
            "read",
            Confidential::Yes,
        )
        .expect("the bootstrap oauth application is created");
    fixture
        .state
        .sqlite()
        .create_oauth_access_token(
            &fixture.admin_id,
            application.id,
            "read",
            Some(3600),
            RefreshToken::Omit,
        )
        .expect("the bootstrap access token is created")
        .token
}

#[tokio::test]
async fn signs_in_with_password_and_reads_profile() {
    let fixture = fixture().await;
    let app = app(&fixture);

    let (status, response) = sign_in(&app, "alice", PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let cookie = cookie_from(&response);
    let signed_in = body_json(response).await;
    assert_eq!(signed_in["username"], "alice");
    assert_ne!(signed_in["session_token"].as_str().unwrap(), "");

    let profile = request(
        &app,
        "GET",
        "/id/profile",
        "",
        "",
        &[
            ("accept", "application/json".to_string()),
            (header::COOKIE.as_str(), cookie),
        ],
    )
    .await;
    assert_eq!(profile.status(), StatusCode::OK);
    let profile = body_json(profile).await;
    assert_eq!(profile["username"], "alice");
    assert_eq!(profile["email"], "alice@example.com");
    assert!(profile["public_key"]
        .as_str()
        .unwrap()
        .contains("BEGIN PUBLIC KEY"));
}

#[tokio::test]
async fn rejects_invalid_credentials_and_unauthenticated_access() {
    let fixture = fixture().await;
    let app = app(&fixture);

    let (status, response) = sign_in(&app, "alice", "wrong-password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(response).await["error"], "unauthorized");

    for path in ["/id/v1/me", "/id/v1/me/organizations", "/id/v1/users/alice"] {
        let response = request(&app, "GET", path, "", "", &[]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }

    let response = request(&app, "GET", "/id/oauth/applications", "", "", &[]).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn application_management_requires_an_admin() {
    let fixture = fixture().await;
    let app = app(&fixture);

    let (_, alice_session) = sign_in(&app, "alice", PASSWORD).await;
    let alice_cookie = cookie_from(&alice_session);

    let response = request(
        &app,
        "GET",
        "/id/oauth/applications",
        "",
        "",
        &[
            ("accept", "application/json".to_string()),
            (header::COOKIE.as_str(), alice_cookie.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let admin = format!("Bearer {}", admin_bearer(&fixture));
    let create_body = r#"{"name":"Supermarket","redirect_uri":"https://supermarket.example/cb"}"#;
    let response = request(
        &app,
        "POST",
        "/id/oauth/applications",
        create_body,
        "application/json",
        &[
            ("accept", "application/json".to_string()),
            (header::AUTHORIZATION.as_str(), admin.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    let id = created["id"].as_i64().unwrap();
    assert_eq!(created["name"], "Supermarket");
    assert!(created["secret"].as_str().unwrap().len() > 20);

    let response = request(
        &app,
        "GET",
        "/id/oauth/applications",
        "",
        "",
        &[
            ("accept", "application/json".to_string()),
            (header::AUTHORIZATION.as_str(), admin.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let applications = body_json(response).await;
    assert_eq!(applications.as_array().unwrap().len(), 2);

    let update_body = r#"{"name":"Renamed"}"#;
    let response = request(
        &app,
        "PUT",
        &format!("/id/oauth/applications/{id}"),
        update_body,
        "application/json",
        &[
            ("accept", "application/json".to_string()),
            (header::AUTHORIZATION.as_str(), admin.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["name"], "Renamed");

    let response = request(
        &app,
        "DELETE",
        &format!("/id/oauth/applications/{id}"),
        "",
        "",
        &[
            ("accept", "application/json".to_string()),
            (header::AUTHORIZATION.as_str(), admin.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, serde_json::json!({}));
}

#[tokio::test]
async fn authorization_code_token_refresh_and_revoke_flow() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let application = fixture
        .state
        .sqlite()
        .create_oauth_application(
            "Supermarket",
            "https://supermarket.example/cb",
            "read",
            Confidential::Yes,
        )
        .unwrap();

    let (_, session) = sign_in(&app, "alice", PASSWORD).await;
    let cookie = cookie_from(&session);

    let code = authorize_and_read_code(&app, &application, &cookie).await;
    let token = exchange_code_for_token(&app, &application, &code).await;
    assert_authorization_code_is_single_use(&app, &application, &code).await;

    let access_token = token["access_token"]
        .as_str()
        .expect("the token response carries an access token")
        .to_string();
    assert_token_grants_identity(&app, &access_token).await;

    let refresh_token = token["refresh_token"]
        .as_str()
        .expect("the token response carries a refresh token")
        .to_string();
    exercise_refresh_and_revocation(&app, &application, &access_token, &refresh_token).await;
}

/// Grants consent on the authorization page and returns the issued code.
async fn authorize_and_read_code(
    app: &Router,
    application: &microwave_store::OAuthApplication,
    cookie: &str,
) -> String {
    let authorize_path = format!(
        "/id/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&state=abc",
        application.uid, "https://supermarket.example/cb"
    );
    let response = request(
        app,
        "GET",
        &authorize_path,
        "",
        "",
        &[(header::COOKIE.as_str(), cookie.to_string())],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the consent page must answer 200"
    );
    let html = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the consent page body can be collected");
    let consent_page = String::from_utf8_lossy(&html).into_owned();
    assert!(
        consent_page.contains("Authorization Required"),
        "the consent page asks for authorization"
    );
    let consent_csrf = csrf_token_from(&consent_page);

    let body = format!(
        "client_id={}&redirect_uri={}&response_type=code&state=abc&authenticity_token={consent_csrf}",
        application.uid, "https://supermarket.example/cb"
    );
    let response = request(
        app,
        "POST",
        "/id/oauth/authorize",
        &body,
        "application/x-www-form-urlencoded",
        &[(header::COOKIE.as_str(), cookie.to_string())],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "approving consent redirects to the application"
    );
    let location = response
        .headers()
        .get(header::LOCATION)
        .expect("the redirect carries a location")
        .to_str()
        .expect("the redirect location is valid ASCII")
        .to_string();
    assert!(
        location.starts_with("https://supermarket.example/cb?code="),
        "the redirect carries the authorization code, got {location}"
    );
    assert!(
        location.ends_with("&state=abc"),
        "the redirect echoes the state, got {location}"
    );
    location
        .split("code=")
        .nth(1)
        .expect("the redirect carries the code parameter")
        .split('&')
        .next()
        .expect("the code parameter is delimited")
        .to_string()
}

/// Exchanges the authorization code for an access/refresh token pair.
async fn exchange_code_for_token(
    app: &Router,
    application: &microwave_store::OAuthApplication,
    code: &str,
) -> Value {
    let body = format!(
        "grant_type=authorization_code&code={code}&client_id={}&client_secret={}&redirect_uri={}",
        application.uid, application.secret, "https://supermarket.example/cb"
    );
    let response = request(
        app,
        "POST",
        "/id/oauth/token",
        &body,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the code exchange must succeed"
    );
    let token = body_json(response).await;
    assert_eq!(token["token_type"], "bearer", "the token is a bearer token");
    assert_eq!(
        token["scope"], "read",
        "the token carries the granted scope"
    );
    token
}

/// A code is single-use.
async fn assert_authorization_code_is_single_use(
    app: &Router,
    application: &microwave_store::OAuthApplication,
    code: &str,
) {
    let replay = format!(
        "grant_type=authorization_code&code={code}&client_id={}&client_secret={}&redirect_uri={}",
        application.uid, application.secret, "https://supermarket.example/cb"
    );
    let response = request(
        app,
        "POST",
        "/id/oauth/token",
        &replay,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    let body = body_json(response).await;
    assert_eq!(
        body["error"], "invalid_grant",
        "a replayed code is rejected, got {body}"
    );
}

/// The access token reads the profile and organization endpoints of its owner.
async fn assert_token_grants_identity(app: &Router, access_token: &str) {
    let bearer = format!("Bearer {access_token}");
    let response = request(
        app,
        "GET",
        "/id/v1/me",
        "",
        "",
        &[(header::AUTHORIZATION.as_str(), bearer)],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the access token reads /id/v1/me"
    );
    let me = body_json(response).await;
    assert_eq!(me["username"], "alice", "the token belongs to alice");
    assert_eq!(
        me["email"], "alice@example.com",
        "the profile carries the account email"
    );

    let response = request(
        app,
        "GET",
        "/id/v1/me/organizations",
        "",
        "",
        &[(
            header::AUTHORIZATION.as_str(),
            format!("Bearer {access_token}"),
        )],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the access token lists the owner organizations"
    );
    let organizations = body_json(response).await;
    assert_eq!(
        organizations[0]["name"], "acme",
        "alice belongs to the acme organization"
    );

    let response = request(
        app,
        "GET",
        "/id/v1/users/alice",
        "",
        "",
        &[(
            header::AUTHORIZATION.as_str(),
            format!("Bearer {access_token}"),
        )],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the access token reads the owner profile"
    );
    assert_eq!(
        body_json(response).await["username"],
        "alice",
        "the user document belongs to alice"
    );
}

/// Refreshes the token, checks rotation, and revokes the grant in both
/// directions.
async fn exercise_refresh_and_revocation(
    app: &Router,
    application: &microwave_store::OAuthApplication,
    access_token: &str,
    refresh_token: &str,
) {
    let refreshed =
        refresh_and_assert_rotation(app, application, access_token, refresh_token).await;
    revoke_and_assert_dead(app, application, &refreshed).await;
}

/// Refreshing rotates the pair and kills the previous refresh token.
async fn refresh_and_assert_rotation(
    app: &Router,
    application: &microwave_store::OAuthApplication,
    access_token: &str,
    refresh_token: &str,
) -> Value {
    let body = format!(
        "grant_type=refresh_token&refresh_token={refresh_token}&client_id={}&client_secret={}",
        application.uid, application.secret
    );
    let response = request(
        app,
        "POST",
        "/id/oauth/token",
        &body,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "refreshing the token must succeed"
    );
    let refreshed = body_json(response).await;
    let refreshed_token = refreshed["access_token"]
        .as_str()
        .expect("the refreshed response carries an access token");
    assert_ne!(
        refreshed_token, access_token,
        "refreshing rotates the access token"
    );

    // The rotated refresh token is dead.
    let stale = format!(
        "grant_type=refresh_token&refresh_token={refresh_token}&client_id={}&client_secret={}",
        application.uid, application.secret
    );
    let response = request(
        app,
        "POST",
        "/id/oauth/token",
        &stale,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    let body = body_json(response).await;
    assert_eq!(
        body["error"], "invalid_grant",
        "the rotated refresh token is dead, got {body}"
    );
    refreshed
}

/// Revoking the access token kills the token and the refresh token of its
/// grant.
async fn revoke_and_assert_dead(
    app: &Router,
    application: &microwave_store::OAuthApplication,
    refreshed: &Value,
) {
    let refreshed_token = refreshed["access_token"]
        .as_str()
        .expect("the refreshed response carries an access token")
        .to_string();
    let body = format!(
        "token={refreshed_token}&client_id={}&client_secret={}",
        application.uid, application.secret
    );
    let response = request(
        app,
        "POST",
        "/id/oauth/revoke",
        &body,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "revoking the token must succeed"
    );

    let response = request(
        app,
        "GET",
        "/id/v1/me",
        "",
        "",
        &[(
            header::AUTHORIZATION.as_str(),
            format!("Bearer {refreshed_token}"),
        )],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "the revoked access token no longer authenticates"
    );

    // Revoking the access token also kills the refresh token of its grant.
    let revoked_refresh = refreshed["refresh_token"]
        .as_str()
        .expect("the refreshed response carries a refresh token")
        .to_string();
    let body = format!(
        "grant_type=refresh_token&refresh_token={revoked_refresh}&client_id={}&client_secret={}",
        application.uid, application.secret
    );
    let response = request(
        app,
        "POST",
        "/id/oauth/token",
        &body,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    let body = body_json(response).await;
    assert_eq!(
        body["error"], "invalid_grant",
        "revoking the access token kills its refresh token, got {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn authorization_code_is_exchanged_at_most_once_under_concurrency() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let application = fixture
        .state
        .sqlite()
        .create_oauth_application(
            "Concurrent",
            "https://supermarket.example/cb",
            "read",
            Confidential::Yes,
        )
        .unwrap();
    let alice = fixture.state.sqlite().find_user("alice").unwrap().unwrap();
    let grant = fixture
        .state
        .sqlite()
        .create_oauth_access_grant(
            &alice.id,
            application.id,
            "https://supermarket.example/cb",
            "read",
            300,
        )
        .unwrap();
    let body = format!(
        "grant_type=authorization_code&code={}&client_id={}&client_secret={}&redirect_uri={}",
        grant.token, application.uid, application.secret, "https://supermarket.example/cb"
    );

    let mut handles = Vec::new();
    for _ in 0..8 {
        let app = app.clone();
        let body = body.clone();
        handles.push(tokio::spawn(async move {
            request(
                &app,
                "POST",
                "/id/oauth/token",
                &body,
                "application/x-www-form-urlencoded",
                &[],
            )
            .await
            .status()
        }));
    }
    let mut successes = 0;
    for handle in handles {
        if handle.await.unwrap() == StatusCode::OK {
            successes += 1;
        }
    }
    assert_eq!(
        successes, 1,
        "a code must be exchanged at most once under concurrency"
    );
}

#[tokio::test]
async fn expired_authorization_code_is_burned() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let application = fixture
        .state
        .sqlite()
        .create_oauth_application(
            "Expired",
            "https://supermarket.example/cb",
            "read",
            Confidential::Yes,
        )
        .unwrap();
    let alice = fixture.state.sqlite().find_user("alice").unwrap().unwrap();
    let grant = fixture
        .state
        .sqlite()
        .create_oauth_access_grant(
            &alice.id,
            application.id,
            "https://supermarket.example/cb",
            "read",
            0,
        )
        .unwrap();
    let body = format!(
        "grant_type=authorization_code&code={}&client_id={}&client_secret={}&redirect_uri={}",
        grant.token, application.uid, application.secret, "https://supermarket.example/cb"
    );

    for attempt in 0..2 {
        let response = request(
            &app,
            "POST",
            "/id/oauth/token",
            &body,
            "application/x-www-form-urlencoded",
            &[],
        )
        .await;
        assert_eq!(
            body_json(response).await["error"],
            "invalid_grant",
            "attempt {attempt}"
        );
    }
}

#[tokio::test]
async fn wrong_client_does_not_burn_the_code_or_refresh_token() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let owner = fixture
        .state
        .sqlite()
        .create_oauth_application(
            "Owner",
            "https://owner.example/cb",
            "read",
            Confidential::Yes,
        )
        .unwrap();
    let other = fixture
        .state
        .sqlite()
        .create_oauth_application(
            "Other",
            "https://other.example/cb",
            "read",
            Confidential::Yes,
        )
        .unwrap();
    let alice = fixture.state.sqlite().find_user("alice").unwrap().unwrap();
    let grant = fixture
        .state
        .sqlite()
        .create_oauth_access_grant(&alice.id, owner.id, "https://owner.example/cb", "read", 300)
        .unwrap();

    // A different client presenting the code must not consume it.
    let wrong = format!(
        "grant_type=authorization_code&code={}&client_id={}&client_secret={}&redirect_uri={}",
        grant.token, other.uid, other.secret, "https://owner.example/cb"
    );
    let response = request(
        &app,
        "POST",
        "/id/oauth/token",
        &wrong,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(body_json(response).await["error"], "invalid_grant");

    let right = format!(
        "grant_type=authorization_code&code={}&client_id={}&client_secret={}&redirect_uri={}",
        grant.token, owner.uid, owner.secret, "https://owner.example/cb"
    );
    let response = request(
        &app,
        "POST",
        "/id/oauth/token",
        &right,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let token = body_json(response).await;
    let refresh_token = token["refresh_token"].as_str().unwrap().to_string();

    // The same rule holds for refresh tokens.
    let wrong_refresh = format!(
        "grant_type=refresh_token&refresh_token={refresh_token}&client_id={}&client_secret={}",
        other.uid, other.secret
    );
    let response = request(
        &app,
        "POST",
        "/id/oauth/token",
        &wrong_refresh,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(body_json(response).await["error"], "invalid_grant");

    let right_refresh = format!(
        "grant_type=refresh_token&refresh_token={refresh_token}&client_id={}&client_secret={}",
        owner.uid, owner.secret
    );
    let response = request(
        &app,
        "POST",
        "/id/oauth/token",
        &right_refresh,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn rejects_authorization_requests_with_an_unknown_client() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let response = request(
        &app,
        "GET",
        "/id/oauth/authorize?client_id=missing&redirect_uri=https://example.test/cb&response_type=code",
        "",
        "",
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(response).await["error"], "invalid_client");
}

#[tokio::test]
async fn status_is_public_and_matches_the_upstream_shape() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let response = request(&app, "GET", "/id/v1/status", "", "", &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        serde_json::json!({
            "status": "ok",
            "erchef": { "status": "reachable" },
            "postgres": { "status": "reachable" }
        })
    );
}

#[tokio::test]
async fn changes_password_and_regenerates_a_key() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let (_, session) = sign_in(&app, "alice", PASSWORD).await;
    let cookie = cookie_from(&session);

    let body = format!(
        "current_password={PASSWORD}&new_password=new-password&password_confirmation=new-password"
    );
    let response = request(
        &app,
        "PUT",
        "/id/profile/password",
        &body,
        "application/x-www-form-urlencoded",
        &[
            ("accept", "application/json".to_string()),
            (header::COOKIE.as_str(), cookie.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // The session opened with the old password is gone.
    let response = request(
        &app,
        "GET",
        "/id/profile",
        "",
        "",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/id/signin"
    );

    let (status, session) = sign_in(&app, "alice", "new-password").await;
    assert_eq!(status, StatusCode::OK);
    // The old session is gone, so the key reset runs as the new session.
    let cookie = cookie_from(&session);

    let response = request(
        &app,
        "GET",
        "/id/profile",
        "",
        "",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let csrf = csrf_token_from(&body_text(response).await);
    let body = format!("authenticity_token={csrf}&commit=Get+a+New+Key");
    let response = request(
        &app,
        "POST",
        "/id/profile/regen_key",
        &body,
        "application/x-www-form-urlencoded",
        &[(header::COOKIE.as_str(), cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let private_key = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&private_key).contains("BEGIN PRIVATE KEY"));
}

#[tokio::test]
async fn regen_key_takes_a_keypair_from_the_cache() {
    let fixture = fixture_with_keygen(1, 0, WarmUp::Warm).await;
    let keygen = Arc::clone(&fixture.state.keygen);
    assert_eq!(keygen.status().cached, 1);
    let app = app(&fixture);
    let (_, session) = sign_in(&app, "alice", PASSWORD).await;
    let cookie = cookie_from(&session);

    let response = request(
        &app,
        "GET",
        "/id/profile",
        "",
        "",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let csrf = csrf_token_from(&body_text(response).await);
    let body = format!("authenticity_token={csrf}&commit=Get+a+New+Key");
    let response = request(
        &app,
        "POST",
        "/id/profile/regen_key",
        &body,
        "application/x-www-form-urlencoded",
        &[(header::COOKIE.as_str(), cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let private_key = body_text(response).await;
    assert!(private_key.contains("BEGIN PRIVATE KEY"));

    let status = keygen.status();
    assert_eq!(status.cached, 0, "the cached keypair was consumed");
    assert_eq!(
        status.generated_on_demand, 0,
        "OAuth key regeneration must not generate inline when the cache is full"
    );
}

#[tokio::test]
async fn password_reset_request_and_update_flow() {
    let fixture = fixture().await;
    let app = app(&fixture);

    let response = request(
        &app,
        "POST",
        "/id/password-reset",
        "username=alice",
        "application/x-www-form-urlencoded",
        &[("accept", "application/json".to_string())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let reset = body_json(response).await;
    let reset_url = reset["reset_url"].as_str().unwrap().to_string();
    let token = reset_url.split("token=").nth(1).unwrap().to_string();

    let body =
        format!("token={token}&password=reset-password&password_confirmation=reset-password");
    let response = request(
        &app,
        "PUT",
        "/id/password-reset",
        &body,
        "application/x-www-form-urlencoded",
        &[("accept", "application/json".to_string())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let (status, _) = sign_in(&app, "alice", "reset-password").await;
    assert_eq!(status, StatusCode::OK);

    let body = "token=invalid&password=again&password_confirmation=again";
    let response = request(
        &app,
        "PUT",
        "/id/password-reset",
        body,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn application_form_posts_redirect_and_render_html() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let (_, session) = sign_in(&app, "admin", PASSWORD).await;
    let cookie = cookie_from(&session);

    let response = request(
        &app,
        "GET",
        "/id/oauth/applications/new",
        "",
        "",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie.clone()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let csrf = csrf_token_from(&body_text(response).await);
    let body = format!(
        "name=Supermarket&redirect_uri=https%3A%2F%2Fsupermarket.example%2Fcb\
         &authenticity_token={csrf}"
    );
    let response = request(
        &app,
        "POST",
        "/id/oauth/applications",
        &body,
        "application/x-www-form-urlencoded",
        &[(header::COOKIE.as_str(), cookie.clone())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(location, "/id/oauth/applications/1");

    let response = request(
        &app,
        "GET",
        &location,
        "",
        "",
        &[(header::COOKIE.as_str(), cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);
    assert!(html.contains("Application: Supermarket"));
    assert!(html.contains("application_id"));
}

#[tokio::test]
async fn home_and_signin_pages_are_served_without_chef_signatures() {
    let fixture = fixture().await;
    let app = app(&fixture);
    for path in ["/id", "/id/", "/id/signin"] {
        let response = request(&app, "GET", path, "", "", &[]).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        if path == "/id/signin" {
            assert!(response.headers().contains_key(header::SET_COOKIE));
        }
    }
}

#[tokio::test]
async fn signin_page_exposes_the_pedant_csrf_meta_tag_and_callback_form() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let (cookie, token, html) = signin_page(&app).await;

    assert!(cookie.starts_with("_oc_id_session="));
    assert!(
        html.contains(&format!("<meta name=\"csrf-token\" content=\"{token}\" />")),
        "meta tag must be self-closing for Pedant's regex: {html}"
    );
    assert!(html.contains("action=\"/id/auth/chef/callback\""));
    assert!(html.contains(&format!("name=\"authenticity_token\" value=\"{token}\"")));
}

#[tokio::test]
async fn pedant_signin_rejects_a_bad_password_with_the_failure_redirect() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let (pre_session, token, _) = signin_page(&app).await;
    let body = format!("username=alice&password=wrong&authenticity_token={token}&commit=Sign+In");
    let response = request(
        &app,
        "POST",
        "/id/auth/chef/callback",
        &body,
        "application/x-www-form-urlencoded",
        &[(header::COOKIE.as_str(), pre_session)],
    )
    .await;

    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/id/auth/failure?message=invalid_credentials&strategy=chef"
    );
}

#[tokio::test]
async fn pedant_signin_profile_show_update_password_and_key_reset_flow() {
    let fixture = fixture().await;
    fixture
        .state
        .sqlite()
        .update_user_patch(
            "alice",
            &UserPatch {
                first_name: Some(Some("Alice".into())),
                middle_name: Some(Some("Q".into())),
                last_name: Some(Some("Liddell".into())),
                ..Default::default()
            },
        )
        .unwrap();
    let app = app(&fixture);

    let cookie = pedant_callback_to_applications(&app).await;
    let profile_csrf = assert_profile_renders_names(&app, &cookie).await;
    update_profile_names(&fixture, &app, &cookie, &profile_csrf).await;
    let cookie = change_password(&app, &cookie, &profile_csrf).await;
    regen_key_returns_a_fresh_pem(&fixture, &app, &cookie).await;
}

/// Pedant's sign-in callback lands on the authorized-applications page and
/// returns the authenticated cookie.
async fn pedant_callback_to_applications(app: &Router) -> String {
    let (pre_session, token, _) = signin_page(app).await;
    let body =
        format!("username=alice&password={PASSWORD}&authenticity_token={token}&commit=Sign+In");
    let response = request(
        app,
        "POST",
        "/id/auth/chef/callback",
        &body,
        "application/x-www-form-urlencoded",
        &[(header::COOKIE.as_str(), pre_session)],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "sign-in should redirect"
    );
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .expect("the redirect carries a location"),
        "/id/oauth/authorized_applications",
        "sign-in lands on the authorized-applications page"
    );
    cookie_from(&response)
}

/// GET /id/profile: Pedant matches value-before-id inputs and the signed-in
/// banner. Returns the profile CSRF token.
async fn assert_profile_renders_names(app: &Router, cookie: &str) -> String {
    let response = request(
        app,
        "GET",
        "/id/profile",
        "",
        "",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie.to_string()),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the profile page must answer 200"
    );
    let html = body_text(response).await;
    assert!(
        html.contains("Signed in as: alice"),
        "the profile page names the signed-in user"
    );
    let profile_csrf = csrf_token_from(&html);
    assert!(
        html.contains("value=\"Alice\" id=\"user_first_name\""),
        "the profile page renders the first name before the id"
    );
    assert!(
        html.contains("value=\"Q\" id=\"user_middle_name\""),
        "the profile page renders the middle name before the id"
    );
    assert!(
        html.contains("value=\"Liddell\" id=\"user_last_name\""),
        "the profile page renders the last name before the id"
    );
    assert!(
        html.contains("value=\"alice@example.com\" id=\"user_email\""),
        "the profile page renders the email before the id"
    );
    profile_csrf
}

/// POST /id/profile with `_method=PUT`: names update, email is left alone.
async fn update_profile_names(fixture: &Fixture, app: &Router, cookie: &str, profile_csrf: &str) {
    let body = format!(
        "_method=PUT&authenticity_token={profile_csrf}\
                &user%5Bfirst_name%5D=ALICE-FIRST\
                &user%5Bmiddle_name%5D=ALICE-MIDDLE\
                &user%5Blast_name%5D=ALICE-LAST\
                &commit=Save+Changes"
    );
    let response = request(
        app,
        "POST",
        "/id/profile",
        &body,
        "application/x-www-form-urlencoded",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie.to_string()),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "saving the profile redirects"
    );
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .expect("the redirect carries a location"),
        "/id/profile",
        "saving the profile lands back on the profile page"
    );
    let user = fixture
        .state
        .sqlite()
        .find_user("alice")
        .expect("the user lookup runs")
        .expect("alice exists");
    assert_eq!(
        user.first_name.as_deref(),
        Some("ALICE-FIRST"),
        "the first name is updated"
    );
    assert_eq!(
        user.middle_name.as_deref(),
        Some("ALICE-MIDDLE"),
        "the middle name is updated"
    );
    assert_eq!(
        user.last_name.as_deref(),
        Some("ALICE-LAST"),
        "the last name is updated"
    );
    assert_eq!(
        user.email.as_deref(),
        Some("alice@example.com"),
        "the email is left alone"
    );
    // Upstream's oc-id profile update round-trips the key with a second
    // trailing newline; Pedant asserts that exact shape.
    let key_after_update = fixture
        .state
        .sqlite()
        .find_actor_key(&user.id, ActorType::User, "default")
        .expect("the key lookup runs")
        .expect("alice has a default key");
    assert!(
        key_after_update.public_key.ends_with("\n\n"),
        "the profile update round-trips the key with a trailing newline"
    );
    assert_eq!(
        key_after_update.public_key.trim_end(),
        support::PUBLIC_KEY.trim_end(),
        "the profile update keeps the public key"
    );
}

/// POST /id/profile/password with `_method=PUT` rotates the password and
/// returns the cookie of the session opened with the new password.
async fn change_password(app: &Router, cookie: &str, profile_csrf: &str) -> String {
    let body = format!(
        "_method=PUT&current_password={PASSWORD}&new_password=barfoo\
         &password_confirmation=barfoo&authenticity_token={profile_csrf}"
    );
    let response = request(
        app,
        "POST",
        "/id/profile/password",
        &body,
        "application/x-www-form-urlencoded",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie.to_string()),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "changing the password redirects"
    );
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .expect("the redirect carries a location"),
        "/id/profile",
        "changing the password lands back on the profile page"
    );
    let (status, session) = sign_in(app, "alice", "barfoo").await;
    assert_eq!(status, StatusCode::OK, "the new password authenticates");
    // The password change invalidated the old session.
    cookie_from(&session)
}

/// POST `/id/profile/regen_key` returns a fresh PEM attachment and stores it.
async fn regen_key_returns_a_fresh_pem(fixture: &Fixture, app: &Router, cookie: &str) {
    // The new session has its own CSRF token; scrape it before the reset.
    let response = request(
        app,
        "GET",
        "/id/profile",
        "",
        "",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie.to_string()),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the profile page must answer 200"
    );
    let profile_csrf = csrf_token_from(&body_text(response).await);

    let response = request(
        app,
        "POST",
        "/id/profile/regen_key",
        &format!("authenticity_token={profile_csrf}&commit=Get+a+New+Key"),
        "application/x-www-form-urlencoded",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie.to_string()),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "regenerating the key must succeed"
    );
    let private_key = body_text(response).await;
    assert!(
        private_key.contains("BEGIN PRIVATE KEY"),
        "the response carries a PEM private key"
    );
    let stored_key = fixture
        .state
        .sqlite()
        .find_actor_key(
            &fixture
                .state
                .sqlite()
                .find_user("alice")
                .expect("the user lookup runs")
                .expect("alice exists")
                .id,
            ActorType::User,
            "default",
        )
        .expect("the key lookup runs")
        .expect("alice has a default key");
    assert_ne!(
        stored_key.public_key,
        support::PUBLIC_KEY,
        "regenerating the key replaces the stored public key"
    );
}

#[tokio::test]
async fn signout_clears_the_identity_session() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let cookie = pedant_signin(&app, "alice", PASSWORD).await;

    let response = request(
        &app,
        "DELETE",
        "/id/signout",
        "",
        "",
        &[(header::COOKIE.as_str(), cookie.clone())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/id/signin"
    );
    assert!(response
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));

    let response = request(
        &app,
        "GET",
        "/id/profile",
        "",
        "",
        &[
            ("accept", "text/html".to_string()),
            (header::COOKIE.as_str(), cookie),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/id/signin"
    );
}

#[tokio::test]
async fn authorization_rejects_a_scope_the_client_did_not_register() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let application = fixture
        .state
        .sqlite()
        .create_oauth_application(
            "ReadOnly",
            "https://readonly.example/cb",
            "read",
            Confidential::No,
        )
        .unwrap();

    let path = format!(
        "/id/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope=write",
        application.uid, "https://readonly.example/cb"
    );
    let response = request(&app, "GET", &path, "", "", &[]).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(response).await["error"], "invalid_scope");
}

#[tokio::test]
async fn confidential_client_must_authenticate_to_revoke() {
    let fixture = fixture().await;
    let app = app(&fixture);
    let application = fixture
        .state
        .sqlite()
        .create_oauth_application(
            "Supermarket",
            "https://supermarket.example/cb",
            "read",
            Confidential::Yes,
        )
        .unwrap();

    let body = format!(
        "token=whatever&client_id={}&client_secret=wrong",
        application.uid
    );
    let response = request(
        &app,
        "POST",
        "/id/oauth/revoke",
        &body,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(response).await["error"], "invalid_client");

    let body = format!(
        "token=whatever&client_id={}&client_secret={}",
        application.uid, application.secret
    );
    let response = request(
        &app,
        "POST",
        "/id/oauth/revoke",
        &body,
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}
