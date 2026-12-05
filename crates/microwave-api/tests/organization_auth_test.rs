//! Organization authorization: the admin flag drives server-admin membership
//! and the access checks on organization routes.

mod support;

use axum::http::StatusCode;
use microwave_crypto::SignVersion;
use serde_json::Value;
use tower::ServiceExt;

async fn send(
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
        .expect("the router handles the signed request");
    let status = response.status();
    (status, support::response_json(response).await)
}

fn add_to_users_group(
    state: &microwave_api::AppState,
    org: &microwave_store::Org,
    user: &microwave_store::User,
) {
    let group = state
        .sqlite()
        .find_group(&org.id, "users")
        .expect("the users group lookup runs")
        .expect("the organization has a users group");
    state
        .sqlite()
        .add_group_member(&group.authz_id, &user.authz_id)
        .expect("adding the user to the users group succeeds");
}

#[tokio::test]
async fn updating_the_admin_flag_syncs_server_admins() {
    let state = support::state_with_pivotal();
    let bob = support::add_user(&state, "bob", "bob@example.com", false);
    let group = state.sqlite().ensure_global_group("server-admins").unwrap();
    assert!(!state
        .sqlite()
        .user_in_group(&group.authz_id, &bob.authz_id)
        .unwrap());
    state
        .sqlite()
        .update_user_patch(
            "bob",
            &microwave_store::UserPatch {
                admin: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(state
        .sqlite()
        .user_in_group(&group.authz_id, &bob.authz_id)
        .unwrap());
    state
        .sqlite()
        .update_user_patch(
            "bob",
            &microwave_store::UserPatch {
                admin: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!state
        .sqlite()
        .user_in_group(&group.authz_id, &bob.authz_id)
        .unwrap());
}

#[tokio::test]
async fn organization_routes_enforce_authorization() {
    let state = support::state_with_pivotal();
    let alice = support::add_user(&state, "alice", "alice@example.com", false);
    let bob = support::add_user(&state, "bob", "bob@example.com", false);
    let org = support::add_org(&state, "acme").await;
    support::associate(&state, &org, &alice);
    add_to_users_group(&state, &org, &alice);

    let server_admins = state.sqlite().ensure_global_group("server-admins").unwrap();
    state
        .sqlite()
        .add_group_member(&server_admins.authz_id, &bob.authz_id)
        .unwrap();
    let app = support::app(state);

    let (status, _) = send(&app, "GET", "/organizations", b"", "alice").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "normal users must not list orgs"
    );

    let (status, _) = send(&app, "GET", "/organizations", b"", "bob").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "upstream grants server-admins nothing on the organizations container"
    );

    let (status, _) = send(&app, "GET", "/organizations", b"", "pivotal").await;
    assert_eq!(status, StatusCode::OK, "the superuser may list orgs");

    let (status, _) = send(&app, "GET", "/organizations/acme", b"", "alice").await;
    assert_eq!(status, StatusCode::OK, "org members may read their org");

    let (status, _) = send(&app, "DELETE", "/organizations/acme", b"", "alice").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "read-only members cannot delete the org"
    );

    let body = br#"{"name":"neworg","full_name":"New Org"}"#;
    let (status, _) = send(&app, "POST", "/organizations", body, "alice").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "normal users must not create orgs"
    );
    let (status, _) = send(&app, "POST", "/organizations", body, "bob").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "server-admins must not create orgs"
    );

    let body = br#"{"name":"superorg","full_name":"Super Org"}"#;
    let (status, _) = send(&app, "POST", "/organizations", body, "pivotal").await;
    assert_eq!(status, StatusCode::CREATED, "the superuser may create orgs");
}

/// The `/groups/:id/transitive_member` semantics are implemented as a
/// recursive store check; nesting a group must reach its members.
#[tokio::test]
async fn transitive_group_membership_reaches_nested_groups() {
    let state = support::state_with_pivotal();
    let bob = support::add_user(&state, "bob", "bob@example.com", false);
    let org = support::add_org(&state, "acme").await;
    let users = state
        .sqlite()
        .find_group(&org.id, "users")
        .unwrap()
        .expect("the organization has a users group");
    let child = state
        .sqlite()
        .create_group_for_org(&org.id, "child")
        .unwrap();
    let parent = state
        .sqlite()
        .create_group_for_org(&org.id, "parent")
        .unwrap();

    state
        .sqlite()
        .add_group_member(&child.authz_id, &bob.authz_id)
        .unwrap();
    state
        .sqlite()
        .add_group_child(&parent.authz_id, &child.authz_id)
        .unwrap();

    assert!(state
        .sqlite()
        .user_in_group(&parent.authz_id, &bob.authz_id)
        .unwrap());
    assert!(!state
        .sqlite()
        .user_in_group(&users.authz_id, &bob.authz_id)
        .unwrap());
}
