//! Container CRUD and its admin-only authorization rules.

mod support;

use axum::http::StatusCode;
use microwave_crypto::SignVersion;
use microwave_store::ActorType;
use microwave_store::Admin;
use serde_json::Value;
use tower::ServiceExt;

async fn request(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: &[u8],
    user: &str,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(support::signed_request(
            method,
            path,
            body,
            SignVersion::V1_3,
            user,
        ))
        .await
        .expect("router accepts the signed request");
    let status = response.status();
    let value = support::response_json(response).await;
    (status, value)
}

async fn create_org(app: &axum::Router) {
    let (status, _) = request(
        app,
        "POST",
        "/organizations",
        br#"{"name":"acme","full_name":"Acme Corp"}"#,
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "organization should be created"
    );
}

fn add_user(state: &microwave_api::AppState, name: &str) -> String {
    let user = state
        .sqlite()
        .create_user(
            name,
            &format!("{name}@example.com"),
            "bcrypt",
            "h",
            "s",
            Admin::No,
        )
        .expect("user is created");
    state
        .sqlite()
        .add_actor_key(&user.id, ActorType::User, "default", support::PUBLIC_KEY)
        .expect("actor key is added");
    user.authz_id
}

fn associate_user(state: &microwave_api::AppState, username: &str) {
    let org = state
        .sqlite()
        .find_org("acme")
        .expect("org lookup succeeds")
        .expect("acme exists");
    let user = state
        .sqlite()
        .find_user(username)
        .expect("user lookup succeeds")
        .expect("user exists");
    state
        .sqlite()
        .associate_user_org(&org.id, &user.id)
        .expect("user is associated");
}

fn add_member(state: &microwave_api::AppState, org_name: &str, group: &str, authz_id: &str) {
    let org = state
        .sqlite()
        .find_org(org_name)
        .expect("org lookup succeeds")
        .expect("org exists");
    let group = state
        .sqlite()
        .find_group(&org.id, group)
        .expect("group lookup succeeds")
        .expect("group exists");
    state
        .sqlite()
        .add_group_member(&group.authz_id, authz_id)
        .expect("group membership is added");
}

/// Creating a container validates its id, rejects duplicates, and is
/// admin-only.
async fn assert_creation_rules(app: &axum::Router) {
    let (status, created) = request(
        app,
        "POST",
        "/organizations/acme/containers",
        br#"{"id":"test-container","containerpath":"/"}"#,
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "container should be created");
    assert_eq!(
        created["uri"], "http://0.0.0.0:8000/organizations/acme/containers/test-container",
        "created container should point at its named url"
    );
    let (status, _) = request(
        app,
        "POST",
        "/organizations/acme/containers",
        br#"{"id":"test-container","containerpath":"/"}"#,
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "duplicate id should conflict");
    let (status, _) = request(
        app,
        "POST",
        "/organizations/acme/containers",
        br#"{"containerpath":"/"}"#,
        "admin",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "invalid create body should be rejected"
    );
    let (status, _) = request(
        app,
        "POST",
        "/organizations/acme/containers",
        br#"{"id":"bad container","containerpath":"/"}"#,
        "admin",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "invalid create body should be rejected"
    );
    let (status, _) = request(
        app,
        "POST",
        "/organizations/acme/containers",
        br#"{"id":"by-normal","containerpath":"/"}"#,
        "normal",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin should not create");
}

/// Deleting a container is admin-only, and the container is gone afterwards.
async fn assert_deletion_rules(app: &axum::Router) {
    let (status, _) = request(
        app,
        "DELETE",
        "/organizations/acme/containers/clients",
        b"",
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin should not delete");
    let (status, _) = request(
        app,
        "DELETE",
        "/organizations/acme/containers/test-container",
        b"",
        "normal",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin should not delete");
    let (status, _) = request(
        app,
        "DELETE",
        "/organizations/acme/containers/test-container",
        b"",
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "admin delete should succeed");
    let (status, _) = request(
        app,
        "GET",
        "/organizations/acme/containers/test-container",
        b"",
        "admin",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleted container should be gone"
    );
}

#[tokio::test]
async fn container_crud_and_authorization() {
    let state = support::state_with_pivotal();
    let admin = add_user(&state, "admin");
    let normal = add_user(&state, "normal");
    let _outside = add_user(&state, "outside");
    let app = support::app(state.clone());
    create_org(&app).await;
    associate_user(&state, "admin");
    associate_user(&state, "normal");
    add_member(&state, "acme", "admins", &admin);
    add_member(&state, "acme", "users", &normal);

    let (status, containers) =
        request(&app, "GET", "/organizations/acme/containers", b"", "normal").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        containers["clients"],
        "http://0.0.0.0:8000/organizations/acme/containers/clients"
    );
    assert_eq!(containers.as_object().unwrap().len(), 12);

    let (status, _) = request(
        &app,
        "GET",
        "/organizations/acme/containers",
        b"",
        "outside",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    assert_creation_rules(&app).await;

    let (status, container) = request(
        &app,
        "GET",
        "/organizations/acme/containers/test-container",
        b"",
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        container,
        serde_json::json!({
            "containername": "test-container",
            "containerpath": "test-container",
        })
    );
    let (status, _) = request(
        &app,
        "GET",
        "/organizations/acme/containers/test-container",
        b"",
        "normal",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    assert_deletion_rules(&app).await;
}
