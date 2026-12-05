//! Live-crawler tests against a signed local axum fixture.

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use microwave_authz::DEFAULT_CONTAINERS;
use microwave_crypto::{
    decode_signature, parse_sign_header, verify_request, AuthHeaders, CanonicalRequest,
};
use microwave_migrate::{
    crawl_from_api, from_api_with_options, from_api_with_options_with_summary, import,
    write_snapshot, FromApiOptions, MigrateError,
};
use microwave_objectstore::md5_hex;
use microwave_store::{ActorType, NewNode, Permission, SqliteStore};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const PUBLIC_KEY: &str = include_str!("../../microwave-crypto/tests/fixtures/test_key_pub.pem");
const PRIVATE_KEY: &str = include_str!("../../microwave-crypto/tests/fixtures/test_key.pem");
const CHECKSUM: &str = "0123456789abcdef0123456789abcdef";
const ORG_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const NODE_BODY: &str = r#"{"name":"web1","json_class":"Chef::Node","chef_type":"node","chef_environment":"_default","run_list":["role[web]"],"normal":{"tags":["blue"]}}"#;
const ROLE_BODY: &str = r#"{"name":"web","json_class":"Chef::Role","chef_type":"role","run_list":["recipe[app::default]"],"default_attributes":{},"override_attributes":{}}"#;
const ENVIRONMENT_BODY: &str = r#"{"name":"production","json_class":"Chef::Environment","chef_type":"environment","cookbook_versions":{},"default_attributes":{"tier":"prod"},"override_attributes":{}}"#;
const DATA_BAG_ITEM_BODY: &str =
    r#"{"id":"database","host":"db.example.com","password":"from-a-secret-store"}"#;
const COOKBOOK_BODY: &str = r#"{"name":"app-1.2.3","cookbook":"app","version":"1.2.3","frozen?":false,"metadata":{"name":"app","version":"1.2.3","long_description":"An app","dependencies":{"apt":">= 0.0.0"},"attributes":{}},"recipes":[{"name":"default.rb","path":"recipes/default.rb","checksum":"0123456789abcdef0123456789abcdef","specificity":"default"}],"chef_type":"cookbook_version","json_class":"Chef::CookbookVersion"}"#;
const POLICY_BODY: &str = r#"{"name":"app","revision_id":"rev1","run_list":["recipe[app::default]"],"cookbook_locks":{}}"#;

#[derive(Clone)]
struct AppState {
    routes: Arc<HashMap<String, Route>>,
    records: Arc<Mutex<Vec<Recorded>>>,
}

#[derive(Clone)]
struct Route {
    status: u16,
    body: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    verified: bool,
    verification_error: Option<String>,
}

fn json_route(value: &Value) -> Route {
    Route {
        status: 200,
        body: serde_json::to_string(&value)
            .expect("to_string failed")
            .into_bytes(),
    }
}

fn text_route(status: u16, body: impl Into<String>) -> Route {
    Route {
        status,
        body: body.into().into_bytes(),
    }
}

fn bytes_route(status: u16, body: impl Into<Vec<u8>>) -> Route {
    Route {
        status,
        body: body.into(),
    }
}

fn start_server<I, S>(routes: I) -> (String, Arc<Mutex<Vec<Recorded>>>)
where
    I: IntoIterator<Item = (S, Route)>,
    S: Into<String>,
{
    let routes: HashMap<String, Route> = routes
        .into_iter()
        .map(|(path, route)| (path.into(), route))
        .collect();
    let records = Arc::new(Mutex::new(Vec::new()));
    let state = AppState {
        routes: Arc::new(routes),
        records: Arc::clone(&records),
    };
    let app = Router::new().fallback(handle).with_state(state);

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind failed");
    listener
        .set_nonblocking(true)
        .expect("set_nonblocking failed");
    let address = listener.local_addr().expect("local_addr failed");
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("new failed");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("from_std failed");
            axum::serve(listener, app)
                .await
                .expect("the test server task failed");
        });
    });

    (format!("http://{address}"), records)
}

async fn handle(State(state): State<AppState>, request: Request) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let headers = request.headers().clone();
    let body = axum::body::to_bytes(request.into_body(), 10 * 1024 * 1024)
        .await
        .unwrap_or_default();

    let (verified, verification_error) = verify_signature(&method, &path, &headers, &body);
    let mut header_map = HashMap::new();
    for (name, value) in &headers {
        header_map.insert(
            name.as_str().to_ascii_lowercase(),
            value.to_str().unwrap_or_default().to_string(),
        );
    }
    state
        .records
        .lock()
        .expect("test mutex poisoned")
        .push(Recorded {
            method: method.to_string(),
            path: path.clone(),
            headers: header_map,
            verified,
            verification_error,
        });

    match state.routes.get(&path) {
        Some(route) => {
            let status = StatusCode::from_u16(route.status).expect("from_u16 failed");
            (
                status,
                [(header::CONTENT_TYPE, "application/json")],
                route.body.clone(),
            )
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"not found"}"#.to_string(),
        )
            .into_response(),
    }
}

fn verify_signature(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> (bool, Option<String>) {
    match verify_signature_inner(method, path, headers, body) {
        Ok(()) => (true, None),
        Err(error) => (false, Some(error)),
    }
}

fn verify_signature_inner(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), String> {
    let sign = header(headers, "x-ops-sign")?;
    let version = parse_sign_header(&sign).map_err(|error| error.to_string())?;
    let user_id = header(headers, "x-ops-userid")?;
    let timestamp = header(headers, "x-ops-timestamp")?;
    let content_hash = header(headers, "x-ops-content-hash")?;
    let api_version = header(headers, "x-ops-server-api-version")?;

    let mut lines = Vec::new();
    for index in 1..=64 {
        match headers.get(format!("x-ops-authorization-{index}")) {
            Some(value) => lines.push(value.to_str().map_err(|error| error.to_string())?),
            None => break,
        }
    }
    let signature = decode_signature(&lines).map_err(|error| error.to_string())?;

    let auth = AuthHeaders {
        version,
        user_id: user_id.clone(),
        timestamp: timestamp.clone(),
        content_hash,
        signature,
    };
    let request = CanonicalRequest {
        method: method.as_str(),
        path,
        body,
        user_id: &user_id,
        timestamp: &timestamp,
        api_version: Some(&api_version),
        version,
    };
    verify_request(PUBLIC_KEY, &auth, &request).map_err(|error| error.to_string())
}

fn header(headers: &HeaderMap, name: &str) -> Result<String, String> {
    headers
        .get(name)
        .ok_or_else(|| format!("missing {name} header"))?
        .to_str()
        .map(str::to_string)
        .map_err(|error| error.to_string())
}

fn write_key(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("migrator.pem");
    std::fs::write(&path, PRIVATE_KEY).expect("write failed");
    path
}

fn options(url: &str, dir: &std::path::Path) -> FromApiOptions {
    FromApiOptions::new(url, "migrator", write_key(dir), dir.join("snapshot.json"))
}

fn acl(actors: &[&str], groups: &[&str]) -> Value {
    json!({
        "create": {"actors": actors, "groups": groups},
        "read": {"actors": actors, "groups": groups},
        "update": {"actors": actors, "groups": groups},
        "delete": {"actors": actors, "groups": groups},
        "grant": {"actors": actors, "groups": groups},
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "one route table describing the whole fixture server; splitting it would hide which routes the crawler sees"
)]
fn full_routes() -> Vec<(&'static str, Route)> {
    vec![
        (
            "/organizations",
            json_route(&json!({"acme": "/organizations/acme", "beta": "/organizations/beta"})),
        ),
        (
            "/organizations/acme",
            json_route(&json!({
                "name": "acme",
                "full_name": "Acme Corp",
                "guid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            })),
        ),
        (
            "/organizations/beta",
            json_route(&json!({
                "name": "beta",
                "full_name": "Beta Inc",
                "guid": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            })),
        ),
        (
            "/users",
            json_route(&json!({
                "alice": "/users/alice",
                "bob": "/users/bob"
            })),
        ),
        (
            "/users/alice",
            json_route(&json!({
                "username": "alice",
                "email": "alice@example.com",
                "display_name": "Alice",
                "first_name": "Alice",
                "middle_name": "",
                "last_name": "Liddell",
                "recovery_authentication_enabled": true,
                "external_authentication_uid": "alice-ldap"
            })),
        ),
        (
            "/users/bob",
            json_route(&json!({
                "username": "bob",
                "email": "bob@example.com",
                "display_name": "Bob"
            })),
        ),
        (
            "/users/alice/keys",
            json_route(&json!([
                {"name": "default", "uri": "/users/alice/keys/default", "expired": false}
            ])),
        ),
        (
            "/users/alice/keys/default",
            json_route(&json!({
                "name": "default",
                "public_key": PUBLIC_KEY,
                "expiration_date": "infinity"
            })),
        ),
        (
            "/users/alice/_acl",
            json_route(&acl(&["alice", "bob"], &[])),
        ),
        (
            "/organizations/acme/users",
            json_route(&json!([
                {"user": {"username": "alice"}},
                {"user": {"username": "bob"}}
            ])),
        ),
        (
            "/organizations/acme/clients",
            json_route(&json!({"web": "/organizations/acme/clients/web"})),
        ),
        (
            "/organizations/acme/clients/web",
            json_route(&json!({
                "name": "web",
                "clientname": "web",
                "validator": false,
                "orgname": "acme",
                "public_key": PUBLIC_KEY
            })),
        ),
        (
            "/organizations/acme/clients/web/keys",
            json_route(&json!([
                {
                    "name": "default",
                    "uri": "/organizations/acme/clients/web/keys/default",
                    "expired": false
                }
            ])),
        ),
        (
            "/organizations/acme/clients/web/keys/default",
            json_route(&json!({
                "name": "default",
                "public_key": PUBLIC_KEY,
                "expiration_date": "infinity"
            })),
        ),
        (
            "/organizations/acme/clients/web/_acl",
            json_route(&acl(&["web", "alice"], &["clients"])),
        ),
        (
            "/organizations/acme/groups",
            json_route(&json!({
                "admins": "/organizations/acme/groups/admins",
                "clients": "/organizations/acme/groups/clients",
                "users": "/organizations/acme/groups/users"
            })),
        ),
        (
            "/organizations/acme/groups/admins",
            json_route(&json!({
                "name": "admins",
                "groupname": "admins",
                "actors": ["alice"],
                "users": ["alice"],
                "clients": [],
                "groups": ["users"]
            })),
        ),
        (
            "/organizations/acme/groups/clients",
            json_route(&json!({
                "name": "clients",
                "groupname": "clients",
                "actors": ["web"],
                "users": [],
                "clients": ["web"],
                "groups": []
            })),
        ),
        (
            "/organizations/acme/groups/users",
            json_route(&json!({
                "name": "users",
                "groupname": "users",
                "actors": ["alice", "bob"],
                "users": ["alice", "bob"],
                "clients": [],
                "groups": []
            })),
        ),
        (
            "/organizations/acme/nodes",
            json_route(&json!({"web1": "/organizations/acme/nodes/web1"})),
        ),
        ("/organizations/acme/nodes/web1", text_route(200, NODE_BODY)),
        (
            "/organizations/acme/nodes/web1/_acl",
            json_route(&acl(&["alice", "bob"], &["admins"])),
        ),
        (
            "/organizations/acme/roles",
            json_route(&json!({"web": "/organizations/acme/roles/web"})),
        ),
        ("/organizations/acme/roles/web", text_route(200, ROLE_BODY)),
        (
            "/organizations/acme/environments",
            json_route(&json!({
                "_default": "/organizations/acme/environments/_default",
                "production": "/organizations/acme/environments/production"
            })),
        ),
        (
            "/organizations/acme/environments/_default",
            json_route(&json!({
                "name": "_default",
                "json_class": "Chef::Environment",
                "chef_type": "environment",
                "cookbook_versions": {},
                "default_attributes": {},
                "override_attributes": {}
            })),
        ),
        (
            "/organizations/acme/environments/production",
            text_route(200, ENVIRONMENT_BODY),
        ),
        (
            "/organizations/acme/data",
            json_route(&json!({"secrets": "/organizations/acme/data/secrets"})),
        ),
        (
            "/organizations/acme/data/secrets",
            json_route(&json!({"database": "/organizations/acme/data/secrets/database"})),
        ),
        (
            "/organizations/acme/data/secrets/database",
            text_route(200, DATA_BAG_ITEM_BODY),
        ),
        (
            "/organizations/acme/cookbooks",
            json_route(&json!({
                "app": {
                    "url": "/organizations/acme/cookbooks/app",
                    "versions": {
                        "1.2.3": [
                            {"version": "1.2.3", "url": "/organizations/acme/cookbooks/app/1.2.3"}
                        ]
                    }
                }
            })),
        ),
        (
            "/organizations/acme/cookbooks/app",
            json_route(&json!({
                "app": {
                    "url": "/organizations/acme/cookbooks/app/1.2.3",
                    "versions": [
                        {"version": "1.2.3", "url": "/organizations/acme/cookbooks/app/1.2.3"}
                    ]
                }
            })),
        ),
        (
            "/organizations/acme/cookbooks/app/1.2.3",
            text_route(200, COOKBOOK_BODY),
        ),
        (
            "/organizations/acme/policies",
            json_route(&json!({
                "app": {
                    "uri": "/organizations/acme/policies/app",
                    "revisions": {"rev1": {}}
                }
            })),
        ),
        (
            "/organizations/acme/policies/app",
            json_route(&json!({
                "name": "app",
                "revisions": {"rev1": {}}
            })),
        ),
        (
            "/organizations/acme/policies/app/revisions/rev1",
            text_route(200, POLICY_BODY),
        ),
        (
            "/organizations/acme/policy_groups",
            json_route(&json!({
                "production": {
                    "uri": "/organizations/acme/policy_groups/production",
                    "policies": {"app": {"revision_id": "rev1"}}
                }
            })),
        ),
        (
            "/organizations/acme/policy_groups/production",
            json_route(&json!({
                "name": "production",
                "policies": {"app": {"revision_id": "rev1"}}
            })),
        ),
        (
            "/organizations/acme/organizations/_acl",
            json_route(&acl(&["alice"], &["admins"])),
        ),
    ]
}

/// Minimal metadata routes for a single `acme` organization with one cookbook
/// version. Optional collections and ACLs fall through to 404 and are skipped.
fn blob_crawl_routes(version_body: &Value) -> Vec<(&'static str, Route)> {
    let cookbook = json!({
        "url": "/organizations/acme/cookbooks/app",
        "versions": {
            "1.2.3": [
                {"version": "1.2.3", "url": "/organizations/acme/cookbooks/app/1.2.3"}
            ]
        }
    });
    vec![
        (
            "/organizations/acme",
            json_route(&json!({
                "name": "acme",
                "full_name": "Acme Corp",
                "guid": ORG_ID
            })),
        ),
        (
            "/organizations/acme/cookbooks",
            json_route(&json!({"app": cookbook})),
        ),
        (
            "/organizations/acme/cookbooks/app",
            json_route(&json!({"app": cookbook})),
        ),
        (
            "/organizations/acme/cookbooks/app/1.2.3",
            json_route(version_body),
        ),
    ]
}

fn cookbook_version_with_files(files: &Value) -> Value {
    json!({
        "name": "app-1.2.3",
        "cookbook": "app",
        "version": "1.2.3",
        "frozen?": false,
        "metadata": {"name": "app", "version": "1.2.3"},
        "files": files,
        "chef_type": "cookbook_version",
        "json_class": "Chef::CookbookVersion"
    })
}

fn org_blob_path(bookshelf: &std::path::Path, checksum: &str) -> std::path::PathBuf {
    bookshelf
        .join(format!("organization-{ORG_ID}"))
        .join(format!("checksum-{checksum}"))
}

fn blob_request_count(records: &Arc<Mutex<Vec<Recorded>>>, path: &str) -> usize {
    records
        .lock()
        .expect("test mutex poisoned")
        .iter()
        .filter(|record| record.path == path)
        .count()
}

#[test]
fn downloads_absolute_cookbook_blobs_into_the_local_object_store() {
    let dir = tempfile::tempdir().unwrap();
    let first = b"first cookbook file\n".to_vec();
    let second = b"second cookbook file\n".to_vec();
    let first_md5 = md5_hex(&first);
    let second_md5 = md5_hex(&second);

    let (blob_url, blob_records) = start_server(vec![
        ("/blobs/first", bytes_route(200, first.clone())),
        ("/blobs/second", bytes_route(200, second.clone())),
    ]);
    let version = cookbook_version_with_files(&json!([
        {
            "name": "first.txt",
            "path": "files/first.txt",
            "checksum": first_md5,
            "url": format!("{blob_url}/blobs/first?X-Amz-Signature=blob-secret")
        },
        {
            "name": "second.txt",
            "path": "root_files/second.txt",
            "checksum": second_md5,
            "url": format!("{blob_url}/blobs/second?X-Amz-Credential=blob-credential")
        }
    ]));

    let (url, _records) = start_server(blob_crawl_routes(&version));
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    let bookshelf = dir.path().join("bookshelf");
    options.bookshelf_dir = Some(bookshelf.clone());

    let summary = from_api_with_options_with_summary(&options).unwrap();
    assert_eq!(summary.downloaded, 2);
    assert_eq!(summary.skipped, 0);

    assert_eq!(
        std::fs::read(org_blob_path(&bookshelf, &first_md5)).unwrap(),
        first
    );
    assert_eq!(
        std::fs::read(org_blob_path(&bookshelf, &second_md5)).unwrap(),
        second
    );

    let text = std::fs::read_to_string(dir.path().join("snapshot.json")).unwrap();
    let document: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        document["source"]["data_dir"],
        Value::String(bookshelf.display().to_string())
    );

    assert_eq!(blob_request_count(&blob_records, "/blobs/first"), 1);
    assert_eq!(blob_request_count(&blob_records, "/blobs/second"), 1);
    // Absolute presigned URLs are fetched directly, without Chef signing.
    let records = blob_records.lock().unwrap();
    assert!(records
        .iter()
        .all(|record| !record.headers.contains_key("x-ops-sign")));
}

#[test]
fn a_second_crawl_skips_existing_cookbook_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let body = b"idempotent cookbook file\n".to_vec();
    let checksum = md5_hex(&body);
    let (blob_url, blob_records) =
        start_server(vec![("/blobs/one", bytes_route(200, body.clone()))]);
    let version = cookbook_version_with_files(&json!([
        {
            "name": "one.txt",
            "path": "files/one.txt",
            "checksum": checksum,
            "url": format!("{blob_url}/blobs/one")
        }
    ]));

    let (url, _records) = start_server(blob_crawl_routes(&version));
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    options.bookshelf_dir = Some(dir.path().join("bookshelf"));

    let first = from_api_with_options_with_summary(&options).unwrap();
    assert_eq!(first.downloaded, 1);
    assert_eq!(first.skipped, 0);
    assert_eq!(blob_request_count(&blob_records, "/blobs/one"), 1);

    let second = from_api_with_options_with_summary(&options).unwrap();
    assert_eq!(second.downloaded, 0);
    assert_eq!(second.skipped, 1);
    assert_eq!(
        blob_request_count(&blob_records, "/blobs/one"),
        1,
        "an existing blob must not be requested again"
    );
    assert_eq!(
        std::fs::read(org_blob_path(&dir.path().join("bookshelf"), &checksum)).unwrap(),
        body
    );
}

#[test]
fn a_checksum_mismatch_aborts_without_leaving_a_blob_or_leaking_the_url() {
    let dir = tempfile::tempdir().unwrap();
    let returned = b"tampered cookbook file\n".to_vec();
    let expected = md5_hex(b"expected cookbook file\n");
    let (blob_url, _blob_records) =
        start_server(vec![("/blobs/tampered", bytes_route(200, returned))]);
    let version = cookbook_version_with_files(&json!([
        {
            "name": "tampered.txt",
            "path": "files/tampered.txt",
            "checksum": expected,
            "url": format!(
                "{blob_url}/blobs/tampered?X-Amz-Signature=super-secret-token"
            )
        }
    ]));

    let (url, _records) = start_server(blob_crawl_routes(&version));
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    let bookshelf = dir.path().join("bookshelf");
    options.bookshelf_dir = Some(bookshelf.clone());

    let error = from_api_with_options(&options).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("checksum mismatch"), "{message}");
    assert!(message.contains(&expected), "{message}");
    assert!(!message.contains("super-secret-token"), "{message}");
    assert!(!message.contains("X-Amz-Signature"), "{message}");
    assert!(!message.contains("?<redacted>="), "{message}");

    assert!(!org_blob_path(&bookshelf, &expected).exists());
    assert!(!dir.path().join("snapshot.json").exists());
    if bookshelf.is_dir() {
        let mut entries = std::fs::read_dir(&bookshelf).unwrap();
        assert!(
            entries.next().is_none(),
            "a failed blob must not leave a file"
        );
    }
}

#[test]
fn metadata_only_crawl_does_not_request_or_write_cookbook_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let body = b"metadata only cookbook file\n".to_vec();
    let checksum = md5_hex(&body);
    let (blob_url, blob_records) = start_server(vec![("/blobs/unused", bytes_route(200, body))]);
    let version = cookbook_version_with_files(&json!([
        {
            "name": "unused.txt",
            "path": "files/unused.txt",
            "checksum": checksum,
            "url": format!("{blob_url}/blobs/unused")
        }
    ]));

    let (url, _records) = start_server(blob_crawl_routes(&version));
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());

    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.cookbook_version_checksums.len(), 1);
    assert_eq!(
        snapshot.data.cookbook_version_checksums[0].checksum,
        checksum
    );
    assert!(snapshot.source.data_dir.is_none());
    assert!(!dir.path().join("bookshelf").exists());
    assert_eq!(blob_records.lock().unwrap().len(), 0);
}

#[test]
fn resolves_a_relative_cookbook_blob_url_against_the_base_url() {
    let dir = tempfile::tempdir().unwrap();
    let body = b"relative cookbook file\n".to_vec();
    let checksum = md5_hex(&body);
    let version = cookbook_version_with_files(&json!([
        {
            "name": "relative.txt",
            "path": "files/relative.txt",
            "checksum": checksum,
            "url": "/blobs/relative"
        }
    ]));

    let mut routes = blob_crawl_routes(&version);
    routes.push(("/blobs/relative", bytes_route(200, body.clone())));
    let (url, records) = start_server(routes);
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    let bookshelf = dir.path().join("bookshelf");
    options.bookshelf_dir = Some(bookshelf.clone());

    let summary = from_api_with_options_with_summary(&options).unwrap();
    assert_eq!(summary.downloaded, 1);
    assert_eq!(
        std::fs::read(org_blob_path(&bookshelf, &checksum)).unwrap(),
        body
    );

    let records = records.lock().unwrap();
    let blob_record = records
        .iter()
        .find(|record| record.path == "/blobs/relative")
        .expect("relative blob URL was requested from the base server");
    assert!(
        blob_record.verified,
        "a relative blob URL must use Chef signing: {:?}",
        blob_record.verification_error
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a single ordered end-to-end scenario; the step order is part of the behaviour under test"
)]
fn crawls_a_legacy_server_with_signed_requests_and_a_complete_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let (url, records) = start_server(full_routes());
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    from_api_with_options(&options).unwrap();

    let snapshot_path = dir.path().join("snapshot.json");
    let text = std::fs::read_to_string(&snapshot_path).unwrap();
    let document: Value = serde_json::from_str(&text).unwrap();

    assert_eq!(document["format"], "microwave-server-snapshot");
    assert_eq!(document["version"], 1);
    assert_eq!(document["source"]["kind"], "legacy-api");
    assert_eq!(document["source"]["url"], url);
    assert!(document["source"]["data_dir"].is_null());

    let orgs = document["data"]["orgs"].as_array().unwrap();
    assert_eq!(orgs.len(), 1);
    assert_eq!(orgs[0]["name"], "acme");
    assert_eq!(orgs[0]["full_name"], "Acme Corp");
    assert_eq!(orgs[0]["id"], "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");

    let users = document["data"]["users"].as_array().unwrap();
    assert_eq!(users.len(), 2);
    let alice = users
        .iter()
        .find(|user| user["username"] == "alice")
        .unwrap();
    assert_eq!(alice["email"], "alice@example.com");
    assert_eq!(alice["recovery_authentication_enabled"], true);
    assert_eq!(alice["external_authentication_uid"], "alice-ldap");
    assert_eq!(alice["password_hash"], "");
    assert_eq!(alice["password_salt"], "");
    assert!(!text.contains("BEGIN RSA PRIVATE KEY"));
    assert!(!text.contains("BEGIN PRIVATE KEY"));

    let clients = document["data"]["clients"].as_array().unwrap();
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0]["name"], "web");
    assert_eq!(clients[0]["validator"], false);

    let keys = document["data"]["actor_keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    assert!(keys
        .iter()
        .any(|key| key["actor_type"] == "user" && key["public_key"] == PUBLIC_KEY));
    assert!(keys
        .iter()
        .any(|key| key["actor_type"] == "client" && key["public_key"] == PUBLIC_KEY));

    assert_eq!(
        document["data"]["org_user_associations"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let groups = document["data"]["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 3);
    assert!(document["data"]["authz_group_actors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["group_authz_id"] == groups[0]["authz_id"]
            && row["actor_authz_id"] == alice["authz_id"]));
    assert!(document["data"]["authz_group_groups"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["parent_group_authz_id"] == groups[0]["authz_id"]
            && row["child_group_authz_id"] == groups[2]["authz_id"]));

    let nodes = document["data"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["name"], "web1");
    assert_eq!(nodes[0]["environment"], "_default");
    assert_eq!(nodes[0]["serialized_object"], NODE_BODY);

    let roles = document["data"]["roles"].as_array().unwrap();
    assert_eq!(roles.len(), 1);
    assert_eq!(roles[0]["name"], "web");
    assert_eq!(roles[0]["serialized_object"], ROLE_BODY);

    let environments = document["data"]["environments"].as_array().unwrap();
    assert_eq!(environments.len(), 2);
    assert!(environments
        .iter()
        .any(|environment| environment["name"] == "production"));

    let data_bags = document["data"]["data_bags"].as_array().unwrap();
    assert_eq!(data_bags.len(), 1);
    assert_eq!(data_bags[0]["name"], "secrets");
    let bag_body: Value =
        serde_json::from_str(data_bags[0]["serialized_object"].as_str().unwrap()).unwrap();
    assert_eq!(bag_body["name"], "secrets");
    assert_eq!(bag_body["json_class"], "Chef::DataBag");
    assert_eq!(bag_body["chef_type"], "data_bag");
    let items = document["data"]["data_bag_items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["data_bag_name"], "secrets");
    assert_eq!(items[0]["item_name"], "database");
    assert_eq!(items[0]["serialized_object"], DATA_BAG_ITEM_BODY);

    let cookbooks = document["data"]["cookbooks"].as_array().unwrap();
    assert_eq!(cookbooks.len(), 1);
    assert_eq!(cookbooks[0]["name"], "app");
    let versions = document["data"]["cookbook_versions"].as_array().unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0]["name"], "app");
    assert_eq!(versions[0]["major"], 1);
    assert_eq!(versions[0]["minor"], 2);
    assert_eq!(versions[0]["patch"], 3);
    assert_eq!(versions[0]["frozen"], false);
    assert_eq!(versions[0]["serialized_object"], COOKBOOK_BODY);
    assert_eq!(
        versions[0]["metadata"],
        json!({
            "name": "app",
            "version": "1.2.3",
            "long_description": "An app",
            "dependencies": {"apt": ">= 0.0.0"},
            "attributes": {}
        })
        .to_string()
    );
    assert_eq!(document["data"]["checksums"][0]["checksum"], CHECKSUM);
    assert_eq!(
        document["data"]["cookbook_version_checksums"][0]["checksum"],
        CHECKSUM
    );

    let policies = document["data"]["policies"].as_array().unwrap();
    assert_eq!(policies.len(), 1);
    assert_eq!(policies[0]["name"], "app");
    let revisions = document["data"]["policy_revisions"].as_array().unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0]["revision_id"], "rev1");
    assert_eq!(revisions[0]["serialized_object"], POLICY_BODY);
    let policy_groups = document["data"]["policy_groups"].as_array().unwrap();
    assert_eq!(policy_groups.len(), 1);
    assert_eq!(policy_groups[0]["name"], "production");
    let associations = document["data"]["policy_group_revision_associations"]
        .as_array()
        .unwrap();
    assert_eq!(associations.len(), 1);
    assert_eq!(associations[0]["policy_revision_name"], "app");
    assert_eq!(associations[0]["policy_revision_revision_id"], "rev1");

    let acl_actors = document["data"]["authz_acl_actor"].as_array().unwrap();
    assert!(acl_actors.iter().any(|row| {
        row["target_authz_id"] == nodes[0]["authz_id"]
            && row["permission"] == "read"
            && row["actor_authz_id"] == alice["authz_id"]
    }));
    assert!(acl_actors.iter().any(|row| {
        row["target_authz_id"] == nodes[0]["authz_id"]
            && row["permission"] == "update"
            && row["actor_authz_id"]
                == users.iter().find(|user| user["username"] == "bob").unwrap()["authz_id"]
    }));
    assert!(document["data"]["authz_acl_group"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["target_authz_id"] == nodes[0]["authz_id"]
            && row["permission"] == "read"
            && row["group_authz_id"] == groups[0]["authz_id"]));

    // The crawler output must be directly importable by the local importer.
    let target = tempfile::tempdir().unwrap();
    import(target.path(), &snapshot_path).unwrap();
    let store = SqliteStore::open(&target.path().join("microwave.db")).unwrap();
    let imported_org = store.find_org("acme").unwrap().unwrap();
    assert_eq!(imported_org.id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let imported_alice = store.find_user("alice").unwrap().unwrap();
    assert!(store
        .is_user_in_org(&imported_org.id, &imported_alice.id)
        .unwrap());
    let imported_node = store.find_node(&imported_org.id, "web1").unwrap().unwrap();
    assert_eq!(imported_node.serialized_object, NODE_BODY);
    assert_eq!(imported_node.environment, "_default");
    let alice_authz = alice["authz_id"].as_str().unwrap();
    let bob_authz = users.iter().find(|user| user["username"] == "bob").unwrap()["authz_id"]
        .as_str()
        .unwrap();
    assert!(store
        .check_permission(alice_authz, &imported_node.authz_id, Permission::Read)
        .unwrap());
    assert!(store
        .check_permission(bob_authz, &imported_node.authz_id, Permission::Update)
        .unwrap());
    assert!(store
        .find_client(&imported_org.id, "web")
        .unwrap()
        .is_some());
    assert!(store.find_role(&imported_org.id, "web").unwrap().is_some());
    assert!(store
        .find_environment(&imported_org.id, "production")
        .unwrap()
        .is_some());
    assert!(store
        .find_data_bag_item(&imported_org.id, "secrets", "database")
        .unwrap()
        .is_some());
    let imported_cookbook = store
        .find_cookbook_version(&imported_org.id, "app", "1.2.3")
        .unwrap()
        .unwrap();
    assert_eq!(imported_cookbook.checksums, vec![CHECKSUM.to_string()]);
    let imported_revision = store
        .find_policy_revision(&imported_org.id, "app", "rev1")
        .unwrap()
        .unwrap();
    assert_eq!(imported_revision.serialized_object, POLICY_BODY);
    assert!(store
        .find_policy_group_association(&imported_org.id, "production", "app")
        .unwrap()
        .is_some());
    assert!(store
        .find_actor_key(alice["id"].as_str().unwrap(), ActorType::User, "default")
        .unwrap()
        .is_some());

    let records = records.lock().unwrap();
    assert_ne!(records.len(), 0);
    for record in records.iter() {
        assert!(
            record.verified,
            "unsigned or invalid request {} {}: {:?}",
            record.method, record.path, record.verification_error
        );
    }
    assert!(records
        .iter()
        .all(|record| record.headers["x-ops-userid"] == "migrator"));
    assert!(records.iter().all(|record| {
        record.headers["x-ops-sign"] == "algorithm=sha256;version=1.3;"
            && record.headers["x-ops-server-api-version"] == "2"
            && !record.headers["x-ops-content-hash"].is_empty()
            && record.headers.contains_key("x-ops-authorization-1")
            && !record.headers["x-ops-timestamp"].is_empty()
    }));
    assert!(records
        .iter()
        .any(|record| record.path == "/organizations/acme/nodes/web1"));
    // --org skips the organization list and every other organization.
    assert!(!records.iter().any(|record| record.path == "/organizations"));
    assert!(!records
        .iter()
        .any(|record| record.path.starts_with("/organizations/beta")));
}

#[test]
fn honours_the_requested_api_version() {
    let dir = tempfile::tempdir().unwrap();
    let (url, records) = start_server(vec![(
        "/organizations/acme",
        json_route(&json!({"name": "acme", "full_name": "Acme"})),
    )]);
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    options.api_version = 1;
    from_api_with_options(&options).unwrap();

    let records = records.lock().unwrap();
    assert_ne!(records.len(), 0);
    assert!(records
        .iter()
        .all(|record| record.verified && record.headers["x-ops-server-api-version"] == "1"));
}

#[test]
fn reports_authentication_failures_without_writing_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _records) = start_server(vec![("/organizations", text_route(401, ""))]);
    let options = options(&url, dir.path());
    let error = from_api_with_options(&options).unwrap_err();

    match error {
        MigrateError::Api {
            status, message, ..
        } => {
            assert_eq!(status, 401);
            assert!(message.contains("authentication failed"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!dir.path().join("snapshot.json").exists());
}

#[test]
fn reports_a_missing_explicit_organization_without_writing_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _records) = start_server(Vec::<(&str, Route)>::new());
    let mut options = options(&url, dir.path());
    options.org = Some("missing".to_string());
    let error = from_api_with_options(&options).unwrap_err();

    match error {
        MigrateError::Api {
            status, message, ..
        } => {
            assert_eq!(status, 404);
            assert!(message.contains("missing"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!dir.path().join("snapshot.json").exists());
}

#[test]
fn tolerates_missing_optional_collections() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _records) = start_server(vec![
        (
            "/organizations",
            json_route(&json!({"acme": "/organizations/acme"})),
        ),
        (
            "/organizations/acme",
            json_route(&json!({"name": "acme", "full_name": "Acme Corp"})),
        ),
    ]);
    let options = options(&url, dir.path());
    let snapshot = crawl_from_api(&options).unwrap();

    assert_eq!(snapshot.data.orgs.len(), 1);
    assert_eq!(snapshot.data.orgs[0].name, "acme");
    assert_eq!(snapshot.data.users.len(), 0);
    assert_eq!(snapshot.data.nodes.len(), 0);
    assert_eq!(snapshot.data.cookbooks.len(), 0);
}

#[test]
fn follows_paginated_collections() {
    let dir = tempfile::tempdir().unwrap();
    let (url, records) = start_server(vec![
        (
            "/organizations",
            json_route(&json!({
                "results": [{"name": "acme", "url": "/organizations/acme"}],
                "next": "/organizations/page2"
            })),
        ),
        (
            "/organizations/page2",
            json_route(&json!({
                "results": [{"name": "beta", "url": "/organizations/beta"}],
                "next": null
            })),
        ),
        (
            "/organizations/acme",
            json_route(&json!({"name": "acme", "full_name": "Acme Corp"})),
        ),
        (
            "/organizations/beta",
            json_route(&json!({"name": "beta", "full_name": "Beta Inc"})),
        ),
    ]);
    let options = options(&url, dir.path());
    let snapshot = crawl_from_api(&options).unwrap();

    assert_eq!(
        snapshot
            .data
            .orgs
            .iter()
            .map(|org| org.name.as_str())
            .collect::<Vec<_>>(),
        vec!["acme", "beta"]
    );
    let records = records.lock().unwrap();
    assert!(records
        .iter()
        .any(|record| record.path == "/organizations/page2"));
    assert!(records.iter().all(|record| record.verified));
}

#[test]
fn rejects_an_invalid_url_before_sending_requests() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = options("ftp://chef.example.com", dir.path());
    options.output = dir.path().join("snapshot.json");
    let error = from_api_with_options(&options).unwrap_err();
    assert!(matches!(error, MigrateError::InvalidUrl(_)));
    assert!(!options.output.exists());
}

#[test]
fn accepts_a_single_key_object_from_the_keys_api() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _records) = start_server(vec![
        ("/users", json_route(&json!({"alice": "/users/alice"}))),
        (
            "/users/alice",
            json_route(&json!({"username": "alice", "email": "alice@example.com"})),
        ),
        (
            "/users/alice/keys",
            json_route(&json!({
                "name": "default",
                "public_key": PUBLIC_KEY,
                "expiration_date": "infinity"
            })),
        ),
    ]);
    let options = options(&url, dir.path());
    let snapshot = crawl_from_api(&options).unwrap();

    assert_eq!(snapshot.data.actor_keys.len(), 1);
    assert_eq!(snapshot.data.actor_keys[0].actor_type, "user");
    assert_eq!(snapshot.data.actor_keys[0].key_name, "default");
    assert_eq!(snapshot.data.actor_keys[0].public_key, PUBLIC_KEY);
}

#[test]
fn accepts_an_inline_public_key_when_the_keys_api_is_absent() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _records) = start_server(vec![
        ("/users", json_route(&json!({"alice": "/users/alice"}))),
        (
            "/users/alice",
            json_route(&json!({"username": "alice", "public_key": PUBLIC_KEY})),
        ),
    ]);
    let options = options(&url, dir.path());
    let snapshot = crawl_from_api(&options).unwrap();

    assert_eq!(snapshot.data.actor_keys.len(), 1);
    assert_eq!(snapshot.data.actor_keys[0].actor_type, "user");
    assert_eq!(snapshot.data.actor_keys[0].public_key, PUBLIC_KEY);
}

fn container_routes() -> Vec<(String, Route)> {
    let mut routes = vec![
        (
            "/users".to_string(),
            json_route(&json!({"alice": "/users/alice"})),
        ),
        (
            "/users/alice".to_string(),
            json_route(&json!({"username": "alice"})),
        ),
        (
            "/organizations/acme".to_string(),
            json_route(&json!({"name": "acme", "full_name": "Acme Corp", "guid": ORG_ID})),
        ),
        (
            "/organizations/acme/users".to_string(),
            json_route(&json!([])),
        ),
    ];
    let mut listed = serde_json::Map::new();
    for name in DEFAULT_CONTAINERS {
        listed.insert(
            name.to_string(),
            json!(format!("/organizations/acme/containers/{name}")),
        );
        routes.push((
            format!("/organizations/acme/containers/{name}"),
            json_route(&json!({"containername": name, "containerpath": name})),
        ));
    }
    routes.push((
        "/organizations/acme/containers".to_string(),
        json_route(&Value::Object(listed)),
    ));
    routes.push((
        "/organizations/acme/containers/clients/_acl".to_string(),
        json_route(&acl(&["alice"], &[])),
    ));
    routes
}

#[test]
fn crawls_and_imports_organization_containers_with_their_acls() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _records) = start_server(container_routes());
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());

    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.containers.len(), DEFAULT_CONTAINERS.len());
    let mut names: Vec<&str> = snapshot
        .data
        .containers
        .iter()
        .map(|row| row.name.as_str())
        .collect();
    names.sort_unstable();
    let mut expected = DEFAULT_CONTAINERS.to_vec();
    expected.sort_unstable();
    assert_eq!(names, expected);

    let clients = snapshot
        .data
        .containers
        .iter()
        .find(|row| row.name == "clients")
        .unwrap();
    let alice = snapshot
        .data
        .users
        .iter()
        .find(|row| row.username == "alice")
        .unwrap();
    assert!(snapshot
        .data
        .authz_entities
        .iter()
        .any(|row| { row.authz_id == clients.authz_id && row.entity_type == "container" }));
    assert!(snapshot.data.authz_acl_actor.iter().any(|row| {
        row.target_authz_id == clients.authz_id
            && row.permission == "read"
            && row.actor_authz_id == alice.authz_id
    }));

    write_snapshot(&snapshot, &options.output).unwrap();
    let target = tempfile::tempdir().unwrap();
    import(target.path(), &options.output).unwrap();
    let store = SqliteStore::open(&target.path().join("microwave.db")).unwrap();
    let org = store.find_org("acme").unwrap().unwrap();
    assert_eq!(
        store.list_containers(&org.id).unwrap().len(),
        DEFAULT_CONTAINERS.len()
    );
    let imported_clients = store.find_container(&org.id, "clients").unwrap().unwrap();
    assert!(store
        .check_permission(
            &alice.authz_id,
            &imported_clients.authz_id,
            Permission::Read
        )
        .unwrap());
    assert_eq!(
        store
            .find_acl_target(&org.id, "containers", "clients")
            .unwrap()
            .as_deref(),
        Some(imported_clients.authz_id.as_str())
    );

    // Proves the imported container row is usable by the creation path.
    store
        .create_node(
            &org.id,
            NewNode {
                name: "web2",
                body: r#"{"name":"web2"}"#,
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &alice.authz_id,
            },
        )
        .unwrap();
}

#[test]
fn falls_back_to_the_canonical_containers_when_the_collection_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _records) = start_server(vec![
        ("/users", json_route(&json!({"alice": "/users/alice"}))),
        ("/users/alice", json_route(&json!({"username": "alice"}))),
        (
            "/organizations/acme",
            json_route(&json!({"name": "acme", "guid": ORG_ID})),
        ),
    ]);
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());

    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.containers.len(), DEFAULT_CONTAINERS.len());
}

#[test]
fn crawls_every_wrapped_cookbook_with_its_versions() {
    let dir = tempfile::tempdir().unwrap();
    let mut routes: Vec<(String, Route)> = vec![
        (
            "/users".to_string(),
            json_route(&json!({"alice": "/users/alice"})),
        ),
        (
            "/users/alice".to_string(),
            json_route(&json!({"username": "alice"})),
        ),
        (
            "/organizations/acme".to_string(),
            json_route(&json!({"name": "acme", "guid": ORG_ID})),
        ),
    ];
    let mut listed = serde_json::Map::new();
    for (index, name) in ["alpha", "beta", "gamma"].iter().enumerate() {
        let version = format!("1.0.{index}");
        let version_url = format!("/organizations/acme/cookbooks/{name}/{version}");
        listed.insert(
            name.to_string(),
            json!({
                "url": format!("/organizations/acme/cookbooks/{name}"),
                "versions": [{"version": version, "url": version_url}]
            }),
        );
        routes.push((
            format!("/organizations/acme/cookbooks/{name}"),
            json_route(&{
                let mut wrapper = serde_json::Map::new();
                wrapper.insert(
                    name.to_string(),
                    json!({
                        "url": version_url,
                        "versions": [{"version": version, "url": version_url}]
                    }),
                );
                Value::Object(wrapper)
            }),
        ));
        routes.push((
            version_url,
            json_route(&json!({
                "name": format!("{name}-{version}"),
                "cookbook": name,
                "version": version,
                "frozen?": false,
                "metadata": {"name": name, "version": version},
                "recipes": [{
                    "name": "default.rb",
                    "path": "recipes/default.rb",
                    "checksum": format!("{:032x}", index + 1)
                }]
            })),
        ));
    }
    routes.push((
        "/organizations/acme/cookbooks".to_string(),
        json_route(&Value::Object(listed)),
    ));

    let (url, _records) = start_server(routes);
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());

    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.cookbooks.len(), 3);
    assert_eq!(snapshot.data.cookbook_versions.len(), 3);
    assert_eq!(snapshot.data.checksums.len(), 3);
}

fn tls_routes() -> Vec<(&'static str, Route)> {
    vec![
        ("/users", json_route(&json!({"alice": "/users/alice"}))),
        ("/users/alice", json_route(&json!({"username": "alice"}))),
        (
            "/organizations/acme",
            json_route(&json!({"name": "acme", "guid": ORG_ID})),
        ),
    ]
}

fn start_tls_server(
    routes: Vec<(&'static str, Route)>,
    chain: Vec<CertificateDer<'static>>,
    key: PrivatePkcs8KeyDer<'static>,
) -> String {
    let routes: HashMap<String, Route> = routes
        .into_iter()
        .map(|(path, route)| (path.to_string(), route))
        .collect();
    let records = Arc::new(Mutex::new(Vec::new()));
    let state = AppState {
        routes: Arc::new(routes),
        records,
    };
    let app = Router::new().fallback(handle).with_state(state);

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("with_safe_default_protocol_versions failed")
        .with_no_client_auth()
        .with_single_cert(chain, key.into())
        .expect("with_single_cert failed");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind failed");
    listener
        .set_nonblocking(true)
        .expect("set_nonblocking failed");
    let address = listener.local_addr().expect("local_addr failed");
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("new failed");
        runtime.block_on(async move {
            let server = axum_server::from_tcp_rustls(
                listener,
                axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(config)),
            )
            .expect("from_tcp_rustls failed");
            server
                .serve(app.into_make_service())
                .await
                .expect("the test server task failed");
        });
    });
    format!("https://{address}")
}

fn ca_true_self_signed_leaf() -> (Vec<CertificateDer<'static>>, PrivatePkcs8KeyDer<'static>) {
    let mut params = CertificateParams::new(vec!["127.0.0.1".to_string()]).expect("new failed");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.distinguished_name.push(DnType::CommonName, "legacy");
    let key = KeyPair::generate().expect("generate failed");
    let cert = params.self_signed(&key).expect("self_signed failed");
    (
        vec![CertificateDer::from(cert.der().to_vec())],
        PrivatePkcs8KeyDer::from(key.serialize_der()),
    )
}

fn private_ca_leaf() -> (
    Vec<CertificateDer<'static>>,
    PrivatePkcs8KeyDer<'static>,
    String,
) {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("new failed");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "test CA");
    let ca_key = KeyPair::generate().expect("generate failed");
    let ca_cert = ca_params.self_signed(&ca_key).expect("self_signed failed");

    let mut leaf_params =
        CertificateParams::new(vec!["127.0.0.1".to_string()]).expect("new failed");
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = KeyPair::generate().expect("generate failed");
    let leaf_cert = leaf_params
        .signed_by(&leaf_key, &Issuer::from_params(&ca_params, &ca_key))
        .expect("signed_by failed");

    (
        vec![
            CertificateDer::from(leaf_cert.der().to_vec()),
            CertificateDer::from(ca_cert.der().to_vec()),
        ],
        PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
        ca_cert.pem(),
    )
}

#[test]
fn strict_tls_rejects_a_ca_true_leaf_and_insecure_accepts_it() {
    let dir = tempfile::tempdir().unwrap();
    let (chain, key) = ca_true_self_signed_leaf();
    let url = start_tls_server(tls_routes(), chain, key);

    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    let error = crawl_from_api(&options).unwrap_err();
    assert!(
        error.to_string().to_lowercase().contains("certificate"),
        "{error}"
    );

    options.insecure = true;
    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.users.len(), 1);
}

#[test]
fn ca_file_trusts_a_private_ca_leaf() {
    let dir = tempfile::tempdir().unwrap();
    let (chain, key, ca_pem) = private_ca_leaf();
    let url = start_tls_server(tls_routes(), chain, key);
    let ca_path = dir.path().join("ca.pem");
    // A real bundle may also contain a private key; it must be ignored.
    std::fs::write(&ca_path, format!("{ca_pem}{PRIVATE_KEY}")).unwrap();

    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    let strict = crawl_from_api(&options).unwrap_err();
    assert!(
        strict.to_string().to_lowercase().contains("certificate"),
        "{strict}"
    );

    options.ca_file = Some(ca_path);
    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.users.len(), 1);
}

#[test]
fn ca_file_without_a_certificate_fails_before_the_first_request() {
    let dir = tempfile::tempdir().unwrap();
    let ca_path = dir.path().join("keys.pem");
    let key = KeyPair::generate().unwrap();
    std::fs::write(&ca_path, key.serialize_pem()).unwrap();

    let mut options = options("https://127.0.0.1:1", dir.path());
    options.ca_file = Some(ca_path);
    let error = crawl_from_api(&options).unwrap_err();
    assert!(
        error.to_string().contains("no certificates found"),
        "{error}"
    );
}
