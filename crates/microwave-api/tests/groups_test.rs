//! Group collection and named CRUD: upstream response shapes, membership
//! buckets, rename/delete rules, and org-level access.

mod support;

use axum::http::StatusCode;
use microwave_crypto::SignVersion;
use microwave_store::{ActorType, Admin, SqliteStore, Validator};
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

/// Group reads depend on org membership, not on being an admin.
async fn assert_collection_access(app: &axum::Router) {
    let (status, _) = request(app, "GET", "/organizations/acme/groups", b"", "normal").await;
    assert_eq!(status, StatusCode::OK, "member should read groups");
    let (status, _) = request(app, "GET", "/organizations/acme/groups", b"", "outside").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "outsider should not read groups"
    );

    // Unrelated clients cannot read groups.
    let (status, _) = request(
        app,
        "POST",
        "/organizations/acme/clients",
        br#"{"name":"robot","public_key":"__KEY__"}"#,
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "placeholder key should be rejected"
    );
    let (status, _) = request(
        app,
        "POST",
        "/organizations/acme/clients",
        format!(
            r#"{{"name":"robot","public_key":{:?}}}"#,
            support::PUBLIC_KEY
        )
        .as_bytes(),
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "client should be created");
    let (status, _) = request(app, "GET", "/organizations/acme/groups", b"", "robot").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "outsider should not read groups"
    );
}

/// Creating a group validates its id, rejects duplicates, and is admin-only.
async fn assert_creation_rules(app: &axum::Router) {
    let (status, created) = request(
        app,
        "POST",
        "/organizations/acme/groups",
        br#"{"id":"test-group"}"#,
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "group should be created");
    assert_eq!(
        created["uri"], "http://0.0.0.0:8000/organizations/acme/groups/test-group",
        "created group should point at its named url"
    );
    let (status, _) = request(
        app,
        "POST",
        "/organizations/acme/groups",
        br#"{"id":"test-group"}"#,
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "duplicate id should conflict");
    let (status, _) = request(app, "POST", "/organizations/acme/groups", br"{}", "admin").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "invalid create body should be rejected"
    );
    let (status, _) = request(
        app,
        "POST",
        "/organizations/acme/groups",
        br#"{"id":"bad group"}"#,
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
        "/organizations/acme/groups",
        br#"{"id":"normal-group"}"#,
        "normal",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin should not create");
}

/// Membership updates validate actors; renaming moves the group.
async fn assert_update_rules(app: &axum::Router) {
    let (status, _) = request(
        app,
        "PUT",
        "/organizations/acme/groups/test-group",
        br#"{"groupname":"test-group","actors":{"users":["normal"],"clients":["robot"],"groups":["users"]}}"#,
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "member update should succeed");
    let (status, group) = request(
        app,
        "GET",
        "/organizations/acme/groups/test-group",
        b"",
        "normal",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "member update should succeed");
    assert_eq!(
        group["users"],
        serde_json::json!(["normal"]),
        "user bucket should hold the requested user"
    );
    assert_eq!(
        group["clients"],
        serde_json::json!(["robot"]),
        "client bucket should hold the requested client"
    );
    assert_eq!(
        group["groups"],
        serde_json::json!(["users"]),
        "group bucket should hold the requested group"
    );
    assert_eq!(
        group["actors"],
        serde_json::json!(["robot", "normal"]),
        "actors should merge every bucket"
    );

    let (status, _) = request(
        app,
        "PUT",
        "/organizations/acme/groups/test-group",
        br#"{"groupname":"test-group","actors":{"users":["nobody"]}}"#,
        "admin",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unknown member should be rejected"
    );

    // Renaming creates the new name and removes the old one.
    let (status, renamed) = request(
        app,
        "PUT",
        "/organizations/acme/groups/test-group",
        br#"{"groupname":"renamed-group"}"#,
        "admin",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "rename should create the new group"
    );
    assert_eq!(
        renamed["name"], "renamed-group",
        "rename should take effect"
    );
    let (status, _) = request(
        app,
        "GET",
        "/organizations/acme/groups/test-group",
        b"",
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "old name should be gone");
    let (status, _) = request(
        app,
        "GET",
        "/organizations/acme/groups/renamed-group",
        b"",
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "member update should succeed");
}

/// Built-in groups cannot be deleted; custom groups can.
async fn assert_delete_rules(app: &axum::Router) {
    let (status, _) = request(
        app,
        "DELETE",
        "/organizations/acme/groups/admins",
        b"",
        "admin",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "built-in groups cannot be deleted"
    );
    let (status, _) = request(
        app,
        "DELETE",
        "/organizations/acme/groups/renamed-group",
        b"",
        "admin",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "custom group should be deleted");
    let (status, _) = request(
        app,
        "GET",
        "/organizations/acme/groups/renamed-group",
        b"",
        "admin",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleted group should be gone"
    );
}

#[tokio::test]
async fn group_collection_and_named_crud_follow_upstream_shapes() {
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

    let (status, groups) = request(&app, "GET", "/organizations/acme/groups", b"", "admin").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        groups["admins"],
        "http://0.0.0.0:8000/organizations/acme/groups/admins"
    );

    assert_collection_access(&app).await;

    assert_creation_rules(&app).await;

    let (status, group) = request(
        &app,
        "GET",
        "/organizations/acme/groups/test-group",
        b"",
        "normal",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        group,
        serde_json::json!({
            "actors": [],
            "users": [],
            "clients": [],
            "groups": [],
            "orgname": "acme",
            "name": "test-group",
            "groupname": "test-group",
        })
    );

    assert_update_rules(&app).await;

    assert_delete_rules(&app).await;
}

#[tokio::test]
async fn membership_adds_user_specific_groups_to_the_users_group() {
    let state = support::state_with_pivotal();
    let _member_authz = add_user(&state, "member");
    let app = support::app(state.clone());
    create_org(&app).await;

    let org = state.sqlite().find_org("acme").unwrap().unwrap();
    let member = state.sqlite().find_user("member").unwrap().unwrap();
    state.sqlite().add_user_to_org(&org.id, &member.id).unwrap();

    let (status, groups) = request(&app, "GET", "/organizations/acme/groups", b"", "pivotal").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        groups[member.id.as_str()],
        format!(
            "http://0.0.0.0:8000/organizations/acme/groups/{}",
            member.id
        )
    );

    let (status, users_group) = request(
        &app,
        "GET",
        "/organizations/acme/groups/users",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        users_group["groups"],
        serde_json::json!([member.id.clone()])
    );
    assert!(!users_group["users"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("member")));

    state
        .sqlite()
        .remove_user_from_org(&org.id, &member.id, &member.username)
        .unwrap();
    let (status, groups) = request(&app, "GET", "/organizations/acme/groups", b"", "pivotal").await;
    assert_eq!(status, StatusCode::OK);
    assert!(groups.get(&member.id).is_none());
    let (status, users_group) = request(
        &app,
        "GET",
        "/organizations/acme/groups/users",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(users_group["groups"], serde_json::json!([]));
}

#[tokio::test]
async fn replacement_group_members_are_validated_and_apply_per_bucket() {
    let store = SqliteStore::open_in_memory().unwrap();
    let creator = store
        .create_user("root", "root@example.com", "bcrypt", "h", "s", Admin::Yes)
        .unwrap();
    let org = microwave_authz::create_organization(
        &store,
        "acme",
        "Acme Corp",
        &creator.id,
        &creator.authz_id,
        None,
    )
    .await
    .unwrap();
    let group = store
        .create_group_for_org_with_acl(&org.id, "test", &creator.authz_id)
        .unwrap();
    let user = store
        .create_user("alice", "alice@example.com", "bcrypt", "h", "s", Admin::No)
        .unwrap();

    store
        .replace_group_members(
            &org.id,
            &group.authz_id,
            Some(std::slice::from_ref(&user.username)),
            None,
            None,
        )
        .unwrap();
    let members = store.list_group_members(&org.id, &group.authz_id).unwrap();
    assert_eq!(members.users, vec!["alice"]);
    assert_eq!(members.clients, Vec::<String>::new());

    let error = store
        .replace_group_members(
            &org.id,
            &group.authz_id,
            Some(&["missing".to_string()]),
            None,
            None,
        )
        .unwrap_err();
    assert!(matches!(error, microwave_store::StoreError::Invalid(_)));

    // Clients calling the groups API send their combined actor list in the
    // `users` bucket as well as the typed `clients` bucket.
    store
        .create_client_with_acl(
            &org.id,
            "robot",
            Validator::No,
            Admin::No,
            Some(&creator.authz_id),
        )
        .unwrap();
    store
        .replace_group_members(
            &org.id,
            &group.authz_id,
            Some(&["robot".to_string()]),
            Some(&["robot".to_string()]),
            None,
        )
        .unwrap();
    let members = store.list_group_members(&org.id, &group.authz_id).unwrap();
    assert_eq!(members.users, Vec::<String>::new());
    assert_eq!(members.clients, vec!["robot"]);
}
