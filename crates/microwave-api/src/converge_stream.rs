//! In-process fan-out for live converge log streaming.
//!
//! The ingest side publishes validated records into a per-organization ring
//! and broadcast channel; SSE subscribers replay missed records from the ring
//! and then continue live. Everything here is process-local.

use crate::helpers::{is_superuser, organization, require_permission};
use crate::{ApiError, AppState, AuthContext};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::stream;
use microwave_config::config::ConvergeStreamConfig;
use microwave_store::{ActorType, Org, Permission};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

/// Maximum length in bytes of any event string field accepted by ingest.
pub const MAX_LINE_BYTES: usize = 8192;

/// Maximum number of events accepted in one ingest batch.
pub const MAX_EVENTS_PER_BATCH: usize = 500;

/// Maximum accepted request body size for one ingest batch.
pub const MAX_INGEST_BYTES: usize = 1_048_576;

/// Marker appended to an event field that exceeded [`MAX_LINE_BYTES`].
const TRUNCATION_SUFFIX: &str = "[truncated]";

/// The kind of a converge stream event.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the event kinds are a closed set defined by the wire format"
)]
pub enum EventKind {
    /// A log line emitted by a node.
    #[default]
    Log,
    /// A Chef resource action.
    Resource,
    /// A run status event.
    Run,
}

impl EventKind {
    /// The snake-case wire name of the event kind.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Resource => "resource",
            Self::Run => "run",
        }
    }
}

/// Optional error details attached to a run event.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamError {
    /// Error class name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// Human-readable error message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// One ingest event: `ts` is per-event; kind-specific fields are optional and
/// validated by `validate_and_prepare`; serialization skips absent fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StreamEvent {
    /// Event kind.
    pub kind: EventKind,
    /// Client-supplied RFC 3339 timestamp, replaced by server time when absent
    /// or invalid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
    /// Log level for `log` events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    /// Log line for `log` events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    /// Chef resource type for `resource` events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_type: Option<String>,
    /// Chef resource name for `resource` events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_name: Option<String>,
    /// Action for `resource` events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Status for `resource` or `run` events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Resource action duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Run error details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<StreamError>,
}

/// A published stream record with stamped identity and a normalized timestamp.
#[derive(Debug, Clone, Serialize)]
pub struct StreamRecord {
    /// `<boot_id>-<seq>` identifier, emitted as the SSE event id.
    #[serde(skip_serializing)]
    pub id: String,
    /// Organization display name.
    pub org: String,
    /// Node that produced the event.
    pub node_name: String,
    /// Converge run identifier.
    pub run_id: String,
    /// Normalized RFC 3339 UTC timestamp with millisecond precision.
    pub ts: String,
    /// The event payload without its per-event timestamp.
    #[serde(flatten)]
    pub event: StreamEvent,
}

/// Whether `method` and `path` target the SSE subscribe endpoint.
///
/// Admission runs before trailing-slash normalization, so one trailing slash
/// is accepted through the `/`-trimmed segments.
pub(crate) fn is_subscribe_request(method: &axum::http::Method, path: &str) -> bool {
    if method != axum::http::Method::GET {
        return false;
    }
    let mut segments = path.trim_matches('/').split('/');
    segments.next() == Some("organizations")
        && segments.next().is_some_and(|org| !org.is_empty())
        && segments.next() == Some("converge-stream")
        && segments.next().is_none()
}

/// Build the router for the signed converge stream endpoints.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/organizations/{organization}/converge-stream",
            post(ingest).get(subscribe),
        )
        .layer(DefaultBodyLimit::max(MAX_INGEST_BYTES))
}

#[derive(Deserialize)]
struct IngestBatch {
    node_name: String,
    run_id: String,
    events: Vec<StreamEvent>,
}

#[derive(Deserialize)]
struct SubscribeParams {
    node: Option<String>,
}

/// How long a node read decision is cached for an unfiltered stream.
const ACL_CACHE_TTL: Duration = Duration::from_secs(5);

/// Per-subscriber cache of node read permission decisions.
struct NodeReadFilter {
    allowed: HashMap<String, (bool, Instant)>,
}

impl NodeReadFilter {
    fn new() -> Self {
        Self {
            allowed: HashMap::new(),
        }
    }

    async fn can_read(
        &mut self,
        state: &AppState,
        auth: &AuthContext,
        org: &Org,
        node_name: &str,
    ) -> bool {
        if is_superuser(auth) {
            return true;
        }
        match self.allowed.get(node_name) {
            Some((allowed, checked_at)) if checked_at.elapsed() < ACL_CACHE_TTL => {
                return *allowed;
            }
            _ => {}
        }
        let allowed = match state.store.find_node(&org.id, node_name).await {
            Ok(Some(node)) => match state
                .store
                .check_permission(&auth.principal.authz_id, &node.authz_id, Permission::Read)
                .await
            {
                Ok(allowed) => allowed,
                Err(error) => {
                    tracing::warn!(
                        node = node_name,
                        %error,
                        "converge stream node permission check failed"
                    );
                    false
                }
            },
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(
                    node = node_name,
                    %error,
                    "converge stream node lookup failed"
                );
                false
            }
        };
        self.allowed
            .insert(node_name.to_string(), (allowed, Instant::now()));
        allowed
    }
}

struct StreamState {
    subscription: Subscription,
    filter: NodeReadFilter,
    state: AppState,
    auth: AuthContext,
    org: Org,
    node: Option<String>,
}

impl StreamState {
    async fn event_for(&mut self, record: Arc<StreamRecord>) -> Option<Event> {
        let Self {
            filter,
            state,
            auth,
            org,
            node,
            ..
        } = self;
        if node.as_deref().is_some_and(|node| node != record.node_name) {
            return None;
        }
        if !filter.can_read(state, auth, org, &record.node_name).await {
            return None;
        }
        Some(record_event(&record))
    }
}

fn record_event(record: &StreamRecord) -> Event {
    Event::default()
        .id(record.id.clone())
        .event(record.event.kind.as_str())
        .data(serde_json::to_string(record).expect("record serializes"))
}

fn control_event(hub: &ConvergeStreamHub, org_id: &str, name: &str, data: String) -> Event {
    let event = Event::default().event(name).data(data);
    match hub.latest_id(org_id) {
        Some(id) => event.id(id),
        None => event,
    }
}

async fn subscribe(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(params): Query<SubscribeParams>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let org = organization(&auth)?.clone();
    if let Some(node_name) = params.node.as_deref() {
        let node = state
            .store
            .find_node(&org.id, node_name)
            .await
            .map_err(ApiError::from)?
            .ok_or_else(|| ApiError::not_found(format!("Cannot load node '{node_name}'")))?;
        require_permission(&state, &auth, &node.authz_id, Permission::Read).await?;
    }
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok());
    let subscription = match state.converge_stream.subscribe(&org.id, last_event_id) {
        Ok(subscription) => subscription,
        Err(SubscribeError::TooManySubscribers) => {
            return Ok(crate::limits::layer::overloaded(1));
        }
    };
    let heartbeat_seconds = state.config.converge_stream.heartbeat_seconds;
    let stream_state = StreamState {
        subscription,
        filter: NodeReadFilter::new(),
        state: state.clone(),
        auth,
        org,
        node: params.node,
    };
    let stream = stream::unfold(stream_state, |mut state| async move {
        loop {
            if let Some(record) = state.subscription.replay.pop_front() {
                if let Some(event) = state.event_for(record).await {
                    return Some((Ok::<_, Infallible>(event), state));
                }
                continue;
            }
            if state.subscription.resync {
                state.subscription.resync = false;
                let event = control_event(
                    &state.state.converge_stream,
                    &state.org.id,
                    "resync",
                    "{}".to_string(),
                );
                return Some((Ok(event), state));
            }
            if *state.subscription.shutdown.borrow() {
                return None;
            }
            let received = tokio::select! {
                _ = state.subscription.shutdown.changed() => return None,
                received = state.subscription.receiver.recv() => received,
            };
            match received {
                Ok(record) => {
                    if let Some(event) = state.event_for(record).await {
                        return Some((Ok(event), state));
                    }
                }
                Err(broadcast::error::RecvError::Lagged(dropped)) => {
                    let event = control_event(
                        &state.state.converge_stream,
                        &state.org.id,
                        "dropped",
                        json!({"dropped": dropped}).to_string(),
                    );
                    return Some((Ok(event), state));
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(heartbeat_seconds))
                .text("keepalive"),
        )
        .into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    if !response.headers().contains_key(header::CACHE_CONTROL) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    Ok(response)
}

async fn ingest(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    if auth.principal.actor_type != ActorType::Client {
        return Err(ApiError::forbidden_with("client principal required"));
    }
    let IngestBatch {
        node_name,
        run_id,
        events,
    } = serde_json::from_slice(&body).map_err(|_| ApiError::bad_request("Invalid JSON"))?;
    if node_name != auth.principal.name {
        return Err(ApiError::forbidden_with(
            "node_name does not match authenticated client",
        ));
    }
    if run_id.trim().is_empty() {
        return Err(ApiError::bad_request("Field 'run_id' missing"));
    }
    if run_id.len() > MAX_LINE_BYTES {
        return Err(ApiError::bad_request("Field 'run_id' too long"));
    }
    if events.len() > MAX_EVENTS_PER_BATCH {
        return Err(ApiError::bad_request("too many events in batch"));
    }
    if events.is_empty() {
        return Ok(Json(json!({})));
    }
    let prepared = events
        .into_iter()
        .map(validate_and_prepare)
        .collect::<Result<Vec<_>, _>>()?;
    state
        .converge_stream
        .publish(&org.id, &org.name, &auth.principal.name, &run_id, prepared);
    Ok(Json(json!({})))
}

fn validate_and_prepare(mut event: StreamEvent) -> Result<StreamEvent, ApiError> {
    match event.kind {
        EventKind::Log => {
            if event.line.is_none() {
                return Err(ApiError::bad_request("Invalid event"));
            }
        }
        EventKind::Resource => {
            if !non_empty(event.resource_type.as_deref())
                || !non_empty(event.resource_name.as_deref())
                || !non_empty(event.action.as_deref())
                || !non_empty(event.status.as_deref())
            {
                return Err(ApiError::bad_request("Invalid event"));
            }
        }
        EventKind::Run => {
            if !non_empty(event.status.as_deref()) {
                return Err(ApiError::bad_request("Invalid event"));
            }
        }
    }
    truncate_opt(&mut event.level);
    truncate_opt(&mut event.line);
    truncate_opt(&mut event.resource_type);
    truncate_opt(&mut event.resource_name);
    truncate_opt(&mut event.action);
    truncate_opt(&mut event.status);
    if let Some(error) = event.error.as_mut() {
        truncate_opt(&mut error.class);
        truncate_opt(&mut error.message);
    }
    Ok(event)
}

fn non_empty(value: Option<&str>) -> bool {
    value.is_some_and(|text| !text.trim().is_empty())
}

fn truncate_opt(field: &mut Option<String>) {
    if let Some(value) = field.as_mut() {
        truncate_field(value);
    }
}

fn truncate_field(field: &mut String) {
    if field.len() <= MAX_LINE_BYTES {
        return;
    }
    let mut boundary = MAX_LINE_BYTES - TRUNCATION_SUFFIX.len();
    while !field.is_char_boundary(boundary) {
        boundary -= 1;
    }
    field.truncate(boundary);
    field.push_str(TRUNCATION_SUFFIX);
}

/// Why a subscriber could not be registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the subscription errors are a closed set; callers must handle every one"
)]
pub enum SubscribeError {
    /// The organization already has the configured maximum subscribers.
    TooManySubscribers,
}

/// A registered stream subscription with any pending replay and shutdown watch.
pub struct Subscription {
    receiver: broadcast::Receiver<Arc<StreamRecord>>,
    replay: VecDeque<Arc<StreamRecord>>,
    resync: bool,
    shutdown: watch::Receiver<bool>,
    _guard: SubscriptionGuard,
}

impl Subscription {
    /// Try to receive the next live record without blocking, skipping lagged
    /// gaps in the broadcast buffer.
    #[must_use]
    pub fn try_recv(&mut self) -> Option<Arc<StreamRecord>> {
        loop {
            match self.receiver.try_recv() {
                Ok(record) => return Some(record),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => return None,
            }
        }
    }
}

impl fmt::Debug for Subscription {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Subscription")
            .field("replay", &self.replay.len())
            .field("live_buffered", &self.receiver.len())
            .field("resync", &self.resync)
            .field("shutdown", &*self.shutdown.borrow())
            .finish_non_exhaustive()
    }
}

struct SubscriptionGuard {
    orgs: Arc<Mutex<HashMap<String, OrgState>>>,
    org_id: String,
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        let mut orgs = lock_orgs(&self.orgs);
        if let Some(state) = orgs.get_mut(&self.org_id) {
            state.subscribers = state.subscribers.saturating_sub(1);
        }
    }
}

struct OrgState {
    sender: broadcast::Sender<Arc<StreamRecord>>,
    ring: VecDeque<(u64, Arc<StreamRecord>)>,
    next_seq: u64,
    subscribers: usize,
}

impl OrgState {
    fn new(capacity: usize) -> Self {
        let (sender, _receiver) = broadcast::channel(capacity);
        Self {
            sender,
            ring: VecDeque::with_capacity(capacity),
            next_seq: 0,
            subscribers: 0,
        }
    }
}

/// Process-local per-organization broadcast hub for converge stream records.
pub struct ConvergeStreamHub {
    boot_id: String,
    max_subscribers_per_org: usize,
    buffered_events_per_org: usize,
    orgs: Arc<Mutex<HashMap<String, OrgState>>>,
    shutdown: watch::Sender<bool>,
}

impl fmt::Debug for ConvergeStreamHub {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConvergeStreamHub")
            .field("boot_id", &self.boot_id)
            .field("max_subscribers_per_org", &self.max_subscribers_per_org)
            .field("buffered_events_per_org", &self.buffered_events_per_org)
            .finish_non_exhaustive()
    }
}

fn lock_orgs(orgs: &Mutex<HashMap<String, OrgState>>) -> MutexGuard<'_, HashMap<String, OrgState>> {
    orgs.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn normalize_ts(raw: Option<&str>) -> String {
    raw.and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map_or_else(
            || Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            |timestamp| {
                timestamp
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(SecondsFormat::Millis, true)
            },
        )
}

impl ConvergeStreamHub {
    /// Build a hub from the `[converge_stream]` configuration.
    #[must_use]
    pub fn from_config(config: &ConvergeStreamConfig) -> Self {
        let (shutdown, _receiver) = watch::channel(false);
        Self {
            boot_id: Uuid::new_v4().to_string(),
            max_subscribers_per_org: config.max_subscribers_per_org,
            buffered_events_per_org: config.buffered_events_per_org.max(1),
            orgs: Arc::new(Mutex::new(HashMap::new())),
            shutdown,
        }
    }

    /// Validates/normalizes timestamps (RFC3339 -> UTC millis, invalid/missing
    /// -> now), assigns per-org seq ids, pushes to ring (bounded), broadcasts;
    /// strips event.ts after moving it into record.ts. Returns count.
    pub fn publish(
        &self,
        org_id: &str,
        org_name: &str,
        node_name: &str,
        run_id: &str,
        events: Vec<StreamEvent>,
    ) -> usize {
        if events.is_empty() {
            return 0;
        }
        let count = events.len();
        let capacity = self.buffered_events_per_org;
        let mut orgs = lock_orgs(&self.orgs);
        let state = orgs
            .entry(org_id.to_string())
            .or_insert_with(|| OrgState::new(capacity));
        for mut event in events {
            let ts = normalize_ts(event.ts.take().as_deref());
            state.next_seq += 1;
            let seq = state.next_seq;
            let record = Arc::new(StreamRecord {
                id: format!("{}-{seq}", self.boot_id),
                org: org_name.to_string(),
                node_name: node_name.to_string(),
                run_id: run_id.to_string(),
                ts,
                event,
            });
            state.ring.push_back((seq, Arc::clone(&record)));
            if state.ring.len() > capacity {
                state.ring.pop_front();
            }
            let _ = state.sender.send(record);
        }
        count
    }

    /// Register a subscriber, replaying records after `last_event_id` when it
    /// is still available in the organization ring.
    ///
    /// # Errors
    ///
    /// Returns [`SubscribeError::TooManySubscribers`] when the organization is
    /// already at the configured subscriber cap.
    pub fn subscribe(
        &self,
        org_id: &str,
        last_event_id: Option<&str>,
    ) -> Result<Subscription, SubscribeError> {
        let capacity = self.buffered_events_per_org;
        let mut orgs = lock_orgs(&self.orgs);
        let state = orgs
            .entry(org_id.to_string())
            .or_insert_with(|| OrgState::new(capacity));
        if state.subscribers >= self.max_subscribers_per_org {
            return Err(SubscribeError::TooManySubscribers);
        }
        state.subscribers += 1;
        let receiver = state.sender.subscribe();
        let (replay, resync) = match last_event_id {
            Some(last_event_id) => replay_after(&self.boot_id, state, last_event_id),
            None => (VecDeque::new(), false),
        };
        Ok(Subscription {
            receiver,
            replay,
            resync,
            shutdown: self.shutdown.subscribe(),
            _guard: SubscriptionGuard {
                orgs: Arc::clone(&self.orgs),
                org_id: org_id.to_string(),
            },
        })
    }

    /// The most recent record id published for an organization, if any.
    #[must_use]
    pub fn latest_id(&self, org_id: &str) -> Option<String> {
        let orgs = lock_orgs(&self.orgs);
        let state = orgs.get(org_id)?;
        (state.next_seq > 0).then(|| format!("{}-{}", self.boot_id, state.next_seq))
    }

    /// Signal every current and future subscription that the server is shutting
    /// down.
    pub fn shutdown(&self) {
        self.shutdown.send_replace(true);
    }
}

fn replay_after(
    boot_id: &str,
    state: &OrgState,
    last_event_id: &str,
) -> (VecDeque<Arc<StreamRecord>>, bool) {
    let Some((id_boot, seq_text)) = last_event_id.rsplit_once('-') else {
        return (VecDeque::new(), true);
    };
    let Ok(seq) = seq_text.parse::<u64>() else {
        return (VecDeque::new(), true);
    };
    if id_boot != boot_id || seq > state.next_seq {
        return (VecDeque::new(), true);
    }
    let Some(position) = state.ring.iter().position(|(ring_seq, _)| *ring_seq == seq) else {
        // The last seen record was evicted (or predates this boot's ring).
        return (VecDeque::new(), true);
    };
    let replay = state
        .ring
        .iter()
        .skip(position + 1)
        .map(|(_, record)| Arc::clone(record))
        .collect();
    (replay, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use microwave_config::config::ConvergeStreamConfig;
    use tokio::sync::broadcast::error::TryRecvError;

    fn hub(capacity: usize, max_subscribers: usize) -> ConvergeStreamHub {
        ConvergeStreamHub::from_config(&ConvergeStreamConfig {
            enabled: true,
            max_subscribers_per_org: max_subscribers,
            buffered_events_per_org: capacity,
            heartbeat_seconds: 15,
        })
    }

    fn log_event(line: &str) -> StreamEvent {
        StreamEvent {
            kind: EventKind::Log,
            line: Some(line.to_string()),
            ..StreamEvent::default()
        }
    }

    #[test]
    fn is_subscribe_request_matches_only_get_converge_stream() {
        use axum::http::Method;

        assert!(is_subscribe_request(
            &Method::GET,
            "/organizations/acme/converge-stream"
        ));
        assert!(is_subscribe_request(
            &Method::GET,
            "/organizations/acme/converge-stream/"
        ));
        assert!(!is_subscribe_request(
            &Method::POST,
            "/organizations/acme/converge-stream"
        ));
        assert!(!is_subscribe_request(
            &Method::GET,
            "/organizations/acme/converge-stream/extra"
        ));
        assert!(!is_subscribe_request(
            &Method::GET,
            "/organizations//converge-stream"
        ));
        assert!(!is_subscribe_request(
            &Method::GET,
            "/organizations/acme/converge-streams"
        ));
    }

    #[test]
    fn publish_stamps_identity_timestamps_and_ids() {
        let hub = hub(8, 4);
        let mut sub = hub.subscribe("o1", None).unwrap();

        let count = hub.publish(
            "o1",
            "acme",
            "web1",
            "r1",
            vec![
                StreamEvent {
                    kind: EventKind::Log,
                    ts: Some("2026-10-27T10:00:00+02:00".into()),
                    line: Some("hello".into()),
                    ..StreamEvent::default()
                },
                StreamEvent {
                    kind: EventKind::Log,
                    ts: Some("nope".into()),
                    line: Some("world".into()),
                    ..StreamEvent::default()
                },
            ],
        );
        assert_eq!(count, 2);

        let first = sub.receiver.try_recv().unwrap();
        let second = sub.receiver.try_recv().unwrap();

        assert!(first.id.ends_with("-1"), "id was {}", first.id);
        assert!(second.id.ends_with("-2"), "id was {}", second.id);
        let first_boot = first.id.rsplit_once('-').unwrap().0;
        let second_boot = second.id.rsplit_once('-').unwrap().0;
        assert_eq!(first_boot, second_boot);
        assert_ne!(first_boot, "");

        assert_eq!(first.org, "acme");
        assert_eq!(first.node_name, "web1");
        assert_eq!(first.run_id, "r1");
        assert_eq!(first.ts, "2026-10-27T08:00:00.000Z");
        assert!(first.event.ts.is_none());

        assert!(
            chrono::DateTime::parse_from_rfc3339(&second.ts).is_ok(),
            "ts was {}",
            second.ts
        );
        assert!(second.ts.ends_with('Z'));
        assert_eq!(second.ts.len(), 24);

        let json = serde_json::to_string(&*first).unwrap();
        assert!(json.contains("\"node_name\":\"web1\""), "json was {json}");
        assert!(json.contains("\"kind\":\"log\""), "json was {json}");
        assert_eq!(json.matches("\"ts\"").count(), 1, "json was {json}");
    }

    #[test]
    fn subscribe_replays_after_last_event_id_without_gap() {
        let hub = hub(3, 4);
        hub.publish("o1", "acme", "web1", "r1", vec![log_event("one")]);
        let id1 = hub.latest_id("o1").unwrap();
        hub.publish("o1", "acme", "web1", "r1", vec![log_event("two")]);
        let id2 = hub.latest_id("o1").unwrap();

        let sub = hub.subscribe("o1", Some(&id1)).unwrap();
        assert!(!sub.resync);
        let replayed: Vec<String> = sub.replay.iter().map(|record| record.id.clone()).collect();
        assert_eq!(replayed, vec![id2]);

        let fresh = hub.subscribe("o1", None).unwrap();
        assert!(!fresh.resync);
        assert!(fresh.replay.is_empty());
    }

    #[test]
    fn unknown_boot_or_evicted_or_future_id_resyncs() {
        let hub = hub(2, 8);
        hub.publish("o1", "acme", "web1", "r1", vec![log_event("one")]);
        let id1 = hub.latest_id("o1").unwrap();
        hub.publish("o1", "acme", "web1", "r1", vec![log_event("two")]);
        let id2 = hub.latest_id("o1").unwrap();
        hub.publish("o1", "acme", "web1", "r1", vec![log_event("three")]);
        let id3 = hub.latest_id("o1").unwrap();

        // Evicted: the ring holds records 2 and 3 only.
        let evicted = hub.subscribe("o1", Some(&id1)).unwrap();
        assert!(evicted.resync);
        assert!(evicted.replay.is_empty());

        // Wrong boot id.
        let wrong_boot = hub
            .subscribe("o1", Some("00000000-0000-0000-0000-000000000000-2"))
            .unwrap();
        assert!(wrong_boot.resync);
        assert!(wrong_boot.replay.is_empty());

        // Future sequence.
        let boot = id3.rsplit_once('-').unwrap().0;
        let future = hub.subscribe("o1", Some(&format!("{boot}-99"))).unwrap();
        assert!(future.resync);
        assert!(future.replay.is_empty());

        // Caught up: seq equal to next_seq is valid and replays nothing.
        let caught_up = hub.subscribe("o1", Some(&id3)).unwrap();
        assert!(!caught_up.resync);
        assert!(caught_up.replay.is_empty());

        // Sanity check on the generated ids.
        assert_ne!(id2, id3);
    }

    #[tokio::test]
    async fn subscriber_cap_counts_and_drop_frees_slot() {
        let hub = hub(2, 1);
        let first = hub.subscribe("o1", None).unwrap();
        assert!(matches!(
            hub.subscribe("o1", None),
            Err(SubscribeError::TooManySubscribers)
        ));
        drop(first);
        let third = hub.subscribe("o1", None).unwrap();

        // A different org has its own cap.
        let other = hub.subscribe("o2", None).unwrap();
        assert!(matches!(
            hub.subscribe("o2", None),
            Err(SubscribeError::TooManySubscribers)
        ));
        drop(other);
        drop(third);
    }

    #[test]
    fn lagged_receiver_observes_lagged_error() {
        let hub = hub(1, 4);
        let mut sub = hub.subscribe("o1", None).unwrap();
        hub.publish("o1", "acme", "web1", "r1", vec![log_event("one")]);
        hub.publish("o1", "acme", "web1", "r1", vec![log_event("two")]);

        assert!(matches!(
            sub.receiver.try_recv(),
            Err(TryRecvError::Lagged(1))
        ));
    }

    #[tokio::test]
    async fn shutdown_signal_flips() {
        let hub = hub(2, 4);
        let mut sub = hub.subscribe("o1", None).unwrap();
        assert!(!*sub.shutdown.borrow());

        hub.shutdown();
        sub.shutdown.changed().await.unwrap();
        assert!(*sub.shutdown.borrow());

        // Subscribers that connect after shutdown observe the same signal.
        let later = hub.subscribe("o2", None).unwrap();
        assert!(*later.shutdown.borrow());
    }
}
