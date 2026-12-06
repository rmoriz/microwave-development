//! Policies, revisions, policy groups and their associations, including
//! validation and association ordering.

mod support;

use axum::http::StatusCode;
use microwave_crypto::SignVersion;
use microwave_store::ActorType;
use microwave_store::Admin;
use serde_json::{json, Value};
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
        .unwrap();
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
        "creating the acme fixture organization must succeed"
    );
}

const REVISION: &[u8] = br#"{"name":"app","revision_id":"rev1","run_list":["recipe[app::default]"],"cookbook_locks":{"app":{"identifier":"abc123","version":"1.0.0"}}}"#;

#[tokio::test]
async fn manages_policies_revisions_groups_and_associations() {
    let app = support::app(support::state_with_pivotal());
    create_org(&app).await;

    exercise_policy_revisions(&app).await;
    exercise_policy_group_associations(&app).await;
    dissociate_and_delete_policy_group(&app).await;
    delete_policy_expects_it_gone(&app).await;
}

/// Lists, creates, re-creates and reads policy revisions, including the conflict
/// on a duplicate revision id.
async fn exercise_policy_revisions(app: &axum::Router) {
    let (status, body) = request(app, "GET", "/organizations/acme/policies", b"", "pivotal").await;
    assert_eq!(status, StatusCode::OK, "listing policies must succeed");
    assert_eq!(
        body,
        json!({}),
        "no policy exists before the first revision"
    );

    let (status, body) = request(
        app,
        "POST",
        "/organizations/acme/policies/app/revisions",
        REVISION,
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "the first revision is created");
    assert_eq!(
        body,
        serde_json::from_slice::<Value>(REVISION).expect("the fixture revision is valid JSON"),
        "the created revision round-trips"
    );

    let (status, _) = request(
        app,
        "POST",
        "/organizations/acme/policies/app/revisions",
        REVISION,
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "re-posting the same revision id is a conflict"
    );

    let (status, body) = request(app, "GET", "/organizations/acme/policies", b"", "pivotal").await;
    assert_eq!(status, StatusCode::OK, "listing policies must succeed");
    assert_eq!(
        body["app"]["uri"], "http://0.0.0.0:8000/organizations/acme/policies/app",
        "the policy is addressable by name"
    );
    assert_eq!(
        body["app"]["revisions"]["rev1"],
        json!({}),
        "the revision is listed under the policy"
    );

    let (status, body) = request(
        app,
        "GET",
        "/organizations/acme/policies/app",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reading the policy must succeed");
    assert_eq!(
        body["revisions"]["rev1"],
        json!({}),
        "the policy document lists its revisions"
    );

    let (status, body) = request(
        app,
        "GET",
        "/organizations/acme/policies/app/revisions",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "listing the revisions must succeed");
    assert_eq!(
        body["revisions"]["rev1"],
        json!({}),
        "the revision list names the revision"
    );

    let (status, body) = request(
        app,
        "GET",
        "/organizations/acme/policies/app/revisions/rev1",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reading the revision must succeed");
    assert_eq!(body["name"], "app", "the revision carries the policy name");
    assert_eq!(
        body["revision_id"], "rev1",
        "the revision carries its revision id"
    );
    assert_eq!(
        body["policy_group_list"],
        json!([]),
        "a fresh revision belongs to no policy group"
    );
}

/// Creates a policy group and associates the revision with it.
async fn exercise_policy_group_associations(app: &axum::Router) {
    let (status, body) = request(
        app,
        "POST",
        "/organizations/acme/policy_groups",
        br#"{"name":"prod"}"#,
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "the policy group is created");
    assert_eq!(
        body["uri"], "http://0.0.0.0:8000/organizations/acme/policy_groups/prod",
        "the policy group is addressable by name"
    );

    let (status, _) = request(
        app,
        "PUT",
        "/organizations/acme/policy_groups/prod/policies/app",
        REVISION,
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "associating the revision with the group succeeds"
    );

    let (status, body) = request(
        app,
        "GET",
        "/organizations/acme/policy_groups/prod/policies/app",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "reading the association must succeed"
    );
    assert_eq!(
        body["revision_id"], "rev1",
        "the association names the revision"
    );

    let (status, body) = request(
        app,
        "GET",
        "/organizations/acme/policies/app/revisions/rev1",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reading the revision must succeed");
    assert_eq!(
        body["policy_group_list"],
        json!(["prod"]),
        "the revision now lists the associated policy group"
    );

    let (status, body) = request(
        app,
        "GET",
        "/organizations/acme/policy_groups",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "listing the policy groups must succeed"
    );
    assert_eq!(
        body["prod"]["uri"], "http://0.0.0.0:8000/organizations/acme/policy_groups/prod",
        "the policy group is addressable by name"
    );
    assert_eq!(
        body["prod"]["policies"]["app"]["revision_id"], "rev1",
        "the group lists its associated revision"
    );
}

/// Reads, dissociates and deletes the policy group created by
/// [`exercise_policy_group_associations`].
async fn dissociate_and_delete_policy_group(app: &axum::Router) {
    let (status, body) = request(
        app,
        "GET",
        "/organizations/acme/policy_groups/prod",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "reading the policy group must succeed"
    );
    assert_eq!(
        body["uri"], "http://0.0.0.0:8000/organizations/acme/policy_groups/prod",
        "the policy group is addressable by name"
    );
    assert_eq!(
        body["policies"]["app"]["revision_id"], "rev1",
        "the group lists its associated revision"
    );

    let (status, body) = request(
        app,
        "DELETE",
        "/organizations/acme/policy_groups/prod/policies/app",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "dissociating the revision succeeds");
    assert_eq!(
        body,
        serde_json::from_slice::<Value>(REVISION).expect("the fixture revision is valid JSON"),
        "the removed association returns the revision document"
    );

    let (status, body) = request(
        app,
        "GET",
        "/organizations/acme/policy_groups/prod",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "reading the policy group must succeed"
    );
    assert_eq!(
        body["policies"],
        json!({}),
        "the group has no associated revision left"
    );

    let (status, body) = request(
        app,
        "DELETE",
        "/organizations/acme/policy_groups/prod",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "deleting the policy group must succeed"
    );
    assert_eq!(
        body,
        json!({
            "uri": "http://0.0.0.0:8000/organizations/acme/policy_groups/prod",
            "policies": {}
        }),
        "the deleted group document names itself and its (empty) associations"
    );

    let (status, _) = request(
        app,
        "GET",
        "/organizations/acme/policy_groups/prod",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the deleted policy group is gone"
    );
}

/// Deletes the policy itself and checks that it no longer resolves.
async fn delete_policy_expects_it_gone(app: &axum::Router) {
    let (status, body) = request(
        app,
        "DELETE",
        "/organizations/acme/policies/app",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "deleting the policy must succeed");
    assert_eq!(
        body,
        json!({ "revisions": { "rev1": {} } }),
        "the deleted policy document lists its revisions"
    );

    let (status, _) = request(
        app,
        "GET",
        "/organizations/acme/policies/app",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the deleted policy is gone");
}

#[tokio::test]
async fn deleting_a_revision_keeps_the_policy_available() {
    let app = support::app(support::state_with_pivotal());
    create_org(&app).await;

    let (status, _) = request(
        &app,
        "POST",
        "/organizations/acme/policies/app/revisions",
        REVISION,
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = request(
        &app,
        "DELETE",
        "/organizations/acme/policies/app/revisions/rev1",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::from_slice::<Value>(REVISION).unwrap());

    let (status, _) = request(
        &app,
        "GET",
        "/organizations/acme/policies/app/revisions/rev1",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The policy object and its authz id survive, so the revision can be
    // posted again under the same policy name.
    let (status, _) = request(
        &app,
        "POST",
        "/organizations/acme/policies/app/revisions",
        REVISION,
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn creates_a_policy_through_the_collection_route() {
    let app = support::app(support::state_with_pivotal());
    create_org(&app).await;

    let (status, body) = request(
        &app,
        "POST",
        "/organizations/acme/policies",
        REVISION,
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        body["uri"],
        "http://0.0.0.0:8000/organizations/acme/policies/app"
    );

    let (status, body) = request(
        &app,
        "GET",
        "/organizations/acme/policies/app/revisions/rev1",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["revision_id"], "rev1");
}

#[tokio::test]
async fn rejects_invalid_revision_documents() {
    let app = support::app(support::state_with_pivotal());
    create_org(&app).await;

    let (status, _) = request(
        &app,
        "POST",
        "/organizations/acme/policies/app/revisions",
        br#"{"name":"app","run_list":[]}"#,
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = request(
        &app,
        "POST",
        "/organizations/acme/policies/app/revisions",
        br#"{"name":"other","revision_id":"rev1"}"#,
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = request(
        &app,
        "POST",
        "/organizations/acme/policies/app/revisions",
        br#"{"name":"app","revision_id":"has space"}"#,
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn requires_permission_on_the_policy_container() {
    let state = support::state_with_pivotal();
    let outsider = state
        .sqlite()
        .create_user(
            "outsider",
            "outsider@example.com",
            "bcrypt",
            "h",
            "s",
            Admin::No,
        )
        .unwrap();
    state
        .sqlite()
        .add_actor_key(
            &outsider.id,
            ActorType::User,
            "default",
            support::PUBLIC_KEY,
        )
        .unwrap();
    let app = support::app(state);
    create_org(&app).await;

    let (status, _) = request(&app, "GET", "/organizations/acme/policies", b"", "outsider").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = request(
        &app,
        "POST",
        "/organizations/acme/policies/app/revisions",
        REVISION,
        "outsider",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

fn minimal_policy() -> Value {
    serde_json::json!({
        "revision_id": "909c26701e291510eacdc6c06d626b9fa5350d25",
        "name": "some_policy_name",
        "run_list": ["recipe[policyfile_demo::default]"],
        "cookbook_locks": {
            "policyfile_demo": {
                "identifier": "f04cc40faf628253fe7d9566d66a1733fb1afbe9",
                "version": "1.2.3"
            }
        }
    })
}

/// One table of invalid association documents, each with the error message the
/// server must answer.
#[expect(
    clippy::too_many_lines,
    reason = "one table of invalid association documents, kept as a single list so the cases can be compared at a glance"
)]
fn invalid_association_cases() -> Vec<(Value, &'static str)> {
    vec![
        (
            {
                let mut body = minimal_policy();
                body.as_object_mut()
                    .expect("a policy fixture is a JSON object")
                    .remove("revision_id");
                body
            },
            "Field 'revision_id' missing",
        ),
        (
            {
                let mut body = minimal_policy();
                body["revision_id"] = json!("");
                body
            },
            "Field 'revision_id' invalid",
        ),
        (
            {
                let mut body = minimal_policy();
                body["revision_id"] = json!("f".repeat(256));
                body
            },
            "Field 'revision_id' invalid",
        ),
        (
            {
                let mut body = minimal_policy();
                body["revision_id"] = json!("invalid invalid");
                body
            },
            "Field 'revision_id' invalid",
        ),
        (
            {
                let mut body = minimal_policy();
                body.as_object_mut()
                    .expect("a policy fixture is a JSON object")
                    .remove("name");
                body
            },
            "Field 'name' missing",
        ),
        (
            {
                let mut body = minimal_policy();
                body["name"] = json!("monkeypants");
                body
            },
            "Field 'name' invalid : some_policy_name does not match monkeypants",
        ),
        (
            {
                let mut body = minimal_policy();
                body["name"] = json!("z".repeat(256));
                body
            },
            "Field 'name' invalid",
        ),
        (
            {
                let mut body = minimal_policy();
                body["name"] = json!("invalid invalid");
                body
            },
            "Field 'name' invalid",
        ),
        (
            {
                let mut body = minimal_policy();
                body.as_object_mut()
                    .expect("a policy fixture is a JSON object")
                    .remove("run_list");
                body
            },
            "Field 'run_list' missing",
        ),
        (
            {
                let mut body = minimal_policy();
                body["run_list"] = json!({});
                body
            },
            "Field 'run_list' is not a valid run list",
        ),
        (
            {
                let mut body = minimal_policy();
                body["run_list"] = json!([123]);
                body
            },
            "Field 'run_list' is not a valid run list",
        ),
        (
            {
                let mut body = minimal_policy();
                body["run_list"] = json!(["recipe["]);
                body
            },
            "Field 'run_list' is not a valid run list",
        ),
        (
            {
                let mut body = minimal_policy();
                body["run_list"] = json!(["role[foo]"]);
                body
            },
            "Field 'run_list' is not a valid run list",
        ),
        (
            {
                let mut body = minimal_policy();
                body["run_list"] = json!(["recipe[foo]"]);
                body
            },
            "Field 'run_list' is not a valid run list",
        ),
        (
            {
                let mut body = minimal_policy();
                body.as_object_mut()
                    .expect("a policy fixture is a JSON object")
                    .remove("cookbook_locks");
                body
            },
            "Field 'cookbook_locks' missing",
        ),
        (
            {
                let mut body = minimal_policy();
                body["cookbook_locks"] = json!([]);
                body
            },
            "Field 'cookbook_locks' invalid",
        ),
        (
            {
                let mut body = minimal_policy();
                body["cookbook_locks"]["invalid_member"] = json!([]);
                body
            },
            "Field 'cookbook_locks' invalid",
        ),
        (
            {
                let mut body = minimal_policy();
                body["cookbook_locks"]["invalid_member"] =
                    json!({"dotted_decimal_identifier": "1.2.3"});
                body
            },
            "Field 'identifier' missing",
        ),
        (
            {
                let mut body = minimal_policy();
                body["cookbook_locks"]["invalid_member"] =
                    json!({"identifier": "a".repeat(256), "version": "1.2.3"});
                body
            },
            "Field 'identifier' invalid",
        ),
        (
            {
                let mut body = minimal_policy();
                body["cookbook_locks"]["invalid_member"] = json!({
                    "identifier": "123def",
                    "version": "1.2.3",
                    "dotted_decimal_identifier": "foo"
                });
                body
            },
            "Field 'dotted_decimal_identifier' is not a valid version",
        ),
    ]
}

#[tokio::test]
async fn rejects_invalid_policy_group_association_documents() {
    let app = support::app(support::state_with_pivotal());
    create_org(&app).await;

    let url = "/organizations/acme/policy_groups/some_policy_group/policies/some_policy_name";

    for (body, message) in invalid_association_cases() {
        let payload = serde_json::to_vec(&body).unwrap();
        let (status, error) = request(&app, "PUT", url, &payload, "pivotal").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body {body}");
        assert_eq!(error, json!({ "error": [message] }), "body {body}");
    }
}

#[tokio::test]
async fn accepts_valid_association_documents() {
    let app = support::app(support::state_with_pivotal());
    create_org(&app).await;

    let mut body = minimal_policy();
    body["name"] = json!("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqurstuvwxyz0123456789-_:.");
    body["revision_id"] =
        json!("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqurstuvwxyz0123456789-_:.");
    body["cookbook_locks"]["edge_case"] = json!({
        "identifier": "a".repeat(255),
        "version": "1.2.3"
    });

    let name = body["name"].as_str().unwrap();
    let (status, response) = request(
        &app,
        "PUT",
        &format!("/organizations/acme/policy_groups/some_policy_group/policies/{name}"),
        &serde_json::to_vec(&body).unwrap(),
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(response, body);
}

#[tokio::test]
async fn revision_policy_group_list_uses_association_order() {
    let app = support::app(support::state_with_pivotal());
    create_org(&app).await;

    for group in ["zeta", "alpha"] {
        let (status, _) = request(
            &app,
            "PUT",
            &format!("/organizations/acme/policy_groups/{group}/policies/app"),
            REVISION,
            "pivotal",
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    let (status, body) = request(
        &app,
        "GET",
        "/organizations/acme/policies/app/revisions/rev1",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["policy_group_list"], json!(["zeta", "alpha"]));
}

#[tokio::test]
async fn deleting_a_policy_group_returns_its_associations() {
    let app = support::app(support::state_with_pivotal());
    create_org(&app).await;

    let (status, _) = request(
        &app,
        "PUT",
        "/organizations/acme/policy_groups/prod/policies/app",
        REVISION,
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = request(
        &app,
        "DELETE",
        "/organizations/acme/policy_groups/prod",
        b"",
        "pivotal",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "uri": "http://0.0.0.0:8000/organizations/acme/policy_groups/prod",
            "policies": { "app": { "revision_id": "rev1" } }
        })
    );
}

/// A document read from the backend is served exactly as it was stored; see
/// `nodes_test::stored_node_document_is_served_verbatim` for the rationale.
#[tokio::test]
async fn stored_policy_revision_document_is_served_verbatim_on_delete() {
    let state = support::state_with_pivotal();
    let org = support::add_org(&state, "acme").await;
    let creator = state
        .sqlite()
        .find_user("pivotal")
        .expect("look up pivotal")
        .expect("pivotal exists");
    let stored = r#"{"z": 1, "name": "app", "revision_id": "rev1", "run_list": []}"#;
    state
        .sqlite()
        .create_policy_revision(&org.id, "app", "rev1", stored, &creator.authz_id)
        .expect("seed the policy revision");
    let app = support::app(state);

    let response = app
        .clone()
        .oneshot(support::signed_request(
            "DELETE",
            "/organizations/acme/policies/app/revisions/rev1",
            b"",
            SignVersion::V1_3,
            "pivotal",
        ))
        .await
        .expect("router accepts the signed request");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        support::response_bytes(response).await,
        stored.as_bytes(),
        "DELETE must echo the stored document without re-encoding it"
    );
}
