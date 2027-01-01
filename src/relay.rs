use axum::{
    extract::{Form, Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    Json,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, OpenOptions},
    io::Write,
    path::Path as FsPath,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;

const PAIRING_LIFETIME: Duration = Duration::from_secs(10 * 60);
const REQUEST_SKEW_SECONDS: i64 = 60;
const NONCE_RETENTION: Duration = Duration::from_secs(5 * 60);
const MAX_PAIR_ATTEMPTS: u8 = 5;
const MAX_RELAY_REQUESTS_PER_MINUTE: usize = 120;
const RELAY_SESSION_ACTIVATION_TIMEOUT: Duration = Duration::from_secs(30);
// Decrypting status presence is read-only, unlike session import. Bound the
// dashboard wait without cancelling or replaying credential mutations.
const RELAY_STATUS_SCAN_TIMEOUT: Duration = Duration::from_secs(5);
// Do not let an older relay import overwrite a newer provider snapshot while
// another request is activating. A timed-out waiter has not touched the vault.
const RELAY_IMPORT_QUEUE_TIMEOUT: Duration = Duration::from_secs(45);

/// Bound the response wait, not the underlying browser worker operation.
/// A caller that times out must keep the spawned refresh handle alive until
/// the worker finishes, so a later import/unlink cannot overtake it.
async fn bounded_session_activation<T>(
    wait: Duration,
    activation: impl std::future::Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    tokio::time::timeout(wait, activation).await
}

struct PendingApproval {
    id: String,
    csrf: String,
    poll_secret: String,
    extension_id: String,
    expires: Instant,
    approved: bool,
}

fn approval_navigation_is_allowed(headers: &HeaderMap) -> bool {
    headers.get("sec-fetch-mode").and_then(|v| v.to_str().ok()) == Some("navigate")
        && headers.get("sec-fetch-dest").and_then(|v| v.to_str().ok()) == Some("document")
}

/// Serialize import persistence/activation and unlink revocation for one
/// registered provider without blocking unrelated providers.
#[derive(Default)]
struct ProviderImportGates {
    gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl ProviderImportGates {
    fn for_provider(&self, provider: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        let mut gates = self.gates.lock().ok()?;
        Some(Arc::clone(
            gates
                .entry(provider.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        ))
    }
}

/// The browser worker's session activation is independent of both saved
/// credentials and verified authentication. Only fixed state names enter
/// extension-facing diagnostics; no account data is retained here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayActivationPhase {
    NotAttempted,
    Pending,
    Ready,
    Failed,
    Cancelled,
}

impl RelayActivationPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotAttempted => "not_attempted",
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Fixed, privacy-preserving reasons for an attempted browser activation.
/// A pending HTTP wait expiry is not a terminal failure: the detached browser
/// refresh may still succeed, and only that eventual result determines Ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayActivationIssue {
    WaitExpired,
    WorkerUnavailable,
    RefreshFailed,
    AssetBlocked,
    DocumentDenied,
    ManualVerification,
    SessionExpired,
    NoApplicableMaterial,
    /// Informational, not a failure: the snapshot was saved, and the
    /// provider's live authenticated page was preserved rather than replaced.
    LiveSessionPreserved,
}

impl RelayActivationIssue {
    /// Issues that leave the provider's browser session usable.
    fn is_informational(self) -> bool {
        matches!(self, Self::LiveSessionPreserved)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::WaitExpired => "wait_expired",
            Self::WorkerUnavailable => "browser_worker_unavailable",
            Self::RefreshFailed => "refresh_failed",
            Self::AssetBlocked => "provider_assets_blocked",
            Self::DocumentDenied => "provider_document_denied",
            Self::ManualVerification => "manual_verification_required",
            Self::SessionExpired => "provider_session_expired",
            Self::NoApplicableMaterial => "provider_session_no_applicable_material",
            Self::LiveSessionPreserved => "live_session_preserved",
        }
    }
}

/// HTTP outcome of a relay session import whose snapshot was persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayActivationReply {
    Active,
    /// The replay guard kept a live, authenticated ChatGPT/Meta AI page
    /// instead of replaying changed cookies into the shared jar; the
    /// snapshot is persisted for the next cold start. This must be a
    /// success: a 500 made the extension skip caching the snapshot digest
    /// and re-upload on every cookie rotation, deferred again each time.
    LiveSessionPreserved,
    Failed,
    WaitExpired,
}

fn relay_activation_reply<J, E>(
    activated: &Result<Result<anyhow::Result<()>, J>, E>,
) -> RelayActivationReply {
    match activated {
        Ok(Ok(Ok(()))) => RelayActivationReply::Active,
        Ok(Ok(Err(error))) if crate::browser::pool::is_live_replay_deferred(error) => {
            RelayActivationReply::LiveSessionPreserved
        }
        Ok(Ok(Err(_))) | Ok(Err(_)) => RelayActivationReply::Failed,
        Err(_) => RelayActivationReply::WaitExpired,
    }
}

impl RelayActivationReply {
    fn into_response(self, provider: &str) -> axum::response::Response {
        match self {
            Self::Active => {
                Json(serde_json::json!({"ok":true,"provider":provider,"linked":true,"active":true}))
                    .into_response()
            }
            Self::LiveSessionPreserved => Json(serde_json::json!({
                "ok":true,"provider":provider,"linked":true,"active":true,"replay_deferred":true
            }))
            .into_response(),
            Self::Failed => json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "session_refresh_failed",
                "session was saved but could not be activated; retry or restart the gateway",
            ),
            Self::WaitExpired => json_error(
                StatusCode::GATEWAY_TIMEOUT,
                "session_activation_timeout",
                "session saved but activation timed out; check provider status before retrying",
            ),
        }
    }
}

/// Classify only typed upstream errors; never inspect or expose untrusted
/// message strings, URLs, cookies, credentials, or error chains.
fn relay_activation_error_kind(error: &anyhow::Error) -> RelayActivationIssue {
    if crate::browser::pool::is_live_replay_deferred(error) {
        RelayActivationIssue::LiveSessionPreserved
    } else if error
        .downcast_ref::<crate::browser::pool::BrowserWorkerUnavailableError>()
        .is_some()
    {
        RelayActivationIssue::WorkerUnavailable
    } else if error
        .downcast_ref::<crate::providers::mistral::MistralAssetBlockedError>()
        .is_some()
    {
        RelayActivationIssue::AssetBlocked
    } else if error
        .downcast_ref::<crate::providers::metaai::MetaAiDocumentDeniedError>()
        .is_some()
    {
        RelayActivationIssue::DocumentDenied
    } else if error
        .downcast_ref::<crate::providers::ProviderChallengeError>()
        .is_some()
    {
        RelayActivationIssue::ManualVerification
    } else if error
        .downcast_ref::<crate::browser::pool::ProviderSessionExpiredError>()
        .is_some()
    {
        RelayActivationIssue::SessionExpired
    } else if error
        .downcast_ref::<crate::session::ProviderSnapshotNoApplicableMaterialError>()
        .is_some()
    {
        RelayActivationIssue::NoApplicableMaterial
    } else {
        RelayActivationIssue::RefreshFailed
    }
}

fn relay_pending_age_bucket(elapsed: Duration) -> &'static str {
    if elapsed < Duration::from_secs(30) {
        "recent"
    } else if elapsed < Duration::from_secs(120) {
        "delayed"
    } else {
        "stale"
    }
}

#[derive(Debug)]
struct ProviderActivationRecord {
    generation: u64,
    phase: RelayActivationPhase,
    issue: Option<RelayActivationIssue>,
    pending_since: Option<Instant>,
}

impl Default for ProviderActivationRecord {
    fn default() -> Self {
        Self {
            generation: 0,
            phase: RelayActivationPhase::NotAttempted,
            issue: None,
            pending_since: None,
        }
    }
}

/// A detached activation may finish after the initiating HTTP request times
/// out. Fence its generation so late completion never resurrects a newer
/// import or an explicitly unlinked provider.
#[derive(Default)]
struct ProviderActivationStates {
    states: Mutex<HashMap<String, ProviderActivationRecord>>,
}

impl ProviderActivationStates {
    fn begin(&self, provider: &str) -> Option<u64> {
        let mut states = self.states.lock().ok()?;
        let entry = states.entry(provider.to_owned()).or_default();
        let next = entry.generation.checked_add(1)?;
        entry.generation = next;
        entry.phase = RelayActivationPhase::Pending;
        entry.issue = None;
        entry.pending_since = Some(Instant::now());
        Some(next)
    }

    fn mark_wait_expired(&self, provider: &str, generation: Option<u64>) {
        let Some(generation) = generation else {
            return;
        };
        let Ok(mut states) = self.states.lock() else {
            return;
        };
        if let Some(record) = states.get_mut(provider) {
            if record.generation == generation && record.phase == RelayActivationPhase::Pending {
                record.issue = Some(RelayActivationIssue::WaitExpired);
            }
        }
    }

    /// None means actual browser refresh succeeded; the typed failure reason
    /// never derives from a draft, a stored cookie or a generic timeout.
    fn finish(&self, provider: &str, generation: Option<u64>, issue: Option<RelayActivationIssue>) {
        let Some(generation) = generation else {
            return;
        };
        let Ok(mut states) = self.states.lock() else {
            return;
        };
        let Some(record) = states.get_mut(provider) else {
            return;
        };
        if record.generation == generation && record.phase == RelayActivationPhase::Pending {
            record.phase = if issue.is_none_or(RelayActivationIssue::is_informational) {
                RelayActivationPhase::Ready
            } else {
                RelayActivationPhase::Failed
            };
            record.issue = issue;
            record.pending_since = None;
        }
    }

    fn revoke(&self, provider: &str) {
        let Ok(mut states) = self.states.lock() else {
            return;
        };
        let entry = states.entry(provider.to_owned()).or_default();
        if let Some(next) = entry.generation.checked_add(1) {
            entry.generation = next;
            entry.phase = RelayActivationPhase::Cancelled;
            entry.issue = None;
            entry.pending_since = None;
        }
    }

    /// Returns fixed labels only; does not return timestamps, session data or
    /// error strings. Pending age is a bounded bucket, not an identifying time.
    fn diagnostics(
        &self,
        provider: &str,
    ) -> (&'static str, Option<&'static str>, Option<&'static str>) {
        let Ok(states) = self.states.lock() else {
            return ("unknown", Some("state_unavailable"), None);
        };
        let Some(record) = states.get(provider) else {
            return (RelayActivationPhase::NotAttempted.as_str(), None, None);
        };
        (
            record.phase.as_str(),
            record.issue.map(RelayActivationIssue::as_str),
            if record.phase == RelayActivationPhase::Pending {
                record
                    .pending_since
                    .map(|since| relay_pending_age_bucket(since.elapsed()))
            } else {
                None
            },
        )
    }
}

#[cfg(test)]
mod relay_activation_state_tests {
    use super::{
        relay_activation_error_kind, relay_pending_age_bucket, ProviderActivationStates,
        RelayActivationIssue,
    };
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn pending_reason_generation_fence_and_restart_are_independent_of_authentication() {
        let states = ProviderActivationStates::default();
        assert_eq!(states.diagnostics("manus"), ("not_attempted", None, None));
        let first = states.begin("manus");
        assert_eq!(states.diagnostics("manus").0, "pending");
        states.mark_wait_expired("manus", first);
        assert_eq!(states.diagnostics("manus").1, Some("wait_expired"));
        states.finish("manus", first, None);
        assert_eq!(states.diagnostics("manus"), ("ready", None, None));
        let second = states.begin("manus");
        states.finish("manus", first, Some(RelayActivationIssue::RefreshFailed));
        assert_eq!(states.diagnostics("manus").0, "pending");
        states.finish(
            "manus",
            second,
            Some(RelayActivationIssue::WorkerUnavailable),
        );
        assert_eq!(
            states.diagnostics("manus"),
            ("failed", Some("browser_worker_unavailable"), None)
        );
        let third = states.begin("manus");
        states.revoke("manus");
        states.finish("manus", third, None);
        assert_eq!(states.diagnostics("manus"), ("cancelled", None, None));
        assert_eq!(states.diagnostics("qwen"), ("not_attempted", None, None));
        assert_eq!(
            ProviderActivationStates::default().diagnostics("manus"),
            ("not_attempted", None, None),
            "restart must not claim ready solely from persisted credentials"
        );
    }

    #[tokio::test]
    async fn late_browser_finish_never_revives_revoked_provider() {
        let states = Arc::new(ProviderActivationStates::default());
        let generation = states.begin("metaai");
        let (continue_tx, continue_rx) = tokio::sync::oneshot::channel::<()>();
        let delayed = Arc::clone(&states);
        let worker = tokio::spawn(async move {
            let _ = continue_rx.await;
            delayed.finish("metaai", generation, None);
        });
        states.revoke("metaai");
        continue_tx.send(()).unwrap();
        worker.await.unwrap();
        assert_eq!(states.diagnostics("metaai"), ("cancelled", None, None));
    }

    #[test]
    fn bounded_age_and_typed_error_labels_do_not_leak_raw_provider_errors() {
        assert_eq!(relay_pending_age_bucket(Duration::from_secs(29)), "recent");
        assert_eq!(relay_pending_age_bucket(Duration::from_secs(30)), "delayed");
        assert_eq!(
            relay_pending_age_bucket(Duration::from_secs(119)),
            "delayed"
        );
        assert_eq!(relay_pending_age_bucket(Duration::from_secs(120)), "stale");
        let error = anyhow::anyhow!("cookie=private; URL=https://example.invalid/token");
        let label = relay_activation_error_kind(&error).as_str();
        assert_eq!(label, "refresh_failed");
        assert!(!label.contains("private"));
        assert!(!label.contains("token"));
        let unavailable = anyhow::Error::new(crate::browser::pool::BrowserWorkerUnavailableError);
        assert_eq!(
            relay_activation_error_kind(&unavailable),
            RelayActivationIssue::WorkerUnavailable
        );
        let denied = anyhow::Error::new(crate::providers::metaai::MetaAiDocumentDeniedError);
        assert_eq!(
            relay_activation_error_kind(&denied),
            RelayActivationIssue::DocumentDenied
        );
        let absent = anyhow::Error::new(crate::session::ProviderSnapshotNoApplicableMaterialError);
        let category = relay_activation_error_kind(&absent);
        assert_eq!(category, RelayActivationIssue::NoApplicableMaterial);
        assert_eq!(category.as_str(), "provider_session_no_applicable_material");
        assert!(!category.as_str().contains("private"));
    }

    #[test]
    fn preserved_live_session_is_ready_not_a_failed_activation() {
        let deferred = crate::browser::pool::live_replay_deferred_error_for_test();
        assert_eq!(
            relay_activation_error_kind(&deferred),
            RelayActivationIssue::LiveSessionPreserved
        );
        let states = ProviderActivationStates::default();
        let generation = states.begin("chatgpt");
        states.finish(
            "chatgpt",
            generation,
            Some(relay_activation_error_kind(&deferred)),
        );
        assert_eq!(
            states.diagnostics("chatgpt"),
            ("ready", Some("live_session_preserved"), None)
        );
        // Real failures still fail.
        let generation = states.begin("chatgpt");
        states.finish(
            "chatgpt",
            generation,
            Some(relay_activation_error_kind(&anyhow::anyhow!("opaque"))),
        );
        assert_eq!(
            states.diagnostics("chatgpt"),
            ("failed", Some("refresh_failed"), None)
        );
    }

    #[tokio::test]
    async fn relay_import_reply_maps_deferral_to_success_and_keeps_real_failures() {
        use super::{relay_activation_reply, RelayActivationReply};
        type Activated = Result<Result<anyhow::Result<()>, ()>, ()>;
        let cases: [(Activated, RelayActivationReply, u16, Option<&str>); 5] = [
            (Ok(Ok(Ok(()))), RelayActivationReply::Active, 200, None),
            (
                Ok(Ok(Err(
                    crate::browser::pool::live_replay_deferred_error_for_test(),
                ))),
                RelayActivationReply::LiveSessionPreserved,
                200,
                None,
            ),
            (
                Ok(Ok(Err(anyhow::anyhow!("opaque")))),
                RelayActivationReply::Failed,
                500,
                Some("session_refresh_failed"),
            ),
            (
                Ok(Err(())),
                RelayActivationReply::Failed,
                500,
                Some("session_refresh_failed"),
            ),
            (
                Err(()),
                RelayActivationReply::WaitExpired,
                504,
                Some("session_activation_timeout"),
            ),
        ];
        for (activated, expected, status, code) in cases {
            let reply = relay_activation_reply(&activated);
            assert_eq!(reply, expected);
            let response = reply.into_response("chatgpt");
            assert_eq!(response.status().as_u16(), status, "{expected:?}");
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            match code {
                Some(code) => assert_eq!(body["error"]["code"], code),
                None => {
                    assert_eq!(body["ok"], true);
                    assert_eq!(body["linked"], true);
                    assert_eq!(
                        body["replay_deferred"].as_bool().unwrap_or(false),
                        expected == RelayActivationReply::LiveSessionPreserved
                    );
                }
            }
        }
    }
}

/// Keep the provider's serialization guard alive independently of the HTTP
/// response future. Cancelling the caller must not unlock an already-started
/// vault write, browser activation, or revocation running in the worker.
async fn run_provider_mutation_detached<T: Send + 'static>(
    guard: tokio::sync::OwnedMutexGuard<()>,
    operation: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    tokio::spawn(async move {
        let _provider_mutation = guard;
        operation.await
    })
    .await
}

/// Return a bounded import response while retaining the serialization gate
/// for a refresh that is still running in the browser worker after timeout.
/// Unlike dropping a timed-out oneshot receiver, the deferred join keeps the
/// worker reply alive and only unlocks once the actual refresh has finished.
async fn run_provider_mutation_detached_with_tail<T: Send + 'static, U: Send + 'static>(
    guard: tokio::sync::OwnedMutexGuard<()>,
    operation: impl std::future::Future<Output = (T, Option<tokio::task::JoinHandle<U>>)>
        + Send
        + 'static,
    record_tail: impl FnOnce(u64) + Send + 'static,
) -> Result<T, tokio::sync::oneshot::error::RecvError> {
    let (reply, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _provider_mutation = guard;
        let (response, pending_refresh) = operation.await;
        let _ = reply.send(response);
        if let Some(refresh) = pending_refresh {
            // The HTTP caller was already sent its timeout response. The
            // browser worker can still occupy the per-provider gate here;
            // measure that hidden serialization tail after it actually ends.
            let tail_started = Instant::now();
            let _ = refresh.await;
            record_tail(tail_started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        }
    });
    receiver.await
}

#[cfg(test)]
mod provider_import_gate_tests {
    use super::{
        bounded_session_activation, run_provider_mutation_detached,
        run_provider_mutation_detached_with_tail, ProviderImportGates,
    };
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn same_provider_serializes_while_another_provider_is_independent() {
        let gates = ProviderImportGates::default();
        let first = gates.for_provider("chatgpt").unwrap();
        let second = gates.for_provider("chatgpt").unwrap();
        let gemini = gates.for_provider("gemini").unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &gemini));

        let held = first.lock().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), second.lock())
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), gemini.lock())
                .await
                .is_ok()
        );
        drop(held);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), second.lock())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn unlink_waits_for_same_provider_import_before_revoking() {
        let gates = ProviderImportGates::default();
        let import_gate = gates.for_provider("gemini").unwrap();
        let unlink_gate = gates.for_provider("gemini").unwrap();
        let other_provider_gate = gates.for_provider("chatgpt").unwrap();
        let state = Arc::new(tokio::sync::Mutex::new(false));
        let import_guard = import_gate.lock().await;
        *state.lock().await = true;

        let revoked = Arc::clone(&state);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = entered_tx.send(());
            let _guard = unlink_gate.lock().await;
            *revoked.lock().await = false;
        });
        entered_rx.await.unwrap();
        // The unrelated provider remains independently available.
        assert!(other_provider_gate.try_lock().is_ok());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !task.is_finished(),
            "unlink must wait for import completion"
        );
        assert!(*state.lock().await, "unlink must not run during import");
        drop(import_guard);
        tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("revocation should proceed after import")
            .unwrap();
        assert!(!*state.lock().await, "unlink must leave session revoked");
    }

    #[tokio::test]
    async fn cancelled_http_waiter_keeps_gate_until_detached_mutation_finishes() {
        let gates = ProviderImportGates::default();
        let gate = gates.for_provider("gemini").unwrap();
        let owned = Arc::clone(&gate).lock_owned().await;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let request = tokio::spawn(run_provider_mutation_detached(owned, async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
        }));
        started_rx.await.unwrap();
        // Simulate disconnecting the HTTP request after the mutation starts.
        request.abort();
        let _ = request.await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), gate.lock())
                .await
                .is_err(),
            "disconnect must not unlock an in-flight mutation"
        );
        release_tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), gate.lock())
                .await
                .is_ok(),
            "the mutation must eventually release its provider gate"
        );
    }

    #[tokio::test]
    async fn activation_timeout_returns_but_retains_gate_until_worker_finishes() {
        let gates = ProviderImportGates::default();
        let gate = gates.for_provider("gemini").unwrap();
        let owned = Arc::clone(&gate).lock_owned().await;
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let metrics = Arc::new(crate::metrics::MetricsRegistry::default());
        let tail_metrics = Arc::clone(&metrics);
        let response = run_provider_mutation_detached_with_tail(
            owned,
            async move {
                let mut refresh = tokio::spawn(async move {
                    let _ = release_rx.await;
                });
                assert!(
                    bounded_session_activation(Duration::from_millis(10), &mut refresh)
                        .await
                        .is_err(),
                    "the response must time out before the worker completes"
                );
                ("session_activation_timeout", Some(refresh))
            },
            move |elapsed_ms| {
                tail_metrics.record_relay_import_phase("activation_tail", elapsed_ms);
            },
        )
        .await
        .unwrap();
        assert_eq!(response, "session_activation_timeout");
        assert!(
            tokio::time::timeout(Duration::from_millis(20), gate.lock())
                .await
                .is_err(),
            "a timed-out refresh must still block later provider mutations"
        );
        assert!(
            !metrics
                .render_with_provider_states(&[])
                .contains("gateway_relay_session_import_phase_ms_count{phase=\"activation_tail\"}"),
            "no post-timeout tail is recorded before worker completion"
        );
        release_tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), gate.lock())
                .await
                .is_ok(),
            "the provider gate must release after actual worker completion"
        );
        let rendered = metrics.render_with_provider_states(&[]);
        assert!(
            rendered.contains(
                "gateway_relay_session_import_phase_ms_count{phase=\"activation_tail\"} 1"
            ),
            "the hidden refresh tail must be recorded once"
        );
    }

    #[tokio::test]
    async fn cancelled_waiter_does_not_poison_provider_gate() {
        let gates = ProviderImportGates::default();
        let gate = gates.for_provider("gemini").unwrap();
        let held = gate.lock().await;
        assert!(tokio::time::timeout(Duration::from_millis(20), gate.lock())
            .await
            .is_err());
        drop(held);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), gate.lock())
                .await
                .is_ok()
        );
    }
}

pub struct RelayState {
    approval: Mutex<Option<PendingApproval>>,
    pairing_hash: Mutex<[u8; 32]>,
    pairing_expires: Mutex<Instant>,
    pairing_attempts: Mutex<u8>,
    install_token_hash: Mutex<Option<[u8; 32]>>,
    used_nonces: Mutex<HashMap<String, Instant>>,
    request_times: Mutex<VecDeque<Instant>>,
    import_gates: ProviderImportGates,
    activation_states: Arc<ProviderActivationStates>,
}

impl RelayState {
    pub fn new() -> anyhow::Result<(Self, String)> {
        let mut random = [0_u8; 8];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| anyhow::anyhow!("could not generate relay pairing code"))?;
        let number = u64::from_be_bytes(random) % 100_000_000;
        let code = format!("{number:08}");
        let hash: [u8; 32] = Sha256::digest(code.as_bytes()).into();
        Ok((
            Self {
                approval: Mutex::new(None),
                pairing_hash: Mutex::new(hash),
                pairing_expires: Mutex::new(Instant::now() + PAIRING_LIFETIME),
                pairing_attempts: Mutex::new(0),
                install_token_hash: Mutex::new(load_install_token_hash()?),
                used_nonces: Mutex::new(HashMap::new()),
                request_times: Mutex::new(VecDeque::new()),
                import_gates: ProviderImportGates::default(),
                activation_states: Arc::new(ProviderActivationStates::default()),
            },
            code,
        ))
    }
}

/// Only a local operator holding the separate, Docker-volume-backed pairing
/// administration secret can rotate a pairing code. Never expose this secret
/// to the browser extension or accept an unauthenticated regeneration request.
pub async fn rotate_pairing_code(
    State(app): State<Arc<crate::AppState>>,
    headers: HeaderMap,
) -> Response {
    let secret = match fs::read_to_string("/run/secrets/pairing-admin.key") {
        Ok(value) if value.trim().len() >= 32 => value,
        _ => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "pairing_admin_unavailable",
                "pairing administration is not configured",
            )
        }
    };
    let supplied = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    let expected: [u8; 32] = Sha256::digest(secret.trim().as_bytes()).into();
    let candidate: [u8; 32] = Sha256::digest(supplied.as_bytes()).into();
    if !bool::from(candidate.ct_eq(&expected)) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "pairing_admin_rejected",
            "pairing administrator authentication required",
        );
    }
    let mut attempts = match app.relay.pairing_attempts.lock() {
        Ok(value) => value,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "relay_unavailable",
                "relay state is unavailable",
            )
        }
    };
    let mut hash = match app.relay.pairing_hash.lock() {
        Ok(value) => value,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "relay_unavailable",
                "relay state is unavailable",
            )
        }
    };
    let mut expiry = match app.relay.pairing_expires.lock() {
        Ok(value) => value,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "relay_unavailable",
                "relay state is unavailable",
            )
        }
    };
    let mut random = [0_u8; 8];
    if SystemRandom::new().fill(&mut random).is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "relay_unavailable",
            "could not generate pairing code",
        );
    }
    let code = format!("{:08}", u64::from_be_bytes(random) % 100_000_000);
    *hash = Sha256::digest(code.as_bytes()).into();
    *expiry = Instant::now() + PAIRING_LIFETIME;
    *attempts = 0;
    Json(serde_json::json!({"ok":true,"code":code,"expires_in_seconds":PAIRING_LIFETIME.as_secs()}))
        .into_response()
}

fn install_token_hash_path() -> &'static FsPath {
    FsPath::new("sessions/relay-install-token.sha256")
}

fn load_install_token_hash() -> anyhow::Result<Option<[u8; 32]>> {
    match fs::read(install_token_hash_path()) {
        Ok(bytes) => {
            let hash: [u8; 32] = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("persisted relay install token hash is malformed"))?;
            Ok(Some(hash))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn persist_install_token_hash(hash: &[u8; 32]) -> anyhow::Result<()> {
    persist_private_record("relay-install-token.sha256", hash)
}

fn persist_private_record(name: &str, bytes: &[u8]) -> anyhow::Result<()> {
    fs::create_dir_all("sessions")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions("sessions", fs::Permissions::from_mode(0o700))?;
    }
    let temporary = format!("sessions/{name}.tmp-{}", uuid::Uuid::new_v4());
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    if let Err(error) = (|| -> anyhow::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })() {
        drop(file);
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, format!("sessions/{name}")) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    if let Ok(directory) = fs::File::open("sessions") {
        directory.sync_all()?;
    }
    Ok(())
}

fn delete_install_token_hash() -> anyhow::Result<()> {
    match fs::remove_file(install_token_hash_path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[derive(Deserialize)]
pub struct PairRequest {
    code: String,
}

fn json_error(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    (
        status,
        Json(serde_json::json!({"error":{"code":code,"message":message}})),
    )
        .into_response()
}

fn extension_id_is_valid(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| (b'a'..=b'p').contains(&byte))
}

fn extension_id() -> Option<String> {
    let id = match std::env::var("CHAT_GATEWAY_EXTENSION_ID") {
        Ok(id) => id,
        Err(_) => fs::read_to_string("sessions/relay-extension-id").ok()?,
    };
    extension_id_is_valid(&id).then_some(id)
}

fn requested_extension_id(headers: &HeaderMap) -> Option<String> {
    let id = headers
        .get(header::ORIGIN)?
        .to_str()
        .ok()?
        .strip_prefix("chrome-extension://")?;
    extension_id_is_valid(id).then(|| id.to_owned())
}

/// Opt-in only for trusted loopback deployments. Remote relay deployments
/// retain the existing pairing / install-token boundary.
pub fn local_relay_enabled() -> bool {
    std::env::var("CHAT_GATEWAY_LOCAL_RELAY_NO_PAIRING").as_deref() == Ok("1")
        && std::env::var_os("CHAT_GATEWAY_REMOTE_ORIGIN").is_none()
}

/// Read-only mode discovery; no token, vault contents or provider credentials.
pub async fn relay_mode() -> Response {
    Json(serde_json::json!({
        "mode": if local_relay_enabled() { "local" } else { "paired" },
        "no_pairing": local_relay_enabled()
    }))
    .into_response()
}

pub fn relay_request_origin_is_allowed(path: &str, headers: &HeaderMap) -> bool {
    // A local CLI may inspect *read-only* relay diagnostics without installing
    // a Chrome extension. Mutation endpoints never get this exception.
    if path == "/relay/v1/mode" {
        return !headers.contains_key(header::ORIGIN) || requested_extension_id(headers).is_some();
    }
    if local_relay_enabled()
        && matches!(path, "/relay/v1/status" | "/relay/v1/diagnostics")
        && !headers.contains_key(header::ORIGIN)
    {
        return true;
    }
    if matches!(path, "/relay/v1/connect/request" | "/relay/v1/connect/poll")
        && std::env::var_os("CHAT_GATEWAY_EXTENSION_ID").is_none()
    {
        return requested_extension_id(headers).is_some();
    }
    relay_origin_is_allowed(headers)
}

fn extension_origin_matches(id: &str, origin: &str) -> bool {
    extension_id_is_valid(id) && origin == format!("chrome-extension://{id}")
}

/// The extension origin must match one configured Chrome extension ID exactly.
fn local_extension_origin_is_allowed(headers: &HeaderMap, configured_id: Option<&str>) -> bool {
    requested_extension_id(headers)
        .is_some_and(|id| configured_id.is_none_or(|configured| configured == id))
}

pub fn relay_origin_is_allowed(headers: &HeaderMap) -> bool {
    if local_relay_enabled() {
        // In local mode the Chrome extension Origin is the browser-side
        // boundary, not an install token. Pin CHAT_GATEWAY_EXTENSION_ID when
        // other untrusted extensions are installed.
        let configured = std::env::var("CHAT_GATEWAY_EXTENSION_ID").ok();
        return local_extension_origin_is_allowed(
            headers,
            configured.as_deref().filter(|id| !id.is_empty()),
        );
    }
    let Some(id) = extension_id() else {
        return false;
    };
    headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|origin| extension_origin_matches(&id, origin))
}

fn issue_install_token(relay: &RelayState) -> Result<String, Box<Response>> {
    let mut slot = relay.install_token_hash.lock().map_err(|_| {
        Box::new(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "relay_unavailable",
            "relay state is unavailable",
        ))
    })?;
    let token = random_capability()?;
    let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    persist_install_token_hash(&hash).map_err(|_| {
        Box::new(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "relay_unavailable",
            "could not persist extension connection",
        ))
    })?;
    *slot = Some(hash);
    Ok(token)
}

fn random_capability() -> Result<String, Box<Response>> {
    let mut bytes = [0_u8; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| {
        Box::new(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "relay_unavailable",
            "could not generate connection capability",
        ))
    })?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

// Local approval is a short-lived, single-use exchange. The extension receives
// only the polling capability; the approval CSRF value is delivered exclusively
// to a top-level local browser navigation, with framing and caching disabled.
// A new user-initiated request replaces an abandoned request, invalidating its
// poll secret and approval URL. It never approves an extension automatically.
fn replace_pending_approval(
    pending: &mut Option<PendingApproval>,
    headers: &HeaderMap,
) -> Result<(String, String), Box<Response>> {
    let requested_id = requested_extension_id(headers).unwrap_or_default();
    // A second extension must not be able to cancel another extension's
    // unexpired approval. Only the same extension can explicitly restart.
    if pending.as_ref().is_some_and(|current| {
        current.expires > Instant::now() && current.extension_id != requested_id
    }) {
        return Err(Box::new(json_error(
            StatusCode::CONFLICT,
            "approval_pending",
            "another extension has an unexpired approval request",
        )));
    }
    let id = random_capability()?;
    let csrf = random_capability()?;
    let poll_secret = random_capability()?;
    *pending = Some(PendingApproval {
        id: id.clone(),
        csrf,
        poll_secret: poll_secret.clone(),
        extension_id: requested_id,
        expires: Instant::now() + Duration::from_secs(300),
        approved: false,
    });
    Ok((id, poll_secret))
}

pub async fn connect_request(
    State(app): State<Arc<crate::AppState>>,
    headers: HeaderMap,
) -> Response {
    if !relay_request_origin_is_allowed("/relay/v1/connect/request", &headers)
        || crate::remote_gateway_origin().ok().flatten().is_some()
    {
        return json_error(
            StatusCode::FORBIDDEN,
            "local_approval_required",
            "local configured extension required",
        );
    }
    let Ok(mut pending) = app.relay.approval.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match replace_pending_approval(&mut pending, &headers) {
        Ok((id, poll_secret)) => {
            Json(serde_json::json!({"request_id":id,"poll_secret":poll_secret})).into_response()
        }
        Err(response) => *response,
    }
}

pub async fn approval_page(
    State(app): State<Arc<crate::AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if crate::remote_gateway_origin().ok().flatten().is_some()
        || !approval_navigation_is_allowed(&headers)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(pending) = app.relay.approval.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(request) = pending
        .as_ref()
        .filter(|r| r.id == id && r.expires > Instant::now() && !r.approved)
    else {
        return StatusCode::GONE.into_response();
    };
    // IDs, CSRF values and extension ID are generated/validated ASCII, never user HTML.
    let extension = &request.extension_id;
    let html = format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>Approve Chat Gateway extension</title></head><body><h1>Connect your extension</h1><p>Allow extension {extension} to sync the provider sessions you choose and show their status.</p><form method="post"><input type="hidden" name="csrf" value="{}"><button type="submit">Approve connection</button></form><p>Only approve a connection you just started in the Chat Gateway extension. Close this tab to leave it unapproved.</p></body></html>"#,
        request.csrf
    );
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
            ),
            (header::REFERRER_POLICY, "same-origin"),
        ],
        Html(html),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct ApprovalConfirm {
    csrf: String,
}

pub async fn approve_connection(
    State(app): State<Arc<crate::AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(body): Form<ApprovalConfirm>,
) -> Response {
    if crate::remote_gateway_origin().ok().flatten().is_some()
        || !headers.contains_key(header::ORIGIN)
        || !crate::login_origin_is_same_authority(&headers)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(mut pending) = app.relay.approval.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(request) = pending
        .as_mut()
        .filter(|r| r.id == id && r.expires > Instant::now() && !r.approved)
    else {
        return StatusCode::GONE.into_response();
    };
    if !bool::from(request.csrf.as_bytes().ct_eq(body.csrf.as_bytes())) {
        return StatusCode::FORBIDDEN.into_response();
    }
    request.approved = true;
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; frame-ancestors 'none'",
            ),
        ],
        Html("Connection approved. Return to the extension; you may close this tab."),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct ApprovalPoll {
    request_id: String,
    poll_secret: String,
}

pub async fn connect_poll(
    State(app): State<Arc<crate::AppState>>,
    headers: HeaderMap,
    Json(body): Json<ApprovalPoll>,
) -> Response {
    if !relay_request_origin_is_allowed("/relay/v1/connect/poll", &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(mut pending) = app.relay.approval.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(request) = pending.as_ref().filter(|r| {
        extension_origin_matches(
            &r.extension_id,
            headers
                .get(header::ORIGIN)
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
        ) && r.expires > Instant::now()
            && r.id == body.request_id
            && bool::from(r.poll_secret.as_bytes().ct_eq(body.poll_secret.as_bytes()))
    }) else {
        return StatusCode::GONE.into_response();
    };
    if !request.approved {
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"pending":true})),
        )
            .into_response();
    }
    if persist_private_record("relay-extension-id", request.extension_id.as_bytes()).is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "relay_unavailable",
            "could not persist approved extension identity",
        );
    }
    match issue_install_token(&app.relay) {
        Ok(token) => {
            *pending = None;
            Json(serde_json::json!({"token":token})).into_response()
        }
        Err(response) => *response,
    }
}

pub async fn pair(
    State(app): State<Arc<crate::AppState>>,
    headers: HeaderMap,
    Json(request): Json<PairRequest>,
) -> Response {
    if !relay_origin_is_allowed(&headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "extension_origin_rejected",
            "the configured browser extension origin is required",
        );
    }
    if request.code.len() != 8 || !request.code.bytes().all(|b| b.is_ascii_digit()) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "pairing_rejected",
            "pairing code is invalid or expired",
        );
    }
    let mut attempts = match app.relay.pairing_attempts.lock() {
        Ok(value) => value,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "relay_unavailable",
                "relay state is unavailable",
            )
        }
    };
    let expiry = match app.relay.pairing_expires.lock() {
        Ok(value) => *value,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "relay_unavailable",
                "relay state is unavailable",
            )
        }
    };
    if *attempts >= MAX_PAIR_ATTEMPTS || Instant::now() >= expiry {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "pairing_rejected",
            "pairing code is invalid or expired",
        );
    }
    *attempts = attempts.saturating_add(1);
    let candidate: [u8; 32] = Sha256::digest(request.code.as_bytes()).into();
    let expected = match app.relay.pairing_hash.lock() {
        Ok(value) => *value,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "relay_unavailable",
                "relay state is unavailable",
            )
        }
    };
    if !bool::from(candidate.ct_eq(&expected)) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "pairing_rejected",
            "pairing code is invalid or expired",
        );
    }
    let token = match issue_install_token(&app.relay) {
        Ok(token) => token,
        Err(response) => return *response,
    };
    // A successful exchange consumes the pairing code permanently.
    *attempts = MAX_PAIR_ATTEMPTS;
    tracing::info!("browser extension paired");
    Json(serde_json::json!({"ok":true,"token":token})).into_response()
}

fn relay_rate_limit_allows(request_times: &mut VecDeque<Instant>, now: Instant) -> bool {
    request_times.retain(|time| now.duration_since(*time) < Duration::from_secs(60));
    if request_times.len() >= MAX_RELAY_REQUESTS_PER_MINUTE {
        return false;
    }
    request_times.push_back(now);
    true
}

fn authenticated_request(app: &crate::AppState, headers: &HeaderMap) -> Result<(), Box<Response>> {
    authenticated_request_with_origin(&app.relay, headers, relay_origin_is_allowed(headers))
}

fn authenticated_request_with_origin(
    relay: &RelayState,
    headers: &HeaderMap,
    origin_allowed: bool,
) -> Result<(), Box<Response>> {
    authenticated_request_with_origin_mode(relay, headers, origin_allowed, local_relay_enabled())
}

fn authenticated_request_with_origin_mode(
    relay: &RelayState,
    headers: &HeaderMap,
    origin_allowed: bool,
    local_mode: bool,
) -> Result<(), Box<Response>> {
    if !origin_allowed {
        return Err(Box::new(json_error(
            StatusCode::FORBIDDEN,
            "extension_origin_rejected",
            "the configured browser extension origin is required",
        )));
    }
    // Proxies and HTTP stacks can disagree about whether the first or last
    // duplicate security header wins. Reject duplicates before authentication
    // or nonce replay checks, while preserving existing missing-credential
    // error responses for backward-compatible clients.
    for name in [
        header::AUTHORIZATION.as_str(),
        "x-relay-timestamp",
        "x-relay-nonce",
    ] {
        if headers.get_all(name).iter().count() > 1 {
            return Err(Box::new(json_error(
                StatusCode::BAD_REQUEST,
                "relay_auth_headers_ambiguous",
                "duplicate relay authentication headers are not permitted",
            )));
        }
    }
    if !local_mode {
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        let token = authorization.and_then(|value| value.strip_prefix("Bearer "));
        let Some(token) = token else {
            return Err(Box::new(json_error(
                StatusCode::UNAUTHORIZED,
                "relay_auth_required",
                "a paired extension token is required",
            )));
        };
        let candidate: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let token_slot = relay.install_token_hash.lock().map_err(|_| {
            Box::new(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "relay_unavailable",
                "relay state is unavailable",
            ))
        })?;
        let Some(expected) = token_slot.as_ref() else {
            return Err(Box::new(json_error(
                StatusCode::UNAUTHORIZED,
                "relay_auth_required",
                "the extension is not paired",
            )));
        };
        if !bool::from(candidate.ct_eq(expected)) {
            return Err(Box::new(json_error(
                StatusCode::UNAUTHORIZED,
                "relay_auth_required",
                "the paired extension token is invalid",
            )));
        }
        drop(token_slot);
    }

    let timestamp = headers
        .get("x-relay-timestamp")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    if timestamp.is_none_or(|timestamp| now.abs_diff(timestamp) > REQUEST_SKEW_SECONDS as u64) {
        return Err(Box::new(json_error(
            StatusCode::UNAUTHORIZED,
            "relay_request_expired",
            "relay request timestamp is missing or expired",
        )));
    }
    let nonce = headers
        .get("x-relay-nonce")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if nonce.len() < 32 || nonce.len() > 128 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "relay_nonce_invalid",
            "relay request nonce is invalid",
        )));
    }
    let mut nonces = relay.used_nonces.lock().map_err(|_| {
        Box::new(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "relay_unavailable",
            "relay state is unavailable",
        ))
    })?;
    nonces.retain(|_, inserted| inserted.elapsed() < NONCE_RETENTION);
    if nonces.contains_key(nonce) {
        return Err(Box::new(json_error(
            StatusCode::UNAUTHORIZED,
            "relay_nonce_reused",
            "relay request nonce has already been used",
        )));
    }
    if nonces.len() >= 10_000 {
        return Err(Box::new(json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "relay_rate_limited",
            "too many relay requests; retry shortly",
        )));
    }
    let now = Instant::now();
    let mut request_times = relay.request_times.lock().map_err(|_| {
        Box::new(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "relay_unavailable",
            "relay state is unavailable",
        ))
    })?;
    if !relay_rate_limit_allows(&mut request_times, now) {
        return Err(Box::new(json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "relay_rate_limited",
            "too many relay requests; retry shortly",
        )));
    }
    nonces.insert(nonce.to_owned(), now);
    Ok(())
}

/// An explicit extension-approved account read uses *only* the current warm
/// Obscura Page. The fixed report deliberately cannot certify any Chrome
/// capture, encrypted persistence or applied replay generation.
const ACCOUNT_PROBE_QUEUE_TIMEOUT: Duration = Duration::from_secs(2);
const ACCOUNT_PROBE_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

fn account_probe_result(
    provider: &str,
    verdict: crate::browser::pool::FirstPartyAccountVerdict,
) -> (&'static str, &'static str) {
    use crate::browser::pool::FirstPartyAccountVerdict;
    // Each reason names the contract that produced it: ChatGPT's session
    // check, or Meta AI's server-rendered viewer flags (#1329).
    let metaai = provider == "metaai";
    match verdict {
        FirstPartyAccountVerdict::Verified if metaai => ("verified", "first_party_viewer_flags"),
        FirstPartyAccountVerdict::ExplicitUnauthenticated if metaai => {
            ("unauthenticated", "provider_reports_signed_out")
        }
        FirstPartyAccountVerdict::Verified => ("verified", "first_party_session_confirmed"),
        FirstPartyAccountVerdict::ExplicitUnauthenticated => {
            ("unauthenticated", "provider_rejected_session")
        }
        FirstPartyAccountVerdict::Unknown => ("unknown", "first_party_check_inconclusive"),
        FirstPartyAccountVerdict::Unsupported => {
            ("unsupported", "account_verifier_not_established")
        }
    }
}

/// Distinguish configuration from unsupported first-party account evidence.
/// Disabled providers cannot be probed, regardless of whether their account
/// verification contract is implemented. This classification performs no IO.
fn account_probe_preflight_result(
    _provider: &str,
    enabled: bool,
) -> Option<(&'static str, &'static str)> {
    if !enabled {
        Some(("unknown", "provider_disabled"))
    } else {
        None
    }
}

fn account_probe_worker_consistent(start: u64, end: u64, alive: bool) -> bool {
    alive && start == end
}

fn account_probe_record(
    provider: &'static str,
    verdict: &'static str,
    reason: &'static str,
    worker_generation: Option<u64>,
) -> serde_json::Value {
    // No source account ID, cookie/body, URL, request parameters or credential
    // fingerprint can enter this fixed response. The attempt UUID is random,
    // not credential-derived or a claim that the Chrome snapshot was applied.
    serde_json::json!({
        "schema_version": 1,
        "provider": provider,
        "context": "obscura_warm_page",
        "authentication": verdict,
        "reason": reason,
        "checked_at_utc": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "attempt_id": uuid::Uuid::new_v4().to_string(),
        "worker_generation": worker_generation,
        "exported_snapshot_verified": false,
        "applied_snapshot_verified": false
    })
}

fn account_probe_response(
    provider: &'static str,
    verdict: &'static str,
    reason: &'static str,
    worker_generation: Option<u64>,
) -> Response {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(account_probe_record(
            provider,
            verdict,
            reason,
            worker_generation,
        )),
    )
        .into_response()
}

/// Explicit one-shot, POST-only, first-party account check for an authorized
/// browser extension. Unlike /relay/v1/status, this has NO CLI/no-Origin
/// exception, cannot be polled automatically and never invokes PageSession
/// import, sends chat, navigates or mutates the owner vault.
pub async fn verify_first_party_account(
    State(app): State<Arc<crate::AppState>>,
    headers: HeaderMap,
    Path(provider): Path<String>,
) -> Response {
    if !headers.contains_key(header::ORIGIN) {
        return json_error(
            StatusCode::FORBIDDEN,
            "extension_origin_rejected",
            "the configured browser extension origin is required",
        );
    }
    if let Err(response) = authenticated_request(&app, &headers) {
        return *response;
    }
    let provider_name = match provider.as_str() {
        "chatgpt" => "chatgpt",
        "metaai" => "metaai",
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "unsupported_account_probe",
                "first-party account probe is only supported for active recovery providers",
            )
        }
    };
    // A disabled provider is not an account-verifier attempt. Enabled ChatGPT
    // and Meta AI (#1329: its server-rendered viewer flags) are read in page.
    let enabled = app.cfg.provider(provider_name).is_some_and(|c| c.enabled);
    if let Some((verdict, reason)) = account_probe_preflight_result(provider_name, enabled) {
        return account_probe_response(provider_name, verdict, reason, None);
    }

    // Relay imports/unlinks hold this same gate until actual browser activation
    // finishes. Keep it held during the read-only check, so a concurrent
    // relink/unlink cannot invalidate the observation before the response.
    let Some(gate) = app.relay.import_gates.for_provider(provider_name) else {
        return account_probe_response(provider_name, "unknown", "relay_unavailable", None);
    };
    let _guard = match tokio::time::timeout(ACCOUNT_PROBE_QUEUE_TIMEOUT, gate.lock_owned()).await {
        Ok(guard) => guard,
        Err(_) => {
            return account_probe_response(provider_name, "unknown", "session_mutation_busy", None);
        }
    };

    // Only the shard that owns this provider matters (#1917): another
    // provider's browser thread restarting cannot void this observation.
    if !app.pool.provider_worker_alive(provider_name) {
        return account_probe_response(provider_name, "unknown", "worker_unavailable", None);
    }
    let start = app.pool.provider_worker_generation(provider_name);
    let check = tokio::time::timeout(
        ACCOUNT_PROBE_WAIT_TIMEOUT,
        app.pool.verify_first_party_account(provider_name),
    )
    .await;
    let end = app.pool.provider_worker_generation(provider_name);
    if !account_probe_worker_consistent(start, end, app.pool.provider_worker_alive(provider_name)) {
        return account_probe_response(provider_name, "unknown", "worker_generation_changed", None);
    }
    let (verdict, reason) = match check {
        Ok(Ok(result)) => {
            // Point-in-time response fence, not a freshness promise through
            // network delivery. Never serialize the internal epoch.
            account_probe_result(
                provider_name,
                result.current_verdict(&app.provider_sessions, provider_name),
            )
        }
        Ok(Err(_)) => ("unknown", "worker_unavailable"),
        Err(_) => ("unknown", "first_party_check_timeout"),
    };
    account_probe_response(provider_name, verdict, reason, Some(end))
}

#[cfg(test)]
mod first_party_account_relay_tests {
    use super::*;

    #[test]
    fn read_only_account_result_categories_never_infer_export_or_application() {
        use crate::browser::pool::FirstPartyAccountVerdict as V;
        assert_eq!(
            account_probe_result("chatgpt", V::Verified),
            ("verified", "first_party_session_confirmed")
        );
        assert_eq!(
            account_probe_result("chatgpt", V::ExplicitUnauthenticated),
            ("unauthenticated", "provider_rejected_session")
        );
        assert_eq!(
            account_probe_result("chatgpt", V::Unknown),
            ("unknown", "first_party_check_inconclusive")
        );
        assert_eq!(
            account_probe_result("chatgpt", V::Unsupported),
            ("unsupported", "account_verifier_not_established")
        );
    }

    #[test]
    fn metaai_probe_reasons_name_the_viewer_flag_contract() {
        use crate::browser::pool::FirstPartyAccountVerdict as V;
        assert_eq!(
            account_probe_result("metaai", V::Verified),
            ("verified", "first_party_viewer_flags")
        );
        assert_eq!(
            account_probe_result("metaai", V::ExplicitUnauthenticated),
            ("unauthenticated", "provider_reports_signed_out")
        );
        assert_eq!(
            account_probe_result("metaai", V::Unknown),
            ("unknown", "first_party_check_inconclusive")
        );
    }

    #[test]
    fn disabled_account_probe_precedes_any_verifier() {
        assert_eq!(
            account_probe_preflight_result("metaai", false),
            Some(("unknown", "provider_disabled"))
        );
        assert_eq!(
            account_probe_preflight_result("chatgpt", false),
            Some(("unknown", "provider_disabled"))
        );
        // Enabled ChatGPT and Meta AI (#1329) reach the bounded, gated
        // read-only verifier. None of the early states claim an account.
        assert_eq!(account_probe_preflight_result("chatgpt", true), None);
        assert_eq!(account_probe_preflight_result("metaai", true), None);
        for (provider, enabled) in [("metaai", false), ("chatgpt", false)] {
            let (verdict, _) = account_probe_preflight_result(provider, enabled).unwrap();
            assert_ne!(verdict, "verified");
        }
    }

    #[test]
    fn warm_page_response_is_redacted_and_snapshot_parity_never_assumed() {
        let response = account_probe_response(
            "chatgpt",
            "verified",
            "first_party_session_confirmed",
            Some(2),
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let (verdict, reason) = account_probe_result(
            "chatgpt",
            crate::browser::pool::FirstPartyAccountVerdict::Verified,
        );
        let fixed = account_probe_record("chatgpt", verdict, reason, Some(2));
        assert_eq!(fixed["schema_version"], 1);
        assert_eq!(fixed["provider"], "chatgpt");
        assert_eq!(fixed["context"], "obscura_warm_page");
        assert_eq!(fixed["authentication"], "verified");
        assert_eq!(fixed["reason"], "first_party_session_confirmed");
        assert_eq!(fixed["worker_generation"], 2);
        // A positive warm Page *still* cannot certify Chrome export/import or
        // actual applied snapshot parity without source-owned lineage.
        assert_eq!(fixed["exported_snapshot_verified"], false);
        assert_eq!(fixed["applied_snapshot_verified"], false);
        assert_eq!(fixed.as_object().unwrap().len(), 10);
        let uuid = fixed["attempt_id"].as_str().unwrap();
        assert!(!uuid::Uuid::parse_str(uuid).unwrap().is_nil());
        let observed = fixed["checked_at_utc"].as_str().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(observed).is_ok());
        let safe = fixed.to_string();
        for source in [
            "secret-cookie-value",
            "private-access-token",
            "https://chatgpt.com/c/private?key=secret",
            "account_id",
            "accessToken",
            "cookie",
            "session_generation",
        ] {
            assert!(!safe.contains(source));
        }
    }

    #[test]
    fn rejects_absent_extension_origin_and_stale_worker_generation() {
        assert!(super::requested_extension_id(&HeaderMap::new()).is_none());
        assert!(!account_probe_worker_consistent(1, 2, true));
        assert!(!account_probe_worker_consistent(2, 2, false));
        assert!(account_probe_worker_consistent(2, 2, true));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://untrusted.example"),
        );
        assert!(super::requested_extension_id(&headers).is_none());
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("chrome-extension://abcdefghijklmnopabcdefghijklmnop"),
        );
        assert!(super::requested_extension_id(&headers).is_some());
        // The actual handler additionally calls authenticated_request, which
        // checks configured extension ID, pairing, timestamp, nonce and rate.
    }
}

/// Browser DOM/login-view observations are not source-backed account proof for
/// the two active recovery targets. Only their actual Obscura first-party
/// verifiers may assert an authenticated account: ChatGPT's session check and
/// Meta AI's server-rendered viewer flags (#1329).
fn source_grounded_account_observation(
    provider: &str,
    legacy_observed: Option<bool>,
    first_party_verified: bool,
) -> Option<bool> {
    match provider {
        "chatgpt" | "metaai" => first_party_verified.then_some(true),
        _ => legacy_observed,
    }
}

fn provider_authentication_status(
    observed: Option<bool>,
    state: crate::provider_state::ProviderSessionState,
    manual_verification_required: bool,
) -> &'static str {
    // An earlier login-view probe may still show a stale composer while the
    // latest chat attempt has proved that credentials expired or a manual
    // challenge blocks the session. Explicit blockers take precedence over
    // opportunistic browser observations.
    if manual_verification_required {
        return "unknown";
    }
    if state == crate::provider_state::ProviderSessionState::NeedsLogin {
        return "needs_login";
    }
    match observed {
        Some(true) => "verified",
        Some(false) => "needs_login",
        // Routability alone (including public model discovery) is not proof of login.
        None => "unknown",
    }
}

/// Fixed-category runtime diagnostics. Never return upstream errors, selectors,
/// URLs, browser storage or credential material in the extension-facing API.
#[allow(clippy::too_many_arguments)]
fn relay_provider_issue(
    provider: &str,
    linked: bool,
    enabled: bool,
    authentication: &str,
    state: crate::provider_state::ProviderSessionState,
    manual_verification_required: bool,
    last_error: Option<&str>,
) -> Option<&'static str> {
    use crate::provider_state::ProviderSessionState;
    if !enabled {
        Some("provider_disabled")
    } else if !linked {
        Some("session_not_linked")
    } else if manual_verification_required {
        Some("manual_verification_required")
    } else if last_error.is_some_and(|error| error.contains("JavaScript assets blocked (HTTP 403)"))
    {
        Some("provider_assets_blocked")
    } else if last_error
        == Some("provider document denied (HTTP 403); check network and browser access")
    {
        Some("provider_document_denied")
    } else if state == ProviderSessionState::NeedsLogin || authentication == "needs_login" {
        Some("needs_login")
    } else if state == ProviderSessionState::Degraded {
        Some("provider_degraded")
    } else if authentication != "verified" && provider != "metaai" {
        Some("authentication_unverified")
    } else {
        None
    }
}

#[cfg(test)]
mod local_relay_security_tests {
    use super::{authenticated_request_with_origin_mode, local_extension_origin_is_allowed};
    use axum::http::{header, HeaderMap, HeaderValue, StatusCode};

    #[test]
    fn normal_websites_and_other_extensions_cannot_control_a_pinned_local_relay() {
        let mut headers = HeaderMap::new();
        let id = "abcdefghijklmnopabcdefghijklmnop";
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://attacker.example"),
        );
        assert!(!local_extension_origin_is_allowed(&headers, None));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("chrome-extension://abcdefghijklmnopabcdefghijklmnop"),
        );
        assert!(local_extension_origin_is_allowed(&headers, None));
        assert!(local_extension_origin_is_allowed(&headers, Some(id)));
        assert!(!local_extension_origin_is_allowed(
            &headers,
            Some("ponmlkjihgfedcbaponmlkjihgfedcba"),
        ));
        headers.remove(header::ORIGIN);
        assert!(!local_extension_origin_is_allowed(&headers, None));
    }

    #[test]
    fn tokenless_local_mode_still_checks_origin_nonce_and_timestamp() {
        let state = super::tests::relay_state_with_token(None);
        let mut headers =
            super::tests::valid_auth_headers("unused", "abcdef0123456789abcdef0123456789");
        headers.remove(header::AUTHORIZATION);
        assert!(authenticated_request_with_origin_mode(&state, &headers, false, true).is_err());
        assert!(authenticated_request_with_origin_mode(&state, &headers, true, false).is_err());
        assert!(authenticated_request_with_origin_mode(&state, &headers, true, true).is_ok());
        let replay = authenticated_request_with_origin_mode(&state, &headers, true, true)
            .expect_err("replayed nonce must be rejected");
        assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);
    }
}

#[cfg(test)]
mod relay_provider_issue_tests {
    use super::relay_provider_issue;
    use crate::provider_state::ProviderSessionState::{Degraded, NeedsLogin, Ready, Unknown};

    #[test]
    fn metaai_unsupported_account_check_is_not_a_chat_failure() {
        for state in [Ready, Unknown] {
            assert_eq!(
                relay_provider_issue("metaai", true, true, "unknown", state, false, None),
                None
            );
            // #1329: a current viewer-flag proof is a positive observation,
            // and its absence (flags can be missing) is still not an issue.
            assert_eq!(
                super::source_grounded_account_observation("metaai", Some(true), true),
                Some(true)
            );
            assert_eq!(
                super::source_grounded_account_observation("metaai", Some(true), false),
                None
            );
        }
        assert_eq!(
            relay_provider_issue("chatgpt", true, true, "unknown", Ready, false, None),
            Some("authentication_unverified")
        );
        for (linked, enabled, auth, state, manual, expected) in [
            (true, false, "unknown", Ready, false, "provider_disabled"),
            (false, true, "unknown", Ready, false, "session_not_linked"),
            (true, true, "needs_login", NeedsLogin, false, "needs_login"),
            (true, true, "unknown", Degraded, false, "provider_degraded"),
            (
                true,
                true,
                "unknown",
                Ready,
                true,
                "manual_verification_required",
            ),
        ] {
            assert_eq!(
                relay_provider_issue("metaai", linked, enabled, auth, state, manual, None),
                Some(expected)
            );
        }
    }

    #[test]
    fn diagnostics_are_fixed_categories_not_upstream_error_text() {
        let blocked = relay_provider_issue(
            "chatgpt",
            true,
            true,
            "unknown",
            Degraded,
            false,
            Some("JavaScript assets blocked (HTTP 403): cookie=private"),
        );
        assert_eq!(blocked, Some("provider_assets_blocked"));

        let document = relay_provider_issue(
            "chatgpt",
            true,
            true,
            "unknown",
            Degraded,
            false,
            Some("provider document denied (HTTP 403); check network and browser access"),
        );
        assert_eq!(document, Some("provider_document_denied"));
        let untrusted = relay_provider_issue(
            "chatgpt",
            true,
            true,
            "unknown",
            Degraded,
            false,
            Some("untrusted document denied (HTTP 403) token=secret"),
        );
        assert_eq!(untrusted, Some("provider_degraded"));

        let manual = relay_provider_issue(
            "chatgpt",
            true,
            true,
            "unknown",
            Degraded,
            true,
            Some("cookie=private"),
        );
        assert_eq!(manual, Some("manual_verification_required"));

        let needs_login = relay_provider_issue(
            "chatgpt",
            true,
            true,
            "needs_login",
            NeedsLogin,
            false,
            None,
        );
        assert_eq!(needs_login, Some("needs_login"));

        let verified = relay_provider_issue("chatgpt", true, true, "verified", Ready, false, None);
        assert_eq!(verified, None);

        let unverified =
            relay_provider_issue("chatgpt", true, true, "unknown", Unknown, false, None);
        assert_eq!(unverified, Some("authentication_unverified"));

        let missing = relay_provider_issue("chatgpt", false, true, "unknown", Unknown, false, None);
        assert_eq!(missing, Some("session_not_linked"));
    }
}

async fn optional_login_observations(
    observations: impl std::future::Future<
        Output = anyhow::Result<Vec<crate::browser::pool::LoginActiveInfo>>,
    >,
) -> Vec<crate::browser::pool::LoginActiveInfo> {
    // Provider probes share the browser thread and can block its command queue.
    // The dashboard can still report saved sessions and cached lifecycle state.
    tokio::time::timeout(Duration::from_millis(500), observations)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

pub async fn status(State(app): State<Arc<crate::AppState>>, headers: HeaderMap) -> Response {
    // Local no-Origin clients may inspect this read-only endpoint. The
    // authority middleware still rejects non-local Host / cross-origin reads.
    if !(local_relay_enabled() && !headers.contains_key(header::ORIGIN)) {
        if let Err(response) = authenticated_request(&app, &headers) {
            return *response;
        }
    }
    // A Docker installation may not have an embedded login worker. Keep the
    // saved-session dashboard available and treat live verification as unknown.
    let active = optional_login_observations(app.pool.login_status_all()).await;
    const PROVIDERS: [&str; 10] = [
        "qwen",
        "metaai",
        "claude",
        "chatgpt",
        "gemini",
        "grok",
        "mistral",
        "perplexity",
        "manus",
        "lumo",
    ];
    // Session loading may decrypt multiple vault records and read disk. Keep
    // it off the async HTTP reactor; return presence flags only, not secrets.
    let oauth = app.cfg.provider("chatgpt").is_some_and(|p| p.uses_oauth());
    let session_presence = bounded_session_status_scan(RELAY_STATUS_SCAN_TIMEOUT, move || {
        PROVIDERS
            .iter()
            .map(|provider| {
                if oauth && *provider == "chatgpt" {
                    crate::chatgpt_oauth::linked_snapshot()
                } else {
                    crate::session::load_session_file(provider).map(|s| s.is_some())
                }
            })
            .collect::<anyhow::Result<Vec<_>>>()
    })
    .await;
    let session_presence = match session_presence {
        Ok(Ok(presence)) => presence,
        Ok(Err(_)) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "session_status_unavailable",
                "provider session status could not be read; check vault configuration",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::GATEWAY_TIMEOUT,
                "session_status_timeout",
                "provider session status scan timed out; retry after checking vault storage",
            );
        }
    };
    let mut providers = Vec::new();
    let mut issues = Vec::new();
    for (provider, session_present) in PROVIDERS.into_iter().zip(session_presence) {
        let enabled = app
            .cfg
            .provider(provider)
            .is_some_and(|config| config.enabled);
        // Report the embedded browser's observed state only when available.
        // Saved cookies alone are never proof of a valid provider login.
        let legacy_observed = active
            .iter()
            .find(|item| item.provider == provider)
            .and_then(|item| item.logged_in);
        let observed = source_grounded_account_observation(
            provider,
            legacy_observed,
            enabled && session_present && app.provider_sessions.credentials_verified(provider),
        );
        let runtime = app.provider_sessions.status(provider);
        let lifecycle = runtime.state;
        let manual_verification_required =
            app.provider_sessions.manual_challenge_required(provider);
        let via_oauth = oauth && provider == "chatgpt";
        let authentication = if via_oauth {
            if session_present
                && lifecycle != crate::provider_state::ProviderSessionState::NeedsLogin
            {
                "verified"
            } else {
                "needs_login"
            }
        } else {
            provider_authentication_status(observed, lifecycle, manual_verification_required)
        };
        let issue = relay_provider_issue(
            provider,
            session_present,
            enabled,
            authentication,
            lifecycle,
            manual_verification_required,
            runtime.last_error.as_deref(),
        );
        if let Some(code) = issue {
            issues.push(serde_json::json!({"provider":provider,"code":code}));
        }
        let (activation, activation_issue, activation_pending_age) =
            app.relay.activation_states.diagnostics(provider);
        providers.push(serde_json::json!({
            "provider": provider,
            "connection_method": if via_oauth { "chatgpt_oauth" } else { "browser" },
            "linked": session_present,
            "activation": activation,
            "activation_issue": activation_issue,
            "activation_pending_age": activation_pending_age,
            "enabled": enabled,
            "authentication": authentication,
            // Capability is independent of chat readiness or a login attempt.
            "account_verification": (provider == "metaai").then_some("unsupported"),
            "availability": lifecycle.as_str(),
            "manual_verification_required": manual_verification_required,
            // Owner-scoped, bounded last failed request, never upstream text.
            "last_failed_request": app.provider_sessions.last_failed_request(provider),
            "issue": issue,
        }));
    }
    Json(serde_json::json!({"ok":true,"providers":providers,"issues":issues,"vault_mode":std::env::var("CHAT_GATEWAY_SESSION_STORE").as_deref()==Ok("vault")})).into_response()
}

/// Relay import validates, encrypts and writes a credential snapshot. Those
/// operations involve blocking disk I/O and must not stall the async HTTP
/// reactor while a browser worker is also being activated.
/// A task-join failure is an infrastructure fault, not evidence that the
/// submitted credentials were malformed. Keep the public error generic.
#[derive(Debug)]
struct RelaySnapshotWorkerUnavailable;

impl std::fmt::Display for RelaySnapshotWorkerUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("relay session persistence worker unavailable")
    }
}

impl std::error::Error for RelaySnapshotWorkerUnavailable {}

async fn session_snapshot_io_off_reactor<T: Send + 'static>(
    operation: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| anyhow::Error::new(RelaySnapshotWorkerUnavailable))?
}

/// A status scan is read-only: the caller may stop waiting without making
/// another import or losing a valid vault snapshot. The blocking thread may
/// finish later, so do not apply this timeout wrapper to credential writes.
async fn bounded_session_status_scan<T: Send + 'static>(
    wait: Duration,
    operation: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<anyhow::Result<T>, tokio::time::error::Elapsed> {
    tokio::time::timeout(wait, session_snapshot_io_off_reactor(operation)).await
}

#[cfg(test)]
mod relay_persist_off_reactor_tests {
    use super::{bounded_session_status_scan, session_snapshot_io_off_reactor};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_persistence_runs_off_the_async_request_thread() {
        let request_thread = std::thread::current().id();
        let observed = Arc::new(Mutex::new(None));
        let worker_observed = Arc::clone(&observed);
        session_snapshot_io_off_reactor(move || {
            *worker_observed.lock().unwrap() = Some(std::thread::current().id());
            Ok(())
        })
        .await
        .unwrap();
        let worker_thread = observed.lock().unwrap().unwrap();
        assert_ne!(worker_thread, request_thread);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_presence_scan_runs_off_reactor_and_returns_only_flags() {
        let reactor_thread = std::thread::current().id();
        let (scanner_thread, flags) = session_snapshot_io_off_reactor(|| {
            Ok((std::thread::current().id(), vec![true, false, true]))
        })
        .await
        .unwrap();
        assert_ne!(reactor_thread, scanner_thread);
        assert_eq!(flags, vec![true, false, true]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stalled_vault_status_scan_times_out_without_blocking_async_requests() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let result = bounded_session_status_scan(Duration::from_millis(20), move || {
            blocked.recv()?;
            Ok(vec![true, false])
        })
        .await;
        assert!(result.is_err(), "status scan must have a bounded HTTP wait");
        // A previously dispatched read-only task can finish safely after the
        // caller stops waiting; do not let the test strand a blocking thread.
        release.send(()).unwrap();
    }

    #[tokio::test]
    async fn bounded_status_scan_propagates_success_and_storage_failure() {
        let success = bounded_session_status_scan(Duration::from_secs(1), || Ok(vec![true, false]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(success, vec![true, false]);
        let failure = bounded_session_status_scan::<()>(Duration::from_secs(1), || {
            anyhow::bail!("synthetic vault status failure")
        })
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(failure.to_string(), "synthetic vault status failure");
    }

    #[tokio::test]
    async fn persistence_failure_is_propagated_before_activation() {
        let failed =
            session_snapshot_io_off_reactor::<()>(|| anyhow::bail!("synthetic snapshot rejection"))
                .await
                .unwrap_err();
        assert_eq!(failed.to_string(), "synthetic snapshot rejection");
    }
}

/// Never expose arbitrary error strings returned by credential import in
/// telemetry; storage/validation errors may contain private file paths or
/// values supplied by the extension. Emit only this fixed category.
fn relay_import_failure_category(error: &anyhow::Error) -> &'static str {
    if error
        .downcast_ref::<RelaySnapshotWorkerUnavailable>()
        .is_some()
    {
        "persistence_worker_unavailable"
    } else if error
        .downcast_ref::<crate::session::RelayMissingCookiesError>()
        .is_some()
    {
        "missing_session_cookies"
    } else if let Some(rejected) = error.downcast_ref::<crate::session::RelaySnapshotRejected>() {
        rejected.0
    } else {
        "snapshot_rejected"
    }
}

/// Unlink errors may contain private vault paths or provider-supplied text.
/// The response is already redacted; preserve the same boundary for log data.
fn relay_unlink_failure_category(error: &anyhow::Error) -> &'static str {
    if error
        .downcast_ref::<crate::browser::pool::BrowserWorkerUnavailableError>()
        .is_some()
    {
        "browser_worker_unavailable"
    } else {
        "session_revocation_failed"
    }
}

#[cfg(test)]
mod relay_unlink_diagnostic_redaction_tests {
    #[test]
    fn unlink_error_category_never_includes_private_upstream_text() {
        let secret = anyhow::anyhow!("cookie=very-secret; bearer=private; /vault/token");
        assert_eq!(
            super::relay_unlink_failure_category(&secret),
            "session_revocation_failed"
        );
        let worker = anyhow::Error::new(crate::browser::pool::BrowserWorkerUnavailableError);
        assert_eq!(
            super::relay_unlink_failure_category(&worker),
            "browser_worker_unavailable"
        );
    }
}

#[cfg(test)]
mod relay_import_diagnostic_redaction_tests {
    #[test]
    fn a_rejected_snapshot_logs_its_fixed_reason() {
        let error = anyhow::Error::new(crate::session::RelaySnapshotRejected(
            "cookie_value_charset_invalid",
        ));
        assert_eq!(
            super::relay_import_failure_category(&error),
            "cookie_value_charset_invalid"
        );
        let other = anyhow::anyhow!("vault path /private/example");
        assert_eq!(
            super::relay_import_failure_category(&other),
            "snapshot_rejected"
        );
    }

    #[test]
    fn worker_failure_has_distinct_redacted_category() {
        let error = anyhow::Error::new(super::RelaySnapshotWorkerUnavailable);
        let label = super::relay_import_failure_category(&error);
        assert_eq!(label, "persistence_worker_unavailable");
        assert!(!label.contains("cookie"));
    }

    #[tokio::test]
    async fn join_failure_is_typed_without_leaking_panic_payload() {
        let failure = super::session_snapshot_io_off_reactor::<()>(|| {
            panic!("synthetic sensitive-looking token");
        })
        .await
        .unwrap_err();
        assert!(failure
            .downcast_ref::<super::RelaySnapshotWorkerUnavailable>()
            .is_some());
        assert!(!failure
            .to_string()
            .contains("synthetic sensitive-looking token"));
    }

    #[test]
    fn empty_cookie_capture_has_specific_redacted_diagnostic() {
        let error = anyhow::Error::new(crate::session::RelayMissingCookiesError);
        assert_eq!(
            super::relay_import_failure_category(&error),
            "missing_session_cookies"
        );
        assert!(!super::relay_import_failure_category(&error).contains('@'));
    }

    #[test]
    fn import_error_labels_cannot_forward_secret_error_text() {
        let error = anyhow::anyhow!("cookie=very-secret; bearer=private; user=person@example.test");
        let label = super::relay_import_failure_category(&error);
        assert_eq!(label, "snapshot_rejected");
        assert!(!label.contains("very-secret"));
        assert!(!label.contains("private"));
        assert!(!label.contains('@'));
    }
}

pub async fn import_session(
    State(app): State<Arc<crate::AppState>>,
    headers: HeaderMap,
    Path(provider): Path<String>,
    Json(file): Json<crate::session::SessionFile>,
) -> Response {
    if let Err(response) = authenticated_request(&app, &headers) {
        return *response;
    }
    if !app
        .cfg
        .provider(&provider)
        .is_some_and(|config| config.enabled)
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "provider_not_enabled",
            "provider must be enabled before its browser session can be linked",
        );
    }
    if app.cfg.provider(&provider).is_some_and(|p| p.uses_oauth()) {
        return json_error(
            StatusCode::CONFLICT,
            "provider_uses_oauth",
            "ChatGPT uses account sign-in; browser cookie linking is not used for this provider",
        );
    }
    let import_started = Instant::now();
    let gate = match app.relay.import_gates.for_provider(&provider) {
        Some(gate) => gate,
        None => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "session_import_unavailable",
                "relay import queue unavailable; retry after service recovery",
            )
        }
    };
    let provider_import_guard =
        match tokio::time::timeout(RELAY_IMPORT_QUEUE_TIMEOUT, gate.lock_owned()).await {
            Ok(guard) => guard,
            Err(_) => {
                let queued_ms = import_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                app.metrics.record_relay_import_phase("queue", queued_ms);
                app.metrics.record_relay_import_phase("total", queued_ms);
                return json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "session_import_busy",
                    "provider import is busy; retry after the earlier import completes",
                );
            }
        };
    app.metrics.record_relay_import_phase(
        "queue",
        import_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
    );
    // Enqueueing or persisting a candidate does not change the active
    // browser context. Preserve its existing account proof on persistence
    // rejection or a fail-closed replay guard. The worker starts a fresh
    // verification epoch only AFTER non-destructive replay checks pass.
    // Explicit unlink/reset and worker restart still invalidate old proofs.
    let tail_metrics_app = Arc::clone(&app);
    // A version that is finishing its last turn saves the session it used.
    // Import after that, so the older session cannot replace the new one.
    let provider_use = match app.pool.join_for_change(&provider).await {
        Ok(provider_use) => provider_use,
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "session_import_busy",
                "another gateway version is finishing with this provider; retry shortly",
            )
        }
    };
    let task = run_provider_mutation_detached_with_tail(provider_import_guard, async move {
        let _provider_use = provider_use;
        let store_started = Instant::now();
        let provider_for_persist = provider.clone();
        let imported = session_snapshot_io_off_reactor(move || {
            crate::session::import_relay_session(&provider_for_persist, &file)
        })
        .await;
        let vault_ms = store_started.elapsed().as_millis();
        app.metrics
            .record_relay_import_phase("persist", vault_ms.min(u64::MAX as u128) as u64);
        // A rejected snapshot has no activation phase. Still record one total
        // duration so import latency distributions include failed attempts.
        if imported.is_err() {
            app.metrics.record_relay_import_phase(
                "total",
                import_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            );
        }
        match imported {
            Ok(()) => {
                let activation_started = Instant::now();
                // Record actual activation, not just the saved credential
                // snapshot. This says nothing about authenticated login.
                let generation = app.relay.activation_states.begin(&provider);
                // Keep the queued/active browser refresh alive after the
                // bounded HTTP wait, including while the browser is executing
                // an already-dispatched, non-cancellable session replacement.
                let refresh_app = Arc::clone(&app);
                let refresh_provider = provider.clone();
                let mut refresh = tokio::spawn(async move {
                    refresh_app.pool.refresh_session(&refresh_provider).await
                });
                let activated =
                    bounded_session_activation(RELAY_SESSION_ACTIVATION_TIMEOUT, &mut refresh).await;
                // The bounded HTTP timeout is a pending, non-terminal result.
                // Only the browser refresh's actual completion changes Ready
                // or Failed; never classify saved cookies as verified login.
                match &activated {
                    Ok(Ok(Ok(()))) => {
                        app.relay.activation_states.finish(&provider, generation, None);
                    }
                    Ok(Ok(Err(error))) => {
                        app.relay.activation_states.finish(
                            &provider,
                            generation,
                            Some(relay_activation_error_kind(error)),
                        );
                    }
                    Ok(Err(_)) => {
                        app.relay.activation_states.finish(
                            &provider,
                            generation,
                            Some(RelayActivationIssue::WorkerUnavailable),
                        );
                    }
                    Err(_) => app.relay.activation_states.mark_wait_expired(&provider, generation),
                }
                let pending_refresh = if activated.is_err() {
                    // A timeout returns to HTTP while activation continues.
                    // Keep the provider gate owned until the real worker joins;
                    // record its eventual result only for this generation.
                    let late_states = Arc::clone(&app.relay.activation_states);
                    let late_provider = provider.clone();
                    Some(tokio::spawn(async move {
                        let issue = match refresh.await {
                            Ok(Ok(())) => None,
                            Ok(Err(error)) => Some(relay_activation_error_kind(&error)),
                            Err(_) => Some(RelayActivationIssue::WorkerUnavailable),
                        };
                        late_states.finish(&late_provider, generation, issue);
                    }))
                } else {
                    None
                };
                app.metrics.record_relay_import_phase(
                    "activate",
                    activation_started
                        .elapsed()
                        .as_millis()
                        .min(u64::MAX as u128) as u64,
                );
                // Includes activation successes, failures and bounded timeouts.
                app.metrics.record_relay_import_phase(
                    "total",
                    import_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                );
                let reply = relay_activation_reply(&activated);
                let activation_ms = activation_started.elapsed().as_millis();
                match reply {
                    RelayActivationReply::Active => tracing::info!(
                        provider,
                        vault_ms,
                        activation_ms,
                        "browser relay session persisted and activation request completed"
                    ),
                    RelayActivationReply::LiveSessionPreserved => tracing::info!(
                        provider,
                        vault_ms,
                        activation_ms,
                        "browser relay session saved; live session preserved, replay deferred"
                    ),
                    RelayActivationReply::Failed => tracing::warn!(
                        provider,
                        vault_ms,
                        activation_ms,
                        "browser relay session saved but activation failed"
                    ),
                    RelayActivationReply::WaitExpired => tracing::warn!(
                        provider,
                        vault_ms,
                        activation_ms,
                        "browser relay activation wait expired; saved credentials retained for retry"
                    ),
                }
                let response = reply.into_response(&provider);
                (response, pending_refresh)
            }
            Err(error) => {
                let category = relay_import_failure_category(&error);
                tracing::warn!(
                    provider,
                    category,
                    "browser relay session import unsuccessful"
                );
                let response = if category == "persistence_worker_unavailable" {
                    json_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "session_import_unavailable",
                        "relay persistence worker unavailable; retry after service recovery",
                    )
                } else if category == "missing_session_cookies" {
                    json_error(
                        StatusCode::BAD_REQUEST,
                        "session_missing_credentials",
                        "no provider cookies were captured; sign in to the provider and retry linking",
                    )
                } else {
                    // The category is fixed text without credential content.
                    (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({"error": {
                            "code": "session_import_rejected",
                            "reason": category,
                            "message": format!(
                                "session was rejected by gateway validation (reason: {category}); the saved session was kept"
                            ),
                        }})),
                    )
                        .into_response()
                };
                (response, None)
            }
        }
    }, move |elapsed_ms| {
        tail_metrics_app
            .metrics
            .record_relay_import_phase("activation_tail", elapsed_ms);
    })
    .await;
    match task {
        Ok(response) => response,
        Err(_) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "session_import_unavailable",
            "relay import worker unavailable; check provider status before retrying",
        ),
    }
}

pub async fn unlink(
    State(app): State<Arc<crate::AppState>>,
    headers: HeaderMap,
    Path(provider): Path<String>,
) -> Response {
    if let Err(response) = authenticated_request(&app, &headers) {
        return *response;
    }
    // Validate before creating a gate: untrusted path parameters must not
    // grow the gate map beyond the supported provider catalog.
    if crate::providers::Provider::from_name(&provider).is_none() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "unknown_provider",
            "provider is not supported by this gateway",
        );
    }
    if app.cfg.provider(&provider).is_some_and(|p| p.uses_oauth()) {
        return json_error(
            StatusCode::CONFLICT,
            "provider_uses_oauth",
            "Use chatgpt-disconnect to revoke this account connection",
        );
    }
    let gate = match app.relay.import_gates.for_provider(&provider) {
        Some(gate) => gate,
        None => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "session_unlink_unavailable",
                "provider session revocation queue unavailable; retry",
            )
        }
    };
    // Hold the gate until the browser worker has finished deleting both the
    // live session and vault snapshot. A concurrent import must not restore
    // credentials after successful unlink.
    let provider_unlink_guard =
        match tokio::time::timeout(RELAY_IMPORT_QUEUE_TIMEOUT, gate.lock_owned()).await {
            Ok(guard) => guard,
            Err(_) => {
                return json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "session_unlink_busy",
                    "provider session import or unlink is busy; retry revocation",
                )
            }
        };
    let task = run_provider_mutation_detached(provider_unlink_guard, async move {
        match app.pool.unlink_session(&provider).await {
            Ok(removed) => {
                if !matches!(provider.as_str(), "chatgpt" | "metaai") {
                    app.provider_sessions.record_unlinked(&provider);
                }
                app.relay.activation_states.revoke(&provider);
                tracing::info!(
                    provider,
                    "browser relay provider unlinked from embedded browser and persistent storage"
                );
                Json(serde_json::json!({"ok":true,"provider":provider,"unlinked":removed}))
                    .into_response()
            }
            Err(error) => {
                tracing::warn!(
                    provider,
                    category = relay_unlink_failure_category(&error),
                    "browser relay provider unlink incomplete"
                );
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "unlink_failed",
                    "provider session could not be fully revoked; saved data was retained when cleanup failed",
                )
            }
        }
    })
    .await;
    match task {
        Ok(response) => response,
        Err(_) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "session_unlink_unavailable",
            "provider session revocation worker unavailable; check status and retry",
        ),
    }
}

pub async fn unpair(State(app): State<Arc<crate::AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = authenticated_request(&app, &headers) {
        return *response;
    }
    if let Ok(mut pending) = app.relay.approval.lock() {
        *pending = None;
    }
    match app.relay.install_token_hash.lock() {
        Ok(mut token) => {
            if delete_install_token_hash().is_err() {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "relay_unavailable",
                    "could not revoke persisted extension state",
                );
            }
            *token = None;
            tracing::info!("browser extension unpaired");
            Json(serde_json::json!({"ok":true,"paired":false})).into_response()
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "relay_unavailable",
            "relay state is unavailable",
        ),
    }
}

pub async fn preflight(uri: Uri, headers: HeaderMap) -> Response {
    if !relay_request_origin_is_allowed(uri.path(), &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&origin) {
        headers.insert("access-control-allow-origin", value);
    }
    headers.insert(
        "access-control-allow-methods",
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    headers.insert(
        "access-control-allow-headers",
        HeaderValue::from_static("authorization, content-type, x-relay-timestamp, x-relay-nonce"),
    );
    headers.insert("vary", HeaderValue::from_static("Origin"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dashboard_remains_available_when_browser_observations_stall_or_fail() {
        let stalled = std::future::pending();
        let observations =
            tokio::time::timeout(Duration::from_secs(2), optional_login_observations(stalled))
                .await
                .expect("dashboard must not wait for a stalled browser worker");
        assert!(observations.is_empty());
        let failed =
            optional_login_observations(async { Err(anyhow::anyhow!("worker stopped")) }).await;
        assert!(failed.is_empty());
    }

    #[tokio::test]
    async fn dashboard_keeps_available_live_login_observations() {
        let observations = optional_login_observations(async {
            Ok(vec![crate::browser::pool::LoginActiveInfo {
                provider: "chatgpt".into(),
                url: "https://chatgpt.com/".into(),
                title: String::new(),
                logged_in: Some(true),
                input_found: true,
                state: "ready".into(),
            }])
        })
        .await;
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].logged_in, Some(true));
    }

    #[test]
    fn approval_requires_top_level_navigation_not_script_or_frame() {
        for (mode, destination, allowed) in [
            ("navigate", "document", true),
            ("cors", "empty", false),
            ("navigate", "iframe", false),
            ("same-origin", "empty", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("sec-fetch-mode", HeaderValue::from_static(mode));
            headers.insert("sec-fetch-dest", HeaderValue::from_static(destination));
            assert_eq!(approval_navigation_is_allowed(&headers), allowed);
        }
        assert!(!approval_navigation_is_allowed(&HeaderMap::new()));
    }

    #[test]
    fn reconnect_replaces_stale_approval_without_reusing_capabilities() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("chrome-extension://abcdefghijklmnopabcdefghijklmnop"),
        );
        let mut pending = None;
        let (old_id, old_secret) = replace_pending_approval(&mut pending, &headers).unwrap();
        let old_csrf = pending.as_ref().unwrap().csrf.clone();
        // Even an approved but not yet claimed request must not authorize
        // the replacement request: each connection needs local approval.
        pending.as_mut().unwrap().approved = true;
        let (new_id, new_secret) = replace_pending_approval(&mut pending, &headers).unwrap();
        let current = pending.as_ref().unwrap();
        assert_ne!(old_id, new_id);
        assert_ne!(old_secret, new_secret);
        assert_ne!(old_csrf, current.csrf);
        assert_eq!(current.id, new_id);
        assert_eq!(current.poll_secret, new_secret);
        assert!(!current.approved);
        assert_eq!(current.extension_id, "abcdefghijklmnopabcdefghijklmnop");
        assert!(current.expires > Instant::now());
    }

    #[test]
    fn reconnect_cannot_displace_another_extension_approval() {
        let mut original = HeaderMap::new();
        original.insert(
            header::ORIGIN,
            HeaderValue::from_static("chrome-extension://abcdefghijklmnopabcdefghijklmnop"),
        );
        let mut other = HeaderMap::new();
        other.insert(
            header::ORIGIN,
            HeaderValue::from_static("chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        );
        let mut pending = None;
        let (first_id, first_secret) = replace_pending_approval(&mut pending, &original).unwrap();
        assert!(replace_pending_approval(&mut pending, &other).is_err());
        assert_eq!(pending.as_ref().unwrap().id, first_id);
        assert_eq!(pending.as_ref().unwrap().poll_secret, first_secret);
        pending.as_mut().unwrap().expires = Instant::now() - Duration::from_secs(1);
        assert!(replace_pending_approval(&mut pending, &other).is_ok());
    }

    #[test]
    fn requested_identity_only_accepts_exact_chrome_extension_origins() {
        for (origin, allowed) in [
            ("chrome-extension://abcdefghijklmnopabcdefghijklmnop", true),
            ("https://abcdefghijklmnopabcdefghijklmnop", false),
            (
                "chrome-extension://abcdefghijklmnopabcdefghijklmnop.evil",
                false,
            ),
            ("chrome-extension://short", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ORIGIN, HeaderValue::from_static(origin));
            assert_eq!(requested_extension_id(&headers).is_some(), allowed);
        }
    }

    #[test]
    fn active_provider_account_status_cannot_inherit_composer_heuristics() {
        use crate::provider_state::ProviderSessionState::Ready;
        for legacy in [None, Some(false), Some(true)] {
            // ChatGPT needs its own currently valid first-party Obscura check.
            let without_proof = source_grounded_account_observation("chatgpt", legacy, false);
            assert_eq!(without_proof, None);
            assert_eq!(
                provider_authentication_status(without_proof, Ready, false),
                "unknown"
            );
            let with_proof = source_grounded_account_observation("chatgpt", legacy, true);
            assert_eq!(with_proof, Some(true));
            assert_eq!(
                provider_authentication_status(with_proof, Ready, false),
                "verified"
            );

            // Meta AI (#1329) uses only its own current first-party proof,
            // never composer heuristics.
            assert_eq!(
                source_grounded_account_observation("metaai", legacy, false),
                None
            );
            assert_eq!(
                provider_authentication_status(
                    source_grounded_account_observation("metaai", legacy, true),
                    Ready,
                    false,
                ),
                "verified"
            );
            // Deferred providers keep their earlier routing semantics.
            assert_eq!(
                source_grounded_account_observation("grok", legacy, false),
                legacy
            );
        }
    }

    #[test]
    fn provider_status_uses_runtime_login_failures_without_claiming_readiness_is_authentication() {
        use crate::provider_state::ProviderSessionState::{Degraded, NeedsLogin, Ready, Unknown};
        for (observed, state, challenge, expected) in [
            (None, NeedsLogin, false, "needs_login"),
            (Some(true), NeedsLogin, false, "needs_login"),
            (None, Ready, false, "unknown"),
            (None, Degraded, false, "unknown"),
            (None, Unknown, false, "unknown"),
            (Some(true), Ready, false, "verified"),
            (Some(false), Ready, false, "needs_login"),
            (Some(true), Degraded, true, "unknown"),
            (Some(false), Degraded, true, "unknown"),
        ] {
            assert_eq!(
                provider_authentication_status(observed, state, challenge),
                expected
            );
        }
    }

    #[test]
    fn challenge_blocker_does_not_falsely_report_expired_authentication() {
        let registry = crate::provider_state::ProviderSessionRegistry::default();
        registry.record_gateway_error(
            "gemini",
            &crate::chat_backend::GatewayError::challenge("manual verification required"),
        );
        let state = registry.status("gemini").state;
        assert!(registry.manual_challenge_required("gemini"));
        assert_eq!(provider_authentication_status(None, state, true), "unknown");
        assert_eq!(
            provider_authentication_status(Some(true), state, true),
            "unknown",
            "stale composer observations must not override manual verification"
        );
        assert!(!registry.is_available("gemini"));
    }

    pub(super) fn relay_state_with_token(token: Option<&str>) -> RelayState {
        let install_token_hash = token.map(|token| {
            let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
            hash
        });
        RelayState {
            approval: Mutex::new(None),
            pairing_hash: Mutex::new([0; 32]),
            pairing_expires: Mutex::new(Instant::now() + PAIRING_LIFETIME),
            pairing_attempts: Mutex::new(0),
            install_token_hash: Mutex::new(install_token_hash),
            used_nonces: Mutex::new(HashMap::new()),
            request_times: Mutex::new(VecDeque::new()),
            import_gates: ProviderImportGates::default(),
            activation_states: Arc::new(ProviderActivationStates::default()),
        }
    }

    pub(super) fn valid_auth_headers(token: &str, nonce: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        headers.insert(
            "x-relay-timestamp",
            HeaderValue::from_str(&now.to_string()).unwrap(),
        );
        headers.insert("x-relay-nonce", HeaderValue::from_str(nonce).unwrap());
        headers
    }

    #[test]
    fn unpaired_install_is_rejected_even_with_bearer_header() {
        let state = relay_state_with_token(None);
        let headers = valid_auth_headers("unpaired-token", "0123456789abcdef0123456789abcdef");
        assert!(authenticated_request_with_origin(&state, &headers, true).is_err());
    }

    #[test]
    fn revoked_install_token_is_rejected_immediately() {
        let token = "paired-install-token";
        let state = relay_state_with_token(Some(token));
        let first = valid_auth_headers(token, "11111111111111111111111111111111");
        assert!(authenticated_request_with_origin(&state, &first, true).is_ok());

        *state.install_token_hash.lock().unwrap() = None;
        let after_revoke = valid_auth_headers(token, "22222222222222222222222222222222");
        assert!(authenticated_request_with_origin(&state, &after_revoke, true).is_err());
    }

    #[test]
    fn extreme_timestamp_is_rejected_without_integer_overflow() {
        let token = "paired-install-token";
        let state = relay_state_with_token(Some(token));
        let mut headers = valid_auth_headers(token, "33333333333333333333333333333333");
        headers.insert(
            "x-relay-timestamp",
            HeaderValue::from_static("-9223372036854775808"),
        );
        assert!(authenticated_request_with_origin(&state, &headers, true).is_err());
    }

    #[test]
    fn duplicate_relay_security_headers_fail_closed_before_nonce_is_consumed() {
        let token = "paired-install-token";
        let state = relay_state_with_token(Some(token));
        for name in [
            header::AUTHORIZATION.as_str(),
            "x-relay-timestamp",
            "x-relay-nonce",
        ] {
            let mut headers = valid_auth_headers(token, "abcdef0123456789abcdef0123456789");
            let repeated = headers.get(name).unwrap().clone();
            headers.append(name, repeated);
            let response = authenticated_request_with_origin(&state, &headers, true)
                .expect_err("even identical duplicate relay security headers must be rejected");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
        }

        // A rejected ambiguous request must not burn its otherwise unused
        // nonce. Re-trying with a single copy must still succeed.
        let valid = valid_auth_headers(token, "abcdef0123456789abcdef0123456789");
        assert!(authenticated_request_with_origin(&state, &valid, true).is_ok());
    }

    #[test]
    fn missing_relay_credentials_keep_their_existing_response_statuses() {
        let token = "paired-install-token";
        let state = relay_state_with_token(Some(token));
        for (name, expected) in [
            (header::AUTHORIZATION.as_str(), StatusCode::UNAUTHORIZED),
            ("x-relay-timestamp", StatusCode::UNAUTHORIZED),
            ("x-relay-nonce", StatusCode::BAD_REQUEST),
        ] {
            let mut headers = valid_auth_headers(token, "abcdef0123456789abcdef0123456789");
            headers.remove(name);
            let response = authenticated_request_with_origin(&state, &headers, true)
                .expect_err("missing required relay credential must be rejected");
            assert_eq!(response.status(), expected, "{name}");
        }
    }

    #[test]
    fn replayed_authenticated_nonce_is_rejected() {
        let token = "paired-install-token";
        let state = relay_state_with_token(Some(token));
        let headers = valid_auth_headers(token, "abcdef0123456789abcdef0123456789");
        assert!(authenticated_request_with_origin(&state, &headers, true).is_ok());
        assert!(authenticated_request_with_origin(&state, &headers, true).is_err());
    }

    #[test]
    fn pairing_code_is_numeric_and_state_has_a_short_expiry() {
        let (state, code) = RelayState::new().unwrap();
        assert_eq!(code.len(), 8);
        assert!(code.bytes().all(|byte| byte.is_ascii_digit()));
        assert!(*state.pairing_expires.lock().unwrap() > Instant::now());
    }

    #[test]
    fn relay_rate_limit_allows_120_requests_then_rejects_until_window_expires() {
        let now = Instant::now();
        let mut times = VecDeque::new();
        for offset in 0..MAX_RELAY_REQUESTS_PER_MINUTE {
            assert!(relay_rate_limit_allows(
                &mut times,
                now + Duration::from_millis(offset as u64)
            ));
        }
        assert!(!relay_rate_limit_allows(
            &mut times,
            now + Duration::from_secs(30)
        ));
        assert!(relay_rate_limit_allows(
            &mut times,
            now + Duration::from_secs(61)
        ));
    }

    #[test]
    fn extension_origin_requires_exact_valid_chrome_extension_origin() {
        let id = "abcdefghijklmnopabcdefghijklmnop";
        assert!(extension_origin_matches(
            id,
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
        ));
        assert!(!extension_origin_matches(
            id,
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop.attacker"
        ));
        assert!(!extension_origin_matches(
            id,
            "https://abcdefghijklmnopabcdefghijklmnop"
        ));
        assert!(!extension_origin_matches(
            "invalid-extension-id",
            "chrome-extension://invalid-extension-id"
        ));
    }

    #[test]
    fn extension_origin_is_rejected_when_not_configured() {
        let headers = HeaderMap::new();
        assert!(!relay_origin_is_allowed(&headers));
    }
}

#[cfg(test)]
mod relay_activation_timeout_tests {
    use super::bounded_session_activation;
    use std::{cell::Cell, future, rc::Rc, time::Duration};

    struct CancellationObserved(Rc<Cell<bool>>);
    impl Drop for CancellationObserved {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    #[tokio::test]
    async fn timed_out_activation_drops_the_future_before_retry() {
        let cancelled = Rc::new(Cell::new(false));
        let marker = cancelled.clone();
        let blocked = async move {
            let _marker = CancellationObserved(marker);
            future::pending::<anyhow::Result<()>>().await
        };
        let result = bounded_session_activation(Duration::from_millis(10), blocked).await;
        assert!(result.is_err());
        assert!(cancelled.get(), "queued activation must be cancellable");
        let retry = bounded_session_activation(Duration::from_secs(1), async {
            Ok::<_, anyhow::Error>(())
        })
        .await;
        assert!(retry.unwrap().is_ok());
    }
}
