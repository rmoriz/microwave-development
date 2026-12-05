//! Integration coverage for the internal/compatibility routes:
//! object identifiers, signed-request validation, analytics controls, and the
//! environment/role read helpers.

mod support;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use microwave_api::AppState;
use microwave_crypto::SignVersion;
use microwave_store::Frozen;
use serde_json::{json, Value};
use tower::ServiceExt;

async fn request(app: &axum::Router, method: &str, path: &str, body: &[u8]) -> Response {
    app.clone()
        .oneshot(support::signed_request(
            method,
            path,
            body,
            SignVersion::V1_3,
            "pivotal",
        ))
        .await
        .expect("the router handles the signed request")
}

async fn create_org(app: &axum::Router) {
    let response = request(
        app,
        "POST",
        "/organizations",
        br#"{"name":"acme","full_name":"Acme Corp"}"#,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "creating the acme fixture organization must succeed"
    );
}

async fn create_node(app: &axum::Router, name: &str) {
    let body = serde_json::to_vec(&json!({
        "name": name,
        "chef_environment": "_default",
        "run_list": [],
    }))
    .expect("the node fixture serializes");
    let response = request(app, "POST", "/organizations/acme/nodes", &body).await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "creating the {name} fixture node must succeed"
    );
}

async fn create_role(app: &axum::Router, body: Value) {
    let response = request(
        app,
        "POST",
        "/organizations/acme/roles",
        &serde_json::to_vec(&body).expect("the role fixture serializes"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "creating a role from {body} must succeed"
    );
}

async fn create_environment(app: &axum::Router, name: &str, constraints: Value) {
    let body = serde_json::to_vec(&json!({
        "name": name,
        "cookbook_versions": constraints,
    }))
    .expect("the environment fixture serializes");
    let response = request(app, "POST", "/organizations/acme/environments", &body).await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "creating the {name} fixture environment must succeed"
    );
}

async fn body_json(response: Response) -> Value {
    support::response_json(response).await
}

/// An anonymous API client: a browser sends no client version header and is
/// answered with the landing page instead of reaching the router.
async fn anon_request(app: &axum::Router, method: &str, path: &str) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("x-chef-version", "19.0.0")
                .body(Body::empty())
                .expect("the request builder accepts the method and URI"),
        )
        .await
        .expect("the router handles the anonymous request")
}

fn state() -> AppState {
    support::state_with_pivotal()
}

fn seed_cookbook(state: &AppState, name: &str, version: &str, recipes: &[&str]) {
    let pivotal = state
        .sqlite()
        .find_user("pivotal")
        .expect("the user lookup runs")
        .expect("the pivotal fixture user exists");
    let org = state
        .sqlite()
        .find_org("acme")
        .expect("the organization lookup runs")
        .expect("the acme fixture organization exists");
    let files: Vec<Value> = recipes
        .iter()
        .map(|recipe| json!({ "name": format!("recipes/{recipe}.rb"), "path": format!("recipes/{recipe}.rb") }))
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
    state
        .sqlite()
        .create_cookbook_version(
            &org.id,
            name,
            version,
            &serde_json::to_string(&manifest).expect("the cookbook manifest serializes"),
            &[],
            Frozen::No,
            &pivotal.authz_id,
        )
        .expect("creating the fixture cookbook version succeeds");
}

#[tokio::test]
async fn node_identifiers_match_the_upstream_shape() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;
    create_node(&app, "web1").await;

    let response = request(
        &app,
        "GET",
        "/organizations/acme/nodes/web1/_identifiers",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body.as_object().unwrap().len(), 3);
    for key in ["id", "authz_id", "org_id"] {
        let value = body[key].as_str().unwrap();
        assert_eq!(value.len(), 32, "{key} must be a 32-character hex id");
        assert!(value.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    let response = request(
        &app,
        "GET",
        "/organizations/acme/nodes/missing/_identifiers",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await,
        json!({ "error": ["No such 'nodes': 'missing'."] })
    );

    let response = request(
        &app,
        "GET",
        "/organizations/acme/search/bad_object/_identifiers",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await,
        json!({ "error": ["Unsupported object type: 'search'."] })
    );
}

#[tokio::test]
async fn identifiers_are_get_only() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;
    create_node(&app, "web1").await;

    let response = request(
        &app,
        "POST",
        "/organizations/acme/nodes/web1/_identifiers",
        br"{}",
    )
    .await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response
            .headers()
            .get(header::ALLOW)
            .and_then(|value| value.to_str().ok()),
        Some("GET")
    );
}

#[tokio::test]
async fn identifiers_require_organization_membership() {
    let state = state();
    let app = support::app(state.clone());
    create_org(&app).await;
    create_node(&app, "web1").await;
    support::add_user(&state, "outsider", "outsider@example.test", false);

    let response = app
        .clone()
        .oneshot(support::signed_request(
            "GET",
            "/organizations/acme/nodes/web1/_identifiers",
            b"",
            SignVersion::V1_3,
            "outsider",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(response).await,
        json!({ "error": ["'outsider' not associated with organization 'acme'"] })
    );
}

#[tokio::test]
async fn internal_read_only_routes_report_405_before_authentication() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;
    create_node(&app, "web1").await;
    create_environment(&app, "prod", json!({})).await;
    create_role(&app, json!({ "name": "web", "run_list": [] })).await;

    for (method, path, allow) in [
        (
            "PATCH",
            "/organizations/acme/nodes/web1/_identifiers",
            "GET",
        ),
        ("PATCH", "/organizations/acme/roles/web/environments", "GET"),
        (
            "PUT",
            "/organizations/acme/roles/web/environments/prod",
            "GET",
        ),
        (
            "PUT",
            "/organizations/acme/environments/prod/roles/web",
            "GET",
        ),
        (
            "PATCH",
            "/organizations/acme/validate/organizations/acme/nodes",
            "GET, POST, PUT, DELETE",
        ),
    ] {
        // No signature at all: an auth-first implementation would return 401.
        let response = anon_request(&app, method, path).await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(
            response
                .headers()
                .get(header::ALLOW)
                .and_then(|value| value.to_str().ok()),
            Some(allow),
            "{path}"
        );
    }
}

#[tokio::test]
async fn identifiers_gate_does_not_shadow_mutating_routes() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;

    assert_anonymous_mutations_are_rejected(&app).await;
    exercise_data_bag_item_named_identifiers(&app).await;
    assert_mutation_routes_reach_their_handlers(&app).await;
}

/// These paths share the generic `_identifiers` shape but are real mutating
/// routes. Without `X-Ops-Userid` they must be rejected before routing (401).
async fn assert_anonymous_mutations_are_rejected(app: &axum::Router) {
    for (method, path) in [
        ("PUT", "/organizations/acme/data/secrets/_identifiers"),
        ("DELETE", "/organizations/acme/data/secrets/_identifiers"),
        ("PUT", "/organizations/acme/cookbooks/apache/_identifiers"),
        (
            "DELETE",
            "/organizations/acme/cookbooks/apache/_identifiers",
        ),
        (
            "PUT",
            "/organizations/acme/cookbook_artifacts/book/_identifiers",
        ),
        (
            "DELETE",
            "/organizations/acme/cookbook_artifacts/book/_identifiers",
        ),
    ] {
        let response = anon_request(app, method, path).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }
}

/// A data bag item legitimately named `_identifiers` still works.
async fn exercise_data_bag_item_named_identifiers(app: &axum::Router) {
    let response = request(
        app,
        "POST",
        "/organizations/acme/data",
        br#"{"name":"secrets"}"#,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "creating the secrets data bag must succeed"
    );

    let response = request(
        app,
        "POST",
        "/organizations/acme/data/secrets",
        br#"{"id":"_identifiers","value":"one"}"#,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "creating the _identifiers data bag item must succeed"
    );

    let response = request(
        app,
        "GET",
        "/organizations/acme/data/secrets/_identifiers",
        b"",
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "reading the _identifiers data bag item must succeed"
    );
    assert_eq!(
        body_json(response).await["value"],
        "one",
        "the item carries the value it was created with"
    );

    let response = request(
        app,
        "PUT",
        "/organizations/acme/data/secrets/_identifiers",
        br#"{"id":"_identifiers","value":"two"}"#,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "updating the _identifiers data bag item must succeed"
    );
    assert_eq!(
        body_json(response).await["value"],
        "two",
        "the item carries the updated value"
    );

    let response = request(
        app,
        "DELETE",
        "/organizations/acme/data/secrets/_identifiers",
        b"",
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "deleting the _identifiers data bag item must succeed"
    );
}

/// Signed requests to cookbook/artifact versions named `_identifiers` reach
/// their handlers and fail validation instead of returning 500.
async fn assert_mutation_routes_reach_their_handlers(app: &axum::Router) {
    let response = request(
        app,
        "PUT",
        "/organizations/acme/cookbooks/apache/_identifiers",
        br"{}",
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "the cookbook version route validates the body"
    );

    let response = request(
        app,
        "DELETE",
        "/organizations/acme/cookbooks/apache/_identifiers",
        b"",
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "the cookbook version route rejects the missing version"
    );

    let response = request(
        app,
        "PUT",
        "/organizations/acme/cookbook_artifacts/book/_identifiers",
        br#"{"identifier":"_identifiers"}"#,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "the cookbook artifact route validates the body"
    );

    let response = request(
        app,
        "DELETE",
        "/organizations/acme/cookbook_artifacts/book/_identifiers",
        b"",
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "the cookbook artifact does not exist"
    );
}

#[tokio::test]
async fn validate_reports_the_signing_requestor_for_every_supported_method() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;

    let signed_path = "/organizations/acme/nodes";
    let validation_path = "/organizations/acme/validate/organizations/acme/nodes";
    for method in ["GET", "POST", "PUT", "DELETE"] {
        // Pedant signs the empty validation request body, as it sends no
        // payload for these calls.
        let response = app
            .clone()
            .oneshot(support::signed_request_with_signed_path(
                method,
                validation_path,
                signed_path,
                b"",
                SignVersion::V1_3,
                "pivotal",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "method {method}");
        assert_eq!(
            body_json(response).await,
            json!({ "requestor_name": "pivotal", "requestor_type": "user" })
        );
    }
}

#[tokio::test]
async fn validate_rejects_a_signature_for_a_different_body() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;

    let response = app
        .clone()
        .oneshot(support::signed_request_with_signed_path_and_body(
            "POST",
            "/organizations/acme/validate/organizations/acme/nodes",
            "/organizations/acme/nodes",
            br#"{"foo":"bar"}"#,
            b"",
            SignVersion::V1_3,
            "pivotal",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn validate_rejects_a_signature_for_a_different_path() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;

    let response = app
        .clone()
        .oneshot(support::signed_request_with_signed_path(
            "POST",
            "/organizations/acme/validate/dog",
            "/organizations/acme/nodes",
            br#"{"foo":"bar"}"#,
            SignVersion::V1_3,
            "pivotal",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn validate_reports_clients_and_rejects_unknown_actors() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;

    let client_body = serde_json::to_vec(&json!({
        "name": "web1",
        "public_key": support::PUBLIC_KEY,
    }))
    .unwrap();
    let response = request(&app, "POST", "/organizations/acme/clients", &client_body).await;
    assert_eq!(response.status(), StatusCode::CREATED);

    let response = app
        .clone()
        .oneshot(support::signed_request_with_signed_path(
            "POST",
            "/organizations/acme/validate/organizations/acme/nodes",
            "/organizations/acme/nodes",
            b"",
            SignVersion::V1_3,
            "web1",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({ "requestor_name": "web1", "requestor_type": "client" })
    );

    let response = app
        .clone()
        .oneshot(support::signed_request_with_signed_path(
            "POST",
            "/organizations/acme/validate/organizations/acme/nodes",
            "/organizations/acme/nodes",
            b"",
            SignVersion::V1_3,
            "nobody",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn controls_is_gone_for_every_method_and_credential() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;

    for method in ["POST", "GET", "PUT", "DELETE"] {
        let response = request(&app, method, "/organizations/acme/controls", br"{}").await;
        assert_eq!(response.status(), StatusCode::GONE, "method {method}");
        assert_eq!(
            body_json(response).await,
            json!({ "error": "Resource gone, analytics is no longer supported by Chef Server" })
        );
    }

    // Upstream halts before authentication, so an unsigned request sees the
    // same response.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/organizations/acme/controls")
                .header("x-chef-version", "19.0.0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::GONE);
}

#[tokio::test]
async fn environment_recipes_use_the_best_matching_version() {
    let state = state();
    let app = support::app(state.clone());
    create_org(&app).await;
    create_environment(&app, "prod", json!({})).await;
    create_environment(&app, "pinned", json!({ "apache": "= 1.0.0" })).await;

    seed_cookbook(&state, "apache", "1.0.0", &["default", "one"]);
    seed_cookbook(&state, "apache", "2.0.0", &["default", "two"]);
    seed_cookbook(&state, "nginx", "1.0.0", &["default"]);
    // Nested recipe paths collapse to the basename, matching upstream.
    seed_cookbook(&state, "deep", "1.0.0", &["nested/deep"]);

    let response = request(
        &app,
        "GET",
        "/organizations/acme/environments/prod/recipes",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!(["apache", "apache::two", "deep::deep", "nginx"])
    );

    let response = request(
        &app,
        "GET",
        "/organizations/acme/environments/pinned/recipes",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!(["apache", "apache::one", "deep::deep", "nginx"])
    );

    let response = request(
        &app,
        "GET",
        "/organizations/acme/environments/_default/recipes",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!(["apache", "apache::two", "deep::deep", "nginx"])
    );

    let response = request(
        &app,
        "GET",
        "/organizations/acme/environments/missing/recipes",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await,
        json!({ "error": ["Cannot load environment missing"] })
    );
}

#[tokio::test]
async fn environment_recipes_are_empty_when_constraints_match_nothing() {
    let state = state();
    let app = support::app(state.clone());
    create_org(&app).await;
    create_environment(&app, "impossible", json!({ "apache": "= 9.9.9" })).await;
    seed_cookbook(&state, "apache", "1.0.0", &["default"]);

    let response = request(
        &app,
        "GET",
        "/organizations/acme/environments/impossible/recipes",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, json!([]));
}

#[tokio::test]
async fn role_environment_run_lists_match_upstream() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;
    create_environment(&app, "prod", json!({})).await;
    create_environment(&app, "undeclared", json!({})).await;
    create_role(
        &app,
        json!({
            "name": "web",
            "run_list": ["recipe[base]"],
            "env_run_lists": {
                "prod": ["recipe[prod]"],
                "ghost": [],
            },
        }),
    )
    .await;

    let response = request(
        &app,
        "GET",
        "/organizations/acme/roles/web/environments",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!(["_default", "ghost", "prod"])
    );

    let cases = [
        (
            "/organizations/acme/roles/web/environments/_default",
            json!({ "run_list": ["recipe[base]"] }),
        ),
        (
            "/organizations/acme/roles/web/environments/prod",
            json!({ "run_list": ["recipe[prod]"] }),
        ),
        (
            "/organizations/acme/environments/_default/roles/web",
            json!({ "run_list": ["recipe[base]"] }),
        ),
        (
            "/organizations/acme/environments/prod/roles/web",
            json!({ "run_list": ["recipe[prod]"] }),
        ),
    ];
    for (path, expected) in cases {
        let response = request(&app, "GET", path, b"").await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(body_json(response).await, expected, "{path}");
    }

    // A role with no run list for an existing environment returns null.
    let response = request(
        &app,
        "GET",
        "/organizations/acme/roles/web/environments/undeclared",
        b"",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, json!({ "run_list": null }));
}

#[tokio::test]
async fn role_environment_routes_report_missing_roles_and_environments() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;
    create_environment(&app, "prod", json!({})).await;
    create_role(
        &app,
        json!({
            "name": "web",
            "run_list": [],
            "env_run_lists": { "prod": ["recipe[prod]"] },
        }),
    )
    .await;

    for path in [
        "/organizations/acme/roles/missing/environments",
        "/organizations/acme/roles/missing/environments/prod",
        "/organizations/acme/environments/prod/roles/missing",
    ] {
        let response = request(&app, "GET", path, b"").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            body_json(response).await,
            json!({ "error": ["Cannot load role missing"] }),
            "{path}"
        );
    }

    for (path, environment) in [
        (
            "/organizations/acme/roles/web/environments/missing",
            "missing",
        ),
        ("/organizations/acme/roles/web/environments/ghost", "ghost"),
        (
            "/organizations/acme/environments/missing/roles/web",
            "missing",
        ),
    ] {
        let response = request(&app, "GET", path, b"").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            body_json(response).await,
            json!({ "error": [format!("Cannot load environment {environment}")] }),
            "{path}"
        );
    }
}

#[tokio::test]
async fn role_environments_is_get_only() {
    let state = state();
    let app = support::app(state);
    create_org(&app).await;
    create_role(&app, json!({ "name": "web", "run_list": [] })).await;

    let response = request(
        &app,
        "PUT",
        "/organizations/acme/roles/web/environments",
        br"{}",
    )
    .await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response
            .headers()
            .get(header::ALLOW)
            .and_then(|value| value.to_str().ok()),
        Some("GET")
    );
}
