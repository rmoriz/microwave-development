//! Signed converge stream ingest: authentication, identity binding, batch
//! validation, line truncation and timestamp normalization.

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::Router;
use microwave_api::converge_stream::{
    EventKind, MAX_EVENTS_PER_BATCH, MAX_INGEST_BYTES, MAX_LINE_BYTES,
};
use microwave_api::AppState;
use microwave_config::Config;
use microwave_crypto::SignVersion;
use serde_json::{json, Value};
use tower::ServiceExt;

const INGEST_PATH: &str = "/organizations/acme/converge-stream";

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
