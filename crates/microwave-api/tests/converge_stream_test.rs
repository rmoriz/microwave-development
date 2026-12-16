//! Signed converge stream ingest: authentication, identity binding, batch
//! validation, line truncation and timestamp normalization.

mod support;

use axum::body::{Body, BodyDataStream};
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use futures_util::StreamExt;
use microwave_api::converge_stream::{
    EventKind, MAX_EVENTS_PER_BATCH, MAX_INGEST_BYTES, MAX_LINE_BYTES,
};
use microwave_api::AppState;
use microwave_config::Config;
use microwave_crypto::SignVersion;
use microwave_store::Permission;
use serde_json::{json, Value};
use std::time::Duration;
use tower::ServiceExt;

const INGEST_PATH: &str = "/organizations/acme/converge-stream";
const STREAM_PATH: &str = "/organizations/acme/converge-stream";

fn enabled_config() -> Config {
    let mut config = Config::default();
    config.converge_stream.enabled = true;
    config
}

async fn app_with_stream(config: Config) -> (AppState, Router) {
    let state = support::state_with_config(config);
    support::add_org(&state, "acme").await;
    let app = support::app(state.clone());
    for name in ["web1", "web2"] {
        create_client(&app, name).await;
    }
    (state, app)
}

async fn create_client(app: &Router, name: &str) {
    let body = json!({"name": name, "public_key": support::PUBLIC_KEY}).to_string();
    let response = app
        .clone()
        .oneshot(signed_post(
            "/organizations/acme/clients",
            body.as_bytes(),
            "pivotal",
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "client {name} is created"
    );
}

fn signed_post(path: &str, body: &[u8], user_id: &str) -> Request<Body> {
    support::signed_request("POST", path, body, SignVersion::V1_3, user_id)
}

fn signed_get(path: &str, user_id: &str) -> Request<Body> {
    support::signed_request("GET", path, b"", SignVersion::V1_3, user_id)
}

async fn create_node(app: &Router, name: &str) {
    let body = json!({"name": name, "run_list": []}).to_string();
    let response = app
        .clone()
        .oneshot(signed_post(
            "/organizations/acme/nodes",
            body.as_bytes(),
            "pivotal",
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "node {name} is created"
    );
}

async fn open_stream(app: &Router, path: &str, user_id: &str) -> Response {
    let response = app
        .clone()
        .oneshot(signed_get(path, user_id))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "stream opens for {user_id}"
    );
    response
}

struct SseEvent {
    id: Option<String>,
    event: Option<String>,
    data: String,
}

struct SseReader {
    stream: BodyDataStream,
    buffer: String,
}

impl SseReader {
    fn new(response: Response) -> Self {
        Self {
            stream: response.into_body().into_data_stream(),
            buffer: String::new(),
        }
    }

    async fn next_event(&mut self, timeout: Duration) -> Option<SseEvent> {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let block = self.buffer[..end].to_string();
                self.buffer.drain(..end + 2);
                if let Some(event) = parse_event(&block) {
                    return Some(event);
                }
                continue;
            }
            let chunk = tokio::time::timeout(timeout, self.stream.next())
                .await
                .expect("timed out waiting for SSE event");
            match chunk {
                Some(Ok(chunk)) => self.buffer.push_str(&String::from_utf8_lossy(&chunk)),
                Some(Err(error)) => panic!("SSE stream error: {error}"),
                None => return None,
            }
        }
    }
}

fn parse_event(block: &str) -> Option<SseEvent> {
    let mut id = None;
    let mut event = None;
    let mut data = Vec::new();
    for line in block.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(value) = line.strip_prefix("id:") {
            id = Some(value.trim_start().to_string());
        } else if let Some(value) = line.strip_prefix("event:") {
            event = Some(value.trim_start().to_string());
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.trim_start().to_string());
        }
    }
    if id.is_none() && event.is_none() && data.is_empty() {
        return None;
    }
    Some(SseEvent {
        id,
        event,
        data: data.join("\n"),
    })
}

fn event_json(event: &SseEvent) -> Value {
    serde_json::from_str(&event.data).unwrap_or_else(|error| {
        panic!("event data is JSON ({error}): {}", event.data);
    })
}

fn batch(node: &str, run: &str, events: &Value) -> Vec<u8> {
    json!({"node_name": node, "run_id": run, "events": events})
        .to_string()
        .into_bytes()
}

async fn send_batch(
    app: &Router,
    node: &str,
    run_id: &str,
    events: &Value,
    user_id: &str,
) -> Response {
    let body = batch(node, run_id, events);
    app.clone()
        .oneshot(signed_post(INGEST_PATH, &body, user_id))
        .await
        .unwrap()
}

fn acme_id(state: &AppState) -> String {
    state
        .sqlite()
        .find_org("acme")
        .expect("org lookup succeeds")
        .expect("acme exists")
        .id
}

#[tokio::test]
async fn disabled_route_returns_404() {
    let state = support::state_with_pivotal();
    support::add_org(&state, "acme").await;
    let app = support::app(state);

    let response = app
        .oneshot(signed_post(
            INGEST_PATH,
            &batch("web1", "run-1", &json!([])),
            "pivotal",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn ingest_requires_signed_authentication() {
    let (_state, app) = app_with_stream(enabled_config()).await;

    let unsigned = Request::post(INGEST_PATH)
        .header("content-type", "application/json")
        .header("x-chef-version", "19.4.47")
        .body(Body::from(batch("web1", "run-1", &json!([]))))
        .unwrap();
    let response = app.clone().oneshot(unsigned).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let malformed = Request::post(INGEST_PATH)
        .header("content-type", "application/json")
        .header("x-chef-version", "19.4.47")
        .header("x-ops-sign", "algorithm=sha256;version=1.3;")
        .header("x-ops-userid", "web1")
        .header("x-ops-timestamp", timestamp)
        .header("x-ops-content-hash", "bogus")
        .header("x-ops-authorization-1", "!!!not-base64!!!")
        .header("x-ops-server-api-version", "2")
        .body(Body::from(batch("web1", "run-1", &json!([]))))
        .unwrap();
    let response = app.oneshot(malformed).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn client_ingests_batch_and_empty_batch_is_noop() {
    let (state, app) = app_with_stream(enabled_config()).await;
    let org_id = acme_id(&state);
    let mut subscription = state.converge_stream.subscribe(&org_id, None).unwrap();

    let events = json!([
        {
            "kind": "log",
            "level": "info",
            "line": "",
            "ts": "2026-10-27T10:00:00+02:00"
        },
        {
            "kind": "resource",
            "resource_type": "service",
            "resource_name": "nginx",
            "action": "restart",
            "status": "updated",
            "duration_ms": 18
        },
        {
            "kind": "run",
            "status": "failed",
            "error": {"class": "RuntimeError", "message": "boom"}
        }
    ]);
    let response = send_batch(&app, "web1", "run-1", &events, "web1").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(support::response_json(response).await, json!({}));

    let log = subscription.try_recv().expect("log record published");
    assert_eq!(log.org, "acme");
    assert_eq!(log.node_name, "web1");
    assert_eq!(log.run_id, "run-1");
    assert_eq!(log.event.kind, EventKind::Log);
    assert_eq!(log.event.level.as_deref(), Some("info"));
    assert_eq!(log.event.line.as_deref(), Some(""));
    assert_eq!(log.ts, "2026-10-27T08:00:00.000Z");

    let resource = subscription.try_recv().expect("resource record published");
    assert_eq!(resource.event.kind, EventKind::Resource);
    assert_eq!(resource.event.resource_type.as_deref(), Some("service"));
    assert_eq!(resource.event.resource_name.as_deref(), Some("nginx"));
    assert_eq!(resource.event.action.as_deref(), Some("restart"));
    assert_eq!(resource.event.status.as_deref(), Some("updated"));
    assert_eq!(resource.event.duration_ms, Some(18));

    let run = subscription.try_recv().expect("run record published");
    assert_eq!(run.event.kind, EventKind::Run);
    assert_eq!(run.event.status.as_deref(), Some("failed"));
    assert_eq!(
        run.event.error.as_ref().unwrap().class.as_deref(),
        Some("RuntimeError")
    );

    let response = send_batch(&app, "web1", "run-2", &json!([]), "web1").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(support::response_json(response).await, json!({}));
    assert!(
        subscription.try_recv().is_none(),
        "empty batch must not publish"
    );

    let response = send_batch(
        &app,
        "web1",
        "run-3",
        &json!([{"kind": "log", "line": "hi"}]),
        "pivotal",
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = send_batch(
        &app,
        "web2",
        "run-4",
        &json!([{"kind": "log", "line": "hi"}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        subscription.try_recv().is_none(),
        "forbidden batches must not publish"
    );
}

#[tokio::test]
async fn malformed_and_oversized_batches_are_rejected() {
    let (state, app) = app_with_stream(enabled_config()).await;
    let org_id = acme_id(&state);
    let mut subscription = state.converge_stream.subscribe(&org_id, None).unwrap();

    let response = app
        .clone()
        .oneshot(signed_post(INGEST_PATH, b"not-json", "web1"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let too_many = json!(vec![
        json!({"kind": "log", "line": "x"});
        MAX_EVENTS_PER_BATCH + 1
    ]);
    let response = send_batch(&app, "web1", "run-1", &too_many, "web1").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let missing_resource_type = json!([
        {"kind": "log", "line": "would-have-been-published"},
        {
            "kind": "resource",
            "resource_name": "nginx",
            "action": "restart",
            "status": "updated"
        }
    ]);
    let response = send_batch(&app, "web1", "run-1", &missing_resource_type, "web1").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = send_batch(&app, "web1", "run-1", &json!([{"kind": "log"}]), "web1").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = send_batch(
        &app,
        "web1",
        "run-1",
        &json!([{"kind": "run", "status": ""}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = send_batch(
        &app,
        "web1",
        "  ",
        &json!([{"kind": "log", "line": "x"}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        subscription.try_recv().is_none(),
        "invalid batches must not publish anything"
    );

    let oversized = vec![b'x'; MAX_INGEST_BYTES + 1];
    let response = app
        .oneshot(signed_post(INGEST_PATH, &oversized, "web1"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn overlong_multibyte_line_is_truncated_on_char_boundary() {
    let (state, app) = app_with_stream(enabled_config()).await;
    let org_id = acme_id(&state);
    let mut subscription = state.converge_stream.subscribe(&org_id, None).unwrap();

    let line = "ä".repeat(5000);
    let events = json!([{"kind": "log", "line": line}]);
    let response = send_batch(&app, "web1", "run-1", &events, "web1").await;
    assert_eq!(response.status(), StatusCode::OK);

    let record = subscription.try_recv().expect("truncated record published");
    let published = record.event.line.as_deref().expect("line is present");
    assert!(
        published.len() <= MAX_LINE_BYTES,
        "truncated line was {} bytes",
        published.len()
    );
    assert!(published.ends_with("[truncated]"));
    let prefix = &published[..published.len() - "[truncated]".len()];
    assert_ne!(prefix, "");
    assert!(
        prefix.chars().all(|character| character == 'ä'),
        "truncation split a multibyte character"
    );
    assert!(!published.contains('\u{FFFD}'));
}

#[tokio::test]
async fn overlong_event_fields_are_truncated() {
    let (state, app) = app_with_stream(enabled_config()).await;
    let org_id = acme_id(&state);
    let mut subscription = state.converge_stream.subscribe(&org_id, None).unwrap();

    let huge = "x".repeat(20_000);
    let events = json!([
        {"kind": "log", "level": huge, "line": "hello"},
        {
            "kind": "resource",
            "resource_type": huge,
            "resource_name": huge,
            "action": huge,
            "status": huge
        },
        {
            "kind": "run",
            "status": "failure",
            "error": {"class": huge, "message": huge}
        }
    ]);
    let response = send_batch(&app, "web1", "run-1", &events, "web1").await;
    assert_eq!(response.status(), StatusCode::OK);

    let check = |field: &str, value: Option<&str>| {
        let value = value.unwrap_or_else(|| panic!("{field} is present"));
        assert!(
            value.len() <= MAX_LINE_BYTES,
            "{field} was {} bytes",
            value.len()
        );
        assert!(
            value.ends_with("[truncated]"),
            "{field} was not truncated: tail {:?}",
            &value[value.len().saturating_sub(20)..]
        );
    };

    let log = subscription.try_recv().expect("log record published");
    check("level", log.event.level.as_deref());
    assert_eq!(log.event.line.as_deref(), Some("hello"));

    let resource = subscription.try_recv().expect("resource record published");
    check("resource_type", resource.event.resource_type.as_deref());
    check("resource_name", resource.event.resource_name.as_deref());
    check("action", resource.event.action.as_deref());
    check("status", resource.event.status.as_deref());

    let run = subscription.try_recv().expect("run record published");
    let error = run.event.error.as_ref().expect("error is present");
    check("error.class", error.class.as_deref());
    check("error.message", error.message.as_deref());
}

#[tokio::test]
async fn oversized_run_id_is_rejected() {
    let (state, app) = app_with_stream(enabled_config()).await;
    let org_id = acme_id(&state);
    let mut subscription = state.converge_stream.subscribe(&org_id, None).unwrap();

    let run_id = "r".repeat(MAX_LINE_BYTES + 1);
    let response = send_batch(
        &app,
        "web1",
        &run_id,
        &json!([{"kind": "log", "line": "hi"}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        subscription.try_recv().is_none(),
        "rejected batch must not publish anything"
    );

    let max_run_id = "r".repeat(MAX_LINE_BYTES);
    let response = send_batch(
        &app,
        "web1",
        &max_run_id,
        &json!([{"kind": "log", "line": "hi"}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let record = subscription.try_recv().expect("record published");
    assert_eq!(record.run_id, max_run_id);
}

#[tokio::test]
async fn missing_or_invalid_ts_becomes_server_time() {
    let (state, app) = app_with_stream(enabled_config()).await;
    let org_id = acme_id(&state);
    let mut subscription = state.converge_stream.subscribe(&org_id, None).unwrap();

    let before = chrono::Utc::now() - chrono::Duration::seconds(5);
    let events = json!([
        {"kind": "log", "line": "invalid", "ts": "nope"},
        {"kind": "log", "line": "missing"}
    ]);
    let response = send_batch(&app, "web1", "run-1", &events, "web1").await;
    assert_eq!(response.status(), StatusCode::OK);
    let after = chrono::Utc::now() + chrono::Duration::seconds(5);

    for _ in 0..2 {
        let record = subscription.try_recv().expect("record published");
        assert!(record.ts.ends_with('Z'), "ts was {}", record.ts);
        assert_eq!(record.ts.len(), 24, "ts was {}", record.ts);
        let parsed =
            chrono::DateTime::parse_from_rfc3339(&record.ts).expect("valid RFC 3339 timestamp");
        let utc = parsed.with_timezone(&chrono::Utc);
        assert!(
            utc >= before && utc <= after,
            "ts {} is outside the test window",
            record.ts
        );
    }
}

#[tokio::test]
async fn stream_delivers_records_from_multiple_nodes_with_identity() {
    let (_state, app) = app_with_stream(enabled_config()).await;
    create_node(&app, "web1").await;
    create_node(&app, "web2").await;
    let response = open_stream(&app, STREAM_PATH, "pivotal").await;
    let mut reader = SseReader::new(response);

    let response = send_batch(
        &app,
        "web1",
        "run-log",
        &json!([{"kind": "log", "level": "info", "line": "hello"}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = send_batch(
        &app,
        "web2",
        "run-run",
        &json!([{"kind": "run", "status": "success"}]),
        "web2",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let first = reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("log event arrives");
    let second = reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("run event arrives");
    assert_eq!(first.event.as_deref(), Some("log"));
    assert_eq!(second.event.as_deref(), Some("run"));

    let first_id = first.id.as_deref().expect("log event has an id");
    let second_id = second.id.as_deref().expect("run event has an id");
    assert!(!first_id.is_empty(), "event id is not empty");
    let first_boot = first_id
        .rsplit_once('-')
        .expect("id has a sequence suffix")
        .0;
    let second_boot = second_id
        .rsplit_once('-')
        .expect("id has a sequence suffix")
        .0;
    assert_eq!(first_boot, second_boot, "ids share the boot prefix");
    assert_ne!(first_id, second_id, "ids have different suffixes");

    let first_json = event_json(&first);
    assert_eq!(first_json["org"], "acme");
    assert_eq!(first_json["node_name"], "web1");
    assert_eq!(first_json["run_id"], "run-log");
    assert_eq!(first_json["kind"], "log");
    assert!(
        first_json["ts"]
            .as_str()
            .is_some_and(|ts| ts.ends_with('Z')),
        "ts was {}",
        first_json["ts"]
    );

    let second_json = event_json(&second);
    assert_eq!(second_json["org"], "acme");
    assert_eq!(second_json["node_name"], "web2");
    assert_eq!(second_json["run_id"], "run-run");
    assert_eq!(second_json["kind"], "run");
    assert!(
        second_json["ts"]
            .as_str()
            .is_some_and(|ts| ts.ends_with('Z')),
        "ts was {}",
        second_json["ts"]
    );
}

#[tokio::test]
async fn event_kinds_map_to_kind_fields() {
    let (_state, app) = app_with_stream(enabled_config()).await;
    create_node(&app, "web1").await;
    let response = open_stream(&app, STREAM_PATH, "pivotal").await;
    let mut reader = SseReader::new(response);

    let events = json!([
        {
            "kind": "resource",
            "resource_type": "service",
            "resource_name": "nginx",
            "action": "restart",
            "status": "updated",
            "duration_ms": 18
        },
        {
            "kind": "log",
            "level": "warn",
            "line": "something happened"
        }
    ]);
    let response = send_batch(&app, "web1", "run-1", &events, "web1").await;
    assert_eq!(response.status(), StatusCode::OK);

    let resource = reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("resource event arrives");
    assert_eq!(resource.event.as_deref(), Some("resource"));
    let resource_json = event_json(&resource);
    assert_eq!(resource_json["kind"], "resource");
    assert_eq!(resource_json["resource_type"], "service");
    assert_eq!(resource_json["resource_name"], "nginx");
    assert_eq!(resource_json["action"], "restart");
    assert_eq!(resource_json["status"], "updated");
    assert_eq!(resource_json["duration_ms"], 18);

    let log = reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("log event arrives");
    assert_eq!(log.event.as_deref(), Some("log"));
    let log_json = event_json(&log);
    assert_eq!(log_json["kind"], "log");
    assert_eq!(log_json["level"], "warn");
    assert_eq!(log_json["line"], "something happened");
}

#[tokio::test]
async fn node_query_filters_stream() {
    let (_state, app) = app_with_stream(enabled_config()).await;
    create_node(&app, "web1").await;
    create_node(&app, "web2").await;
    let response = open_stream(
        &app,
        "/organizations/acme/converge-stream?node=web1",
        "pivotal",
    )
    .await;
    let mut reader = SseReader::new(response);

    let response = send_batch(
        &app,
        "web2",
        "run-1",
        &json!([{"kind": "log", "line": "from web2"}]),
        "web2",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = send_batch(
        &app,
        "web1",
        "run-1",
        &json!([{"kind": "log", "line": "from web1"}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let event = reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("filtered event arrives");
    let json = event_json(&event);
    assert_eq!(json["node_name"], "web1");
    assert_eq!(json["line"], "from web1");
}

#[tokio::test]
async fn node_filter_missing_or_unreadable() {
    let (state, app) = app_with_stream(enabled_config()).await;
    create_node(&app, "web1").await;
    create_node(&app, "web2").await;

    let response = app
        .clone()
        .oneshot(signed_get(
            "/organizations/acme/converge-stream?node=missing",
            "pivotal",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let org = state
        .sqlite()
        .find_org("acme")
        .expect("org lookup succeeds")
        .expect("acme exists");
    let agent = support::add_user(&state, "agent", "agent@example.com", false);
    support::associate(&state, &org, &agent);
    // Associated users inherit read on the nodes container; clear web2's read
    // ACL so agent has no read permission on it.
    let web2_authz = state
        .sqlite()
        .find_acl_target(&org.id, "nodes", "web2")
        .expect("acl lookup succeeds")
        .expect("web2 has an authz target");
    state
        .sqlite()
        .set_acl_for_permission_split(&web2_authz, Permission::Read, &[], &[], &[])
        .expect("web2 read acl is replaced");

    let response = app
        .oneshot(signed_get(
            "/organizations/acme/converge-stream?node=web2",
            "agent",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unfiltered_stream_applies_node_read_acl() {
    let (state, app) = app_with_stream(enabled_config()).await;
    create_node(&app, "web1").await;
    create_node(&app, "web2").await;

    let org = state
        .sqlite()
        .find_org("acme")
        .expect("org lookup succeeds")
        .expect("acme exists");
    let agent = support::add_user(&state, "agent", "agent@example.com", false);
    support::associate(&state, &org, &agent);
    let web1_authz = state
        .sqlite()
        .find_acl_target(&org.id, "nodes", "web1")
        .expect("acl lookup succeeds")
        .expect("web1 has an authz target");
    state
        .sqlite()
        .set_acl_for_permission_split(&web1_authz, Permission::Read, &["agent".into()], &[], &[])
        .expect("web1 read acl is replaced");
    // Associated users inherit read on the nodes container; clear web2's read
    // ACL so only web1 is readable by agent.
    let web2_authz = state
        .sqlite()
        .find_acl_target(&org.id, "nodes", "web2")
        .expect("acl lookup succeeds")
        .expect("web2 has an authz target");
    state
        .sqlite()
        .set_acl_for_permission_split(&web2_authz, Permission::Read, &[], &[], &[])
        .expect("web2 read acl is replaced");

    let response = open_stream(&app, STREAM_PATH, "agent").await;
    let mut reader = SseReader::new(response);
    let response = send_batch(
        &app,
        "web2",
        "run-1",
        &json!([{"kind": "log", "line": "unreadable"}]),
        "web2",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = send_batch(
        &app,
        "web1",
        "run-1",
        &json!([{"kind": "log", "line": "readable"}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let event = reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("readable event arrives");
    let json = event_json(&event);
    assert_eq!(json["node_name"], "web1");
    assert_eq!(json["line"], "readable");

    let _outsider = support::add_user(&state, "outsider", "outsider@example.com", false);
    let response = app
        .oneshot(signed_get(STREAM_PATH, "outsider"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn last_event_id_replay_and_resync() {
    let (_state, app) = app_with_stream(enabled_config()).await;
    create_node(&app, "web1").await;
    let response = open_stream(&app, STREAM_PATH, "pivotal").await;
    let mut reader = SseReader::new(response);

    let response = send_batch(
        &app,
        "web1",
        "run-1",
        &json!([{"kind": "log", "line": "one"}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let first = reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("first event arrives");
    let id1 = first.id.expect("first event has an id");

    let response = send_batch(
        &app,
        "web1",
        "run-1",
        &json!([{"kind": "log", "line": "two"}]),
        "web1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let second = reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("second event arrives");
    let id2 = second.id.expect("second event has an id");
    drop(reader);

    let mut replay_request = signed_get(STREAM_PATH, "pivotal");
    replay_request.headers_mut().insert(
        "last-event-id",
        HeaderValue::from_str(&id1).expect("id1 is a valid header value"),
    );
    let response = app.clone().oneshot(replay_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut replay_reader = SseReader::new(response);
    let replayed = replay_reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("replayed event arrives");
    assert_eq!(replayed.event.as_deref(), Some("log"));
    assert_eq!(replayed.id.as_deref(), Some(id2.as_str()));
    let replayed_json = event_json(&replayed);
    assert_eq!(replayed_json["line"], "two");
    drop(replay_reader);

    let mut resync_request = signed_get(STREAM_PATH, "pivotal");
    resync_request
        .headers_mut()
        .insert("last-event-id", HeaderValue::from_static("other-boot-1"));
    let response = app.oneshot(resync_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut resync_reader = SseReader::new(response);
    let resync = resync_reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("resync event arrives");
    assert_eq!(resync.event.as_deref(), Some("resync"));
    assert_eq!(resync.data, "{}");
    assert_eq!(resync.id.as_deref(), Some(id2.as_str()));
}

#[tokio::test]
async fn slow_subscriber_gets_dropped() {
    let mut config = enabled_config();
    config.converge_stream.buffered_events_per_org = 2;
    let (_state, app) = app_with_stream(config).await;
    create_node(&app, "web1").await;
    let response = open_stream(&app, STREAM_PATH, "pivotal").await;
    let mut reader = SseReader::new(response);

    for line in ["one", "two", "three"] {
        let response = send_batch(
            &app,
            "web1",
            "run-1",
            &json!([{"kind": "log", "line": line}]),
            "web1",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    let event = reader
        .next_event(Duration::from_secs(2))
        .await
        .expect("dropped event arrives");
    assert_eq!(event.event.as_deref(), Some("dropped"));
    let json = event_json(&event);
    assert!(
        json["dropped"].as_u64().is_some_and(|dropped| dropped >= 1),
        "unexpected dropped payload: {}",
        event.data
    );
}

#[tokio::test]
async fn subscriber_cap_returns_503_and_drop_frees_slot() {
    let mut config = enabled_config();
    config.converge_stream.max_subscribers_per_org = 1;
    let (_state, app) = app_with_stream(config).await;
    create_node(&app, "web1").await;

    let first = open_stream(&app, STREAM_PATH, "pivotal").await;
    let second = app
        .clone()
        .oneshot(signed_get(STREAM_PATH, "pivotal"))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        second.headers().get("retry-after").is_some(),
        "503 response carries Retry-After"
    );

    drop(first);
    let third = open_stream(&app, STREAM_PATH, "pivotal").await;
    assert_eq!(third.status(), StatusCode::OK);
}

#[tokio::test]
async fn stream_headers_and_no_compression() {
    let (_state, app) = app_with_stream(enabled_config()).await;
    create_node(&app, "web1").await;

    let mut request = signed_get(STREAM_PATH, "pivotal");
    request
        .headers_mut()
        .insert("accept-encoding", HeaderValue::from_static("gzip"));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(
        headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    assert_eq!(
        headers
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        headers
            .get("x-accel-buffering")
            .and_then(|value| value.to_str().ok()),
        Some("no")
    );
    assert!(
        headers.get("content-encoding").is_none(),
        "event stream must not be compressed"
    );
}

#[tokio::test]
async fn heartbeat_is_emitted() {
    let mut config = enabled_config();
    config.converge_stream.heartbeat_seconds = 1;
    let (_state, app) = app_with_stream(config).await;
    create_node(&app, "web1").await;
    let response = open_stream(&app, STREAM_PATH, "pivotal").await;
    let mut stream = response.into_body().into_data_stream();
    let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("heartbeat arrives within 2 seconds")
        .expect("stream is open")
        .expect("heartbeat chunk is readable");
    let text = String::from_utf8_lossy(&chunk);
    assert!(text.contains("keepalive"), "chunk was {text:?}");
}

#[tokio::test]
async fn held_stream_does_not_pin_admission_permit() {
    let mut config = enabled_config();
    config.limits.enabled = true;
    config.limits.global.in_flight = 1;
    config.limits.queue_timeout_ms = 0;
    config.limits.source.rate_per_second = 1_000;
    config.limits.source.burst = 1_000;
    config.limits.org.rate_per_second = 1_000;
    config.limits.org.burst = 1_000;
    config.limits.org.in_flight = 1_000;
    config.limits.principal.rate_per_second = 1_000;
    config.limits.principal.burst = 1_000;
    config.limits.principal.in_flight = 1_000;
    let (_state, app) = app_with_stream(config).await;
    create_node(&app, "web1").await;

    let _stream = open_stream(&app, STREAM_PATH, "pivotal").await;
    let response = app
        .clone()
        .oneshot(signed_get("/organizations/acme/nodes", "pivotal"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn shutdown_closes_open_stream() {
    let (state, app) = app_with_stream(enabled_config()).await;
    create_node(&app, "web1").await;
    let response = open_stream(&app, STREAM_PATH, "pivotal").await;
    let mut stream = response.into_body().into_data_stream();

    state.converge_stream.shutdown();
    let next = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("stream ends within 1 second");
    assert!(next.is_none(), "expected the stream to end, got a chunk");
}
