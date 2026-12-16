//! Managed conformance suite for live converge log streaming.
//!
//! Exercises the converge-stream ingest and SSE subscribe endpoints through
//! the real `microwave-server` binary: signed batch POSTs from seeded node
//! clients, a long-lived signed SSE GET, node filtering, `Last-Event-ID`
//! replay/resync, field truncation and input bounds.

use microwave_conformance::{unique_name, Actor, Client, HttpResponse, ManagedServer, World};
use serde_json::{json, Value};
use std::time::Duration;

const STREAM_EVENT_TIMEOUT: Duration = Duration::from_secs(10);

async fn start_enabled_server() -> ManagedServer {
    ManagedServer::start(|config| {
        config.set_bool("converge_stream.enabled", true);
    })
    .await
    .expect("managed server starts with converge stream enabled")
}

async fn create_node(world: &World, org: &str, name: &str) {
    world
        .superuser()
        .post_json(
            &format!("/organizations/{org}/nodes"),
            &json!({"name": name, "run_list": []}),
        )
        .await
        .expect("signed node create completes")
        .assert_status(201);
}

async fn ingest(
    actor: &Actor,
    org: &str,
    node_name: &str,
    run_id: &str,
    events: Value,
) -> HttpResponse {
    actor
        .client()
        .post_json(
            &format!("/organizations/{org}/converge-stream"),
            &json!({
                "node_name": node_name,
                "run_id": run_id,
                "events": events,
            }),
        )
        .await
        .expect("signed ingest POST completes")
}

fn assert_stream_headers(response: &reqwest::Response) {
    assert_eq!(response.status().as_u16(), 200, "stream GET status");
    let headers = response.headers();
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        content_type.starts_with("text/event-stream"),
        "unexpected content-type: {content_type}"
    );
    assert_eq!(
        headers
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache"),
        "SSE must disable caching"
    );
    assert_eq!(
        headers
            .get("x-accel-buffering")
            .and_then(|value| value.to_str().ok()),
        Some("no"),
        "nginx must not buffer the SSE response"
    );
    assert!(
        !headers.contains_key("content-encoding"),
        "SSE response must not be compressed"
    );
}

struct SseStream {
    response: reqwest::Response,
    buffer: Vec<u8>,
}

impl SseStream {
    fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            buffer: Vec::new(),
        }
    }

    async fn open(client: &Client, path: &str) -> Self {
        let response = client
            .get_stream(path)
            .await
            .expect("signed stream GET opens");
        assert_stream_headers(&response);
        Self::new(response)
    }

    async fn open_with_last_event_id(client: &Client, path: &str, last_event_id: &str) -> Self {
        let response = client
            .get_stream_with_headers(path, &[("last-event-id", last_event_id)])
            .await
            .expect("signed stream GET with Last-Event-ID opens");
        assert_stream_headers(&response);
        Self::new(response)
    }

    async fn next_event(&mut self) -> Value {
        tokio::time::timeout(STREAM_EVENT_TIMEOUT, self.next_event_inner())
            .await
            .expect("timed out waiting for an SSE event")
    }

    async fn next_event_inner(&mut self) -> Value {
        loop {
            if let Some(block) = self.take_block() {
                let text = String::from_utf8_lossy(&block).into_owned();
                if text.lines().all(|line| line.starts_with(':')) {
                    continue;
                }
                let mut id = None;
                let mut event = None;
                let mut data = Vec::new();
                for line in text.lines() {
                    if let Some(value) = line.strip_prefix("id:") {
                        id = Some(value.trim_start().to_string());
                    } else if let Some(value) = line.strip_prefix("event:") {
                        event = Some(value.trim_start().to_string());
                    } else if let Some(value) = line.strip_prefix("data:") {
                        data.push(value.trim_start().to_string());
                    }
                }
                let data = data.join("\n");
                let payload: Value = serde_json::from_str(&data)
                    .unwrap_or_else(|error| panic!("event data is JSON ({error}): {data}"));
                let mut output = json!({"data": payload});
                if let Some(id) = id {
                    output["id"] = Value::String(id);
                }
                if let Some(event) = event {
                    output["event"] = Value::String(event);
                }
                return output;
            }
            let chunk = self
                .response
                .chunk()
                .await
                .expect("reading an SSE chunk succeeds")
                .expect("SSE stream ended before the expected event");
            self.buffer.extend_from_slice(&chunk);
        }
    }

    fn take_block(&mut self) -> Option<Vec<u8>> {
        let end = self
            .buffer
            .windows(2)
            .position(|window| window == b"\n\n")?;
        let mut block: Vec<u8> = self.buffer.drain(..end + 2).collect();
        block.truncate(end);
        Some(block)
    }
}

fn boot_id(event_id: &str) -> &str {
    event_id
        .rsplit_once('-')
        .map_or(event_id, |(boot, _sequence)| boot)
}

#[tokio::test(flavor = "multi_thread")]
async fn converge_stream_routes_are_absent_by_default() {
    let server = ManagedServer::start(|_| {})
        .await
        .expect("managed server starts with default config");
    let world = server.world();
    let org = unique_name("converge-off");
    world
        .create_org(&org)
        .await
        .expect("organization is created");
    let path = format!("/organizations/{org}/converge-stream");

    let response = world
        .superuser()
        .post_json(
            &path,
            &json!({
                "node_name": "web1",
                "run_id": "run-1",
                "events": [{"kind": "log", "line": "hello"}],
            }),
        )
        .await
        .expect("ingest POST completes");
    assert_eq!(response.status, 404, "disabled ingest returns 404");

    let response = world
        .superuser()
        .get(&path)
        .await
        .expect("stream GET completes");
    assert_eq!(response.status, 404, "disabled subscribe returns 404");
}

#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one linear end-to-end SSE lifecycle: identity, filter, replay, resync and truncation"
)]
async fn live_stream_carries_host_identity_filter_replay_and_resync() {
    let server = start_enabled_server().await;
    let world = server.world();
    let org = unique_name("converge");
    world
        .create_org(&org)
        .await
        .expect("organization is created");
    let web1 = world
        .create_client(&org, "web1", false)
        .await
        .expect("web1 client is seeded");
    let web2 = world
        .create_client(&org, "web2", false)
        .await
        .expect("web2 client is seeded");
    create_node(world, &org, "web1").await;
    create_node(world, &org, "web2").await;

    let stream_path = format!("/organizations/{org}/converge-stream");
    let mut full_stream = SseStream::open(&world.superuser(), &stream_path).await;

    ingest(
        &web1,
        &org,
        "web1",
        "run-1",
        json!([
            {
                "ts": "2026-12-16T10:00:00Z",
                "kind": "log",
                "level": "info",
                "line": "converging web1"
            },
            {
                "kind": "resource",
                "resource_type": "service",
                "resource_name": "nginx",
                "action": "restart",
                "status": "updated",
                "duration_ms": 18
            },
            {"kind": "run", "status": "failure", "error": {"class": "RuntimeError", "message": "boom"}}
        ]),
    )
    .await
    .assert_status(200);
    ingest(
        &web2,
        &org,
        "web2",
        "run-2",
        json!([{"kind": "log", "line": "converging web2"}]),
    )
    .await
    .assert_status(200);

    let first = full_stream.next_event().await;
    assert_eq!(first["event"], "log");
    assert_eq!(first["data"]["org"], org);
    assert_eq!(first["data"]["node_name"], "web1");
    assert_eq!(first["data"]["run_id"], "run-1");
    assert_eq!(first["data"]["kind"], "log");
    assert_eq!(first["data"]["level"], "info");
    assert_eq!(first["data"]["line"], "converging web1");
    assert!(
        first["data"]["ts"]
            .as_str()
            .is_some_and(|value| value.ends_with('Z')),
        "normalized timestamp: {}",
        first["data"]["ts"]
    );
    let first_id = first["id"]
        .as_str()
        .expect("first event carries an id")
        .to_string();

    let second = full_stream.next_event().await;
    assert_eq!(second["event"], "resource");
    assert_eq!(second["data"]["node_name"], "web1");
    assert_eq!(second["data"]["kind"], "resource");
    assert_eq!(second["data"]["resource_type"], "service");
    assert_eq!(second["data"]["resource_name"], "nginx");
    assert_eq!(second["data"]["action"], "restart");
    assert_eq!(second["data"]["status"], "updated");
    assert_eq!(second["data"]["duration_ms"], 18);
    let second_id = second["id"]
        .as_str()
        .expect("second event carries an id")
        .to_string();

    let third = full_stream.next_event().await;
    assert_eq!(third["event"], "run");
    assert_eq!(third["data"]["node_name"], "web1");
    assert_eq!(third["data"]["kind"], "run");
    assert_eq!(third["data"]["status"], "failure");
    assert_eq!(third["data"]["error"]["class"], "RuntimeError");
    assert_eq!(third["data"]["error"]["message"], "boom");

    let fourth = full_stream.next_event().await;
    assert_eq!(fourth["event"], "log");
    assert_eq!(fourth["data"]["node_name"], "web2");
    assert_eq!(fourth["data"]["run_id"], "run-2");
    assert_eq!(fourth["data"]["kind"], "log");
    assert_eq!(fourth["data"]["line"], "converging web2");
    assert_eq!(
        boot_id(&first_id),
        boot_id(fourth["id"].as_str().expect("fourth event carries an id")),
        "one process shares a boot id across events"
    );

    let filtered_path = format!("{stream_path}?node=web1");
    let mut filtered_stream = SseStream::open(&world.superuser(), &filtered_path).await;
    ingest(
        &web2,
        &org,
        "web2",
        "run-2",
        json!([{"kind": "log", "line": "filtered web2"}]),
    )
    .await
    .assert_status(200);
    ingest(
        &web1,
        &org,
        "web1",
        "run-1",
        json!([{"kind": "log", "line": "only-web1"}]),
    )
    .await
    .assert_status(200);
    let filtered = filtered_stream.next_event().await;
    assert_eq!(filtered["event"], "log");
    assert_eq!(filtered["data"]["node_name"], "web1");
    assert_eq!(filtered["data"]["line"], "only-web1");

    let mut replay_stream =
        SseStream::open_with_last_event_id(&world.superuser(), &filtered_path, &first_id).await;
    let replayed = replay_stream.next_event().await;
    assert_eq!(replayed["event"], "resource");
    assert_eq!(
        replayed["id"].as_str(),
        Some(second_id.as_str()),
        "replay resumes directly after Last-Event-ID"
    );
    assert_eq!(replayed["data"]["node_name"], "web1");
    assert_eq!(replayed["data"]["kind"], "resource");

    let mut resync_stream =
        SseStream::open_with_last_event_id(&world.superuser(), &filtered_path, "other-boot-1")
            .await;
    let resync = resync_stream.next_event().await;
    assert_eq!(resync["event"], "resync");
    assert_eq!(resync["data"], json!({}));

    let long_line = "y".repeat(9000);
    ingest(
        &web1,
        &org,
        "web1",
        "run-1",
        json!([{"kind": "log", "line": long_line}]),
    )
    .await
    .assert_status(200);
    let truncated = filtered_stream.next_event().await;
    let line = truncated["data"]["line"]
        .as_str()
        .expect("truncated line is present");
    assert!(line.len() <= 8192, "line length was {}", line.len());
    assert!(
        line.ends_with("[truncated]"),
        "line was not truncated: {}",
        &line[line.len().saturating_sub(24)..]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ingest_enforces_client_identity_shape_and_body_bounds() {
    let server = start_enabled_server().await;
    let world = server.world();
    let org = unique_name("converge-bounds");
    world
        .create_org(&org)
        .await
        .expect("organization is created");
    let web1 = world
        .create_client(&org, "web1", false)
        .await
        .expect("web1 client is seeded");

    let user_response = world
        .superuser()
        .post_json(
            &format!("/organizations/{org}/converge-stream"),
            &json!({
                "node_name": "pivotal",
                "run_id": "run-1",
                "events": [{"kind": "log", "line": "not a node"}],
            }),
        )
        .await
        .expect("user ingest POST completes");
    assert_eq!(
        user_response.status, 403,
        "only client principals may ingest"
    );

    let mismatch = ingest(
        &web1,
        &org,
        "web2",
        "run-1",
        json!([{"kind": "log", "line": "spoofed"}]),
    )
    .await;
    assert_eq!(
        mismatch.status, 403,
        "a client may only ingest its own node_name"
    );

    let oversized_run_id = "r".repeat(8193);
    let oversized_run = ingest(
        &web1,
        &org,
        "web1",
        &oversized_run_id,
        json!([{"kind": "log", "line": "run id too long"}]),
    )
    .await;
    assert_eq!(
        oversized_run.status, 400,
        "oversized run_id is rejected, not truncated"
    );

    let missing_field = ingest(
        &web1,
        &org,
        "web1",
        "run-1",
        json!([{"kind": "resource", "resource_type": "service"}]),
    )
    .await;
    assert_eq!(
        missing_field.status, 400,
        "missing resource fields reject the batch"
    );

    let oversized_body = ingest(
        &web1,
        &org,
        "web1",
        "run-1",
        json!([{"kind": "log", "line": "x".repeat(1_100_000)}]),
    )
    .await;
    assert_eq!(
        oversized_body.status, 413,
        "an ingest body over 1 MiB is rejected"
    );
}
