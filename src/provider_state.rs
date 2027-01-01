//! Per-gateway provider session lifecycle state.
use crate::chat_backend::{GatewayError, GatewayErrorKind};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// Typed provider lifecycle state. Keep its string representation at API boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderSessionState {
    Unknown,
    Ready,
    NeedsLogin,
    Degraded,
}

impl ProviderSessionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Ready => "ready",
            Self::NeedsLogin => "needs_login",
            Self::Degraded => "degraded",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderSessionStatus {
    pub state: ProviderSessionState,
    pub last_error: Option<String>,
    /// Earliest time a degraded provider may receive a half-open retry.
    pub retry_after: Option<SystemTime>,
}

const DEGRADED_RETRY_COOLDOWN: Duration = Duration::from_secs(15);
const CREDENTIAL_PROOF_TTL: Duration = Duration::from_secs(300);

/// Cooldown after consecutive post-admission failures: the first keeps the
/// standard pause so a flaky attempt retries quickly; the second sidelines
/// the provider long enough for a client retry interval to fail over; the
/// third and beyond cap the backoff. Success or a fresh auth domain clears
/// the streak. Admission-stage failures never escalate.
const POST_ADMISSION_COOLDOWNS: [Duration; 3] = [
    DEGRADED_RETRY_COOLDOWN,
    Duration::from_secs(120),
    Duration::from_secs(300),
];

/// Cooldown ladder for a provider that reported a temporary block (#2081,
/// #2082): each new block moves one step up, only a success resets it. A
/// block is honoured with backoff, never worked around (#1873).
const BLOCK_COOLDOWNS: [Duration; 4] = [
    Duration::from_secs(30 * 60),
    Duration::from_secs(2 * 60 * 60),
    Duration::from_secs(6 * 60 * 60),
    Duration::from_secs(24 * 60 * 60),
];

const LAST_FAILED_REQUEST_TTL: Duration = Duration::from_secs(300);

/// Diagnostics for a gateway-generated request, not an upstream session.
/// Every serialized field is bounded or selected from a fixed source list.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LastFailedRequest {
    pub request_id: String,
    pub stage: &'static str,
    pub reason: &'static str,
    pub duration_ms: u64,
    pub observed_at_utc: String,
}

#[derive(Debug)]
struct RequestAttemptSlot {
    request_id: uuid::Uuid,
    last_failure: Option<(LastFailedRequest, Instant)>,
}

/// Both the epoch and slots are protected by one mutex. A late HTTP
/// request cannot re-open a slot after the worker invalidation boundary.
#[derive(Debug)]
struct RequestDiagnosticStore {
    epoch: uuid::Uuid,
    slots: HashMap<&'static str, RequestAttemptSlot>,
}

impl Default for RequestDiagnosticStore {
    fn default() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4(),
            slots: HashMap::new(),
        }
    }
}

fn active_failure_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "chatgpt" => Some("chatgpt"),
        "metaai" => Some("metaai"),
        _ => None,
    }
}

fn safe_failure_stage(stage: &str) -> &'static str {
    match stage {
        "candidate_admission" => "candidate_admission",
        "backend_admission" => "backend_admission",
        "first_stream_event" => "first_stream_event",
        "json_completion" => "json_completion",
        "sse_completion" => "sse_completion",
        _ => "unknown",
    }
}

fn safe_failure_reason(reason: &str) -> &'static str {
    match reason {
        "invalid_request" => "invalid_request",
        "model_not_found" => "model_not_found",
        "usage_limited" => "usage_limited",
        "access_denied" => "access_denied",
        "provider_busy" => "provider_busy",
        "daily_cap" => "daily_cap",
        "session_expired" => "session_expired",
        "challenge" => "challenge",
        "timeout" => "timeout",
        "memory" => "memory",
        "provider_failure" => "provider_failure",
        "asset_blocked" => "asset_blocked",
        "document_denied" => "document_denied",
        "input_rejected" => "input_rejected",
        "send_disabled" => "send_disabled",
        "provider_blocked" => "provider_blocked",
        "unsupported_output" => "unsupported_output",
        "provider_refused" => "provider_refused",
        "backend_unavailable" => "backend_unavailable",
        "candidate_skipped" => "candidate_skipped",
        "empty_completion" => "empty_completion",
        "stream_closed_before_content" => "stream_closed_before_content",
        "unclassified" => "unclassified",
        _ => "unclassified",
    }
}

/// An opaque, non-credential-derived epoch for one provider/worker account
/// observation. No cookie hashes, raw account data or tokens are retained.
#[derive(Debug)]
struct CredentialProof {
    epoch: uuid::Uuid,
    first_party_verified_at: Option<Instant>,
    // A safety-only latch for the still-live browser context. A fresh account
    // check clears the public verdict, but must not authorize destructive
    // shared-jar replay merely because an earlier source proof aged out.
    historical_positive_for_replay: bool,
}

#[derive(Debug, Default)]
struct CredentialProofStore {
    by_provider: HashMap<String, CredentialProof>,
}
const BLOCK_NOTICE: &str = "provider reported a temporary block; cooling down before one retry";
const MANUAL_VERIFICATION_NOTICE: &str =
    "provider manual verification required; resolve challenge and reset before retrying";

/// Opaque provider execution boundary, separate from credential proof and
/// request diagnostics. This transport foundation is not a health fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExecutionEpoch(uuid::Uuid);

#[derive(Debug)]
struct ExecutionEpochs {
    chatgpt: ExecutionEpoch,
    metaai: ExecutionEpoch,
}

impl Default for ExecutionEpochs {
    fn default() -> Self {
        Self {
            chatgpt: ExecutionEpoch(uuid::Uuid::new_v4()),
            metaai: ExecutionEpoch(uuid::Uuid::new_v4()),
        }
    }
}

impl ExecutionEpochs {
    fn for_provider(&mut self, provider: &str) -> Option<&mut ExecutionEpoch> {
        match provider {
            "chatgpt" => Some(&mut self.chatgpt),
            "metaai" => Some(&mut self.metaai),
            _ => None,
        }
    }
}

/// Execution identity, readiness and credential proof share a synchronous
/// mutation boundary. This does not itself authorize an attempt to publish.
#[derive(Debug, Default)]
struct LifecycleStore {
    states: HashMap<String, ProviderSessionStatus>,
    /// Consecutive post-admission failures per provider. Admission-stage
    /// failures never touch it; any success or a fresh auth domain clears it.
    consecutive_failures: HashMap<String, u32>,
    /// Consecutive provider-reported blocks per provider (#2081). Cleared
    /// only by a success: a re-login does not lift a provider-side block.
    block_streaks: HashMap<String, u32>,
    credential_proofs: CredentialProofStore,
    execution_epochs: ExecutionEpochs,
}

impl LifecycleStore {
    fn rotate_execution_epoch(&mut self, provider: &str) {
        if let Some(epoch) = self.execution_epochs.for_provider(provider) {
            *epoch = ExecutionEpoch(uuid::Uuid::new_v4());
        }
    }

    fn invalidate_current_verdict_for_challenge(&mut self, provider: &str) {
        if let Some(current) = self.credential_proofs.by_provider.get_mut(provider) {
            current.epoch = uuid::Uuid::new_v4();
            current.first_party_verified_at = None;
        }
    }
}

/// Cloneable session registry. Clones share one gateway's state; independent
/// registries are isolated, including in tests and embedded gateway instances.
/// When both locks are required, acquire lifecycle before diagnostics. Neither
/// lock may cross an await, and diagnostic methods never acquire lifecycle.
#[derive(Clone, Debug, Default)]
pub struct ProviderSessionRegistry {
    lifecycle: Arc<Mutex<LifecycleStore>>,
    /// Two known active providers only; new requests fence older completions.
    last_request_attempts: Arc<Mutex<RequestDiagnosticStore>>,
    /// Off unless the gateway runs on a data directory.
    leases: crate::provider_lease::ProviderLeases,
}

impl ProviderSessionRegistry {
    /// The provider's block ladder step and when its cooldown ends (Unix ms),
    /// for the gateway version that uses the provider next (#2320).
    pub(crate) fn export_block(&self, provider: &str) -> (u32, Option<i64>) {
        let Ok(lifecycle) = self.lifecycle.lock() else {
            return (0, None);
        };
        let streak = lifecycle.block_streaks.get(provider).copied().unwrap_or(0);
        let until = lifecycle
            .states
            .get(provider)
            .filter(|status| streak > 0 && status.state == ProviderSessionState::Degraded)
            .and_then(|status| status.retry_after)
            .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|at| at.as_millis().min(i64::MAX as u128) as i64);
        (streak, until)
    }

    /// Honour a block that another gateway process was told about, or drop
    /// one it has since seen lifted. Ordinary failures are not carried over:
    /// they can belong to the version that is being replaced.
    pub(crate) fn import_block(&self, provider: &str, streak: u32, until_ms: Option<i64>) {
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return;
        };
        if streak == 0 {
            if lifecycle.block_streaks.remove(provider).is_some()
                && lifecycle
                    .states
                    .get(provider)
                    .is_some_and(|status| status.state == ProviderSessionState::Degraded)
            {
                lifecycle.states.remove(provider);
            }
            return;
        }
        lifecycle.block_streaks.insert(provider.to_owned(), streak);
        let until = until_ms
            .and_then(|ms| u64::try_from(ms).ok())
            .and_then(|ms| SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(ms)));
        let Some(until) = until.filter(|until| *until > SystemTime::now()) else {
            return;
        };
        // A stepped clock cannot hold the provider longer than the ladder does.
        let longest = BLOCK_COOLDOWNS[BLOCK_COOLDOWNS.len() - 1];
        let until = SystemTime::now()
            .checked_add(longest)
            .map_or(until, |limit| until.min(limit));
        lifecycle.states.insert(
            provider.to_owned(),
            ProviderSessionStatus {
                state: ProviderSessionState::Degraded,
                last_error: Some(BLOCK_NOTICE.to_owned()),
                retry_after: Some(until),
            },
        );
    }

    /// Which providers this process may use now (#2319).
    pub(crate) fn leases(&self) -> &crate::provider_lease::ProviderLeases {
        &self.leases
    }

    pub(crate) fn with_leases(mut self, leases: crate::provider_lease::ProviderLeases) -> Self {
        self.leases = leases;
        self
    }

    pub(crate) fn execution_epoch(&self, provider: &str) -> Option<ExecutionEpoch> {
        let mut lifecycle = self.lifecycle.lock().ok()?;
        lifecycle.execution_epochs.for_provider(provider).copied()
    }

    /// Rotate only the selected active provider at a known lifecycle boundary.
    /// No account verdict, status, or diagnostic slot is changed here.
    #[cfg(test)]
    pub(crate) fn rotate_execution_epoch(&self, provider: &str) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            lifecycle.rotate_execution_epoch(provider);
        }
    }

    /// Admit a potentially mutating active-provider operation. Public proof
    /// belongs to the previous page/account, but its replay safety latch
    /// must survive until explicit unlink or verified replacement.
    pub(crate) fn begin_session_mutation(&self, provider: &str) -> Option<ExecutionEpoch> {
        let mut lifecycle = self.lifecycle.lock().ok()?;
        lifecycle.execution_epochs.for_provider(provider)?;
        lifecycle.invalidate_current_verdict_for_challenge(provider);
        lifecycle.rotate_execution_epoch(provider);
        lifecycle.execution_epochs.for_provider(provider).copied()
    }

    /// Snapshot the diagnostic invalidation epoch before the first request await.
    /// This is not an assertion of the worker that ultimately executes the request.
    pub(crate) fn request_diagnostic_epoch(&self) -> Option<uuid::Uuid> {
        self.last_request_attempts
            .lock()
            .ok()
            .map(|store| store.epoch)
    }

    /// Begin a bounded request slot only in its original diagnostic epoch.
    pub(crate) fn begin_request_attempt_in_epoch(
        &self,
        epoch: Option<uuid::Uuid>,
        provider: &str,
        request_id: &str,
    ) {
        let Some(epoch) = epoch else {
            return;
        };
        let Some(provider) = active_failure_provider(provider) else {
            return;
        };
        let Ok(request_id) = uuid::Uuid::parse_str(request_id) else {
            return;
        };
        if request_id.is_nil() {
            return;
        }
        if let Ok(mut store) = self.last_request_attempts.lock() {
            if store.epoch != epoch {
                return;
            }
            store.slots.insert(
                provider,
                RequestAttemptSlot {
                    request_id,
                    last_failure: None,
                },
            );
        }
    }

    /// Record a failure only if the current provider slot still belongs to
    /// the same gateway request. Never retain upstream messages or response
    /// text: both stage and reason are mapped to static allowlisted strings.
    pub(crate) fn record_request_failure_in_epoch(
        &self,
        epoch: Option<uuid::Uuid>,
        provider: &str,
        request_id: &str,
        stage: &str,
        reason: &str,
        duration_ms: u64,
    ) -> bool {
        let Some(epoch) = epoch else {
            return false;
        };
        let Some(provider) = active_failure_provider(provider) else {
            return false;
        };
        let Ok(request_id) = uuid::Uuid::parse_str(request_id) else {
            return false;
        };
        let Ok(mut store) = self.last_request_attempts.lock() else {
            return false;
        };
        if store.epoch != epoch {
            return false;
        }
        let Some(slot) = store.slots.get_mut(provider) else {
            return false;
        };
        if slot.request_id != request_id {
            return false;
        }
        let record = LastFailedRequest {
            request_id: request_id.to_string(),
            stage: safe_failure_stage(stage),
            reason: safe_failure_reason(reason),
            duration_ms: duration_ms.min(120_000),
            observed_at_utc: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        };
        slot.last_failure = Some((record, Instant::now()));
        true
    }

    fn last_failed_request_at(&self, provider: &str, now: Instant) -> Option<LastFailedRequest> {
        let provider = active_failure_provider(provider)?;
        self.last_request_attempts.lock().ok().and_then(|store| {
            store.slots.get(provider).and_then(|slot| {
                let (record, at) = slot.last_failure.as_ref()?;
                (now.checked_duration_since(*at)? <= LAST_FAILED_REQUEST_TTL)
                    .then(|| record.clone())
            })
        })
    }

    pub fn last_failed_request(&self, provider: &str) -> Option<LastFailedRequest> {
        self.last_failed_request_at(provider, Instant::now())
    }

    pub fn clear_last_request(&self, provider: &str) {
        let Some(provider) = active_failure_provider(provider) else {
            return;
        };
        if let Ok(mut store) = self.last_request_attempts.lock() {
            store.slots.remove(provider);
        }
    }

    /// Invalidate the public positive verdict before a new read-only check.
    /// Retain only the non-public replay safety latch for the same live worker
    /// context. Explicit logout/rejection or worker restart removes the latch;
    /// a retry reset does not authorize replacing the old shared cookie jar.
    /// Only matching epochs may publish a later source-verified verdict.
    #[cfg(test)]
    pub fn begin_credential_verification(&self, provider: &str) -> Option<uuid::Uuid> {
        let mut lifecycle = self.lifecycle.lock().ok()?;
        Some(Self::begin_verification(&mut lifecycle, provider))
    }

    fn begin_verification(lifecycle: &mut LifecycleStore, provider: &str) -> uuid::Uuid {
        let proofs = &mut lifecycle.credential_proofs;
        let protected_live_context = proofs
            .by_provider
            .get(provider)
            .is_some_and(|proof| proof.historical_positive_for_replay);
        let epoch = uuid::Uuid::new_v4();
        proofs.by_provider.insert(
            provider.to_owned(),
            CredentialProof {
                epoch,
                first_party_verified_at: None,
                historical_positive_for_replay: protected_live_context,
            },
        );
        epoch
    }

    #[cfg(test)]
    pub fn record_credentials_verified(&self, provider: &str, epoch: uuid::Uuid) -> bool {
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return false;
        };
        Self::verify_proof(&mut lifecycle, provider, epoch)
    }

    fn verify_proof(lifecycle: &mut LifecycleStore, provider: &str, epoch: uuid::Uuid) -> bool {
        let Some(current) = lifecycle.credential_proofs.by_provider.get_mut(provider) else {
            return false;
        };
        if current.epoch != epoch {
            return false;
        }
        current.first_party_verified_at = Some(Instant::now());
        current.historical_positive_for_replay = true;
        true
    }

    /// Called under the worker operation/page locks, after non-mutating
    /// preflight. Rotate before changed replay, and acquire proof ownership
    /// in the same transaction. A concurrent reset cannot mint a new token
    /// for an operation that already lost its admission epoch.
    pub(crate) fn begin_refresh_if_current(
        &self,
        provider: &str,
        expected: ExecutionEpoch,
        changed: bool,
    ) -> Option<(ExecutionEpoch, Option<uuid::Uuid>)> {
        let mut lifecycle = self.lifecycle.lock().ok()?;
        if lifecycle.execution_epochs.for_provider(provider).copied() != Some(expected) {
            return None;
        }
        if changed {
            lifecycle.rotate_execution_epoch(provider);
        }
        let epoch = lifecycle.execution_epochs.for_provider(provider).copied()?;
        // #1329: Meta AI's viewer flags are a first-party verifier too.
        let verification = matches!(provider, "chatgpt" | "metaai")
            .then(|| Self::begin_verification(&mut lifecycle, provider));
        Some((epoch, verification))
    }

    /// Publish import readiness and actual first-party verification together.
    /// A refresh receipt is not itself authentication, and an old proof token
    /// cannot clear newer readiness even if the execution epoch still matches.
    pub(crate) fn record_refresh_if_current(
        &self,
        provider: &str,
        expected: ExecutionEpoch,
        verification: Option<uuid::Uuid>,
        imported: bool,
        publish_ready: bool,
    ) -> bool {
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return false;
        };
        if lifecycle.execution_epochs.for_provider(provider).copied() != Some(expected) {
            return false;
        }
        if provider == "chatgpt" && (imported || publish_ready) {
            let Some(token) = verification else {
                return false;
            };
            if !Self::verify_proof(&mut lifecycle, provider, token) {
                return false;
            }
        }
        // Meta AI's flags may be absent on a valid page, so its proof is
        // optional: publish it only for this refresh's own verification
        // epoch, and never let a missing proof block the import.
        if provider == "metaai" {
            if let Some(token) = verification {
                let _ = Self::verify_proof(&mut lifecycle, provider, token);
            }
        }
        if imported {
            Self::apply_session_import(&mut lifecycle, provider);
        }
        if publish_ready {
            Self::apply_attempt_result(&mut lifecycle, provider, Ok(()));
        }
        true
    }

    fn credentials_verified_at(&self, provider: &str, now: Instant) -> bool {
        self.lifecycle
            .lock()
            .ok()
            .and_then(|lifecycle| {
                lifecycle
                    .credential_proofs
                    .by_provider
                    .get(provider)
                    .and_then(|entry| entry.first_party_verified_at)
            })
            .and_then(|observed| now.checked_duration_since(observed))
            .is_some_and(|age| age <= CREDENTIAL_PROOF_TTL)
    }

    pub fn credentials_verified(&self, provider: &str) -> bool {
        self.credentials_verified_at(provider, Instant::now())
    }

    /// Historical positive in the *current* worker/verification epoch only.
    /// Never publish this as a current auth verdict: a five-minute-old proof
    /// has expired for status, but can still protect its live page from a
    /// destructive shared-cookie-jar replay when the applied marker is lost.
    pub fn has_prior_positive_account_observation(&self, provider: &str) -> bool {
        self.lifecycle
            .lock()
            .map(|lifecycle| {
                lifecycle
                    .credential_proofs
                    .by_provider
                    .get(provider)
                    .is_some_and(|entry| entry.historical_positive_for_replay)
            })
            // Distinguish a readable, absent proof (false) from a poisoned
            // mutex (unknown). Only the latter blocks replay conservatively.
            // Neither outcome is published as an authentication verdict.
            .unwrap_or(true)
    }

    // Direct proof removal is retained only for isolated replay-policy fixtures.
    #[cfg(test)]
    pub fn invalidate_credentials(&self, provider: &str) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            lifecycle.credential_proofs.by_provider.remove(provider);
        }
    }

    /// Worker reinitialization must reject late account and request failures
    /// from the disposed browser context. The request diagnostic is scoped to
    /// that worker's generation, even if its five-minute TTL has not elapsed.
    /// Do not change persisted sessions or separate provider readiness here.
    #[cfg(test)]
    pub fn invalidate_all_credentials(&self) {
        let mut lifecycle = self.lifecycle.lock();
        if let Ok(ref mut lifecycle) = lifecycle {
            lifecycle.execution_epochs = ExecutionEpochs::default();
            lifecycle.credential_proofs.by_provider.clear();
        }
        if let Ok(mut attempts) = self.last_request_attempts.lock() {
            attempts.epoch = uuid::Uuid::new_v4();
            attempts.slots.clear();
        }
    }

    /// Like [`Self::invalidate_all_credentials`] for one browser worker
    /// shard: only `providers` lose their execution epoch and proofs, so a
    /// restart of one shard never invalidates another shard's live pages.
    /// The request-diagnostic epoch is process-wide and still rotates; an
    /// in-flight request on another shard then only loses its diagnostic slot.
    pub fn invalidate_credentials_for(&self, providers: &[&str]) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            for provider in providers {
                if let Some(epoch) = lifecycle.execution_epochs.for_provider(provider) {
                    *epoch = ExecutionEpoch(uuid::Uuid::new_v4());
                }
                lifecycle.credential_proofs.by_provider.remove(*provider);
            }
        }
        if let Ok(mut attempts) = self.last_request_attempts.lock() {
            attempts.epoch = uuid::Uuid::new_v4();
            attempts
                .slots
                .retain(|provider, _| !providers.contains(provider));
        }
    }

    pub fn status(&self, provider: &str) -> ProviderSessionStatus {
        self.lifecycle
            .lock()
            .ok()
            .and_then(|lifecycle| lifecycle.states.get(provider).cloned())
            .unwrap_or(ProviderSessionStatus {
                state: ProviderSessionState::Unknown,
                last_error: None,
                retry_after: None,
            })
    }

    /// Mark a provider as requiring authentication after its session is unlinked.
    pub fn record_unlinked(&self, provider: &str) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            lifecycle.credential_proofs.by_provider.remove(provider);
            lifecycle.rotate_execution_epoch(provider);
            lifecycle.consecutive_failures.remove(provider);
            self.clear_last_request(provider);
            lifecycle.states.insert(
                provider.to_owned(),
                ProviderSessionStatus {
                    state: ProviderSessionState::NeedsLogin,
                    last_error: Some("provider session unlinked; re-login required".to_owned()),
                    retry_after: None,
                },
            );
        }
    }

    pub fn record_needs_login(&self, provider: &str) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            lifecycle.credential_proofs.by_provider.remove(provider);
            lifecycle.rotate_execution_epoch(provider);
            // A fresh auth domain starts a fresh streak.
            lifecycle.consecutive_failures.remove(provider);
            Self::record_error_state(&mut lifecycle.states, provider, true, None);
        }
    }

    /// Expose only a fixed, non-sensitive classification for dashboards.
    /// Manual challenges never become automatic cooldown retries.
    pub fn manual_challenge_required(&self, provider: &str) -> bool {
        let status = self.status(provider);
        status.state == ProviderSessionState::Degraded
            && status.retry_after.is_none()
            && status.last_error.as_deref() == Some(MANUAL_VERIFICATION_NOTICE)
    }

    pub fn record_probe_failure(&self, provider: &str) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            Self::record_error_state(
                &mut lifecycle.states,
                provider,
                false,
                SystemTime::now().checked_add(DEGRADED_RETRY_COOLDOWN),
            );
        }
    }

    /// An operator reset allows the next request to probe the provider again;
    /// it does not claim that a browser session has been authenticated.
    pub fn reset_for_retry(&self, provider: &str) -> anyhow::Result<()> {
        let mut lifecycle = self
            .lifecycle
            .lock()
            .map_err(|_| anyhow::anyhow!("provider state unavailable"))?;
        lifecycle.states.remove(provider);
        // An operator reset starts a fresh streak: the next request probes
        // with the base cooldown, not an inherited escalation.
        lifecycle.consecutive_failures.remove(provider);
        // A retry reset revokes current account proof, not the former live
        // context's replay safety. Only explicit logout/known auth rejection
        // or worker disposal may release this fail-closed latch.
        lifecycle.invalidate_current_verdict_for_challenge(provider);
        lifecycle.rotate_execution_epoch(provider);
        self.clear_last_request(provider);
        Ok(())
    }

    /// New credentials permit a login retry, but do not erase a failed chat
    /// merely because the extension rotated unrelated provider cookies.
    pub fn record_session_import(&self, provider: &str) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            Self::apply_session_import(&mut lifecycle, provider);
        }
    }

    fn apply_session_import(lifecycle: &mut LifecycleStore, provider: &str) {
        if lifecycle
            .states
            .get(provider)
            .is_some_and(|status| status.state == ProviderSessionState::Degraded)
        {
            return;
        }
        lifecycle.states.remove(provider);
    }

    /// A visible composer cannot clear a failed chat attempt or explicit unlink.
    pub fn record_probe_success(&self, provider: &str) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            let map = &mut lifecycle.states;
            let status = map
                .entry(provider.to_owned())
                .or_insert(ProviderSessionStatus {
                    state: ProviderSessionState::Ready,
                    last_error: None,
                    retry_after: None,
                });
            if status.state == ProviderSessionState::Unknown {
                status.state = ProviderSessionState::Ready;
            }
        }
    }

    pub fn record_success(&self, provider: &str) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            Self::apply_attempt_result(&mut lifecycle, provider, Ok(()));
        }
    }

    /// Classify canonical backend errors by type, never by upstream text.
    pub fn record_gateway_error(&self, provider: &str, error: &GatewayError) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            Self::apply_attempt_result(&mut lifecycle, provider, Err(error));
        }
    }

    /// A backend-admitted attempt failed: the provider took the prompt but
    /// did not serve a completion. Consecutive failures escalate the
    /// degraded cooldown so the pool fails over to the next provider
    /// instead of re-hammering one that cannot complete work. Admission
    /// failures (busy slots, rejected input) keep the base cooldown via
    /// [`Self::record_gateway_error`].
    pub fn record_post_admission_failure(&self, provider: &str, error: &GatewayError) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            let cooldown = Self::post_admission_cooldown(&mut lifecycle, provider, error);
            Self::apply_attempt_result_with_cooldown(
                &mut lifecycle,
                provider,
                Err(error),
                cooldown,
            );
        }
    }

    /// Bump the consecutive post-admission failure streak and return the
    /// cooldown it earns: base, then long enough to divert a client retry
    /// interval at the next provider, then capped.
    fn escalated_cooldown(lifecycle: &mut LifecycleStore, provider: &str) -> Duration {
        let streak = lifecycle
            .consecutive_failures
            .get(provider)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        lifecycle
            .consecutive_failures
            .insert(provider.to_owned(), streak);
        POST_ADMISSION_COOLDOWNS[(streak as usize)
            .saturating_sub(1)
            .min(POST_ADMISSION_COOLDOWNS.len() - 1)]
    }

    /// Weak URL/composer probes are not account authentication. Promote only
    /// Unknown readiness; an inconclusive failure may degrade Unknown but
    /// must not override established readiness, login blocks, or proof.
    pub(crate) fn record_weak_probe_if_current(
        &self,
        provider: &str,
        expected: ExecutionEpoch,
        ready: bool,
    ) -> bool {
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return false;
        };
        if lifecycle.execution_epochs.for_provider(provider).copied() != Some(expected) {
            return false;
        }
        let unknown = lifecycle
            .states
            .get(provider)
            .is_none_or(|status| status.state == ProviderSessionState::Unknown);
        if !unknown {
            return true;
        }
        if ready {
            Self::apply_attempt_result(&mut lifecycle, provider, Ok(()));
        } else if !lifecycle
            .credential_proofs
            .by_provider
            .get(provider)
            .is_some_and(|proof| proof.historical_positive_for_replay)
        {
            Self::record_error_state(
                &mut lifecycle.states,
                provider,
                false,
                SystemTime::now().checked_add(DEGRADED_RETRY_COOLDOWN),
            );
        }
        true
    }

    /// Validate and publish under the same lock as invalidation. An execution
    /// receipt is readiness evidence, not first-party credential proof.
    pub(crate) fn record_health_if_current(
        &self,
        provider: &str,
        expected: ExecutionEpoch,
        result: Result<(), &GatewayError>,
    ) -> bool {
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return false;
        };
        if lifecycle.execution_epochs.for_provider(provider).copied() != Some(expected) {
            return false;
        }
        Self::apply_attempt_result(&mut lifecycle, provider, result);
        true
    }

    /// Return the post-admission cooldown: the base pause for a Send that
    /// remained disabled before any click, the long block ladder for a
    /// provider-reported block, otherwise the escalating failure ladder.
    fn post_admission_cooldown(
        lifecycle: &mut LifecycleStore,
        provider: &str,
        error: &GatewayError,
    ) -> Duration {
        match error.kind {
            GatewayErrorKind::SendNotReady => DEGRADED_RETRY_COOLDOWN,
            GatewayErrorKind::ProviderBlocked => Self::block_cooldown(lifecycle, provider),
            _ => Self::escalated_cooldown(lifecycle, provider),
        }
    }

    /// Bump the provider's block streak and return its long cooldown.
    fn block_cooldown(lifecycle: &mut LifecycleStore, provider: &str) -> Duration {
        let streak = lifecycle
            .block_streaks
            .get(provider)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        lifecycle.block_streaks.insert(provider.to_owned(), streak);
        BLOCK_COOLDOWNS[(streak as usize)
            .saturating_sub(1)
            .min(BLOCK_COOLDOWNS.len() - 1)]
    }

    /// Epoch-gated variant of [`Self::record_post_admission_failure`]:
    /// a stale execution receipt is dropped without touching health or streak.
    pub(crate) fn record_post_admission_health_if_current(
        &self,
        provider: &str,
        expected: ExecutionEpoch,
        result: Result<(), &GatewayError>,
    ) -> bool {
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return false;
        };
        if lifecycle.execution_epochs.for_provider(provider).copied() != Some(expected) {
            return false;
        }
        match result {
            Ok(()) => Self::apply_attempt_result(&mut lifecycle, provider, Ok(())),
            Err(error) => {
                let cooldown = Self::post_admission_cooldown(&mut lifecycle, provider, error);
                Self::apply_attempt_result_with_cooldown(
                    &mut lifecycle,
                    provider,
                    Err(error),
                    cooldown,
                );
            }
        }
        true
    }

    fn apply_attempt_result(
        lifecycle: &mut LifecycleStore,
        provider: &str,
        result: Result<(), &GatewayError>,
    ) {
        Self::apply_attempt_result_with_cooldown(
            lifecycle,
            provider,
            result,
            DEGRADED_RETRY_COOLDOWN,
        );
    }

    fn apply_attempt_result_with_cooldown(
        lifecycle: &mut LifecycleStore,
        provider: &str,
        result: Result<(), &GatewayError>,
        degraded_cooldown: Duration,
    ) {
        let error = match result {
            Ok(()) => {
                // Any success clears the consecutive-failure streak.
                lifecycle.consecutive_failures.remove(provider);
                lifecycle.block_streaks.remove(provider);
                lifecycle.states.insert(
                    provider.to_owned(),
                    ProviderSessionStatus {
                        state: ProviderSessionState::Ready,
                        last_error: None,
                        retry_after: None,
                    },
                );
                return;
            }
            Err(error) => error,
        };
        let notice = match error.kind {
            GatewayErrorKind::SessionExpired => {
                lifecycle.credential_proofs.by_provider.remove(provider);
                lifecycle.rotate_execution_epoch(provider);
                // Fresh credentials mean a fresh streak.
                lifecycle.consecutive_failures.remove(provider);
                Self::record_error_state(&mut lifecycle.states, provider, true, None);
                return;
            }
            GatewayErrorKind::Challenge => {
                lifecycle.invalidate_current_verdict_for_challenge(provider);
                lifecycle.rotate_execution_epoch(provider);
                lifecycle.states.insert(
                    provider.to_owned(),
                    ProviderSessionStatus {
                        state: ProviderSessionState::Degraded,
                        last_error: Some(MANUAL_VERIFICATION_NOTICE.to_owned()),
                        retry_after: None,
                    },
                );
                return;
            }
            GatewayErrorKind::InvalidRequest
            | GatewayErrorKind::ModelNotFound
            | GatewayErrorKind::ProviderBusy
            | GatewayErrorKind::ProviderUsageLimited
            | GatewayErrorKind::ProviderAccessDenied
            | GatewayErrorKind::Memory
            | GatewayErrorKind::UnsupportedOutput
            | GatewayErrorKind::ProviderRefused => return,
            GatewayErrorKind::ProviderAssetBlocked => {
                "provider JavaScript assets blocked (HTTP 403); check network and browser compatibility"
            }
            GatewayErrorKind::ProviderDocumentDenied => {
                "provider document denied (HTTP 403); check network and browser access"
            }
            GatewayErrorKind::ProviderInputRejected => {
                "provider composer rejected input; check embedded browser compatibility"
            }
            GatewayErrorKind::ProviderBlocked => {
                BLOCK_NOTICE
            }
            GatewayErrorKind::Timeout
            | GatewayErrorKind::ProviderFailure
            | GatewayErrorKind::DeliveryUnknown
            | GatewayErrorKind::BackendUnavailable
            | GatewayErrorKind::SendNotReady => "provider request failed; retry may succeed",
        };
        lifecycle.states.insert(
            provider.to_owned(),
            ProviderSessionStatus {
                state: ProviderSessionState::Degraded,
                last_error: Some(notice.to_owned()),
                retry_after: SystemTime::now().checked_add(degraded_cooldown),
            },
        );
    }

    /// Legacy untyped diagnostics must never force a provider into NeedsLogin.
    pub fn record_error(&self, provider: &str, _error: &str) {
        self.record_probe_failure(provider);
    }

    fn record_error_state(
        map: &mut HashMap<String, ProviderSessionStatus>,
        provider: &str,
        expired: bool,
        retry_after: Option<SystemTime>,
    ) {
        // Never shorten an in-progress backoff: a concurrent probe failure
        // must not collapse an escalated consecutive-failure cooldown.
        // A login transition always clears it instead.
        let retry_after = if expired {
            None
        } else {
            match (
                map.get(provider).and_then(|status| status.retry_after),
                retry_after,
            ) {
                (Some(existing), Some(incoming)) => Some(existing.max(incoming)),
                (None, incoming) => incoming,
                (existing, None) => existing,
            }
        };
        map.insert(
            provider.to_owned(),
            ProviderSessionStatus {
                state: if expired {
                    ProviderSessionState::NeedsLogin
                } else {
                    ProviderSessionState::Degraded
                },
                // Never retain upstream error text: it can contain credentials or PII.
                last_error: Some(if expired {
                    "provider session expired; re-login required".to_owned()
                } else {
                    "provider request failed; retry may succeed".to_owned()
                }),
                retry_after,
            },
        );
    }

    /// Non-mutating readiness check; it does not claim the half-open retry slot.
    pub fn is_available(&self, provider: &str) -> bool {
        let now = SystemTime::now();
        let Ok(lifecycle) = self.lifecycle.lock() else {
            return false;
        };
        let Some(current) = lifecycle.states.get(provider) else {
            return true;
        };
        match current.state {
            ProviderSessionState::NeedsLogin => false,
            ProviderSessionState::Degraded => current
                .retry_after
                .is_some_and(|retry_after| now >= retry_after),
            ProviderSessionState::Unknown | ProviderSessionState::Ready => true,
        }
    }

    /// Non-mutating wait estimate until a provider may become routable again.
    /// Unlike [`Self::is_routable`], this never claims the half-open retry
    /// slot, so the routing loop can poll it to size a server-side wait.
    /// Returns `None` when waiting cannot help (login required); otherwise
    /// the remaining cooldown, or zero when the provider is routable now.
    pub fn time_until_routable(&self, provider: &str) -> Option<std::time::Duration> {
        let now = SystemTime::now();
        let Ok(lifecycle) = self.lifecycle.lock() else {
            return None;
        };
        let Some(current) = lifecycle.states.get(provider) else {
            return Some(std::time::Duration::ZERO);
        };
        match current.state {
            ProviderSessionState::NeedsLogin => None,
            ProviderSessionState::Degraded => Some(
                current
                    .retry_after
                    .and_then(|retry_after| retry_after.duration_since(now).ok())
                    .unwrap_or(std::time::Duration::ZERO),
            ),
            ProviderSessionState::Unknown | ProviderSessionState::Ready => {
                Some(std::time::Duration::ZERO)
            }
        }
    }

    /// Admit only one half-open retry after a degraded cooldown.
    pub fn is_routable(&self, provider: &str) -> bool {
        let now = SystemTime::now();
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return false;
        };
        let Some(current) = lifecycle.states.get_mut(provider) else {
            return true;
        };
        match current.state {
            ProviderSessionState::NeedsLogin => false,
            ProviderSessionState::Degraded => {
                if current
                    .retry_after
                    .is_some_and(|retry_after| now >= retry_after)
                {
                    current.retry_after = now.checked_add(DEGRADED_RETRY_COOLDOWN);
                    true
                } else {
                    false
                }
            }
            ProviderSessionState::Unknown | ProviderSessionState::Ready => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_secs(registry: &ProviderSessionRegistry, provider: &str) -> u64 {
        registry
            .time_until_routable(provider)
            .expect("cooldown")
            .as_secs()
    }

    #[test]
    fn post_admission_failures_escalate_cooldown_then_fail_over() {
        let registry = ProviderSessionRegistry::default();
        let error = GatewayError::provider_failure("synthetic stall");
        // First consecutive failure keeps the standard degraded pause so a
        // flaky attempt retries quickly.
        registry.record_post_admission_failure("chatgpt", &error);
        assert!((10..=16).contains(&wait_secs(&registry, "chatgpt")));
        // Second consecutive failure sidelines the provider long enough for
        // a client retry interval to fail over instead of re-hammering it.
        registry.record_post_admission_failure("chatgpt", &error);
        assert!((100..=125).contains(&wait_secs(&registry, "chatgpt")));
        // Third and beyond cap the backoff; recovery is still probed after.
        registry.record_post_admission_failure("chatgpt", &error);
        assert!((270..=305).contains(&wait_secs(&registry, "chatgpt")));
        registry.record_post_admission_failure("chatgpt", &error);
        assert!((270..=305).contains(&wait_secs(&registry, "chatgpt")));
    }

    #[test]
    fn send_not_ready_keeps_base_cooldown() {
        let registry = ProviderSessionRegistry::default();
        let error = GatewayError::typed(GatewayErrorKind::SendNotReady, "synthetic", false);
        for _ in 0..3 {
            registry.record_post_admission_failure("chatgpt", &error);
            assert!((10..=16).contains(&wait_secs(&registry, "chatgpt")));
        }
    }

    #[test]
    fn provider_blocks_climb_the_long_ladder_until_a_success() {
        // #2081: a block must sideline the provider far longer than the
        // 5-minute failure cap, so a client retrying every few minutes
        // stops re-sending into the block.
        let registry = ProviderSessionRegistry::default();
        let blocked = GatewayError::typed(GatewayErrorKind::ProviderBlocked, "synthetic", false);
        registry.record_post_admission_failure("chatgpt", &blocked);
        assert!((1_790..=1_800).contains(&wait_secs(&registry, "chatgpt")));
        assert!(!registry.is_routable("chatgpt"));
        registry.record_post_admission_failure("chatgpt", &blocked);
        assert!((7_190..=7_200).contains(&wait_secs(&registry, "chatgpt")));
        registry.record_post_admission_failure("chatgpt", &blocked);
        registry.record_post_admission_failure("chatgpt", &blocked);
        registry.record_post_admission_failure("chatgpt", &blocked);
        assert!((86_390..=86_400).contains(&wait_secs(&registry, "chatgpt")));

        registry.record_success("chatgpt");
        registry.record_post_admission_failure("chatgpt", &blocked);
        assert!((1_790..=1_800).contains(&wait_secs(&registry, "chatgpt")));
    }

    #[test]
    fn blocks_and_ordinary_failures_keep_separate_streaks() {
        let registry = ProviderSessionRegistry::default();
        let failure = GatewayError::provider_failure("synthetic failure");
        let blocked = GatewayError::typed(GatewayErrorKind::ProviderBlocked, "synthetic", false);
        registry.record_post_admission_failure("chatgpt", &blocked);
        registry.record_post_admission_failure("chatgpt", &failure);
        // The first ordinary failure still earns only the base pause.
        assert!((10..=16).contains(&wait_secs(&registry, "chatgpt")));
        // A login does not lift a provider-side block.
        registry.record_needs_login("chatgpt");
        registry.record_post_admission_failure("chatgpt", &blocked);
        assert!((7_190..=7_200).contains(&wait_secs(&registry, "chatgpt")));
    }

    #[test]
    fn send_not_ready_does_not_advance_streak() {
        let registry = ProviderSessionRegistry::default();
        let failure = GatewayError::provider_failure("synthetic failure");
        let not_ready = GatewayError::typed(GatewayErrorKind::SendNotReady, "synthetic", false);
        registry.record_post_admission_failure("chatgpt", &failure);
        registry.record_post_admission_failure("chatgpt", &not_ready);
        registry.record_post_admission_failure("chatgpt", &failure);
        assert!((100..=125).contains(&wait_secs(&registry, "chatgpt")));
    }

    #[test]
    fn post_admission_streak_resets_on_success_and_fresh_start() {
        let registry = ProviderSessionRegistry::default();
        let error = GatewayError::provider_failure("synthetic stall");
        registry.record_post_admission_failure("chatgpt", &error);
        registry.record_post_admission_failure("chatgpt", &error);
        assert!((100..=125).contains(&wait_secs(&registry, "chatgpt")));

        registry.record_success("chatgpt");
        registry.record_post_admission_failure("chatgpt", &error);
        assert!((10..=16).contains(&wait_secs(&registry, "chatgpt")));

        registry.record_post_admission_failure("chatgpt", &error);
        registry.record_needs_login("chatgpt");
        registry.record_success("chatgpt");
        registry.record_post_admission_failure("chatgpt", &error);
        assert!((10..=16).contains(&wait_secs(&registry, "chatgpt")));

        registry.record_post_admission_failure("chatgpt", &error);
        registry.record_unlinked("chatgpt");
        assert_eq!(registry.time_until_routable("chatgpt"), None);

        registry.record_post_admission_failure("chatgpt", &error);
        registry.reset_for_retry("chatgpt").unwrap();
        registry.record_post_admission_failure("chatgpt", &error);
        assert!((10..=16).contains(&wait_secs(&registry, "chatgpt")));
    }

    #[test]
    fn admission_path_never_escalates() {
        let registry = ProviderSessionRegistry::default();
        let error = GatewayError::provider_failure("synthetic admission failure");
        // record_gateway_error is the admission/permit path: every failure
        // re-arms the base cooldown, never the escalated one.
        for _ in 0..3 {
            registry.record_gateway_error("chatgpt", &error);
            assert!((10..=16).contains(&wait_secs(&registry, "chatgpt")));
        }
    }

    #[test]
    fn concurrent_probe_failure_preserves_escalated_cooldown() {
        let registry = ProviderSessionRegistry::default();
        let error = GatewayError::provider_failure("synthetic stall");
        registry.record_post_admission_failure("chatgpt", &error);
        registry.record_post_admission_failure("chatgpt", &error);
        assert!((100..=125).contains(&wait_secs(&registry, "chatgpt")));
        // A concurrent worker probe failure must not collapse the escalation.
        registry.record_probe_failure("chatgpt");
        let remaining = registry.time_until_routable("chatgpt").expect("cooldown");
        assert!(
            remaining > Duration::from_secs(60),
            "escalation must survive concurrent probe failures: {remaining:?}"
        );
    }

    #[test]
    fn post_admission_epoch_gate_drops_stale_receipts() {
        let registry = ProviderSessionRegistry::default();
        let error = GatewayError::provider_failure("synthetic stall");
        let epoch = registry.execution_epoch("chatgpt").unwrap();
        assert!(registry.record_post_admission_health_if_current("chatgpt", epoch, Err(&error)));
        assert!((10..=16).contains(&wait_secs(&registry, "chatgpt")));
        // A stale receipt is dropped without touching health or streak.
        let stale = crate::provider_state::ExecutionEpoch(uuid::Uuid::new_v4());
        assert!(!registry.record_post_admission_health_if_current("chatgpt", stale, Err(&error)));
        // The next current-epoch failure is the second consecutive one.
        assert!(registry.record_post_admission_health_if_current("chatgpt", epoch, Err(&error)));
        assert!((100..=125).contains(&wait_secs(&registry, "chatgpt")));
    }

    #[test]
    fn time_until_routable_never_claims_the_half_open_slot() {
        let registry = ProviderSessionRegistry::default();
        // Unknown providers are routable immediately.
        assert_eq!(registry.time_until_routable("fresh"), Some(Duration::ZERO));
        // A degraded provider reports its remaining cooldown without
        // consuming the single half-open retry: routability stays put.
        registry.record_probe_failure("cooling");
        assert!(!registry.is_routable("cooling"));
        let wait = registry.time_until_routable("cooling").expect("cooldown");
        assert!(wait > Duration::ZERO);
        assert!(wait <= DEGRADED_RETRY_COOLDOWN);
        assert!(!registry.is_routable("cooling"));
        // Login-gated providers can never recover by waiting.
        registry.record_needs_login("expired");
        assert_eq!(registry.time_until_routable("expired"), None);
        // Success clears the wait.
        registry.record_success("cooling");
        assert_eq!(
            registry.time_until_routable("cooling"),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn session_expiry_is_typed_redacted_and_cleared_on_success() {
        let registry = ProviderSessionRegistry::default();
        registry.record_gateway_error(
            "provider",
            &GatewayError::session_expired("cookie=secret; user=private@example.test"),
        );
        let expired = registry.status("provider");
        assert_eq!(expired.state, ProviderSessionState::NeedsLogin);
        assert_eq!(
            expired.last_error.as_deref(),
            Some("provider session expired; re-login required")
        );
        assert_eq!(expired.retry_after, None);
        registry.record_success("provider");
        assert_eq!(
            registry.status("provider").state,
            ProviderSessionState::Ready
        );
        assert_eq!(registry.status("provider").last_error, None);
    }

    #[test]
    fn untyped_provider_message_cannot_force_reauthentication() {
        let registry = ProviderSessionRegistry::default();
        registry.record_error(
            "provider",
            "session expired, please sign in; cookie=secret; user=private@example.test",
        );
        let status = registry.status("provider");
        assert_eq!(status.state, ProviderSessionState::Degraded);
        assert!(status.retry_after.is_some());
        assert_eq!(
            status.last_error.as_deref(),
            Some("provider request failed; retry may succeed")
        );
    }

    #[test]
    fn observed_asset_403_is_actionable_degraded_not_expired_or_unsanitized() {
        let registry = ProviderSessionRegistry::default();
        registry.record_gateway_error(
            "mistral",
            &GatewayError::typed(
                GatewayErrorKind::ProviderAssetBlocked,
                "cookie=private; upstream script query=?token=secret",
                false,
            ),
        );
        let status = registry.status("mistral");
        assert_eq!(status.state, ProviderSessionState::Degraded);
        assert!(status.retry_after.is_some());
        let message = status.last_error.expect("safe asset failure status");
        assert!(message.contains("JavaScript assets blocked (HTTP 403)"));
        assert!(!message.contains("private"));
        assert!(!message.contains("token"));
    }

    #[test]
    fn metaai_document_denial_is_degraded_not_expired_and_never_retains_upstream_text() {
        let registry = ProviderSessionRegistry::default();
        registry.record_gateway_error(
            "metaai",
            &GatewayError::typed(
                GatewayErrorKind::ProviderDocumentDenied,
                "document?token=secret; cookie=private",
                false,
            ),
        );
        let status = registry.status("metaai");
        assert_eq!(status.state, ProviderSessionState::Degraded);
        assert!(status.retry_after.is_some());
        let message = status.last_error.expect("fixed document denial category");
        assert!(message.contains("document denied (HTTP 403)"));
        assert!(!message.contains("secret"));
        assert!(!message.contains("private"));
        assert!(!registry.manual_challenge_required("metaai"));
    }

    #[test]
    fn rejected_composer_input_is_actionable_but_never_claims_auth_expiry() {
        let registry = ProviderSessionRegistry::default();
        registry.record_success("chatgpt");
        registry.record_gateway_error(
            "chatgpt",
            &GatewayError::typed(
                GatewayErrorKind::ProviderInputRejected,
                "prompt=secret-value; cookie=private",
                false,
            ),
        );
        let status = registry.status("chatgpt");
        assert_eq!(status.state, ProviderSessionState::Degraded);
        assert!(status.retry_after.is_some());
        assert_eq!(
            status.last_error.as_deref(),
            Some("provider composer rejected input; check embedded browser compatibility")
        );
        assert!(!registry.manual_challenge_required("chatgpt"));
        registry.record_success("chatgpt");
        assert_eq!(
            registry.status("chatgpt").state,
            ProviderSessionState::Ready
        );
    }

    #[test]
    fn typed_errors_never_infer_auth_expiry_from_untrusted_messages() {
        let registry = ProviderSessionRegistry::default();
        registry.record_gateway_error(
            "false-expiry",
            &GatewayError::provider_failure("upstream said session expired: cookie=secret-value"),
        );
        let degraded = registry.status("false-expiry");
        assert_eq!(degraded.state, ProviderSessionState::Degraded);
        assert!(degraded.retry_after.is_some());
        assert!(!degraded.last_error.unwrap().contains("secret-value"));

        registry.record_gateway_error(
            "auth-expired",
            &GatewayError::session_expired("arbitrary sensitive upstream text"),
        );
        let expired = registry.status("auth-expired");
        assert_eq!(expired.state, ProviderSessionState::NeedsLogin);
        assert_eq!(expired.retry_after, None);

        registry.record_gateway_error(
            "challenge",
            &GatewayError::challenge("challenge from provider"),
        );
        let challenged = registry.status("challenge");
        assert_eq!(challenged.state, ProviderSessionState::Degraded);
        assert_eq!(challenged.retry_after, None);
        assert!(!registry.is_available("challenge"));
    }

    #[test]
    fn manual_challenge_is_not_false_session_expiry_or_automatic_retry() {
        let registry = ProviderSessionRegistry::default();
        registry.record_success("gemini");
        registry.record_gateway_error(
            "gemini",
            &GatewayError::challenge("cookie=private; bearer=secret"),
        );
        let challenged = registry.status("gemini");
        assert_eq!(challenged.state, ProviderSessionState::Degraded);
        assert_eq!(challenged.retry_after, None);
        let message = challenged.last_error.as_deref().unwrap();
        assert!(message.contains("manual verification"));
        assert!(!message.contains("private"));
        assert!(!message.contains("secret"));
        assert!(!message.contains("expired"));
        assert!(!registry.is_routable("gemini"));
        assert!(!registry.is_available("gemini"));
        assert!(registry.manual_challenge_required("gemini"));

        registry.record_probe_success("gemini");
        registry.record_session_import("gemini");
        assert_eq!(registry.status("gemini"), challenged);
        registry.reset_for_retry("gemini").unwrap();
        assert_eq!(
            registry.status("gemini").state,
            ProviderSessionState::Unknown
        );
        assert!(!registry.manual_challenge_required("gemini"));
    }

    #[test]
    fn busy_caller_and_memory_errors_do_not_degrade_a_healthy_session() {
        let registry = ProviderSessionRegistry::default();
        let provider = "healthy";
        registry.record_success(provider);
        for error in [
            GatewayError::provider_busy("busy"),
            GatewayError::typed(GatewayErrorKind::InvalidRequest, "bad request", false),
            GatewayError::typed(GatewayErrorKind::ModelNotFound, "unknown model", false),
            GatewayError::typed(GatewayErrorKind::Memory, "store unavailable", false),
        ] {
            registry.record_gateway_error(provider, &error);
            assert_eq!(registry.status(provider).state, ProviderSessionState::Ready);
        }
    }

    #[test]
    fn transient_errors_enter_cooldown_and_expired_sessions_never_half_open() {
        let registry = ProviderSessionRegistry::default();
        registry.record_error("transient", "temporary network timeout");
        assert_eq!(
            registry.status("transient").state,
            ProviderSessionState::Degraded
        );
        assert!(!registry.is_routable("transient"));
        registry.record_needs_login("expired");
        assert!(!registry.is_routable("expired"));
        assert!(!registry.is_available("expired"));
    }

    #[test]
    fn readiness_does_not_claim_half_open_and_only_one_request_can_claim_it() {
        let registry = ProviderSessionRegistry::default();
        ProviderSessionRegistry::record_error_state(
            &mut registry.lifecycle.lock().unwrap().states,
            "provider",
            false,
            Some(SystemTime::UNIX_EPOCH),
        );
        assert!(registry.is_available("provider"));
        assert!(registry.is_available("provider"));
        assert!(registry.is_routable("provider"));
        assert!(!registry.is_routable("provider"));
    }

    #[test]
    fn cloned_registry_shares_state_but_independent_instances_are_isolated() {
        let first = ProviderSessionRegistry::default();
        let clone = first.clone();
        let second = ProviderSessionRegistry::default();
        first.record_success("provider");
        assert_eq!(clone.status("provider").state, ProviderSessionState::Ready);
        assert_eq!(
            second.status("provider").state,
            ProviderSessionState::Unknown
        );
    }

    #[test]
    fn admin_retry_reset_does_not_falsely_claim_authenticated_session() {
        let registry = ProviderSessionRegistry::default();
        registry.record_needs_login("provider");
        assert!(!registry.is_routable("provider"));
        registry.reset_for_retry("provider").unwrap();
        assert_eq!(
            registry.status("provider").state,
            ProviderSessionState::Unknown
        );
        assert!(registry.is_routable("provider"));
        assert!(registry.status("provider").last_error.is_none());
    }

    #[test]
    fn unlinking_session_requires_reauthentication() {
        let registry = ProviderSessionRegistry::default();
        registry.record_success("provider");
        registry.record_unlinked("provider");
        assert_eq!(
            registry.status("provider").state,
            ProviderSessionState::NeedsLogin
        );
        assert!(!registry.is_routable("provider"));
    }

    #[test]
    fn state_string_conversion_is_stable() {
        assert_eq!(ProviderSessionState::Unknown.as_str(), "unknown");
        assert_eq!(ProviderSessionState::Ready.as_str(), "ready");
        assert_eq!(ProviderSessionState::NeedsLogin.as_str(), "needs_login");
        assert_eq!(ProviderSessionState::Degraded.as_str(), "degraded");
    }
}

#[cfg(test)]
mod probe_outcome_tests {
    use super::*;
    #[test]
    fn composer_probe_cannot_erase_chat_failure_or_explicit_unlink() {
        let registry = ProviderSessionRegistry::default();
        registry.record_gateway_error(
            "chatgpt",
            &GatewayError::typed(GatewayErrorKind::ProviderFailure, "synthetic", true),
        );
        let failed = registry.status("chatgpt");
        registry.record_probe_success("chatgpt");
        registry.record_session_import("chatgpt");
        assert_eq!(registry.status("chatgpt"), failed);
        registry.record_unlinked("grok");
        registry.record_probe_success("grok");
        assert_eq!(
            registry.status("grok").state,
            ProviderSessionState::NeedsLogin
        );
        registry.record_success("chatgpt");
        assert_eq!(
            registry.status("chatgpt").state,
            ProviderSessionState::Ready
        );
    }
}

#[cfg(test)]
mod credential_evidence_lifecycle_tests {
    use super::*;

    #[test]
    fn evidence_requires_matching_epoch_and_expires_after_five_minutes() {
        let reg = ProviderSessionRegistry::default();
        assert!(!reg.credentials_verified("chatgpt"));
        let first = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(!reg.credentials_verified("chatgpt"));
        assert!(reg.record_credentials_verified("chatgpt", first));
        assert!(reg.credentials_verified("chatgpt"));
        let expired_now = Instant::now() + CREDENTIAL_PROOF_TTL + Duration::from_secs(1);
        assert!(!reg.credentials_verified_at("chatgpt", expired_now));
        let second = reg.begin_credential_verification("chatgpt").unwrap();
        assert_ne!(first, second);
        assert!(!reg.record_credentials_verified("chatgpt", first));
        assert!(!reg.credentials_verified("chatgpt"));
        assert!(reg.record_credentials_verified("chatgpt", second));
        assert!(reg.credentials_verified("chatgpt"));
    }

    #[test]
    fn shard_invalidation_keeps_other_providers_proofs_and_epochs() {
        let reg = ProviderSessionRegistry::default();
        let chatgpt = reg.begin_credential_verification("chatgpt").unwrap();
        let metaai = reg.begin_credential_verification("metaai").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", chatgpt));
        assert!(reg.record_credentials_verified("metaai", metaai));
        let chatgpt_epoch = reg.execution_epoch("chatgpt");
        let metaai_epoch = reg.execution_epoch("metaai");

        reg.invalidate_credentials_for(&["chatgpt"]);

        assert!(!reg.credentials_verified("chatgpt"));
        assert_ne!(reg.execution_epoch("chatgpt"), chatgpt_epoch);
        assert!(
            reg.credentials_verified("metaai"),
            "other shard keeps its proof"
        );
        assert_eq!(reg.execution_epoch("metaai"), metaai_epoch);
    }

    #[test]
    fn expired_status_proof_still_blocks_destructive_replay_in_current_epoch() {
        let reg = ProviderSessionRegistry::default();
        assert!(!reg.has_prior_positive_account_observation("chatgpt"));
        let chat = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(!reg.has_prior_positive_account_observation("chatgpt"));
        assert!(reg.record_credentials_verified("chatgpt", chat));

        // The public verification verdict expires, but the same live page
        // remains unsafe to replace without an isolated staging cookie jar.
        let after_ttl = Instant::now() + CREDENTIAL_PROOF_TTL + Duration::from_secs(1);
        assert!(!reg.credentials_verified_at("chatgpt", after_ttl));
        assert!(reg.has_prior_positive_account_observation("chatgpt"));
        assert!(!reg.has_prior_positive_account_observation("metaai"));

        // Starting a new epoch must revoke public authentication, not the
        // safety latch protecting the unchanged live BrowserContext.
        let next = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(!reg.credentials_verified("chatgpt"));
        assert!(reg.has_prior_positive_account_observation("chatgpt"));
        assert!(!reg.record_credentials_verified("chatgpt", chat));
        assert!(!reg.credentials_verified("chatgpt"));
        assert!(reg.record_credentials_verified("chatgpt", next));

        reg.record_needs_login("chatgpt");
        assert!(!reg.has_prior_positive_account_observation("chatgpt"));
        let after_login = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", after_login));
        reg.record_unlinked("chatgpt");
        assert!(!reg.has_prior_positive_account_observation("chatgpt"));

        let before_restart = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", before_restart));
        reg.invalidate_all_credentials();
        assert!(!reg.has_prior_positive_account_observation("chatgpt"));
    }

    #[test]
    fn transient_recheck_and_challenge_keep_only_live_context_replay_barrier() {
        let registry = ProviderSessionRegistry::default();
        let first = registry.begin_credential_verification("chatgpt").unwrap();
        assert!(registry.record_credentials_verified("chatgpt", first));
        assert!(registry.credentials_verified("chatgpt"));

        // A new same-context read-only check has not established fresh auth;
        // its later timeout cannot make the old shared jar disposable.
        let pending = registry.begin_credential_verification("chatgpt").unwrap();
        assert!(!registry.credentials_verified("chatgpt"));
        assert!(registry.has_prior_positive_account_observation("chatgpt"));
        assert!(!registry.record_credentials_verified("chatgpt", first));

        // A managed challenge requires manual attention, not an assertion
        // that previously seen first-party cookie material may be cleared.
        registry.record_gateway_error("chatgpt", &GatewayError::challenge("synthetic challenge"));
        assert!(registry.manual_challenge_required("chatgpt"));
        assert!(!registry.credentials_verified("chatgpt"));
        assert!(registry.has_prior_positive_account_observation("chatgpt"));
        assert!(!registry.record_credentials_verified("chatgpt", pending));

        registry.reset_for_retry("chatgpt").unwrap();
        assert!(registry.has_prior_positive_account_observation("chatgpt"));
        assert!(!registry.credentials_verified("chatgpt"));
        let again = registry.begin_credential_verification("chatgpt").unwrap();
        assert!(registry.record_credentials_verified("chatgpt", again));
        registry.record_needs_login("chatgpt");
        assert!(!registry.has_prior_positive_account_observation("chatgpt"));
        assert!(!registry.credentials_verified("chatgpt"));

        let meta = registry.begin_credential_verification("metaai").unwrap();
        assert!(!registry.has_prior_positive_account_observation("metaai"));
        assert!(!registry.credentials_verified("metaai"));
        registry.invalidate_all_credentials();
        assert!(!registry.record_credentials_verified("metaai", meta));
    }

    #[test]
    fn poisoned_proof_registry_cannot_allow_unsafe_markerless_replay() {
        let reg = ProviderSessionRegistry::default();
        let clone = reg.clone();
        let outcome = std::thread::spawn(move || {
            let _guard = clone.lifecycle.lock().unwrap();
            panic!("synthetic proof registry poison");
        })
        .join();
        assert!(outcome.is_err());
        // This flag is a replay admission barrier, not a login verdict.
        assert!(reg.has_prior_positive_account_observation("chatgpt"));
        assert!(!reg.credentials_verified("chatgpt"));
        assert!(reg.execution_epoch("chatgpt").is_none());
        assert!(!reg.is_available("chatgpt"));
        assert!(!reg.is_routable("chatgpt"));
        assert!(reg.reset_for_retry("chatgpt").is_err());
    }

    #[test]
    fn stale_attempt_results_cannot_mutate_new_lifecycle() {
        for provider in ["chatgpt", "metaai"] {
            let reg = ProviderSessionRegistry::default();
            let stale = reg.execution_epoch(provider).unwrap();
            reg.reset_for_retry(provider).unwrap();
            let current = reg.execution_epoch(provider).unwrap();
            let proof = reg.begin_credential_verification(provider).unwrap();
            assert!(reg.record_credentials_verified(provider, proof));
            assert!(reg.record_health_if_current(provider, current, Ok(())));
            let before = reg.status(provider);
            for error in [
                GatewayError::session_expired("synthetic"),
                GatewayError::challenge("synthetic"),
                GatewayError::provider_failure("synthetic"),
            ] {
                assert!(!reg.record_health_if_current(provider, stale, Err(&error)));
                assert_eq!(reg.status(provider), before);
                assert!(reg.credentials_verified(provider));
            }
            assert!(!reg.record_health_if_current(provider, stale, Ok(())));
            assert_eq!(reg.status(provider), before);
            assert!(reg.record_health_if_current(
                provider,
                current,
                Err(&GatewayError::challenge("synthetic")),
            ));
            assert!(reg.manual_challenge_required(provider));
            assert!(!reg.credentials_verified(provider));
            assert!(reg.has_prior_positive_account_observation(provider));
            assert!(!reg.record_health_if_current(provider, current, Ok(())));
            assert!(reg.manual_challenge_required(provider));
            let before_unlink = reg.execution_epoch(provider).unwrap();
            reg.record_unlinked(provider);
            assert!(!reg.record_health_if_current(provider, before_unlink, Ok(())));
            assert_eq!(reg.status(provider).state, ProviderSessionState::NeedsLogin);
        }
    }

    #[test]
    fn reset_and_worker_result_linearize_without_resurrecting_state() {
        use std::sync::Barrier;

        // Whichever operation wins the shared lifecycle lock, the old
        // success must not survive the completed reset. No sleeps or network.
        for _ in 0..16 {
            let reg = ProviderSessionRegistry::default();
            let epoch = reg.execution_epoch("chatgpt").unwrap();
            let proof = reg.begin_credential_verification("chatgpt").unwrap();
            assert!(reg.record_credentials_verified("chatgpt", proof));
            let barrier = Arc::new(Barrier::new(2));
            let worker = reg.clone();
            let worker_barrier = barrier.clone();
            let publish = std::thread::spawn(move || {
                worker_barrier.wait();
                worker.record_health_if_current("chatgpt", epoch, Ok(()))
            });
            barrier.wait();
            reg.reset_for_retry("chatgpt").unwrap();
            let _accepted_before_reset = publish.join().unwrap();
            assert_eq!(reg.status("chatgpt").state, ProviderSessionState::Unknown);
            assert!(!reg.credentials_verified("chatgpt"));
            assert!(reg.has_prior_positive_account_observation("chatgpt"));
            assert!(!reg.record_health_if_current("chatgpt", epoch, Ok(())));
        }
    }

    #[test]
    fn interactive_mutation_invalidates_proof_and_fences_old_login_completion() {
        let reg = ProviderSessionRegistry::default();
        let original = reg.execution_epoch("chatgpt").unwrap();
        let other = reg.execution_epoch("metaai");
        let proof = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", proof));
        reg.record_success("chatgpt");
        let admitted = reg.begin_session_mutation("chatgpt").unwrap();
        assert_ne!(admitted, original);
        assert_eq!(reg.execution_epoch("metaai"), other);
        assert!(!reg.credentials_verified("chatgpt"));
        assert!(reg.has_prior_positive_account_observation("chatgpt"));
        assert!(!reg.record_credentials_verified("chatgpt", proof));
        assert!(!reg.record_health_if_current("chatgpt", original, Ok(())));
        reg.reset_for_retry("chatgpt").unwrap();
        assert!(!reg.record_health_if_current("chatgpt", admitted, Ok(())));
        let next = reg.begin_session_mutation("chatgpt").unwrap();
        assert!(reg.record_health_if_current("chatgpt", next, Ok(())));
        assert_eq!(reg.status("chatgpt").state, ProviderSessionState::Ready);
        assert!(!reg.credentials_verified("chatgpt"));
        reg.record_unlinked("chatgpt");
        assert!(!reg.has_prior_positive_account_observation("chatgpt"));
        assert!(!reg.record_health_if_current("chatgpt", next, Ok(())));
        assert_eq!(
            reg.status("chatgpt").state,
            ProviderSessionState::NeedsLogin
        );
        assert!(reg.begin_session_mutation("claude").is_none());
        assert_eq!(reg.execution_epoch("metaai"), other);
    }

    #[test]
    fn weak_probe_cannot_override_newer_or_authoritative_lifecycle_state() {
        let reg = ProviderSessionRegistry::default();
        let original = reg.execution_epoch("chatgpt").unwrap();
        let other = reg.execution_epoch("metaai");
        reg.reset_for_retry("chatgpt").unwrap();
        for ready in [false, true] {
            assert!(!reg.record_weak_probe_if_current("chatgpt", original, ready));
        }
        let current = reg.execution_epoch("chatgpt").unwrap();
        assert!(reg.record_weak_probe_if_current("chatgpt", current, true));
        assert_eq!(reg.status("chatgpt").state, ProviderSessionState::Ready);
        assert!(!reg.credentials_verified("chatgpt"));
        let proof = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", proof));
        assert!(reg.record_weak_probe_if_current("chatgpt", current, false));
        assert!(reg.credentials_verified("chatgpt"));
        assert_eq!(reg.status("chatgpt").state, ProviderSessionState::Ready);
        reg.record_gateway_error("chatgpt", &GatewayError::challenge("synthetic"));
        let challenge = reg.execution_epoch("chatgpt").unwrap();
        for ready in [false, true] {
            assert!(reg.record_weak_probe_if_current("chatgpt", challenge, ready));
            assert!(reg.manual_challenge_required("chatgpt"));
        }
        reg.record_unlinked("chatgpt");
        let unlinked = reg.execution_epoch("chatgpt").unwrap();
        let before = reg.status("chatgpt");
        for ready in [false, true] {
            assert!(!reg.record_weak_probe_if_current("chatgpt", challenge, ready));
            assert!(reg.record_weak_probe_if_current("chatgpt", unlinked, ready));
            assert_eq!(reg.status("chatgpt"), before);
        }
        reg.invalidate_all_credentials();
        assert!(!reg.record_weak_probe_if_current("chatgpt", unlinked, true));
        assert_eq!(reg.status("metaai").state, ProviderSessionState::Unknown);
        assert_ne!(reg.execution_epoch("metaai"), other);
    }

    #[test]
    fn weak_probe_failure_only_degrades_unknown_without_replay_protection() {
        let reg = ProviderSessionRegistry::default();
        let epoch = reg.execution_epoch("metaai").unwrap();
        assert!(reg.record_weak_probe_if_current("metaai", epoch, false));
        assert_eq!(reg.status("metaai").state, ProviderSessionState::Degraded);
        assert!(reg.record_weak_probe_if_current("metaai", epoch, true));
        assert_eq!(reg.status("metaai").state, ProviderSessionState::Degraded);
        let epoch = reg.execution_epoch("chatgpt").unwrap();
        let proof = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", proof));
        assert!(reg.record_weak_probe_if_current("chatgpt", epoch, false));
        assert_eq!(reg.status("chatgpt").state, ProviderSessionState::Unknown);
        assert!(reg.credentials_verified("chatgpt"));
    }

    #[test]
    fn refresh_publication_is_owned_by_actual_mutation_epoch() {
        let reg = ProviderSessionRegistry::default();
        let original = reg.execution_epoch("chatgpt").unwrap();
        let other = reg.execution_epoch("metaai");
        let (changed, proof) = reg
            .begin_refresh_if_current("chatgpt", original, true)
            .unwrap();
        assert_ne!(original, changed);
        assert_eq!(reg.execution_epoch("metaai"), other);
        reg.reset_for_retry("chatgpt").unwrap();
        assert!(reg
            .begin_refresh_if_current("chatgpt", changed, true)
            .is_none());
        reg.record_needs_login("chatgpt");
        let before = reg.status("chatgpt");
        assert!(!reg.record_refresh_if_current("chatgpt", changed, proof, true, true));
        assert_eq!(reg.status("chatgpt"), before);
        assert!(!reg.credentials_verified("chatgpt"));

        let current = reg.execution_epoch("chatgpt").unwrap();
        let (same, proof) = reg
            .begin_refresh_if_current("chatgpt", current, false)
            .unwrap();
        assert_eq!(same, current);
        assert!(!reg.record_refresh_if_current("chatgpt", current, None, true, false));
        assert!(reg.record_refresh_if_current("chatgpt", current, proof, true, false));
        assert!(reg.credentials_verified("chatgpt"));
        assert_eq!(reg.status("chatgpt").state, ProviderSessionState::Unknown);
        reg.record_unlinked("chatgpt");
        assert!(!reg.record_health_if_current("chatgpt", current, Ok(())));
    }

    #[test]
    fn metaai_refresh_publishes_an_optional_viewer_flag_proof() {
        // #1329: a verified refresh publishes Meta AI's proof...
        let reg = ProviderSessionRegistry::default();
        let epoch = reg.execution_epoch("metaai").unwrap();
        let (epoch, token) = reg
            .begin_refresh_if_current("metaai", epoch, false)
            .unwrap();
        assert!(token.is_some());
        assert!(reg.record_refresh_if_current("metaai", epoch, token, true, true));
        assert!(reg.credentials_verified("metaai"));

        // ...while absent flags (no proof) still complete the import.
        let reg = ProviderSessionRegistry::default();
        let epoch = reg.execution_epoch("metaai").unwrap();
        let (epoch, _) = reg
            .begin_refresh_if_current("metaai", epoch, false)
            .unwrap();
        assert!(reg.record_refresh_if_current("metaai", epoch, None, true, true));
        assert!(!reg.credentials_verified("metaai"));
        assert_eq!(reg.status("metaai").state, ProviderSessionState::Ready);

        // A superseded verification epoch never publishes a proof.
        let reg = ProviderSessionRegistry::default();
        let epoch = reg.execution_epoch("metaai").unwrap();
        let (_, old) = reg
            .begin_refresh_if_current("metaai", epoch, false)
            .unwrap();
        let (epoch, _) = reg
            .begin_refresh_if_current("metaai", epoch, false)
            .unwrap();
        assert!(reg.record_refresh_if_current("metaai", epoch, old, true, true));
        assert!(!reg.credentials_verified("metaai"));
    }

    #[test]
    fn superseded_refresh_proof_cannot_publish_even_in_same_execution_epoch() {
        let reg = ProviderSessionRegistry::default();
        let epoch = reg.execution_epoch("chatgpt").unwrap();
        let (_, old) = reg
            .begin_refresh_if_current("chatgpt", epoch, false)
            .unwrap();
        let (_, current) = reg
            .begin_refresh_if_current("chatgpt", epoch, false)
            .unwrap();
        assert!(!reg.record_refresh_if_current("chatgpt", epoch, old, true, true));
        assert!(!reg.credentials_verified("chatgpt"));
        assert!(reg.record_refresh_if_current("chatgpt", epoch, current, true, true));
        assert!(reg.credentials_verified("chatgpt"));
        assert_eq!(reg.status("chatgpt").state, ProviderSessionState::Ready);
    }

    #[test]
    fn current_expiry_revokes_proof_and_fences_later_success() {
        let reg = ProviderSessionRegistry::default();
        let epoch = reg.execution_epoch("chatgpt").unwrap();
        let other = reg.execution_epoch("metaai");
        let proof = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", proof));
        assert!(reg.record_health_if_current(
            "chatgpt",
            epoch,
            Err(&GatewayError::session_expired("synthetic")),
        ));
        assert!(!reg.credentials_verified("chatgpt"));
        assert!(!reg.has_prior_positive_account_observation("chatgpt"));
        assert!(!reg.record_health_if_current("chatgpt", epoch, Ok(())));
        assert_eq!(
            reg.status("chatgpt").state,
            ProviderSessionState::NeedsLogin
        );
        assert_eq!(reg.execution_epoch("metaai"), other);
    }

    #[test]
    fn lifecycle_invalidation_preserves_scope_and_replay_latch() {
        let reg = ProviderSessionRegistry::default();
        let chatgpt = reg.execution_epoch("chatgpt").unwrap();
        let metaai = reg.execution_epoch("metaai").unwrap();
        let proof = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", proof));
        reg.record_success("chatgpt");
        reg.reset_for_retry("chatgpt").unwrap();
        let after_reset = reg.execution_epoch("chatgpt").unwrap();
        assert_ne!(after_reset, chatgpt);
        assert_eq!(reg.status("chatgpt").state, ProviderSessionState::Unknown);
        assert!(reg.has_prior_positive_account_observation("chatgpt"));
        assert!(!reg.record_credentials_verified("chatgpt", proof));

        reg.record_unlinked("chatgpt");
        let after_unlink = reg.execution_epoch("chatgpt").unwrap();
        assert_ne!(after_unlink, after_reset);
        assert_eq!(
            reg.status("chatgpt").state,
            ProviderSessionState::NeedsLogin
        );
        assert!(!reg.has_prior_positive_account_observation("chatgpt"));
        assert_eq!(reg.execution_epoch("metaai"), Some(metaai));
        reg.invalidate_all_credentials();
        assert_ne!(reg.execution_epoch("chatgpt"), Some(after_unlink));
        assert_ne!(reg.execution_epoch("metaai"), Some(metaai));
        assert_eq!(
            reg.status("chatgpt").state,
            ProviderSessionState::NeedsLogin
        );
    }

    #[test]
    fn logout_restart_and_typed_expiry_revoke_previous_evidence() {
        let reg = ProviderSessionRegistry::default();
        let a = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", a));
        reg.record_unlinked("chatgpt");
        assert!(!reg.credentials_verified("chatgpt"));
        assert!(!reg.record_credentials_verified("chatgpt", a));

        let b = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", b));
        reg.record_needs_login("chatgpt");
        assert!(!reg.credentials_verified("chatgpt"));
        let c = reg.begin_credential_verification("chatgpt").unwrap();
        reg.invalidate_all_credentials();
        assert!(!reg.record_credentials_verified("chatgpt", c));
        assert!(!reg.credentials_verified("chatgpt"));
    }

    #[test]
    fn cloned_registry_and_provider_epochs_are_isolated() {
        let reg = ProviderSessionRegistry::default();
        let clone = reg.clone();
        let chat = reg.begin_credential_verification("chatgpt").unwrap();
        let meta = reg.begin_credential_verification("metaai").unwrap();
        assert!(clone.record_credentials_verified("chatgpt", chat));
        assert!(!clone.credentials_verified("metaai"));
        assert!(reg.record_credentials_verified("metaai", meta));
        reg.invalidate_credentials("chatgpt");
        assert!(!clone.credentials_verified("chatgpt"));
        assert!(clone.credentials_verified("metaai"));
        assert!(!ProviderSessionRegistry::default().credentials_verified("metaai"));
        assert!(!clone.record_credentials_verified("chatgpt", chat));
    }

    #[test]
    fn transient_non_authentication_failure_does_not_mislabel_credentials_expired() {
        let reg = ProviderSessionRegistry::default();
        let epoch = reg.begin_credential_verification("chatgpt").unwrap();
        assert!(reg.record_credentials_verified("chatgpt", epoch));
        reg.record_probe_failure("chatgpt");
        assert!(reg.credentials_verified("chatgpt"));
        reg.record_needs_login("chatgpt");
        assert!(!reg.credentials_verified("chatgpt"));
    }
}

#[cfg(test)]
mod bounded_request_diagnostic_tests {
    use super::*;

    // Convenience methods for the pre-existing same-epoch fixtures. Tests
    // crossing worker replacement explicitly hold the original epoch.
    impl ProviderSessionRegistry {
        fn begin_request_attempt(&self, provider: &str, request_id: &str) {
            self.begin_request_attempt_in_epoch(
                self.request_diagnostic_epoch(),
                provider,
                request_id,
            );
        }

        fn record_request_failure(
            &self,
            provider: &str,
            request_id: &str,
            stage: &str,
            reason: &str,
            duration_ms: u64,
        ) {
            self.record_request_failure_in_epoch(
                self.request_diagnostic_epoch(),
                provider,
                request_id,
                stage,
                reason,
                duration_ms,
            );
        }
    }

    const FIRST: &str = "5f855e0d-5b22-4a93-b925-98db841a1ee1";
    const SECOND: &str = "e7d97a2b-195b-43db-9c8e-9f8a0da3408d";

    #[test]
    fn older_completion_cannot_replace_latest_attempt() {
        let reg = ProviderSessionRegistry::default();
        reg.begin_request_attempt("chatgpt", FIRST);
        reg.begin_request_attempt("chatgpt", SECOND);
        reg.record_request_failure("chatgpt", FIRST, "json_completion", "timeout", 500);
        assert!(reg.last_failed_request("chatgpt").is_none());
        reg.record_request_failure(
            "chatgpt",
            SECOND,
            "first_stream_event",
            "backend_unavailable",
            123,
        );
        let latest = reg.last_failed_request("chatgpt").unwrap();
        assert_eq!(latest.request_id.to_string(), SECOND);
        assert_eq!(latest.stage, "first_stream_event");
        assert_eq!(latest.reason, "backend_unavailable");
        assert_eq!(latest.duration_ms, 123);
    }

    #[test]
    fn execution_epochs_are_provider_scoped_and_rotate_without_health_changes() {
        let registry = ProviderSessionRegistry::default();
        let clone = registry.clone();
        let separate = ProviderSessionRegistry::default();
        let chatgpt = registry.execution_epoch("chatgpt").unwrap();
        let metaai = registry.execution_epoch("metaai").unwrap();
        assert_ne!(chatgpt, metaai);
        assert_ne!(Some(chatgpt), separate.execution_epoch("chatgpt"));
        assert_eq!(Some(chatgpt), clone.execution_epoch("chatgpt"));
        assert_eq!(registry.execution_epoch("claude"), None);

        registry.record_success("chatgpt");
        let status = registry.status("chatgpt");
        registry.rotate_execution_epoch("chatgpt");
        let next = clone.execution_epoch("chatgpt").unwrap();
        assert_ne!(next, chatgpt);
        assert_eq!(clone.execution_epoch("metaai"), Some(metaai));
        assert_eq!(registry.status("chatgpt"), status);

        registry.rotate_execution_epoch("claude");
        assert_eq!(registry.execution_epoch("chatgpt"), Some(next));
        registry.reset_for_retry("chatgpt").unwrap();
        assert_ne!(registry.execution_epoch("chatgpt"), Some(next));
        assert_eq!(registry.execution_epoch("metaai"), Some(metaai));
        let before_restart = registry.execution_epoch("chatgpt");
        registry.invalidate_all_credentials();
        assert_ne!(registry.execution_epoch("chatgpt"), before_restart);
        assert_ne!(registry.execution_epoch("metaai"), Some(metaai));
    }

    #[test]
    fn worker_restart_revokes_prior_failure_slots_and_late_callbacks() {
        let registry = ProviderSessionRegistry::default();
        let old_worker = registry.clone();
        let old_epoch = old_worker.request_diagnostic_epoch();
        let post_restart = "4b66c0ab-cf23-4cea-8fcf-4bf73a4c1b80";

        // A failed request ID is valid only for the browser worker that
        // began that attempt. Both providers are independently tracked.
        registry.begin_request_attempt("chatgpt", FIRST);
        registry.record_request_failure(
            "chatgpt",
            FIRST,
            "first_stream_event",
            "backend_unavailable",
            17_500,
        );
        registry.begin_request_attempt("metaai", SECOND);
        registry.record_request_failure("metaai", SECOND, "backend_admission", "timeout", 120_000);
        registry.record_success("metaai");
        let meta_state_before = registry.status("metaai");

        let account_epoch = registry.begin_credential_verification("chatgpt").unwrap();
        assert!(registry.record_credentials_verified("chatgpt", account_epoch));
        assert!(registry.last_failed_request("chatgpt").is_some());
        assert!(registry.last_failed_request("metaai").is_some());

        // This is exactly the lifecycle boundary invoked by browser_thread
        // when a replacement Obscura worker starts. No vault or sessions are
        // touched. Old status cannot be mistaken for a new worker attempt.
        registry.invalidate_all_credentials();
        assert!(!registry.credentials_verified("chatgpt"));
        assert!(!registry.record_credentials_verified("chatgpt", account_epoch));
        assert!(registry.last_failed_request("chatgpt").is_none());
        assert!(registry.last_failed_request("metaai").is_none());
        assert_eq!(
            registry.last_request_attempts.lock().unwrap().slots.len(),
            0
        );
        assert_eq!(registry.status("metaai"), meta_state_before);

        // A late old-worker callback cannot resurrect an old failure.
        old_worker.record_request_failure_in_epoch(
            old_epoch,
            "chatgpt",
            FIRST,
            "json_completion",
            "timeout",
            120_000,
        );
        old_worker.record_request_failure_in_epoch(
            old_epoch,
            "metaai",
            SECOND,
            "json_completion",
            "timeout",
            120_000,
        );
        assert!(registry.last_failed_request("chatgpt").is_none());
        assert!(registry.last_failed_request("metaai").is_none());

        // A post-restart request gets its own slot and can publish only its
        // own typed, redacted failure. A late old callback cannot replace it.
        registry.begin_request_attempt("chatgpt", post_restart);
        old_worker.record_request_failure_in_epoch(
            old_epoch,
            "chatgpt",
            FIRST,
            "first_stream_event",
            "session_expired",
            120_000,
        );
        assert!(registry.last_failed_request("chatgpt").is_none());
        registry.record_request_failure(
            "chatgpt",
            post_restart,
            "first_stream_event",
            "timeout",
            250,
        );
        let current = registry.last_failed_request("chatgpt").unwrap();
        assert_eq!(current.request_id, post_restart);
        assert_eq!(current.stage, "first_stream_event");
        assert_eq!(current.reason, "timeout");
        assert_eq!(current.duration_ms, 250);
        assert!(registry.last_failed_request("metaai").is_none());
        assert_eq!(
            registry.last_request_attempts.lock().unwrap().slots.len(),
            1
        );
    }

    #[test]
    fn delayed_begin_and_same_request_id_cannot_cross_diagnostic_epoch() {
        let registry = ProviderSessionRegistry::default();
        let old = registry.request_diagnostic_epoch();
        registry.begin_request_attempt_in_epoch(old, "chatgpt", FIRST);
        registry.invalidate_all_credentials();
        let new = registry.request_diagnostic_epoch();
        assert_ne!(old, new);

        // Reuse the request ID deliberately to exercise the epoch fence
        // independently of the normal UUID mismatch protection.
        registry.begin_request_attempt_in_epoch(new, "chatgpt", FIRST);
        assert!(registry.record_request_failure_in_epoch(
            new,
            "chatgpt",
            FIRST,
            "json_completion",
            "timeout",
            10,
        ));
        registry.begin_request_attempt_in_epoch(old, "chatgpt", SECOND);
        registry.begin_request_attempt_in_epoch(old, "metaai", SECOND);
        assert!(!registry.record_request_failure_in_epoch(
            old,
            "chatgpt",
            FIRST,
            "json_completion",
            "session_expired",
            20,
        ));
        assert!(!registry.record_request_failure_in_epoch(
            old,
            "metaai",
            SECOND,
            "json_completion",
            "timeout",
            20,
        ));
        assert_eq!(
            registry.last_failed_request("chatgpt").unwrap().reason,
            "timeout"
        );
        assert!(registry.last_failed_request("metaai").is_none());
        assert_eq!(
            registry.last_request_attempts.lock().unwrap().slots.len(),
            1
        );
    }

    #[test]
    fn bounded_provider_cardinality_and_cross_provider_isolation() {
        let reg = ProviderSessionRegistry::default();
        reg.begin_request_attempt("metaai", FIRST);
        reg.record_request_failure("metaai", FIRST, "backend_admission", "timeout", 240_000);
        reg.begin_request_attempt("chatgpt", SECOND);
        reg.record_request_failure("chatgpt", SECOND, "candidate_admission", "provider_busy", 2);
        reg.begin_request_attempt("grok", FIRST);
        reg.record_request_failure("grok", FIRST, "candidate_admission", "provider_busy", 2);
        assert_eq!(reg.last_request_attempts.lock().unwrap().slots.len(), 2);
        assert!(reg.last_failed_request("grok").is_none());
        assert_eq!(
            reg.last_failed_request("metaai").unwrap().duration_ms,
            120_000
        );
        reg.clear_last_request("chatgpt");
        assert!(reg.last_failed_request("chatgpt").is_none());
        assert!(reg.last_failed_request("metaai").is_some());
    }

    #[test]
    fn daily_cap_failure_reason_is_preserved() {
        let reg = ProviderSessionRegistry::default();
        reg.begin_request_attempt("chatgpt", FIRST);
        reg.record_request_failure("chatgpt", FIRST, "candidate_admission", "daily_cap", 1);
        assert_eq!(
            reg.last_failed_request("chatgpt").unwrap().reason,
            "daily_cap"
        );
    }

    #[test]
    fn unsafe_stage_reason_and_id_cannot_leak_tokens_or_urls() {
        let reg = ProviderSessionRegistry::default();
        reg.begin_request_attempt("chatgpt", "cookie=verysecret");
        assert!(reg.last_failed_request("chatgpt").is_none());
        reg.begin_request_attempt("chatgpt", FIRST);
        reg.record_request_failure(
            "chatgpt",
            FIRST,
            "https://private.example/credential",
            "bearer_secret_from_upstream",
            u64::MAX,
        );
        let record = reg.last_failed_request("chatgpt").unwrap();
        let serialized = serde_json::to_string(&record).unwrap();
        assert_eq!(record.stage, "unknown");
        assert_eq!(record.reason, "unclassified");
        assert_eq!(record.duration_ms, 120_000);
        for private in [
            "private.example",
            "bearer_secret",
            "credential",
            "verysecret",
        ] {
            assert!(!serialized.contains(private));
        }
        assert_eq!(
            serde_json::to_value(&record)
                .unwrap()
                .as_object()
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn no_failure_expiry_unlink_and_reset_do_not_fake_success() {
        let reg = ProviderSessionRegistry::default();
        reg.begin_request_attempt("chatgpt", FIRST);
        assert!(reg.last_failed_request("chatgpt").is_none());
        reg.record_request_failure("chatgpt", FIRST, "json_completion", "unclassified", 1);
        let expired = Instant::now() + LAST_FAILED_REQUEST_TTL + Duration::from_secs(1);
        assert!(reg.last_failed_request_at("chatgpt", expired).is_none());
        reg.record_unlinked("chatgpt");
        assert!(reg.last_failed_request("chatgpt").is_none());
        reg.begin_request_attempt("chatgpt", SECOND);
        reg.record_request_failure("chatgpt", SECOND, "backend_admission", "timeout", 1);
        reg.reset_for_retry("chatgpt").unwrap();
        assert!(reg.last_failed_request("chatgpt").is_none());
    }
}
