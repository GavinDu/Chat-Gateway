//! Canonical chat execution contract independent of the browser engine.

pub mod multimodal;
use crate::providers::common::{
    ProviderComposerInputRejectedError, ProviderTimeoutError, ProviderUnsupportedOutputError,
};
use crate::providers::metaai::MetaAiDocumentDeniedError;
use crate::providers::mistral::MistralAssetBlockedError;
use crate::{
    browser::pool::{
        BrowserWorkerUnavailableError, ProviderBusyError, ProviderSessionExpiredError,
    },
    providers::{ProviderChallengeError, ProviderChunk},
};
use anyhow::Result;
use std::{error::Error, fmt};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRequest {
    pub provider: ProviderId,
    pub prompt: String,
    pub model: String,
    pub has_history: bool,
    pub thread_url: Option<String>,
}

/// Compatibility alias retained while the HTTP handler migrates.
pub type BackendRequest = ChatRequest;

/// Canonical text-message role accepted by the OpenAI-compatible API.
/// This preserves the current browser-backed wire contract while making role
/// handling explicit for future provider-native adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "system" => Some(Self::System),
            "developer" => Some(Self::Developer),
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool" => Some(Self::Tool),
            _ => None,
        }
    }
}

/// Stable provider identity used by routing, metrics, and backend diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderId(String);

impl ProviderId {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        Some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Identity of an execution backend (for example, the browser relay).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BackendId(String);

impl BackendId {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        Some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Explicit feature contract; callers must not infer support from provider names.
#[allow(dead_code)] // Capability contract is consumed as provider adapters migrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackendCapabilities {
    pub streaming: bool,
    pub model_selection: bool,
    pub system_role: bool,
    pub addressable_threads: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatEvent {
    pub content: String,
    pub done: bool,
    /// On the terminal event: calls the provider made to its own tools
    /// during the attempt (#1984). Zero otherwise.
    pub provider_tool_calls: u32,
}

/// Opaque gateway-owned correlation, never provider account or thread data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptCorrelation {
    pub(crate) request_id: uuid::Uuid,
    pub(crate) attempt_id: uuid::Uuid,
}

impl AttemptCorrelation {
    pub(crate) fn new(request_id: &str, attempt_id: uuid::Uuid) -> Option<Self> {
        let id = uuid::Uuid::parse_str(request_id).ok()?;
        if id.is_nil() || id.to_string() != request_id || attempt_id.is_nil() {
            return None;
        }
        Some(Self {
            request_id: id,
            attempt_id,
        })
    }
}

/// A worker-local ownership boundary, not proof of provider authentication,
/// remote submission, or a live credential generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerReceiptStage {
    CommandReceived,
    ExecutionAdmitted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkerReceipt {
    pub(crate) correlation: AttemptCorrelation,
    pub(crate) worker_id: uuid::Uuid,
    pub(crate) provider: &'static str,
    pub(crate) stage: WorkerReceiptStage,
    pub(crate) execution_epoch: Option<crate::provider_state::ExecutionEpoch>,
}

/// Internal evidence from the same backend attempt, not an active-page lookup.
/// Do not serialize or log the raw remote URL.
pub struct RemoteThreadObservation {
    provider: String,
    url: String,
}

impl RemoteThreadObservation {
    pub(crate) fn new(provider: String, url: String) -> Self {
        Self { provider, url }
    }

    pub(crate) fn url_for(&self, provider: &str) -> Option<&str> {
        (self.provider == provider).then_some(self.url.as_str())
    }

    pub(crate) fn into_url_for(self, provider: &str) -> Option<String> {
        (self.provider == provider).then_some(self.url)
    }
}

/// Content-free page-setup timings for one browser attempt. Durations are
/// milliseconds; missing steps stay zero. Never carries a URL, prompt or DOM.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserSetupTiming {
    pub pool_hit: bool,
    pub recycle_reason: Option<&'static str>,
    pub health_probe: Option<&'static str>,
    pub page_id: Option<uuid::Uuid>,
    pub page_age_ms: u64,
    pub page_reuse_count: u64,
    pub operation_gate_ms: u64,
    pub page_lock_ms: u64,
    pub page_ensure_ms: u64,
    pub health_probe_ms: u64,
    pub navigation_ms: u64,
    pub settle_ms: u64,
    pub composer_ready_ms: u64,
    pub account_check_ms: u64,
    pub navigated: bool,
    pub reset_method: Option<&'static str>,
    pub reset_ms: u64,
    pub reset_fallback_reason: Option<&'static str>,
    pub leak_suspected: bool,
    /// Conversation id on the page before a fresh-chat reset. Opaque id only.
    pub pre_reset_conversation_id: Option<String>,
    /// Path of the page after reset, without query or fragment.
    pub post_reset_path: Option<String>,
    /// Conversation id observed after submit.
    pub post_submit_conversation_id: Option<String>,
    pub pre_submit_leftover_turns: u64,
    /// Compact `selector=count` list captured immediately before submit.
    pub pre_submit_leftover_by_selector: Option<String>,
    pub post_response_user_turns: u64,
    pub post_response_assistant_turns: u64,
    pub page_leak: bool,
    pub fresh_chat: bool,
    pub leak_blocked: bool,
    pub request_new_conversation: bool,
    pub reset_action: Option<&'static str>,
    pub dom_cleared: bool,
    pub request_rewritten: bool,
    pub request_endpoint: Option<String>,
    pub request_previous_id_present: bool,
}

impl BrowserSetupTiming {
    pub(crate) fn audit_attrs(&self) -> serde_json::Value {
        serde_json::json!({
            "pool_hit": self.pool_hit,
            "recycle_reason": self.recycle_reason,
            "health_probe": self.health_probe,
            "page_id": self.page_id.map(|id| id.to_string()),
            "page_age_ms": self.page_age_ms,
            "page_reuse_count": self.page_reuse_count,
            "operation_gate_ms": self.operation_gate_ms,
            "page_lock_ms": self.page_lock_ms,
            "page_ensure_ms": self.page_ensure_ms,
            "health_probe_ms": self.health_probe_ms,
            "navigation_ms": self.navigation_ms,
            "settle_ms": self.settle_ms,
            "composer_ready_ms": self.composer_ready_ms,
            "account_check_ms": self.account_check_ms,
            "navigated": self.navigated,
            "reset_method": self.reset_method,
            "reset_ms": self.reset_ms,
            "reset_fallback_reason": self.reset_fallback_reason,
            "leak_suspected": self.leak_suspected,
            "pre_reset_conversation_id": self.pre_reset_conversation_id,
            "post_reset_path": self.post_reset_path,
            "post_submit_conversation_id": self.post_submit_conversation_id,
            "pre_submit_leftover_turns": self.pre_submit_leftover_turns,
            "pre_submit_leftover_by_selector": self.pre_submit_leftover_by_selector,
            "post_response_user_turns": self.post_response_user_turns,
            "post_response_assistant_turns": self.post_response_assistant_turns,
            "page_leak": self.page_leak,
            "fresh_chat": self.fresh_chat,
            "leak_blocked": self.leak_blocked,
            "request_new_conversation": self.request_new_conversation,
            "reset_action": self.reset_action,
            "dom_cleared": self.dom_cleared,
            "request_rewritten": self.request_rewritten,
            "request_endpoint": self.request_endpoint,
            "request_previous_id_present": self.request_previous_id_present,
        })
    }
}

pub struct ObservedChatStream {
    pub(crate) events: mpsc::Receiver<Result<ChatEvent, GatewayError>>,
    pub(crate) thread_observation: Option<oneshot::Receiver<RemoteThreadObservation>>,
    pub(crate) worker_receipts: Option<mpsc::Receiver<WorkerReceipt>>,
    pub(crate) browser_setup: Option<oneshot::Receiver<BrowserSetupTiming>>,
}

impl From<ProviderChunk> for ChatEvent {
    fn from(chunk: ProviderChunk) -> Self {
        Self {
            content: chunk.content,
            done: chunk.done,
            provider_tool_calls: chunk.provider_tool_calls,
        }
    }
}

#[allow(dead_code)] // Typed variants are introduced ahead of handler conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayErrorKind {
    InvalidRequest,
    ModelNotFound,
    ProviderBusy,
    ProviderUsageLimited,
    ProviderAccessDenied,
    SessionExpired,
    Challenge,
    Timeout,
    Memory,
    ProviderFailure,
    ProviderAssetBlocked,
    ProviderDocumentDenied,
    ProviderInputRejected,
    /// Send stayed disabled before any click; the prompt was not sent, so another attempt is safe.
    SendNotReady,
    /// The provider reported a temporary block for this account (#2081).
    /// A health signal: the provider gets a long cooldown and the pool fails
    /// over. Never worked around (#1873).
    ProviderBlocked,
    UnsupportedOutput,
    /// The provider declined this request (e.g. a safety filter). Not a
    /// health signal; another provider may still answer it.
    ProviderRefused,
    /// Send was clicked but the provider never confirmed the turn: the
    /// prompt may have been delivered. Never fail over or invite a retry,
    /// which would deliver it again (#1870).
    DeliveryUnknown,
    BackendUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayError {
    pub kind: GatewayErrorKind,
    pub message: String,
    pub retryable: bool,
}

#[allow(dead_code)] // Constructors are consumed incrementally by adapter and handler migrations.
impl GatewayError {
    pub fn is_retryable(&self) -> bool {
        self.retryable
    }

    pub fn provider_failure(message: impl Into<String>) -> Self {
        Self {
            kind: GatewayErrorKind::ProviderFailure,
            message: message.into(),
            retryable: false,
        }
    }

    #[allow(dead_code)] // Consumed as provider and HTTP boundaries migrate to typed errors.
    pub fn typed(kind: GatewayErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable,
        }
    }

    #[allow(dead_code)] // Used by the provider-slot error mapping migration.
    pub fn provider_busy(message: impl Into<String>) -> Self {
        Self::typed(GatewayErrorKind::ProviderBusy, message, true)
    }

    #[allow(dead_code)] // Used by the provider auth-state mapping migration.
    pub fn session_expired(message: impl Into<String>) -> Self {
        Self::typed(GatewayErrorKind::SessionExpired, message, false)
    }

    #[allow(dead_code)] // Used by the provider challenge-state mapping migration.
    pub fn challenge(message: impl Into<String>) -> Self {
        Self::typed(GatewayErrorKind::Challenge, message, false)
    }

    #[allow(dead_code)] // Used by the provider timeout mapping migration.
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::typed(GatewayErrorKind::Timeout, message, true)
    }

    #[allow(dead_code)] // Used by the worker-recovery path as it moves behind ChatBackend.
    pub fn backend_unavailable(message: impl Into<String>) -> Self {
        Self {
            kind: GatewayErrorKind::BackendUnavailable,
            message: message.into(),
            retryable: true,
        }
    }
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for GatewayError {}

/// Canonical, redacted OpenAI-style response mapping. Backend error messages
/// are untrusted provider/browser diagnostics and must not be reflected to
/// clients. The active handler will migrate to this boundary incrementally.
impl axum::response::IntoResponse for GatewayError {
    fn into_response(self) -> axum::response::Response {
        use axum::http::{header, HeaderValue, StatusCode};

        let (status, error_type, code, message) = match self.kind {
            GatewayErrorKind::InvalidRequest => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "invalid_request",
                "invalid chat request",
            ),
            GatewayErrorKind::ModelNotFound => (
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "model_not_found",
                "requested model is not available",
            ),
            GatewayErrorKind::ProviderBusy => (
                StatusCode::TOO_MANY_REQUESTS,
                "server_error",
                "provider_busy",
                "all eligible providers are busy; retry shortly",
            ),
            GatewayErrorKind::ProviderUsageLimited => (
                StatusCode::TOO_MANY_REQUESTS,"provider_error","provider_usage_limited","provider usage limit reached; review account usage settings",
            ),
            GatewayErrorKind::ProviderAccessDenied => (
                StatusCode::FORBIDDEN,"provider_error","provider_access_denied","provider access denied; review account permissions and serving region",
            ),
            GatewayErrorKind::SessionExpired => (
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "provider_session_expired",
                "provider session expired; re-login required",
            ),
            GatewayErrorKind::Challenge => (
                StatusCode::FORBIDDEN,
                "provider_error",
                "provider_challenge",
                "provider challenge requires manual review",
            ),
            GatewayErrorKind::Timeout => (
                StatusCode::GATEWAY_TIMEOUT,
                "provider_error",
                "provider_timeout",
                "provider request timed out",
            ),
            GatewayErrorKind::Memory => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_error",
                "conversation could not be processed",
            ),
            GatewayErrorKind::ProviderAssetBlocked => (
                StatusCode::BAD_GATEWAY,
                "provider_error",
                "provider_asset_blocked",
                "provider JavaScript assets are blocked; check provider network, browser compatibility and authentication",
            ),
            GatewayErrorKind::ProviderDocumentDenied => (
                StatusCode::BAD_GATEWAY,
                "provider_error",
                "provider_document_denied",
                "provider document was denied by HTTP 403; check network and browser access",
            ),
            GatewayErrorKind::DeliveryUnknown => (
                StatusCode::FAILED_DEPENDENCY,
                "provider_error",
                "provider_delivery_unknown",
                "the provider did not confirm the prompt, which may still have been delivered; \
                 check the provider before re-sending",
            ),
            GatewayErrorKind::SendNotReady => (
                StatusCode::BAD_GATEWAY,
                "provider_error",
                "provider_send_not_ready",
                "provider Send control stayed disabled; the prompt was not sent",
            ),
            GatewayErrorKind::ProviderBlocked => (
                StatusCode::SERVICE_UNAVAILABLE,
                "provider_error",
                "provider_blocked",
                "the provider reported a temporary block; it is cooling down",
            ),
            GatewayErrorKind::ProviderInputRejected => (
                StatusCode::BAD_GATEWAY,
                "provider_error",
                "provider_input_rejected",
                "provider composer did not accept the prompt; check browser compatibility",
            ),
            GatewayErrorKind::UnsupportedOutput => (
                StatusCode::BAD_GATEWAY,
                "provider_error",
                "unsupported_output",
                "provider returned output that the text chat API cannot represent",
            ),
            GatewayErrorKind::ProviderRefused => (
                StatusCode::BAD_GATEWAY,
                "provider_error",
                "provider_refused",
                "provider declined to answer this request (for example a safety filter); rephrase it or use another provider",
            ),
            GatewayErrorKind::ProviderFailure | GatewayErrorKind::BackendUnavailable => (
                StatusCode::BAD_GATEWAY,
                "provider_error",
                "provider_unavailable",
                "provider request failed",
            ),
        };
        let mut response = crate::api::api_error(status, error_type, code, message);
        if self.kind == GatewayErrorKind::ProviderBusy {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}

#[async_trait::async_trait]
pub trait ChatBackend: Send + Sync {
    /// Identifier for this execution backend (not the selected provider).
    fn id(&self) -> BackendId {
        BackendId::new("browser").expect("static backend id is valid")
    }

    /// Capabilities are explicit and conservative by default.
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::default()
    }

    /// A backend opting into worker-owned health publication must provide
    /// execution receipts for the selected providers. Missing is not legacy.
    fn requires_execution_receipt(&self, _provider: &str) -> bool {
        false
    }

    async fn send_stream(
        &self,
        request: ChatRequest,
    ) -> std::result::Result<mpsc::Receiver<Result<ChatEvent, GatewayError>>, GatewayError>;

    /// Backends without attempt-bound evidence may still complete canonical
    /// turns, but cannot certify a remote provider-thread mapping.
    async fn send_stream_with_thread_observation(
        &self,
        request: ChatRequest,
    ) -> std::result::Result<ObservedChatStream, GatewayError> {
        Ok(ObservedChatStream {
            events: self.send_stream(request).await?,
            thread_observation: None,
            worker_receipts: None,
            browser_setup: None,
        })
    }

    /// Optional correlation for backends that observe actual execution.
    /// Default implementations preserve the existing stream contract.
    async fn send_stream_correlated(
        &self,
        request: ChatRequest,
        _correlation: Option<AttemptCorrelation>,
    ) -> std::result::Result<ObservedChatStream, GatewayError> {
        self.send_stream_with_thread_observation(request).await
    }

    /// Discover models through the selected provider adapter.
    async fn models(&self, provider: ProviderId) -> std::result::Result<Vec<String>, GatewayError>;
}

/// Convert browser/backend failures into stable gateway error categories.
///
/// Provider auth expiry must not be flattened into a generic provider failure:
/// routing uses this distinction to stop retrying a dead session and request
/// an explicit owner re-login. Worker loss remains retryable infrastructure.
fn map_backend_error(error: anyhow::Error) -> GatewayError {
    if error
        .downcast_ref::<ProviderSessionExpiredError>()
        .is_some()
    {
        return GatewayError::session_expired("provider session expired; re-login required");
    }
    if error.downcast_ref::<ProviderChallengeError>().is_some() {
        return GatewayError::challenge("provider challenge requires manual review");
    }
    if error.downcast_ref::<ProviderBusyError>().is_some() {
        return GatewayError::provider_busy("provider is busy; retry shortly");
    }
    if error
        .downcast_ref::<BrowserWorkerUnavailableError>()
        .is_some_and(BrowserWorkerUnavailableError::is_retryable)
    {
        return GatewayError::backend_unavailable("browser worker is temporarily unavailable");
    }
    if error.downcast_ref::<ProviderTimeoutError>().is_some() {
        return GatewayError::timeout("provider request timed out");
    }
    if error.downcast_ref::<MistralAssetBlockedError>().is_some() {
        return GatewayError::typed(
            GatewayErrorKind::ProviderAssetBlocked,
            "provider JavaScript assets blocked by HTTP 403",
            false,
        );
    }
    if error.downcast_ref::<MetaAiDocumentDeniedError>().is_some() {
        return GatewayError::typed(
            GatewayErrorKind::ProviderDocumentDenied,
            "provider first-party document was denied by HTTP 403",
            false,
        );
    }
    if error
        .downcast_ref::<crate::providers::common::ProviderUsageLimitedError>()
        .is_some()
    {
        return GatewayError::typed(
            GatewayErrorKind::ProviderUsageLimited,
            "provider usage limit reached; no reply was produced",
            false,
        );
    }
    if error
        .downcast_ref::<crate::providers::common::ProviderSubmissionUnacknowledgedError>()
        .is_some()
    {
        return GatewayError::typed(
            GatewayErrorKind::DeliveryUnknown,
            "provider did not confirm the submitted prompt; it may have been delivered",
            false,
        );
    }
    if error
        .downcast_ref::<crate::providers::common::ProviderBlockedError>()
        .is_some()
    {
        return GatewayError::typed(
            GatewayErrorKind::ProviderBlocked,
            "the provider reported a temporary block; it is cooling down",
            false,
        );
    }
    if error
        .downcast_ref::<crate::providers::common::ProviderSendControlDisabledError>()
        .is_some()
    {
        return GatewayError::typed(
            GatewayErrorKind::SendNotReady,
            "provider Send control stayed disabled before any click; the prompt was not sent",
            false,
        );
    }
    if error
        .downcast_ref::<ProviderComposerInputRejectedError>()
        .is_some()
    {
        return GatewayError::typed(
            GatewayErrorKind::ProviderInputRejected,
            "provider composer rejected input after framework render",
            false,
        );
    }
    if error
        .downcast_ref::<crate::providers::common::ProviderRefusedError>()
        .is_some()
    {
        return GatewayError::typed(
            GatewayErrorKind::ProviderRefused,
            "provider declined to answer this request",
            false,
        );
    }
    if error
        .downcast_ref::<ProviderUnsupportedOutputError>()
        .is_some()
    {
        return GatewayError::typed(
            GatewayErrorKind::UnsupportedOutput,
            "provider returned output unsupported by the text chat API",
            false,
        );
    }
    GatewayError::provider_failure(error.to_string())
}

/// Forward browser-provider events while observing downstream cancellation.
///
/// The downstream receiver is the HTTP/service consumer. If it is dropped,
/// stop reading the provider stream immediately so the underlying browser send
/// (and its provider permit) is released even when the provider is idle.
fn forward_provider_stream(
    mut source: mpsc::Receiver<Result<ProviderChunk>>,
    tx: mpsc::Sender<Result<ChatEvent, GatewayError>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                chunk = source.recv() => {
                    let Some(chunk) = chunk else {
                        break;
                    };
                    let event = chunk.map(ChatEvent::from).map_err(map_backend_error);
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
            }
        }
    })
}

#[async_trait::async_trait]
impl ChatBackend for crate::browser::pool::ObscuraPool {
    fn requires_execution_receipt(&self, provider: &str) -> bool {
        matches!(provider, "chatgpt" | "metaai")
    }

    fn id(&self) -> BackendId {
        BackendId::new("browser").expect("static backend id is valid")
    }

    fn capabilities(&self) -> BackendCapabilities {
        // The browser backend accepts thread URL handles; the selected
        // provider adapter must also advertise UrlAddressable before the
        // chat handler may resume a thread instead of replaying context.
        BackendCapabilities {
            streaming: true,
            model_selection: true,
            system_role: false,
            addressable_threads: true,
        }
    }

    async fn models(&self, provider: ProviderId) -> std::result::Result<Vec<String>, GatewayError> {
        crate::browser::pool::ObscuraPool::discover(self, provider.as_str())
            .await
            .map_err(map_backend_error)
    }

    async fn send_stream(
        &self,
        request: ChatRequest,
    ) -> std::result::Result<mpsc::Receiver<Result<ChatEvent, GatewayError>>, GatewayError> {
        <Self as ChatBackend>::send_stream_with_thread_observation(self, request)
            .await
            .map(|stream| stream.events)
    }

    async fn send_stream_with_thread_observation(
        &self,
        request: ChatRequest,
    ) -> std::result::Result<ObservedChatStream, GatewayError> {
        <Self as ChatBackend>::send_stream_correlated(self, request, None).await
    }

    async fn send_stream_correlated(
        &self,
        request: ChatRequest,
        correlation: Option<AttemptCorrelation>,
    ) -> std::result::Result<ObservedChatStream, GatewayError> {
        let (source, observation, worker_receipts, browser_setup) =
            crate::browser::pool::ObscuraPool::send_stream_correlated(
                self,
                request.provider.as_str(),
                request.prompt,
                request.model,
                request.has_history,
                request.thread_url,
                correlation,
            )
            .await
            .map_err(map_backend_error)?;
        let (tx, rx) = mpsc::channel(32);
        forward_provider_stream(source, tx);
        Ok(ObservedChatStream {
            events: rx,
            thread_observation: Some(observation),
            worker_receipts: Some(worker_receipts),
            browser_setup: Some(browser_setup),
        })
    }
}

/// Deterministic backend for exercising the real ChatService and, as the
/// HTTP handler is decomposed, the production router without an Obscura page.
#[cfg(test)]
pub(crate) mod test_support {
    use super::{
        AttemptCorrelation, BrowserSetupTiming, ChatBackend, ChatEvent, ChatRequest, GatewayError,
        ObservedChatStream, ProviderId, RemoteThreadObservation, WorkerReceipt, WorkerReceiptStage,
    };
    use crate::provider_state::ExecutionEpoch;
    use std::{collections::VecDeque, time::Duration};
    use tokio::sync::{mpsc, oneshot, Mutex};

    pub(crate) enum ScriptedSend {
        /// A backend rejected admission before a response stream exists.
        Reject(GatewayError),
        /// Hold admission itself until the caller cancels the pending future.
        HangOnAdmission(oneshot::Sender<()>),
        /// Emit events in order, including incomplete or errored streams.
        Events(Vec<Result<ChatEvent, GatewayError>>),
        /// Supply synthetic attempt-owned evidence with the scripted events.
        /// Deliberately supports errors too, to test that proof alone cannot commit.
        ObservedEvents(
            Vec<Result<ChatEvent, GatewayError>>,
            RemoteThreadObservation,
        ),
        /// Simulate delayed first content without blocking the HTTP worker.
        Delay(Duration, Vec<Result<ChatEvent, GatewayError>>),
        /// Simulate a backend that holds request admission open before
        /// returning its event channel. A caller timeout drops this future.
        DelayAdmission(Duration, Vec<Result<ChatEvent, GatewayError>>),
        /// Keep the response idle until the consumer drops it.
        Hold(oneshot::Sender<()>),
        /// Emit first content then hold the stream; notify on client drop.
        PartialThenHold(ChatEvent, oneshot::Sender<()>),
        /// Emit a partial delta and error, then wait for receiver closure.
        PartialErrorThenHold(oneshot::Sender<()>),
        /// Emit first content, then wait for an explicit test release.
        PartialThenRelease(
            ChatEvent,
            oneshot::Receiver<()>,
            Option<oneshot::Sender<()>>,
        ),
        /// Emit multiple content events before an explicitly released terminal.
        ContentThenRelease(Vec<ChatEvent>, oneshot::Receiver<()>),
        /// Emit attempt-bound synthetic worker receipts before a held terminal
        /// event. The test supplies the execution epoch from its own registry.
        ReceiptThenRelease {
            epoch: oneshot::Receiver<Option<ExecutionEpoch>>,
            release: oneshot::Receiver<Result<ChatEvent, GatewayError>>,
            started: oneshot::Sender<()>,
        },
    }

    pub(crate) struct ScriptedBackend {
        sends: Mutex<VecDeque<ScriptedSend>>,
        requests: Mutex<Vec<ChatRequest>>,
        requires_receipts: bool,
    }

    impl ScriptedBackend {
        pub(crate) fn new(sends: Vec<ScriptedSend>) -> Self {
            let requires_receipts = sends
                .iter()
                .any(|send| matches!(send, ScriptedSend::ReceiptThenRelease { .. }));
            Self {
                sends: Mutex::new(sends.into()),
                requests: Mutex::new(Vec::new()),
                requires_receipts,
            }
        }

        pub(crate) async fn observed_requests(&self) -> Vec<ChatRequest> {
            self.requests.lock().await.clone()
        }
    }

    #[async_trait::async_trait]
    impl ChatBackend for ScriptedBackend {
        fn requires_execution_receipt(&self, provider: &str) -> bool {
            self.requires_receipts && matches!(provider, "chatgpt" | "metaai")
        }

        async fn models(&self, provider: ProviderId) -> Result<Vec<String>, GatewayError> {
            Ok(vec![format!("{}-test-model", provider.as_str())])
        }

        async fn send_stream(
            &self,
            request: ChatRequest,
        ) -> Result<mpsc::Receiver<Result<ChatEvent, GatewayError>>, GatewayError> {
            Ok(self
                .send_stream_with_thread_observation(request)
                .await?
                .events)
        }

        async fn send_stream_with_thread_observation(
            &self,
            request: ChatRequest,
        ) -> Result<ObservedChatStream, GatewayError> {
            self.send_stream_correlated(request, None).await
        }

        async fn send_stream_correlated(
            &self,
            request: ChatRequest,
            correlation: Option<AttemptCorrelation>,
        ) -> Result<ObservedChatStream, GatewayError> {
            let provider = match request.provider.as_str() {
                "chatgpt" => Some("chatgpt"),
                "metaai" => Some("metaai"),
                _ => None,
            };
            self.requests.lock().await.push(request);
            let scripted = self
                .sends
                .lock()
                .await
                .pop_front()
                .expect("each test request needs a scripted backend response");
            match scripted {
                ScriptedSend::Reject(error) => Err(error),
                ScriptedSend::HangOnAdmission(cancelled) => {
                    // Retain the sender inside this future: a rejected or
                    // timed-out HTTP request drops it, notifying the test.
                    let _cancelled = cancelled;
                    std::future::pending().await
                }
                ScriptedSend::Events(events) => {
                    let (tx, rx) = mpsc::channel(events.len().max(1));
                    for event in events {
                        tx.send(event)
                            .await
                            .expect("scripted receiver is still held by this function");
                    }
                    let (setup_tx, setup_rx) = oneshot::channel();
                    let _ = setup_tx.send(BrowserSetupTiming {
                        pool_hit: true,
                        health_probe: Some("ok"),
                        page_age_ms: 12,
                        page_reuse_count: 3,
                        operation_gate_ms: 1,
                        composer_ready_ms: 4,
                        ..BrowserSetupTiming::default()
                    });
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: None,
                        worker_receipts: None,
                        browser_setup: Some(setup_rx),
                    })
                }
                ScriptedSend::ObservedEvents(events, observation) => {
                    let (proof_tx, proof_rx) = oneshot::channel();
                    let _ = proof_tx.send(observation);
                    let (tx, rx) = mpsc::channel(events.len().max(1));
                    for event in events {
                        tx.send(event)
                            .await
                            .expect("scripted receiver is still held by this function");
                    }
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: Some(proof_rx),
                        worker_receipts: None,
                        browser_setup: None,
                    })
                }
                ScriptedSend::Delay(delay, events) => {
                    let (tx, rx) = mpsc::channel(8);
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = tx.closed() => {}
                            _ = tokio::time::sleep(delay) => {
                                for event in events {
                                    if tx.send(event).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: None,
                        worker_receipts: None,
                        browser_setup: None,
                    })
                }
                ScriptedSend::DelayAdmission(delay, events) => {
                    tokio::time::sleep(delay).await;
                    let (tx, rx) = mpsc::channel(events.len().max(1));
                    for event in events {
                        tx.send(event)
                            .await
                            .expect("scripted receiver is still held by this function");
                    }
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: None,
                        worker_receipts: None,
                        browser_setup: None,
                    })
                }
                ScriptedSend::Hold(cancelled) => {
                    let (tx, rx) = mpsc::channel::<Result<ChatEvent, GatewayError>>(1);
                    tokio::spawn(async move {
                        tx.closed().await;
                        let _ = cancelled.send(());
                    });
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: None,
                        worker_receipts: None,
                        browser_setup: None,
                    })
                }
                ScriptedSend::PartialThenRelease(first, release, started) => {
                    let (tx, rx) = mpsc::channel(1);
                    tokio::spawn(async move {
                        if tx.send(Ok(first)).await.is_err() {
                            return;
                        }
                        if let Some(started) = started {
                            let _ = started.send(());
                        }
                        tokio::select! {
                            _ = tx.closed() => {}
                            released = release => {
                                if released.is_ok() {
                                    let _ = tx.send(Ok(ChatEvent {
                                        content: String::new(),
                                        done: true, provider_tool_calls: 0, })).await;
                                }
                            }
                        }
                    });
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: None,
                        worker_receipts: None,
                        browser_setup: None,
                    })
                }
                ScriptedSend::ContentThenRelease(content, release) => {
                    let (tx, rx) = mpsc::channel(content.len().max(1));
                    for event in content {
                        assert!(!event.done, "fixture content must be non-terminal");
                        tx.send(Ok(event)).await.unwrap();
                    }
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = tx.closed() => {}
                            released = release => {
                                if released.is_ok() {
                                    let _ = tx.send(Ok(ChatEvent {
                                        content: String::new(),
                                        done: true, provider_tool_calls: 0, })).await;
                                }
                            }
                        }
                    });
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: None,
                        worker_receipts: None,
                        browser_setup: None,
                    })
                }
                ScriptedSend::ReceiptThenRelease {
                    epoch,
                    release,
                    started,
                } => {
                    let execution_epoch = epoch.await.expect("test supplies epoch");
                    let (receipt_tx, receipt_rx) = mpsc::channel(2);
                    let command = WorkerReceipt {
                        correlation: correlation.expect("router supplies attempt correlation"),
                        worker_id: uuid::Uuid::new_v4(),
                        provider: provider.expect("receipt fixture uses active provider"),
                        stage: WorkerReceiptStage::CommandReceived,
                        execution_epoch: None,
                    };
                    receipt_tx.try_send(command).unwrap();
                    receipt_tx
                        .try_send(WorkerReceipt {
                            stage: WorkerReceiptStage::ExecutionAdmitted,
                            execution_epoch,
                            ..command
                        })
                        .unwrap();
                    drop(receipt_tx);
                    let (tx, rx) = mpsc::channel(2);
                    tx.try_send(Ok(ChatEvent {
                        content: "synthetic receipt response".to_owned(),
                        done: false,
                        provider_tool_calls: 0,
                    }))
                    .unwrap();
                    tokio::spawn(async move {
                        let _ = started.send(());
                        tokio::select! {
                            _ = tx.closed() => {}
                            released = release => {
                                if let Ok(event) = released {
                                    let _ = tx.send(event).await;
                                }
                            }
                        }
                    });
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: None,
                        worker_receipts: Some(receipt_rx),
                        browser_setup: None,
                    })
                }
                ScriptedSend::PartialErrorThenHold(cancelled) => {
                    let (tx, rx) = mpsc::channel(2);
                    tokio::spawn(async move {
                        let _ = tx
                            .send(Ok(ChatEvent {
                                content: "discarded partial".to_owned(),
                                done: false,
                                provider_tool_calls: 0,
                            }))
                            .await;
                        let _ = tx
                            .send(Err(GatewayError::provider_failure("synthetic failure")))
                            .await;
                        tx.closed().await;
                        let _ = cancelled.send(());
                    });
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: None,
                        worker_receipts: None,
                        browser_setup: None,
                    })
                }
                ScriptedSend::PartialThenHold(first, cancelled) => {
                    let (tx, rx) = mpsc::channel(1);
                    tokio::spawn(async move {
                        if tx.send(Ok(first)).await.is_ok() {
                            tx.closed().await;
                        }
                        let _ = cancelled.send(());
                    });
                    Ok(ObservedChatStream {
                        events: rx,
                        thread_observation: None,
                        worker_receipts: None,
                        browser_setup: None,
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BackendCapabilities, BackendId, ChatBackend, ChatEvent, ChatRequest, GatewayError,
        GatewayErrorKind, ProviderChunk, ProviderId,
    };
    use crate::browser::pool::{
        BrowserWorkerUnavailableError, ProviderBusyError, ProviderSessionExpiredError,
    };
    use anyhow::Result;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    struct FakeBackend;

    #[async_trait::async_trait]
    impl ChatBackend for FakeBackend {
        async fn models(
            &self,
            provider: ProviderId,
        ) -> std::result::Result<Vec<String>, GatewayError> {
            Ok(vec![format!("{}-test-model", provider.as_str())])
        }

        async fn send_stream(
            &self,
            request: ChatRequest,
        ) -> std::result::Result<mpsc::Receiver<Result<ChatEvent, GatewayError>>, GatewayError>
        {
            let (tx, rx) = mpsc::channel(2);
            tx.send(Ok(ChatEvent {
                content: format!("{}:{}", request.provider.as_str(), request.prompt),
                done: false,
                provider_tool_calls: 0,
            }))
            .await
            .expect("receiver should be alive");
            tx.send(Ok(ChatEvent {
                content: String::new(),
                done: true,
                provider_tool_calls: 0,
            }))
            .await
            .expect("receiver should be alive");
            Ok(rx)
        }
    }

    #[test]
    fn backend_errors_preserve_session_expiry_and_worker_unavailability_types() {
        let expired = super::map_backend_error(anyhow::Error::new(ProviderSessionExpiredError));
        assert_eq!(expired.kind, GatewayErrorKind::SessionExpired);
        assert!(!expired.is_retryable());
        assert_eq!(
            expired.message,
            "provider session expired; re-login required"
        );

        let unavailable =
            super::map_backend_error(anyhow::Error::new(BrowserWorkerUnavailableError));
        assert_eq!(unavailable.kind, GatewayErrorKind::BackendUnavailable);
        assert!(unavailable.is_retryable());

        let busy = super::map_backend_error(anyhow::Error::new(ProviderBusyError));
        assert_eq!(busy.kind, GatewayErrorKind::ProviderBusy);
        assert!(busy.is_retryable());
        assert_eq!(busy.message, "provider is busy; retry shortly");

        let challenge = super::map_backend_error(anyhow::Error::new(
            crate::providers::ProviderChallengeError::new("chatgpt"),
        ));
        assert_eq!(challenge.kind, GatewayErrorKind::Challenge);
        assert!(!challenge.is_retryable());
        assert_eq!(
            challenge.message,
            "provider challenge requires manual review"
        );

        let blocked = super::map_backend_error(anyhow::Error::new(super::MistralAssetBlockedError));
        assert_eq!(blocked.kind, GatewayErrorKind::ProviderAssetBlocked);
        assert!(!blocked.is_retryable());
        assert_eq!(
            blocked.message,
            "provider JavaScript assets blocked by HTTP 403"
        );

        let metaai_denied =
            super::map_backend_error(anyhow::Error::new(super::MetaAiDocumentDeniedError));
        assert_eq!(metaai_denied.kind, GatewayErrorKind::ProviderDocumentDenied);
        assert!(!metaai_denied.is_retryable());
        assert_eq!(
            metaai_denied.message,
            "provider first-party document was denied by HTTP 403"
        );

        let send_not_ready = super::map_backend_error(anyhow::Error::new(
            crate::providers::common::ProviderSendControlDisabledError,
        ));
        assert_eq!(send_not_ready.kind, GatewayErrorKind::SendNotReady);
        assert!(!send_not_ready.is_retryable());

        let blocked = super::map_backend_error(anyhow::Error::new(
            crate::providers::common::ProviderBlockedError::new("chatgpt"),
        ));
        assert_eq!(blocked.kind, GatewayErrorKind::ProviderBlocked);
        assert!(!blocked.is_retryable());

        let input_rejected = super::map_backend_error(anyhow::Error::new(
            super::ProviderComposerInputRejectedError,
        ));
        assert_eq!(input_rejected.kind, GatewayErrorKind::ProviderInputRejected);
        assert!(!input_rejected.is_retryable());
        assert_eq!(
            input_rejected.message,
            "provider composer rejected input after framework render"
        );

        let unconfirmed = super::map_backend_error(anyhow::Error::new(
            crate::providers::common::ProviderSubmissionUnacknowledgedError,
        ));
        assert_eq!(unconfirmed.kind, GatewayErrorKind::DeliveryUnknown);
        assert!(!unconfirmed.is_retryable());

        let ordinary = super::map_backend_error(anyhow::anyhow!("provider rejected request"));
        assert_eq!(ordinary.kind, GatewayErrorKind::ProviderFailure);
        assert!(!ordinary.is_retryable());
        for phase in [
            crate::providers::common::ProviderTimeoutPhase::Submission,
            crate::providers::common::ProviderTimeoutPhase::FirstContent,
            crate::providers::common::ProviderTimeoutPhase::Generation,
        ] {
            let timed_out = super::map_backend_error(anyhow::Error::new(
                crate::providers::common::ProviderTimeoutError::new(
                    "chatgpt",
                    std::time::Duration::from_secs(5),
                    phase,
                ),
            ));
            assert_eq!(timed_out.kind, GatewayErrorKind::Timeout);
            assert!(timed_out.is_retryable());
            assert_eq!(timed_out.message, "provider request timed out");
        }
    }

    #[tokio::test]
    async fn typed_errors_render_safe_openai_envelopes_with_expected_statuses() {
        use axum::{
            body::to_bytes,
            http::{header, StatusCode},
            response::IntoResponse,
        };

        let cases = [
            (
                GatewayErrorKind::InvalidRequest,
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                GatewayErrorKind::ModelNotFound,
                StatusCode::NOT_FOUND,
                "model_not_found",
            ),
            (
                GatewayErrorKind::ProviderBusy,
                StatusCode::TOO_MANY_REQUESTS,
                "provider_busy",
            ),
            (
                GatewayErrorKind::SessionExpired,
                StatusCode::UNAUTHORIZED,
                "provider_session_expired",
            ),
            (
                GatewayErrorKind::Challenge,
                StatusCode::FORBIDDEN,
                "provider_challenge",
            ),
            (
                GatewayErrorKind::Timeout,
                StatusCode::GATEWAY_TIMEOUT,
                "provider_timeout",
            ),
            (
                GatewayErrorKind::Memory,
                StatusCode::INTERNAL_SERVER_ERROR,
                "memory_error",
            ),
            (
                GatewayErrorKind::ProviderFailure,
                StatusCode::BAD_GATEWAY,
                "provider_unavailable",
            ),
            (
                GatewayErrorKind::ProviderAssetBlocked,
                StatusCode::BAD_GATEWAY,
                "provider_asset_blocked",
            ),
            (
                GatewayErrorKind::ProviderDocumentDenied,
                StatusCode::BAD_GATEWAY,
                "provider_document_denied",
            ),
            (
                GatewayErrorKind::ProviderInputRejected,
                StatusCode::BAD_GATEWAY,
                "provider_input_rejected",
            ),
            (
                GatewayErrorKind::BackendUnavailable,
                StatusCode::BAD_GATEWAY,
                "provider_unavailable",
            ),
        ];
        for (kind, expected_status, expected_code) in cases {
            let response = GatewayError::typed(
                kind,
                "sensitive: cookie=account-session; bearer=private-token",
                true,
            )
            .into_response();
            assert_eq!(
                response.status(),
                expected_status,
                "wrong status for {kind:?}"
            );
            assert_eq!(
                response.headers().get(header::RETRY_AFTER).is_some(),
                kind == GatewayErrorKind::ProviderBusy,
                // Scoped to the typed error boundary: the pool routing layer
                // may additionally advertise a degraded cooldown on its
                // exhaustion response (see the pool Retry-After handler tests).
                "Retry-After must be exclusive to the provider-busy response",
            );
            let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"]["code"], expected_code);
            assert!(body["error"]["message"].as_str().is_some());
            assert!(!String::from_utf8_lossy(&bytes).contains("account-session"));
            assert!(!String::from_utf8_lossy(&bytes).contains("private-token"));
        }
    }

    #[tokio::test]
    async fn dropping_event_receiver_cancels_idle_provider_stream() {
        let (source_tx, source_rx) = mpsc::channel::<Result<ProviderChunk>>(1);
        let (event_tx, event_rx) = mpsc::channel(1);
        let forwarding = super::forward_provider_stream(source_rx, event_tx);

        // No provider event is sent: cancellation must not depend on the
        // upstream producing another chunk to notice that the consumer left.
        drop(event_rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), source_tx.closed())
            .await
            .expect("dropping the event receiver must close the provider stream");

        forwarding
            .await
            .expect("provider forwarding task should stop cleanly");
    }

    #[tokio::test]
    async fn fake_backend_exposes_provider_model_discovery_without_browser_runtime() {
        let backend = FakeBackend;
        let models = backend
            .models(ProviderId::new("chatgpt").unwrap())
            .await
            .expect("fake backend model discovery should succeed");
        assert_eq!(models, vec!["chatgpt-test-model"]);
    }

    #[tokio::test]
    async fn fake_backend_streams_canonical_events_without_browser_runtime() {
        let backend: Arc<dyn ChatBackend> = Arc::new(FakeBackend);
        let mut events = backend
            .send_stream(ChatRequest {
                provider: ProviderId::new("chatgpt").unwrap(),
                prompt: "hello".to_owned(),
                model: "test-model".to_owned(),
                has_history: false,
                thread_url: None,
            })
            .await
            .expect("fake backend should accept request");

        assert_eq!(
            events.recv().await.unwrap().unwrap(),
            ChatEvent {
                content: "chatgpt:hello".to_owned(),
                done: false,
                provider_tool_calls: 0,
            }
        );
        assert_eq!(
            events.recv().await.unwrap().unwrap(),
            ChatEvent {
                content: String::new(),
                done: true,
                provider_tool_calls: 0,
            }
        );
        assert!(events.recv().await.is_none());
    }

    #[test]
    fn provider_ids_and_capabilities_are_explicit() {
        assert_eq!(ProviderId::new("chat-gpt").unwrap().as_str(), "chat-gpt");
        assert!(ProviderId::new("../chatgpt").is_none());
        assert!(ProviderId::new("").is_none());
        assert_eq!(BackendId::new("browser").unwrap().as_str(), "browser");
        assert!(BackendId::new("../browser").is_none());
        assert_eq!(
            BackendCapabilities::default(),
            BackendCapabilities {
                streaming: false,
                model_selection: false,
                system_role: false,
                addressable_threads: false,
            }
        );
    }

    #[test]
    fn gateway_error_retryability_is_explicit_and_typed() {
        let busy = GatewayError::provider_busy("provider slot is occupied");
        assert_eq!(busy.kind, GatewayErrorKind::ProviderBusy);
        assert!(busy.is_retryable());
        let timeout = GatewayError::timeout("provider timed out");
        assert_eq!(timeout.kind, GatewayErrorKind::Timeout);
        assert!(timeout.is_retryable());
        let expired = GatewayError::session_expired("login required");
        assert_eq!(expired.kind, GatewayErrorKind::SessionExpired);
        assert!(!expired.is_retryable());

        let provider = GatewayError::provider_failure("provider rejected request");
        assert_eq!(provider.kind, GatewayErrorKind::ProviderFailure);
        assert!(!provider.retryable);
        let unavailable = GatewayError::backend_unavailable("worker restarting");
        assert_eq!(unavailable.kind, GatewayErrorKind::BackendUnavailable);
        assert!(unavailable.retryable);
    }
}

#[cfg(test)]
mod unsupported_output_mapping_tests {
    use super::{map_backend_error, GatewayErrorKind};
    use crate::providers::common::ProviderUnsupportedOutputError;

    #[test]
    fn image_only_output_maps_to_stable_nonretryable_api_error() {
        let mapped = map_backend_error(anyhow::Error::new(
            ProviderUnsupportedOutputError::image_only("metaai"),
        ));
        assert_eq!(mapped.kind, GatewayErrorKind::UnsupportedOutput);
        assert!(!mapped.retryable);
        assert_eq!(
            mapped.message,
            "provider returned output unsupported by the text chat API"
        );
        for private in ["metaai", "image", "https://", "alt"] {
            assert!(!mapped.message.contains(private));
        }
    }
}
