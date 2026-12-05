//! Strict result ACLs hide unreadable search rows before pagination without
//! changing the reported total.

mod support;

use axum::http::StatusCode;
use microwave_api::AppState;
use microwave_config::Config;
use microwave_crypto::SignVersion;
use microwave_store::{NewNode, Org, Permission, StoredNode};
use serde_json::Value;
use tower::ServiceExt;

/// Which result-ACL mode a search helper sets up.
#[derive(Clone, Copy)]
enum ResultAcls {
    /// Hide every row the actor cannot read.
    Strict,
    /// Return every row, as upstream does by default.
    Lenient,
}

fn config_with(mode: ResultAcls) -> Config {
    let strict = matches!(mode, ResultAcls::Strict);
    Config::from_toml_str(&format!("[search]\nstrict_result_acls = {strict}\n"))
        .expect("the search fixture config parses")
}

/// Alice, the `acme` org, and her membership in the org's `users` group.
async fn alice_reads_acme(state: &AppState) -> Org {
    let alice = support::add_user(state, "alice", "alice@example.com", false);
    let org = support::add_org(state, "acme").await;
    support::associate(state, &org, &alice);
    let users = state
        .sqlite()
        .find_group(&org.id, "users")
        .expect("the users group lookup runs")
        .expect("the organization has a users group");
    state
        .sqlite()
        .add_group_member(&users.authz_id, &alice.authz_id)
        .expect("adding alice to the users group succeeds");
    org
}

/// Create a node owned by `pivotal`, the actor the fixtures deny to.
fn create_node(state: &AppState, org_id: &str, name: &str) -> StoredNode {
    let pivotal = state
        .sqlite()
        .find_user("pivotal")
        .expect("the user lookup runs")
        .expect("the pivotal fixture user exists");
    let body = format!(r#"{{"name":"{name}","chef_environment":"_default","run_list":[]}}"#);
    state
        .sqlite()
        .create_node(
            org_id,
            NewNode {
                name,
                body: &body,
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &pivotal.authz_id,
            },
        )
        .expect("creating the fixture node succeeds")
}

/// Give `target` a READ ACL only `pivotal` satisfies.
fn deny_read(state: &AppState, target: &str) {
    state
        .sqlite()
        .set_acl_for_permission_split(target, Permission::Read, &["pivotal".to_string()], &[], &[])
        .expect("denying read access to the fixture node succeeds");
}

/// Rewrite a node's authz id so a test can control how ids sort.
///
/// Authz ids are random, so an ordering-dependent regression can only be pinned
/// deterministically with ids the test picks. The ACL tables key rows on the
/// target authz id, so they move with the entity.
fn move_node_authz_id(state: &AppState, from: &str, to: &str) {
    let connection = state.sqlite().lock_connection_for_test();
    connection
        .execute_batch("PRAGMA foreign_keys = OFF")
        .expect("the fixture disables foreign keys");
    for sql in [
        "UPDATE authz_entities SET authz_id = ?1 WHERE authz_id = ?2",
        "UPDATE nodes SET authz_id = ?1 WHERE authz_id = ?2",
        "UPDATE authz_acl_actor SET target_authz_id = ?1 WHERE target_authz_id = ?2",
        "UPDATE authz_acl_group SET target_authz_id = ?1 WHERE target_authz_id = ?2",
    ] {
        connection
            .execute(sql, (to, from))
            .expect("the authz id rewrite succeeds");
    }
    connection
        .execute_batch("PRAGMA foreign_keys = ON")
        .expect("the fixture restores foreign keys");
}

async fn search_node_names(state: AppState, path: &str) -> (usize, Vec<String>) {
    let response = support::app(state)
        .oneshot(support::signed_request(
            "GET",
            path,
            b"",
            SignVersion::V1_3,
            "alice",
        ))
        .await
        .expect("the router handles the search request");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the search route must answer 200"
    );
    let body: Value = support::response_json(response).await;
    let names = body["rows"]
        .as_array()
        .expect("a search response carries a rows array")
        .iter()
        .map(|row| {
            row["name"]
                .as_str()
                .expect("every search row carries a string name")
                .to_string()
        })
        .collect();
    (total_rows(&body), names)
}

/// The pre-filter total a search response reports.
fn total_rows(body: &Value) -> usize {
    usize::try_from(
        body["total"]
            .as_u64()
            .expect("a search response carries a numeric total"),
    )
    .expect("the reported total fits in a usize")
}

async fn search(mode: ResultAcls) -> (usize, usize) {
    let state = support::state_with_config(config_with(mode));
    let alice = support::add_user(&state, "alice", "alice@example.com", false);
    let org = support::add_org(&state, "acme").await;
    support::associate(&state, &org, &alice);
    let users = state
        .sqlite()
        .find_group(&org.id, "users")
        .expect("the users group lookup runs")
        .expect("the organization has a users group");
    state
        .sqlite()
        .add_group_member(&users.authz_id, &alice.authz_id)
        .expect("adding alice to the users group succeeds");
    let pivotal = state
        .sqlite()
        .find_user("pivotal")
        .expect("the user lookup runs")
        .expect("the pivotal fixture user exists");
    let body = r#"{"name":"web1","chef_environment":"_default","run_list":[]}"#;
    let node = state
        .sqlite()
        .create_node(
            &org.id,
            NewNode {
                name: "web1",
                body,
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &pivotal.authz_id,
            },
        )
        .expect("creating the fixture node succeeds");
    state
        .sqlite()
        .set_acl_for_permission_split(
            &node.authz_id,
            Permission::Read,
            &["pivotal".to_string()],
            &[],
            &[],
        )
        .expect("denying read access to the fixture node succeeds");

    let response = support::app(state)
        .oneshot(support::signed_request(
            "GET",
            "/organizations/acme/search/node?q=*:*",
            b"",
            SignVersion::V1_3,
            "alice",
        ))
        .await
        .expect("the router handles the search request");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the search route must answer 200"
    );
    let body: Value = support::response_json(response).await;
    (
        total_rows(&body),
        body["rows"]
            .as_array()
            .expect("a search response carries a rows array")
            .len(),
    )
}

#[tokio::test]
async fn strict_result_acls_hide_unreadable_rows_but_keep_the_total() {
    let (total, rows) = search(ResultAcls::Strict).await;
    assert_eq!(total, 1, "upstream reports the pre-filter total");
    assert_eq!(rows, 0, "strict mode must hide rows the actor cannot read");
}

#[tokio::test]
async fn non_strict_search_keeps_upstream_default_behavior() {
    let (total, rows) = search(ResultAcls::Lenient).await;
    assert_eq!(total, 1);
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn strict_filtering_happens_before_pagination() {
    let mut config = microwave_config::Config::default();
    config.search.strict_result_acls = true;
    let state = support::state_with_config(config);
    let alice = support::add_user(&state, "alice", "alice@example.com", false);
    let org = support::add_org(&state, "acme").await;
    support::associate(&state, &org, &alice);
    let users = state
        .sqlite()
        .find_group(&org.id, "users")
        .unwrap()
        .unwrap();
    state
        .sqlite()
        .add_group_member(&users.authz_id, &alice.authz_id)
        .unwrap();
    let pivotal = state.sqlite().find_user("pivotal").unwrap().unwrap();
    for name in ["web1", "web2"] {
        let body = format!(r#"{{"name":"{name}","chef_environment":"_default","run_list":[]}}"#);
        state
            .sqlite()
            .create_node(
                &org.id,
                NewNode {
                    name,
                    body: &body,
                    environment: "_default",
                    policy_name: None,
                    policy_group: None,
                    creator_authz_id: &pivotal.authz_id,
                },
            )
            .unwrap();
    }
    let web1 = state.sqlite().find_node(&org.id, "web1").unwrap().unwrap();
    state
        .sqlite()
        .set_acl_for_permission_split(
            &web1.authz_id,
            Permission::Read,
            &["pivotal".to_string()],
            &[],
            &[],
        )
        .unwrap();

    let response = support::app(state)
        .oneshot(support::signed_request(
            "GET",
            "/organizations/acme/search/node?q=*:*&start=0&rows=1",
            b"",
            SignVersion::V1_3,
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = support::response_json(response).await;
    assert_eq!(body["total"], 2);
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);
    assert_eq!(body["rows"][0]["name"], "web2");
}

/// Upstream's `oc_chef_authz:get_data_for_id/4` returned as soon as the sorted
/// denied-id list was exhausted and dropped every permitted resource sorting
/// after the largest denied authz id. A strict-mode filter that batches ids
/// into a sorted merge must keep the rows past that point.
#[tokio::test]
async fn strict_result_acls_keep_permitted_rows_past_the_largest_denied_authz_id() {
    let state = support::state_with_config(config_with(ResultAcls::Strict));
    let org = alice_reads_acme(&state).await;
    let first = create_node(&state, &org.id, "node-a");
    let denied = create_node(&state, &org.id, "node-b");
    let last = create_node(&state, &org.id, "node-c");
    // Sort order by authz id: a < m < z. Only `node-b` is denied, so both
    // `node-a` and `node-c` are readable even though `node-c` sorts last.
    move_node_authz_id(&state, &first.authz_id, &"a".repeat(32));
    move_node_authz_id(&state, &denied.authz_id, &"m".repeat(32));
    move_node_authz_id(&state, &last.authz_id, &"z".repeat(32));
    deny_read(&state, &"m".repeat(32));

    let (total, names) = search_node_names(state, "/organizations/acme/search/node?q=*:*").await;

    assert_eq!(total, 3, "upstream reports the pre-filter total");
    assert_eq!(names, vec!["node-a".to_string(), "node-c".to_string()]);
}

/// The same early return dropped every result when the denied list was empty:
/// `get_data_for_id([], Resources, [], [])` discarded `Resources` instead of
/// permitting all of it.
#[tokio::test]
async fn strict_result_acls_return_every_row_when_nothing_is_denied() {
    let state = support::state_with_config(config_with(ResultAcls::Strict));
    let org = alice_reads_acme(&state).await;
    create_node(&state, &org.id, "web1");
    create_node(&state, &org.id, "web2");

    let (total, names) = search_node_names(state, "/organizations/acme/search/node?q=*:*").await;

    assert_eq!(total, 2);
    assert_eq!(names, vec!["web1".to_string(), "web2".to_string()]);
}
