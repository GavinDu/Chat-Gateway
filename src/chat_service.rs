//! Request execution seam between the HTTP handler and provider backends.
//!
//! The service owns backend dispatch and common event-stream consumption so
//! streaming and non-streaming handlers share the same provider event contract.
use crate::chat_backend::{
    BackendRequest, ChatBackend, ChatEvent, GatewayError, ObservedChatStream,
    RemoteThreadObservation,
};
#[cfg(test)]
use crate::context::{ContextBuilder, ContextPlan};
use crate::{
    api::api_error,
    app_state::{AppState, AuthKeyContext},
    budget_personal_memory_items,
    context::{self, ThreadSyncState},
    conversation_context_read_error, is_reopenable_provider_thread_url,
    memory::{ChatMessage, ProviderThread, VersionedLongTermMemoryItem},
    memory_egress, persist_completed_turn, providers,
    read_conversation_context_with_transcript_for_owner, transcript_marker,
};
use anyhow::Result;
use axum::{extract::Extension, http::StatusCode, response::Response};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// Transport-consumer observation only: this is not a browser cleanup acknowledgement
/// or a durable transcript commit. Never retain provider text in the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObservedTerminal {
    Pending,
    Done,
    Error(crate::chat_backend::GatewayErrorKind),
    ChannelClosed,
    FirstOutputTimeout,
    CompletionDeadline,
}

#[derive(Debug, Clone, Copy)]
enum AttemptPhase {
    BackendAdmission,
    FirstStreamEvent,
    ResponseConsumption,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AttemptTransport {
    Json,
    Sse,
}

#[derive(Clone, Copy)]
pub(crate) enum AttemptHealthScope {
    Legacy,
    Worker(Option<crate::provider_state::ExecutionEpoch>),
}

impl AttemptHealthScope {
    pub(crate) fn publish(
        self,
        registry: &crate::provider_state::ProviderSessionRegistry,
        provider: &str,
        result: Result<(), &GatewayError>,
    ) {
        match self {
            Self::Legacy => match result {
                Ok(()) => registry.record_success(provider),
                Err(error) => registry.record_gateway_error(provider, error),
            },
            Self::Worker(Some(epoch)) => {
                if !registry.record_health_if_current(provider, epoch, result) {
                    tracing::debug!(provider, "stale execution health publication ignored");
                }
            }
            Self::Worker(None) => {
                tracing::debug!(provider, "health publication lacks execution receipt");
            }
        }
    }

    /// Post-admission variant of [`Self::publish`]: the attempt was
    /// dispatched to the provider, so a failure escalates the degraded
    /// cooldown instead of merely re-arming the base one. Epoch gating is
    /// identical: stale receipts are dropped, never recorded.
    pub(crate) fn publish_post_admission(
        self,
        registry: &crate::provider_state::ProviderSessionRegistry,
        provider: &str,
        result: Result<(), &GatewayError>,
    ) {
        match self {
            Self::Legacy => match result {
                Ok(()) => registry.record_success(provider),
                Err(error) => registry.record_post_admission_failure(provider, error),
            },
            Self::Worker(Some(epoch)) => {
                if !registry.record_post_admission_health_if_current(provider, epoch, result) {
                    tracing::debug!(provider, "stale execution health publication ignored");
                }
            }
            Self::Worker(None) => {
                tracing::debug!(provider, "health publication lacks execution receipt");
            }
        }
    }
}

pub(crate) struct AttemptDiagnostics {
    requires_execution_receipt: bool,
    transport: AttemptTransport,
    phase: AttemptPhase,
    attempt_id: uuid::Uuid,
    diagnostic_epoch: Option<uuid::Uuid>,
    worker_receipts: Option<mpsc::Receiver<crate::chat_backend::WorkerReceipt>>,
    worker_receipt: Option<crate::chat_backend::WorkerReceipt>,
    request_id: String,
    idempotency_key: Option<String>,
    provider: String,
    started: Instant,
    content_events: usize,
    content_bytes: usize,
    first_observed_ms: Option<u64>,
    last_observed_ms: Option<u64>,
    terminal: ObservedTerminal,
    reducer_finished: bool,
    pre_consumer_failure: bool,
    /// Request-chain audit span sink (#1935); never keeps a record open.
    audit: crate::audit::SpanSink,
    /// Provider error text of this attempt, for the owner-private audit only.
    last_error: Option<String>,
}

impl AttemptDiagnostics {
    pub(crate) fn new(
        request_id: String,
        provider: String,
        started: Instant,
        transport: AttemptTransport,
    ) -> Self {
        Self {
            requires_execution_receipt: false,
            transport,
            phase: AttemptPhase::BackendAdmission,
            attempt_id: uuid::Uuid::new_v4(),
            diagnostic_epoch: None,
            worker_receipts: None,
            worker_receipt: None,
            request_id,
            idempotency_key: None,
            provider,
            started,
            content_events: 0,
            content_bytes: 0,
            first_observed_ms: None,
            last_observed_ms: None,
            terminal: ObservedTerminal::Pending,
            reducer_finished: false,
            pre_consumer_failure: false,
            audit: crate::audit::SpanSink::default(),
            last_error: None,
        }
    }

    pub(crate) fn attempt_id(&self) -> uuid::Uuid {
        self.attempt_id
    }

    /// Record every consumer boundary of this attempt as an audit span.
    pub(crate) fn with_audit(mut self, audit: crate::audit::SpanSink) -> Self {
        self.audit = audit;
        self
    }

    /// Owner-private audit of the prompt actually dispatched to the provider
    /// (after context building), so a failed turn can be reconstructed.
    pub(crate) fn audit_dispatch(&self, prompt: &str, attrs: serde_json::Value) {
        let mut attrs = attrs;
        attrs["prompt_bytes"] = serde_json::json!(prompt.len());
        if let Some(text) = self.audit.content(prompt) {
            attrs["prompt"] = serde_json::Value::String(text);
        }
        self.audit.span(
            "attempt_dispatched",
            Some(&self.provider),
            Some(&self.attempt_id.to_string()),
            attrs,
        );
    }

    /// Owner-private audit of output a failed attempt produced before the
    /// failure; it is never committed or sent to the client.
    pub(crate) fn audit_partial_output(&self, content: &str) {
        if content.is_empty() {
            return;
        }
        let mut attrs = serde_json::json!({ "content_bytes": content.len() });
        if let Some(text) = self.audit.content(content) {
            attrs["content"] = serde_json::Value::String(text);
        }
        self.audit.span(
            "attempt_partial_output",
            Some(&self.provider),
            Some(&self.attempt_id.to_string()),
            attrs,
        );
    }

    /// Owner-private audit of the provider's own output for an attempt that
    /// completed (#1967): the text as the provider produced it, before the
    /// gateway renders it for the client (tool-call parsing, response
    /// reference). `followed_up` marks text joined across follow-up turns.
    pub(crate) fn audit_response(&self, content: &str, followed_up: bool) {
        let mut attrs = serde_json::json!({
            "content_bytes": content.len(),
            "followed_up": followed_up,
        });
        if let Some(text) = self.audit.content(content) {
            attrs["content"] = serde_json::Value::String(text);
        }
        self.audit.span(
            "attempt_response",
            Some(&self.provider),
            Some(&self.attempt_id.to_string()),
            attrs,
        );
    }

    /// Content-free outcome of a tool-enabled answer (#1980): whether it
    /// called tools, how many, and why a tool block was not accepted.
    pub(crate) fn audit_tool_reply(
        &self,
        offered: usize,
        outcome: &'static str,
        calls: &[&str],
        reason: Option<&'static str>,
        repaired: bool,
    ) {
        let mut names: Vec<&str> = calls.to_vec();
        names.sort_unstable();
        names.dedup();
        self.audit.span(
            crate::tool_calls::TOOL_REPLY_SPAN,
            Some(&self.provider),
            Some(&self.attempt_id.to_string()),
            serde_json::json!({
                "tools_offered": offered,
                "outcome": outcome,
                "calls": calls.len(),
                // Names of the client's own tools that were called (#2129),
                // never arguments.
                "names": names,
                "reason": reason,
                "repaired": repaired.then_some("trailing_brackets"),
            }),
        );
    }

    fn note_error(&mut self, error: &GatewayError) {
        self.last_error = self.audit.content(&error.message);
    }

    /// Epoch sampled at HTTP request entry, not attested execution generation.
    pub(crate) fn with_diagnostic_epoch(mut self, epoch: Option<uuid::Uuid>) -> Self {
        self.diagnostic_epoch = epoch;
        self
    }

    pub(crate) fn with_execution_receipt_required(mut self, required: bool) -> Self {
        self.requires_execution_receipt = required;
        self
    }

    /// Client idempotency key for cross-retry grouping. Already validated at
    /// the HTTP boundary; `None` means the client sent none.
    pub(crate) fn with_idempotency_key(mut self, key: Option<String>) -> Self {
        self.idempotency_key = key;
        self
    }

    pub(crate) fn health_scope(&mut self) -> AttemptHealthScope {
        if !self.requires_execution_receipt {
            return AttemptHealthScope::Legacy;
        }
        self.drain_worker_receipts();
        AttemptHealthScope::Worker(self.worker_receipt.and_then(|receipt| {
            (receipt.stage == crate::chat_backend::WorkerReceiptStage::ExecutionAdmitted)
                .then_some(receipt.execution_epoch)
                .flatten()
        }))
    }

    pub(crate) fn correlation(&self) -> Option<crate::chat_backend::AttemptCorrelation> {
        crate::chat_backend::AttemptCorrelation::new(&self.request_id, self.attempt_id)
    }

    pub(crate) fn attach_worker_receipts(
        &mut self,
        receipts: Option<mpsc::Receiver<crate::chat_backend::WorkerReceipt>>,
    ) {
        self.worker_receipts = receipts;
    }

    fn accept_worker_receipt(&mut self, receipt: crate::chat_backend::WorkerReceipt) {
        use crate::chat_backend::WorkerReceiptStage;
        if self.correlation() != Some(receipt.correlation)
            || self.provider != receipt.provider
            || receipt.worker_id.is_nil()
        {
            return;
        }
        let valid = match self.worker_receipt {
            None => {
                receipt.stage == WorkerReceiptStage::CommandReceived
                    && receipt.execution_epoch.is_none()
            }
            Some(previous) => {
                previous.worker_id == receipt.worker_id
                    && previous.stage == WorkerReceiptStage::CommandReceived
                    && receipt.stage == WorkerReceiptStage::ExecutionAdmitted
            }
        };
        if valid {
            self.worker_receipt = Some(receipt);
        }
    }

    fn drain_worker_receipts(&mut self) {
        // The sideband has at most two messages per attempt. Never wait for
        // a worker observation or consume provider events to obtain one.
        for _ in 0..2 {
            let receipt = self
                .worker_receipts
                .as_mut()
                .and_then(|rx| rx.try_recv().ok());
            let Some(receipt) = receipt else { break };
            self.accept_worker_receipt(receipt);
        }
    }

    pub(crate) fn backend_admitted(&mut self) {
        self.record("backend_admitted");
        self.phase = match self.transport {
            AttemptTransport::Json => AttemptPhase::ResponseConsumption,
            AttemptTransport::Sse => AttemptPhase::FirstStreamEvent,
        };
    }

    pub(crate) fn backend_admission_failed(&mut self, error: &GatewayError) {
        self.note_error(error);
        self.terminal = ObservedTerminal::Error(error.kind);
        self.pre_consumer_failure = true;
        self.record("backend_admission_failed");
    }

    pub(crate) fn observe_first_event(&mut self, first: &FirstEvent) {
        match first {
            FirstEvent::Chunk(chunk) => {
                self.observe_chunk(chunk);
                self.phase = AttemptPhase::ResponseConsumption;
                return;
            }
            FirstEvent::EmptyCompletion => self.terminal = ObservedTerminal::Done,
            FirstEvent::Error(error) => {
                self.note_error(error);
                self.terminal = ObservedTerminal::Error(error.kind)
            }
            FirstEvent::Closed => self.terminal = ObservedTerminal::ChannelClosed,
            FirstEvent::Timeout => self.terminal = ObservedTerminal::FirstOutputTimeout,
        }
        self.pre_consumer_failure = true;
        self.record("first_stream_event_failed");
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    pub(crate) fn observe_chunk(&mut self, chunk: &ChatEvent) {
        if !chunk.content.is_empty() {
            let elapsed = self.elapsed_ms();
            self.first_observed_ms.get_or_insert(elapsed);
            self.last_observed_ms = Some(elapsed);
            self.content_events = self.content_events.saturating_add(1);
            self.content_bytes = self.content_bytes.saturating_add(chunk.content.len());
        }
        if chunk.done {
            self.terminal = ObservedTerminal::Done;
        }
    }

    pub(crate) fn observe(&mut self, event: &Result<ChatEvent, GatewayError>) {
        match event {
            Ok(chunk) => self.observe_chunk(chunk),
            Err(error) => {
                self.note_error(error);
                self.terminal = ObservedTerminal::Error(error.kind)
            }
        }
    }

    pub(crate) fn reducer_finished(&mut self) {
        if self.terminal == ObservedTerminal::Pending {
            self.terminal = ObservedTerminal::ChannelClosed;
        }
        self.reducer_finished = true;
        self.record("reducer_finished");
    }

    fn record(&mut self, boundary: &'static str) {
        self.drain_worker_receipts();
        tracing::info!(
            request_id = %self.request_id,
            idempotency_key = ?self.idempotency_key,
            attempt_id = %self.attempt_id,
            diagnostic_epoch = ?self.diagnostic_epoch,
            worker_receipt = ?self.worker_receipt,
            transport = ?self.transport,
            phase = ?self.phase,
            provider = %self.provider,
            boundary,
            observed_terminal = ?self.terminal,
            content_events = self.content_events,
            content_bytes = self.content_bytes,
            first_observed_ms = ?self.first_observed_ms,
            last_observed_ms = ?self.last_observed_ms,
            observed_elapsed_ms = self.elapsed_ms(),
            "provider response consumer observation"
        );
        self.audit.span(
            boundary,
            Some(&self.provider),
            Some(&self.attempt_id.to_string()),
            serde_json::json!({
                "phase": format!("{:?}", self.phase),
                "transport": format!("{:?}", self.transport),
                "observed_terminal": format!("{:?}", self.terminal),
                "worker_receipt": self.worker_receipt.map(|receipt| format!("{receipt:?}")),
                "content_events": self.content_events,
                "content_bytes": self.content_bytes,
                "first_observed_ms": self.first_observed_ms,
                "last_observed_ms": self.last_observed_ms,
                "elapsed_ms": self.elapsed_ms(),
                "provider_error": self.last_error,
            }),
        );
    }
}

impl Drop for AttemptDiagnostics {
    fn drop(&mut self) {
        if !self.reducer_finished && !self.pre_consumer_failure {
            // This also covers a response dropped before its first poll.
            // Do not infer why it was dropped or that the worker has stopped.
            self.record("consumer_dropped_before_reducer_finish");
        }
    }
}

#[cfg(test)]
mod attempt_diagnostics_tests {
    use super::*;

    fn diagnostics() -> AttemptDiagnostics {
        AttemptDiagnostics::new(
            "request-test".into(),
            "chatgpt".into(),
            Instant::now(),
            AttemptTransport::Sse,
        )
    }

    fn chunk(content: &str, done: bool) -> ChatEvent {
        ChatEvent {
            content: content.into(),
            done,
            provider_tool_calls: 0,
        }
    }

    #[test]
    fn worker_receipt_sideband_is_attempt_scoped_and_monotonic() {
        use crate::chat_backend::{WorkerReceipt, WorkerReceiptStage};

        let request_id = uuid::Uuid::new_v4().to_string();
        let make = || {
            AttemptDiagnostics::new(
                request_id.clone(),
                "chatgpt".into(),
                Instant::now(),
                AttemptTransport::Sse,
            )
        };
        let mut observed = make();
        let other = make();
        let worker_id = uuid::Uuid::new_v4();
        let command = WorkerReceipt {
            correlation: observed.correlation().unwrap(),
            worker_id,
            provider: "chatgpt",
            stage: WorkerReceiptStage::CommandReceived,
            execution_epoch: None,
        };
        let registry = crate::provider_state::ProviderSessionRegistry::default();
        let admitted = WorkerReceipt {
            stage: WorkerReceiptStage::ExecutionAdmitted,
            execution_epoch: registry.execution_epoch("chatgpt"),
            ..command
        };

        observed.accept_worker_receipt(admitted);
        observed.accept_worker_receipt(WorkerReceipt {
            execution_epoch: admitted.execution_epoch,
            ..command
        });
        assert!(observed.worker_receipt.is_none());
        observed.accept_worker_receipt(WorkerReceipt {
            correlation: other.correlation().unwrap(),
            ..command
        });
        observed.accept_worker_receipt(WorkerReceipt {
            provider: "metaai",
            ..command
        });
        observed.accept_worker_receipt(WorkerReceipt {
            worker_id: uuid::Uuid::nil(),
            ..command
        });
        assert!(observed.worker_receipt.is_none());

        let (tx, rx) = mpsc::channel(2);
        observed.attach_worker_receipts(Some(rx));
        observed.drain_worker_receipts();
        assert!(observed.worker_receipt.is_none());
        tx.try_send(command).unwrap();
        observed.drain_worker_receipts();
        assert_eq!(observed.worker_receipt, Some(command));
        observed.accept_worker_receipt(WorkerReceipt {
            worker_id: uuid::Uuid::new_v4(),
            ..admitted
        });
        assert_eq!(observed.worker_receipt, Some(command));
        // A queued command can cross an explicit session mutation before
        // execution admission. Its execution receipt uses the later epoch.
        registry.rotate_execution_epoch("chatgpt");
        let current = WorkerReceipt {
            execution_epoch: registry.execution_epoch("chatgpt"),
            ..admitted
        };
        assert_ne!(current.execution_epoch, admitted.execution_epoch);
        tx.try_send(current).unwrap();
        observed.drain_worker_receipts();
        assert_eq!(observed.worker_receipt, Some(current));
        observed.accept_worker_receipt(command);
        observed.accept_worker_receipt(admitted);
        assert_eq!(observed.worker_receipt, Some(current));
        assert!(other.worker_receipt.is_none());
    }

    #[test]
    fn required_receipts_gate_health_without_changing_legacy_backends() {
        use crate::chat_backend::{WorkerReceipt, WorkerReceiptStage};
        use crate::provider_state::{ProviderSessionRegistry, ProviderSessionState};

        let registry = ProviderSessionRegistry::default();
        let mut observed = AttemptDiagnostics::new(
            uuid::Uuid::new_v4().to_string(),
            "chatgpt".into(),
            Instant::now(),
            AttemptTransport::Json,
        )
        .with_execution_receipt_required(true);
        let error = GatewayError::session_expired("synthetic");
        registry.record_success("chatgpt");
        let baseline = registry.status("chatgpt");

        // No stream, command-only, or unavailable admission evidence must
        // not become a trusted legacy update for a receipt-requiring backend.
        observed
            .health_scope()
            .publish(&registry, "chatgpt", Err(&error));
        assert_eq!(registry.status("chatgpt"), baseline);
        let command = WorkerReceipt {
            correlation: observed.correlation().unwrap(),
            worker_id: uuid::Uuid::new_v4(),
            provider: "chatgpt",
            stage: WorkerReceiptStage::CommandReceived,
            execution_epoch: None,
        };
        observed.accept_worker_receipt(command);
        observed
            .health_scope()
            .publish(&registry, "chatgpt", Err(&error));
        assert_eq!(registry.status("chatgpt"), baseline);

        let epoch = registry.execution_epoch("chatgpt");
        observed.accept_worker_receipt(WorkerReceipt {
            stage: WorkerReceiptStage::ExecutionAdmitted,
            execution_epoch: epoch,
            ..command
        });
        registry.rotate_execution_epoch("chatgpt");
        observed
            .health_scope()
            .publish(&registry, "chatgpt", Err(&error));
        assert_eq!(registry.status("chatgpt"), baseline);

        let mut current = AttemptDiagnostics::new(
            uuid::Uuid::new_v4().to_string(),
            "chatgpt".into(),
            Instant::now(),
            AttemptTransport::Sse,
        )
        .with_execution_receipt_required(true);
        let command = WorkerReceipt {
            correlation: current.correlation().unwrap(),
            ..command
        };
        current.accept_worker_receipt(command);
        current.accept_worker_receipt(WorkerReceipt {
            stage: WorkerReceiptStage::ExecutionAdmitted,
            execution_epoch: registry.execution_epoch("chatgpt"),
            ..command
        });
        current
            .health_scope()
            .publish(&registry, "chatgpt", Err(&error));
        assert_eq!(
            registry.status("chatgpt").state,
            ProviderSessionState::NeedsLogin
        );
        // A legacy backend has no worker-epoch contract.
        diagnostics()
            .health_scope()
            .publish(&registry, "claude", Ok(()));
        assert_eq!(registry.status("claude").state, ProviderSessionState::Ready);
    }

    #[test]
    fn partial_error_uses_only_typed_category_and_content_lengths() {
        let mut observed = diagnostics();
        observed.observe_chunk(&chunk("é", false));
        observed.observe(&Ok(chunk("", false)));
        observed.observe(&Ok(chunk("abc", false)));
        observed.observe(&Err(GatewayError::timeout("SECRET_SENTINEL")));
        observed.reducer_finished();
        assert_eq!(
            observed.terminal,
            ObservedTerminal::Error(crate::chat_backend::GatewayErrorKind::Timeout)
        );
        assert_eq!(observed.content_events, 2);
        assert_eq!(observed.content_bytes, 5);
        assert!(observed.first_observed_ms.is_some());
        assert!(observed.last_observed_ms >= observed.first_observed_ms);
        assert!(observed.reducer_finished);
    }

    #[test]
    fn closed_channel_and_empty_terminal_are_not_conflated() {
        let mut closed = diagnostics();
        closed.reducer_finished();
        assert_eq!(closed.terminal, ObservedTerminal::ChannelClosed);
        assert_eq!(closed.first_observed_ms, None);

        let mut empty = diagnostics();
        empty.observe_chunk(&chunk("", true));
        empty.reducer_finished();
        assert_eq!(empty.terminal, ObservedTerminal::Done);
        assert_eq!(empty.content_events, 0);
        assert_eq!(empty.content_bytes, 0);
    }

    #[test]
    fn unpolled_stream_drop_records_once_without_content_or_error_text() {
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);

        impl Write for Buffer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Buffer(Arc::new(Mutex::new(Vec::new())));
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            // Callsite interest is cached process-wide; a parallel test with a
            // different subscriber can leave these callsites marked
            // uninterested, dropping an event here (#1890). Rebuild it for
            // this thread's subscriber before emitting.
            tracing::callsite::rebuild_interest_cache();
            let mut observed = diagnostics();
            observed.observe_chunk(&chunk("PRIVATE_CONTENT_SENTINEL", false));
            let body = async_stream::stream! {
                let mut observed = observed;
                observed.reducer_finished();
                yield ();
            };
            drop(body);

            let mut failed = diagnostics();
            failed.observe(&Err(GatewayError::timeout("PRIVATE_ERROR_SENTINEL")));
            failed.reducer_finished();
        });

        let logged = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            logged
                .matches("provider response consumer observation")
                .count(),
            2
        );
        assert_eq!(
            logged
                .matches("consumer_dropped_before_reducer_finish")
                .count(),
            1
        );
        assert!(logged.contains("request-test"));
        assert!(logged.contains("Error(Timeout)"));
        assert!(!logged.contains("PRIVATE_CONTENT_SENTINEL"));
        assert!(!logged.contains("PRIVATE_ERROR_SENTINEL"));
    }

    #[tokio::test]
    async fn json_collector_observes_typed_error_and_keeps_attempts_distinct() {
        use crate::chat_backend::test_support::ScriptedBackend;

        let service = ChatService::new(Arc::new(ScriptedBackend::new(vec![])));
        let started = Instant::now();
        let mut observed = AttemptDiagnostics::new(
            "request-test".into(),
            "chatgpt".into(),
            started,
            AttemptTransport::Json,
        );
        let (tx, rx) = mpsc::channel(2);
        tx.send(Ok(chunk("first", false))).await.unwrap();
        tx.send(Err(GatewayError::timeout("private error")))
            .await
            .unwrap();
        drop(tx);

        let collected = service
            .collect_with_timeout_observed(
                rx,
                started,
                Duration::from_secs(2),
                Duration::from_secs(60),
                &mut observed,
            )
            .await;
        assert_eq!(collected.content, "first");
        assert!(collected.error.is_some());
        assert_eq!(observed.content_events, 1);
        assert_eq!(observed.content_bytes, 5);
        assert_eq!(
            observed.terminal,
            ObservedTerminal::Error(crate::chat_backend::GatewayErrorKind::Timeout)
        );
        assert!(observed.reducer_finished);

        let next = diagnostics();
        assert_ne!(next.attempt_id, observed.attempt_id);
        assert_eq!(next.content_events, 0);
        assert_eq!(next.terminal, ObservedTerminal::Pending);
    }

    #[tokio::test]
    async fn completion_deadline_is_distinct_from_backend_timeout() {
        let mut local = diagnostics();
        local.observe_chunk(&chunk("partial", false));
        let (_tx, mut rx) = mpsc::channel(1);
        let local_error =
            recv_with_deadline(&mut rx, tokio::time::Instant::now(), Some(&mut local))
                .await
                .unwrap()
                .unwrap_err();
        local.reducer_finished();
        assert_eq!(local.terminal, ObservedTerminal::CompletionDeadline);
        assert_eq!(local.content_events, 1);
        assert_eq!(
            local_error.kind,
            crate::chat_backend::GatewayErrorKind::Timeout
        );

        let mut backend = diagnostics();
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Err(GatewayError::timeout("provider completion timed out")))
            .await
            .unwrap();
        let backend_error = recv_with_deadline(
            &mut rx,
            tokio::time::Instant::now() + Duration::from_secs(2),
            Some(&mut backend),
        )
        .await
        .unwrap()
        .unwrap_err();
        backend.reducer_finished();
        assert_eq!(backend_error, local_error);
        assert_eq!(
            backend.terminal,
            ObservedTerminal::Error(crate::chat_backend::GatewayErrorKind::Timeout)
        );
    }

    #[test]
    fn attempt_correlation_is_canonical_and_unique_per_dispatch() {
        let request_id = uuid::Uuid::new_v4().to_string();
        let make = || {
            AttemptDiagnostics::new(
                request_id.clone(),
                "chatgpt".into(),
                Instant::now(),
                AttemptTransport::Sse,
            )
        };
        let first = make().correlation().unwrap();
        let second = make().correlation().unwrap();
        assert_eq!(first.request_id, second.request_id);
        assert_ne!(first.attempt_id, second.attempt_id);
        assert!(diagnostics().correlation().is_none());
        assert!(crate::chat_backend::AttemptCorrelation::new(
            &uuid::Uuid::nil().to_string(),
            uuid::Uuid::new_v4(),
        )
        .is_none());
        assert!(
            crate::chat_backend::AttemptCorrelation::new(&request_id, uuid::Uuid::nil(),).is_none()
        );
    }

    #[test]
    fn pre_consumer_failures_retain_phase_and_distinct_terminal_evidence() {
        let mut admission = diagnostics();
        admission.backend_admission_failed(&GatewayError::timeout("private"));
        assert!(admission.pre_consumer_failure);
        assert!(!admission.reducer_finished);
        assert_eq!(
            admission.terminal,
            ObservedTerminal::Error(crate::chat_backend::GatewayErrorKind::Timeout)
        );

        let mut first = diagnostics();
        first.backend_admitted();
        first.observe_first_event(&FirstEvent::Timeout);
        assert_eq!(first.terminal, ObservedTerminal::FirstOutputTimeout);
        assert!(first.pre_consumer_failure);
        assert_eq!(first.content_bytes, 0);

        let mut success = diagnostics();
        success.backend_admitted();
        let id = success.attempt_id;
        success.observe_first_event(&FirstEvent::Chunk(chunk("first", false)));
        success.observe(&Ok(chunk("last", true)));
        success.reducer_finished();
        assert_eq!(success.attempt_id, id);
        assert_eq!(success.content_events, 2);
        assert_eq!(success.content_bytes, 9);
        assert_eq!(success.terminal, ObservedTerminal::Done);
    }

    #[test]
    fn admitted_first_chunk_is_observed_before_body_poll_and_not_a_commit() {
        let mut observed = diagnostics();
        observed.observe_chunk(&chunk("first", true));
        assert_eq!(observed.terminal, ObservedTerminal::Done);
        assert_eq!(observed.content_events, 1);
        assert!(!observed.reducer_finished);
        let next = diagnostics();
        assert_eq!(next.terminal, ObservedTerminal::Pending);
        assert_eq!(next.content_bytes, 0);
        assert_eq!(next.first_observed_ms, None);
    }
}

/// Keep provider timing metrics and completion logs identical for streaming
/// and non-streaming requests. State transitions remain at the call site
/// because stream errors carry additional session-expiry classification.
pub(crate) struct ProviderOutcome<'a> {
    pub(crate) request_id: &'a str,
    pub(crate) idempotency_key: Option<&'a str>,
    pub(crate) provider: &'a str,
    pub(crate) outcome: &'a str,
    pub(crate) queue_ms: u64,
    pub(crate) ttft_ms: Option<u64>,
    pub(crate) provider_work_ms: u64,
    pub(crate) total_ms: u64,
}

/// Classify the entire gateway operation, including durable turn commit.
/// Provider text alone is not successful API completion if persistence fails.
pub(crate) fn completed_chat_outcome(
    stream_failed: bool,
    persistence_failed: bool,
) -> &'static str {
    if stream_failed || persistence_failed {
        "error"
    } else {
        "success"
    }
}

pub(crate) fn record_provider_outcome(
    metrics_registry: &crate::metrics::MetricsRegistry,
    outcome: ProviderOutcome<'_>,
) {
    metrics_registry.record_provider_timings(
        outcome.provider,
        outcome.outcome,
        outcome.queue_ms,
        outcome.ttft_ms,
        outcome.provider_work_ms,
        outcome.total_ms,
    );
    tracing::info!(
        request_id = %outcome.request_id,
        idempotency_key = ?outcome.idempotency_key,
        provider = %outcome.provider,
        queue_ms = outcome.queue_ms,
        ttft_ms = ?outcome.ttft_ms,
        provider_work_ms = outcome.provider_work_ms,
        total_ms = outcome.total_ms,
        outcome = outcome.outcome,
        "provider request completed"
    );
}

pub struct ChatService {
    backend: Arc<dyn ChatBackend>,
}

/// A fully consumed provider response. Errors retain any partial content so
/// callers can enforce the rule that partial turns are never persisted.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CollectedResponse {
    pub content: String,
    pub first_event_elapsed: Option<Duration>,
    pub error: Option<GatewayError>,
    /// Calls the provider made to its own tools in this attempt (#1984).
    pub provider_tool_calls: u32,
}

/// A channel closing without an explicit terminal event is never success.
/// Keep this constant shared by JSON and SSE consumers.
pub const INCOMPLETE_PROVIDER_STREAM: &str = "provider stream closed before terminal completion";
pub const EMPTY_PROVIDER_RESPONSE: &str = "provider completed without response content";

/// Idle-aware completion deadline: an absolute cap plus an idle cutoff that
/// only arms after the first content, so slow first bytes (large TTFT) never
/// trip it but a stalled mid-response fails fast instead of burning the whole
/// provider timeout. A provider that emits 727 bytes then goes silent for
/// 80s must not hold its exclusive slot for the full configured timeout
/// while pool retries wait behind it.
///
/// The cutoff is the provider quiet period plus STALL_CUTOFF_MARGIN. The
/// margin is load-bearing: the browser worker owns the first window and
/// declares terminal after `completion_idle` of stable text, so a gateway
/// cutoff at exactly `completion_idle` would race it and kill healthy
/// responses that the worker was milliseconds away from completing.
pub(crate) const STALL_CUTOFF_MARGIN: Duration = Duration::from_secs(30);

pub(crate) struct ProgressDeadline {
    absolute: tokio::time::Instant,
    cutoff: Duration,
    last_progress: Option<tokio::time::Instant>,
}

impl ProgressDeadline {
    pub(crate) fn new(absolute: tokio::time::Instant, idle: Duration) -> Self {
        Self::with_margin(absolute, idle, STALL_CUTOFF_MARGIN)
    }

    fn with_margin(absolute: tokio::time::Instant, idle: Duration, margin: Duration) -> Self {
        Self {
            absolute,
            cutoff: idle.checked_add(margin).unwrap_or(Duration::MAX),
            last_progress: None,
        }
    }

    pub(crate) fn note_progress(&mut self) {
        self.last_progress = Some(tokio::time::Instant::now());
    }

    /// Before content: the absolute provider cap. After content: the stall
    /// cutoff, which may run one cutoff past the cap so an answer that is
    /// already arriving can finish (#1937). The browser worker's own grace
    /// (one completion window + 5 s) ends first, so it reports the outcome.
    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        match self.last_progress {
            Some(last) => {
                let grace_cap = self
                    .absolute
                    .checked_add(self.cutoff)
                    .unwrap_or(self.absolute);
                last.checked_add(self.cutoff)
                    .unwrap_or(grace_cap)
                    .min(grace_cap)
            }
            None => self.absolute,
        }
    }
}

/// Convert a provider timeout into one absolute deadline, failing closed
/// on an unrepresentably large configured duration instead of panicking.
pub fn completion_deadline(started: Instant, max_wait: Duration) -> tokio::time::Instant {
    tokio::time::Instant::from_std(started)
        .checked_add(max_wait)
        .unwrap_or_else(tokio::time::Instant::now)
}

/// A fixed end-to-end completion deadline: an already-started stream must not
/// indefinitely hold a provider permit after its first delta. Both SSE and
/// JSON consumers use this helper, and the caller drops the receiver on error.
pub(crate) async fn recv_with_deadline(
    events: &mut mpsc::Receiver<Result<ChatEvent, GatewayError>>,
    deadline: tokio::time::Instant,
    diagnostics: Option<&mut AttemptDiagnostics>,
) -> Option<Result<ChatEvent, GatewayError>> {
    match tokio::time::timeout_at(deadline, events.recv()).await {
        Ok(item) => {
            if let (Some(observed), Some(event)) = (diagnostics, item.as_ref()) {
                observed.observe(event);
            }
            item
        }
        Err(_) => {
            // The local consumer deadline is not evidence that the backend
            // itself reported a timeout. Preserve the existing public error.
            if let Some(observed) = diagnostics {
                observed.terminal = ObservedTerminal::CompletionDeadline;
            }
            Some(Err(GatewayError::timeout("provider completion timed out")))
        }
    }
}

/// The event reducer is shared by SSE and JSON responses. Persistence is
/// permitted only after `Complete`; a partial response is never committed.
#[derive(Debug, PartialEq, Eq)]
pub enum StreamUpdate {
    Delta(String),
    /// A terminal provider event may also contain the final response text.
    /// SSE must emit that final delta before the completion marker.
    CompleteWithDelta(String),
    Complete,
    Failed,
}

#[derive(Debug)]
pub struct ResponseAccumulator {
    attempt_started: Instant,
    collected: CollectedResponse,
    finished: bool,
    saw_done: bool,
}

impl ResponseAccumulator {
    pub fn new(attempt_started: Instant) -> Self {
        Self {
            attempt_started,
            collected: CollectedResponse::default(),
            finished: false,
            saw_done: false,
        }
    }

    /// Process a backend event exactly once, without depending on the
    /// transport's rendering or persistence policy.
    pub fn push(&mut self, event: std::result::Result<ChatEvent, GatewayError>) -> StreamUpdate {
        debug_assert!(!self.finished, "terminal backend event processed twice");
        match event {
            Ok(event) if event.done => {
                self.saw_done = true;
                self.finished = true;
                self.collected.provider_tool_calls = event.provider_tool_calls;
                if event.content.is_empty() {
                    StreamUpdate::Complete
                } else {
                    if self.collected.first_event_elapsed.is_none() {
                        self.collected.first_event_elapsed = Some(self.attempt_started.elapsed());
                    }
                    self.collected.content.push_str(&event.content);
                    StreamUpdate::CompleteWithDelta(event.content)
                }
            }
            Ok(event) => {
                if !event.content.is_empty() && self.collected.first_event_elapsed.is_none() {
                    self.collected.first_event_elapsed = Some(self.attempt_started.elapsed());
                }
                self.collected.content.push_str(&event.content);
                StreamUpdate::Delta(event.content)
            }
            Err(error) => {
                self.finished = true;
                self.collected.error = Some(error);
                StreamUpdate::Failed
            }
        }
    }

    /// Finalize after an explicit done/error or a closed channel. Missing
    /// terminal events are errors even if content has already been emitted.
    pub fn finish(mut self) -> CollectedResponse {
        if self.collected.error.is_none() {
            if !self.saw_done {
                self.collected.error =
                    Some(GatewayError::provider_failure(INCOMPLETE_PROVIDER_STREAM));
            } else if self.collected.content.is_empty() {
                // Streaming already rejects an empty completion at first-event
                // admission. JSON must not persist that same empty response.
                self.collected.error =
                    Some(GatewayError::provider_failure(EMPTY_PROVIDER_RESPONSE));
            }
        }
        self.collected
    }
}

/// Record one failed provider admission at the backend-neutral service boundary.
/// Session state derives only from a typed error, never upstream text.
pub(crate) fn record_attempt_error(
    provider_sessions: &crate::provider_state::ProviderSessionRegistry,
    metrics_registry: &crate::metrics::MetricsRegistry,
    diagnostics: &mut AttemptDiagnostics,
    typed_error: Option<&GatewayError>,
    queue_ms: u64,
    provider_started: Instant,
    request_started: Instant,
) {
    let provider_work_ms = provider_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    let total_ms = request_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    // Provider text is untrusted; it must not decide whether the account needs
    // login. An absent typed error is a generic failed attempt, never an
    // inferred authentication failure from substrings in a page or exception.
    let generic_failure = GatewayError::provider_failure("provider attempt failed");
    // First-event failures happen after backend admission, so they count
    // toward consecutive-failure backoff (unlike admission rejections).
    diagnostics.health_scope().publish_post_admission(
        provider_sessions,
        &diagnostics.provider,
        Err(typed_error.unwrap_or(&generic_failure)),
    );
    metrics_registry.record_provider_timings(
        &diagnostics.provider,
        "error",
        queue_ms,
        None,
        provider_work_ms,
        total_ms,
    );
}

/// Backend admission failed before an event stream existed. A recoverable
/// worker/permit error is not evidence that a provider login has expired.
/// The metrics envelope and redacted state update belong to one service path.
pub(crate) fn record_backend_admission_error(
    provider_sessions: &crate::provider_state::ProviderSessionRegistry,
    metrics_registry: &crate::metrics::MetricsRegistry,
    diagnostics: &mut AttemptDiagnostics,
    error: &GatewayError,
    queue_ms: u64,
    provider_started: Instant,
    request_started: Instant,
) {
    tracing::debug!(
        provider = %diagnostics.provider,
        retryable = error.is_retryable(),
        "provider send failed before stream admission"
    );
    if !error.is_retryable() {
        diagnostics
            .health_scope()
            .publish(provider_sessions, &diagnostics.provider, Err(error));
    }
    metrics_registry.record_provider_timings(
        &diagnostics.provider,
        "error",
        queue_ms,
        None,
        provider_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        request_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
    );
}

/// Fail closed before reserving a pacing slot: current-turn content and
/// transcript context must independently satisfy the provider egress policy.
pub(crate) fn authorize_candidate_context(
    policy: &memory_egress::MemoryEgressPolicy,
    provider: &str,
) -> std::result::Result<(), memory_egress::EgressError> {
    policy.authorize(provider, memory_egress::ProviderDataClass::CurrentTurn)?;
    policy.authorize(
        provider,
        memory_egress::ProviderDataClass::ConversationContext,
    )
}

/// An admitted candidate owns its permit until the HTTP completion finishes.
/// All policy and thread-continuity decisions happen before sending to a backend.
pub(crate) struct CandidateAttemptRequest<'a> {
    pub(crate) state: &'a AppState,
    pub(crate) provider: &'a str,
    pub(crate) owner_key_id: &'a str,
    pub(crate) conversation_id: Option<&'a str>,
    pub(crate) admission_identity: &'a crate::memory::AdmissionIdentity,
    pub(crate) model: &'a str,
    pub(crate) dispatch_evidence: &'a DispatchEvidence,
    pub(crate) token_budget: usize,
    pub(crate) replay_prompt: &'a str,
    pub(crate) policy: &'a memory_egress::MemoryEgressPolicy,
    pub(crate) personal_memory_items: &'a [CachedPersonalMemoryItem],
    /// The request's place in line between two gateway versions (#2319).
    pub(crate) place: &'a crate::provider_lease::Place,
    /// Gateway request id, so phase timings can join the audit record.
    pub(crate) request_id: &'a str,
}

pub(crate) struct CandidateAttempt {
    pub(crate) permit: crate::browser::pool::ObscuraPermit,
    pub(crate) queue_ms: u64,
    pub(crate) prompt: String,
    pub(crate) thread_url: Option<String>,
    pub(crate) timeout: Duration,
    pub(crate) idle_timeout: Duration,
}

impl CandidateAttempt {
    /// Put the client's tool protocol (#1980), in this attempt's translation
    /// variant (#2164), in front of whichever prompt this provider is sent:
    /// the full replay or a thread delta.
    pub(crate) fn with_tool_protocol_variant(
        mut self,
        tools: Option<&crate::tool_calls::ToolSet>,
        agent_turn: bool,
        variant: crate::translation_policy::HarnessVariant,
    ) -> Self {
        self.prompt =
            crate::tool_calls::with_protocol_variant(variant, tools, self.prompt, agent_turn);
        self
    }
}

pub(crate) enum CandidateAttemptError {
    Skip {
        message: String,
        busy: bool,
        daily_cap: bool,
    },
    Fatal(Box<Response>),
}

pub(crate) async fn prepare_candidate_attempt(
    request: CandidateAttemptRequest<'_>,
) -> std::result::Result<CandidateAttempt, CandidateAttemptError> {
    let CandidateAttemptRequest {
        state,
        provider,
        owner_key_id,
        conversation_id,
        admission_identity,
        model,
        dispatch_evidence,
        token_budget,
        replay_prompt,
        policy,
        personal_memory_items,
        place,
        request_id,
    } = request;
    if !state.provider_eligible(
        provider,
        crate::app_state::ProviderEligibilityMode::ClaimRetry,
    ) {
        return Err(CandidateAttemptError::Skip {
            message: format!("provider '{provider}' not currently routable"),
            busy: false,
            daily_cap: false,
        });
    }
    let Some(config) = state.cfg.provider(provider) else {
        return Err(CandidateAttemptError::Skip {
            message: format!("provider '{provider}' configuration disappeared"),
            busy: false,
            daily_cap: false,
        });
    };
    // Reject restricted data egress before consuming pacing quota or a permit.
    if authorize_candidate_context(policy, provider).is_err() {
        return Err(CandidateAttemptError::Skip {
            message: "provider data-handling policy denied request".to_owned(),
            busy: false,
            daily_cap: false,
        });
    }
    let permit = match acquire_candidate_permit(state, provider, config, place, request_id).await {
        Ok(permit) => permit,
        Err(error) => {
            return Err(CandidateAttemptError::Skip {
                busy: error
                    .downcast_ref::<crate::browser::pool::ProviderBusyError>()
                    .is_some(),
                daily_cap: error
                    .downcast_ref::<crate::provider_guard::DailyCapReachedError>()
                    .is_some(),
                message: error.to_string(),
            });
        }
    };
    tracing::debug!(
        provider,
        queue_ms = permit.queue_ms,
        "acquired provider slot"
    );
    let queue_ms = permit.queue_ms.min(u64::MAX as u128) as u64;

    // Thread planning remains UNDER the permit, serializing same-provider sends.
    let context_started = Instant::now();
    let prepared_prompt = prepare_candidate_prompt(CandidatePromptRequest {
        state,
        owner_key_id,
        conversation_id,
        admission_identity,
        provider,
        model,
        dispatch_evidence,
        token_budget,
        replay_prompt,
        policy,
        personal_memory_items,
    })
    .await;
    record_chat_phase(
        state,
        request_id,
        provider,
        "provider_context",
        context_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
    );
    let (prompt, thread_url) = match prepared_prompt {
        Ok(prepared) => prepared,
        Err(CandidatePromptError::UnreadableThreadState) => {
            return Err(CandidateAttemptError::Fatal(Box::new(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_read_failed",
                "provider thread state could not be read safely",
            ))));
        }
        Err(CandidatePromptError::ThreadSyncClaimFailed) => {
            return Err(CandidateAttemptError::Fatal(Box::new(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "provider thread synchronization could not be claimed safely",
            ))));
        }
        Err(CandidatePromptError::UnreadablePersonalMemory) => {
            return Err(CandidateAttemptError::Fatal(Box::new(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_read_failed",
                "personal memory authorization could not be revalidated safely",
            ))));
        }
        Err(CandidatePromptError::MemoryEgressDenied) => {
            return Err(CandidateAttemptError::Skip {
                message: "provider memory egress policy denied request".to_owned(),
                busy: false,
                daily_cap: false,
            });
        }
    };
    Ok(CandidateAttempt {
        permit,
        queue_ms,
        prompt,
        thread_url,
        timeout: Duration::from_secs(config.timeout_seconds),
        idle_timeout: Duration::from_millis(config.completion_idle_ms),
    })
}

/// Reserve request pacing before acquiring the single-page provider permit.
/// Holding the exclusive permit while waiting on rate limits would block
/// otherwise useful sends to the same provider.
/// Record a bounded chat phase on Prometheus and on the request audit.
/// The audit write uses the existing non-blocking queue.
pub(crate) fn record_chat_phase(
    state: &AppState,
    request_id: &str,
    provider: &str,
    phase: &'static str,
    elapsed_ms: u64,
) {
    state.metrics.record_chat_phase(provider, phase, elapsed_ms);
    state.audit.span(
        request_id,
        "chat_phase",
        Some(provider),
        None,
        serde_json::json!({ "phase": phase, "elapsed_ms": elapsed_ms }),
    );
}

pub(crate) async fn acquire_candidate_permit(
    state: &AppState,
    provider: &str,
    config: &crate::config::ProviderConfig,
    place: &crate::provider_lease::Place,
    request_id: &str,
) -> anyhow::Result<crate::browser::pool::ObscuraPermit> {
    // Another gateway version may still be using the provider (#2319). Its
    // limits count for this request too, so join before pacing.
    let provider_use = state.pool.join_for_chat(provider, place).await?;
    if provider_use.taken_over
        && !state.provider_eligible(
            provider,
            crate::app_state::ProviderEligibilityMode::ReadOnly,
        )
    {
        anyhow::bail!("provider '{provider}' not currently routable");
    }
    let pacing_started = Instant::now();
    let paced = state
        .provider_guard
        .wait_for_request_slot_probing(
            provider,
            config.min_request_interval_ms,
            config.daily_request_cap,
            config
                .cap_probe_ceiling
                .unwrap_or(config.daily_request_cap)
                .max(config.daily_request_cap),
        )
        .await;
    record_chat_phase(
        state,
        request_id,
        provider,
        "pacing",
        pacing_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
    );
    paced?;
    state.pool.save_limits(provider);
    let slot_started = Instant::now();
    let permit = state.pool.acquire_joined(provider, provider_use).await;
    record_chat_phase(
        state,
        request_id,
        provider,
        "slot",
        slot_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
    );
    if permit.is_ok() {
        place.served(provider);
    }
    permit
}

/// The metrics timestamp is measured after the durable write for both JSON
/// and SSE. Provider work time is captured before that write, so the two
/// measurements remain distinct.
pub(crate) struct AttemptTelemetry<'a> {
    pub(crate) health_scope: AttemptHealthScope,
    pub(crate) snapshot_marker: &'a str,
    pub(crate) snapshot_identity: &'a crate::memory::AdmissionIdentity,
    pub(crate) request_id: &'a str,
    pub(crate) idempotency_key: Option<&'a str>,
    pub(crate) provider: &'a str,
    pub(crate) queue_ms: u64,
    pub(crate) ttft_ms: Option<u64>,
    pub(crate) provider_work_ms: u64,
    pub(crate) request_started: Instant,
    pub(crate) stream_failed: bool,
    pub(crate) thread_observation: Option<RemoteThreadObservation>,
}

/// One completion boundary for both transports: never record a successful
/// gateway operation until the assistant turn is durable. A failed stream
/// neither writes the partial turn nor marks the provider session healthy.
pub(crate) async fn finalize_provider_attempt(
    state: &AppState,
    owner_key_id: &str,
    conversation_id: &str,
    user_messages: &[ChatMessage],
    assistant_content: &str,
    model: &str,
    telemetry: AttemptTelemetry<'_>,
) -> Option<anyhow::Error> {
    let persist_error = if telemetry.stream_failed {
        None
    } else {
        // Backend/session health is independent of the gateway's durable
        // write. A storage failure must be counted as a gateway error without
        // incorrectly degrading a provider that returned valid completion.
        telemetry
            .health_scope
            .publish(&state.provider_sessions, telemetry.provider, Ok(()));
        let persistence_started = Instant::now();
        let persisted = persist_completed_turn(
            state,
            crate::memory::SnapshotTurn {
                owner_key_id: owner_key_id.to_owned(),
                conversation_id: conversation_id.to_owned(),
                user_msgs: user_messages.to_vec(),
                assistant_msg: ChatMessage {
                    role: "assistant".to_owned(),
                    content: assistant_content.to_owned(),
                },
                provider: telemetry.provider.to_owned(),
                expected_marker: telemetry.snapshot_marker.to_owned(),
                expected_identity: telemetry.snapshot_identity.clone(),
            },
            model,
            telemetry.thread_observation,
        )
        .await;
        let persistence_ms = persistence_started
            .elapsed()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        record_chat_phase(
            state,
            telemetry.request_id,
            telemetry.provider,
            "persistence",
            persistence_ms,
        );
        tracing::info!(
            request_id = telemetry.request_id,
            provider = telemetry.provider,
            persistence_ms,
            persistence_ok = persisted.is_ok(),
            "chat persistence completed"
        );
        persisted.err()
    };
    let total_ms = telemetry
        .request_started
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64;
    record_provider_outcome(
        &state.metrics,
        ProviderOutcome {
            request_id: telemetry.request_id,
            idempotency_key: telemetry.idempotency_key,
            provider: telemetry.provider,
            outcome: completed_chat_outcome(telemetry.stream_failed, persist_error.is_some()),
            queue_ms: telemetry.queue_ms,
            ttft_ms: telemetry.ttft_ms,
            provider_work_ms: telemetry.provider_work_ms,
            total_ms,
        },
    );
    persist_error
}

/// Resolve and authorize the provider candidates before acquiring a worker
/// permit. In particular, a failed affinity read or an empty API-key allowlist
/// must never fall through to a different provider.
pub(crate) async fn resolve_chat_candidates(
    state: &AppState,
    owner_key_id: &str,
    model: &str,
    conversation_id: Option<&str>,
    auth_context: Option<&Extension<AuthKeyContext>>,
) -> Result<(Vec<String>, String), Box<Response>> {
    let mut candidates = state
        .router
        .resolve_for_owner_async(
            owner_key_id,
            model,
            conversation_id,
            state.chat_store.clone(),
        )
        .await
        .map_err(|_| {
            tracing::error!("provider affinity read failed");
            Box::new(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_read_failed",
                "conversation routing state could not be read safely",
            ))
        })?;
    let original_candidate_count = candidates.len();
    if let Some(Extension(context)) = auth_context {
        if let Some(allowed) = &context.provider_allowlist {
            candidates.retain(|provider| allowed.iter().any(|item| item == provider));
            if candidates.is_empty() && original_candidate_count > 0 {
                return Err(Box::new(api_error(
                    StatusCode::FORBIDDEN,
                    "authentication_error",
                    "provider_not_allowed",
                    "the API key is not allowed to use the requested provider",
                )));
            }
        }
    }
    let provider_model = model
        .split_once('/')
        .map(|(_, model)| model)
        .unwrap_or(model)
        .to_owned();
    tracing::info!(model, ?candidates, "routing request");
    if candidates.is_empty() {
        return Err(Box::new(api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "model_not_found",
            format!("model '{model}' is not configured for an enabled provider; use /v1/models or model='auto'"),
        )));
    }
    Ok((candidates, provider_model))
}

/// One pooled-routing decision after a candidate pass admitted nothing.
pub(crate) enum AvailabilityDecision {
    /// At least one candidate may be routable now; run another pass.
    Admit,
    /// Hold the request until the earliest provider cooldown expires.
    Wait(std::time::Duration),
    /// No candidate can recover by waiting (login required, disabled, or
    /// filtered); fail fast with the last pass outcome.
    Exhausted,
}

/// Decide whether a pooled chat request should wait for provider recovery.
///
/// Candidates arrive in rank order (priority, then conversation affinity), so
/// a wait always favors the highest-rank recoverable provider: the next pass
/// retries it first and it reclaims the pool head on recovery (failback).
/// The check is read-only; the pass itself claims half-open retries via
/// `ClaimRetry`, so concurrent requests cannot double-claim one slot.
pub(crate) fn availability_decision(
    state: &AppState,
    candidates: &[String],
) -> AvailabilityDecision {
    use crate::app_state::ProviderEligibilityMode;
    let mut earliest: Option<std::time::Duration> = None;
    for name in candidates {
        let Some(config) = state.cfg.provider(name) else {
            continue;
        };
        if !config.enabled
            || state
                .provider_guard
                .provider_disabled_reason(name)
                .is_some()
        {
            continue;
        }
        if state.provider_eligible(name, ProviderEligibilityMode::ReadOnly) {
            return AvailabilityDecision::Admit;
        }
        match state.provider_sessions.time_until_routable(name) {
            Some(wait) if wait.is_zero() => return AvailabilityDecision::Admit,
            Some(wait) => {
                earliest = Some(earliest.map_or(wait, |best| best.min(wait)));
            }
            None => {}
        }
    }
    match earliest {
        Some(wait) => AvailabilityDecision::Wait(wait),
        None => AvailabilityDecision::Exhausted,
    }
}

/// Private request evidence, separate from the provider-facing rendered item.
pub(crate) struct CachedPersonalMemoryItem {
    rendered: memory_egress::PersonalMemoryItem,
    consent_epoch: i64,
    revision: i64,
}

fn budget_versioned_memory_items(
    items: Vec<VersionedLongTermMemoryItem>,
    token_budget: usize,
) -> (Vec<CachedPersonalMemoryItem>, usize) {
    let (selected, used) = budget_personal_memory_items(
        items
            .iter()
            .map(|versioned| versioned.item.clone())
            .collect(),
        token_budget,
    );
    let cached = selected
        .into_iter()
        .filter_map(|rendered| {
            let versioned = items.iter().find(|item| item.item.id == rendered.id)?;
            Some(CachedPersonalMemoryItem {
                rendered,
                consent_epoch: versioned.consent_epoch,
                revision: versioned.revision,
            })
        })
        .collect();
    (cached, used)
}

/// Immutable, provider-independent admission evidence. Retain only the
/// canonical marker and the optional exact, budgeted delta prompt during
/// provider routing/retries; never retain the full stored transcript.
pub(crate) struct DispatchEvidence {
    pub(crate) marker: String,
    delta_prompt: Option<String>,
}

impl DispatchEvidence {
    fn from_history(history: &[ChatMessage], incoming: &[ChatMessage], budget: usize) -> Self {
        Self {
            marker: transcript_marker(history),
            delta_prompt: context::safe_delta(history, incoming, budget)
                .map(context::render_prompt),
        }
    }
}

fn plan_compact_provider_send(
    provider: &str,
    model: &str,
    evidence: &DispatchEvidence,
    saved_thread: Option<ProviderThread>,
    replay_prompt: &str,
) -> (String, Option<String>) {
    if let Some(delta) = &evidence.delta_prompt {
        let thread = eligible_thread_state(provider, model, saved_thread.as_ref(), || {
            evidence.marker.clone()
        });
        if let Some(thread) = thread {
            if thread.synced_through_message_id == thread.last_stored_message_id {
                return (delta.clone(), Some(thread.thread_url));
            }
        }
    }
    let preamble = context::replay_preamble(provider);
    (format!("{preamble}\n{replay_prompt}"), None)
}

pub(crate) struct PreparedChatContext {
    pub(crate) memory_egress_policy: memory_egress::MemoryEgressPolicy,
    pub(crate) personal_memory_items: Vec<CachedPersonalMemoryItem>,
    pub(crate) context_token_budget: usize,
    pub(crate) prompt: String,
    pub(crate) windowed: Vec<ChatMessage>,
    /// What the prompt was rendered from, when that is not `windowed`.
    pub(crate) replay: Option<Vec<ChatMessage>>,
    pub(crate) has_history: bool,
    pub(crate) dispatch_evidence: DispatchEvidence,
    pub(crate) snapshot_identity: crate::memory::AdmissionIdentity,
}

/// Prepare one immutable, owner-scoped context snapshot before provider
/// routing or admission. Both optional personal-memory reads and canonical
/// transcript reads fail closed; no provider is touched on a failed read.
pub(crate) async fn prepare_chat_context(
    state: &AppState,
    owner_key_id: &str,
    conversation_id: Option<&str>,
    incoming_messages: &[ChatMessage],
    canonical_only: bool,
    agent_turn: bool,
    context_budget: usize,
) -> Result<PreparedChatContext, Box<Response>> {
    let memory_egress_policy = memory_egress::MemoryEgressPolicy::from_env().map_err(|_| {
        Box::new(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "memory_egress_policy_invalid",
            "provider memory egress policy is invalid",
        ))
    })?;

    let (instructions, incoming, history_budget) = if canonical_only {
        let (user, instructions) = incoming_messages
            .split_last()
            .expect("canonical turn validation requires a current user message");
        let instruction_tokens: usize = instructions
            .iter()
            .map(|message| context::estimate_message_tokens(&message.content).saturating_add(8))
            .sum();
        let history_budget = context_budget.saturating_sub(instruction_tokens);
        if context::estimate_message_tokens(&user.content).saturating_add(8) > history_budget {
            return Err(Box::new(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "canonical_turn_too_large",
                "current user message and instructions exceed the canonical context budget",
            )));
        }
        (instructions, std::slice::from_ref(user), history_budget)
    } else {
        (&[][..], incoming_messages, context_budget)
    };
    let mut prepared = prepare_chat_context_with_budget(
        state,
        owner_key_id,
        conversation_id,
        incoming,
        memory_egress_policy,
        history_budget,
    )
    .await?;
    prepared.context_token_budget = context_budget;
    if !canonical_only {
        // A long tool loop pushes the client's system prompt (#2323) and the
        // user's task (#1996) out of the window.
        if let Some(messages) = agent_turn
            .then(|| {
                context::window_with_instructions(
                    &prepared.windowed,
                    incoming_messages,
                    context_budget,
                    AGENT_INSTRUCTION_LIMIT,
                )
            })
            .flatten()
        {
            prepared.prompt = context::render_prompt(&messages);
            prepared.replay = Some(messages);
        } else if let Some(prompt) =
            context::prompt_with_tool_loop_task(&prepared.windowed, incoming_messages)
        {
            prepared.prompt = prompt;
        }
    }
    if canonical_only {
        prepared.prompt =
            context::render_prompt_with_turn_instructions(&prepared.windowed, instructions);
        prepared.dispatch_evidence.delta_prompt = None;
        // Persist only this successful current user/assistant pair; prior history
        // was loaded into the prompt from the owner-scoped gateway transcript.
        prepared.windowed = incoming.to_vec();
    }
    Ok(prepared)
}

const CANONICAL_CONTEXT_BUDGET: usize = 8000;
/// A compaction asks the model to summarize the conversation. In the
/// ordinary window the history it should summarize was cut before the
/// provider saw it, and the summary came back empty (#1932).
const COMPACTION_CONTEXT_BUDGET: usize = 24_000;
/// An agent turn works from the files and results it already fetched. In the
/// ordinary window one source file pushed out the one before it, and the
/// agent read the two in turn without end (#2031).
const AGENT_CONTEXT_BUDGET: usize = 24_000;
/// Most of an agent turn's window the client's system prompt may keep. It
/// holds the working directory and the project's rules (#2323).
const AGENT_INSTRUCTION_LIMIT: usize = AGENT_CONTEXT_BUDGET / 2;

/// Context window for a request. The client-reported purpose only sizes the
/// window; request validation still bounds every request, and it is never an
/// authorization or provider-routing input.
///
/// A standard client does not label its requests, so one that replays its own
/// transcript may be asking for a summary: cutting that history would empty
/// it without notice (#1999). It gets the larger window, and so does any
/// unlabelled request that offers tools, from its first turn (#2323).
pub(crate) fn context_budget_for(
    request_kind: &str,
    messages: &[ChatMessage],
    offers_tools: bool,
) -> usize {
    match request_kind {
        "compaction" => COMPACTION_CONTEXT_BUDGET,
        "primary" | "unspecified" if offers_tools => AGENT_CONTEXT_BUDGET,
        "unspecified" if messages.iter().any(|message| message.role == "assistant") => {
            COMPACTION_CONTEXT_BUDGET
        }
        _ => CANONICAL_CONTEXT_BUDGET,
    }
}
const PERSONAL_MEMORY_BUDGET: usize = 512;

#[cfg(test)]
async fn prepare_chat_context_with_policy(
    state: &AppState,
    owner_key_id: &str,
    conversation_id: Option<&str>,
    incoming_messages: &[ChatMessage],
    memory_egress_policy: memory_egress::MemoryEgressPolicy,
) -> Result<PreparedChatContext, Box<Response>> {
    prepare_chat_context_with_budget(
        state,
        owner_key_id,
        conversation_id,
        incoming_messages,
        memory_egress_policy,
        CANONICAL_CONTEXT_BUDGET,
    )
    .await
}

async fn prepare_chat_context_with_budget(
    state: &AppState,
    owner_key_id: &str,
    conversation_id: Option<&str>,
    incoming_messages: &[ChatMessage],
    memory_egress_policy: memory_egress::MemoryEgressPolicy,
    history_budget: usize,
) -> Result<PreparedChatContext, Box<Response>> {
    // No memory read is needed when every provider is denied. Optional
    // personal memory must not change the canonical context or send plan.
    let retrieved_memory = if !memory_egress_policy
        .allowed_personal_memory_providers()
        .is_empty()
    {
        state
            .memory
            .clone()
            .retrieve_versioned_memory_items_async(owner_key_id.to_owned(), 20)
            .await
            .map_err(|_| {
                Box::new(api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server_error",
                    "memory_read_failed",
                    "long-term memory could not be read safely",
                ))
            })?
    } else {
        Vec::new()
    };
    let (personal_memory_items, _) =
        budget_versioned_memory_items(retrieved_memory, PERSONAL_MEMORY_BUDGET);
    let context_token_budget = CANONICAL_CONTEXT_BUDGET;

    let (prompt, windowed, has_history, dispatch_evidence, snapshot_identity) =
        if incoming_messages.len() <= crate::memory::MAX_COMPACT_CHAT_MESSAGES {
            let snapshot = state
                .chat_store
                .clone()
                .build_compact_context_snapshot_async(
                    owner_key_id.to_owned(),
                    conversation_id.map(str::to_owned),
                    incoming_messages.to_vec(),
                    history_budget,
                )
                .await
                .map_err(|_| Box::new(conversation_context_read_error(conversation_id)))?;
            let (prompt, windowed, has_history) = snapshot.context;
            (
                prompt,
                windowed,
                has_history,
                DispatchEvidence {
                    marker: snapshot.marker,
                    delta_prompt: snapshot.delta_prompt,
                },
                snapshot.identity,
            )
        } else {
            let snapshot = read_conversation_context_with_transcript_for_owner(
                state.chat_store.clone(),
                owner_key_id.to_owned(),
                conversation_id.map(str::to_owned),
                incoming_messages.to_vec(),
                history_budget,
            )
            .await
            .map_err(|_| Box::new(conversation_context_read_error(conversation_id)))?;
            let (prompt, windowed, has_history, stored_messages) = snapshot.context;
            let evidence =
                DispatchEvidence::from_history(&stored_messages, incoming_messages, history_budget);
            (prompt, windowed, has_history, evidence, snapshot.identity)
        };
    if prompt.is_empty() {
        return Err(Box::new(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "empty_prompt",
            "prompt must not be empty",
        )));
    }

    Ok(PreparedChatContext {
        memory_egress_policy,
        personal_memory_items,
        context_token_budget,
        prompt,
        windowed,
        replay: None,
        has_history,
        dispatch_evidence,
        snapshot_identity,
    })
}

/// Fit only previously selected and revalidated facts in the residual
/// estimated space after the canonical candidate prompt is fully rendered.
/// The baseline itself is never trimmed to accommodate optional memory.
fn fit_personal_memory_to_candidate(
    prompt: &str,
    items: Vec<memory_egress::PersonalMemoryItem>,
    token_budget: usize,
) -> Vec<memory_egress::PersonalMemoryItem> {
    let remaining = token_budget
        .saturating_sub(context::estimate_message_tokens(prompt))
        .min(PERSONAL_MEMORY_BUDGET);
    let mut selected = Vec::new();
    for item in items {
        selected.push(item);
        let rendered = memory_egress::render_personal_memory(&selected);
        if context::estimate_message_tokens(&rendered) > remaining {
            selected.pop();
        }
    }
    selected
}

/// The canonical transcript is read once at the request boundary. Each
/// candidate may still need an owner-scoped, provider-specific thread lookup
/// under its exclusive permit; a failed read must never become a replay send.
pub(crate) struct CandidatePromptRequest<'a> {
    pub(crate) state: &'a AppState,
    pub(crate) owner_key_id: &'a str,
    pub(crate) conversation_id: Option<&'a str>,
    pub(crate) admission_identity: &'a crate::memory::AdmissionIdentity,
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
    pub(crate) dispatch_evidence: &'a DispatchEvidence,
    pub(crate) token_budget: usize,
    pub(crate) replay_prompt: &'a str,
    pub(crate) policy: &'a memory_egress::MemoryEgressPolicy,
    pub(crate) personal_memory_items: &'a [CachedPersonalMemoryItem],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CandidatePromptError {
    UnreadableThreadState,
    UnreadablePersonalMemory,
    ThreadSyncClaimFailed,
    MemoryEgressDenied,
}

/// Prepare only the selected candidate's provider prompt. This must run after
/// its provider permit is acquired to serialize same-thread remote sends. A
/// failed thread read or memory egress check cannot fall back to an unsafe
/// prompt or mutate the stored sync marker.
pub(crate) async fn prepare_candidate_prompt(
    request: CandidatePromptRequest<'_>,
) -> std::result::Result<(String, Option<String>), CandidatePromptError> {
    // Account sign-in has no website thread: a mapping left from browser use
    // of this conversation must not shorten the prompt to a delta.
    let uses_oauth = request
        .state
        .cfg
        .provider(request.provider)
        .is_some_and(|provider| provider.uses_oauth());
    let saved_thread = match request.conversation_id.filter(|_| !uses_oauth) {
        Some(id) => request
            .state
            .chat_store
            .clone()
            .get_provider_thread_async(
                request.owner_key_id.to_owned(),
                id.to_owned(),
                request.provider.to_owned(),
            )
            .await
            .map_err(|_| CandidatePromptError::UnreadableThreadState)?,
        None => None,
    };
    let (mut prompt, thread_url) = plan_compact_provider_send(
        request.provider,
        request.model,
        request.dispatch_evidence,
        saved_thread.clone(),
        request.replay_prompt,
    );
    // Do not trust this marker again once the remote thread may be mutated.
    // The provider permit is still held. A successful local commit restores
    // synchronization; cancellation, failure and restart leave it invalid.
    if thread_url.is_some() {
        let expected = saved_thread.ok_or(CandidatePromptError::ThreadSyncClaimFailed)?;
        let crate::memory::AdmissionIdentity::Existing(identity) = request.admission_identity
        else {
            return Err(CandidatePromptError::ThreadSyncClaimFailed);
        };
        let claimed = request
            .state
            .chat_store
            .clone()
            .claim_provider_thread_sync_async(
                request.owner_key_id.to_owned(),
                expected,
                identity.clone(),
            )
            .await
            .map_err(|_| CandidatePromptError::ThreadSyncClaimFailed)?;
        if !claimed {
            return Err(CandidatePromptError::ThreadSyncClaimFailed);
        }
    }
    // Revalidate at the last candidate preparation boundary, after pacing,
    // permit acquisition and any asynchronous thread claim. Keep only data
    // that was originally budgeted AND is still eligible at this read.
    // Revocation after this read cannot recall an already admitted send.
    let current_items = if !request.personal_memory_items.is_empty()
        && request
            .policy
            .authorize(
                request.provider,
                memory_egress::ProviderDataClass::PersonalLongTermMemory,
            )
            .is_ok()
    {
        let current = request
            .state
            .memory
            .clone()
            .retrieve_versioned_memory_items_async(request.owner_key_id.to_owned(), 20)
            .await
            .map_err(|_| CandidatePromptError::UnreadablePersonalMemory)?;
        request
            .personal_memory_items
            .iter()
            .filter(|cached| {
                current.iter().any(|item| {
                    item.item.id == cached.rendered.id
                        && item.consent_epoch == cached.consent_epoch
                        && item.revision == cached.revision
                        && format!("{}: {}", item.item.memory_key, item.item.value)
                            == cached.rendered.content
                })
            })
            .map(|cached| cached.rendered.clone())
            .collect::<Vec<_>>()
    } else {
        // The policy renderer will withhold all items for a denied provider.
        // Preserve its existing denial diagnostics without a storage read.
        request
            .personal_memory_items
            .iter()
            .map(|cached| cached.rendered.clone())
            .collect()
    };
    let current_items = if request
        .policy
        .authorize(
            request.provider,
            memory_egress::ProviderDataClass::PersonalLongTermMemory,
        )
        .is_ok()
    {
        fit_personal_memory_to_candidate(&prompt, current_items, request.token_budget)
    } else {
        // Preserve existing policy denial diagnostics; no facts are appended.
        current_items
    };
    request
        .policy
        .append_personal_memory_to_prompt(request.provider, &mut prompt, &current_items)
        .map_err(|_| CandidatePromptError::MemoryEgressDenied)?;
    Ok((prompt, thread_url))
}

/// The pure provider-context decision is shared by JSON and SSE attempts.
///
/// A delta is allowed only for a validated, reopenable thread whose exact
/// provider, model and durable transcript marker still match. Otherwise
/// return an isolated bounded replay and never navigate the old thread.
#[cfg(test)]
pub(crate) fn plan_provider_send(
    provider: &str,
    model: &str,
    stored_messages: &[ChatMessage],
    incoming_messages: &[ChatMessage],
    saved_thread: Option<ProviderThread>,
    token_budget: usize,
    replay_prompt: &str,
) -> (String, Option<String>) {
    let thread_state = eligible_thread_state(provider, model, saved_thread.as_ref(), || {
        transcript_marker(stored_messages)
    });
    let supports_reopen = thread_state.is_some();
    match ContextBuilder::plan(
        stored_messages,
        incoming_messages,
        provider,
        thread_state.as_ref(),
        supports_reopen,
        token_budget,
    ) {
        ContextPlan::Delta { messages } => (
            context::render_prompt(&messages),
            saved_thread.map(|thread| thread.thread_url),
        ),
        ContextPlan::Replay { preamble, .. } => (format!("{preamble}\n{replay_prompt}"), None),
    }
}

// Fingerprint the transcript only when the candidate has a plausible
// synchronization claim. A missing or ineligible thread always replays.
fn eligible_thread_state(
    provider: &str,
    model: &str,
    saved_thread: Option<&ProviderThread>,
    marker: impl FnOnce() -> String,
) -> Option<ThreadSyncState> {
    let thread = saved_thread?;
    if thread.provider != provider
        || thread.model.as_deref() != Some(model)
        || !is_reopenable_provider_thread_url(provider, &thread.thread_url)
        || thread
            .synced_through_message_id
            .as_deref()
            .is_none_or(str::is_empty)
        || !providers::ADAPTERS.iter().any(|spec| {
            spec.id == provider && matches!(spec.threads, providers::ThreadSupport::UrlAddressable)
        })
    {
        return None;
    }
    Some(ThreadSyncState {
        provider: thread.provider.clone(),
        thread_url: thread.thread_url.clone(),
        synced_through_message_id: thread.synced_through_message_id.clone(),
        last_stored_message_id: Some(marker()),
    })
}

#[cfg(test)]
#[test]
fn compact_dispatch_matches_legacy_candidate_plan() {
    let m = |role: &str, content: &str| ChatMessage {
        role: role.to_owned(),
        content: content.to_owned(),
    };
    let history = vec![m("user", "old <question>"), m("assistant", "中文 🦀")];
    let mut extended = history.clone();
    extended.push(m("user", "next & <tag>"));
    let cases = [
        (Vec::new(), vec![m("user", "new")]),
        (history.clone(), Vec::new()),
        (history.clone(), history.clone()),
        (history.clone(), extended),
        (history.clone(), vec![m("user", "next")]),
        (history.clone(), vec![history[0].clone()]),
        (
            history.clone(),
            vec![history[1].clone(), m("user", "branch")],
        ),
        (history.clone(), vec![m("assistant", "next")]),
        (vec![m("user", "old")], vec![m("user", "next")]),
        (history.clone(), vec![m("user", &"🦀".repeat(100))]),
    ];
    for (history, incoming) in cases {
        for budget in [0, 8, 32, 8000] {
            let evidence = DispatchEvidence::from_history(&history, &incoming, budget);
            assert_eq!(evidence.marker, transcript_marker(&history));
            let valid = ProviderThread {
                conversation_id: "compact-fixture".into(),
                provider: "chatgpt".into(),
                thread_url: "https://chatgpt.com/c/compact-fixture".into(),
                synced_through_message_id: Some(evidence.marker.clone()),
                model: Some("chatgpt/test".into()),
                updated_at: 0,
            };
            let mut stale = valid.clone();
            stale.synced_through_message_id = Some("stale".into());
            let mut wrong_model = valid.clone();
            wrong_model.model = Some("chatgpt/other".into());
            let mut wrong_provider = valid.clone();
            wrong_provider.provider = "metaai".into();
            let mut wrong_url = valid.clone();
            wrong_url.thread_url = "https://example.com/c/compact-fixture".into();
            let mut missing = valid.clone();
            missing.synced_through_message_id = None;
            for mapping in [
                None,
                Some(valid),
                Some(stale),
                Some(wrong_model),
                Some(wrong_provider),
                Some(wrong_url),
                Some(missing),
            ] {
                let expected = plan_provider_send(
                    "chatgpt",
                    "chatgpt/test",
                    &history,
                    &incoming,
                    mapping.clone(),
                    budget,
                    "synthetic replay",
                );
                assert_eq!(
                    plan_compact_provider_send(
                        "chatgpt",
                        "chatgpt/test",
                        &evidence,
                        mapping,
                        "synthetic replay",
                    ),
                    expected
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn compact_dispatch_isolates_provider_switch_and_stale_retry() {
    let history = [
        ChatMessage {
            role: "user".into(),
            content: "old-private-history".into(),
        },
        ChatMessage {
            role: "assistant".into(),
            content: "old-private-answer".into(),
        },
    ];
    let incoming = [ChatMessage {
        role: "user".into(),
        content: "new-turn".into(),
    }];
    let evidence = DispatchEvidence::from_history(&history, &incoming, 8000);
    let url = "https://chatgpt.com/c/compact-fixture";
    let thread = ProviderThread {
        conversation_id: "compact-fixture".into(),
        provider: "chatgpt".into(),
        thread_url: url.into(),
        synced_through_message_id: Some(evidence.marker.clone()),
        model: Some("chatgpt/test".into()),
        updated_at: 0,
    };
    let replay = "synthetic bounded replay";
    let (delta, target) = plan_compact_provider_send(
        "chatgpt",
        "chatgpt/test",
        &evidence,
        Some(thread.clone()),
        replay,
    );
    assert_eq!(target.as_deref(), Some(url));
    assert_eq!(delta, context::render_prompt(&incoming));
    assert!(!delta.contains("old-private"));
    let (switched, target) = plan_compact_provider_send(
        "metaai",
        "metaai/test",
        &evidence,
        Some(thread.clone()),
        replay,
    );
    assert_eq!(target, None);
    assert!(switched.contains("Provider: metaai"));
    assert!(switched.ends_with(replay));
    let mut stale = thread.clone();
    stale.synced_through_message_id = Some("newer-transcript-marker".into());
    let (retried, target) =
        plan_compact_provider_send("chatgpt", "chatgpt/test", &evidence, Some(stale), replay);
    assert_eq!(target, None);
    assert!(retried.contains("Provider: chatgpt"));
    assert!(retried.ends_with(replay));
    let over_budget = DispatchEvidence::from_history(&history, &incoming, 0);
    let (bounded, target) = plan_compact_provider_send(
        "chatgpt",
        "chatgpt/test",
        &over_budget,
        Some(thread),
        replay,
    );
    assert_eq!(target, None);
    assert_eq!(bounded, retried);
}

#[cfg(test)]
#[test]
fn ineligible_thread_never_computes_transcript_marker() {
    let valid = ProviderThread {
        conversation_id: "marker-fixture".to_owned(),
        provider: "chatgpt".to_owned(),
        thread_url: "https://chatgpt.com/c/synthetic-marker".to_owned(),
        synced_through_message_id: Some("saved".to_owned()),
        model: Some("chatgpt/test".to_owned()),
        updated_at: 0,
    };
    let mut wrong_provider = valid.clone();
    wrong_provider.provider = "metaai".to_owned();
    let mut wrong_model = valid.clone();
    wrong_model.model = Some("chatgpt/other".to_owned());
    let mut wrong_url = valid.clone();
    wrong_url.thread_url = "https://example.com/c/synthetic-marker".to_owned();
    let mut missing_marker = valid.clone();
    missing_marker.synced_through_message_id = None;
    let mut empty_marker = valid.clone();
    empty_marker.synced_through_message_id = Some(String::new());
    for thread in [
        None,
        Some(&wrong_provider),
        Some(&wrong_model),
        Some(&wrong_url),
        Some(&missing_marker),
        Some(&empty_marker),
    ] {
        assert!(
            eligible_thread_state("chatgpt", "chatgpt/test", thread, || {
                panic!("ineligible candidate must not hash history")
            })
            .is_none()
        );
    }
    let state = eligible_thread_state("chatgpt", "chatgpt/test", Some(&valid), || {
        "computed".to_owned()
    })
    .unwrap();
    assert_eq!(state.synced_through_message_id.as_deref(), Some("saved"));
    assert_eq!(state.last_stored_message_id.as_deref(), Some("computed"));
}

impl ChatService {
    pub fn new(backend: Arc<dyn ChatBackend>) -> Self {
        Self { backend }
    }
    pub async fn models(
        &self,
        provider: crate::chat_backend::ProviderId,
    ) -> std::result::Result<Vec<String>, GatewayError> {
        self.backend.models(provider).await
    }

    pub(crate) fn requires_execution_receipt(&self, provider: &str) -> bool {
        self.backend.requires_execution_receipt(provider)
    }

    #[allow(dead_code)] // Compatibility for callers that do not consume thread evidence.
    pub async fn stream(
        &self,
        request: BackendRequest,
    ) -> std::result::Result<mpsc::Receiver<Result<ChatEvent, GatewayError>>, GatewayError> {
        let backend_id = self.backend.id();
        let capabilities = self.backend.capabilities();
        tracing::debug!(
            backend = backend_id.as_str(),
            streaming = capabilities.streaming,
            model_selection = capabilities.model_selection,
            system_role = capabilities.system_role,
            addressable_threads = capabilities.addressable_threads,
            "executing request through chat backend"
        );
        self.backend.send_stream(request).await
    }

    /// A backend may stall *before* it returns a stream receiver (for example
    /// while its command queue is saturated). Bound admission as well as event
    /// collection; dropping the pending future cancels the admission attempt.
    #[allow(dead_code)] // Compatibility for callers that do not consume thread evidence.
    pub async fn stream_with_timeout(
        &self,
        request: BackendRequest,
        max_wait: Duration,
    ) -> std::result::Result<mpsc::Receiver<Result<ChatEvent, GatewayError>>, GatewayError> {
        match tokio::time::timeout(max_wait, self.stream(request)).await {
            Ok(result) => result,
            Err(_) => Err(GatewayError::timeout("provider submission timed out")),
        }
    }

    pub(crate) async fn observed_stream_with_timeout(
        &self,
        request: BackendRequest,
        max_wait: Duration,
        correlation: Option<crate::chat_backend::AttemptCorrelation>,
    ) -> std::result::Result<ObservedChatStream, GatewayError> {
        let backend_id = self.backend.id();
        let capabilities = self.backend.capabilities();
        tracing::debug!(
            backend = backend_id.as_str(),
            streaming = capabilities.streaming,
            model_selection = capabilities.model_selection,
            system_role = capabilities.system_role,
            addressable_threads = capabilities.addressable_threads,
            "executing request through chat backend"
        );
        match tokio::time::timeout(
            max_wait,
            self.backend.send_stream_correlated(request, correlation),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(GatewayError::timeout("provider submission timed out")),
        }
    }

    /// Consume a provider stream for a non-SSE response using the same event
    /// semantics as the streaming path. The caller supplies the attempt start
    /// instant so TTFT includes backend startup and first-event wait.
    #[cfg(test)] // Unbounded collection is retained only for isolated reducer tests.
    pub async fn collect(
        &self,
        events: mpsc::Receiver<Result<ChatEvent, GatewayError>>,
        attempt_started: Instant,
    ) -> CollectedResponse {
        self.collect_inner(events, attempt_started, None, None, None)
            .await
    }

    /// Deadline-bound collection without a diagnostic record for reducer tests.
    #[cfg(test)]
    pub async fn collect_with_timeout(
        &self,
        events: mpsc::Receiver<Result<ChatEvent, GatewayError>>,
        attempt_started: Instant,
        max_wait: Duration,
    ) -> CollectedResponse {
        self.collect_inner(events, attempt_started, Some(max_wait), None, None)
            .await
    }

    /// Same reducer, absolute deadline and idle cutoff as production JSON
    /// collection, without attempt diagnostics (used for follow-ups, #1951).
    pub(crate) async fn collect_with_idle_timeout(
        &self,
        events: mpsc::Receiver<Result<ChatEvent, GatewayError>>,
        attempt_started: Instant,
        max_wait: Duration,
        idle: Duration,
    ) -> CollectedResponse {
        self.collect_inner(events, attempt_started, Some(max_wait), Some(idle), None)
            .await
    }

    /// Production JSON collection uses the same reducer and absolute deadline,
    /// plus an idle cutoff once content starts flowing (see ProgressDeadline).
    /// Dropping the consumer closes its receiver; this is not worker cleanup proof.
    pub(crate) async fn collect_with_timeout_observed(
        &self,
        events: mpsc::Receiver<Result<ChatEvent, GatewayError>>,
        attempt_started: Instant,
        max_wait: Duration,
        idle: Duration,
        diagnostics: &mut AttemptDiagnostics,
    ) -> CollectedResponse {
        self.collect_inner(
            events,
            attempt_started,
            Some(max_wait),
            Some(idle),
            Some(diagnostics),
        )
        .await
    }

    async fn collect_inner(
        &self,
        mut events: mpsc::Receiver<Result<ChatEvent, GatewayError>>,
        attempt_started: Instant,
        max_wait: Option<Duration>,
        idle: Option<Duration>,
        mut diagnostics: Option<&mut AttemptDiagnostics>,
    ) -> CollectedResponse {
        let mut accumulator = ResponseAccumulator::new(attempt_started);
        let absolute = max_wait.map(|budget| completion_deadline(attempt_started, budget));
        let mut progress =
            absolute.map(|absolute| ProgressDeadline::new(absolute, idle.unwrap_or(Duration::MAX)));
        loop {
            let next = if let Some(deadline) = absolute {
                let current = progress
                    .as_ref()
                    .map(ProgressDeadline::deadline)
                    .unwrap_or(deadline);
                recv_with_deadline(&mut events, current, diagnostics.as_deref_mut()).await
            } else {
                let next = events.recv().await;
                if let (Some(observed), Some(event)) = (diagnostics.as_deref_mut(), next.as_ref()) {
                    observed.observe(event);
                }
                next
            };
            let Some(item) = next else {
                break;
            };
            let update = accumulator.push(item);
            // Empty non-terminal deltas are provider keepalives: page churn
            // with nothing safe to emit yet. They reset the stall cutoff
            // like content does, carry nothing, and persist nothing. Only
            // the provider loop sends them, and only after real content
            // (channel order), so the idle cutoff still arms on content.
            if let StreamUpdate::Delta(_) | StreamUpdate::CompleteWithDelta(_) = &update {
                if let Some(tracker) = progress.as_mut() {
                    tracker.note_progress();
                }
            }
            if !matches!(update, StreamUpdate::Delta(_)) {
                break;
            }
        }
        let collected = accumulator.finish();
        if let Some(observed) = diagnostics {
            observed.reducer_finished();
        }
        collected
    }
}

#[cfg(test)]
mod tests {
    use super::ChatService;
    use crate::chat_backend::{
        test_support::{ScriptedBackend, ScriptedSend},
        BackendRequest, ChatBackend, ChatEvent, GatewayError, GatewayErrorKind, ProviderId,
    };
    use anyhow::Result;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    #[test]
    fn progress_deadline_arms_idle_only_after_first_content() {
        use super::ProgressDeadline;
        use std::time::Duration;
        let now = tokio::time::Instant::now();
        let absolute = now + Duration::from_secs(120);
        let tracker = ProgressDeadline::new(absolute, Duration::from_secs(15));
        // Slow first bytes never trip the idle cutoff.
        assert_eq!(tracker.deadline(), absolute);
    }

    #[test]
    fn progress_deadline_tightens_to_last_content_plus_idle() {
        use super::ProgressDeadline;
        use std::time::Duration;
        let now = tokio::time::Instant::now();
        let absolute = now + Duration::from_secs(300);
        // Zero margin keeps the arithmetic exact; production adds
        // STALL_CUTOFF_MARGIN so the worker fallback always wins first.
        let mut tracker =
            ProgressDeadline::with_margin(absolute, Duration::from_secs(15), Duration::ZERO);
        tracker.note_progress();
        let deadline = tracker.deadline();
        assert!(deadline < absolute);
        // The cutoff sits ~15s after the noted progress, far below the cap.
        assert!(deadline > now + Duration::from_secs(14));
        assert!(deadline <= now + Duration::from_secs(16));
    }

    #[test]
    fn progress_deadline_margin_keeps_worker_fallback_first() {
        use super::{ProgressDeadline, STALL_CUTOFF_MARGIN};
        use std::time::Duration;
        assert!(STALL_CUTOFF_MARGIN >= Duration::from_secs(30));
        let now = tokio::time::Instant::now();
        let absolute = now + Duration::from_secs(300);
        let mut tracker = ProgressDeadline::new(absolute, Duration::from_secs(15));
        tracker.note_progress();
        let deadline = tracker.deadline();
        // Production cutoff lands ~45s after progress: the worker's own
        // ~15s stable-text fallback must win healthy responses first.
        assert!(deadline > now + Duration::from_secs(44));
        assert!(deadline <= now + Duration::from_secs(46));
        assert!(deadline < absolute);
    }

    #[test]
    fn progress_deadline_lets_an_arriving_answer_finish_past_the_cap() {
        // #1937: ChatGPT Thinking delivered its first content 6 s before a
        // 150 s cap; the cap must not discard an answer that is arriving.
        use super::ProgressDeadline;
        use std::time::Duration;
        let now = tokio::time::Instant::now();
        let absolute = now + Duration::from_secs(6);
        let mut tracker =
            ProgressDeadline::with_margin(absolute, Duration::from_secs(15), Duration::ZERO);
        assert_eq!(
            tracker.deadline(),
            absolute,
            "no content yet: the cap decides"
        );
        tracker.note_progress();
        let deadline = tracker.deadline();
        assert!(deadline > absolute);
        assert!(deadline <= absolute + Duration::from_secs(15));
        assert!(deadline > now + Duration::from_secs(14));
    }

    #[test]
    fn progress_deadline_overflow_falls_back_to_absolute_cap() {
        use super::ProgressDeadline;
        use std::time::Duration;
        let now = tokio::time::Instant::now();
        let absolute = now + Duration::from_secs(120);
        let mut tracker = ProgressDeadline::new(absolute, Duration::MAX);
        tracker.note_progress();
        assert_eq!(tracker.deadline(), absolute);
    }

    #[tokio::test]
    async fn stalled_stream_fails_on_idle_without_burning_full_timeout() {
        use super::AttemptTransport;
        // One partial delta, then silence with the sender held open: the
        // 120s absolute cap must not decide. Production adds a 30s margin so
        // the worker fallback wins healthy responses first; the cutoff lands
        // ~30s after the stall instead of at the 120s cap.
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok(ChatEvent {
            content: "partial".to_owned(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        let now = std::time::Instant::now();
        let mut diagnostics = super::AttemptDiagnostics::new(
            uuid::Uuid::new_v4().to_string(),
            "test-provider".to_owned(),
            now,
            AttemptTransport::Json,
        );
        let collected = ChatService::new(Arc::new(FakeBackend))
            .collect_with_timeout_observed(
                rx,
                now,
                std::time::Duration::from_secs(120),
                std::time::Duration::from_millis(200),
                &mut diagnostics,
            )
            .await;
        drop(tx);
        assert!(collected.error.is_some());
        assert_eq!(collected.content, "partial");
        assert!(
            now.elapsed() < std::time::Duration::from_secs(60),
            "idle cutoff must fire far before the absolute cap"
        );
    }

    #[test]
    fn context_egress_is_checked_for_both_classes_before_admission() {
        let policy = crate::memory_egress::MemoryEgressPolicy::from_allowlist("")
            .expect("empty personal-memory allowlist is valid");
        assert!(super::authorize_candidate_context(&policy, "chatgpt").is_ok());
        assert!(super::authorize_candidate_context(&policy, "claude").is_ok());
        assert!(super::authorize_candidate_context(&policy, "unknown-provider").is_err());
    }

    #[test]
    fn admission_errors_preserve_typed_auth_state_and_retryable_worker_liveness() {
        let sessions = crate::provider_state::ProviderSessionRegistry::default();
        let metrics = crate::metrics::MetricsRegistry::default();
        let provider = "chatgpt";
        sessions.record_success(provider);
        let now = std::time::Instant::now();
        let mut diagnostics = super::AttemptDiagnostics::new(
            uuid::Uuid::new_v4().to_string(),
            provider.to_owned(),
            now,
            super::AttemptTransport::Json,
        );
        super::record_backend_admission_error(
            &sessions,
            &metrics,
            &mut diagnostics,
            &GatewayError::backend_unavailable("synthetic worker failure"),
            0,
            now,
            now,
        );
        assert_eq!(
            sessions.status(provider).state,
            crate::provider_state::ProviderSessionState::Ready
        );
        super::record_backend_admission_error(
            &sessions,
            &metrics,
            &mut diagnostics,
            &GatewayError::session_expired("synthetic expired session"),
            0,
            now,
            now,
        );
        assert_eq!(
            sessions.status(provider).state,
            crate::provider_state::ProviderSessionState::NeedsLogin
        );
    }

    fn scripted_request() -> BackendRequest {
        BackendRequest {
            provider: ProviderId::new("chatgpt").unwrap(),
            prompt: "fixture prompt".to_owned(),
            model: "test-model".to_owned(),
            has_history: false,
            thread_url: None,
        }
    }

    #[tokio::test]
    async fn delayed_backend_admission_times_out_and_next_request_can_succeed() {
        let service = ChatService::new(Arc::new(ScriptedBackend::new(vec![
            ScriptedSend::DelayAdmission(std::time::Duration::from_secs(2), vec![]),
            ScriptedSend::Events(vec![Ok(ChatEvent {
                content: "recovered".into(),
                done: true,
                provider_tool_calls: 0,
            })]),
        ])));
        let error = match service
            .stream_with_timeout(scripted_request(), std::time::Duration::from_millis(20))
            .await
        {
            Ok(_) => panic!("delayed admission must not hold the caller indefinitely"),
            Err(error) => error,
        };
        assert_eq!(error.kind, GatewayErrorKind::Timeout);
        assert!(error.is_retryable());
        let rx = service
            .stream_with_timeout(scripted_request(), std::time::Duration::from_secs(1))
            .await
            .expect("subsequent request must still be admitted");
        let result = service
            .collect_with_timeout(
                rx,
                std::time::Instant::now(),
                std::time::Duration::from_secs(1),
            )
            .await;
        assert_eq!(result.content, "recovered");
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn scriptable_backend_distinguishes_admission_rejection_and_midstream_failure() {
        let service = ChatService::new(Arc::new(ScriptedBackend::new(vec![
            ScriptedSend::Reject(GatewayError::provider_busy("provider occupied")),
            ScriptedSend::Events(vec![
                Ok(ChatEvent {
                    content: "partial answer".into(),
                    done: false,
                    provider_tool_calls: 0,
                }),
                Err(GatewayError::provider_failure("provider disconnected")),
            ]),
        ])));

        let rejected = match service.stream(scripted_request()).await {
            Ok(_) => panic!("busy admission must fail before a stream exists"),
            Err(error) => error,
        };
        assert_eq!(rejected.kind, GatewayErrorKind::ProviderBusy);
        assert!(rejected.is_retryable());

        let response = service
            .stream(scripted_request())
            .await
            .expect("second scripted send starts");
        let collected = service.collect(response, std::time::Instant::now()).await;
        assert_eq!(collected.content, "partial answer");
        assert_eq!(
            collected.error.unwrap().kind,
            GatewayErrorKind::ProviderFailure
        );
    }

    #[tokio::test]
    async fn scriptable_backend_models_delayed_content_and_idle_cancellation() {
        use std::time::Duration;
        use tokio::sync::oneshot;
        let (cancelled_tx, cancelled_rx) = oneshot::channel();
        let service = ChatService::new(Arc::new(ScriptedBackend::new(vec![
            ScriptedSend::Delay(
                Duration::from_millis(40),
                vec![
                    Ok(ChatEvent {
                        content: "delayed".into(),
                        done: false,
                        provider_tool_calls: 0,
                    }),
                    Ok(ChatEvent {
                        content: String::new(),
                        done: true,
                        provider_tool_calls: 0,
                    }),
                ],
            ),
            ScriptedSend::Hold(cancelled_tx),
        ])));

        let mut delayed = service.stream(scripted_request()).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(5), delayed.recv())
                .await
                .is_err(),
            "delayed first content should not be mistaken for immediate completion"
        );
        let first = tokio::time::timeout(Duration::from_secs(1), delayed.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.content, "delayed");
        assert!(!first.done);
        assert!(delayed.recv().await.unwrap().unwrap().done);
        drop(delayed);

        let idle = service.stream(scripted_request()).await.unwrap();
        drop(idle);
        tokio::time::timeout(Duration::from_secs(1), cancelled_rx)
            .await
            .expect("dropping an idle provider stream must cancel the sender")
            .expect("scripted sender should observe cancellation");
    }

    struct FakeBackend;

    #[async_trait::async_trait]
    impl ChatBackend for FakeBackend {
        async fn models(
            &self,
            _provider: crate::chat_backend::ProviderId,
        ) -> std::result::Result<Vec<String>, GatewayError> {
            Ok(vec!["test-model".to_owned()])
        }

        async fn send_stream(
            &self,
            request: BackendRequest,
        ) -> std::result::Result<mpsc::Receiver<Result<ChatEvent, GatewayError>>, GatewayError>
        {
            let (tx, rx) = mpsc::channel(2);
            tx.send(Ok(ChatEvent {
                content: format!("{}:{}", request.provider.as_str(), request.prompt),
                done: false,
                provider_tool_calls: 0,
            }))
            .await
            .expect("test receiver remains open");
            tx.send(Ok(ChatEvent {
                content: String::new(),
                done: true,
                provider_tool_calls: 0,
            }))
            .await
            .expect("test receiver remains open");
            Ok(rx)
        }
    }

    #[tokio::test]
    async fn streaming_deadline_returns_typed_error_after_first_content() {
        use super::{recv_with_deadline, ResponseAccumulator, StreamUpdate};
        let (sender, mut receiver) = mpsc::channel(2);
        let started = std::time::Instant::now();
        sender
            .send(Ok(ChatEvent {
                content: "partial stream".to_owned(),
                done: false,
                provider_tool_calls: 0,
            }))
            .await
            .unwrap();
        let deadline =
            tokio::time::Instant::from_std(started) + std::time::Duration::from_millis(15);
        let mut accumulator = ResponseAccumulator::new(started);
        let first = recv_with_deadline(&mut receiver, deadline, None)
            .await
            .unwrap();
        assert_eq!(
            accumulator.push(first),
            StreamUpdate::Delta("partial stream".to_owned())
        );
        let timeout = recv_with_deadline(&mut receiver, deadline, None)
            .await
            .unwrap();
        assert_eq!(accumulator.push(timeout), StreamUpdate::Failed);
        let collected = accumulator.finish();
        assert_eq!(collected.content, "partial stream");
        assert_eq!(
            collected.error.as_ref().unwrap().kind,
            crate::chat_backend::GatewayErrorKind::Timeout
        );
        drop(receiver);
        assert!(sender.is_closed());
    }

    #[tokio::test]
    async fn collect_deadline_rejects_silent_open_backend_and_cancels_receiver() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let (sender, rx) = mpsc::channel(2);
        let result = service
            .collect_with_timeout(
                rx,
                std::time::Instant::now(),
                std::time::Duration::from_millis(15),
            )
            .await;
        assert!(result.content.is_empty());
        assert_eq!(
            result.error.as_ref().unwrap().kind,
            crate::chat_backend::GatewayErrorKind::Timeout
        );
        assert!(
            sender.is_closed(),
            "timed-out receiver should cancel producer"
        );
    }

    #[tokio::test]
    async fn collect_deadline_preserves_partial_content_as_failed_not_committable() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let (sender, rx) = mpsc::channel(2);
        sender
            .send(Ok(ChatEvent {
                content: "partial answer".to_owned(),
                done: false,
                provider_tool_calls: 0,
            }))
            .await
            .unwrap();
        let result = service
            .collect_with_timeout(
                rx,
                std::time::Instant::now(),
                std::time::Duration::from_millis(15),
            )
            .await;
        assert_eq!(result.content, "partial answer");
        assert_eq!(
            result.error.as_ref().unwrap().kind,
            crate::chat_backend::GatewayErrorKind::Timeout
        );
        assert!(sender.is_closed(), "partial timeout should cancel producer");
    }

    #[tokio::test]
    async fn collect_deadline_allows_prompt_terminal_completion() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let (sender, rx) = mpsc::channel(2);
        sender
            .send(Ok(ChatEvent {
                content: "complete".to_owned(),
                done: false,
                provider_tool_calls: 0,
            }))
            .await
            .unwrap();
        sender
            .send(Ok(ChatEvent {
                content: String::new(),
                done: true,
                provider_tool_calls: 0,
            }))
            .await
            .unwrap();
        let result = service
            .collect_with_timeout(
                rx,
                std::time::Instant::now(),
                std::time::Duration::from_secs(2),
            )
            .await;
        assert_eq!(result.content, "complete");
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn service_forwards_prepared_request_to_injected_backend() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let mut events = service
            .stream(BackendRequest {
                provider: ProviderId::new("claude").unwrap(),
                prompt: "test prompt".to_owned(),
                model: "test-model".to_owned(),
                has_history: true,
                thread_url: Some("https://provider.invalid/thread/1".to_owned()),
            })
            .await
            .expect("fake backend should accept the request");
        let event = events.recv().await.unwrap().unwrap();
        assert_eq!(event.content, "claude:test prompt");
        assert!(!event.done);
        assert!(events.recv().await.unwrap().unwrap().done);
        assert!(events.recv().await.is_none());
    }

    #[tokio::test]
    async fn collect_aggregates_until_done_and_records_first_event_latency() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let events = service
            .stream(BackendRequest {
                provider: ProviderId::new("claude").unwrap(),
                prompt: "hello".to_owned(),
                model: "test-model".to_owned(),
                has_history: false,
                thread_url: None,
            })
            .await
            .unwrap();
        let collected = service.collect(events, std::time::Instant::now()).await;
        assert_eq!(collected.content, "claude:hello");
        assert!(collected.error.is_none());
        assert!(collected.first_event_elapsed.is_some());
    }

    #[tokio::test]
    async fn collect_does_not_count_empty_chunks_as_first_content() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let (tx, rx) = mpsc::channel(2);
        tx.send(Ok(ChatEvent {
            content: String::new(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        tx.send(Ok(ChatEvent {
            content: String::new(),
            done: true,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();

        let collected = service.collect(rx, std::time::Instant::now()).await;
        assert!(collected.content.is_empty());
        assert_eq!(
            collected.error.unwrap().message,
            super::EMPTY_PROVIDER_RESPONSE,
            "an empty terminal event must not commit a successful JSON turn"
        );
        assert!(
            collected.first_event_elapsed.is_none(),
            "empty heartbeat events must not be reported as TTFT"
        );
    }

    #[tokio::test]
    async fn collect_starts_ttft_at_first_non_empty_content_after_heartbeats() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let (tx, rx) = mpsc::channel(3);
        tx.send(Ok(ChatEvent {
            content: String::new(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        tx.send(Ok(ChatEvent {
            content: "answer".to_owned(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        tx.send(Ok(ChatEvent {
            content: String::new(),
            done: true,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();

        let collected = service.collect(rx, std::time::Instant::now()).await;
        assert_eq!(collected.content, "answer");
        assert!(
            collected.first_event_elapsed.is_some(),
            "the first non-empty content event must establish TTFT"
        );
    }

    #[tokio::test]
    async fn collect_preserves_partial_content_but_reports_terminal_error() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let (tx, rx) = mpsc::channel(2);
        tx.send(Ok(ChatEvent {
            content: "partial".into(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        tx.send(Err(GatewayError::provider_failure("upstream failed")))
            .await
            .unwrap();
        let collected = service.collect(rx, std::time::Instant::now()).await;
        assert_eq!(collected.content, "partial");
        assert_eq!(collected.error.unwrap().message, "upstream failed");
    }

    #[tokio::test]
    async fn collect_rejects_closed_stream_without_terminal_completion() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let (tx, rx) = mpsc::channel(1);
        tx.send(Ok(ChatEvent {
            content: "partial answer".into(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        drop(tx);

        let collected = service.collect(rx, std::time::Instant::now()).await;
        assert_eq!(collected.content, "partial answer");
        let error = collected.error.expect("missing terminal event must fail");
        assert!(error.message.contains("closed before terminal completion"));
    }

    #[tokio::test]
    async fn same_reducer_drives_json_collection_and_sse_success() {
        use super::{ResponseAccumulator, StreamUpdate};
        let start = std::time::Instant::now();
        let scripted = vec![
            Ok(ChatEvent {
                content: String::new(),
                done: false,
                provider_tool_calls: 0,
            }),
            Ok(ChatEvent {
                content: "first".to_owned(),
                done: false,
                provider_tool_calls: 0,
            }),
            Ok(ChatEvent {
                content: " second".to_owned(),
                done: false,
                provider_tool_calls: 0,
            }),
            Ok(ChatEvent {
                content: String::new(),
                done: true,
                provider_tool_calls: 0,
            }),
        ];
        let (tx, rx) = mpsc::channel(8);
        for item in scripted.iter().cloned() {
            tx.send(item).await.unwrap();
        }
        drop(tx);
        let json = ChatService::new(Arc::new(FakeBackend))
            .collect(rx, start)
            .await;
        let mut sse = ResponseAccumulator::new(start);
        let emitted: Vec<StreamUpdate> = scripted.into_iter().map(|item| sse.push(item)).collect();
        assert_eq!(
            emitted,
            vec![
                StreamUpdate::Delta(String::new()),
                StreamUpdate::Delta("first".to_owned()),
                StreamUpdate::Delta(" second".to_owned()),
                StreamUpdate::Complete,
            ]
        );
        let streamed = sse.finish();
        assert_eq!(streamed.content, json.content);
        assert!(streamed.error.is_none());
        assert!(json.error.is_none());
        assert!(streamed.first_event_elapsed.is_some());
        assert!(json.first_event_elapsed.is_some());
    }

    #[tokio::test]
    async fn terminal_content_is_not_lost_in_json_or_sse() {
        use super::{ResponseAccumulator, StreamUpdate};

        for (events, expected) in [
            (
                vec![ChatEvent {
                    content: "only terminal content".to_owned(),
                    done: true,
                    provider_tool_calls: 0,
                }],
                "only terminal content",
            ),
            (
                vec![
                    ChatEvent {
                        content: "first".to_owned(),
                        done: false,
                        provider_tool_calls: 0,
                    },
                    ChatEvent {
                        content: " final".to_owned(),
                        done: true,
                        provider_tool_calls: 0,
                    },
                ],
                "first final",
            ),
        ] {
            let started = std::time::Instant::now();
            let (tx, rx) = mpsc::channel(4);
            for event in &events {
                tx.send(Ok(event.clone())).await.unwrap();
            }
            drop(tx);
            let json = ChatService::new(Arc::new(FakeBackend))
                .collect(rx, started)
                .await;

            let mut sse = ResponseAccumulator::new(started);
            let updates: Vec<_> = events
                .into_iter()
                .map(|event| sse.push(Ok(event)))
                .collect();
            assert!(matches!(
                updates.last(),
                Some(StreamUpdate::CompleteWithDelta(_))
            ));
            let streamed = sse.finish();
            assert_eq!(json.content, expected);
            assert_eq!(streamed.content, expected);
            assert!(json.error.is_none());
            assert!(streamed.error.is_none());
            assert!(json.first_event_elapsed.is_some());
            assert!(streamed.first_event_elapsed.is_some());
        }
    }

    #[tokio::test]
    async fn same_reducer_fails_closed_for_midstream_error_and_channel_close() {
        use super::{ResponseAccumulator, StreamUpdate, INCOMPLETE_PROVIDER_STREAM};
        for missing_done in [true, false] {
            let start = std::time::Instant::now();
            let mut scripted = vec![Ok(ChatEvent {
                content: "partial".to_owned(),
                done: false,
                provider_tool_calls: 0,
            })];
            if !missing_done {
                scripted.push(Err(GatewayError::provider_failure("backend failure")));
            }
            let (tx, rx) = mpsc::channel(8);
            for item in scripted.iter().cloned() {
                tx.send(item).await.unwrap();
            }
            drop(tx);
            let json = ChatService::new(Arc::new(FakeBackend))
                .collect(rx, start)
                .await;
            let mut sse = ResponseAccumulator::new(start);
            let last = scripted.into_iter().map(|item| sse.push(item)).last();
            assert_eq!(
                last,
                Some(if missing_done {
                    StreamUpdate::Delta("partial".to_owned())
                } else {
                    StreamUpdate::Failed
                })
            );
            let streamed = sse.finish();
            assert_eq!(streamed.content, "partial");
            assert_eq!(streamed.content, json.content);
            assert_eq!(streamed.error, json.error);
            assert_eq!(
                streamed.error.unwrap().message,
                if missing_done {
                    INCOMPLETE_PROVIDER_STREAM
                } else {
                    "backend failure"
                }
            );
        }
    }

    #[tokio::test]
    async fn collect_treats_done_as_terminal_and_ignores_later_events() {
        let service = ChatService::new(Arc::new(FakeBackend));
        let (tx, rx) = mpsc::channel(3);
        tx.send(Ok(ChatEvent {
            content: "answer".into(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        tx.send(Ok(ChatEvent {
            content: String::new(),
            done: true,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        tx.send(Ok(ChatEvent {
            content: "must-not-append".into(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        let collected = service.collect(rx, std::time::Instant::now()).await;
        assert_eq!(collected.content, "answer");
        assert!(collected.error.is_none());
    }
}

/// First meaningful event observed while starting a provider stream.
///
/// Empty non-terminal chunks are ignored; a terminal event without content is
/// distinct from a closed channel and from an upstream error so the router can
/// preserve its existing pre-output failover behavior.
#[derive(Debug)]
pub enum FirstEvent {
    Chunk(ChatEvent),
    EmptyCompletion,
    Error(GatewayError),
    Closed,
    Timeout,
}

/// Keep first-event failure semantics within the transport-independent
/// service. The HTTP handler records each classified failure once and
/// preserves the typed auth/challenge error when an upstream event carried it.
/// Empty terminal events, closed streams and timeouts remain distinct failover
/// reasons, without interpreting untrusted provider response text.
pub(crate) fn classify_initial_stream_event(
    first: FirstEvent,
) -> std::result::Result<ChatEvent, (String, Option<GatewayError>)> {
    match first {
        FirstEvent::Chunk(chunk) => Ok(chunk),
        FirstEvent::EmptyCompletion => Err((
            "provider completed without output before stream started".to_owned(),
            None,
        )),
        FirstEvent::Error(error) => Err((error.to_string(), Some(error))),
        FirstEvent::Closed => Err((
            "provider stream closed before first output".to_owned(),
            None,
        )),
        FirstEvent::Timeout => Err(("provider timed out before first output".to_owned(), None)),
    }
}

pub(crate) fn usable_initial_stream_chunk(content: &str, _done: bool) -> bool {
    // A provider may send its complete response in one terminal event. Treat
    // nonempty final content as the first meaningful chunk, not an empty reply.
    !content.is_empty()
}

/// Wait for the first meaningful event without allowing an empty stream to
/// stall provider failover indefinitely.
pub async fn first_event(
    rx: &mut mpsc::Receiver<Result<ChatEvent, GatewayError>>,
    timeout: Duration,
) -> FirstEvent {
    match tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await {
                Some(Ok(chunk)) if usable_initial_stream_chunk(&chunk.content, chunk.done) => {
                    break Some(Ok(chunk));
                }
                Some(Ok(chunk)) if chunk.done => break Some(Ok(chunk)),
                Some(Ok(_empty_chunk)) => continue,
                Some(Err(error)) => break Some(Err(error)),
                None => break None,
            }
        }
    })
    .await
    {
        Ok(Some(Ok(chunk))) if usable_initial_stream_chunk(&chunk.content, chunk.done) => {
            FirstEvent::Chunk(chunk)
        }
        Ok(Some(Ok(_))) => FirstEvent::EmptyCompletion,
        Ok(Some(Err(error))) => FirstEvent::Error(error),
        Ok(None) => FirstEvent::Closed,
        Err(_) => FirstEvent::Timeout,
    }
}

#[cfg(test)]
mod first_event_tests {
    use super::{first_event, FirstEvent};
    use crate::chat_backend::{ChatEvent, GatewayError};
    use anyhow::Result;
    use std::time::Duration;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn first_event_skips_empty_chunks_and_returns_first_content() {
        let (tx, mut rx) = mpsc::channel(3);
        tx.send(Ok(ChatEvent {
            content: String::new(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        tx.send(Ok(ChatEvent {
            content: "answer".into(),
            done: false,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        let event = first_event(&mut rx, Duration::from_secs(1)).await;
        assert!(matches!(event, FirstEvent::Chunk(chunk) if chunk.content == "answer"));
    }

    #[tokio::test]
    async fn terminal_event_with_content_is_a_valid_first_stream_chunk() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Ok(ChatEvent {
            content: "complete answer".into(),
            done: true,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();

        let event = first_event(&mut rx, Duration::from_secs(1)).await;
        assert!(matches!(
            event,
            FirstEvent::Chunk(chunk) if chunk.done && chunk.content == "complete answer"
        ));
    }

    #[tokio::test]
    async fn first_event_distinguishes_empty_completion_from_closed_stream() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Ok(ChatEvent {
            content: String::new(),
            done: true,
            provider_tool_calls: 0,
        }))
        .await
        .unwrap();
        assert!(matches!(
            first_event(&mut rx, Duration::from_secs(1)).await,
            FirstEvent::EmptyCompletion
        ));
        drop(tx);
        assert!(matches!(
            first_event(&mut rx, Duration::from_secs(1)).await,
            FirstEvent::Closed
        ));
    }

    #[tokio::test]
    async fn first_event_preserves_backend_error() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Err(GatewayError::provider_failure("upstream failed")))
            .await
            .unwrap();
        assert!(
            matches!(first_event(&mut rx, Duration::from_secs(1)).await, FirstEvent::Error(error) if error.message == "upstream failed")
        );
    }

    #[tokio::test]
    async fn first_event_times_out_when_provider_never_emits() {
        let (_tx, mut rx) = mpsc::channel::<Result<ChatEvent, GatewayError>>(1);
        assert!(matches!(
            first_event(&mut rx, Duration::from_millis(1)).await,
            FirstEvent::Timeout
        ));
    }
}

#[cfg(test)]
mod delta_admission_identity_tests {
    use super::*;

    #[tokio::test]
    async fn candidate_rejects_stale_incarnation_before_consuming_current_delta() {
        let (_, state) =
            crate::real_chat_router_scripted_backend_tests::fixture(&["chatgpt"], vec![], None);
        let id = "delta-identity-fixture";
        let history = vec![
            ChatMessage {
                role: "user".to_owned(),
                content: "synthetic prior prompt".to_owned(),
            },
            ChatMessage {
                role: "assistant".to_owned(),
                content: "synthetic prior answer".to_owned(),
            },
        ];
        let mapping = ProviderThread {
            conversation_id: id.to_owned(),
            provider: "chatgpt".to_owned(),
            thread_url: "https://chatgpt.com/c/synthetic-identity".to_owned(),
            synced_through_message_id: Some(transcript_marker(&history)),
            model: Some("chatgpt/fake-model".to_owned()),
            updated_at: 1,
        };
        let seed = || {
            state
                .memory
                .store_turn_for_owner_with_tab_id(
                    "local",
                    id.to_owned(),
                    vec![history[0].clone()],
                    history[1].clone(),
                    "chatgpt".to_owned(),
                    None,
                )
                .unwrap();
            state
                .memory
                .upsert_provider_thread_for_owner("local", &mapping)
                .unwrap();
        };
        seed();
        let old = state
            .chat_store
            .clone()
            .build_context_snapshot_async("local".to_owned(), Some(id.to_owned()), vec![], 8000)
            .await
            .unwrap();
        assert!(state
            .memory
            .delete_conversation_for_owner("local", id)
            .unwrap());
        seed();
        let current = state
            .chat_store
            .clone()
            .build_context_snapshot_async("local".to_owned(), Some(id.to_owned()), vec![], 8000)
            .await
            .unwrap();
        assert_eq!(old.context.3, current.context.3);
        assert_ne!(old.identity, current.identity);

        let incoming = [ChatMessage {
            role: "user".to_owned(),
            content: "synthetic follow-up".to_owned(),
        }];
        let policy = memory_egress::MemoryEgressPolicy::from_allowlist("").unwrap();
        let _permit = state.pool.acquire("chatgpt").await.unwrap();
        for identity in [
            &old.identity,
            &crate::memory::AdmissionIdentity::ReadOnly,
            &crate::memory::AdmissionIdentity::Generated,
        ] {
            let result = prepare_candidate_prompt(CandidatePromptRequest {
                state: &state,
                owner_key_id: "local",
                conversation_id: Some(id),
                admission_identity: identity,
                provider: "chatgpt",
                model: "chatgpt/fake-model",
                dispatch_evidence: &DispatchEvidence::from_history(&old.context.3, &incoming, 8000),
                token_budget: 8000,
                replay_prompt: "synthetic replay",
                policy: &policy,
                personal_memory_items: &[],
            })
            .await;
            assert_eq!(result, Err(CandidatePromptError::ThreadSyncClaimFailed));
            assert_eq!(
                state
                    .memory
                    .get_provider_thread_for_owner("local", id, "chatgpt")
                    .unwrap(),
                Some(mapping.clone())
            );
        }
        let (_, url) = prepare_candidate_prompt(CandidatePromptRequest {
            state: &state,
            owner_key_id: "local",
            conversation_id: Some(id),
            admission_identity: &current.identity,
            provider: "chatgpt",
            model: "chatgpt/fake-model",
            dispatch_evidence: &DispatchEvidence::from_history(&current.context.3, &incoming, 8000),
            token_budget: 8000,
            replay_prompt: "synthetic replay",
            policy: &policy,
            personal_memory_items: &[],
        })
        .await
        .unwrap();
        assert_eq!(url.as_deref(), Some(mapping.thread_url.as_str()));
        assert!(state
            .memory
            .get_provider_thread_for_owner("local", id, "chatgpt")
            .unwrap()
            .unwrap()
            .synced_through_message_id
            .is_none());
    }
}

#[cfg(test)]
mod dispatch_memory_revalidation_tests {
    use super::*;

    async fn candidate_prompt(
        state: &AppState,
        owner: &str,
        provider: &str,
        policy: &memory_egress::MemoryEgressPolicy,
        cached: &[CachedPersonalMemoryItem],
    ) -> String {
        let _permit = state.pool.acquire(provider).await.unwrap();
        prepare_candidate_prompt(CandidatePromptRequest {
            state,
            owner_key_id: owner,
            conversation_id: None,
            admission_identity: &crate::memory::AdmissionIdentity::Generated,
            provider,
            model: "fake-model",
            dispatch_evidence: &DispatchEvidence::from_history(&[], &[], 7500),
            token_budget: 7500,
            replay_prompt: "synthetic current request",
            policy,
            personal_memory_items: cached,
        })
        .await
        .unwrap()
        .0
    }

    #[tokio::test]
    async fn admitted_candidates_revalidate_cached_memory_without_adding_new_facts() {
        let (_, state) = crate::real_chat_router_scripted_backend_tests::fixture(
            &["chatgpt", "claude", "metaai"],
            vec![],
            None,
        );
        let owner = "memory-dispatch-owner";
        let memory = &state.memory;
        memory.set_long_term_memory_enabled(owner, true).unwrap();
        memory
            .save_long_term_memory_item(owner, "keep", "KEEP_SENTINEL", None, 1.0, None)
            .unwrap();
        let deleted = memory
            .save_long_term_memory_item(owner, "delete", "DELETE_SENTINEL", None, 1.0, None)
            .unwrap();
        memory
            .save_long_term_memory_item(owner, "update", "OLD_SENTINEL", None, 1.0, None)
            .unwrap();
        memory
            .save_long_term_memory_item(owner, "expiry", "EXPIRY_SENTINEL", None, 1.0, None)
            .unwrap();
        let (cached, _) = budget_versioned_memory_items(
            memory.retrieve_versioned_memory_items(owner, 20).unwrap(),
            512,
        );
        assert_eq!(cached.len(), 4);
        let policy = memory_egress::MemoryEgressPolicy::from_allowlist("chatgpt,claude").unwrap();
        let original = candidate_prompt(&state, owner, "chatgpt", &policy, &cached).await;
        for sentinel in [
            "KEEP_SENTINEL",
            "DELETE_SENTINEL",
            "OLD_SENTINEL",
            "EXPIRY_SENTINEL",
        ] {
            assert!(original.contains(sentinel));
        }

        assert!(memory
            .delete_long_term_memory_item(owner, &deleted.id)
            .unwrap());
        memory
            .save_long_term_memory_item(owner, "update", "NEW_SENTINEL", None, 1.0, None)
            .unwrap();
        memory
            .save_long_term_memory_item(owner, "expiry", "EXPIRY_SENTINEL", None, 1.0, Some(0))
            .unwrap();
        memory
            .save_long_term_memory_item(owner, "new", "ADDED_SENTINEL", None, 1.0, None)
            .unwrap();
        let failover = candidate_prompt(&state, owner, "claude", &policy, &cached).await;
        assert!(failover.contains("KEEP_SENTINEL"));
        for sentinel in [
            "DELETE_SENTINEL",
            "OLD_SENTINEL",
            "NEW_SENTINEL",
            "EXPIRY_SENTINEL",
            "ADDED_SENTINEL",
        ] {
            assert!(!failover.contains(sentinel));
        }
        let denied = candidate_prompt(&state, owner, "metaai", &policy, &cached).await;
        assert!(!denied.contains("KEEP_SENTINEL"));
        let foreign = candidate_prompt(&state, "foreign", "claude", &policy, &cached).await;
        assert!(!foreign.contains("KEEP_SENTINEL"));
        memory.set_long_term_memory_enabled(owner, false).unwrap();
        let disabled = candidate_prompt(&state, owner, "chatgpt", &policy, &cached).await;
        assert!(!disabled.contains("KEEP_SENTINEL"));
        let baseline = candidate_prompt(&state, owner, "chatgpt", &policy, &[]).await;
        assert_eq!(disabled, baseline);
        memory.set_long_term_memory_enabled(owner, true).unwrap();
        let reenabled = candidate_prompt(&state, owner, "chatgpt", &policy, &cached).await;
        assert_eq!(reenabled, baseline);
    }

    #[tokio::test]
    async fn identical_memory_upsert_and_recreation_revoke_cached_versions() {
        let (_, state) = crate::real_chat_router_scripted_backend_tests::fixture(
            &["chatgpt", "claude"],
            vec![],
            None,
        );
        let owner = "memory-version-owner";
        let memory = &state.memory;
        memory.set_long_term_memory_enabled(owner, true).unwrap();
        let first = memory
            .save_long_term_memory_item(owner, "first", "FIRST_SENTINEL", None, 1.0, None)
            .unwrap();
        let second = memory
            .save_long_term_memory_item(owner, "second", "SECOND_SENTINEL", None, 1.0, None)
            .unwrap();
        memory
            .save_long_term_memory_item(owner, "keep", "KEEP_SENTINEL", None, 1.0, None)
            .unwrap();
        memory
            .store_turn_for_owner(
                owner,
                "memory-version-source".into(),
                vec![ChatMessage {
                    role: "user".into(),
                    content: "source".into(),
                }],
                ChatMessage {
                    role: "assistant".into(),
                    content: "reply".into(),
                },
                "chatgpt".into(),
                "tab".into(),
            )
            .unwrap();
        memory
            .save_long_term_memory_item(
                owner,
                "provenance",
                "PROVENANCE_SENTINEL",
                Some("memory-version-source"),
                1.0,
                None,
            )
            .unwrap();
        let (cached, _) = budget_versioned_memory_items(
            memory.retrieve_versioned_memory_items(owner, 20).unwrap(),
            512,
        );
        let policy = memory_egress::MemoryEgressPolicy::from_allowlist("chatgpt,claude").unwrap();
        let original = candidate_prompt(&state, owner, "chatgpt", &policy, &cached).await;
        assert!(original.contains("PROVENANCE_SENTINEL"));
        assert!(original.contains("FIRST_SENTINEL"));
        assert!(original.contains("SECOND_SENTINEL"));

        let updated = memory
            .save_long_term_memory_item(owner, "first", "FIRST_SENTINEL", None, 1.0, None)
            .unwrap();
        assert_eq!(updated.id, first.id);
        assert!(memory
            .delete_long_term_memory_item(owner, &second.id)
            .unwrap());
        let recreated = memory
            .save_long_term_memory_item(owner, "second", "SECOND_SENTINEL", None, 1.0, None)
            .unwrap();
        assert_ne!(recreated.id, second.id);
        assert!(memory
            .delete_conversation_for_owner(owner, "memory-version-source")
            .unwrap());

        let failover = candidate_prompt(&state, owner, "claude", &policy, &cached).await;
        assert!(!failover.contains("FIRST_SENTINEL"));
        assert!(!failover.contains("SECOND_SENTINEL"));
        assert!(!failover.contains("PROVENANCE_SENTINEL"));
        assert!(failover.contains("KEEP_SENTINEL"));
    }
}

#[cfg(test)]
mod optional_memory_context_priority_tests {
    use super::*;

    #[test]
    fn rendered_memory_fits_only_in_residual_candidate_space() {
        let item = memory_egress::PersonalMemoryItem {
            id: "synthetic".into(),
            content: "escaped <tag> & value".into(),
        };
        let prompt = "canonical request";
        let base = context::estimate_message_tokens(prompt);
        let cost =
            context::estimate_message_tokens(&memory_egress::render_personal_memory([&item]));
        assert_eq!(
            fit_personal_memory_to_candidate(prompt, vec![item.clone()], base + cost),
            vec![item.clone()]
        );
        assert!(
            fit_personal_memory_to_candidate(prompt, vec![item.clone()], base + cost - 1)
                .is_empty()
        );
        assert!(fit_personal_memory_to_candidate(prompt, vec![item], base - 1).is_empty());
        let oversized = memory_egress::PersonalMemoryItem {
            id: "oversized".into(),
            content: "x".repeat(4096),
        };
        assert!(fit_personal_memory_to_candidate(prompt, vec![oversized], usize::MAX).is_empty());
    }

    #[tokio::test]
    async fn compaction_window_keeps_history_the_ordinary_window_cuts() {
        let (_, state) =
            crate::real_chat_router_scripted_backend_tests::fixture(&["chatgpt"], vec![], None);
        // ~12K tokens of history, then the summary instruction (#1932).
        let incoming = vec![
            ChatMessage {
                role: "system".into(),
                content: "be concise".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "h".repeat(48_000),
            },
            ChatMessage {
                role: "assistant".into(),
                content: "noted".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "Summarize the conversation.".into(),
            },
        ];
        let prepare = |kind: &'static str| {
            let state = state.clone();
            let incoming = incoming.clone();
            async move {
                prepare_chat_context(
                    &state,
                    "compaction-owner",
                    None,
                    &incoming,
                    false,
                    false,
                    context_budget_for(kind, &incoming, false),
                )
                .await
                .unwrap()
            }
        };
        let ordinary = prepare("primary").await;
        assert!(
            !ordinary.prompt.contains(&"h".repeat(48_000)),
            "ordinary window cuts it"
        );
        let compaction = prepare("compaction").await;
        assert!(compaction.prompt.contains(&"h".repeat(48_000)));
        assert!(compaction.prompt.contains("Summarize the conversation."));
        assert_eq!(compaction.context_token_budget, COMPACTION_CONTEXT_BUDGET);
        let replayed = [ChatMessage {
            role: "assistant".to_owned(),
            content: "earlier answer".to_owned(),
        }];
        assert_eq!(
            context_budget_for("unspecified", &replayed, false),
            COMPACTION_CONTEXT_BUDGET
        );
        assert_eq!(
            context_budget_for("unspecified", &[], false),
            CANONICAL_CONTEXT_BUDGET
        );
        assert_eq!(
            context_budget_for("unspecified", &[], true),
            AGENT_CONTEXT_BUDGET
        );
        assert_eq!(
            context_budget_for("primary", &replayed, false),
            CANONICAL_CONTEXT_BUDGET
        );
        assert_eq!(
            context_budget_for("primary", &replayed, true),
            AGENT_CONTEXT_BUDGET
        );
    }

    #[tokio::test]
    async fn optional_memory_never_shrinks_the_canonical_context_or_candidate() {
        let (_, state) =
            crate::real_chat_router_scripted_backend_tests::fixture(&["chatgpt"], vec![], None);
        let owner = "memory-context-priority";
        state
            .memory
            .set_long_term_memory_enabled(owner, true)
            .unwrap();
        state
            .memory
            .save_long_term_memory_item(owner, "fact", &"m".repeat(1500), None, 1.0, None)
            .unwrap();
        let incoming = vec![
            ChatMessage {
                role: "system".into(),
                content: "s".repeat(400),
            },
            ChatMessage {
                role: "developer".into(),
                content: "d".repeat(400),
            },
            ChatMessage {
                role: "user".into(),
                content: "u".repeat(30700),
            },
        ];
        let denied = memory_egress::MemoryEgressPolicy::from_allowlist("").unwrap();
        let allowed = memory_egress::MemoryEgressPolicy::from_allowlist("chatgpt").unwrap();
        let baseline = prepare_chat_context_with_policy(&state, owner, None, &incoming, denied)
            .await
            .unwrap();
        let with_memory =
            prepare_chat_context_with_policy(&state, owner, None, &incoming, allowed.clone())
                .await
                .unwrap();
        assert_eq!(baseline.windowed, incoming);
        assert_eq!(with_memory.windowed, baseline.windowed);
        assert_eq!(with_memory.prompt, baseline.prompt);
        assert_eq!(with_memory.context_token_budget, CANONICAL_CONTEXT_BUDGET);
        assert_eq!(with_memory.personal_memory_items.len(), 1);

        let _permit = state.pool.acquire("chatgpt").await.unwrap();
        let (expected, _) = plan_provider_send(
            "chatgpt",
            "fake-model",
            &[],
            &incoming,
            None,
            CANONICAL_CONTEXT_BUDGET,
            &baseline.prompt,
        );
        let (actual, _) = prepare_candidate_prompt(CandidatePromptRequest {
            state: &state,
            owner_key_id: owner,
            conversation_id: None,
            admission_identity: &crate::memory::AdmissionIdentity::Generated,
            provider: "chatgpt",
            model: "fake-model",
            dispatch_evidence: &DispatchEvidence::from_history(
                &[],
                &incoming,
                with_memory.context_token_budget,
            ),
            token_budget: with_memory.context_token_budget,
            replay_prompt: &with_memory.prompt,
            policy: &allowed,
            personal_memory_items: &with_memory.personal_memory_items,
        })
        .await
        .unwrap();
        assert_eq!(actual, expected);
    }
}
