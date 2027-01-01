//! Request-chain audit (#1935): every gateway API request is durably paired
//! with the response the client actually received, plus the per-provider
//! attempt spans in between.
//!
//! The model follows distributed tracing, scaled to one process:
//!
//! - **Instrumentation**: [`middleware`] opens a record when a `/v1/*` request
//!   arrives and closes it when the response body has been fully delivered
//!   (or dropped). Handler code adds spans through [`AuditStore::span`] /
//!   [`SpanSink`] keyed by the gateway `x-request-id`.
//! - **Context propagation**: a client W3C `traceparent` is adopted so client
//!   retries of one logical call share a `trace_id`; otherwise one is
//!   generated. Responses carry `traceparent` and `x-trace-id`.
//! - **Local buffering agent**: events go through a bounded channel to one
//!   writer thread that batches them into SQLite. The request path never
//!   waits on disk; a full queue drops the event and counts it.
//! - **Storage / query**: an owner-only (0600) SQLite file next to the
//!   conversation database; `GET /v1/audit/requests[/{id}]` reads it.
//!
//! Every record is closed exactly once: `completed`, `stream_error`,
//! `client_disconnected` (partial response kept), or `abandoned` (the
//! gateway stopped mid-request; swept when the next process starts).
//!
//! Content (request bodies, prompts sent to providers, provider error text,
//! responses) is stored ONLY here, owner-private like conversation memory.
//! Logs stay content-free. `audit.capture_content: false` keeps metadata.
mod findings;
mod masking;
pub(crate) mod provider_stats;
pub(crate) use provider_stats::WINDOWS as PROVIDER_WINDOWS;
/// Performance per provider and its recent findings (`provider_report`).
pub(crate) type ProviderReport = (BTreeMap<String, Value>, BTreeMap<String, Vec<Value>>);

pub(crate) use findings::FindingsQuery;

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderValue, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use futures_util::Stream;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path as FsPath, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, Weak,
    },
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Overrides the audit database location (default: next to the
/// conversation database, `data/audit.sqlite3`).
pub(crate) const AUDIT_PATH_ENV: &str = "CHAT_GATEWAY_AUDIT_PATH";
/// Request bodies above this are rejected by the gateway anyway (axum
/// DefaultBodyLimit); the middleware enforces the same cap while buffering.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const QUEUE_CAPACITY: usize = 4096;
const WRITE_BATCH: usize = 512;
const SWEEP_EVERY: Duration = Duration::from_secs(600);
/// Header values worth keeping for investigation. Credentials (Authorization,
/// Cookie) are never stored.
const KEPT_HEADERS: &[&str] = &[
    "user-agent",
    "content-type",
    "traceparent",
    "tracestate",
    "x-idempotency-key",
    "x-chat-gateway-request-kind",
    "x-chat-gateway-conversation-id",
    "x-chat-gateway-conversation-mode",
];
/// Ids that join a request to the OpenCode step (episode) and orchestrated
/// change (task) it served, for translation rewards (#2164). Kept only when
/// id-shaped so no content can arrive through them.
const KEPT_ID_HEADERS: &[&str] = &[
    "x-chat-gateway-episode-id",
    "x-chat-gateway-task-id",
    "x-opencode-session",
    // Which client sent the request and in which of its sessions (#2333).
    // Set in the client's configuration, so nothing in a prompt can claim it.
    "x-chat-gateway-client",
    "x-chat-gateway-session",
];

pub(crate) fn id_shaped(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

fn elapsed_ms(started: Instant) -> i64 {
    started.elapsed().as_millis().min(i64::MAX as u128) as i64
}

/// Audit settings (`audit:` in config.yaml).
#[derive(Debug, Clone, Deserialize)]
pub struct AuditConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Store request/response/prompt bodies and provider error text.
    #[serde(default = "default_true")]
    pub capture_content: bool,
    /// Delete records older than this many days; zero keeps them forever.
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    /// Keep at most this many newest request records; zero is unbounded.
    #[serde(default = "default_max_requests")]
    pub max_requests: u64,
    /// Per-body capture cap (request, response, prompt, partial output).
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
    /// Ring bound on stored content: when records (bodies, headers, spans)
    /// exceed this many bytes the oldest finished ones are evicted. Zero is
    /// unbounded (only the age and count limits apply).
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
}

fn default_true() -> bool {
    true
}
fn default_retention_days() -> u32 {
    14
}
fn default_max_requests() -> u64 {
    50_000
}
fn default_max_body_bytes() -> usize {
    4 * 1024 * 1024
}
fn default_max_bytes() -> u64 {
    1024 * 1024 * 1024
}
/// Smallest non-zero `audit.max_bytes`: a few maximum-size bodies.
const MIN_MAX_BYTES: u64 = 16 * 1024 * 1024;

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            capture_content: true,
            retention_days: default_retention_days(),
            max_requests: default_max_requests(),
            max_body_bytes: default_max_body_bytes(),
            max_bytes: default_max_bytes(),
        }
    }
}

impl AuditConfig {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        if self.retention_days > 36_500 {
            anyhow::bail!("audit.retention_days must be at most 36500");
        }
        if !(1024..=64 * 1024 * 1024).contains(&self.max_body_bytes) {
            anyhow::bail!("audit.max_body_bytes must be between 1024 and 67108864");
        }
        if self.max_bytes != 0 && self.max_bytes < MIN_MAX_BYTES {
            anyhow::bail!("audit.max_bytes must be 0 (unbounded) or at least 16777216");
        }
        Ok(())
    }
}

/// Default database path: beside the conversation database.
pub(crate) fn default_path() -> PathBuf {
    if let Some(path) = std::env::var_os(AUDIT_PATH_ENV) {
        return PathBuf::from(path);
    }
    let memory = std::env::var_os("CHAT_GATEWAY_MEMORY_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data/conversations.sqlite3"));
    memory
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.join("audit.sqlite3"))
        .unwrap_or_else(|| PathBuf::from("audit.sqlite3"))
}

enum Event {
    Begin(Box<BeginRecord>),
    Span(Box<SpanRecord>),
    Finish(Box<FinishRecord>),
    /// A telemetry detector raised a finding (#1971).
    Finding {
        signature: Value,
        detail: Value,
        at_ms: i64,
    },
    /// Acknowledged after every earlier event is committed.
    Flush(mpsc::Sender<()>),
}

struct BeginRecord {
    request_id: String,
    trace_id: String,
    parent_span_id: Option<String>,
    started_at_ms: i64,
    method: String,
    path: String,
    request_headers: String,
    request_bytes: i64,
    request_body: Option<Vec<u8>>,
}

struct SpanRecord {
    request_id: String,
    seq: i64,
    at_ms: i64,
    offset_ms: i64,
    name: String,
    provider: Option<String>,
    span_id: Option<String>,
    attrs: String,
}

struct FinishRecord {
    request_id: String,
    finished_at_ms: i64,
    duration_ms: i64,
    status: &'static str,
    http_status: Option<u16>,
    answered: bool,
    annotation: Annotation,
    response_bytes: i64,
    response_body: Option<Vec<u8>>,
    response_truncated: bool,
}

/// Handler-provided facts about a request, written with its final record.
#[derive(Clone, Default, Debug)]
pub(crate) struct Annotation {
    pub(crate) owner_key_id: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) request_kind: Option<String>,
    pub(crate) stream: Option<bool>,
    pub(crate) outcome: Option<String>,
    pub(crate) provider: Option<String>,
    pub(crate) attempts: Option<usize>,
    pub(crate) trail: Option<String>,
}

struct Shared {
    tx: mpsc::SyncSender<Event>,
    path: PathBuf,
    capture_content: bool,
    max_body_bytes: usize,
    dropped_events: AtomicU64,
    closed: Mutex<HashMap<&'static str, u64>>,
    /// Open requests by gateway request id. Weak: only the middleware and
    /// the response body own a record, so dropping both closes it.
    in_flight: Mutex<HashMap<String, Weak<TraceInner>>>,
    /// Retention results published by the writer thread.
    stats: Arc<RingStats>,
    /// Dropped with the store, which is how other processes see it close.
    presence: Mutex<Presence>,
    /// Built with the first answer that needs it.
    masker: std::sync::OnceLock<masking::Masker>,
}

impl Shared {
    fn send(&self, event: Event) {
        if self.tx.try_send(event).is_err() {
            self.dropped_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn cap(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        self.capture_content
            .then(|| bytes[..bytes.len().min(self.max_body_bytes)].to_vec())
    }

    fn cap_text(&self, text: &str) -> Option<String> {
        if !self.capture_content {
            return None;
        }
        let mut end = text.len().min(self.max_body_bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Some(text[..end].to_owned())
    }
}

/// Per-gateway audit store. Cloning shares one writer; a disabled store
/// accepts every call as a no-op.
#[derive(Clone, Default)]
pub(crate) struct AuditStore {
    shared: Option<Arc<Shared>>,
}

impl AuditStore {
    pub(crate) fn disabled() -> Self {
        Self { shared: None }
    }

    /// Open (or create) the audit database, close records a previous process
    /// left open, and start the writer thread.
    pub(crate) fn open(config: &crate::audit::AuditConfig, path: &FsPath) -> anyhow::Result<Self> {
        if !config.enabled {
            return Ok(Self::disabled());
        }
        let connection = open_connection(path)?;
        // Another version may be serving from this store right now (#2319):
        // close open records only when no other process has it open.
        let mut presence = Presence::enter(path);
        if presence.alone() {
            close_abandoned(&connection, now_ms(), &[])?;
        }
        let (tx, rx) = mpsc::sync_channel(QUEUE_CAPACITY);
        let retention = Retention {
            days: config.retention_days,
            max_requests: config.max_requests,
            max_bytes: config.max_bytes,
        };
        let stats = Arc::new(RingStats::default());
        let writer_stats = stats.clone();
        std::thread::Builder::new()
            .name("audit-writer".into())
            .spawn(move || writer_loop(connection, rx, retention, writer_stats))?;
        let store = Self {
            shared: Some(Arc::new(Shared {
                tx,
                path: path.to_owned(),
                capture_content: config.capture_content,
                max_body_bytes: config.max_body_bytes,
                dropped_events: AtomicU64::new(0),
                closed: Mutex::new(HashMap::new()),
                in_flight: Mutex::new(HashMap::new()),
                stats,
                presence: Mutex::new(presence),
                masker: std::sync::OnceLock::new(),
            })),
        };
        store.close_records_once_alone()?;
        Ok(store)
    }

    /// If the store was opened beside another process, close what that one
    /// left open once it is gone.
    fn close_records_once_alone(&self) -> anyhow::Result<()> {
        let Some(shared) = &self.shared else {
            return Ok(());
        };
        if shared.presence.lock().is_ok_and(|presence| presence.alone) {
            return Ok(());
        }
        let shared = Arc::downgrade(shared);
        std::thread::Builder::new()
            .name("audit-presence".into())
            .spawn(move || {
                while let Some(store) = shared.upgrade() {
                    if store.presence.lock().is_ok_and(|mut it| it.alone()) {
                        // Records opened after this moment are this process's own.
                        let before_ms = now_ms();
                        let own: Vec<String> = store
                            .in_flight
                            .lock()
                            .map(|open| open.keys().cloned().collect())
                            .unwrap_or_default();
                        let closed = open_connection(&store.path)
                            .and_then(|connection| close_abandoned(&connection, before_ms, &own));
                        if closed.is_ok() {
                            return;
                        }
                    }
                    drop(store);
                    std::thread::sleep(PRESENCE_TICK);
                }
            })?;
        Ok(())
    }

    pub(crate) fn enabled(&self) -> bool {
        self.shared.is_some()
    }

    fn trace(&self, request_id: &str) -> Option<Arc<TraceInner>> {
        self.shared
            .as_ref()?
            .in_flight
            .lock()
            .ok()?
            .get(request_id)
            .and_then(Weak::upgrade)
    }

    /// Merge handler facts into the open record (no-op when not audited).
    pub(crate) fn annotate(&self, request_id: &str, update: impl FnOnce(&mut Annotation)) {
        if let Some(trace) = self.trace(request_id) {
            if let Ok(mut annotation) = trace.annotation.lock() {
                update(&mut annotation);
            }
        }
    }

    /// Add one span event to an open record.
    pub(crate) fn span(
        &self,
        request_id: &str,
        name: &str,
        provider: Option<&str>,
        span_id: Option<&str>,
        attrs: Value,
    ) {
        if let Some(trace) = self.trace(request_id) {
            trace.span(name, provider, span_id, attrs);
        }
    }

    /// Content capture helper: `Some(text)` (capped) when content is kept.
    pub(crate) fn content(&self, text: &str) -> Option<String> {
        self.shared.as_ref()?.cap_text(text)
    }

    /// Open a record that is not an HTTP client request, such as a provider
    /// diagnose follow-up. The caller must finish it with [`Self::finish_internal`].
    pub(crate) fn begin_internal(
        &self,
        request_id: String,
        path: &str,
        request_kind: &str,
        body: &[u8],
        parent_request_id: Option<&str>,
    ) -> Option<InternalTrace> {
        let shared = self.shared.as_ref()?.clone();
        let trace_id = uuid::Uuid::new_v4().simple().to_string();
        let mut headers = serde_json::Map::new();
        headers.insert(
            "x-chat-gateway-request-kind".into(),
            Value::String(request_kind.to_owned()),
        );
        if let Some(parent) = parent_request_id.filter(|value| id_shaped(value)) {
            headers.insert(
                "x-chat-gateway-parent-request-id".into(),
                Value::String(parent.to_owned()),
            );
        }
        let trace = Arc::new(TraceInner {
            shared: shared.clone(),
            request_id: request_id.clone(),
            trace_id: trace_id.clone(),
            started: Instant::now(),
            seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            http_status: Mutex::new(None),
            annotation: Mutex::new(Annotation {
                request_kind: Some(request_kind.to_owned()),
                stream: Some(false),
                ..Annotation::default()
            }),
        });
        shared.send(Event::Begin(Box::new(BeginRecord {
            request_id: request_id.clone(),
            trace_id,
            parent_span_id: None,
            started_at_ms: now_ms(),
            method: "POST".into(),
            path: path.to_owned(),
            request_headers: Value::Object(headers).to_string(),
            request_bytes: body.len() as i64,
            request_body: shared.cap(body),
        })));
        if let Ok(mut open) = shared.in_flight.lock() {
            open.retain(|_, weak| weak.strong_count() > 0);
            open.insert(request_id, Arc::downgrade(&trace));
        }
        Some(InternalTrace { trace })
    }

    pub(crate) fn annotate_internal(
        &self,
        trace: &InternalTrace,
        update: impl FnOnce(&mut Annotation),
    ) {
        if let Ok(mut annotation) = trace.trace.annotation.lock() {
            update(&mut annotation);
        }
    }

    pub(crate) fn span_internal(
        &self,
        trace: &InternalTrace,
        name: &str,
        provider: Option<&str>,
        attrs: Value,
    ) {
        trace.trace.span(name, provider, None, attrs);
    }

    pub(crate) fn finish_internal(&self, trace: &InternalTrace, ok: bool, body: &[u8]) {
        if let Ok(mut status) = trace.trace.http_status.lock() {
            *status = Some(if ok { 200 } else { 502 });
        }
        trace.trace.finish(
            if ok { "completed" } else { "stream_error" },
            body,
            body.len(),
            false,
        );
    }

    /// Weak span handle for long-lived per-attempt state.
    pub(crate) fn sink(&self, request_id: &str) -> SpanSink {
        SpanSink {
            trace: self.trace(request_id).map(|trace| Arc::downgrade(&trace)),
        }
    }

    /// Record a content-free telemetry finding (#1971). The signature is
    /// sanitized to fixed-vocabulary tokens; detail keeps numbers only.
    pub(crate) fn raise_finding(&self, signature: Value, detail: Value) {
        if let Some(shared) = &self.shared {
            shared.send(Event::Finding {
                signature,
                detail,
                at_ms: now_ms(),
            });
        }
    }

    /// Block until every queued event is committed (tests and queries).
    pub(crate) fn flush(&self) {
        let Some(shared) = &self.shared else { return };
        let (ack_tx, ack_rx) = mpsc::channel();
        if shared.tx.send(Event::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_secs(10));
        }
    }

    /// Prometheus text for the audit pipeline: records closed per status
    /// (plus `unanswered`) and events dropped because the queue was full.
    pub(crate) fn render_metrics(&self) -> String {
        use std::fmt::Write;
        let Some((dropped, closed)) = self.metrics_snapshot() else {
            return String::new();
        };
        let mut out = String::new();
        let _ = writeln!(out, "# TYPE gateway_audit_requests_closed_total counter");
        for (status, count) in closed {
            let _ = writeln!(
                out,
                "gateway_audit_requests_closed_total{{status=\"{status}\"}} {count}"
            );
        }
        let _ = writeln!(out, "# TYPE gateway_audit_events_dropped_total counter");
        let _ = writeln!(out, "gateway_audit_events_dropped_total {dropped}");
        if let Some(stats) = self.shared.as_ref().map(|shared| &shared.stats) {
            let _ = writeln!(out, "# TYPE gateway_audit_records_evicted_total counter");
            for (reason, count) in [
                ("age", &stats.evicted_age),
                ("count", &stats.evicted_count),
                ("bytes", &stats.evicted_bytes),
            ] {
                let _ = writeln!(
                    out,
                    "gateway_audit_records_evicted_total{{reason=\"{reason}\"}} {}",
                    count.load(Ordering::Relaxed)
                );
            }
            let _ = writeln!(out, "# TYPE gateway_audit_findings_total counter");
            for (kind, count) in findings::KINDS.iter().zip(&stats.findings) {
                let _ = writeln!(
                    out,
                    "gateway_audit_findings_total{{kind=\"{kind}\"}} {}",
                    count.load(Ordering::Relaxed)
                );
            }
            let _ = writeln!(out, "# TYPE gateway_audit_stored_bytes gauge");
            let _ = writeln!(
                out,
                "gateway_audit_stored_bytes {}",
                stats.stored_bytes.load(Ordering::Relaxed)
            );
        }
        out
    }

    fn metrics_snapshot(&self) -> Option<(u64, Vec<(&'static str, u64)>)> {
        let shared = self.shared.as_ref()?;
        let mut closed: Vec<_> = shared
            .closed
            .lock()
            .map(|map| map.iter().map(|(k, v)| (*k, *v)).collect())
            .unwrap_or_default();
        closed.sort();
        Some((shared.dropped_events.load(Ordering::Relaxed), closed))
    }

    fn begin(&self, request: &Request<Body>, body: &[u8]) -> Option<Arc<TraceInner>> {
        let shared = self.shared.as_ref()?.clone();
        let headers = request.headers();
        let request_id = headers
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let (trace_id, parent_span_id) = match headers
            .get("traceparent")
            .and_then(|value| value.to_str().ok())
            .and_then(parse_traceparent)
        {
            Some((trace_id, parent)) => (trace_id, Some(parent)),
            None => (uuid::Uuid::new_v4().simple().to_string(), None),
        };
        let kept: serde_json::Map<String, Value> = KEPT_HEADERS
            .iter()
            .filter_map(|name| {
                headers
                    .get(*name)
                    .and_then(|value| value.to_str().ok())
                    .map(|value| ((*name).to_owned(), Value::String(value.to_owned())))
            })
            .chain(KEPT_ID_HEADERS.iter().filter_map(|name| {
                headers
                    .get(*name)
                    .and_then(|value| value.to_str().ok())
                    .filter(|value| id_shaped(value))
                    .map(|value| ((*name).to_owned(), Value::String(value.to_owned())))
            }))
            .collect();
        let trace = Arc::new(TraceInner {
            shared: shared.clone(),
            request_id: request_id.clone(),
            trace_id: trace_id.clone(),
            started: Instant::now(),
            seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            http_status: Mutex::new(None),
            annotation: Mutex::new(Annotation::default()),
        });
        shared.send(Event::Begin(Box::new(BeginRecord {
            request_id: request_id.clone(),
            trace_id,
            parent_span_id,
            started_at_ms: now_ms(),
            method: request.method().to_string(),
            path: request.uri().path().to_owned(),
            request_headers: Value::Object(kept).to_string(),
            request_bytes: body.len() as i64,
            request_body: shared.cap(body),
        })));
        if let Ok(mut open) = shared.in_flight.lock() {
            open.retain(|_, weak| weak.strong_count() > 0);
            open.insert(request_id, Arc::downgrade(&trace));
        }
        Some(trace)
    }

    /// Test helper: flushed full record by request id or trace id.
    #[cfg(test)]
    pub(crate) fn record_for_test(&self, id: &str) -> Option<Value> {
        self.flush();
        get_request(&self.db_path()?, id).ok().flatten()
    }

    /// Test helper: newest request summaries.
    #[cfg(test)]
    pub(crate) fn requests_for_test(&self) -> Option<Value> {
        self.flush();
        list_requests(
            &self.db_path()?,
            &ListQuery {
                limit: Some(100),
                ..ListQuery::default()
            },
        )
        .ok()
    }

    /// Test helper: flushed list response for `unanswered=1`.
    #[cfg(test)]
    pub(crate) fn unanswered_for_test(&self) -> Option<Value> {
        self.flush();
        list_requests(
            &self.db_path()?,
            &ListQuery {
                unanswered: Some("1".into()),
                ..ListQuery::default()
            },
        )
        .ok()
    }

    /// Provider, attributes and time of every span with this name since
    /// `since_ms`, oldest first: how in-memory learners warm-start from
    /// their own past outcomes after a restart (#2164). Empty when the
    /// store is disabled or unreadable.
    pub(crate) fn spans_named(
        &self,
        name: &str,
        since_ms: i64,
    ) -> Vec<(Option<String>, Value, i64)> {
        let Some(path) = self.db_path() else {
            return Vec::new();
        };
        self.flush();
        let read = || -> rusqlite::Result<Vec<(Option<String>, Value, i64)>> {
            let connection = read_connection(&path)?;
            let mut statement = connection.prepare(
                "SELECT provider, attrs, at_ms FROM spans WHERE name = ?1 AND at_ms >= ?2 \
                 ORDER BY at_ms",
            )?;
            let rows = statement
                .query_map(params![name, since_ms], |row| {
                    let attrs: String = row.get(1)?;
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        serde_json::from_str(&attrs).unwrap_or(Value::Null),
                        row.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        };
        read().unwrap_or_else(|error| {
            tracing::warn!(%error, span = name, "audit: span read failed");
            Vec::new()
        })
    }

    /// Per-provider performance windows and recent telemetry findings
    /// (content-free), for the provider status API. `None` when the store
    /// is disabled or unreadable.
    pub(crate) fn provider_report(&self, now_ms: i64) -> Option<ProviderReport> {
        let path = self.db_path()?;
        self.flush();
        let read = || -> rusqlite::Result<_> {
            let connection = read_connection(&path)?;
            Ok((
                provider_stats::provider_stats(&connection, now_ms)?,
                provider_stats::recent_findings(&connection, now_ms)?,
            ))
        };
        read()
            .map_err(|error| tracing::warn!(%error, "audit: provider report failed"))
            .ok()
    }

    /// Conversation scorecard from the audit records (product review
    /// 2026-12-27); `None` when the audit store is disabled or unreadable.
    pub(crate) fn scorecard(&self, now_ms: i64) -> Option<Value> {
        let path = self.db_path()?;
        self.flush();
        read_connection(&path)
            .and_then(|connection| provider_stats::scorecard(&connection, now_ms))
            .map_err(|error| tracing::warn!(%error, "audit: scorecard failed"))
            .ok()
    }

    /// Client-tool answers per provider over the capability window:
    /// (answers that called tools, all tool-enabled answers). Empty when the
    /// audit store is disabled or unreadable.
    pub(crate) fn tool_reply_counts(&self, now_ms: i64) -> BTreeMap<String, (u64, u64)> {
        let Some(path) = self.db_path() else {
            return BTreeMap::new();
        };
        self.flush();
        read_connection(&path)
            .and_then(|connection| provider_stats::tool_reply_counts(&connection, now_ms))
            .map_err(|error| tracing::warn!(%error, "audit: tool reply counts failed"))
            .unwrap_or_default()
    }

    fn mask(&self, body: &mut Value) {
        if let Some(shared) = self.shared.as_ref() {
            shared
                .masker
                .get_or_init(masking::Masker::new)
                .mask_value(body);
        }
    }

    fn db_path(&self) -> Option<PathBuf> {
        self.shared.as_ref().map(|shared| shared.path.clone())
    }
}

/// Handle that keeps an internal (non-HTTP) audit record open until finished.
pub(crate) struct InternalTrace {
    trace: Arc<TraceInner>,
}

/// Weak per-attempt span handle; never keeps a record open.
#[derive(Clone, Default)]
pub(crate) struct SpanSink {
    trace: Option<Weak<TraceInner>>,
}

impl SpanSink {
    pub(crate) fn span(
        &self,
        name: &str,
        provider: Option<&str>,
        span_id: Option<&str>,
        attrs: Value,
    ) {
        if let Some(trace) = self.trace.as_ref().and_then(Weak::upgrade) {
            trace.span(name, provider, span_id, attrs);
        }
    }

    pub(crate) fn content(&self, text: &str) -> Option<String> {
        self.trace
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|trace| trace.shared.cap_text(text))
    }
}

struct TraceInner {
    shared: Arc<Shared>,
    request_id: String,
    trace_id: String,
    started: Instant,
    seq: AtomicU64,
    closed: AtomicBool,
    http_status: Mutex<Option<u16>>,
    annotation: Mutex<Annotation>,
}

impl TraceInner {
    fn span(&self, name: &str, provider: Option<&str>, span_id: Option<&str>, attrs: Value) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) as i64;
        self.shared.send(Event::Span(Box::new(SpanRecord {
            request_id: self.request_id.clone(),
            seq,
            at_ms: now_ms(),
            offset_ms: elapsed_ms(self.started),
            name: name.to_owned(),
            provider: provider.map(str::to_owned),
            span_id: span_id.map(str::to_owned),
            attrs: attrs.to_string(),
        })));
    }

    fn finish(&self, status: &'static str, body: &[u8], total_bytes: usize, truncated: bool) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let http_status = self.http_status.lock().ok().and_then(|status| *status);
        let annotation = self
            .annotation
            .lock()
            .map(|annotation| annotation.clone())
            .unwrap_or_default();
        // Answered: the client received a complete 2xx response and the
        // handler (when it reports one) recorded a successful outcome.
        let answered = status == "completed"
            && http_status.is_some_and(|code| (200..300).contains(&code))
            && annotation
                .outcome
                .as_deref()
                .is_none_or(|outcome| outcome == "success");
        if let Ok(mut closed) = self.shared.closed.lock() {
            *closed.entry(status).or_default() += 1;
            if !answered {
                *closed.entry("unanswered").or_default() += 1;
            }
        }
        if let Ok(mut open) = self.shared.in_flight.lock() {
            open.remove(&self.request_id);
        }
        self.shared.send(Event::Finish(Box::new(FinishRecord {
            request_id: self.request_id.clone(),
            finished_at_ms: now_ms(),
            duration_ms: elapsed_ms(self.started),
            status,
            http_status,
            answered,
            annotation,
            response_bytes: total_bytes as i64,
            response_body: self.shared.cap(body),
            response_truncated: truncated || total_bytes > self.shared.max_body_bytes,
        })));
    }
}

impl Drop for TraceInner {
    fn drop(&mut self) {
        // The handler future was dropped before a response existed: the
        // client went away while the gateway was still working.
        self.finish("client_disconnected", &[], 0, false);
    }
}

/// Parse a W3C `traceparent` into `(trace_id, parent_span_id)`.
fn parse_traceparent(value: &str) -> Option<(String, String)> {
    let mut parts = value.trim().split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let parent = parts.next()?;
    let flags = parts.next()?;
    let hex = |text: &str, len: usize| {
        text.len() == len
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    (hex(version, 2)
        && version != "ff"
        && hex(trace_id, 32)
        && trace_id.bytes().any(|b| b != b'0')
        && hex(parent, 16)
        && parent.bytes().any(|b| b != b'0')
        && hex(flags, 2))
    .then(|| (trace_id.to_owned(), parent.to_owned()))
}

/// Gateway span id for a request: the first 16 hex digits of its request id.
fn gateway_span_id(request_id: &str) -> String {
    let hex: String = request_id
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(16)
        .collect();
    format!("{hex:0>16}")
}

/// Routes audited by [`middleware`]: the OpenAI-compatible API surface.
/// Login, relay and health traffic is excluded (credentials / noise), and
/// the audit API never audits itself.
pub(crate) fn audited_path(path: &str) -> bool {
    path.starts_with("/v1/") && !path.starts_with("/v1/audit")
}

/// Instrumentation middleware: open a record, tee the response body, close
/// the record when the client has received all of it (or went away).
pub(crate) async fn middleware(
    State(audit): State<AuditStore>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if !audit.enabled() || !audited_path(request.uri().path()) {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let request = Request::from_parts(parts, Body::empty());
            let trace = audit.begin(&request, &[]);
            let response = crate::api::api_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                "request_too_large",
                "request body exceeds the 1 MiB limit",
            );
            return finish_response(trace, response).await;
        }
    };
    let request = Request::from_parts(parts, Body::from(bytes.clone()));
    let trace = audit.begin(&request, &bytes);
    let response = next.run(request).await;
    finish_response(trace, response).await
}

async fn finish_response(trace: Option<Arc<TraceInner>>, mut response: Response) -> Response {
    let Some(trace) = trace else { return response };
    if let Ok(mut status) = trace.http_status.lock() {
        *status = Some(response.status().as_u16());
    }
    let headers = response.headers_mut();
    let span_id = gateway_span_id(&trace.request_id);
    if let Ok(value) = HeaderValue::from_str(&format!("00-{}-{span_id}-01", trace.trace_id)) {
        headers.insert("traceparent", value);
    }
    if let Ok(value) = HeaderValue::from_str(&trace.trace_id) {
        headers.insert("x-trace-id", value);
    }
    let streaming = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    let (parts, body) = response.into_parts();
    if streaming {
        let stream = AuditedStream {
            inner: body.into_data_stream(),
            trace: Some(trace),
            captured: Vec::new(),
            total: 0,
        };
        return Response::from_parts(parts, Body::from_stream(stream));
    }
    match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => {
            trace.finish("completed", &bytes, bytes.len(), false);
            Response::from_parts(parts, Body::from(bytes))
        }
        Err(_) => {
            trace.finish("stream_error", &[], 0, true);
            Response::from_parts(parts, Body::empty())
        }
    }
}

/// SSE body tee: forwards every frame unchanged and keeps a capped copy.
struct AuditedStream {
    inner: axum::body::BodyDataStream,
    trace: Option<Arc<TraceInner>>,
    captured: Vec<u8>,
    total: usize,
}

impl Stream for AuditedStream {
    type Item = Result<axum::body::Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_next(cx);
        match &polled {
            Poll::Ready(Some(Ok(bytes))) => {
                this.total = this.total.saturating_add(bytes.len());
                if let Some(trace) = &this.trace {
                    let room = trace
                        .shared
                        .max_body_bytes
                        .saturating_sub(this.captured.len());
                    if trace.shared.capture_content && room > 0 {
                        this.captured
                            .extend_from_slice(&bytes[..bytes.len().min(room)]);
                    }
                }
            }
            Poll::Ready(Some(Err(_))) => {
                if let Some(trace) = this.trace.take() {
                    trace.finish("stream_error", &this.captured, this.total, false);
                }
            }
            Poll::Ready(None) => {
                if let Some(trace) = this.trace.take() {
                    trace.finish("completed", &this.captured, this.total, false);
                }
            }
            Poll::Pending => {}
        }
        polled
    }
}

impl Drop for AuditedStream {
    fn drop(&mut self) {
        if let Some(trace) = self.trace.take() {
            trace.finish("client_disconnected", &self.captured, self.total, false);
        }
    }
}

// ---------------------------------------------------------------- storage

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS requests (
    request_id TEXT PRIMARY KEY,
    trace_id TEXT NOT NULL,
    parent_span_id TEXT,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    duration_ms INTEGER,
    method TEXT NOT NULL,
    path TEXT NOT NULL,
    status TEXT NOT NULL,
    http_status INTEGER,
    answered INTEGER,
    outcome TEXT,
    owner_key_id TEXT,
    model TEXT,
    request_kind TEXT,
    stream INTEGER,
    idempotency_key TEXT,
    provider TEXT,
    attempts INTEGER,
    trail TEXT,
    request_headers TEXT,
    request_bytes INTEGER NOT NULL DEFAULT 0,
    request_body BLOB,
    response_bytes INTEGER,
    response_body BLOB,
    response_truncated INTEGER,
    record_bytes INTEGER
);
CREATE INDEX IF NOT EXISTS requests_started ON requests(started_at_ms);
CREATE INDEX IF NOT EXISTS requests_trace ON requests(trace_id);
CREATE INDEX IF NOT EXISTS requests_idempotency ON requests(idempotency_key);
CREATE TABLE IF NOT EXISTS spans (
    request_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    offset_ms INTEGER NOT NULL,
    name TEXT NOT NULL,
    provider TEXT,
    span_id TEXT,
    attrs TEXT NOT NULL,
    PRIMARY KEY (request_id, seq)
);
";

fn open_connection(path: &FsPath) -> anyhow::Result<Connection> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let _: String = connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    connection.execute_batch("PRAGMA synchronous=NORMAL;")?;
    connection.execute_batch(SCHEMA)?;
    connection.execute_batch(findings::SCHEMA)?;
    findings::migrate(&connection)?;
    migrate_record_bytes(&connection)?;
    Ok(connection)
}

/// Fixed per-row overhead charged to the byte ring besides content, so a
/// store of many small records is still bounded.
const REQUEST_ROW_OVERHEAD: i64 = 256;
const SPAN_ROW_OVERHEAD: i64 = 64;
/// SQL size of an existing record, matching what [`apply`] charges.
const RECORD_BYTES_EXPR: &str = "256 \
    + COALESCE(length(CAST(request_body AS BLOB)), 0) \
    + COALESCE(length(CAST(response_body AS BLOB)), 0) \
    + COALESCE(length(CAST(request_headers AS BLOB)), 0) \
    + COALESCE(length(CAST(trail AS BLOB)), 0) \
    + COALESCE((SELECT SUM(64 + length(CAST(attrs AS BLOB))) FROM spans \
                WHERE spans.request_id = requests.request_id), 0)";

/// Databases written before the byte ring (#1967) lack `record_bytes`: add it
/// and size the existing records once.
fn migrate_record_bytes(connection: &Connection) -> rusqlite::Result<()> {
    let has_column = connection
        .prepare("SELECT 1 FROM pragma_table_info('requests') WHERE name = 'record_bytes'")?
        .exists([])?;
    if !has_column {
        connection.execute_batch("ALTER TABLE requests ADD COLUMN record_bytes INTEGER")?;
    }
    connection.execute(
        &format!(
            "UPDATE requests SET record_bytes = {RECORD_BYTES_EXPR} WHERE record_bytes IS NULL"
        ),
        [],
    )?;
    Ok(())
}

fn text_len(text: &Option<String>) -> i64 {
    text.as_ref().map_or(0, |text| text.len() as i64)
}

fn blob_len(bytes: &Option<Vec<u8>>) -> i64 {
    bytes.as_ref().map_or(0, |bytes| bytes.len() as i64)
}

const PRESENCE_TICK: Duration = Duration::from_secs(1);

/// A shared file lock held while a process has the audit store open. Without
/// lock support a process counts as alone, as before #2319.
struct Presence {
    lock: Option<std::fs::File>,
    alone: bool,
}

impl Presence {
    fn enter(path: &FsPath) -> Self {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut presence = Self {
            lock: options.open(path.with_extension("sqlite3.lock")).ok(),
            alone: false,
        };
        presence.alone();
        presence
    }

    /// True when no other process has the store open. Leaves the shared lock
    /// in place either way.
    fn alone(&mut self) -> bool {
        self.alone = match &self.lock {
            Some(lock) => {
                let exclusive = fs2::FileExt::try_lock_exclusive(lock);
                let _ = fs2::FileExt::lock_shared(lock);
                !exclusive.is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
            }
            None => true,
        };
        self.alone
    }
}

/// Close records whose process is gone, except `own` (this process's).
fn close_abandoned(connection: &Connection, before_ms: i64, own: &[String]) -> anyhow::Result<()> {
    let abandoned = connection.execute(
        "UPDATE requests SET status = 'abandoned', answered = 0, finished_at_ms = ?1 \
         WHERE status = 'in_flight' AND started_at_ms <= ?1 \
         AND request_id NOT IN (SELECT value FROM json_each(?2))",
        params![before_ms, serde_json::to_string(own)?],
    )?;
    if abandoned > 0 {
        tracing::warn!(
            abandoned,
            "audit: requests left open by a previous gateway process were marked abandoned"
        );
    }
    Ok(())
}

struct Retention {
    days: u32,
    max_requests: u64,
    max_bytes: u64,
}

/// Writer-thread results shared with `/metrics`: records evicted by each
/// retention bound and the content bytes currently stored.
#[derive(Default)]
struct RingStats {
    evicted_age: AtomicU64,
    evicted_count: AtomicU64,
    evicted_bytes: AtomicU64,
    stored_bytes: AtomicU64,
    /// Occurrences classified by the findings engine, per kind (#1971).
    findings: [AtomicU64; 3],
}

fn writer_loop(
    mut connection: Connection,
    rx: mpsc::Receiver<Event>,
    retention: Retention,
    stats: Arc<RingStats>,
) {
    let mut last_sweep: Option<Instant> = None;
    // Sweep early once this much was written since the last sweep, so a
    // burst of large bodies cannot overshoot the ring for ten minutes.
    let early_sweep_bytes = if retention.max_bytes == 0 {
        u64::MAX
    } else {
        (retention.max_bytes / 32).max(1)
    };
    let mut written_since_sweep: u64 = 0;
    match findings::backfill(&connection) {
        Ok(0) => {}
        Ok(classified) => tracing::info!(
            classified,
            "audit: existing records classified into findings"
        ),
        Err(error) => tracing::warn!(%error, "audit: findings backfill failed"),
    }
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        while batch.len() < WRITE_BATCH {
            match rx.try_recv() {
                Ok(event) => batch.push(event),
                Err(_) => break,
            }
        }
        let mut acks = Vec::new();
        match connection.transaction() {
            Ok(transaction) => {
                for event in batch {
                    match event {
                        Event::Flush(ack) => acks.push(ack),
                        event => match apply(&transaction, event, &stats) {
                            Ok(bytes) => {
                                written_since_sweep =
                                    written_since_sweep.saturating_add(bytes.max(0) as u64)
                            }
                            Err(error) => tracing::warn!(%error, "audit: event write failed"),
                        },
                    }
                }
                if let Err(error) = transaction.commit() {
                    tracing::warn!(%error, "audit: batch commit failed");
                }
            }
            Err(error) => tracing::warn!(%error, "audit: transaction could not start"),
        }
        for ack in acks {
            let _ = ack.send(());
        }
        if last_sweep.is_none_or(|at| at.elapsed() >= SWEEP_EVERY)
            || written_since_sweep >= early_sweep_bytes
        {
            last_sweep = Some(Instant::now());
            written_since_sweep = 0;
            if let Err(error) = sweep(&connection, &retention, &stats) {
                tracing::warn!(%error, "audit: retention sweep failed");
            }
        }
    }
}

/// Apply one event; returns the bytes it added to the ring.
fn apply(connection: &Connection, event: Event, stats: &RingStats) -> rusqlite::Result<i64> {
    let added = match event {
        Event::Begin(record) => {
            let bytes = REQUEST_ROW_OVERHEAD
                + blob_len(&record.request_body)
                + record.request_headers.len() as i64;
            let idempotency_key = serde_json::from_str::<Value>(&record.request_headers)
                .ok()
                .and_then(|headers| {
                    headers
                        .get("x-idempotency-key")?
                        .as_str()
                        .map(str::to_owned)
                });
            connection.execute(
                "INSERT OR REPLACE INTO requests (request_id, trace_id, parent_span_id, \
                 started_at_ms, method, path, status, idempotency_key, request_headers, \
                 request_bytes, request_body, record_bytes) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'in_flight', ?7, ?8, ?9, ?10, ?11)",
                params![
                    record.request_id,
                    record.trace_id,
                    record.parent_span_id,
                    record.started_at_ms,
                    record.method,
                    record.path,
                    idempotency_key,
                    record.request_headers,
                    record.request_bytes,
                    record.request_body,
                    bytes,
                ],
            )?;
            bytes
        }
        Event::Span(record) => {
            let bytes = SPAN_ROW_OVERHEAD + record.attrs.len() as i64;
            connection.execute(
                "INSERT OR REPLACE INTO spans (request_id, seq, at_ms, offset_ms, name, \
                 provider, span_id, attrs) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    record.request_id,
                    record.seq,
                    record.at_ms,
                    record.offset_ms,
                    record.name,
                    record.provider,
                    record.span_id,
                    record.attrs,
                ],
            )?;
            connection.execute(
                "UPDATE requests SET record_bytes = COALESCE(record_bytes, 0) + ?2 \
                 WHERE request_id = ?1",
                params![record.request_id, bytes],
            )?;
            bytes
        }
        Event::Finish(record) => {
            let annotation = record.annotation;
            let bytes = blob_len(&record.response_body) + text_len(&annotation.trail);
            connection.execute(
                "UPDATE requests SET finished_at_ms = ?2, duration_ms = ?3, status = ?4, \
                 http_status = ?5, answered = ?6, outcome = ?7, owner_key_id = ?8, model = ?9, \
                 request_kind = ?10, stream = ?11, provider = ?12, attempts = ?13, trail = ?14, \
                 response_bytes = ?15, response_body = ?16, response_truncated = ?17, \
                 record_bytes = COALESCE(record_bytes, 0) + ?18 \
                 WHERE request_id = ?1",
                params![
                    record.request_id,
                    record.finished_at_ms,
                    record.duration_ms,
                    record.status,
                    record.http_status,
                    record.answered,
                    annotation.outcome,
                    annotation.owner_key_id,
                    annotation.model,
                    annotation.request_kind,
                    annotation.stream,
                    annotation.provider,
                    annotation.attempts.map(|count| count as i64),
                    annotation.trail,
                    record.response_bytes,
                    record.response_body,
                    record.response_truncated,
                    bytes,
                ],
            )?;
            // Spans were queued before the close, so the record is complete.
            match findings::record_request(connection, &record.request_id) {
                Ok(counts) => {
                    for (total, count) in stats.findings.iter().zip(counts) {
                        total.fetch_add(count, Ordering::Relaxed);
                    }
                }
                Err(error) => tracing::warn!(%error, "audit: findings classification failed"),
            }
            bytes
        }
        Event::Finding {
            signature,
            detail,
            at_ms,
        } => {
            findings::record_telemetry(connection, &signature, &detail, at_ms)?;
            stats.findings[2].fetch_add(1, Ordering::Relaxed);
            0
        }
        Event::Flush(_) => 0,
    };
    Ok(added)
}

fn delete_requests_where(
    connection: &Connection,
    condition: &str,
    value: i64,
) -> rusqlite::Result<u64> {
    connection.execute(
        &format!("DELETE FROM spans WHERE request_id IN (SELECT request_id FROM requests WHERE {condition})"),
        params![value],
    )?;
    Ok(connection.execute(
        &format!("DELETE FROM requests WHERE {condition}"),
        params![value],
    )? as u64)
}

fn stored_bytes(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row(
        "SELECT COALESCE(SUM(record_bytes), 0) FROM requests",
        [],
        |row| row.get(0),
    )
}

/// Evict the oldest finished records until the stored content is at most
/// `target` bytes. Open records are never evicted: their writer still needs
/// the row. Returns (records evicted, bytes stored afterwards).
fn evict_to_bytes(connection: &Connection, target: i64) -> rusqlite::Result<(u64, i64)> {
    let mut stored = stored_bytes(connection)?;
    if stored <= target {
        return Ok((0, stored));
    }
    let mut victims = Vec::new();
    {
        let mut oldest = connection.prepare(
            "SELECT request_id, COALESCE(record_bytes, 0) FROM requests \
             WHERE status != 'in_flight' ORDER BY started_at_ms, request_id",
        )?;
        let mut rows = oldest.query([])?;
        while stored > target {
            let Some(row) = rows.next()? else { break };
            let id: String = row.get(0)?;
            let bytes: i64 = row.get(1)?;
            stored -= bytes;
            victims.push(id);
        }
    }
    let mut spans = connection.prepare("DELETE FROM spans WHERE request_id = ?1")?;
    let mut requests = connection.prepare("DELETE FROM requests WHERE request_id = ?1")?;
    for id in &victims {
        spans.execute(params![id])?;
        requests.execute(params![id])?;
    }
    Ok((victims.len() as u64, stored_bytes(connection)?))
}

fn sweep(
    connection: &Connection,
    retention: &Retention,
    stats: &RingStats,
) -> rusqlite::Result<()> {
    if retention.days > 0 {
        let cutoff = now_ms() - i64::from(retention.days) * 86_400_000;
        let evicted = delete_requests_where(connection, "started_at_ms < ?1", cutoff)?;
        stats.evicted_age.fetch_add(evicted, Ordering::Relaxed);
    }
    if retention.max_requests > 0 {
        let keep = retention.max_requests.min(i64::MAX as u64) as i64;
        let boundary: Option<i64> = connection
            .query_row(
                "SELECT started_at_ms FROM requests ORDER BY started_at_ms DESC LIMIT 1 OFFSET ?1",
                params![keep],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(boundary) = boundary {
            let evicted = delete_requests_where(connection, "started_at_ms <= ?1", boundary)?;
            stats.evicted_count.fetch_add(evicted, Ordering::Relaxed);
        }
    }
    let stored = if retention.max_bytes > 0 {
        let limit = retention.max_bytes.min(i64::MAX as u64) as i64;
        if stored_bytes(connection)? > limit {
            // Evict down to 90% so a full ring is not swept on every batch.
            let (evicted, stored) = evict_to_bytes(connection, limit / 10 * 9)?;
            stats.evicted_bytes.fetch_add(evicted, Ordering::Relaxed);
            stored
        } else {
            stored_bytes(connection)?
        }
    } else {
        stored_bytes(connection)?
    };
    stats
        .stored_bytes
        .store(stored.max(0) as u64, Ordering::Relaxed);
    findings::sweep(connection)?;
    Ok(())
}

// ------------------------------------------------------------------ query

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<u32>,
    /// `1`/`true`: only requests that did not receive an answer.
    unanswered: Option<String>,
    status: Option<String>,
    provider: Option<String>,
    path: Option<String>,
    since_ms: Option<i64>,
    /// `x-chat-gateway-client` of the requests.
    client: Option<String>,
    /// Zero-based pagination offset for evidence export.
    offset: Option<u32>,
}

fn truthy(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "true" | "yes"))
}

fn audit_unavailable() -> Response {
    crate::api::api_error(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        "audit_disabled",
        "request audit is disabled (audit.enabled: false)",
    )
}

fn query_failed() -> Response {
    crate::api::api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "audit_query_failed",
        "the audit database could not be read",
    )
}

/// The caller's key, when keys are configured.
type Caller = Option<axum::Extension<crate::app_state::AuthKeyContext>>;

/// An audit answer as this caller may see it: only an admin key gets secrets
/// as they are stored (#2332).
fn answer(audit: &AuditStore, mut body: Value, caller: &Caller) -> Value {
    let masked = !caller.as_ref().is_some_and(|context| context.admin);
    if masked {
        audit.mask(&mut body);
    }
    if let Value::Object(map) = &mut body {
        map.insert("secrets_masked".into(), Value::Bool(masked));
    }
    body
}

const SUMMARY_COLUMNS: &str = "request_id, trace_id, started_at_ms, duration_ms, method, path, \
     status, http_status, answered, outcome, model, request_kind, stream, idempotency_key, \
     provider, attempts, trail, request_bytes, response_bytes, \
     json_extract(request_headers, '$.\"x-chat-gateway-client\"'), \
     json_extract(request_headers, '$.\"x-chat-gateway-session\"')";

fn summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "request_id": row.get::<_, String>(0)?,
        "trace_id": row.get::<_, String>(1)?,
        "started_at_ms": row.get::<_, i64>(2)?,
        "duration_ms": row.get::<_, Option<i64>>(3)?,
        "method": row.get::<_, String>(4)?,
        "path": row.get::<_, String>(5)?,
        "status": row.get::<_, String>(6)?,
        "http_status": row.get::<_, Option<i64>>(7)?,
        "answered": row.get::<_, Option<bool>>(8)?,
        "outcome": row.get::<_, Option<String>>(9)?,
        "model": row.get::<_, Option<String>>(10)?,
        "request_kind": row.get::<_, Option<String>>(11)?,
        "stream": row.get::<_, Option<bool>>(12)?,
        "idempotency_key": row.get::<_, Option<String>>(13)?,
        "provider": row.get::<_, Option<String>>(14)?,
        "attempts": row.get::<_, Option<i64>>(15)?,
        "trail": row.get::<_, Option<String>>(16)?,
        "request_bytes": row.get::<_, i64>(17)?,
        "response_bytes": row.get::<_, Option<i64>>(18)?,
        "client": row.get::<_, Option<String>>(19)?,
        "session": row.get::<_, Option<String>>(20)?,
        "terminal": terminal_class(
            &row.get::<_, String>(6)?,
            row.get::<_, Option<bool>>(8)?,
            row.get::<_, Option<String>>(9)?.as_deref(),
            row.get::<_, Option<String>>(16)?.as_deref(),
        ),
    }))
}

/// Derived ending of one audited request. Stored `status` stays the
/// transport close reason so evolve, findings and the scorecard keep
/// their existing classes. `timed_out` is visible when the failover trail
/// recorded a provider timeout (`timeout@stage`).
pub(crate) fn terminal_class(
    status: &str,
    answered: Option<bool>,
    outcome: Option<&str>,
    trail: Option<&str>,
) -> &'static str {
    match status {
        "in_flight" => "in_flight",
        "client_disconnected" => "client_disconnected",
        "abandoned" => "abandoned",
        "stream_error" => "stream_error",
        "completed" if answered == Some(true) => "completed",
        "completed"
            if outcome == Some("timeout")
                || trail.is_some_and(|trail| trail.contains("timeout@")) =>
        {
            "timed_out"
        }
        "completed" => "failed",
        _ => "failed",
    }
}

fn read_connection(path: &FsPath) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

fn list_requests(path: &FsPath, query: &ListQuery) -> rusqlite::Result<Value> {
    let connection = read_connection(path)?;
    let limit = i64::from(query.limit.unwrap_or(50).clamp(1, 1000));
    let since = query.since_ms.unwrap_or(0);
    let offset = i64::from(query.offset.unwrap_or(0));
    let unanswered = truthy(query.unanswered.as_deref());
    let sql = format!(
        "SELECT {SUMMARY_COLUMNS} FROM requests WHERE started_at_ms >= ?1 \
         AND (?2 = 0 OR (status != 'in_flight' AND COALESCE(answered, 0) = 0)) \
         AND (?3 IS NULL OR status = ?3) AND (?4 IS NULL OR provider = ?4 OR trail LIKE '%' || ?4 || '[%') \
         AND (?5 IS NULL OR path = ?5) \
         AND (?8 IS NULL OR json_extract(request_headers, '$.\"x-chat-gateway-client\"') = ?8) \
         ORDER BY started_at_ms DESC, request_id DESC LIMIT ?6 OFFSET ?7"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement
        .query_map(
            params![
                since,
                unanswered,
                query.status,
                query.provider,
                query.path,
                limit,
                offset,
                query.client
            ],
            summary_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut totals = connection.prepare(
        "SELECT status, COALESCE(answered, 0), COUNT(*) FROM requests WHERE started_at_ms >= ?1 \
         GROUP BY status, COALESCE(answered, 0)",
    )?;
    let mut by_status = serde_json::Map::new();
    let (mut total, mut answered_total) = (0i64, 0i64);
    for row in totals.query_map(params![since], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, bool>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })? {
        let (status, answered, count) = row?;
        total += count;
        if answered {
            answered_total += count;
        }
        let entry = by_status.entry(status).or_insert(json!(0));
        *entry = json!(entry.as_i64().unwrap_or(0) + count);
    }
    let in_flight = by_status
        .get("in_flight")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(json!({
        "summary": {
            "since_ms": since,
            "total": total,
            "answered": answered_total,
            "unanswered": total - answered_total - in_flight,
            "in_flight": in_flight,
            "by_status": by_status,
        },
        "requests": rows,
    }))
}

fn body_text(bytes: Option<Vec<u8>>) -> Value {
    match bytes {
        None => Value::Null,
        Some(bytes) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))
        }
    }
}

/// Reassemble what the client saw: SSE deltas concatenated, or the JSON
/// completion's message; plus any error object the client received.
fn reconstruct_response(body: &Value) -> (Option<String>, Vec<Value>) {
    let mut errors = Vec::new();
    match body {
        Value::String(text) if text.contains("data:") => {
            let mut content = String::new();
            for line in text.lines() {
                let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                    continue;
                };
                let Ok(chunk) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if let Some(error) = chunk.get("error") {
                    errors.push(error.clone());
                }
                if let Some(delta) = chunk
                    .pointer("/choices/0/delta/content")
                    .and_then(Value::as_str)
                {
                    content.push_str(delta);
                }
            }
            (Some(content), errors)
        }
        Value::Object(_) => {
            if let Some(error) = body.get("error") {
                errors.push(error.clone());
            }
            let content = body
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
                .map(str::to_owned);
            (content, errors)
        }
        _ => (None, errors),
    }
}

fn get_request(path: &FsPath, id: &str) -> rusqlite::Result<Option<Value>> {
    let connection = read_connection(path)?;
    let request_id: Option<String> = connection
        .query_row(
            "SELECT request_id FROM requests WHERE request_id = ?1 OR trace_id = ?1 \
             ORDER BY started_at_ms DESC LIMIT 1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    // A response reference (`<provider>-s<session>-r<request>`) or a bare
    // request-id prefix. The prefix holds only hex digits and '-', so it
    // carries no LIKE wildcards; the newest match wins.
    let request_id = match (request_id, crate::response_ref::audit_request_prefix(id)) {
        (Some(found), _) => Some(found),
        (None, Some(prefix)) => connection
            .query_row(
                "SELECT request_id FROM requests WHERE request_id LIKE ?1 || '%' \
                 ORDER BY started_at_ms DESC LIMIT 1",
                params![prefix],
                |row| row.get(0),
            )
            .optional()?,
        (None, None) => None,
    };
    let Some(request_id) = request_id else {
        return Ok(None);
    };
    let detail = connection.query_row(
        &format!(
            "SELECT {SUMMARY_COLUMNS}, parent_span_id, owner_key_id, request_headers, \
             request_body, response_body, response_truncated, finished_at_ms \
             FROM requests WHERE request_id = ?1"
        ),
        params![request_id],
        |row| {
            let mut summary = summary_row(row)?;
            let response_body = body_text(row.get(25)?);
            let (response_text, response_errors) = reconstruct_response(&response_body);
            let extra = json!({
                "parent_span_id": row.get::<_, Option<String>>(21)?,
                "owner_key_id": row.get::<_, Option<String>>(22)?,
                "request_headers": row
                    .get::<_, Option<String>>(23)?
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                "request_body": body_text(row.get(24)?),
                "response_body": response_body,
                "response_text": response_text,
                "response_errors": response_errors,
                "response_truncated": row.get::<_, Option<bool>>(26)?,
                "finished_at_ms": row.get::<_, Option<i64>>(27)?,
            });
            if let (Value::Object(base), Value::Object(extra)) = (&mut summary, extra) {
                base.extend(extra);
            }
            Ok(summary)
        },
    )?;
    let mut spans = connection.prepare(
        "SELECT seq, at_ms, offset_ms, name, provider, span_id, attrs FROM spans \
         WHERE request_id = ?1 ORDER BY seq",
    )?;
    let spans = spans
        .query_map(params![request_id], |row| {
            Ok(json!({
                "seq": row.get::<_, i64>(0)?,
                "at_ms": row.get::<_, i64>(1)?,
                "offset_ms": row.get::<_, i64>(2)?,
                "name": row.get::<_, String>(3)?,
                "provider": row.get::<_, Option<String>>(4)?,
                "span_id": row.get::<_, Option<String>>(5)?,
                "attrs": serde_json::from_str::<Value>(&row.get::<_, String>(6)?).unwrap_or(Value::Null),
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Other requests of the same logical call: same client trace, or the
    // same idempotency key (client retries).
    let mut related = connection.prepare(&format!(
        "SELECT {SUMMARY_COLUMNS} FROM requests WHERE request_id != ?1 AND \
         (trace_id = (SELECT trace_id FROM requests WHERE request_id = ?1) OR \
          (idempotency_key IS NOT NULL AND idempotency_key = \
           (SELECT idempotency_key FROM requests WHERE request_id = ?1))) \
         ORDER BY started_at_ms LIMIT 100"
    ))?;
    let related = related
        .query_map(params![request_id], summary_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(
        json!({ "request": detail, "spans": spans, "related": related }),
    ))
}

/// `GET /v1/audit/requests`: newest records plus a status summary.
pub(crate) async fn list_handler(
    State(state): State<Arc<crate::app_state::AppState>>,
    caller: Caller,
    Query(query): Query<ListQuery>,
) -> Response {
    let audit = state.audit.clone();
    let Some(path) = audit.db_path() else {
        return audit_unavailable();
    };
    let result = tokio::task::spawn_blocking(move || {
        audit.flush();
        list_requests(&path, &query).map(|body| answer(&audit, body, &caller))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        _ => query_failed(),
    }
}

/// `GET /v1/audit/findings`: content-free failure fingerprints (#1971), most
/// recently seen first. Filters: `kind=request|attempt`, `since_ms`, `limit`.
pub(crate) async fn findings_handler(
    State(state): State<Arc<crate::app_state::AppState>>,
    Query(query): Query<FindingsQuery>,
) -> Response {
    let audit = state.audit.clone();
    let Some(path) = audit.db_path() else {
        return audit_unavailable();
    };
    let result = tokio::task::spawn_blocking(move || {
        audit.flush();
        let connection = read_connection(&path)?;
        findings::list(&connection, &query)
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        _ => query_failed(),
    }
}

/// Evidence limits for one finding bundle.
const BUNDLE_FIELD_BYTES: usize = 16 * 1024;
const BUNDLE_RAW_RECORDS: usize = 40;
const BUNDLE_RAW_FIELD_BYTES: usize = 4 * 1024;
/// Raw-capture records this long before the first or after the last span of
/// a sample still belong to it.
const BUNDLE_RAW_MARGIN_MS: i64 = 2_000;

fn shorten(value: &mut Value, max_bytes: usize) {
    match value {
        Value::String(text) if text.len() > max_bytes => {
            let mut end = max_bytes;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.push_str("…[truncated]");
        }
        Value::Array(items) => items.iter_mut().for_each(|item| shorten(item, max_bytes)),
        Value::Object(map) => map.values_mut().for_each(|item| shorten(item, max_bytes)),
        _ => {}
    }
}

/// Owner-private evidence for one finding (#1971 phase 3): the finding, each
/// sample request still retained by the ring (record, spans with prompts,
/// provider responses and errors), and the raw provider traffic each
/// provider captured while that request ran.
fn finding_bundle(path: &FsPath, fingerprint: &str) -> rusqlite::Result<Option<Value>> {
    let connection = read_connection(path)?;
    let Some(finding) = findings::get(&connection, fingerprint)? else {
        return Ok(None);
    };
    let mut samples = Vec::new();
    let mut evicted = Vec::new();
    for id in finding["sample_request_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let Some(mut record) = get_request(path, id)? else {
            evicted.push(Value::from(id));
            continue;
        };
        let spans = record["spans"].as_array().cloned().unwrap_or_default();
        let times: Vec<i64> = spans
            .iter()
            .filter_map(|span| span["at_ms"].as_i64())
            .collect();
        let mut providers: Vec<&str> = spans
            .iter()
            .filter_map(|span| span["provider"].as_str())
            .collect();
        providers.sort_unstable();
        providers.dedup();
        let mut raw = serde_json::Map::new();
        if let (Some(first), Some(last)) = (times.iter().min(), times.iter().max()) {
            for provider in providers {
                let records = crate::browser::capture_excerpt(
                    provider,
                    first - BUNDLE_RAW_MARGIN_MS,
                    last + BUNDLE_RAW_MARGIN_MS,
                    BUNDLE_RAW_RECORDS,
                    BUNDLE_RAW_FIELD_BYTES,
                );
                if !records.is_empty() {
                    raw.insert(provider.to_owned(), Value::from(records));
                }
            }
        }
        shorten(&mut record, BUNDLE_FIELD_BYTES);
        record["raw_capture"] = Value::Object(raw);
        samples.push(record);
    }
    Ok(Some(json!({
        "finding": finding,
        "samples": samples,
        "evicted_sample_ids": evicted,
    })))
}

/// `GET /v1/audit/findings/{fingerprint}`: the finding plus its owner-private
/// evidence bundle and the current metric series for the finding's provider
/// or shard. Contains content; the finding itself stays content-free.
pub(crate) async fn finding_handler(
    State(state): State<Arc<crate::app_state::AppState>>,
    caller: Caller,
    Path(fingerprint): Path<String>,
) -> Response {
    let audit = state.audit.clone();
    let Some(path) = audit.db_path() else {
        return audit_unavailable();
    };
    let metrics = crate::api::ops::metrics_text(&state);
    let result = tokio::task::spawn_blocking(move || {
        audit.flush();
        let bundle = finding_bundle(&path, &fingerprint)?;
        Ok::<_, rusqlite::Error>(bundle.map(|body| answer(&audit, body, &caller)))
    })
    .await;
    match result {
        Ok(Ok(Some(mut bundle))) => {
            let signature = &bundle["finding"]["signature"];
            let scope: Vec<String> = ["provider", "shard"]
                .into_iter()
                .filter_map(|key| {
                    signature[key]
                        .as_str()
                        .map(|value| format!("{key}=\"{value}\""))
                })
                .collect();
            let series: Vec<&str> = metrics
                .lines()
                .filter(|line| !line.starts_with('#'))
                .filter(|line| {
                    line.starts_with("gateway_audit_")
                        || scope.iter().any(|label| line.contains(label.as_str()))
                })
                .take(300)
                .collect();
            bundle["metrics"] = Value::from(series);
            Json(bundle).into_response()
        }
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"type": "not_found", "message": "no such finding"}})),
        )
            .into_response(),
        _ => query_failed(),
    }
}

/// `GET /v1/audit/requests/{request_id|trace_id|response reference}`: full
/// record with spans. A response reference or request-id prefix (8+ hex)
/// selects the newest matching request.
pub(crate) async fn get_handler(
    State(state): State<Arc<crate::app_state::AppState>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    let audit = state.audit.clone();
    let Some(path) = audit.db_path() else {
        return audit_unavailable();
    };
    let result = tokio::task::spawn_blocking(move || {
        audit.flush();
        Ok::<_, rusqlite::Error>(get_request(&path, &id)?.map(|body| answer(&audit, body, &caller)))
    })
    .await;
    match result {
        Ok(Ok(Some(body))) => Json(body).into_response(),
        Ok(Ok(None)) => crate::api::api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "audit_record_not_found",
            "no audit record has that request id or trace id",
        ),
        _ => query_failed(),
    }
}

/// Spans a ledger shows, and the only attribute keys it copies from them:
/// all are counts, fixed labels, indices or client tool names.
const LEDGER_SPANS: &[&str] = &[
    "prompt_fitted",
    "tool_results_compacted",
    "attempt_dispatched",
    "attempt_failed",
    "attempt_response",
    "tool_reply",
];
const LEDGER_ATTRS: &[&str] = &[
    "stage",
    "reason",
    "outcome",
    "prompt_bytes",
    "content_bytes",
    "limit_chars",
    "original_chars",
    "fitted_chars",
    "omitted_messages",
    "replayed_messages",
    "omitted_ranges",
    "shortened",
    "tasks_shortened",
    "chars_saved",
    "tools_offered",
    "calls",
    "names",
];
const LEDGER_MAX_REQUESTS: i64 = 500;

/// request_id, started_at_ms, duration_ms, status, http_status, outcome,
/// request_kind, attempts, trail.
type LedgerRow = (
    String,
    i64,
    Option<i64>,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
);

/// One session's execution ledger (product review 2026-12-27): every chat
/// request carrying `key` as its OpenCode session, conversation or episode
/// id, oldest first, with its outcome and the attempt, fitting and tool
/// spans behind it. Built from the audit records; content-free.
fn ledger(path: &FsPath, key: &str) -> rusqlite::Result<Value> {
    let connection = read_connection(path)?;
    let mut requests = connection.prepare(
        "SELECT request_id, started_at_ms, duration_ms, status, http_status, outcome, \
         request_kind, attempts, trail FROM requests \
         WHERE path = '/v1/chat/completions' AND ( \
         json_extract(request_headers, '$.\"x-opencode-session\"') = ?1 OR \
         json_extract(request_headers, '$.\"x-chat-gateway-conversation-id\"') = ?1 OR \
         json_extract(request_headers, '$.\"x-chat-gateway-episode-id\"') = ?1) \
         ORDER BY started_at_ms, request_id LIMIT ?2",
    )?;
    let mut spans = connection.prepare(
        "SELECT name, provider, at_ms, attrs FROM spans WHERE request_id = ?1 ORDER BY seq",
    )?;
    let rows: Vec<LedgerRow> = requests
        .query_map(params![key, LEDGER_MAX_REQUESTS], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut classes: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut turns = Vec::with_capacity(rows.len());
    for (id, started, duration, status, http, outcome, kind, attempts, trail) in rows {
        let class = provider_stats::conversation_class(&status, outcome.as_deref());
        *classes.entry(class).or_default() += 1;
        let events: Vec<Value> = spans
            .query_map(params![id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .filter_map(Result::ok)
            .filter(|(name, ..)| LEDGER_SPANS.contains(&name.as_str()))
            .map(|(name, provider, at_ms, attrs)| {
                let attrs: Value = attrs
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .unwrap_or(Value::Null);
                let kept: serde_json::Map<String, Value> = LEDGER_ATTRS
                    .iter()
                    .filter_map(|key| {
                        attrs
                            .get(*key)
                            .map(|value| ((*key).to_owned(), value.clone()))
                    })
                    .collect();
                json!({"event": name, "provider": provider, "at_ms": at_ms, "attrs": kept})
            })
            .collect();
        turns.push(json!({
            "request_id": id,
            "started_at_ms": started,
            "duration_ms": duration,
            "request_kind": kind,
            "http_status": http,
            "class": class,
            "attempts": attempts,
            "trail": trail,
            "events": events,
        }));
    }
    Ok(json!({
        "key": key,
        "requests": turns.len(),
        "classes": classes,
        "turns": turns,
    }))
}

/// `GET /v1/audit/ledger/{key}`: one session's execution ledger by OpenCode
/// session, conversation or episode id. Content-free.
pub(crate) async fn ledger_handler(
    State(state): State<Arc<crate::app_state::AppState>>,
    Path(key): Path<String>,
) -> Response {
    if !id_shaped(&key) {
        return crate::api::api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_ledger_key",
            "the ledger key must be a session, conversation or episode id",
        );
    }
    let audit = state.audit.clone();
    let Some(path) = audit.db_path() else {
        return audit_unavailable();
    };
    let result = tokio::task::spawn_blocking(move || {
        audit.flush();
        ledger(&path, &key)
    })
    .await;
    match result {
        Ok(Ok(body)) if body["requests"] == 0 => crate::api::api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "ledger_not_found",
            "no chat request carries that session, conversation or episode id",
        ),
        Ok(Ok(body)) => Json(body).into_response(),
        _ => query_failed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &FsPath) -> AuditStore {
        AuditStore::open(&AuditConfig::default(), &dir.join("audit.sqlite3")).unwrap()
    }

    #[test]
    fn id_headers_must_be_id_shaped() {
        assert!(id_shaped("oc-routing-weights:rw2.3f9a"));
        assert!(id_shaped("ses_d547204aeffe7uuiK3lPIqjjtW"));
        assert!(!id_shaped(""));
        assert!(!id_shaped("two words"));
        assert!(!id_shaped("a/b"));
        assert!(!id_shaped(&"x".repeat(129)));
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cg-audit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request(request_id: &str, traceparent: Option<&str>) -> Request<Body> {
        let mut builder = Request::post("/v1/chat/completions")
            .header("x-request-id", request_id)
            .header("authorization", "Bearer secret-token")
            .header("x-idempotency-key", "idem-1")
            .header("x-chat-gateway-episode-id", "ep-1:a.b_c")
            .header("x-chat-gateway-task-id", "not an id");
        if let Some(value) = traceparent {
            builder = builder.header("traceparent", value);
        }
        builder.body(Body::empty()).unwrap()
    }

    #[test]
    fn traceparent_parsing_accepts_only_valid_w3c_values() {
        let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        assert_eq!(
            parse_traceparent(valid),
            Some((
                "4bf92f3577b34da6a3ce929d0e0e4736".into(),
                "00f067aa0ba902b7".into()
            ))
        );
        for invalid in [
            "",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-short-00f067aa0ba902b7-01",
        ] {
            assert_eq!(parse_traceparent(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn every_record_is_closed_with_its_response_and_spans() {
        let dir = temp_dir();
        let audit = store(&dir);
        let trace = audit
            .begin(
                &request("req-1", None),
                br#"{"model":"auto","messages":[]}"#,
            )
            .unwrap();
        audit.annotate("req-1", |a| {
            a.outcome = Some("success".into());
            a.provider = Some("chatgpt".into());
        });
        audit.span(
            "req-1",
            "attempt_dispatched",
            Some("chatgpt"),
            Some("a1"),
            json!({"prompt": "SYNTH"}),
        );
        *trace.http_status.lock().unwrap() = Some(200);
        trace.finish(
            "completed",
            br#"{"choices":[{"message":{"content":"ANSWER"}}]}"#,
            44,
            false,
        );
        drop(trace);
        audit.flush();

        let detail = get_request(&dir.join("audit.sqlite3"), "req-1")
            .unwrap()
            .unwrap();
        let request = &detail["request"];
        assert_eq!(request["status"], "completed");
        assert_eq!(request["answered"], true);
        assert_eq!(request["provider"], "chatgpt");
        assert_eq!(request["response_text"], "ANSWER");
        assert_eq!(request["request_body"]["model"], "auto");
        assert_eq!(request["idempotency_key"], "idem-1");
        assert!(request["request_headers"].get("authorization").is_none());
        assert_eq!(
            request["request_headers"]["x-chat-gateway-episode-id"],
            "ep-1:a.b_c"
        );
        assert!(request["request_headers"]
            .get("x-chat-gateway-task-id")
            .is_none());
        assert_eq!(detail["spans"][0]["name"], "attempt_dispatched");
        assert_eq!(detail["spans"][0]["attrs"]["prompt"], "SYNTH");
        assert_eq!(request["terminal"], "completed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn terminal_class_separates_timeouts_from_other_failures() {
        assert_eq!(
            terminal_class("completed", Some(true), Some("success"), None),
            "completed"
        );
        assert_eq!(
            terminal_class(
                "completed",
                Some(false),
                Some("error"),
                Some("tried: chatgpt[timeout@first_stream_event]")
            ),
            "timed_out"
        );
        assert_eq!(
            terminal_class("completed", Some(false), Some("error"), None),
            "failed"
        );
        assert_eq!(
            terminal_class("client_disconnected", Some(false), None, None),
            "client_disconnected"
        );
        assert_eq!(
            terminal_class("abandoned", Some(false), None, None),
            "abandoned"
        );
        assert_eq!(terminal_class("in_flight", None, None, None), "in_flight");
    }

    #[test]
    fn scorecard_scores_answers_and_reports_client_side_endings_apart() {
        let dir = temp_dir();
        let audit = store(&dir);
        let finish =
            |id: &str, kind: &str, outcome: Option<&str>, attempts: usize, status: &'static str| {
                let trace = audit.begin(&request(id, None), b"{}").unwrap();
                audit.annotate(id, |a| {
                    a.request_kind = Some(kind.into());
                    a.outcome = outcome.map(str::to_owned);
                    // Skipped candidates count here too; the scorecard must not.
                    a.attempts = Some(attempts + 1);
                });
                for _ in 0..attempts {
                    audit.span(
                        id,
                        "attempt_dispatched",
                        Some("metaai"),
                        Some("a"),
                        json!({}),
                    );
                }
                trace.finish(status, b"{}", 2, false);
            };
        finish("s1", "primary", Some("success"), 1, "completed");
        finish("s2", "primary", Some("success"), 2, "completed");
        finish("s3", "unspecified", Some("success"), 1, "completed");
        finish("d1", "primary", Some("delivery_unknown"), 1, "completed");
        finish("r1", "primary", Some("refused"), 1, "completed");
        finish("c1", "primary", None, 1, "client_disconnected");
        finish("x1", "compaction", Some("error"), 1, "completed");

        let card = audit.scorecard(now_ms()).unwrap();
        for window in ["last_1h", "last_1d", "last_7d"] {
            let w = &card["windows"][window];
            assert_eq!(
                w["scored"], 4,
                "{window}: refusals, disconnects and compaction are not scored"
            );
            assert_eq!(w["answered_per_100"], 75.0);
            assert_eq!(w["answered_first_attempt_per_100"], 50.0);
            assert_eq!(w["delivery_unknown_per_100"], 25.0);
            assert_eq!(w["classes"]["refused"], 1);
            assert_eq!(w["classes"]["client_disconnected"], 1);
        }
    }

    #[test]
    fn tool_reply_counts_separate_tool_calls_from_other_tool_enabled_answers() {
        let dir = temp_dir();
        let audit = store(&dir);
        let trace = audit.begin(&request("req-t", None), b"{}").unwrap();
        for (provider, outcome) in [
            ("metaai", "calls"),
            ("metaai", "calls"),
            ("metaai", "text"),
            ("gemini", "invalid"),
        ] {
            audit.span(
                "req-t",
                crate::tool_calls::TOOL_REPLY_SPAN,
                Some(provider),
                Some("a"),
                json!({"outcome": outcome, "calls": 0}),
            );
        }
        trace.finish("completed", b"{}", 2, false);
        drop(trace);
        let counts = audit.tool_reply_counts(now_ms());
        assert_eq!(counts["metaai"], (2, 3));
        assert_eq!(counts["gemini"], (0, 1));
        assert_eq!(provider_stats::capability_status(3, 3), "unknown");
        assert_eq!(provider_stats::capability_status(5, 4), "verified");
        assert_eq!(provider_stats::capability_status(5, 3), "degraded");
    }

    #[test]
    fn provider_report_counts_attempts_failures_and_timings() {
        let dir = temp_dir();
        let audit = store(&dir);
        let trace = audit
            .begin(
                &request("req-p", None),
                br#"{"model":"auto","messages":[]}"#,
            )
            .unwrap();
        let span = |name: &str, attrs: Value| {
            audit.span("req-p", name, Some("gemini"), Some("a"), attrs);
        };
        span("attempt_dispatched", json!({"prompt_bytes": 10}));
        span(
            "reducer_finished",
            json!({"observed_terminal": "Done", "elapsed_ms": 900, "first_observed_ms": 300}),
        );
        span("attempt_response", json!({"content_bytes": 5}));
        span("attempt_dispatched", json!({"prompt_bytes": 10}));
        span(
            "reducer_finished",
            json!({"observed_terminal": "Done", "elapsed_ms": 100, "first_observed_ms": 50}),
        );
        span("attempt_response", json!({"content_bytes": 5}));
        span("attempt_dispatched", json!({}));
        span(
            "reducer_finished",
            json!({"observed_terminal": "CompletionDeadline", "elapsed_ms": 120000}),
        );
        span(
            "attempt_failed",
            json!({"stage": "json_completion", "reason": "timeout", "outcome": "ambiguous_delivery"}),
        );
        span(
            "attempt_failed",
            json!({"stage": "candidate_admission", "reason": "provider_busy"}),
        );
        trace.finish("completed", b"{}", 2, false);
        drop(trace);

        let (stats, findings) = audit.provider_report(now_ms()).unwrap();
        // The failed attempt is itself a finding; at most 3 per provider.
        assert!(findings
            .values()
            .all(|list| !list.is_empty() && list.len() <= 3));
        let gemini = &stats["gemini"];
        for window in ["last_10m", "last_1h", "last_1d", "average"] {
            let w = &gemini["windows"][window];
            assert_eq!(w["attempts"], 3, "{window}");
            assert_eq!(w["succeeded"], 2);
            assert_eq!(w["failed"], 1);
            assert_eq!(w["skipped"], 1);
            assert_eq!(w["success_rate"], 0.667);
            assert_eq!(w["failures_by_reason"]["timeout"], 1);
            assert_eq!(w["total_ms"]["samples"], 2);
            assert_eq!(w["total_ms"]["mean"], 500);
            assert_eq!(w["first_output_ms"]["p95"], 300);
        }
        assert!(
            gemini["windows"]["average"]["attempts_per_day"]
                .as_f64()
                .unwrap()
                > 0.0
        );
        assert!(gemini["windows"]["last_1h"].get("days").is_none());
        assert_eq!(gemini["last_failure"]["reason"], "timeout");
        assert_eq!(gemini["last_failure"]["stage"], "json_completion");
        assert!(gemini["last_success_at_ms"].as_i64().is_some());
        // Nothing older than a window is counted in it.
        let (later, _) = audit.provider_report(now_ms() + 2 * 3_600_000).unwrap();
        assert_eq!(later["gemini"]["windows"]["last_1h"]["attempts"], 0);
        assert_eq!(
            later["gemini"]["windows"]["last_1h"]["success_rate"],
            Value::Null
        );
        assert_eq!(later["gemini"]["windows"]["last_1d"]["attempts"], 3);
        assert!(AuditStore::disabled().provider_report(now_ms()).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn provider_windows_count_an_outcome_at_its_attempts_dispatch_time() {
        let dir = temp_dir();
        let audit = store(&dir);
        let trace = audit
            .begin(
                &request("req-edge", None),
                br#"{"model":"auto","messages":[]}"#,
            )
            .unwrap();
        let span = |name: &str, attrs: Value| {
            audit.span("req-edge", name, Some("qwen"), Some("a"), attrs);
        };
        span("attempt_dispatched", json!({}));
        span(
            "reducer_finished",
            json!({"observed_terminal": "Done", "elapsed_ms": 700_000, "first_observed_ms": 650_000}),
        );
        span("attempt_response", json!({"content_bytes": 5}));
        span("attempt_dispatched", json!({}));
        span(
            "attempt_failed",
            json!({"stage": "first_stream_event", "reason": "timeout"}),
        );
        span(
            "attempt_failed",
            json!({"stage": "candidate_admission", "reason": "provider_busy"}),
        );
        trace.finish("completed", b"{}", 2, false);
        drop(trace);
        // The spans must be stored before their times are rewritten below.
        audit.flush();
        // The first attempt was sent 12 minutes ago and answered just now;
        // the second was sent 11 minutes ago and failed just now.
        let now = now_ms();
        let connection = Connection::open(dir.join("audit.sqlite3")).unwrap();
        connection
            .execute(
                "UPDATE spans SET at_ms = ?1 - CASE seq \
                 WHEN (SELECT MIN(seq) FROM spans WHERE name = 'attempt_dispatched') \
                 THEN 720000 ELSE 660000 END \
                 WHERE request_id = 'req-edge' AND name = 'attempt_dispatched'",
                params![now],
            )
            .unwrap();
        drop(connection);

        let (stats, _) = audit.provider_report(now).unwrap();
        let ten = &stats["qwen"]["windows"]["last_10m"];
        assert_eq!(ten["attempts"], 0);
        assert_eq!(ten["succeeded"], 0);
        assert_eq!(ten["failed"], 0);
        assert_eq!(ten["total_ms"]["samples"], 0);
        assert_eq!(
            ten["skipped"], 1,
            "a skip has no dispatch and keeps its own time"
        );
        let hour = &stats["qwen"]["windows"]["last_1h"];
        assert_eq!(hour["attempts"], 2);
        assert_eq!(hour["succeeded"], 1);
        assert_eq!(hour["failed"], 1);
        assert_eq!(hour["total_ms"]["samples"], 1);
        assert_eq!(hour["failures_by_reason"]["timeout"], 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn spans_are_read_back_by_name_and_time() {
        let dir = temp_dir();
        let audit = store(&dir);
        let trace = audit
            .begin(
                &request("req-s", None),
                br#"{"model":"auto","messages":[]}"#,
            )
            .unwrap();
        audit.span(
            "req-s",
            "translation_outcome",
            Some("metaai"),
            None,
            json!({"variant": "v", "success": true}),
        );
        audit.span(
            "req-s",
            "attempt_dispatched",
            Some("metaai"),
            Some("a1"),
            json!({}),
        );
        trace.finish("completed", b"{}", 2, false);
        drop(trace);
        let rows = audit.spans_named("translation_outcome", 0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0.as_deref(), Some("metaai"));
        assert_eq!(rows[0].1["variant"], "v");
        assert!(audit
            .spans_named("translation_outcome", now_ms() + 60_000)
            .is_empty());
        assert!(AuditStore::disabled()
            .spans_named("translation_outcome", 0)
            .is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn response_reference_and_id_prefix_find_the_request() {
        let dir = temp_dir();
        let audit = store(&dir);
        let id = "53889bc0-59bd-45f0-9951-bfb3f3782256";
        drop(audit.begin(&request(id, None), b"{}").unwrap());
        audit.flush();
        let path = dir.join("audit.sqlite3");
        for key in ["chatgpt-s6761c3a2-r53889bc0", "53889bc0", "53889bc0-59bd"] {
            let detail = get_request(&path, key).unwrap().unwrap();
            assert_eq!(detail["request"]["request_id"], id, "{key}");
        }
        for key in ["chatgpt-s6761c3a2-rdeadbeef", "5388", "%"] {
            assert!(get_request(&path, key).unwrap().is_none(), "{key}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dropped_handler_and_dropped_stream_are_recorded_as_disconnects() {
        let dir = temp_dir();
        let audit = store(&dir);
        // Handler future dropped before any response existed.
        drop(audit.begin(&request("req-early", None), b"{}").unwrap());
        // Stream dropped mid-body: the partial SSE is kept.
        let trace = audit.begin(&request("req-mid", None), b"{}").unwrap();
        *trace.http_status.lock().unwrap() = Some(200);
        let stream = AuditedStream {
            inner: Body::empty().into_data_stream(),
            trace: Some(trace),
            captured: b"data: {\"choices\":[{\"delta\":{\"content\":\"PART\"}}]}\n\n".to_vec(),
            total: 48,
        };
        drop(stream);
        audit.flush();
        let path = dir.join("audit.sqlite3");
        let early = get_request(&path, "req-early").unwrap().unwrap();
        assert_eq!(early["request"]["status"], "client_disconnected");
        assert_eq!(early["request"]["terminal"], "client_disconnected");
        assert_eq!(early["request"]["answered"], false);
        let mid = get_request(&path, "req-mid").unwrap().unwrap();
        assert_eq!(mid["request"]["status"], "client_disconnected");
        assert_eq!(mid["request"]["response_text"], "PART");
        let list = list_requests(
            &path,
            &ListQuery {
                unanswered: Some("1".into()),
                ..ListQuery::default()
            },
        )
        .unwrap();
        assert_eq!(list["summary"]["unanswered"], 2);
        assert_eq!(list["requests"].as_array().unwrap().len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn request_list_offset_pages_are_deterministic() {
        let dir = temp_dir();
        let audit = store(&dir);
        for id in ["req-001", "req-002", "req-003"] {
            let trace = audit.begin(&request(id, None), b"{}").unwrap();
            *trace.http_status.lock().unwrap() = Some(200);
            trace.finish("completed", b"{}", 2, false);
            drop(trace);
        }
        audit.flush();
        let page = list_requests(
            &dir.join("audit.sqlite3"),
            &ListQuery {
                limit: Some(2),
                offset: Some(1),
                ..ListQuery::default()
            },
        )
        .unwrap();
        let ids = page["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["request_id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["req-002", "req-001"]);
        assert_eq!(page["summary"]["total"], 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stream_errors_and_failed_outcomes_are_unanswered() {
        let dir = temp_dir();
        let audit = store(&dir);
        let trace = audit.begin(&request("req-sse", None), b"{}").unwrap();
        audit.annotate("req-sse", |a| a.outcome = Some("error".into()));
        *trace.http_status.lock().unwrap() = Some(200);
        trace.finish(
            "completed",
            b"data: {\"error\":{\"code\":\"stream_failed\"}}\n\ndata: [DONE]\n\n",
            60,
            false,
        );
        drop(trace);
        audit.flush();
        let detail = get_request(&dir.join("audit.sqlite3"), "req-sse")
            .unwrap()
            .unwrap();
        assert_eq!(detail["request"]["answered"], false);
        assert_eq!(
            detail["request"]["response_errors"][0]["code"],
            "stream_failed"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_second_version_leaves_the_serving_versions_records_open() {
        let dir = temp_dir();
        let path = dir.join("audit.sqlite3");
        let status = |id: &str| {
            get_request(&path, id).unwrap().unwrap()["request"]["status"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let old = store(&dir);
        let running = old.begin(&request("req-live", None), b"{}").unwrap();
        old.flush();
        let new = store(&dir);
        let own = new.begin(&request("req-new", None), b"{}").unwrap();
        new.flush();
        assert_eq!(status("req-live"), "in_flight");
        running.finish("completed", b"{}", 2, false);
        drop(running);
        // This one is still open when the old version dies.
        let lost = old.begin(&request("req-lost", None), b"{}").unwrap();
        old.flush();
        std::mem::forget(lost);
        old.shared.as_ref().unwrap().presence.lock().unwrap().lock = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while status("req-lost") == "in_flight" && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(status("req-lost"), "abandoned");
        assert_eq!(status("req-live"), "completed");
        assert_eq!(status("req-new"), "in_flight");
        drop(own);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn client_trace_groups_retries_and_restart_abandons_open_records() {
        let dir = temp_dir();
        let path = dir.join("audit.sqlite3");
        let parent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        {
            let audit = store(&dir);
            let first = audit.begin(&request("req-a", Some(parent)), b"{}").unwrap();
            *first.http_status.lock().unwrap() = Some(503);
            first.finish("completed", b"{}", 2, false);
            drop(first);
            let open = audit.begin(&request("req-b", Some(parent)), b"{}").unwrap();
            audit.flush();
            // Simulate a crash: the record never closes in this process.
            std::mem::forget(open);
            // The kernel drops a dead process's file locks.
            let shared = audit.shared.as_ref().unwrap();
            shared.presence.lock().unwrap().lock = None;
        }
        let reopened = store(&dir);
        reopened.flush();
        let detail = get_request(&path, "req-b").unwrap().unwrap();
        assert_eq!(detail["request"]["status"], "abandoned");
        assert_eq!(
            detail["request"]["trace_id"],
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        assert_eq!(detail["related"][0]["request_id"], "req-a");
        let by_trace = get_request(&path, "4bf92f3577b34da6a3ce929d0e0e4736").unwrap();
        assert!(by_trace.is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn byte_ring_evicts_oldest_finished_records_and_keeps_open_ones() {
        let dir = temp_dir();
        let path = dir.join("audit.sqlite3");
        let config = AuditConfig {
            max_bytes: 16 * 1024,
            ..AuditConfig::default()
        };
        let audit = AuditStore::open(&config, &path).unwrap();
        // The oldest record is still open: it must survive eviction.
        let open = audit.begin(&request("req-open", None), b"{}").unwrap();
        let body = vec![b'x'; 3000];
        for index in 0..12 {
            let trace = audit
                .begin(&request(&format!("req-{index:02}"), None), &body)
                .unwrap();
            trace.span(
                "attempt_response",
                Some("chatgpt"),
                None,
                json!({"content": "y".repeat(500)}),
            );
            *trace.http_status.lock().unwrap() = Some(200);
            trace.finish("completed", &body, body.len(), false);
            // Flush twice: the writer sweeps after acknowledging a batch.
            audit.flush();
            audit.flush();
        }
        let connection = read_connection(&path).unwrap();
        let ids: Vec<String> = connection
            .prepare("SELECT request_id FROM requests ORDER BY started_at_ms, request_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(ids.contains(&"req-open".to_owned()), "{ids:?}");
        assert!(ids.contains(&"req-11".to_owned()), "{ids:?}");
        assert!(!ids.contains(&"req-00".to_owned()), "{ids:?}");
        let stored = stored_bytes(&connection).unwrap();
        assert!(stored <= 16 * 1024, "stored {stored}");
        let orphan_spans: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM spans WHERE request_id NOT IN (SELECT request_id FROM requests)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphan_spans, 0);
        let metrics = audit.render_metrics();
        let evicted: u64 = metrics
            .lines()
            .find_map(|line| {
                line.strip_prefix("gateway_audit_records_evicted_total{reason=\"bytes\"} ")
            })
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            evicted > 0 && evicted as usize + ids.len() == 13,
            "{metrics}"
        );
        assert!(
            metrics.contains(&format!("gateway_audit_stored_bytes {stored}")),
            "{metrics}"
        );
        drop(open);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn databases_without_record_sizes_are_sized_on_open() {
        let dir = temp_dir();
        let path = dir.join("audit.sqlite3");
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(&SCHEMA.replace(",\n    record_bytes INTEGER", ""))
                .unwrap();
            connection
                .execute(
                    "INSERT INTO requests (request_id, trace_id, started_at_ms, method, path, \
                     status, request_body, response_body) \
                     VALUES ('old', 't', ?3, 'POST', '/v1/x', 'completed', ?1, ?2)",
                    params![vec![0u8; 100], vec![0u8; 50], now_ms()],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO spans (request_id, seq, at_ms, offset_ms, name, attrs) \
                     VALUES ('old', 0, 1, 0, 's', '0123456789')",
                    [],
                )
                .unwrap();
        }
        let audit = store(&dir);
        audit.flush();
        let connection = read_connection(&path).unwrap();
        let bytes: i64 = connection
            .query_row(
                "SELECT record_bytes FROM requests WHERE request_id = 'old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            bytes,
            REQUEST_ROW_OVERHEAD + 100 + 50 + SPAN_ROW_OVERHEAD + 10
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn max_bytes_must_be_zero_or_hold_several_bodies() {
        let config = |max_bytes| AuditConfig {
            max_bytes,
            ..AuditConfig::default()
        };
        assert!(config(0).validate().is_ok());
        assert!(config(MIN_MAX_BYTES).validate().is_ok());
        assert!(config(MIN_MAX_BYTES - 1).validate().is_err());
    }

    fn closed(
        audit: &AuditStore,
        id: &str,
        status: u16,
        outcome: &str,
        failures: &[(&str, &str, &str)],
        body: &[u8],
    ) {
        let trace = audit.begin(&request(id, None), b"{}").unwrap();
        audit.annotate(id, |a| a.outcome = Some(outcome.into()));
        for (provider, stage, reason) in failures {
            audit.span(
                id,
                "attempt_failed",
                Some(provider),
                None,
                json!({"stage": stage, "reason": reason}),
            );
        }
        *trace.http_status.lock().unwrap() = Some(status);
        trace.finish("completed", body, body.len(), false);
    }

    fn findings_of(path: &FsPath) -> Vec<Value> {
        let connection = read_connection(path).unwrap();
        findings::list(&connection, &FindingsQuery::default()).unwrap()["findings"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn failures_are_classified_into_content_free_findings() {
        let dir = temp_dir();
        let path = dir.join("audit.sqlite3");
        let audit = store(&dir);
        let refused = ("metaai", "first_stream_event", "provider_refused");
        let failed = ("chatgpt", "json_completion", "provider_failure");
        // Unanswered after two providers failed; a duplicate failure counts once.
        closed(
            &audit,
            "req-a",
            502,
            "error",
            &[refused, failed, failed],
            br#"{"error":{"code":"provider_unavailable","message":"SECRET provider text"}}"#,
        );
        // Answered after failover: the hidden attempt failure is still a finding.
        closed(
            &audit,
            "req-b",
            200,
            "success",
            &[refused],
            br#"{"choices":[]}"#,
        );
        // Clean request: no finding.
        closed(&audit, "req-c", 200, "success", &[], br#"{"choices":[]}"#);
        // A reason outside the fixed vocabulary is never stored verbatim.
        closed(
            &audit,
            "req-d",
            502,
            "error",
            &[("chatgpt", "json_completion", "SECRET user words")],
            br#"{"error":{"code":"provider_unavailable"}}"#,
        );
        audit.flush();

        let findings = findings_of(&path);
        let find = |kind: &str, field: &str, value: &str| {
            findings
                .iter()
                .find(|f| f["kind"] == kind && f["signature"][field] == value)
                .cloned()
        };
        let refusals = find("attempt", "reason", "provider_refused").unwrap();
        assert_eq!(refusals["occurrences"], 2);
        assert_eq!(refusals["signature"]["provider"], "metaai");
        assert_eq!(refusals["sample_request_ids"], json!(["req-b", "req-a"]));
        assert_eq!(
            find("attempt", "reason", "provider_failure").unwrap()["occurrences"],
            1
        );
        assert_eq!(
            find("attempt", "reason", "other").unwrap()["occurrences"],
            1
        );
        let unanswered = find("request", "error_code", "provider_unavailable").unwrap();
        assert_eq!(unanswered["occurrences"], 2);
        assert_eq!(unanswered["signature"]["http_status"], 502);
        assert_eq!(unanswered["signature"]["outcome"], "error");
        assert_eq!(unanswered["signature"]["path"], "/v1/chat/completions");
        assert_eq!(findings.len(), 4, "{findings:#?}");
        let all = serde_json::to_string(&findings).unwrap();
        assert!(!all.contains("SECRET"), "{all}");
        let metrics = audit.render_metrics();
        assert!(
            metrics.contains("gateway_audit_findings_total{kind=\"request\"} 2"),
            "{metrics}"
        );
        assert!(
            metrics.contains("gateway_audit_findings_total{kind=\"attempt\"} 4"),
            "{metrics}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn telemetry_findings_are_sanitized_and_counted_per_window() {
        let dir = temp_dir();
        let path = dir.join("audit.sqlite3");
        let audit = store(&dir);
        for value in [3, 5] {
            audit.raise_finding(
                json!({"detector": "provider_timeouts", "provider": "chatgpt"}),
                json!({"window_s": 300, "value": value, "note": "SECRET text"}),
            );
        }
        audit.raise_finding(
            json!({"detector": "SECRET Free Text", "provider": "metaai"}),
            json!({"value": 1}),
        );
        audit.flush();
        let findings = findings_of(&path);
        let timeouts = findings
            .iter()
            .find(|f| f["signature"]["detector"] == "provider_timeouts")
            .unwrap();
        assert_eq!(timeouts["kind"], "telemetry");
        assert_eq!(timeouts["occurrences"], 2);
        assert_eq!(timeouts["detail"], json!({"window_s": 300, "value": 5}));
        assert_eq!(timeouts["sample_request_ids"], json!([]));
        assert!(findings
            .iter()
            .any(|f| f["signature"] == json!({"detector": "other", "provider": "metaai"})));
        assert!(!serde_json::to_string(&findings).unwrap().contains("SECRET"));
        assert!(audit
            .render_metrics()
            .contains("gateway_audit_findings_total{kind=\"telemetry\"} 3"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn findings_tables_without_detail_are_migrated() {
        let dir = temp_dir();
        let path = dir.join("audit.sqlite3");
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(SCHEMA).unwrap();
            connection
                .execute_batch(&findings::SCHEMA.replace(",\n    detail TEXT", ""))
                .unwrap();
        }
        let audit = store(&dir);
        audit.raise_finding(
            json!({"detector": "browser_worker_restarts"}),
            json!({"value": 1}),
        );
        audit.flush();
        assert_eq!(findings_of(&path)[0]["detail"], json!({"value": 1}));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn finding_bundles_carry_private_evidence_and_name_evicted_samples() {
        let dir = temp_dir();
        let path = dir.join("audit.sqlite3");
        let audit = store(&dir);
        let failure = ("chatgpt", "json_completion", "provider_failure");
        for id in ["req-gone", "req-kept"] {
            if let Some(trace) = audit.begin(&request(id, None), b"{}") {
                audit.span(
                    id,
                    "attempt_dispatched",
                    Some("chatgpt"),
                    None,
                    json!({"prompt": format!("SYNTHETIC prompt {id} {}", "p".repeat(40_000))}),
                );
                audit.span(
                    id,
                    "attempt_failed",
                    Some(failure.0),
                    None,
                    json!({"stage": failure.1, "reason": failure.2}),
                );
                *trace.http_status.lock().unwrap() = Some(502);
                trace.finish(
                    "completed",
                    br#"{"error":{"code":"provider_unavailable"}}"#,
                    40,
                    false,
                );
            }
        }
        audit.flush();
        // The ring evicted one sample; the finding still points at it.
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "DELETE FROM spans WHERE request_id = 'req-gone'; \
                     DELETE FROM requests WHERE request_id = 'req-gone';",
                )
                .unwrap();
        }
        let fingerprint = findings_of(&path)
            .into_iter()
            .find(|f| f["kind"] == "attempt")
            .unwrap()["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();
        let bundle = finding_bundle(&path, &fingerprint).unwrap().unwrap();
        assert_eq!(bundle["finding"]["occurrences"], 2);
        assert_eq!(bundle["evicted_sample_ids"], json!(["req-gone"]));
        let samples = bundle["samples"].as_array().unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0]["request"]["request_id"], "req-kept");
        let prompt = samples[0]["spans"][0]["attrs"]["prompt"].as_str().unwrap();
        assert!(prompt.starts_with("SYNTHETIC prompt req-kept"));
        assert!(
            prompt.ends_with("…[truncated]") && prompt.len() < 17_000,
            "{}",
            prompt.len()
        );
        assert_eq!(samples[0]["raw_capture"], json!({}));
        assert!(finding_bundle(&path, "0000000000000000").unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn records_written_before_findings_are_classified_once() {
        let dir = temp_dir();
        let path = dir.join("audit.sqlite3");
        {
            let audit = store(&dir);
            closed(
                &audit,
                "req-old",
                429,
                "error",
                &[("chatgpt", "candidate_admission", "candidate_skipped")],
                br#"{"error":{"code":"provider_unavailable"}}"#,
            );
            audit.flush();
        }
        // Simulate a database from before the findings engine.
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch("DELETE FROM findings; PRAGMA user_version = 0;")
                .unwrap();
        }
        let reopened = store(&dir);
        reopened.flush();
        let findings = findings_of(&path);
        assert_eq!(findings.len(), 2, "{findings:#?}");
        assert!(findings.iter().all(|f| f["occurrences"] == 1));
        drop(reopened);
        // A second open does not count the same records again.
        let again = store(&dir);
        again.flush();
        assert!(findings_of(&path).iter().all(|f| f["occurrences"] == 1));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_only_mode_stores_no_content() {
        let dir = temp_dir();
        let config = AuditConfig {
            capture_content: false,
            ..AuditConfig::default()
        };
        let audit = AuditStore::open(&config, &dir.join("audit.sqlite3")).unwrap();
        let trace = audit
            .begin(&request("req-m", None), b"{\"secret\":1}")
            .unwrap();
        assert_eq!(audit.content("prompt"), None);
        *trace.http_status.lock().unwrap() = Some(200);
        trace.finish("completed", b"{\"x\":1}", 7, false);
        drop(trace);
        audit.flush();
        let detail = get_request(&dir.join("audit.sqlite3"), "req-m")
            .unwrap()
            .unwrap();
        assert_eq!(detail["request"]["request_body"], Value::Null);
        assert_eq!(detail["request"]["response_body"], Value::Null);
        assert_eq!(detail["request"]["request_bytes"], 12);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn database_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir();
        let _audit = store(&dir);
        let mode = std::fs::metadata(dir.join("audit.sqlite3"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn audited_paths_exclude_credentials_noise_and_itself() {
        assert!(audited_path("/v1/chat/completions"));
        assert!(audited_path("/v1/models"));
        assert!(!audited_path("/v1/audit/requests"));
        assert!(!audited_path("/login/api/chatgpt/start"));
        assert!(!audited_path("/relay/v1/status"));
        assert!(!audited_path("/health"));
    }

    #[test]
    fn a_ledger_lists_one_sessions_requests_in_order_with_content_free_events() {
        let dir = temp_dir();
        let audit = store(&dir);
        for (id, outcome) in [("led-1", "success"), ("led-2", "delivery_unknown")] {
            let trace = audit.begin(&request(id, None), b"{}").unwrap();
            audit.annotate(id, |a| {
                a.request_kind = Some("primary".into());
                a.outcome = Some(outcome.into());
                a.attempts = Some(1);
            });
            audit.span(
                id,
                "attempt_dispatched",
                Some("metaai"),
                Some("a"),
                json!({"prompt_bytes": 10, "prompt": "secret text"}),
            );
            audit.span(
                id,
                "prompt_fitted",
                Some("metaai"),
                None,
                json!({"omitted_messages": 2, "omitted_ranges": [[2, 3]]}),
            );
            audit.span(id, "unrelated_span", Some("metaai"), None, json!({"x": 1}));
            trace.finish("completed", b"{}", 2, false);
            drop(trace);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let other = Request::post("/v1/chat/completions")
            .header("x-request-id", "led-other")
            .header("x-chat-gateway-episode-id", "another-episode")
            .body(Body::empty())
            .unwrap();
        audit
            .begin(&other, b"{}")
            .unwrap()
            .finish("completed", b"{}", 2, false);
        audit.flush();

        let body = ledger(&dir.join("audit.sqlite3"), "ep-1:a.b_c").unwrap();
        assert_eq!(body["requests"], 2);
        assert_eq!(body["classes"]["answered"], 1);
        assert_eq!(body["classes"]["delivery_unknown"], 1);
        let turns = body["turns"].as_array().unwrap();
        assert_eq!(turns[0]["request_id"], "led-1");
        assert_eq!(turns[1]["class"], "delivery_unknown");
        let events = turns[0]["events"].as_array().unwrap();
        assert_eq!(events.len(), 2, "only ledger spans: {events:?}");
        assert_eq!(events[0]["attrs"]["prompt_bytes"], 10);
        assert!(
            events[0]["attrs"].get("prompt").is_none(),
            "unlisted keys never copied"
        );
        assert_eq!(events[1]["attrs"]["omitted_ranges"], json!([[2, 3]]));
        assert!(!body.to_string().contains("secret text"));
    }
}
