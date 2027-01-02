use super::pool_policy;
use crate::config::AppConfig;
use crate::login::{self, LoginAction, LoginView};
use crate::metrics::MetricsRegistry;
use crate::provider_guard::ProviderGuard;
use crate::provider_lease::{
    AccountLimits, Place, ProviderLeases, ProviderPages, ProviderUse, Purpose,
};
use crate::provider_state::ProviderSessionRegistry;
use crate::providers::{self, Provider, ProviderChunk};
use crate::session::{self, SessionWriteTracker};
use anyhow::Result;
use dashmap::DashMap;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

#[path = "pool/browser_factory.rs"]
mod browser_factory;
#[path = "pool/diagnostics.rs"]
mod diagnostics;
#[path = "pool/login_helpers.rs"]
mod login_helpers;
#[path = "pool/loop_lag.rs"]
mod loop_lag;
#[path = "pool/navigation.rs"]
mod navigation;
#[path = "pool/page_cache.rs"]
mod page_cache;
#[path = "pool/page_session.rs"]
mod page_session;
pub(crate) use page_session::log_qwen_navigation_probe;
#[path = "pool/supervisor.rs"]
mod supervisor;
#[path = "pool/worker.rs"]
mod worker;
use browser_factory::build_browser;
use diagnostics::verify_session_page;
pub use diagnostics::ProviderSessionExpiredError;

/// True when a session refresh saved nothing destructive because a live,
/// already-authenticated ChatGPT/Meta AI page was preserved instead of
/// replaying a changed snapshot into the shared cookie jar. This is the
/// intended safety outcome, not an activation failure.
pub(crate) fn is_live_replay_deferred(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<page_session::ReplayRequiresIsolatedContext>()
        .is_some()
}

#[cfg(test)]
pub(crate) fn live_replay_deferred_error_for_test() -> anyhow::Error {
    page_session::ReplayRequiresIsolatedContext.into()
}
use login_helpers::{
    build_login_view, login_active_info, sweep_login_pages, touch_login_meta, LoginMeta,
};
use navigation::{provider_landing_navigation_ready, provider_thread_navigation_ready};
use page_cache::{PageLease, ProviderPageCache, SharedPages};
use page_session::PageSession;
use supervisor::{
    closed_command_channel, effective_session_pool_size, join_finished_worker,
    join_worker_on_shutdown, next_browser_worker_restart_backoff, wait_for_worker_shutdown,
    BrowserWorkerSpawner,
};
use worker::browser_thread;

/// Classify restart warm-up failures without copying provider/engine error strings.
/// Type-owned evidence can indicate a challenge or first-party denial, but this
/// diagnostic alone never establishes whether a saved credential is valid.
fn browser_worker_restart_failure_category(error: &anyhow::Error) -> &'static str {
    if error
        .downcast_ref::<BrowserWorkerUnavailableError>()
        .is_some()
    {
        "browser_worker_unavailable"
    } else if error
        .downcast_ref::<providers::ProviderChallengeError>()
        .is_some()
    {
        "manual_verification_required"
    } else if error
        .downcast_ref::<providers::metaai::MetaAiDocumentDeniedError>()
        .is_some()
    {
        "provider_document_denied"
    } else if error
        .downcast_ref::<ProviderSessionExpiredError>()
        .is_some()
    {
        "provider_session_expired"
    } else {
        "browser_worker_warmup_failed"
    }
}

#[cfg(test)]
mod worker_restart_failure_redaction_tests {
    use super::{
        browser_worker_restart_failure_category, providers, BrowserWorkerUnavailableError,
        ProviderSessionExpiredError,
    };

    #[test]
    fn known_rust_source_types_are_distinct_without_error_text() {
        assert_eq!(
            browser_worker_restart_failure_category(&anyhow::Error::new(
                BrowserWorkerUnavailableError
            )),
            "browser_worker_unavailable"
        );
        assert_eq!(
            browser_worker_restart_failure_category(&anyhow::Error::new(
                providers::ProviderChallengeError::new("chatgpt")
            )),
            "manual_verification_required"
        );
        assert_eq!(
            browser_worker_restart_failure_category(&anyhow::Error::new(
                providers::metaai::MetaAiDocumentDeniedError
            )),
            "provider_document_denied"
        );
        assert_eq!(
            browser_worker_restart_failure_category(&anyhow::Error::new(
                ProviderSessionExpiredError
            )),
            "provider_session_expired"
        );
    }

    #[test]
    fn wrapped_source_type_survives_untrusted_context() {
        let error = anyhow::Error::new(providers::metaai::MetaAiDocumentDeniedError)
            .context("cookie=secret https://gateway.meta.ai/?token=private");
        assert_eq!(
            browser_worker_restart_failure_category(&error),
            "provider_document_denied"
        );
    }

    #[test]
    fn raw_errors_cannot_inject_credentials_or_fake_expiry() {
        for raw in [
            "HTTP 403 provider_session_expired cookie=secret",
            "https://example.invalid/?token=private",
            "SQL INSERT /Users/owner/private/vault",
        ] {
            let error = anyhow::anyhow!("{raw}").context("wrapped secret data");
            assert_eq!(
                browser_worker_restart_failure_category(&error),
                "browser_worker_warmup_failed"
            );
        }
    }
}

#[cfg(test)]
mod queue_capacity_tests {
    use super::effective_session_pool_size;

    #[test]
    fn configured_capacity_never_exceeds_single_persistent_page() {
        assert_eq!(effective_session_pool_size(1), 1);
        assert_eq!(effective_session_pool_size(2), 1);
        assert_eq!(effective_session_pool_size(8), 1);
    }
}

#[derive(Debug)]
pub struct ProviderBusyError;

impl std::fmt::Display for ProviderBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider queue timeout expired")
    }
}

impl std::error::Error for ProviderBusyError {}

/// A command could not be delivered because the browser worker is restarting.
/// Callers may safely retry this error against another provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserWorkerUnavailableError;

impl BrowserWorkerUnavailableError {
    pub fn is_retryable(&self) -> bool {
        true
    }
}

impl std::fmt::Display for BrowserWorkerUnavailableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("browser worker unavailable; retry after recovery")
    }
}

impl std::error::Error for BrowserWorkerUnavailableError {}

fn browser_worker_unavailable() -> anyhow::Error {
    anyhow::Error::new(BrowserWorkerUnavailableError)
}

#[cfg(test)]
mod test_adapter_restore_tests {
    use super::{
        record_test_adapter_error, record_test_adapter_restore_result, TestAdapterErrorPhase,
        TestAdapterReport,
    };

    #[test]
    fn restore_success_allows_adapter_probe_to_continue() {
        let mut report = TestAdapterReport::default();
        assert!(record_test_adapter_restore_result(
            &mut report,
            "session restore failed",
            Ok(())
        ));
        assert!(report.errors.is_empty());
    }

    #[test]
    fn restore_failure_is_reported_and_stops_adapter_probe() {
        let mut report = TestAdapterReport::default();
        let should_continue = record_test_adapter_restore_result(
            &mut report,
            "session restore failed",
            Err(anyhow::anyhow!("injected restore failure")),
        );
        assert!(!should_continue);
        assert_eq!(report.errors, vec!["session_restore_failed"]);
    }

    #[test]
    fn all_worker_error_phases_redact_upstream_display_and_debug_data() {
        let source = anyhow::anyhow!(
            "https://private.invalid/path?token=secret; Bearer hidden; cookie=private"
        );
        for (phase, category) in [
            (TestAdapterErrorPhase::OpenPage, "open_page_failed"),
            (
                TestAdapterErrorPhase::SessionFileLoad,
                "session_file_load_failed",
            ),
            (
                TestAdapterErrorPhase::InputSelector,
                "input_selector_unavailable",
            ),
            (TestAdapterErrorPhase::InputType, "input_type_failed"),
            (TestAdapterErrorPhase::Send, "send_submission_failed"),
        ] {
            let mut report = TestAdapterReport::default();
            record_test_adapter_error(&mut report, phase, &source);
            assert_eq!(report.errors, [category]);
            let serialized = serde_json::to_string(&report).unwrap();
            assert!(serialized.contains(category));
            for private in [
                "https://private.invalid/",
                "token=secret",
                "Bearer hidden",
                "cookie=private",
            ] {
                assert!(!serialized.contains(private), "untrusted error leaked");
            }
        }
    }

    #[test]
    fn untrusted_restore_error_and_stage_never_enter_serialized_diagnostics() {
        let mut report = TestAdapterReport::default();
        let private = anyhow::anyhow!(
            "https://private.invalid/session?token=secret; cookie=private; /vault/secret"
        );
        assert!(!record_test_adapter_restore_result(
            &mut report,
            "session restore failed",
            Err(private)
        ));
        let mut untrusted_stage = TestAdapterReport::default();
        assert!(!record_test_adapter_restore_result(
            &mut untrusted_stage,
            "stage=private-cookie",
            Err(anyhow::anyhow!("Bearer secret-value"))
        ));
        assert_eq!(report.errors, ["session_restore_failed"]);
        assert_eq!(untrusted_stage.errors, ["test_adapter_operation_failed"]);
        for serialized in [
            serde_json::to_string(&report).unwrap(),
            serde_json::to_string(&untrusted_stage).unwrap(),
        ] {
            for private in [
                "https://private.invalid/",
                "token=secret",
                "cookie=private",
                "/vault/secret",
                "stage=private-cookie",
                "Bearer secret-value",
            ] {
                assert!(
                    !serialized.contains(private),
                    "leaked untrusted error material"
                );
            }
        }
    }
}

#[cfg(test)]
mod browser_worker_error_tests {
    use super::{browser_worker_unavailable, BrowserWorkerUnavailableError};

    #[test]
    fn worker_loss_is_exposed_as_a_typed_retryable_error() {
        let error = browser_worker_unavailable();
        let typed = error
            .downcast_ref::<BrowserWorkerUnavailableError>()
            .expect("worker loss should preserve its error type");
        assert!(typed.is_retryable());
    }
}

/// ObscuraPool - one persistent, pre-warmed page per provider
/// (DashMap-indexed by provider name on the API side).
///
/// The embedded obscura engine is thread-affine (each Page wraps a V8
/// runtime behind a RefCell and is neither Clone nor Send), so all pages
/// live on a dedicated browser thread running a current-thread runtime
/// and LocalSet. The HTTP side talks to it over channels; per-provider
/// semaphores (this side) bound concurrent sends, and a per-provider
/// async mutex (browser side) serializes access to its single page.
/// Provider switch is therefore a channel send + map lookup, not a
/// process/tab spawn.
pub struct ObscuraPool {
    /// Browser worker shards (#1912): index 0 serves every provider without
    /// a dedicated thread; each other shard serves exactly one provider.
    shards: Vec<WorkerShard>,
    semaphores: DashMap<String, Arc<Semaphore>>,
    cfg: Arc<AppConfig>,
    shutting_down: Arc<AtomicBool>,
    provider_guard: ProviderGuard,
    provider_sessions: ProviderSessionRegistry,
    metrics: MetricsRegistry,
    leases: ProviderLeases,
}

/// One browser thread (current-thread runtime + LocalSet) with its own
/// command channel, readiness and restart supervisor. Synchronous page work
/// on one shard never blocks another shard's providers.
struct WorkerShard {
    /// Bounded metric/log label: the dedicated provider's name or "shared".
    label: String,
    /// Enabled providers this shard owns.
    providers: Vec<String>,
    cmd_tx: Arc<tokio::sync::RwLock<mpsc::Sender<Command>>>,
    ready: tokio::sync::Mutex<Option<oneshot::Receiver<Result<()>>>>,
    worker_ready: Arc<AtomicBool>,
    worker_generation: Arc<AtomicU64>,
}

pub(super) const SHARED_SHARD: &str = "shared";

/// Split enabled providers into worker shards: a dedicated shard per
/// enabled provider listed in `obscura.dedicated_provider_threads`, plus the
/// shared shard (always present, first) for the rest. Each shard's config
/// enables only its own providers.
fn shard_plan(cfg: &AppConfig) -> Vec<(String, Arc<AppConfig>, Vec<String>)> {
    let enabled: Vec<String> = cfg
        .providers
        .iter()
        .filter(|p| p.enabled)
        .map(|p| p.name.clone())
        .collect();
    let mut dedicated: Vec<String> = Vec::new();
    for name in &cfg.obscura.dedicated_provider_threads {
        if enabled.contains(name) && !dedicated.contains(name) {
            dedicated.push(name.clone());
        }
    }
    let restricted = |owned: &[String]| {
        let mut shard_cfg = cfg.clone();
        for provider in &mut shard_cfg.providers {
            provider.enabled = provider.enabled && owned.contains(&provider.name);
        }
        Arc::new(shard_cfg)
    };
    let shared: Vec<String> = enabled
        .iter()
        .filter(|name| !dedicated.contains(name))
        .cloned()
        .collect();
    let mut plan = vec![(SHARED_SHARD.to_owned(), restricted(&shared), shared)];
    for name in dedicated {
        let owned = vec![name.clone()];
        plan.push((name, restricted(&owned), owned));
    }
    plan
}

/// The label a worker reports for its own shard (from its restricted config).
pub(super) fn shard_label(cfg: &AppConfig) -> String {
    let mut enabled = cfg.providers.iter().filter(|p| p.enabled);
    match (enabled.next(), enabled.next()) {
        (Some(only), None)
            if cfg
                .obscura
                .dedicated_provider_threads
                .iter()
                .any(|name| name == &only.name) =>
        {
            only.name.clone()
        }
        _ => SHARED_SHARD.to_owned(),
    }
}

/// A read-only source-backed account check on the *current* warmed page.
/// This is deliberately distinct from the legacy URL/composer readiness probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Operator-facing paired proof UI is tracked in #1328.
pub enum FirstPartyAccountVerdict {
    Verified,
    ExplicitUnauthenticated,
    Unknown,
    Unsupported,
}

#[allow(dead_code)] // Kept fixed and redacted for future extension status.
impl FirstPartyAccountVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::ExplicitUnauthenticated => "unauthenticated",
            Self::Unknown => "unknown",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Internal observation only; the epoch never crosses the relay API.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FirstPartyAccountObservation {
    pub(crate) verdict: FirstPartyAccountVerdict,
    pub(crate) epoch: Option<crate::provider_state::ExecutionEpoch>,
}

impl FirstPartyAccountObservation {
    pub(crate) fn current_verdict(
        self,
        registry: &ProviderSessionRegistry,
        provider: &str,
    ) -> FirstPartyAccountVerdict {
        match self.verdict {
            FirstPartyAccountVerdict::Verified
            | FirstPartyAccountVerdict::ExplicitUnauthenticated
                if self.epoch.is_none() || self.epoch != registry.execution_epoch(provider) =>
            {
                FirstPartyAccountVerdict::Unknown
            }
            verdict => verdict,
        }
    }
}

enum Command {
    Discover {
        provider: Provider,
        reply: oneshot::Sender<Result<Vec<String>>>,
    },
    Send {
        queued_at: Instant,
        provider: Provider,
        prompt: String,
        model: String,
        has_history: bool,
        thread_url: Option<String>,
        timeout: Duration,
        completion_idle: Duration,
        provider_guard: ProviderGuard,
        chunks: mpsc::Sender<Result<ProviderChunk>>,
        thread_observation: oneshot::Sender<crate::chat_backend::RemoteThreadObservation>,
        correlation: Option<crate::chat_backend::AttemptCorrelation>,
        worker_receipts: mpsc::Sender<crate::chat_backend::WorkerReceipt>,
        browser_setup: oneshot::Sender<crate::chat_backend::BrowserSetupTiming>,
    },
    /// Open or close the provider's page as its lease comes or goes (#2319).
    SetPage {
        provider: Provider,
        open: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    CurrentUrl {
        provider: Provider,
        reply: oneshot::Sender<Result<String>>,
    },
    VerifySession {
        provider: Provider,
        reply: oneshot::Sender<Result<bool>>,
    },
    VerifyFirstPartyAccount {
        provider: Provider,
        reply: oneshot::Sender<Result<FirstPartyAccountObservation>>,
    },
    TestAdapter {
        provider: Provider,
        reply: oneshot::Sender<Result<TestAdapterReport>>,
    },
    RefreshSession {
        provider: Provider,
        publish_ready: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    UnlinkSession {
        provider: Provider,
        reply: oneshot::Sender<Result<bool>>,
    },
    // Login delegate UI (see src/login.rs): dedicated pages on the
    // browser thread, separate from the warm provider pages. Login
    // pages are plain Rc<Page> (no &mut needed after creation — all
    // relay actions use &Page methods; Navigate recreates the page).
    LoginStart {
        provider: Provider,
        reply: oneshot::Sender<Result<String>>,
    },
    LoginCancel {
        provider: Provider,
        reply: oneshot::Sender<Result<()>>,
    },
    LoginComplete {
        provider: Provider,
        reply: oneshot::Sender<Result<LoginCompleted>>,
    },
    LoginStatusAll {
        reply: oneshot::Sender<Vec<LoginActiveInfo>>,
    },
    LoginView {
        provider: Provider,
        reply: oneshot::Sender<Result<LoginView>>,
    },
    LoginAct {
        provider: Provider,
        action: LoginAction,
        reply: oneshot::Sender<Result<String>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// One provider's live login-page info for the /login status endpoint.
#[derive(Debug, Clone)]
pub struct LoginActiveInfo {
    pub provider: String,
    pub url: String,
    pub title: String,
    pub logged_in: Option<bool>,
    pub input_found: bool,
    pub state: String,
}

/// Outcome of POST /login/api/:provider/complete.
#[derive(Debug, Clone)]
pub struct LoginCompleted {
    pub session_path: String,
    pub warm_swapped: bool,
    pub warning: Option<String>,
}

/// Every failure of --test-adapter has a fixed public code. Never expose
/// Obscura, vault, DOM, network or caller stage Error::Display in JSON.
#[derive(Clone, Copy)]
enum TestAdapterErrorPhase {
    OpenPage,
    SessionFileLoad,
    InputSelector,
    InputType,
    Send,
}

impl TestAdapterErrorPhase {
    fn code(self) -> &'static str {
        match self {
            Self::OpenPage => "open_page_failed",
            Self::SessionFileLoad => "session_file_load_failed",
            Self::InputSelector => "input_selector_unavailable",
            Self::InputType => "input_type_failed",
            Self::Send => "send_submission_failed",
        }
    }
}

/// Deliberately ignore the upstream error object; only this static enum's
/// category reaches the response. Retain a parameter so the entire path is
/// executable with injected secrets in a regression test.
fn record_test_adapter_error(
    report: &mut TestAdapterReport,
    phase: TestAdapterErrorPhase,
    _source_error: &anyhow::Error,
) {
    report.errors.push(phase.code().to_owned());
}

/// Never emit the upstream error *or* untrusted caller-supplied stage.
/// Obscura/vault errors can carry URLs, bearer credentials and storage paths.
/// The report crosses the gateway operator API boundary as serialized JSON.
fn test_adapter_restore_failure_category(stage: &str) -> &'static str {
    match stage {
        "session restore failed" => "session_restore_failed",
        _ => "test_adapter_operation_failed",
    }
}

/// Record a TestAdapter restore failure and stop probing without exposing
/// arbitrary browser, network, vault or account error material.
fn record_test_adapter_restore_result(
    report: &mut TestAdapterReport,
    stage: &str,
    result: Result<()>,
) -> bool {
    match result {
        Ok(()) => true,
        Err(_) => {
            report
                .errors
                .push(test_adapter_restore_failure_category(stage).to_owned());
            false
        }
    }
}

/// Live-send test-adapter outcome, phase by phase (Go RunAdapterTest
/// shape, adapted to the restored tree: probe uses the full Rust v1
/// selector arrays, and the live send uses the restored send path).
#[derive(Default, Debug, serde::Serialize)]
pub struct TestAdapterReport {
    pub session_ok: bool,
    pub probe: Vec<(String, Option<String>)>,
    pub input_found: bool,
    pub send_clicked: bool,
    pub response_token: bool,
    /// Diagnostic flags only; never echo typed text or arbitrary page labels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typed_prompt_retained: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub send_controls: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub input_controls: Vec<String>,
    /// Only fixed origin-status categories; never serialize page URL paths.
    /// The legacy-named cookie count is current *provider-scoped* jar
    /// presence after attempted replay, not proof of restored credentials,
    /// account login or Chrome/Obscura snapshot parity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_cookie_count: Option<usize>,
    pub errors: Vec<String>,
}

pub struct ObscuraPermit {
    _permit: OwnedSemaphorePermit,
    /// Dropped with the permit: another gateway version may take over then.
    _provider_use: ProviderUse,
    pub queue_ms: u128,
}

impl ObscuraPool {
    /// Test-only admission/semaphore handle. Real Axum handler tests inject a
    /// scripted ChatBackend; no browser thread, provider cookies or owner
    /// session storage are created. Browser commands fail closed immediately.
    #[cfg(test)]
    pub(crate) fn for_scripted_backend_tests(cfg: Arc<AppConfig>) -> Arc<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(1);
        drop(cmd_rx);
        let semaphores = DashMap::new();
        for provider in cfg.providers.iter().filter(|provider| provider.enabled) {
            semaphores.insert(provider.name.clone(), Arc::new(Semaphore::new(1)));
        }
        Arc::new(Self {
            shards: vec![WorkerShard {
                label: SHARED_SHARD.to_owned(),
                providers: Vec::new(),
                cmd_tx: Arc::new(tokio::sync::RwLock::new(cmd_tx)),
                ready: tokio::sync::Mutex::new(None),
                worker_ready: Arc::new(AtomicBool::new(false)),
                worker_generation: Arc::new(AtomicU64::new(0)),
            }],
            semaphores,
            cfg,
            shutting_down: Arc::new(AtomicBool::new(false)),
            provider_guard: ProviderGuard::default(),
            provider_sessions: ProviderSessionRegistry::default(),
            metrics: MetricsRegistry::default(),
            leases: ProviderLeases::default(),
        })
    }

    /// As [`Self::for_scripted_backend_tests`], sharing providers with other
    /// gateways on the same directory.
    #[cfg(test)]
    pub(crate) fn for_scripted_backend_tests_with_leases(
        cfg: Arc<AppConfig>,
        dir: &std::path::Path,
    ) -> Arc<Self> {
        let mut pool = Arc::into_inner(Self::for_scripted_backend_tests(cfg)).expect("sole owner");
        pool.leases = ProviderLeases::open(dir);
        pool.provider_sessions = pool.provider_sessions.with_leases(pool.leases.clone());
        Arc::new(pool)
    }

    /// Spawn the browser thread (browser build + page warm-up happen
    /// there; call warm_all() to await readiness).
    /// `state_dir` is the gateway's data directory, if it has one: provider
    /// leases, account limits and challenge pauses live there.
    pub async fn new(
        cfg: Arc<AppConfig>,
        metrics: MetricsRegistry,
        state_dir: Option<&std::path::Path>,
    ) -> Result<Arc<Self>> {
        Self::new_in(cfg, metrics, Arc::new(browser_thread), state_dir).await
    }

    #[cfg(test)]
    async fn new_with_worker_spawner(
        cfg: Arc<AppConfig>,
        metrics: MetricsRegistry,
        worker_spawner: BrowserWorkerSpawner,
    ) -> Result<Arc<Self>> {
        Self::new_in(cfg, metrics, worker_spawner, None).await
    }

    async fn new_in(
        cfg: Arc<AppConfig>,
        metrics: MetricsRegistry,
        worker_spawner: BrowserWorkerSpawner,
        state_dir: Option<&std::path::Path>,
    ) -> Result<Arc<Self>> {
        let semaphores = DashMap::new();
        for p in &cfg.providers {
            if p.enabled {
                let effective_pool_size = effective_session_pool_size(p.session_pool_size);
                if p.session_pool_size > effective_pool_size {
                    tracing::warn!(
                        provider = %p.name,
                        configured_pool_size = p.session_pool_size,
                        effective_pool_size,
                        "session_pool_size capped at one until per-conversation pages are supported"
                    );
                }
                semaphores.insert(
                    p.name.clone(),
                    Arc::new(Semaphore::new(effective_pool_size)),
                );
            }
        }
        let shutting_down = Arc::new(AtomicBool::new(false));
        let leases = state_dir.map_or_else(ProviderLeases::default, |dir| {
            ProviderLeases::open(&dir.join("provider-leases"))
        });
        let provider_sessions = ProviderSessionRegistry::default().with_leases(leases.clone());
        let provider_guard = ProviderGuard::default();
        if let Some(dir) = state_dir {
            // Challenge pauses outlive restarts (#2223).
            provider_guard.attach_pause_file(dir.join("provider-challenge-pauses.json"));
        }
        // Take every free provider before the workers warm their pages. The
        // ones another version still uses are opened when it lets go.
        let limits = AccountLimits::new(provider_guard.clone(), provider_sessions.clone());
        for provider in cfg.providers.iter().filter(|provider| provider.enabled) {
            if leases.hold_if_free(&provider.name, &limits) {
                leases.page_opened(&provider.name);
            }
        }
        let session_writes = SessionWriteTracker::default();
        let mut shards = Vec::new();
        for (label, shard_cfg, providers) in shard_plan(&cfg) {
            let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(64);
            let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
            let cmd_tx = Arc::new(tokio::sync::RwLock::new(cmd_tx));
            let worker_ready = Arc::new(AtomicBool::new(false));
            let worker_generation = Arc::new(AtomicU64::new(0));
            let worker_handle = worker_spawner(
                shard_cfg.clone(),
                cmd_rx,
                ready_tx,
                worker_ready.clone(),
                provider_sessions.clone(),
                metrics.clone(),
                session_writes.clone(),
            );
            spawn_shard_supervisor(
                label.clone(),
                shard_cfg,
                worker_spawner.clone(),
                worker_handle,
                cmd_tx.clone(),
                worker_ready.clone(),
                worker_generation.clone(),
                shutting_down.clone(),
                provider_sessions.clone(),
                metrics.clone(),
                session_writes.clone(),
            );
            shards.push(WorkerShard {
                label,
                providers,
                cmd_tx,
                ready: tokio::sync::Mutex::new(Some(ready_rx)),
                worker_ready,
                worker_generation,
            });
        }
        Ok(Arc::new(Self {
            shards,
            semaphores,
            cfg,
            shutting_down,
            provider_guard,
            provider_sessions,
            metrics,
            leases,
        }))
    }

    pub(crate) fn limits(&self) -> AccountLimits {
        AccountLimits::new(self.provider_guard.clone(), self.provider_sessions.clone())
    }

    /// Which providers this process may use now.
    pub(crate) fn leases(&self) -> &ProviderLeases {
        &self.leases
    }

    /// Hand idle providers to another gateway version that asks for them.
    pub(crate) fn start_lease_keeper(self: &Arc<Self>) {
        tokio::spawn(self.leases.clone().keep(
            self.limits(),
            crate::provider_lease::warm_providers(&self.cfg),
            self.clone(),
        ));
    }

    /// Wait until this process may use the provider; `ProviderBusyError` when
    /// another gateway version still does at the end of the queue timeout.
    async fn join(&self, provider: &str, purpose: Purpose<'_>) -> Result<ProviderUse> {
        // The name becomes a file name, and some callers take it from a URL.
        if Provider::from_name(provider).is_none() {
            anyhow::bail!("unknown provider");
        }
        let timeout = self.queue_timeout(provider);
        self.leases
            .join(provider, timeout, purpose, &self.limits())
            .await
    }

    /// For a chat request, before it is counted against the account's limits.
    pub(crate) async fn join_for_chat(&self, provider: &str, place: &Place) -> Result<ProviderUse> {
        self.join(provider, Purpose::Chat(place)).await
    }

    /// For session and operator changes. Uses can nest.
    pub(crate) async fn join_for_change(&self, provider: &str) -> Result<ProviderUse> {
        self.join(provider, Purpose::Change).await
    }

    /// Persist the account's limits now: a request was just counted.
    pub(crate) fn save_limits(&self, provider: &str) {
        self.leases.save(provider, &self.limits());
    }

    fn queue_timeout(&self, provider: &str) -> Duration {
        Duration::from_secs(
            self.cfg
                .provider(provider)
                .map(|p| p.queue_timeout_seconds)
                .unwrap_or(30),
        )
    }

    async fn set_page(&self, name: &str, open: bool) -> Result<()> {
        let provider =
            Provider::from_name(name).ok_or_else(|| anyhow::anyhow!("unknown provider {name}"))?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::SetPage {
                provider,
                open,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await.map_err(|_| browser_worker_unavailable())?
    }

    /// The shard that owns `provider`; the shared shard for any provider
    /// without a dedicated thread (including disabled or unknown ones).
    fn shard_for(&self, provider: Provider) -> &WorkerShard {
        let name = provider.name();
        self.shards
            .iter()
            .find(|shard| shard.providers.iter().any(|owned| owned == name))
            .unwrap_or(&self.shards[0])
    }

    async fn command_tx(&self, provider: Provider) -> mpsc::Sender<Command> {
        self.shard_for(provider).cmd_tx.read().await.clone()
    }

    /// Clone the per-gateway provider pacing and challenge guard.
    pub fn provider_guard(&self) -> ProviderGuard {
        self.provider_guard.clone()
    }

    /// Clone the per-gateway provider session lifecycle registry.
    pub fn provider_sessions(&self) -> ProviderSessionRegistry {
        self.provider_sessions.clone()
    }

    pub fn metrics(&self) -> MetricsRegistry {
        self.metrics.clone()
    }

    /// Whether the dedicated browser thread still owns its command receiver.
    ///
    /// A closed command channel means the worker exited or panicked; it does not imply automatic recovery. Readiness
    /// must fail closed in that state instead of advertising the configured
    /// providers as usable.
    pub fn worker_alive(&self) -> bool {
        self.shards
            .iter()
            .all(|shard| shard.worker_ready.load(Ordering::Acquire))
    }

    /// Liveness of the browser thread that owns `provider` (#1917).
    pub fn provider_worker_alive(&self, provider: &str) -> bool {
        Provider::from_name(provider).is_some_and(|provider| {
            self.shard_for(provider)
                .worker_ready
                .load(Ordering::Acquire)
        })
    }

    /// Restart generation of the browser thread that owns `provider`; a
    /// restart of any other shard leaves it unchanged.
    pub fn provider_worker_generation(&self, provider: &str) -> u64 {
        Provider::from_name(provider).map_or(0, |provider| {
            self.shard_for(provider)
                .worker_generation
                .load(Ordering::Acquire)
        })
    }

    /// Monotonic count of successful worker generations after the initial worker.
    /// The value changes only after a replacement worker has completed warm-up.
    pub fn worker_generation(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.worker_generation.load(Ordering::Acquire))
            .sum()
    }

    /// Await browser build + per-provider warm-up (v2 ordering: session
    /// cookies restored into the browser store BEFORE the first goto,
    /// localStorage after goto, then a reload-equivalent second goto).
    pub async fn warm_all(&self) -> Result<()> {
        for shard in &self.shards {
            let mut slot = shard.ready.lock().await;
            if let Some(rx) = slot.take() {
                rx.await.map_err(|_| {
                    anyhow::anyhow!("browser thread {} died during warm-up", shard.label)
                })??;
                shard.worker_ready.store(true, Ordering::Release);
            }
        }
        Ok(())
    }

    /// Bound concurrent sends per provider (v1 pool semantics).
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn acquire(&self, provider: &str) -> Result<ObscuraPermit> {
        let provider_use = {
            let place = self.leases.place(Instant::now());
            self.join_for_chat(provider, &place).await?
        };
        self.acquire_joined(provider, provider_use).await
    }

    /// As [`Self::acquire`], for a caller that already joined the provider.
    pub(crate) async fn acquire_joined(
        &self,
        provider: &str,
        provider_use: ProviderUse,
    ) -> Result<ObscuraPermit> {
        let start = std::time::Instant::now();
        let sem = self
            .semaphores
            .get(provider)
            .map(|v| v.clone())
            .unwrap_or_else(|| Arc::new(Semaphore::new(2)));
        let permit = tokio::time::timeout(self.queue_timeout(provider), sem.acquire_owned())
            .await
            .map_err(|_| anyhow::Error::new(ProviderBusyError))??;
        Ok(ObscuraPermit {
            _permit: permit,
            _provider_use: provider_use,
            queue_ms: start.elapsed().as_millis(),
        })
    }

    /// Discover a provider's models on a fresh page (no message sent).
    pub async fn discover(&self, name: &str) -> Result<Vec<String>> {
        if let Some(config) = self.cfg.provider(name).filter(|p| p.uses_oauth()) {
            return crate::chatgpt_oauth::catalog(config.clone())
                .await
                .map_err(Into::into);
        }
        let _use = self.join_for_change(name).await?;
        let provider =
            Provider::from_name(name).ok_or_else(|| anyhow::anyhow!("unknown provider {name}"))?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::Discover {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped discover"))?
    }

    /// Send a prompt on the provider's warmed page; response chunks
    /// stream back over the returned channel receiver. `model` is the
    /// requested model (for UI selection on new conversations only)
    /// and `has_history` marks a returning conversation (selection
    /// skipped — the model is already fixed by the prior turns).
    #[allow(dead_code)] // Compatibility for callers that do not consume thread evidence.
    pub async fn send_stream(
        &self,
        name: &str,
        prompt: String,
        model: String,
        has_history: bool,
        thread_url: Option<String>,
    ) -> Result<mpsc::Receiver<Result<ProviderChunk>>> {
        self.send_stream_correlated(name, prompt, model, has_history, thread_url, None)
            .await
            .map(|(events, _, _, _)| events)
    }

    pub(crate) async fn send_stream_correlated(
        &self,
        name: &str,
        prompt: String,
        model: String,
        has_history: bool,
        thread_url: Option<String>,
        correlation: Option<crate::chat_backend::AttemptCorrelation>,
    ) -> Result<(
        mpsc::Receiver<Result<ProviderChunk>>,
        oneshot::Receiver<crate::chat_backend::RemoteThreadObservation>,
        mpsc::Receiver<crate::chat_backend::WorkerReceipt>,
        oneshot::Receiver<crate::chat_backend::BrowserSetupTiming>,
    )> {
        let provider =
            Provider::from_name(name).ok_or_else(|| anyhow::anyhow!("unknown provider {name}"))?;
        let timeout = Duration::from_secs(
            self.cfg
                .provider(name)
                .map(|p| p.timeout_seconds)
                .unwrap_or(120),
        );
        let completion_idle = Duration::from_millis(
            self.cfg
                .provider(name)
                .map(|p| p.completion_idle_ms)
                .unwrap_or(15_000),
        );
        let (tx, rx) = mpsc::channel(32);
        let (observation_tx, observation_rx) = oneshot::channel();
        let (receipt_tx, receipt_rx) = mpsc::channel(2);
        let (setup_tx, setup_rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::Send {
                queued_at: Instant::now(),
                provider,
                prompt,
                model,
                has_history,
                thread_url,
                timeout,
                completion_idle,
                provider_guard: self.provider_guard.clone(),
                chunks: tx,
                thread_observation: observation_tx,
                correlation,
                worker_receipts: receipt_tx,
                browser_setup: setup_tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        Ok((rx, observation_rx, receipt_rx, setup_rx))
    }

    /// Diagnostic only: never use a separate active-page read as send evidence.
    #[allow(dead_code)]
    pub async fn current_url(&self, name: &str) -> Result<String> {
        let provider =
            Provider::from_name(name).ok_or_else(|| anyhow::anyhow!("unknown provider {name}"))?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::CurrentUrl {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped current URL reply"))?
    }

    /// Legacy read-only URL/composer readiness probe on the warmed page,
    /// NOT first-party account authentication. Use the separate source-backed
    /// verify_first_party_account command when account proof is required.
    pub async fn verify_session(&self, name: &str) -> Result<bool> {
        // Another version owns the page; this one has nothing to verify.
        if !self.leases.holds(name) {
            return Ok(false);
        }
        let provider =
            Provider::from_name(name).ok_or_else(|| anyhow::anyhow!("unknown provider {name}"))?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::VerifySession {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await.map_err(|_| browser_worker_unavailable())?
    }

    /// Operator-triggered first-party verification of the *existing* warm
    /// Obscura page. This never refreshes a snapshot, navigates, sends chat,
    /// or changes the owner vault. Unverified/unavailable stays Unknown and
    /// only source-supported ChatGPT can produce Verified/Unauthenticated.
    /// Pairing, context generation and source/image proof are separate #1328.
    #[allow(dead_code)] // Paired relay/extension action is a later gated child.
    pub(crate) async fn verify_first_party_account(
        &self,
        name: &str,
    ) -> Result<FirstPartyAccountObservation> {
        let _use = self.join_for_change(name).await?;
        let provider =
            Provider::from_name(name).ok_or_else(|| anyhow::anyhow!("unknown provider"))?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::VerifyFirstPartyAccount {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await.map_err(|_| browser_worker_unavailable())?
    }

    /// Live-send test-adapter run for one provider (Go RunAdapterTest
    /// phases, restored-tree form): session check → selector probe →
    /// dummy prompt send → up to 45s response-token wait.
    pub async fn test_adapter(&self, name: &str) -> Result<TestAdapterReport> {
        let _use = self.join_for_change(name).await?;
        let provider =
            Provider::from_name(name).ok_or_else(|| anyhow::anyhow!("unknown provider {name}"))?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::TestAdapter {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped test-adapter"))?
    }

    pub async fn refresh_session(&self, name: &str) -> Result<()> {
        self.refresh_session_inner(name, false).await
    }

    /// Embedded login requests readiness publication by the actual refresh
    /// worker, not by a later HTTP/WebSocket continuation.
    pub(crate) async fn refresh_session_for_login(&self, name: &str) -> Result<()> {
        self.refresh_session_inner(name, true).await
    }

    async fn refresh_session_inner(&self, name: &str, publish_ready: bool) -> Result<()> {
        let provider = self.login_provider(name)?;
        let _use = self.join_for_change(name).await?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::RefreshSession {
                provider,
                publish_ready,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped session refresh"))?
    }

    /// Clear provider cookies and page storage before deleting its saved session.
    pub async fn unlink_session(&self, name: &str) -> Result<bool> {
        let _use = self.join_for_change(name).await?;
        let provider =
            Provider::from_name(name).ok_or_else(|| anyhow::anyhow!("unknown provider {name}"))?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::UnlinkSession {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped session unlink"))?
    }

    fn login_provider(&self, name: &str) -> Result<Provider> {
        let provider =
            Provider::from_name(name).ok_or_else(|| anyhow::anyhow!("unknown provider {name}"))?;
        match self.cfg.provider(name) {
            Some(p) if p.enabled => Ok(provider),
            _ => Err(anyhow::anyhow!("provider {name} not enabled")),
        }
    }

    /// Login UI: open a dedicated login page for a provider (fresh page,
    /// navigated to the provider URL; any previous login page for the
    /// provider is dropped). Returns the page's URL.
    pub async fn login_start(&self, name: &str) -> Result<String> {
        let provider = self.login_provider(name)?;
        let _use = self.join_for_change(name).await?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::LoginStart {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped login start"))?
    }

    /// Login UI: drop the provider's login page (idempotent).
    pub async fn login_cancel(&self, name: &str) -> Result<()> {
        let provider = self.login_provider(name)?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::LoginCancel {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped login cancel"))?
    }

    /// Login UI: capture the login page's session to
    /// sessions/<provider>.json (existing format) and swap the login
    /// page in as the provider's warm page so the next send boots with
    /// the new session immediately.
    pub async fn login_complete(&self, name: &str) -> Result<LoginCompleted> {
        let provider = self.login_provider(name)?;
        let _use = self.join_for_change(name).await?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::LoginComplete {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped login complete"))?
    }

    /// Login UI: live info for all providers with an active login page.
    pub async fn login_status_all(&self) -> Result<Vec<LoginActiveInfo>> {
        let mut all = Vec::new();
        for shard in &self.shards {
            let (tx, rx) = oneshot::channel();
            shard
                .cmd_tx
                .read()
                .await
                .send(Command::LoginStatusAll { reply: tx })
                .await
                .map_err(|_| browser_worker_unavailable())?;
            all.extend(
                rx.await
                    .map_err(|_| anyhow::anyhow!("browser thread dropped login status"))?,
            );
        }
        Ok(all)
    }

    /// Login UI: full live view of one provider's login page.
    pub async fn login_view(&self, name: &str) -> Result<LoginView> {
        let provider = self.login_provider(name)?;
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::LoginView {
                provider,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped login view"))?
    }

    /// Login UI: perform one relay action on a provider's login page.
    /// The action's text (if any) is never logged — see login.rs.
    pub async fn login_act(&self, name: &str, action: LoginAction) -> Result<String> {
        action.validate()?;
        let provider = self.login_provider(name)?;
        if let LoginAction::Navigate { url } = &action {
            login::validate_navigation_url_for_provider(name, url)?;
        }
        let (tx, rx) = oneshot::channel();
        self.command_tx(provider)
            .await
            .send(Command::LoginAct {
                provider,
                action,
                reply: tx,
            })
            .await
            .map_err(|_| browser_worker_unavailable())?;
        rx.await
            .map_err(|_| anyhow::anyhow!("browser thread dropped login act"))?
    }

    /// Stop the browser worker after HTTP requests have drained.
    pub async fn shutdown(&self) -> Result<()> {
        self.shutting_down.store(true, Ordering::Release);
        for shard in &self.shards {
            shard.worker_ready.store(false, Ordering::Release);
        }
        // Ask every shard before failing, so one gone thread cannot leave
        // the others running.
        let mut first_error = None;
        for shard in &self.shards {
            let (tx, rx) = oneshot::channel();
            let sent = shard
                .cmd_tx
                .read()
                .await
                .send(Command::Shutdown { reply: tx })
                .await;
            let result = match sent {
                Err(_) => Err(anyhow::anyhow!("browser thread gone during shutdown")),
                Ok(()) => rx
                    .await
                    .map_err(|_| anyhow::anyhow!("browser thread dropped shutdown reply")),
            };
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        // The pages are gone, so a waiting version may take the providers.
        self.leases.release_all(&self.limits());
        first_error.map_or(Ok(()), Err)
    }
}

#[async_trait::async_trait]
impl ProviderPages for ObscuraPool {
    async fn close_page(&self, provider: &str) -> Result<()> {
        match self.set_page(provider, false).await {
            // The browser thread is gone, and its pages with it.
            Err(error) if error.is::<BrowserWorkerUnavailableError>() => Ok(()),
            result => result,
        }
    }

    async fn open_page(&self, provider: &str) -> Result<()> {
        self.set_page(provider, true).await
    }

    fn stopping(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }
}

/// Recreate a shard's thread-affine engine after a crash; never move Page
/// values between threads. The worker performs the same browser build and
/// warm-up sequence before it is advertised as ready again.
#[allow(clippy::too_many_arguments)]
fn spawn_shard_supervisor(
    shard: String,
    cfg: Arc<AppConfig>,
    worker_spawner: BrowserWorkerSpawner,
    worker_handle: std::thread::JoinHandle<()>,
    cmd_tx: Arc<tokio::sync::RwLock<mpsc::Sender<Command>>>,
    worker_ready: Arc<AtomicBool>,
    worker_generation: Arc<AtomicU64>,
    shutting_down: Arc<AtomicBool>,
    provider_sessions: ProviderSessionRegistry,
    metrics: MetricsRegistry,
    session_writes: SessionWriteTracker,
) {
    let mut worker_handle = Some(worker_handle);
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if shutting_down.load(Ordering::Acquire) {
                join_worker_on_shutdown(worker_handle.take()).await;
                return;
            }
            if !cmd_tx.read().await.is_closed() {
                continue;
            }
            worker_ready.store(false, Ordering::Release);
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = wait_for_worker_shutdown(&shutting_down) => {
                    join_worker_on_shutdown(worker_handle.take()).await;
                    return;
                }
            }
            if shutting_down.load(Ordering::Acquire) {
                join_worker_on_shutdown(worker_handle.take()).await;
                return;
            }
            if !cmd_tx.read().await.is_closed() {
                continue;
            }
            // The receiver closes as the worker exits. Retain and join the
            // thread handle before creating a replacement so a slow or
            // stuck worker cannot be silently orphaned on every retry.
            if !join_finished_worker(&mut worker_handle) {
                continue;
            }
            let (next_tx, next_rx) = mpsc::channel::<Command>(64);
            *cmd_tx.write().await = next_tx;
            let (next_ready_tx, next_ready_rx) = oneshot::channel::<Result<()>>();
            worker_handle = Some(worker_spawner(
                cfg.clone(),
                next_rx,
                next_ready_tx,
                worker_ready.clone(),
                provider_sessions.clone(),
                metrics.clone(),
                session_writes.clone(),
            ));
            match tokio::time::timeout(Duration::from_secs(90), next_ready_rx).await {
                Ok(Ok(Ok(()))) => {
                    worker_ready.store(true, Ordering::Release);
                    worker_generation.fetch_add(1, Ordering::AcqRel);
                    metrics.record_browser_worker_restart();
                    tracing::info!(shard = %shard, "browser worker restarted and warmed successfully");
                    backoff = Duration::from_secs(1);
                }
                Ok(Ok(Err(error))) => {
                    tracing::warn!(
                        shard = %shard,
                        failure_category = browser_worker_restart_failure_category(&error),
                        "browser worker restart failed during warm-up"
                    );
                    // Force the next supervisor pass to retry. The failed
                    // worker may still own its receiver, so merely dropping
                    // this sender would not make the channel appear closed.
                    *cmd_tx.write().await = closed_command_channel();
                    worker_ready.store(false, Ordering::Release);
                    backoff = next_browser_worker_restart_backoff(backoff);
                }
                Ok(Err(_)) => {
                    tracing::warn!(shard = %shard, "browser worker exited before restart warm-up completed");
                    *cmd_tx.write().await = closed_command_channel();
                    worker_ready.store(false, Ordering::Release);
                    backoff = next_browser_worker_restart_backoff(backoff);
                }
                Err(_) => {
                    tracing::warn!(shard = %shard, "browser worker restart warm-up timed out");
                    // Close the timed-out worker's channel so the next
                    // supervisor pass can retry instead of remaining stuck.
                    *cmd_tx.write().await = closed_command_channel();
                    worker_ready.store(false, Ordering::Release);
                    backoff = next_browser_worker_restart_backoff(backoff);
                }
            }
        }
    });
}

struct WorkerReadyGuard(Arc<AtomicBool>);

impl Drop for WorkerReadyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod worker_shard_tests {
    use super::*;

    fn config(yaml: &str) -> AppConfig {
        serde_yaml::from_str(yaml).expect("test config should parse")
    }

    fn enabled(cfg: &AppConfig) -> Vec<String> {
        cfg.providers
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.name.clone())
            .collect()
    }

    #[test]
    fn active_providers_get_their_own_thread_by_default_and_others_share_one() {
        let cfg = config(
            "providers:\n  - name: chatgpt\n  - name: metaai\n  - name: gemini\n  - name: lumo\n  - name: grok\n    enabled: false\n  - name: manus\n",
        );
        let plan = shard_plan(&cfg);
        assert_eq!(plan.len(), 5);
        let (label, shared_cfg, owned) = &plan[0];
        assert_eq!(label, SHARED_SHARD);
        assert_eq!(owned, &vec!["manus".to_owned()]);
        assert_eq!(enabled(shared_cfg), vec!["manus".to_owned()]);
        assert_eq!(shard_label(shared_cfg), SHARED_SHARD);
        let labels: Vec<_> = plan
            .iter()
            .skip(1)
            .map(|(label, _, _)| label.as_str())
            .collect();
        assert_eq!(labels, vec!["chatgpt", "metaai", "gemini", "lumo"]);
        let (label, chatgpt_cfg, owned) = &plan[1];
        assert_eq!(label, "chatgpt");
        assert_eq!(owned, &vec!["chatgpt".to_owned()]);
        assert_eq!(enabled(chatgpt_cfg), vec!["chatgpt".to_owned()]);
        assert_eq!(shard_label(chatgpt_cfg), "chatgpt");
    }

    #[test]
    fn disabled_unknown_or_empty_dedicated_entries_keep_a_single_shared_thread() {
        for yaml in [
            "obscura:\n  dedicated_provider_threads: []\nproviders:\n  - name: chatgpt\n  - name: metaai\n",
            "obscura:\n  dedicated_provider_threads: [nope]\nproviders:\n  - name: chatgpt\n",
            "obscura:\n  dedicated_provider_threads: [chatgpt]\nproviders:\n  - name: chatgpt\n    enabled: false\n  - name: metaai\n",
        ] {
            let plan = shard_plan(&config(yaml));
            assert_eq!(plan.len(), 1, "{yaml}");
            assert_eq!(plan[0].0, SHARED_SHARD);
        }
    }

    /// Each injected worker answers Discover with the providers its own
    /// restricted config enables, so the reply shows which thread served it.
    fn echo_shard_spawner() -> BrowserWorkerSpawner {
        Arc::new(
            move |cfg: Arc<AppConfig>,
                  mut commands,
                  ready,
                  worker_ready,
                  _provider_sessions,
                  _metrics,
                  _session_writes| {
                std::thread::spawn(move || {
                    let _ready_guard = WorkerReadyGuard(worker_ready);
                    let _ = ready.send(Ok(()));
                    let owned = enabled(&cfg);
                    while let Some(command) = commands.blocking_recv() {
                        match command {
                            Command::Discover { reply, .. } => {
                                let _ = reply.send(Ok(owned.clone()));
                            }
                            Command::LoginStatusAll { reply } => {
                                let _ = reply.send(Vec::new());
                            }
                            Command::Shutdown { reply } => {
                                let _ = reply.send(());
                                break;
                            }
                            _ => {}
                        }
                    }
                })
            },
        )
    }

    #[tokio::test]
    async fn commands_reach_the_thread_that_owns_the_provider() {
        let cfg = config("providers:\n  - name: chatgpt\n  - name: metaai\n");
        let pool = ObscuraPool::new_with_worker_spawner(
            Arc::new(cfg),
            Default::default(),
            echo_shard_spawner(),
        )
        .await
        .unwrap();
        pool.warm_all().await.unwrap();
        assert!(pool.worker_alive());
        assert_eq!(pool.discover("chatgpt").await.unwrap(), vec!["chatgpt"]);
        assert_eq!(pool.discover("metaai").await.unwrap(), vec!["metaai"]);
        // Providers without a dedicated thread (here disabled) go to shared.
        assert_eq!(pool.discover("grok").await.unwrap(), Vec::<String>::new());
        assert!(pool.login_status_all().await.unwrap().is_empty());
        pool.shutdown().await.unwrap();
        assert!(!pool.worker_alive());
    }
}
