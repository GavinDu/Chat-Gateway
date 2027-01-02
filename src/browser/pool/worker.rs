//! Thread-affine Obscura browser worker runtime and command loop.
//!
//! The worker stays on its dedicated current-thread runtime because the
//! embedded V8-backed Page values are not Send. HTTP-side ownership and
//! command delivery remain in the parent pool module.
use super::*;

/// This record is local execution evidence, not remote cancellation proof.
/// The provider is a typed enum, and both correlation IDs are canonical UUIDs.
#[derive(Clone, Copy)]
struct WorkerAttemptTrace {
    worker_id: uuid::Uuid,
    worker_started: Instant,
    command_received: Instant,
    provider: Provider,
    correlation: Option<crate::chat_backend::AttemptCorrelation>,
}

impl WorkerAttemptTrace {
    fn execution_epoch(
        self,
        registry: &ProviderSessionRegistry,
        interactive_login_pending: bool,
    ) -> Option<crate::provider_state::ExecutionEpoch> {
        if interactive_login_pending {
            return None;
        }
        registry.execution_epoch(self.provider.name())
    }

    fn emit_receipt(
        self,
        chunks: &mpsc::Sender<Result<ProviderChunk>>,
        receipts: &mpsc::Sender<crate::chat_backend::WorkerReceipt>,
        stage: crate::chat_backend::WorkerReceiptStage,
        execution_epoch: Option<crate::provider_state::ExecutionEpoch>,
    ) {
        if chunks.is_closed() || !matches!(self.provider, Provider::ChatGPT | Provider::MetaAI) {
            return;
        }
        if let Some(correlation) = self.correlation {
            let _ = receipts.try_send(crate::chat_backend::WorkerReceipt {
                correlation,
                worker_id: self.worker_id,
                provider: self.provider.name(),
                stage,
                execution_epoch,
            });
        }
    }

    fn record(self, boundary: &'static str, page_id: Option<uuid::Uuid>) {
        self.record_with_owner(boundary, page_id, None);
    }

    fn record_snapshot_replay(
        self,
        page_id: uuid::Uuid,
        receipt: Option<super::page_cache::SnapshotReplayObservation>,
    ) {
        if let Some(ids) = self.correlation {
            let replay_id = receipt.map(|value| value.id);
            let replay_age_ms = receipt.map(|value| {
                value
                    .observed_at
                    .elapsed()
                    .as_millis()
                    .min(u64::MAX as u128) as u64
            });
            tracing::info!(
                request_id = %ids.request_id,
                attempt_id = %ids.attempt_id,
                worker_id = %self.worker_id,
                provider = self.provider.name(),
                page_id = %page_id,
                replay_id = ?replay_id,
                replay_age_ms = ?replay_age_ms,
                "historical snapshot replay observation; live generation unknown"
            );
        }
    }

    fn record_with_owner(
        self,
        boundary: &'static str,
        page_id: Option<uuid::Uuid>,
        browser_owner_id: Option<uuid::Uuid>,
    ) {
        if let Some(ids) = self.correlation {
            tracing::info!(
                request_id = %ids.request_id,
                attempt_id = %ids.attempt_id,
                worker_id = %self.worker_id,
                page_id = ?page_id,
                browser_owner_id = ?browser_owner_id,
                provider = self.provider.name(),
                boundary,
                worker_uptime_ms = self.worker_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                command_elapsed_ms = self.command_received.elapsed().as_millis().min(u64::MAX as u128) as u64,
                "browser worker attempt observation"
            );
        }
    }
}

/// A terminal response is not by itself proof that a reusable thread was
/// opened. Reject unexpected redirects, ambiguous URLs and replay-only adapters.
fn completed_thread_observation(
    provider: Provider,
    reopened: Option<&str>,
    initial: &str,
    final_url: &str,
) -> Option<crate::chat_backend::RemoteThreadObservation> {
    if !crate::is_reopenable_provider_thread_url(provider.name(), final_url)
        || !pool_policy::provider_thread_url_is_same_origin(final_url, provider.login_url())
        || !pool_policy::provider_thread_navigation_matches(final_url, final_url)
        || !pool_policy::provider_thread_url_is_same_origin(initial, provider.login_url())
    {
        return None;
    }
    let valid_transition = match reopened {
        Some(expected) => {
            pool_policy::provider_thread_navigation_matches(initial, expected)
                && pool_policy::provider_thread_navigation_matches(final_url, expected)
        }
        None => pool_policy::landing_is_not_previous_thread(provider.name(), initial),
    };
    valid_transition.then(|| {
        crate::chat_backend::RemoteThreadObservation::new(
            provider.name().to_owned(),
            final_url.to_owned(),
        )
    })
}

#[cfg(test)]
mod completed_thread_observation_tests {
    use super::*;

    #[test]
    fn completed_observation_requires_fresh_or_exact_reopened_thread() {
        let home = "https://chatgpt.com/";
        let thread = "https://chatgpt.com/c/thread-a";
        assert!(completed_thread_observation(Provider::ChatGPT, None, home, thread).is_some());
        assert!(completed_thread_observation(
            Provider::ChatGPT,
            Some(thread),
            thread,
            "https://chatgpt.com/c/thread-a/?utm_source=test",
        )
        .is_some());
        for (expected, initial, final_url) in [
            (None, thread, thread),
            (Some(thread), thread, "https://chatgpt.com/c/thread-b"),
            (Some(thread), home, thread),
            (
                None,
                home,
                "https://chatgpt.com/c/thread-a?conversation=foreign",
            ),
            (None, home, "https://chatgpt.com/c/"),
            (None, home, "https://evil.example/c/thread-a"),
            (None, "https://evil.example/", thread),
        ] {
            assert!(
                completed_thread_observation(Provider::ChatGPT, expected, initial, final_url)
                    .is_none()
            );
        }
        assert!(completed_thread_observation(
            Provider::MetaAI,
            None,
            "https://www.meta.ai/",
            "https://www.meta.ai/c/thread-a",
        )
        .is_none());
    }
}

/// A diagnostic replay must not overwrite the live cookie jar or owner vault.
/// Keep deferred providers unchanged until their separate owner acceptance
/// cycle; ChatGPT/Meta AI are the only active recovery providers.
fn test_adapter_uses_disposable_browser(provider: Provider) -> bool {
    matches!(provider, Provider::ChatGPT | Provider::MetaAI)
}

fn test_adapter_browser(
    config: &AppConfig,
    live: &Rc<obscura_core::Browser>,
    provider: Provider,
) -> Result<Rc<obscura_core::Browser>> {
    if test_adapter_uses_disposable_browser(provider) {
        Ok(Rc::new(super::browser_factory::build_disposable_browser(
            config,
        )?))
    } else {
        Ok(live.clone())
    }
}

#[cfg(test)]
mod cached_page_health_probe_tests {
    use super::*;

    #[tokio::test]
    async fn health_probe_accepts_a_complete_same_document_and_rejects_blank_pages() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        assert_eq!(probe_cached_page_health(&page, Provider::Gemini), "origin");
        page.goto("data:text/html,<textarea id='composer'></textarea>")
            .await
            .unwrap();
        assert_eq!(probe_cached_page_health(&page, Provider::Gemini), "ok");
        let attrs = crate::chat_backend::BrowserSetupTiming {
            pool_hit: true,
            health_probe: Some("ok"),
            page_reuse_count: 3,
            composer_ready_ms: 4,
            ..crate::chat_backend::BrowserSetupTiming::default()
        }
        .audit_attrs();
        let text = attrs.to_string();
        assert!(!text.contains("prompt"));
        assert!(!text.contains("textarea"));
        assert_eq!(attrs["health_probe"], "ok");
        assert_eq!(attrs["pool_hit"], true);
    }
}

#[cfg(test)]
mod failed_attempt_session_save_tests {
    use super::*;

    #[test]
    fn only_qwen_persists_its_rotated_session_after_a_failed_attempt() {
        assert!(saves_session_after_failed_attempt(Provider::Qwen));
        for provider in [Provider::ChatGPT, Provider::MetaAI, Provider::Gemini] {
            assert!(
                !saves_session_after_failed_attempt(provider),
                "{provider:?}"
            );
        }
    }
}

#[cfg(test)]
mod test_adapter_isolated_browser_tests {
    use super::*;

    #[test]
    fn only_active_chatgpt_metaai_probe_uses_disposable_context_no_vault_save() {
        assert!(test_adapter_uses_disposable_browser(Provider::ChatGPT));
        assert!(test_adapter_uses_disposable_browser(Provider::MetaAI));
        for provider in [
            Provider::Claude,
            Provider::Grok,
            Provider::Qwen,
            Provider::Gemini,
            Provider::Perplexity,
            Provider::Mistral,
            Provider::Manus,
        ] {
            assert!(!test_adapter_uses_disposable_browser(provider));
        }
    }

    #[test]
    fn active_diagnostic_cookie_restore_owner_is_not_live_browser() {
        let cfg: AppConfig =
            serde_yaml::from_str("obscura:\n  stealth: false\nproviders: []\n").unwrap();
        let live = Rc::new(super::browser_factory::build_browser(&cfg).unwrap());
        live.cookies()
            .set("SID=live-synthetic; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        for provider in [Provider::ChatGPT, Provider::MetaAI] {
            let candidate = test_adapter_browser(&cfg, &live, provider).unwrap();
            assert!(candidate.cookies().get_all().is_empty());
            candidate
                .cookies()
                .set(
                    "SID=candidate-synthetic; Secure; Path=/",
                    "https://chatgpt.com/",
                )
                .unwrap();
            assert_eq!(candidate.cookies().get_all().len(), 1);
            assert_eq!(live.cookies().get_all().len(), 1);
            assert_eq!(live.cookies().get_all()[0].value, "live-synthetic");
            drop(candidate);
            assert_eq!(live.cookies().get_all()[0].value, "live-synthetic");
        }
    }
}

/// Only the source-backed ChatGPT first-party session check may assert
/// account readiness. A visible editor or Meta AI anonymous response cannot.
/// Never emit the upstream error or mutate cached session/account status here.
fn first_party_account_result(result: Result<()>) -> FirstPartyAccountVerdict {
    match result {
        Ok(()) => FirstPartyAccountVerdict::Verified,
        Err(error)
            if error
                .downcast_ref::<ProviderSessionExpiredError>()
                .is_some() =>
        {
            FirstPartyAccountVerdict::ExplicitUnauthenticated
        }
        Err(_) => FirstPartyAccountVerdict::Unknown,
    }
}

/// Read-only first-party account check of an imported page before it is
/// promoted or its proof published (#1329). `Ok(true)` is a proof,
/// `Ok(false)` none (Meta AI's viewer flags were absent or inconclusive,
/// which must not block an otherwise valid import), and an explicit
/// signed-out page is a typed session-expired rejection.
async fn verify_imported_account(
    provider: Provider,
    page: &mut obscura_core::Page,
) -> Result<bool> {
    match provider {
        Provider::ChatGPT => {
            providers::chatgpt::verify_credentials(page).await?;
            Ok(true)
        }
        Provider::MetaAI => match providers::metaai::metaai_account_state(page) {
            providers::metaai::MetaAiAccountState::SignedIn => Ok(true),
            providers::metaai::MetaAiAccountState::SignedOut => {
                Err(anyhow::Error::new(super::ProviderSessionExpiredError))
            }
            providers::metaai::MetaAiAccountState::Undetermined => Ok(false),
        },
        _ => Ok(false),
    }
}

async fn verify_existing_first_party_page(
    provider: Provider,
    page: &mut obscura_core::Page,
) -> FirstPartyAccountVerdict {
    match provider {
        Provider::ChatGPT => {
            first_party_account_result(providers::chatgpt::verify_credentials(page).await)
        }
        // #1329: Meta AI's own server-rendered viewer flags, read in page.
        Provider::MetaAI => match providers::metaai::metaai_account_state(page) {
            providers::metaai::MetaAiAccountState::SignedIn => FirstPartyAccountVerdict::Verified,
            providers::metaai::MetaAiAccountState::SignedOut => {
                FirstPartyAccountVerdict::ExplicitUnauthenticated
            }
            providers::metaai::MetaAiAccountState::Undetermined => {
                FirstPartyAccountVerdict::Unknown
            }
        },
        _ => FirstPartyAccountVerdict::Unsupported,
    }
}

#[cfg(test)]
mod first_party_account_probe_tests {
    use super::*;

    #[tokio::test]
    async fn imported_metaai_page_without_viewer_flags_gives_no_proof_and_no_rejection() {
        // Off-origin (or flag-less) pages are undetermined: no proof is
        // published, and the otherwise valid import is not rejected (#1329).
        let mut page = page_with_auth_fixture("{}").await;
        assert!(!verify_imported_account(Provider::MetaAI, &mut page)
            .await
            .unwrap());
        assert!(!verify_imported_account(Provider::Grok, &mut page)
            .await
            .unwrap());
    }

    async fn page_with_auth_fixture(source: &str) -> obscura_core::Page {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(
            "data:text/html,<html data-chat-gateway-test-fixture><body>read only session</body></html>",
        )
        .await
        .unwrap();
        page.evaluate(source);
        page
    }

    #[tokio::test]
    async fn source_backed_warm_page_account_probe_is_distinct_from_composer() {
        let mut valid = page_with_auth_fixture(
            r#"globalThis.fetch = async (url, options) => {
                if (url !== '/api/auth/session' || options.credentials !== 'include') {
                    throw new Error('private invalid route');
                }
                return new Response(JSON.stringify({
                    user:{fixture:true}, accessToken:'synthetic-not-a-real-token',
                    expires:new Date(Date.now()+60000).toISOString()
                }));
            };"#,
        )
        .await;
        assert_eq!(
            verify_existing_first_party_page(Provider::ChatGPT, &mut valid).await,
            FirstPartyAccountVerdict::Verified
        );

        let mut rejected = page_with_auth_fixture(
            "globalThis.fetch = async () => new Response('{}', {status:401});",
        )
        .await;
        assert_eq!(
            verify_existing_first_party_page(Provider::ChatGPT, &mut rejected).await,
            FirstPartyAccountVerdict::ExplicitUnauthenticated
        );

        let mut challenged = page_with_auth_fixture(
            "globalThis.fetch = async () => new Response('{}', {status:403});",
        )
        .await;
        assert_eq!(
            verify_existing_first_party_page(Provider::ChatGPT, &mut challenged).await,
            FirstPartyAccountVerdict::Unknown
        );
        let mut missing = page_with_auth_fixture(
            "globalThis.fetch = async () => new Response(JSON.stringify({user:{fixture:true},accessToken:' ',expires:new Date(Date.now()+60000).toISOString()}));",
        )
        .await;
        assert_eq!(
            verify_existing_first_party_page(Provider::ChatGPT, &mut missing).await,
            FirstPartyAccountVerdict::Unknown
        );
        assert_eq!(FirstPartyAccountVerdict::Verified.as_str(), "verified");
        assert_eq!(
            FirstPartyAccountVerdict::ExplicitUnauthenticated.as_str(),
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn metaai_account_probe_issues_no_fetch_and_never_claims_off_origin() {
        let mut page = page_with_auth_fixture(
            r#"(() => {
                globalThis.calls = 0;
                globalThis.fetch = async () => {
                    globalThis.calls++;
                    throw new Error('private account');
                };
            })()"#,
        )
        .await;
        // A multi-statement page script must execute as an expression in
        // pinned Obscura. Verify the sentinel exists *before* the probe;
        // otherwise a missing counter would not prove the no-fetch contract.
        assert_eq!(page.evaluate("globalThis.calls").as_f64(), Some(0.0));
        // #1329: Meta AI is read from its own document, never fetched; a
        // page that is not https://www.meta.ai can never produce a verdict.
        page.evaluate(r#"self.__next_f = [[1, '"isAuthenticated":true,"isLoggedIn":true']]"#);
        assert_eq!(
            verify_existing_first_party_page(Provider::MetaAI, &mut page).await,
            FirstPartyAccountVerdict::Unknown
        );
        assert_eq!(page.evaluate("globalThis.calls").as_f64(), Some(0.0));
        assert_eq!(FirstPartyAccountVerdict::Unknown.as_str(), "unknown");
        assert_eq!(
            FirstPartyAccountVerdict::Unsupported.as_str(),
            "unsupported"
        );
    }

    #[test]
    fn unknown_account_error_never_includes_raw_upstream_error_in_verdict() {
        let error = anyhow::anyhow!("private account cookie and URL");
        let verdict = first_party_account_result(Err(error));
        assert_eq!(verdict, FirstPartyAccountVerdict::Unknown);
        assert!(!verdict.as_str().contains("private"));
    }
}

/// Session restore/save failures may contain upstream URLs, vault paths, or
/// credential-bearing text. Only stable categories cross the log boundary;
/// the surrounding fixed log message identifies the failing operation.
fn session_worker_failure_category(error: &anyhow::Error) -> &'static str {
    // Only classify typed, source-owned failures. Provider/engine Display may
    // contain account URLs, credential-bearing query strings or vault paths.
    // A generic HTTP 403 is not an authenticated provider account rejection.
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
        .downcast_ref::<super::diagnostics::ProviderSessionExpiredError>()
        .is_some()
    {
        "provider_session_expired"
    } else {
        "session_operation_failed"
    }
}

#[cfg(test)]
mod session_worker_error_redaction_tests {
    use super::*;

    #[test]
    fn untrusted_session_error_diagnostics_never_enter_log_categories() {
        let secret = anyhow::anyhow!("cookie=very-secret; bearer=private; path=/vault/token");
        assert_eq!(
            session_worker_failure_category(&secret),
            "session_operation_failed"
        );
        let worker = anyhow::Error::new(BrowserWorkerUnavailableError);
        assert_eq!(
            session_worker_failure_category(&worker),
            "browser_worker_unavailable"
        );
        assert_eq!(
            session_worker_failure_category(&anyhow::Error::new(
                providers::ProviderChallengeError::new("chatgpt")
            )),
            "manual_verification_required"
        );
        assert_eq!(
            session_worker_failure_category(&anyhow::Error::new(
                providers::metaai::MetaAiDocumentDeniedError
            )),
            "provider_document_denied"
        );
        assert_eq!(
            session_worker_failure_category(&anyhow::Error::new(
                super::super::diagnostics::ProviderSessionExpiredError
            )),
            "provider_session_expired"
        );
        let wrapped = anyhow::Error::new(providers::metaai::MetaAiDocumentDeniedError)
            .context("https://private.invalid/?token=secret&cookie=private");
        assert_eq!(
            session_worker_failure_category(&wrapped),
            "provider_document_denied",
            "source type survives untrusted context without printing it"
        );
        assert!(!session_worker_failure_category(&secret).contains("secret"));
        // Engine navigation/cleanup/worker-start errors may embed owner
        // filesystem paths or bearer-bearing first-party URLs. Log only a
        // fixed status category; never interpolate the original Display.
        for source in [
            "https://chatgpt.com/c/private-thread?token=private",
            "/Users/private/Library/Chat-Gateway/vault-key-file",
            "provider cleanup rejected cookie=value-private",
        ] {
            let error = anyhow::anyhow!("{source}");
            let category = session_worker_failure_category(&error);
            assert_eq!(category, "session_operation_failed");
            assert!(!category.contains("private"));
            assert!(!category.contains("token"));
        }
    }
}

/// Fixed, non-sensitive DOM readiness signals for all nine registered
/// providers. This does not select a new composer or type into arbitrary inputs;
/// a generic editor may be a search/login field rather than the chat editor.
struct ComposerPreflightEvidence {
    document_ready: &'static str,
    provider_origin: bool,
    login_url: bool,
    challenge_visible: bool,
    configured_input_present: bool,
    generic_editor_present: bool,
    generic_editor_actionable: bool,
    body_element_count: Option<u64>,
    script_element_count: Option<u64>,
    external_script_count: Option<u64>,
    iframe_element_count: Option<u64>,
}

impl ComposerPreflightEvidence {
    fn category(&self) -> &'static str {
        if !self.provider_origin {
            "unexpected_origin"
        } else if self.login_url {
            "login_redirect"
        } else if self.challenge_visible {
            "challenge_visible"
        } else if self.configured_input_present {
            "configured_editor_unusable"
        } else if self.generic_editor_actionable {
            "unmatched_editor_candidate"
        } else if self.generic_editor_present {
            "generic_editor_unusable"
        } else {
            "no_editor_elements"
        }
    }
}

/// Reuse the provider's strict HTTPS route classifier. Grok's X route is
/// intentionally allowed only under /i/grok, never from arbitrary x.com
/// pages or lookalike hosts; the URL itself never enters diagnostic logs.
fn composer_diagnostic_origin_matches(provider: &str, url: &str) -> bool {
    providers::Provider::from_name(provider).is_some_and(|p| {
        pool_policy::provider_thread_url_is_same_origin(url, p.login_url())
            || (p == providers::Provider::Grok
                && providers::common::submission_provider_for_url(url) == Some("grok"))
    })
}

fn composer_preflight_evidence(
    provider: &str,
    page: &obscura_core::Page,
    configured_inputs: &[&str],
) -> ComposerPreflightEvidence {
    const GENERIC_EDITORS: &[&str] = &[
        "textarea",
        "[contenteditable='true']",
        "input[type='text']",
        "input[type='search']",
    ];
    let document_ready = match page.evaluate("document.readyState").as_str() {
        Some("loading") => "loading",
        Some("interactive") => "interactive",
        Some("complete") => "complete",
        _ => "unknown",
    };
    let provider_origin = composer_diagnostic_origin_matches(provider, &page.url());
    // Bounded element counts, no DOM text, attribute values, script URLs,
    // cookies, or prompt data. Null means the script did not evaluate.
    let hydration = page.evaluate(
        "(() => { try { return { body: document.body ? document.body.querySelectorAll('*').length : 0, scripts: document.querySelectorAll('script').length, external_scripts: document.querySelectorAll('script[src]').length, iframes: document.querySelectorAll('iframe').length }; } catch (_) { return null; } })()",
    );
    ComposerPreflightEvidence {
        document_ready,
        provider_origin,
        login_url: providers::common::is_login_page(page),
        challenge_visible: crate::provider_guard::is_challenge_page(page),
        configured_input_present: configured_inputs
            .iter()
            .any(|selector| page.query_selector(selector).is_some()),
        generic_editor_present: GENERIC_EDITORS
            .iter()
            .any(|selector| page.query_selector(selector).is_some()),
        generic_editor_actionable: providers::common::visible_composer_exists(
            page,
            GENERIC_EDITORS,
        ),
        body_element_count: hydration.get("body").and_then(serde_json::Value::as_u64),
        script_element_count: hydration.get("scripts").and_then(serde_json::Value::as_u64),
        external_script_count: hydration
            .get("external_scripts")
            .and_then(serde_json::Value::as_u64),
        iframe_element_count: hydration.get("iframes").and_then(serde_json::Value::as_u64),
    }
}

/// Only direct first-party response evidence can classify denied Meta AI
/// bootstrap. A login redirect or explicit challenge takes precedence.
fn metaai_document_denied_before_composer(
    observed_document_403: bool,
    evidence: &ComposerPreflightEvidence,
) -> bool {
    observed_document_403 && !evidence.login_url && !evidence.challenge_visible
}

/// The browser worker waits for a composer *before* invoking the provider
/// adapter. A timeout here otherwise bypasses adapter-level diagnostics.
/// Never record the selector, URL, prompt, page text or upstream error string.
/// A challenge that appeared while waiting for a composer must be typed,
/// not downgraded to a selector failure or an account-credential error.
fn chatgpt_challenge_after_composer_wait(
    provider: &str,
    evidence: &ComposerPreflightEvidence,
) -> bool {
    provider == "chatgpt"
        && evidence.provider_origin
        && !evidence.login_url
        && evidence.challenge_visible
}

fn report_composer_preflight_failure(
    provider: &str,
    page: &obscura_core::Page,
    observed_bootstrap_403: bool,
    configured_inputs: &[&str],
    error: anyhow::Error,
) -> anyhow::Error {
    tracing::warn!(
        provider,
        stage = "composer_preflight",
        outcome = "unavailable",
        "provider composer diagnostic"
    );
    if providers::Provider::from_name(provider).is_some() {
        let evidence = composer_preflight_evidence(provider, page, configured_inputs);
        tracing::warn!(
            provider,
            stage = "composer_preflight",
            category = evidence.category(),
            document_ready = evidence.document_ready,
            provider_origin = evidence.provider_origin,
            login_url = evidence.login_url,
            challenge_visible = evidence.challenge_visible,
            configured_input_present = evidence.configured_input_present,
            generic_editor_present = evidence.generic_editor_present,
            generic_editor_actionable = evidence.generic_editor_actionable,
            body_element_count = ?evidence.body_element_count,
            script_element_count = ?evidence.script_element_count,
            external_script_count = ?evidence.external_script_count,
            iframe_element_count = ?evidence.iframe_element_count,
            // Per-candidate check booleans only (#2083); no text or values.
            candidates = providers::common::composer_candidate_report(page, configured_inputs)
                .as_str(),
            "provider composer readiness evidence"
        );
        if chatgpt_challenge_after_composer_wait(provider, &evidence) {
            return anyhow::Error::new(providers::ProviderChallengeError::new(provider));
        }
        if provider == "metaai"
            && metaai_document_denied_before_composer(observed_bootstrap_403, &evidence)
        {
            // This flag comes from the page-scoped first-party Document
            // response tap, not DOM guesswork, auth status or error strings.
            tracing::warn!(
                provider = "metaai",
                stage = "document_bootstrap",
                category = "first_party_document_http_403",
                "Meta AI document was denied before composer readiness"
            );
            return anyhow::Error::new(providers::metaai::MetaAiDocumentDeniedError);
        }
    }
    if provider == "mistral" {
        let diagnostics = providers::mistral::mistral_readiness_diagnostics(page);
        tracing::warn!(
            provider = "mistral",
            stage = "composer_preflight",
            diagnostics = %diagnostics,
            network_script_http_403_observed = observed_bootstrap_403,
            "Mistral composer readiness failed"
        );
        // Only observed first-party script HTTP 403 evidence can justify the
        // typed asset-blocked error. DOM faults and missing Resource Timing
        // status are not proof of a CDN or authentication policy denial.
        if observed_bootstrap_403 || diagnostics.contains("blocker=script_http_403") {
            return anyhow::Error::new(providers::mistral::MistralAssetBlockedError);
        }
    }
    error
}

#[cfg(test)]
mod composer_preflight_diagnostic_tests {
    use super::*;

    #[tokio::test]
    async fn missing_mistral_composer_retains_original_failure_without_403_evidence() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,%3Chtml%3E%3Cbody%3Eno%20composer%3C/body%3E%3C/html%3E")
            .await
            .unwrap();
        let original = anyhow::anyhow!("composer missing");
        let reported = report_composer_preflight_failure("mistral", &page, false, &[], original);
        assert_eq!(reported.to_string(), "composer missing");
        assert!(reported
            .downcast_ref::<providers::mistral::MistralAssetBlockedError>()
            .is_none());
    }

    #[tokio::test]
    async fn directly_observed_mistral_403_is_typed_even_without_resource_timing() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,%3Chtml%3E%3Cbody%3E%3C/body%3E%3C/html%3E")
            .await
            .unwrap();
        let reported = report_composer_preflight_failure(
            "mistral",
            &page,
            true,
            &[],
            anyhow::anyhow!("composer missing"),
        );
        assert!(reported
            .downcast_ref::<providers::mistral::MistralAssetBlockedError>()
            .is_some());
    }

    #[test]
    fn evidence_categories_do_not_include_untrusted_page_content() {
        let mut evidence = ComposerPreflightEvidence {
            document_ready: "complete",
            provider_origin: true,
            login_url: false,
            challenge_visible: false,
            configured_input_present: false,
            generic_editor_present: false,
            generic_editor_actionable: false,
            body_element_count: Some(0),
            script_element_count: Some(0),
            external_script_count: Some(0),
            iframe_element_count: Some(0),
        };
        assert_eq!(evidence.category(), "no_editor_elements");
        evidence.generic_editor_present = true;
        assert_eq!(evidence.category(), "generic_editor_unusable");
        evidence.generic_editor_actionable = true;
        assert_eq!(evidence.category(), "unmatched_editor_candidate");
        evidence.configured_input_present = true;
        assert_eq!(evidence.category(), "configured_editor_unusable");
        evidence.challenge_visible = true;
        assert_eq!(evidence.category(), "challenge_visible");
        evidence.provider_origin = false;
        assert_eq!(evidence.category(), "unexpected_origin");
    }

    #[test]
    fn post_wait_challenge_is_typed_only_for_expected_chatgpt_first_party() {
        let mut evidence = ComposerPreflightEvidence {
            document_ready: "complete",
            provider_origin: true,
            login_url: false,
            challenge_visible: true,
            configured_input_present: false,
            generic_editor_present: false,
            generic_editor_actionable: false,
            body_element_count: Some(0),
            script_element_count: Some(1),
            external_script_count: Some(1),
            iframe_element_count: Some(0),
        };
        assert!(chatgpt_challenge_after_composer_wait("chatgpt", &evidence));
        assert!(!chatgpt_challenge_after_composer_wait("metaai", &evidence));
        evidence.provider_origin = false;
        assert!(!chatgpt_challenge_after_composer_wait("chatgpt", &evidence));
        evidence.provider_origin = true;
        evidence.login_url = true;
        assert!(!chatgpt_challenge_after_composer_wait("chatgpt", &evidence));
        evidence.login_url = false;
        evidence.challenge_visible = false;
        assert!(!chatgpt_challenge_after_composer_wait("chatgpt", &evidence));
    }

    #[tokio::test]
    async fn hidden_chatgpt_editor_and_visible_alternate_are_only_diagnostic() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = "<html><body><div id='prompt-textarea' contenteditable='true' hidden></div><textarea id='alternate'></textarea></body></html>";
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let evidence = composer_preflight_evidence("chatgpt", &page, &["#prompt-textarea"]);
        assert!(evidence.configured_input_present);
        assert!(evidence.generic_editor_actionable);
        assert!(!providers::common::visible_composer_exists(
            &page,
            &["#prompt-textarea"]
        ));
        assert_eq!(evidence.document_ready, "complete");
        assert_eq!(evidence.body_element_count, Some(2));
        assert_eq!(evidence.script_element_count, Some(0));
        assert_eq!(evidence.external_script_count, Some(0));
        assert_eq!(evidence.iframe_element_count, Some(0));
    }

    #[tokio::test]
    async fn metaai_shell_without_editor_reports_only_script_and_dom_counts() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html =
            "<html><body><div id='app'></div><script>window.booted = true;</script></body></html>";
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let evidence = composer_preflight_evidence(
            "metaai",
            &page,
            &["div[contenteditable='true'][role='textbox']"],
        );
        assert_eq!(evidence.category(), "unexpected_origin");
        assert!(!evidence.generic_editor_present);
        assert_eq!(evidence.body_element_count, Some(2));
        assert_eq!(evidence.script_element_count, Some(1));
        assert_eq!(evidence.external_script_count, Some(0));
        assert_eq!(evidence.iframe_element_count, Some(0));
    }

    #[tokio::test]
    async fn metaai_generic_editor_is_not_treated_as_send_ready() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,%3Chtml%3E%3Cbody%3E%3Ctextarea%3E%3C/textarea%3E%3C/body%3E%3C/html%3E")
            .await
            .unwrap();
        let evidence = composer_preflight_evidence(
            "metaai",
            &page,
            &["div[contenteditable='true'][role='textbox']"],
        );
        assert!(!evidence.configured_input_present);
        assert!(evidence.generic_editor_actionable);
        assert!(!providers::common::visible_composer_exists(
            &page,
            &["div[contenteditable='true'][role='textbox']"]
        ));
    }

    #[test]
    fn metaai_document_403_does_not_infer_missing_login_or_challenge() {
        let mut evidence = ComposerPreflightEvidence {
            document_ready: "complete",
            provider_origin: false,
            login_url: false,
            challenge_visible: false,
            configured_input_present: false,
            generic_editor_present: false,
            generic_editor_actionable: false,
            body_element_count: Some(1),
            script_element_count: Some(0),
            external_script_count: Some(0),
            iframe_element_count: Some(0),
        };
        assert!(metaai_document_denied_before_composer(true, &evidence));
        assert!(!metaai_document_denied_before_composer(false, &evidence));
        evidence.login_url = true;
        assert!(!metaai_document_denied_before_composer(true, &evidence));
        evidence.login_url = false;
        evidence.challenge_visible = true;
        assert!(!metaai_document_denied_before_composer(true, &evidence));
    }

    #[tokio::test]
    async fn observed_first_party_metaai_denial_is_typed_only_with_network_evidence() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body></body></html>")
            .await
            .unwrap();
        let classified = report_composer_preflight_failure(
            "metaai",
            &page,
            true,
            &[],
            anyhow::anyhow!("synthetic untrusted secret=bearer"),
        );
        assert!(classified
            .downcast_ref::<providers::metaai::MetaAiDocumentDeniedError>()
            .is_some());
        assert!(!classified.to_string().contains("secret"));
        let missing = report_composer_preflight_failure(
            "metaai",
            &page,
            false,
            &[],
            anyhow::anyhow!("composer missing"),
        );
        assert!(missing
            .downcast_ref::<providers::metaai::MetaAiDocumentDeniedError>()
            .is_none());
    }

    #[test]
    fn all_provider_composer_diagnostics_keep_grok_x_route_strict() {
        assert!(composer_diagnostic_origin_matches(
            "grok",
            "https://x.com/i/grok",
        ));
        assert!(composer_diagnostic_origin_matches(
            "grok",
            "https://www.x.com/i/grok/conversation/123",
        ));
        assert!(composer_diagnostic_origin_matches(
            "grok",
            "https://grok.com/chat/123",
        ));
        for unsafe_origin in [
            "https://x.com/home",
            "https://x.com/i/grokk",
            "https://x.com.attacker.invalid/i/grok",
            "https://x.com@attacker.invalid/i/grok",
            "http://x.com/i/grok",
            "https://x.com:8443/i/grok",
        ] {
            assert!(!composer_diagnostic_origin_matches("grok", unsafe_origin));
        }
        assert!(!composer_diagnostic_origin_matches(
            "claude",
            "https://x.com/i/grok",
        ));
        assert!(!composer_diagnostic_origin_matches(
            "not_a_provider",
            "https://grok.com",
        ));
    }

    #[tokio::test]
    async fn failure_evidence_for_all_other_providers_is_metadata_only() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="search" aria-label="untrusted token private"></textarea>
            <input type="password" value="hidden-secret">
            <div role="textbox">Not editable</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        for provider in ["claude", "grok", "perplexity", "gemini", "qwen", "manus"] {
            let evidence = composer_preflight_evidence(provider, &page, &["#missing-editor"]);
            assert!(!evidence.provider_origin);
            assert!(evidence.generic_editor_actionable);
            assert!(!evidence.configured_input_present);
            assert_eq!(evidence.category(), "unexpected_origin");
            let original = anyhow::anyhow!("failed without echoing token private");
            let reported = report_composer_preflight_failure(
                provider,
                &page,
                false,
                &["#missing-editor"],
                original,
            );
            assert!(reported.to_string().starts_with("failed without echoing"));
        }
    }

    #[tokio::test]
    async fn missing_chatgpt_composer_retains_original_failure() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,%3Chtml%3E%3Cbody%3E%3C/body%3E%3C/html%3E")
            .await
            .unwrap();
        let reported = report_composer_preflight_failure(
            "chatgpt",
            &page,
            false,
            &["#prompt-textarea"],
            anyhow::anyhow!("composer unavailable"),
        );
        assert_eq!(reported.to_string(), "composer unavailable");
    }
}

/// Cancel an in-flight provider operation as soon as its downstream receiver
/// disappears. The biased order checks disconnect first when both branches
/// are ready, avoiding even an immediately-ready stale navigation/model step.
async fn send_unless_disconnected<T>(
    chunks: &mpsc::Sender<Result<ProviderChunk>>,
    operation: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = chunks.closed() => None,
        output = operation => Some(output),
    }
}

/// Forward only this attempt's events, withholding the terminal event until
/// the provider operation has returned. Closure wins over buffered output.
async fn forward_send_chunks(
    chunks: &mpsc::Sender<Result<ProviderChunk>>,
    mut source: mpsc::Receiver<Result<ProviderChunk>>,
) -> Option<ProviderChunk> {
    loop {
        let chunk = tokio::select! {
            biased;
            _ = chunks.closed() => return None,
            chunk = source.recv() => chunk?,
        };
        if matches!(&chunk, Ok(chunk) if chunk.done) {
            return chunk.ok();
        }
        if chunks.send(chunk).await.is_err() {
            return None;
        }
    }
}

/// Qwen rotates its sign-in on every page load and revokes the previous
/// token (#2144): after a failed, non-cancelled attempt the page's newer
/// session must still be persisted, or the stored one is already revoked.
/// Other providers keep the success-only snapshot policy.
fn saves_session_after_failed_attempt(provider: Provider) -> bool {
    provider == Provider::Qwen
}

/// Keep the send and forwarder in the same task. Dropping the parent drops
/// both futures; normal return cannot leave a detached forwarding task.
/// Observe receiver closure directly even after the forwarder sees Done.
async fn run_send_and_forward(
    chunks: &mpsc::Sender<Result<ProviderChunk>>,
    source: mpsc::Receiver<Result<ProviderChunk>>,
    operation: impl std::future::Future<Output = ()>,
) -> (bool, Option<ProviderChunk>) {
    let (terminal, completed) = tokio::join!(
        forward_send_chunks(chunks, source),
        send_unless_disconnected(chunks, operation),
    );
    (completed.is_none(), terminal)
}

/// A page lock may also be held by a status probe or login operation that
/// does not use the global operation gate. Bound this second queue separately:
/// one stuck provider must not leave an admitted send waiting forever.
async fn acquire_page_lock<'a>(
    lock: &'a tokio::sync::Mutex<()>,
    deadline: tokio::time::Instant,
) -> Result<tokio::sync::MutexGuard<'a, ()>> {
    tokio::time::timeout_at(deadline, lock.lock())
        .await
        .map_err(|_| anyhow::Error::new(ProviderBusyError))
}

/// A disconnected refresh or interactive LoginComplete must never acquire a
/// shared Browser-driving gate later and mutate its saved credentials. This
/// cancellation-aware permit preserves the global gate -> provider lock order.
async fn session_mutation_permit<'a, T>(
    reply: &mut oneshot::Sender<Result<T>>,
    lock: &'a tokio::sync::Mutex<()>,
) -> Option<tokio::sync::MutexGuard<'a, ()>> {
    tokio::select! {
        biased;
        _ = reply.closed() => None,
        guard = lock.lock() => Some(guard),
    }
}

/// Refresh may replay a shared jar or verify its current account. Neither
/// is authoritative while a pending login page can still change that jar.
/// Caller holds the operation and provider page locks before admission.
fn refresh_admission_epoch(
    registry: &ProviderSessionRegistry,
    provider: Provider,
    login_pending: bool,
) -> Result<Option<crate::provider_state::ExecutionEpoch>> {
    if !matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
        return Ok(None);
    }
    if login_pending {
        anyhow::bail!("session refresh deferred while interactive login is pending");
    }
    registry
        .execution_epoch(provider.name())
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("provider lifecycle unavailable"))
}

/// The real refresh command holds both gates through activation and publication.
/// A disconnected waiter must release the global gate without claiming an epoch.
struct RefreshAdmission<'a> {
    _operation: tokio::sync::MutexGuard<'a, ()>,
    _page: tokio::sync::MutexGuard<'a, ()>,
    epoch: Option<crate::provider_state::ExecutionEpoch>,
}

async fn owned_refresh_admission<'a>(
    registry: &ProviderSessionRegistry,
    provider: Provider,
    operation_gate: &'a tokio::sync::Mutex<()>,
    page_lock: &'a tokio::sync::Mutex<()>,
    reply: &mut oneshot::Sender<Result<()>>,
    login_pending: impl FnOnce() -> bool,
) -> Result<Option<RefreshAdmission<'a>>> {
    let Some(operation) = session_mutation_permit(reply, operation_gate).await else {
        return Ok(None);
    };
    let Some(page) = session_mutation_permit(reply, page_lock).await else {
        return Ok(None);
    };
    if reply.is_closed() {
        return Ok(None);
    }
    let epoch = refresh_admission_epoch(registry, provider, login_pending())?;
    Ok(Some(RefreshAdmission {
        _operation: operation,
        _page: page,
        epoch,
    }))
}

/// A rejected local preflight is not evidence about remote provider health.
/// Only a successful, current execution start acquires publication ownership.
fn begin_owned_refresh<T>(
    registry: &ProviderSessionRegistry,
    provider: Provider,
    admission_epoch: Option<crate::provider_state::ExecutionEpoch>,
    ownership: &std::cell::Cell<Option<crate::provider_state::ExecutionEpoch>>,
    preflight: impl FnOnce() -> Result<(T, bool)>,
) -> Result<(T, Option<uuid::Uuid>)> {
    let (prepared, changed) = preflight()?;
    let verification = if let Some(epoch) = admission_epoch {
        let (current, verification) = registry
            .begin_refresh_if_current(provider.name(), epoch, changed)
            .ok_or_else(|| anyhow::anyhow!("session refresh ownership changed"))?;
        ownership.set(Some(current));
        verification
    } else {
        None
    };
    Ok((prepared, verification))
}

/// An admitted refresh owns both browser gates until its stage settles.
/// Caller disconnect is deliberately not selected against a started mutation.
struct RefreshExecution<'a> {
    _admission: RefreshAdmission<'a>,
    registry: &'a ProviderSessionRegistry,
    provider: Provider,
    ownership: &'a std::cell::Cell<Option<crate::provider_state::ExecutionEpoch>>,
    verification_epoch: Option<uuid::Uuid>,
    publish_ready: bool,
}

impl RefreshExecution<'_> {
    async fn complete<T, B, BF, P, V, VF>(
        self,
        applied: &RefCell<HashMap<Provider, String>>,
        snapshot: &session::SessionFile,
        build: B,
        promote: P,
        verify_existing: V,
    ) -> Result<bool>
    where
        B: FnOnce() -> BF,
        BF: std::future::Future<Output = Result<(T, bool)>>,
        P: FnOnce(T),
        V: FnOnce() -> VF,
        VF: std::future::Future<Output = Result<bool>>,
    {
        let verified = std::cell::Cell::new(false);
        let activated =
            page_session::activate_if_changed(applied, self.provider, snapshot, || async {
                page_session::replace_after_success(build, |(replacement, proof)| {
                    promote(replacement);
                    verified.set(proof);
                })
                .await
            })
            .await?;
        if !activated && matches!(self.provider, Provider::ChatGPT | Provider::MetaAI) {
            verified.set(verify_existing().await?);
        }
        let imported = activated || verified.get();
        if let Some(epoch) = self.ownership.get() {
            let verification = self.verification_epoch.filter(|_| verified.get());
            if !self.registry.record_refresh_if_current(
                self.provider.name(),
                epoch,
                verification,
                imported,
                self.publish_ready,
            ) {
                // A completed physical stage is not a credential or readiness
                // publication for a newer execution epoch. No blind rollback.
                self.ownership.set(None);
                anyhow::bail!("session refresh ownership changed");
            }
        } else {
            if imported {
                self.registry.record_session_import(self.provider.name());
            }
            if self.publish_ready {
                self.registry.record_success(self.provider.name());
            }
        }
        Ok(verified.get())
    }
}

/// Report only an owned refresh error; never expose underlying browser or
/// snapshot details. Local preflight errors have no active execution owner.
fn publish_refresh_failure(
    registry: &ProviderSessionRegistry,
    provider: Provider,
    ownership: Option<crate::provider_state::ExecutionEpoch>,
    error: &anyhow::Error,
) {
    if error
        .downcast_ref::<page_session::ReplayRequiresIsolatedContext>()
        .is_some()
    {
        tracing::warn!(
            provider = provider.name(),
            reason = "replay_deferred_requires_isolated_context",
            "changed provider replay deferred to preserve live session"
        );
    } else if matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
        if let Some(epoch) = ownership {
            let error = if error
                .downcast_ref::<ProviderSessionExpiredError>()
                .is_some()
            {
                crate::chat_backend::GatewayError::session_expired("session refresh expired")
            } else {
                crate::chat_backend::GatewayError::provider_failure("session refresh failed")
            };
            registry.record_health_if_current(provider.name(), epoch, Err(&error));
        }
    } else if error
        .downcast_ref::<ProviderSessionExpiredError>()
        .is_some()
    {
        registry.record_needs_login(provider.name());
    } else {
        registry.record_probe_failure(provider.name());
    }
}

/// Caller owns the browser operation and provider page locks. A committed
/// save must promote the page before publishing readiness; a failed save
/// leaves the old applied digest and page intact. A reset during persistence
/// wins the readiness decision, not a rollback of the completed save.
async fn complete_owned_login<F, T>(
    registry: &ProviderSessionRegistry,
    provider: Provider,
    applied: &RefCell<HashMap<Provider, String>>,
    persist: F,
    promote: impl FnOnce(),
) -> Result<Option<String>>
where
    F: std::future::Future<Output = Result<T>>,
{
    let epoch = if matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
        Some(
            registry
                .begin_session_mutation(provider.name())
                .ok_or_else(|| anyhow::anyhow!("provider lifecycle unavailable"))?,
        )
    } else {
        None
    };
    page_session::invalidate_applied_after_login_save(applied, provider, persist).await?;
    promote();
    Ok(epoch
        .filter(|epoch| !registry.record_health_if_current(provider.name(), *epoch, Ok(())))
        .map(|_| "session saved; readiness publication superseded".to_owned()))
}

/// Explicit revocation continues after reply loss once dispatched. The
/// actual cleanup outcome, not the caller's receipt, owns its publication.
/// Caller holds both mutation gates throughout this future.
async fn complete_owned_unlink<F>(
    registry: &ProviderSessionRegistry,
    provider: Provider,
    cleanup: F,
) -> Result<bool>
where
    F: std::future::Future<Output = Result<bool>>,
{
    let active = matches!(provider, Provider::ChatGPT | Provider::MetaAI);
    if active {
        registry
            .begin_session_mutation(provider.name())
            .ok_or_else(|| anyhow::anyhow!("provider lifecycle unavailable"))?;
    }
    let removed = cleanup.await?;
    if active {
        registry.record_unlinked(provider.name());
    }
    Ok(removed)
}

/// Sample actual execution ownership only after both browser locks. A
/// disconnected caller must not start a queued first-party check.
async fn owned_account_probe<F, Fut>(
    registry: &ProviderSessionRegistry,
    provider: Provider,
    operation_gate: &tokio::sync::Mutex<()>,
    page_lock: &tokio::sync::Mutex<()>,
    reply: &mut oneshot::Sender<Result<FirstPartyAccountObservation>>,
    login_pending: impl FnOnce() -> bool,
    observe: F,
) -> FirstPartyAccountObservation
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = FirstPartyAccountVerdict>,
{
    let unknown = FirstPartyAccountObservation {
        verdict: FirstPartyAccountVerdict::Unknown,
        epoch: None,
    };
    let Some(_operation) = session_mutation_permit(reply, operation_gate).await else {
        return unknown;
    };
    let Some(_page) = session_mutation_permit(reply, page_lock).await else {
        return unknown;
    };
    if reply.is_closed() || login_pending() {
        return unknown;
    }
    let Some(epoch) = registry.execution_epoch(provider.name()) else {
        return unknown;
    };
    let verdict = tokio::select! {
        biased;
        _ = reply.closed() => return unknown,
        verdict = observe() => verdict,
    };
    let observation = FirstPartyAccountObservation {
        verdict,
        epoch: Some(epoch),
    };
    FirstPartyAccountObservation {
        verdict: observation.current_verdict(registry, provider.name()),
        ..observation
    }
}

/// A read-only active-provider probe must own both browser gates before
/// sampling its epoch. The caller never publishes its returned bool/error.
async fn owned_readiness_probe(
    registry: &ProviderSessionRegistry,
    provider: Provider,
    operation_gate: &tokio::sync::Mutex<()>,
    page_lock: &tokio::sync::Mutex<()>,
    reply: &mut oneshot::Sender<Result<bool>>,
    login_pending: impl FnOnce() -> bool,
    observe: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    let Some(_operation) = session_mutation_permit(reply, operation_gate).await else {
        return Ok(false);
    };
    let Some(_page) = session_mutation_permit(reply, page_lock).await else {
        return Ok(false);
    };
    if reply.is_closed() || login_pending() {
        return Ok(false);
    }
    let Some(epoch) = registry.execution_epoch(provider.name()) else {
        return Ok(false);
    };
    let result = observe();
    if reply.is_closed() {
        return Ok(false);
    }
    // This weak URL/composer probe cannot distinguish a login-looking
    // redirect from blocked bootstrap or challenge. It must not degrade
    // even Unknown on that ambiguous observation.
    if result.as_ref().err().is_some_and(|error| {
        error
            .downcast_ref::<ProviderSessionExpiredError>()
            .is_some()
    }) {
        return Ok(false);
    }
    let published = match &result {
        Ok(false) => true,
        Ok(true) => registry.record_weak_probe_if_current(provider.name(), epoch, true),
        Err(_) => registry.record_weak_probe_if_current(provider.name(), epoch, false),
    };
    if published {
        result
    } else {
        Ok(false)
    }
}

/// An explicit owner Cancel is a real cleanup operation, not a passive
/// status response. It must not remove login UI state while LoginComplete is
/// saving credentials or while LoginStart/UnlinkSession is driving the shared
/// Browser. Unlike abandoned LoginComplete requests, Cancel still commits
/// cleanup if its response receiver disconnects while queued.
async fn cancel_pending_login_after_browser_operations(
    operation_gate: &tokio::sync::Mutex<()>,
    login_pages: &Rc<RefCell<HashMap<Provider, Rc<obscura_core::Page>>>>,
    login_meta: &Rc<RefCell<HashMap<Provider, LoginMeta>>>,
    provider: Provider,
) {
    let _operation = operation_gate.lock().await;
    // No RefCell borrow survives any await; removing a pending login page
    // here does not remove an already committed warm provider session.
    login_pages.borrow_mut().remove(&provider);
    login_meta.borrow_mut().remove(&provider);
}

/// Adapter diagnostics must use the same actionable input as the send path:
/// hidden autosizers and disabled composers cannot receive a real prompt.
fn diagnostic_input_selector<'a>(
    page: &obscura_core::Page,
    selectors: &[&'a str],
) -> Option<&'a str> {
    selectors
        .iter()
        .copied()
        .find(|selector| providers::common::visible_composer_exists(page, &[*selector]))
}

/// Probe the visible editor, never the first hidden duplicate DOM match.
/// The test string stays inside the page and is not included in diagnostics.
fn diagnostic_prompt_retained(page: &obscura_core::Page, selector: &str, prompt: &str) -> bool {
    providers::common::composer_retains_prompt(page, selector, prompt).unwrap_or(false)
}

#[cfg(test)]
mod adapter_diagnostic_composer_tests {
    #[tokio::test]
    async fn hidden_and_disabled_diagnostic_inputs_cannot_override_visible_editor() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="hidden" class="composer" style="display:none">stale</textarea>
            <textarea id="disabled" class="composer" disabled>stale</textarea>
            <fieldset disabled><textarea id="inherited" class="composer">stale</textarea></fieldset>
            <div aria-disabled="true"><textarea id="aria-inherited" class="composer">diagnostic draft</textarea></div>
            <div id="noneditable" class="composer" contenteditable="false">stale</div>
            <div id="aria-readonly" class="composer" contenteditable="true" aria-readonly="true">stale</div>
            <textarea id="ready" class="composer">diagnostic draft</textarea>
            </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert_eq!(
            super::diagnostic_input_selector(
                &page,
                &[
                    "#hidden",
                    "#disabled",
                    "#inherited",
                    "#aria-inherited",
                    "#noneditable",
                    "#aria-readonly",
                    "#ready"
                ]
            ),
            Some("#ready")
        );
        assert!(super::diagnostic_prompt_retained(
            &page,
            ".composer",
            "diagnostic draft"
        ));
        page.evaluate("document.querySelector('#ready').value = ''");
        assert!(!super::diagnostic_prompt_retained(
            &page,
            ".composer",
            "diagnostic draft"
        ));
        assert_eq!(
            super::diagnostic_input_selector(&page, &["#aria-inherited"]),
            None,
            "diagnostics must not report a disabled wrapper as composer ready"
        );
        page.evaluate("document.querySelector('[aria-disabled]').removeAttribute('aria-disabled')");
        assert_eq!(
            super::diagnostic_input_selector(&page, &["#aria-inherited"]),
            Some("#aria-inherited")
        );
        assert!(super::diagnostic_prompt_retained(
            &page,
            "#aria-inherited",
            "diagnostic draft"
        ));
    }
}

#[cfg(test)]
mod rich_text_diagnostic_retention_tests {
    #[tokio::test]
    async fn visible_editor_text_wins_over_synthetic_value() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html =
            "<html><body><div id='editor' contenteditable='true'>exact draft</div></body></html>";
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        page.evaluate("document.getElementById('editor').value='misleading'");
        assert!(super::diagnostic_prompt_retained(
            &page,
            "#editor",
            "exact draft"
        ));
        assert!(!super::diagnostic_prompt_retained(
            &page,
            "#editor",
            "misleading"
        ));
        page.evaluate("document.getElementById('editor').textContent=''");
        assert!(!super::diagnostic_prompt_retained(
            &page,
            "#editor",
            "exact draft"
        ));
    }
}

#[cfg(test)]
mod adapter_diagnostic_location_tests {
    use super::*;

    #[test]
    fn page_diagnostics_never_expose_private_thread_or_account_url_components() {
        for (provider, raw) in [
            (
                Provider::ChatGPT,
                "https://chatgpt.com/c/thread-secret?prompt=private#token",
            ),
            (
                Provider::ChatGPT,
                "https://chatgpt.com/account/bearer-secret",
            ),
            (
                Provider::MetaAI,
                "https://www.meta.ai/chat/private-account-token",
            ),
        ] {
            let category = sanitize_page_location(provider, raw);
            assert_eq!(category, "provider_origin");
            let serialized = serde_json::to_string(&category).unwrap();
            for private in ["secret", "private", "token", "/c/", "bearer"] {
                assert!(!serialized.contains(private));
            }
        }
    }

    #[test]
    fn off_provider_and_ambiguous_authorities_fail_closed_without_url_disclosure() {
        for url in [
            "https://chatgpt.com.attacker.invalid/c/private",
            "https://user:password@chatgpt.com/c/private",
            "https://chatgpt.com@attacker.invalid/c/private",
            "https://chatgpt%2ecom/c/private",
            "https://www.meta.ai/c/private",
            "data:text/html,<p>private bearer</p>",
            "file:///vault/private",
            "https://private.invalid/login",
            "not-a-url?secret",
        ] {
            assert_eq!(
                sanitize_page_location(Provider::ChatGPT, url),
                "unexpected_origin"
            );
        }
        assert_eq!(
            sanitize_page_location(Provider::MetaAI, "https://chatgpt.com/c/private"),
            "unexpected_origin"
        );
        assert_eq!(
            sanitize_page_location(Provider::ChatGPT, "about:blank"),
            "blank_page"
        );
        assert_eq!(
            sanitize_page_location(Provider::ChatGPT, "about:blank?token=secret"),
            "unexpected_origin"
        );
    }
}

/// Provider pages can contain thread, prompt or account secrets anywhere in
/// the URL, including the path. Never serialize a truncated or partially
/// redacted URL to operator-facing TestAdapterReport; report fixed origin
/// categories only, using the already-reviewed strict HTTPS origin validator.
fn sanitize_page_location(provider: Provider, url: &str) -> &'static str {
    if url == "about:blank" {
        "blank_page"
    } else if pool_policy::provider_thread_url_is_same_origin(url, provider.login_url()) {
        "provider_origin"
    } else {
        "unexpected_origin"
    }
}

/// The configured match probe returns the exact matching CSS selector.
/// Selector attribute values can contain account IDs, prompts or bearer text;
/// only fixed role names and match status may cross TestAdapterReport's JSON
/// boundary. Keep the original internal selector matching and order intact.
fn redact_test_adapter_probe(raw: Vec<(String, Option<String>)>) -> Vec<(String, Option<String>)> {
    raw.into_iter()
        .map(|(role, selector)| {
            let safe_role = match role.as_str() {
                "input" => "input",
                "send" => "send",
                "response" => "response",
                _ => "unknown_role",
            };
            (safe_role.to_owned(), selector.map(|_| "matched".to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod adapter_probe_redaction_tests {
    use super::*;

    #[test]
    fn raw_selector_and_unrecognized_role_never_enter_serialized_report() {
        let report = TestAdapterReport {
            probe: redact_test_adapter_probe(vec![
                (
                    "input".to_string(),
                    Some("textarea[data-token='Bearer secret-value']".to_string()),
                ),
                ("send".to_string(), None),
                (
                    "private-role/account-id".to_string(),
                    Some("button[title='private-value']".to_string()),
                ),
            ]),
            ..Default::default()
        };
        assert_eq!(
            report.probe,
            vec![
                ("input".to_owned(), Some("matched".to_owned())),
                ("send".to_owned(), None),
                ("unknown_role".to_owned(), Some("matched".to_owned())),
            ]
        );
        let text = serde_json::to_string(&report).unwrap();
        for sensitive in [
            "secret-value",
            "Bearer",
            "private-role",
            "account-id",
            "data-token",
            "private-value",
        ] {
            assert!(!text.contains(sensitive), "probe leaked a selector");
        }
    }

    #[tokio::test]
    async fn real_obscura_selector_matching_keeps_result_but_redacts_css() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = "<html><body><textarea data-secret='Bearer-private'></textarea></body></html>";
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let inputs = ["textarea[data-secret='Bearer-private']"];
        let sends = ["button[data-secret='private-missing']"];
        let source = providers::common::probe_selector_groups(
            &page,
            &[("input", &inputs), ("send", &sends)],
        );
        assert!(source[0].1.as_deref().unwrap().contains("Bearer-private"));
        let safe = redact_test_adapter_probe(source);
        assert_eq!(safe[0], ("input".to_owned(), Some("matched".to_owned())));
        assert_eq!(safe[1], ("send".to_owned(), None));
        let report = TestAdapterReport {
            probe: safe,
            ..Default::default()
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("Bearer-private"));
        assert!(!json.contains("private-missing"));
    }
}

/// Fixed selector names only: never log arbitrary field attributes or values.
fn diagnostic_input_controls(page: &obscura_core::Page) -> Vec<String> {
    [
        ("ChatGPT desktop", "#prompt-textarea"),
        (
            "ChatGPT mobile",
            "textarea#mobile-composer-prompt[name=\"prompt\"]",
        ),
        (
            "Ask Grok anything aria",
            "textarea[aria-label=\"Ask Grok anything\"]",
        ),
        ("Ask anything aria", "textarea[aria-label=\"Ask anything\"]"),
        ("Ask Grok aria", "textarea[aria-label=\"Ask Grok\"]"),
        ("Message Grok aria", "textarea[aria-label=\"Message Grok\"]"),
        ("Ask placeholder", "textarea[placeholder*=\"Ask\"]"),
        ("Message placeholder", "textarea[placeholder*=\"Message\"]"),
        ("labelled textarea", "textarea[aria-label]"),
        ("any textarea", "textarea"),
        (
            "editable textbox",
            "[contenteditable=\"true\"][role=\"textbox\"]",
        ),
        ("any editable", "[contenteditable]"),
    ]
    .into_iter()
    .filter(|(_, selector)| page.query_selector(selector).is_some())
    .map(|(name, _)| name.to_owned())
    .collect()
}

/// This lazy page warm-up path must use the *same* no-destructive-cleanup
/// rule as worker startup. Do not clear an active session on 403/challenge,
/// transport timeout or partial cookie restoration. This does not roll back
/// any partial shared-jar writes; that requires #1385 isolated staging.
fn cleanup_failed_lazy_page_restore(
    browser: &obscura_core::Browser,
    provider: Provider,
) -> Result<bool> {
    super::diagnostics::cleanup_failed_startup_restore(provider, || {
        session::clear_provider_cookies(browser, provider.name())?;
        Ok(())
    })
}

#[cfg(test)]
mod failed_lazy_page_restore_tests {
    use super::*;

    #[test]
    fn active_recovery_provider_lazy_errors_never_revoke_existing_cookies() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        for (provider, origin) in [
            (Provider::ChatGPT, "https://chatgpt.com/"),
            (Provider::MetaAI, "https://meta.ai/"),
        ] {
            browser
                .cookies()
                .set("SID=synthetic; Secure; Path=/", origin)
                .unwrap();
            assert!(!cleanup_failed_lazy_page_restore(&browser, provider).unwrap());
            assert!(browser.cookies().get_all().iter().any(|cookie| {
                cookie.value == "synthetic"
                    && cookie.domain == origin.trim_start_matches("https://").trim_end_matches('/')
            }));
        }
    }

    #[test]
    fn deferred_lazy_cleanup_remains_provider_scoped() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        browser
            .cookies()
            .set("SID=keep; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        browser
            .cookies()
            .set("SID=discard; Secure; Path=/", "https://claude.ai/")
            .unwrap();
        assert!(cleanup_failed_lazy_page_restore(&browser, Provider::Claude).unwrap());
        let cookies = browser.cookies().get_all();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].value, "keep");
    }
}

/// Interactive legacy LoginStart/LoginComplete use the shared worker Browser.
/// A provider that ever owned a private context cannot safely re-enter that
/// path until a generation-fenced transition is implemented in #1471/#1463.
fn require_global_login_safe(pages: &SharedPages, provider: Provider) -> Result<()> {
    pages.borrow().require_legacy_shared_replay_safe(provider)
}

#[cfg(test)]
mod isolated_interactive_login_guard_tests {
    use super::*;

    #[tokio::test]
    async fn isolated_owner_blocks_legacy_login_even_after_eviction() {
        let shared = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        shared
            .cookies()
            .set(
                "SID=shared-unchanged; Secure; Path=/",
                "https://chatgpt.com/",
            )
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        for provider in [Provider::ChatGPT, Provider::MetaAI] {
            let private = Rc::new(
                obscura_core::Browser::builder()
                    .stealth(false)
                    .build()
                    .unwrap(),
            );
            let page = private.new_page().await.unwrap();
            pages
                .borrow_mut()
                .insert_owned(provider, page, private, None);
            assert_eq!(
                require_global_login_safe(&pages, provider)
                    .unwrap_err()
                    .to_string(),
                "isolated_context_rehydration_required"
            );
        }
        assert!(!pages.borrow().contains_key(&Provider::ChatGPT));
        assert!(require_global_login_safe(&pages, Provider::ChatGPT).is_err());
        assert_eq!(shared.cookies().get_all()[0].value, "shared-unchanged");
        assert!(require_global_login_safe(&pages, Provider::Claude).is_ok());
        let cold = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        assert!(require_global_login_safe(&cold, Provider::ChatGPT).is_ok());
    }
}

/// The provider rejected the session on this page, so the live-page replay
/// guard has nothing left to protect. Retire the page (its cache entry is
/// removed when the lease drops) and forget the applied snapshot digest. The
/// provider's dead cookies are cleared unless an interactive login page shares
/// the jar. The next send takes the cold path and restores the saved session.
fn retire_rejected_live_session(
    page: &mut PageLease,
    browser: &obscura_core::Browser,
    applied_imports: &RefCell<HashMap<Provider, String>>,
    provider: Provider,
    login_page_open: bool,
    reason: &'static str,
) {
    page.retire_on_drop();
    applied_imports.borrow_mut().remove(&provider);
    let cookies_cleared =
        !login_page_open && session::clear_provider_cookies(browser, provider.name()).is_ok();
    tracing::info!(
        provider = provider.name(),
        cookies_cleared,
        reason,
        "provider rejected the live session; page retired so the saved session is restored"
    );
}

pub(super) struct PageEnsureReport {
    pub just_opened: bool,
    pub recycle_reason: Option<&'static str>,
    pub page_age_ms: u64,
    pub page_reuse_count: u64,
}

pub(super) async fn ensure_provider_page(
    browser: &obscura_core::Browser,
    pages: &SharedPages,
    provider: Provider,
) -> Result<bool> {
    Ok(ensure_provider_page_with_policy(
        browser,
        pages,
        provider,
        &crate::config::WarmPagesConfig::default(),
    )
    .await?
    .just_opened)
}

pub(super) async fn ensure_provider_page_with_policy(
    browser: &obscura_core::Browser,
    pages: &SharedPages,
    provider: Provider,
    policy: &crate::config::WarmPagesConfig,
) -> Result<PageEnsureReport> {
    let recycle_reason = {
        let mut cache = pages.borrow_mut();
        cache.require_cached_context_safe(provider)?;
        cache.recycle_if_needed(provider, policy)
    };
    {
        let cache = pages.borrow();
        // Even a non-cold page is unsafe if a legacy fallback accidentally
        // replaced the previously isolated Browser owner. An early cached
        // return must not bypass the private-context requirement.
        cache.require_cached_context_safe(provider)?;
        if cache.contains_key(&provider) {
            let (_, page_age_ms, page_reuse_count) =
                cache
                    .cached_page_stats(provider)
                    .unwrap_or((uuid::Uuid::nil(), 0, 0));
            return Ok(PageEnsureReport {
                just_opened: false,
                recycle_reason,
                page_age_ms,
                page_reuse_count,
            });
        }
        // An evicted private context must never be silently recreated on
        // the shared Browser; fail before opening a Page or reading cookies.
        cache.require_legacy_shared_replay_safe(provider)?;
    }
    let mut page = browser_factory::new_provider_page(browser, provider).await?;
    let network_bootstrap_403 =
        crate::browser::network_tap::attach_provider_network_tap(&mut page, provider);
    let snapshot = session::load_session_file(provider.name())?;
    if let Err(error) = PageSession::open(browser, &mut page, provider, snapshot.as_ref()).await {
        // An ambiguous warmup, navigation or cookie-readback failure is not
        // evidence that an already saved active-provider login expired.
        // The startup worker uses the same source-owned preservation policy.
        cleanup_failed_lazy_page_restore(browser, provider)?;
        return Err(error);
    }
    pages
        .borrow_mut()
        .insert_with_bootstrap_status(provider, Rc::new(page), network_bootstrap_403);
    if snapshot.is_some() {
        pages.borrow_mut().record_snapshot_replay(provider);
    }
    Ok(PageEnsureReport {
        just_opened: true,
        recycle_reason,
        page_age_ms: 0,
        page_reuse_count: 0,
    })
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

/// Cheap pre-reuse check. A failed probe recycles the page; it never reads
/// prompt text or copies the page URL into audit output.
fn probe_cached_page_health(page: &obscura_core::Page, provider: Provider) -> &'static str {
    if crate::provider_guard::is_challenge_page(page) {
        return "challenge";
    }
    if providers::common::check_session(provider.name(), page).is_err() {
        return "session";
    }
    let url = page.url();
    if url.is_empty() || url == "about:blank" {
        return "origin";
    }
    if !url.starts_with("data:")
        && !pool_policy::provider_thread_url_is_same_origin(&url, provider.login_url())
    {
        return "origin";
    }
    match page.evaluate("document.readyState") {
        serde_json::Value::String(state) if state == "complete" || state == "interactive" => "ok",
        _ => "ready_state",
    }
}

struct BrowserSetupSink {
    tx: Option<tokio::sync::oneshot::Sender<crate::chat_backend::BrowserSetupTiming>>,
    timing: crate::chat_backend::BrowserSetupTiming,
}

impl BrowserSetupSink {
    fn new(tx: tokio::sync::oneshot::Sender<crate::chat_backend::BrowserSetupTiming>) -> Self {
        Self {
            tx: Some(tx),
            timing: crate::chat_backend::BrowserSetupTiming::default(),
        }
    }

    fn finish(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(self.timing.clone());
        }
    }
}

impl Drop for BrowserSetupSink {
    fn drop(&mut self) {
        self.finish();
    }
}

pub(super) fn browser_thread(
    cfg: Arc<AppConfig>,
    mut cmd_rx: mpsc::Receiver<Command>,
    ready_tx: oneshot::Sender<Result<()>>,
    worker_ready: Arc<AtomicBool>,
    provider_sessions: ProviderSessionRegistry,
    metrics: MetricsRegistry,
    session_write_tracker: SessionWriteTracker,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _ready_guard = WorkerReadyGuard(worker_ready.clone());
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = ready_tx.send(Err(e.into()));
                return;
            }
        };
        rt.block_on(async move {
            let local = tokio::task::LocalSet::new();
            local.run_until(async move {
                // A restarted worker must never reuse a previous page/account
                // proof. Scoped to this shard: other shards' pages stay live.
                let shard = super::shard_label(&cfg);
                let owned: Vec<&str> = cfg
                    .providers
                    .iter()
                    .filter(|p| p.enabled)
                    .map(|p| p.name.as_str())
                    .collect();
                provider_sessions.invalidate_credentials_for(&owned);
                let worker_id = uuid::Uuid::new_v4();
                let worker_started = Instant::now();
                // Measures synchronous stalls shared by every provider page (#1833).
                // The sampler thread lives as long as this monitor task.
                let stall_probe =
                    super::loop_lag::spawn_stall_sampler(super::loop_lag::LOOP_STALL_WARN);
                tokio::task::spawn_local(super::loop_lag::monitor_loop_lag(
                    metrics.clone(),
                    shard.clone(),
                    super::loop_lag::LOOP_LAG_TICK,
                    super::loop_lag::LOOP_STALL_WARN,
                    Some(stall_probe),
                ));
                let gateway_poll_tick = Duration::from_millis(cfg.server.gateway_poll_tick_ms);
                let browser = match build_browser(&cfg) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let browser = Rc::new(browser);
                let registry = Rc::new(providers::build_registry(&cfg));
                // Warm pages + per-provider locks live in shared RefCells
                // so login commands (which run in spawn_local tasks) can
                // read them and Complete can swap a login page in as the
                // warm page. Every borrow is short (no await while a
                // borrow is held) — map entries are cloned out first.
                let pages = Rc::new(RefCell::new(ProviderPageCache::new(cfg.obscura.max_cached_provider_pages)));
                // Serializing browser-driving work bounds transient pages and V8
                // heaps while other HTTP/status work remains independently runnable.
                let operation_gate = Rc::new(tokio::sync::Mutex::new(()));
                let applied_imports: Rc<RefCell<HashMap<Provider, String>>> = Rc::new(RefCell::new(HashMap::new()));
                let locks: Rc<RefCell<HashMap<Provider, Rc<tokio::sync::Mutex<()>>>>> =
                    Rc::new(RefCell::new(HashMap::new()));
                // Login delegate UI state (see src/login.rs).
                let login_pages: Rc<RefCell<HashMap<Provider, Rc<obscura_core::Page>>>> =
                    Rc::new(RefCell::new(HashMap::new()));
                let login_meta: Rc<RefCell<HashMap<Provider, LoginMeta>>> =
                    Rc::new(RefCell::new(HashMap::new()));

                // Every enabled provider has a lock even when its page is cold.
                for pcfg in cfg.providers.iter().filter(|pcfg| pcfg.enabled) {
                    if let Some(provider) = Provider::from_name(&pcfg.name) {
                        locks.borrow_mut().insert(provider, Rc::new(tokio::sync::Mutex::new(())));
                    }
                }
                // Keep only a bounded working set; other providers open on demand.
                // A provider that another gateway version uses stays closed here (#2319).
                for pcfg in cfg.providers.iter().filter(|pcfg| pcfg.enabled && !pcfg.uses_oauth() && provider_sessions.leases().holds(&pcfg.name)).take(cfg.obscura.max_cached_provider_pages) {
                    let Some(provider) = Provider::from_name(&pcfg.name) else { continue };
                    let active = matches!(provider, Provider::ChatGPT | Provider::MetaAI);
                    let epoch = provider_sessions.execution_epoch(provider.name());
                    let publish_probe = |ready| {
                        if active {
                            if let Some(epoch) = epoch {
                                provider_sessions.record_weak_probe_if_current(provider.name(), epoch, ready);
                            }
                        } else if ready {
                            provider_sessions.record_success(provider.name());
                        } else {
                            provider_sessions.record_probe_failure(provider.name());
                        }
                    };
                    match super::browser_factory::new_provider_page(&browser, provider).await {
                        Ok(mut page) => {
                            let network_bootstrap_403 = crate::browser::network_tap::attach_provider_network_tap(&mut page, provider);
                            let session_file = match session::load_session_file(&pcfg.name) {
                                Ok(file) => file,
                                Err(error) => {
                                    // Preserve unreadable/corrupt vault material for diagnosis.
                                    // The page starts without restored credentials and must
                                    // pass the same interactive-login health check as a fresh page.
                                    tracing::warn!(
                                        provider = %pcfg.name,
                                        category = session_worker_failure_category(&error),
                                        "provider session snapshot could not be loaded; interactive login may be required"
                                    );
                                    None
                                }
                            };
                            let restore_failed = match PageSession::open(
                                &browser,
                                &mut page,
                                provider,
                                session_file.as_ref(),
                            )
                            .await
                            {
                                Ok(()) => false,
                                Err(error) => {
                                    tracing::warn!(
                                        provider = %pcfg.name,
                                        category = session_worker_failure_category(&error),
                                        "provider page session warm-up failed"
                                    );
                                    true
                                }
                            };
                            if restore_failed {
                                // Failed navigation/import is not account rejection. The
                                // cleanup admission function never executes destructive
                                // shared-jar writes for the two active providers; a future
                                // isolated stage must handle possible partial candidate
                                // writes that preceded this failure.
                                let cleanup = super::diagnostics::cleanup_failed_startup_restore(
                                    provider,
                                    || -> Result<()> {
                                        session::clear_provider_cookies(&browser, provider.name())?;
                                        let cleared = page.evaluate(
                                            "(() => { try { localStorage.clear(); return true; } catch (_) { return false; } })()"
                                        );
                                        if cleared != serde_json::Value::Bool(true) {
                                            anyhow::bail!("provider localStorage cleanup failed");
                                        }
                                        Ok(())
                                    },
                                );
                                match cleanup {
                                    Ok(false) => {
                                        publish_probe(false);
                                        tracing::warn!(
                                            provider = %pcfg.name,
                                            reason = "startup_replay_failed_unverified",
                                            "provider warm-up inconclusive; saved snapshot and browser jar retained"
                                        );
                                        continue;
                                    }
                                    Err(error) => {
                                        publish_probe(false);
                                        tracing::error!(
                                            provider = %pcfg.name,
                                            category = session_worker_failure_category(&error),
                                            "could not clear a partially restored provider session; page withheld"
                                        );
                                        continue;
                                    }
                                    Ok(true) => {}
                                }
                                publish_probe(false);
                                tracing::warn!(provider = %pcfg.name,
                                    "provider warm-up failed; page withheld and saved session retained");
                                continue;
                            } else {
                                // This URL/composer startup probe is NOT authoritative
                                // first-party account verification. Active ChatGPT/Meta AI
                                // snapshots must survive ambiguous login-page redirects;
                                // legacy deferred providers are separately tracked.
                                let verification = match registry.get(&provider) {
                                    Some(adapter) => verify_session_page(provider, &page, adapter.as_ref()),
                                    None => Err(anyhow::anyhow!("provider adapter is not registered")),
                                };
                                match verification {
                                    Ok(true) => publish_probe(true),
                                    // No chat input is inconclusive, not evidence of expiry.
                                    Ok(false) => {}
                                    Err(error) if error.downcast_ref::<ProviderSessionExpiredError>().is_some()
                                        && super::diagnostics::startup_ambiguous_failure_must_preserve_snapshot(provider) => {
                                        // A login-looking URL can be a challenge, blocked
                                        // bootstrap or route redesign, not expired owner
                                        // credentials. Never erase the encrypted snapshot
                                        // or clear this Browser's shared cookie/storage jar
                                        // from an unverified DOM observation.
                                        tracing::warn!(
                                            provider = %pcfg.name,
                                            reason = "startup_login_url_unverified",
                                            "startup login page is inconclusive; saved session retained"
                                        );
                                    }
                                    Err(error) if error.downcast_ref::<ProviderSessionExpiredError>().is_some() => {
                                        let cleanup = (|| -> Result<()> {
                                            session::clear_provider_cookies(&browser, provider.name())?;
                                            let cleared = page.evaluate(
                                                "(() => { try { localStorage.clear(); return true; } catch (_) { return false; } })()"
                                            );
                                            if cleared != serde_json::Value::Bool(true) {
                                                anyhow::bail!("provider localStorage cleanup failed");
                                            }
                                            session::delete_session_snapshot(provider.name())?;
                                            Ok(())
                                        })();
                                        if let Err(cleanup_error) = cleanup {
                                            publish_probe(false);
                                            tracing::error!(
                                                provider = %pcfg.name,
                                                category = session_worker_failure_category(&cleanup_error),
                                                "expired provider session cleanup failed; page withheld"
                                            );
                                            continue;
                                        }
                                        if let Err(_navigation_error) = page.goto(provider.login_url()).await {
                                            publish_probe(false);
                                            tracing::error!(
                                                provider = %pcfg.name,
                                                // Obscura's native error is not anyhow::Error.
                                                // This navigation path has only a fixed redacted
                                                // session-operation failure label.
                                                category = "session_operation_failed",
                                                "provider navigation after expired-session cleanup failed; page withheld"
                                            );
                                            continue;
                                        }
                                        provider_sessions.record_needs_login(provider.name());
                                        tracing::warn!(
                                            provider = %pcfg.name,
                                            "expired provider session was invalidated; interactive login required"
                                        );
                                    }
                                    Err(error) => {
                                        publish_probe(false);
                                        tracing::warn!(
                                            provider = %pcfg.name,
                                            category = session_worker_failure_category(&error),
                                            "provider session could not be verified during warm-up"
                                        );
                                    }
                                }
                            }
                            pages.borrow_mut().insert_with_bootstrap_status(provider, Rc::new(page), network_bootstrap_403);
                            if session_file.is_some() {
                                pages.borrow_mut().record_snapshot_replay(provider);
                            }
                            locks.borrow_mut().insert(provider, Rc::new(tokio::sync::Mutex::new(())));
                            tracing::info!(provider = %pcfg.name, url = provider.login_url(), "page warmed");
                        }
                        Err(e) => tracing::warn!(
                            provider = %pcfg.name,
                            category = session_worker_failure_category(&e),
                            "provider page could not be created during warm-up"
                        ),
                    }
                }
                tracing::info!("ObscuraPool warmed: {} pages", pages.borrow().len());
                worker_ready.store(true, Ordering::Release);
                let _ = ready_tx.send(Ok(()));

                // app::start_background_workers probes the current cache entry
                // under its provider lock. Do not retain startup pages in a second
                // periodic task after refresh has replaced or evicted them.

                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        Command::Shutdown { reply } => {
                            let _ = reply.send(());
                            break;
                        }
                        Command::Discover { provider, reply } => {
                            let browser = browser.clone();
                            let registry = registry.clone();
                            let operation_gate = operation_gate.clone();
                            tokio::task::spawn_local(async move {
                                let _operation = operation_gate.lock().await;
                                let res: Result<Vec<String>> = async {
                                    let adapter = registry.get(&provider).cloned()
                                        .ok_or_else(|| anyhow::anyhow!("provider not enabled"))?;
                                    let mut page = super::browser_factory::new_provider_page(&browser, provider).await?;
                                    adapter.discover_models(&mut page).await
                                }.await;
                                let _ = reply.send(res);
                            });
                        }
                        Command::Send { queued_at, provider, prompt, model, has_history, thread_url, timeout, completion_idle, provider_guard, chunks, thread_observation, correlation, worker_receipts, browser_setup } => {
                            let trace = WorkerAttemptTrace { worker_id, worker_started, command_received: Instant::now(), provider, correlation };
                            trace.record("command_received", None);
                            // A request can be cancelled while waiting in the
                            // worker command queue. Never navigate a page for
                            // an abandoned sender after that admission timeout.
                            if chunks.is_closed() {
                                trace.record("abandoned_before_dispatch", None);
                                continue;
                            }
                            trace.emit_receipt(&chunks, &worker_receipts,
                                crate::chat_backend::WorkerReceiptStage::CommandReceived, None);
                            let pages = pages.clone();
                            let operation_gate = operation_gate.clone();
                            let applied_imports = applied_imports.clone();
                            let Some(lock) = locks.borrow().get(&provider).cloned() else {
                                trace.record("page_lock_missing", None);
                                continue;
                            };
                            let Some(adapter) = registry.get(&provider).cloned() else {
                                trace.record("adapter_missing", None);
                                let _ = chunks.send(Err(anyhow::anyhow!("provider not enabled"))).await;
                                continue;
                            };
                            let operation_queue_timeout = Duration::from_secs(
                                cfg.provider(provider.name()).map(|config| config.queue_timeout_seconds).unwrap_or(30));
                            let browser_for_save = browser.clone();
                            let provider_name = provider.name().to_string();
                            let poll_tick = gateway_poll_tick;
                            let request_metrics = metrics.clone();
                            let send_session_write_tracker = session_write_tracker.clone();
                            let timing_metrics = request_metrics.clone();
                            let execution_sessions = provider_sessions.clone();
                            let execution_login_pages = login_pages.clone();
                            let warm_pages = cfg.obscura.warm_pages.clone();
                            tokio::task::spawn_local(async move {
                                let work = async move {
                                let mut setup = BrowserSetupSink::new(browser_setup);
                                use crate::metaai_timing::{Step, Timer};
                                use providers::chatgpt::attempt_diagnostics::{self as observation,Stage};
                                observation::command_queue(queued_at.elapsed());
                                if provider == Provider::MetaAI {
                                    request_metrics.record_metaai_step(Step::CommandQueue, queued_at.elapsed().as_micros().min(u64::MAX as u128) as u64);
                                }
                                // Both operation admission and the provider page lock
                                // consume one queue budget, rather than each waiting for
                                // the full configured timeout independently.
                                let queue_deadline =
                                    tokio::time::Instant::now() + operation_queue_timeout;
                                let operation_timer = Timer::start(Step::OperationGate);
                                let operation_gate_started = Instant::now();
                                let Some(operation) = send_unless_disconnected(&chunks,
                                    tokio::time::timeout_at(queue_deadline, operation_gate.lock())).await else {
                                    trace.record("operation_gate_consumer_closed", None);
                                    return;
                                };
                                drop(operation_timer);
                                setup.timing.operation_gate_ms = elapsed_ms(operation_gate_started);
                                let _operation = match operation {
                                    Ok(guard) => guard,
                                    Err(_) => { trace.record("operation_gate_deadline", None); let _ = chunks.send(Err(anyhow::Error::new(ProviderBusyError))).await; return; }
                                };
                                trace.record("operation_gate_acquired", None);
                                let page_lock_started = Instant::now();
                                let Some(page_lock) = send_unless_disconnected(
                                    &chunks,
                                    acquire_page_lock(&lock, queue_deadline),
                                ).await else {
                                    trace.record("page_lock_consumer_closed", None);
                                    return;
                                };
                                setup.timing.page_lock_ms = elapsed_ms(page_lock_started);
                                request_metrics.record_provider_page_lock_wait(
                                    &provider_name,
                                    setup.timing.page_lock_ms,
                                );
                                let _guard = match page_lock {
                                    Ok(guard) => guard,
                                    Err(error) => {
                                        trace.record("page_lock_deadline", None);
                                        let _ = chunks.send(Err(error)).await;
                                        return;
                                    }
                                };
                                trace.record("page_lock_acquired", None);
                                // A queued request may have been cancelled
                                // while another send owned the page lock.
                                if chunks.is_closed() {
                                    trace.record("consumer_closed_before_page_ensure", None);
                                    return;
                                }
                                // A cold shared-context restore can mutate the live jar
                                // before it succeeds. Conservatively rotate at admission
                                // only when that path is eligible, even if it later fails.
                                let cold_replay_eligible = matches!(provider, Provider::ChatGPT | Provider::MetaAI) && {
                                    let cache = pages.borrow();
                                    !cache.contains_key(&provider)
                                        && cache.require_cached_context_safe(provider).is_ok()
                                        && cache.require_legacy_shared_replay_safe(provider).is_ok()
                                };
                                if cold_replay_eligible && execution_sessions.begin_session_mutation(provider.name()).is_none() {
                                    let _ = chunks.send(Err(anyhow::anyhow!("provider lifecycle unavailable"))).await;
                                    return;
                                }
                                // A live interactive login page may change shared cookies
                                // between explicit actions. Do not attest an execution
                                // epoch while any such page remains in the shared Browser.
                                let execution_epoch = trace.execution_epoch(
                                    &execution_sessions, !execution_login_pages.borrow().is_empty());
                                trace.emit_receipt(&chunks, &worker_receipts,
                                    crate::chat_backend::WorkerReceiptStage::ExecutionAdmitted,
                                    execution_epoch);
                                observation::stage(Stage::PageRestore);
                                let ensure_timer = Timer::start(Step::PageEnsure);
                                let page_ensure_started = Instant::now();
                                let Some(opened) = send_unless_disconnected(&chunks,
                                    ensure_provider_page_with_policy(&browser_for_save, &pages, provider, &warm_pages)).await else {
                                    trace.record("page_ensure_consumer_closed", None);
                                    return;
                                };
                                drop(ensure_timer);
                                setup.timing.page_ensure_ms = elapsed_ms(page_ensure_started);
                                let ensure_report = match opened {
                                    Ok(report) => report,
                                    Err(error) => { trace.record("page_ensure_failed", None); let _ = chunks.send(Err(error)).await; return; }
                                };
                                let mut just_opened = ensure_report.just_opened;
                                setup.timing.pool_hit = !just_opened;
                                setup.timing.recycle_reason = ensure_report.recycle_reason;
                                setup.timing.page_age_ms = ensure_report.page_age_ms;
                                setup.timing.page_reuse_count = ensure_report.page_reuse_count;
                                trace.record(if just_opened { "page_opened" } else { "page_reused" }, None);
                                // Do not lose the last applied digest when a ChatGPT
                                // or Meta AI request reuses its original page/jar.
                                // A newly created page must never inherit that claim.
                                if !page_session::retain_applied_after_send(provider, just_opened) {
                                    applied_imports.borrow_mut().remove(&provider);
                                }
                                let mut page = match PageLease::take(&pages, provider) {
                                    Ok(page) => page,
                                    Err(error) => { let _ = chunks.send(Err(error)).await; return; }
                                };
                                if !just_opened {
                                    let probe_started = Instant::now();
                                    let probe = probe_cached_page_health(&page, provider);
                                    setup.timing.health_probe_ms = elapsed_ms(probe_started);
                                    setup.timing.health_probe = Some(probe);
                                    if probe != "ok" {
                                        trace.record("health_probe_failed", Some(page.observation_id()));
                                        page.retire_on_drop();
                                        drop(page);
                                        applied_imports.borrow_mut().remove(&provider);
                                        let reopen_started = Instant::now();
                                        let Some(reopened) = send_unless_disconnected(&chunks,
                                            ensure_provider_page_with_policy(&browser_for_save, &pages, provider, &warm_pages)).await else {
                                            trace.record("page_ensure_consumer_closed", None);
                                            return;
                                        };
                                        setup.timing.page_ensure_ms = setup.timing.page_ensure_ms.saturating_add(elapsed_ms(reopen_started));
                                        if let Err(error) = reopened {
                                            trace.record("page_ensure_failed", None);
                                            let _ = chunks.send(Err(error)).await;
                                            return;
                                        }
                                        just_opened = true;
                                        setup.timing.pool_hit = false;
                                        setup.timing.recycle_reason = Some("health_probe");
                                        setup.timing.page_age_ms = 0;
                                        setup.timing.page_reuse_count = 0;
                                        page = match PageLease::take(&pages, provider) {
                                            Ok(page) => page,
                                            Err(error) => { let _ = chunks.send(Err(error)).await; return; }
                                        };
                                    }
                                } else {
                                    setup.timing.health_probe = Some("skipped_cold");
                                }
                                setup.timing.page_id = Some(page.observation_id());
                                setup.timing.page_age_ms = page.page_age_ms();
                                setup.timing.page_reuse_count = page.reuse_count();
                                let page_id = Some(page.observation_id());
                                if provider == Provider::ChatGPT {
                                    observation::bind_page(
                                        trace.correlation,
                                        trace.worker_id,
                                        page.observation_id(),
                                        page.lease_generation(),
                                        execution_epoch,
                                        execution_sessions.clone(),
                                    );
                                }
                                let browser_owner_id = page.browser_observation_id(&browser_for_save);
                                trace.record_with_owner("page_acquired", page_id, Some(browser_owner_id));
                                trace.record_snapshot_replay(page.observation_id(), page.snapshot_replay());
                                // Reopen only a validated provider-owned thread. Otherwise return
                                // to the provider landing page to avoid cross-conversation reuse.
                                // Navigating the current page avoids leaking one tab per conversation.
                                let target_url = thread_url.as_deref().unwrap_or_else(|| provider.login_url());
                                if thread_url.is_some()
                                    && !pool_policy::provider_thread_url_is_same_origin(target_url, provider.login_url())
                                {
                                    let _ = chunks
                                        .send(Err(anyhow::anyhow!(
                                            "provider thread URL origin mismatch; refusing to navigate"
                                        )))
                                        .await;
                                    return;
                                }
                                let mut needs_navigation = (!just_opened || thread_url.is_some())
                                    && pool_policy::provider_send_requires_navigation(
                                        &page.url(),
                                        target_url,
                                        thread_url.is_some(),
                                    );
                                let pre_reset_thread_id = thread_url.is_none().then(|| {
                                    navigation::thread_id_from_url(&page.url())
                                        .or_else(|| page.last_conversation_id())
                                }).flatten();
                                setup.timing.fresh_chat = thread_url.is_none();
                                setup.timing.pre_reset_conversation_id = pre_reset_thread_id.clone();
                                if let Some(previous) = pre_reset_thread_id.as_deref() {
                                    page.remember_conversation_id(previous);
                                }
                                let transcript_turns =
                                    navigation::leftover_turn_count(&page, provider.name());
                                let reuse_capped = warm_pages.in_page_reuse_cap > 0
                                    && page.in_page_reuses() >= warm_pages.in_page_reuse_cap;
                                let page_heavy = warm_pages.max_transcript_turns > 0
                                    && transcript_turns > warm_pages.max_transcript_turns;
                                if thread_url.is_none()
                                    && !just_opened
                                    && warm_pages.in_page_new_chat_for(provider.name())
                                    && !page.turn_probe_blind()
                                    && !reuse_capped
                                    && !page_heavy
                                {
                                    let reset_started = Instant::now();
                                    let reset = navigation::try_in_page_new_chat(
                                        &mut page,
                                        adapter.as_ref(),
                                        provider.login_url(),
                                        Duration::from_millis(warm_pages.new_chat_timeout_ms),
                                    )
                                    .await;
                                    setup.timing.reset_ms = elapsed_ms(reset_started);
                                    if reset.is_ok() || reset.is_err() {
                                        let request_tag = trace
                                            .correlation
                                            .map(|c| c.request_id.to_string())
                                            .unwrap_or_else(|| "none".into());
                                        crate::browser::raw_capture::capture_structure_snapshot(
                                            &page,
                                            provider,
                                            &format!("after_new_chat:{request_tag}"),
                                        );
                                    }
                                    match reset {
                                        Ok(reset) => {
                                            setup.timing.reset_action = Some(reset.action);
                                            setup.timing.dom_cleared = reset.dom_cleared;
                                            // Wait until the client route is home and the
                                            // hydrated composer is visible again.
                                            let rebound = navigation::wait_for_home_composer(
                                                &mut page,
                                                adapter.as_ref(),
                                                Duration::from_millis(warm_pages.new_chat_timeout_ms),
                                            )
                                            .await;
                                            if rebound {
                                                setup.timing.reset_method = Some("in_page_new_chat");
                                                page.note_in_page_reuse();
                                                needs_navigation = false;
                                                trace.record("in_page_new_chat_returned", page_id);
                                            } else {
                                                setup.timing.reset_method = Some("fallback");
                                                setup.timing.reset_fallback_reason =
                                                    Some("composer_unbound");
                                                needs_navigation = true;
                                                trace.record("in_page_new_chat_fallback", page_id);
                                            }
                                        }
                                        Err(reason) => {
                                            setup.timing.reset_method = Some("fallback");
                                            setup.timing.reset_fallback_reason = Some(reason);
                                            needs_navigation = true;
                                            trace.record("in_page_new_chat_fallback", page_id);
                                        }
                                    }
                                } else if thread_url.is_some()
                                    && pool_policy::provider_thread_navigation_matches(
                                        &page.url(),
                                        target_url,
                                    )
                                {
                                    setup.timing.reset_method = Some("none");
                                }
                                if needs_navigation {
                                    if setup.timing.reset_method.is_none() {
                                        setup.timing.reset_method = Some("navigation");
                                    }
                                    observation::stage(Stage::Navigation);
                                    let _navigation_timer = Timer::start(Step::Navigation);
                                    let navigation_started = Instant::now();
                                    setup.timing.navigated = true;
                                    page.reset_in_page_reuses();
                                    page.clear_bootstrap_403_before_navigation();
                                    let mut navigation_observer = crate::metaai_timing::Navigation::new(&mut page, target_url);
                                    let Some(navigation) = send_unless_disconnected(&chunks,
                                        navigation::navigate_provider_document(navigation_observer.page(), target_url, Duration::from_secs(30))).await else {
                                        trace.record("navigation_consumer_closed", page_id);
                                        return;
                                    };
                                    drop(navigation_observer);
                                    setup.timing.navigation_ms = elapsed_ms(navigation_started);
                                    if provider == Provider::Qwen {
                                        page_session::log_qwen_navigation_probe(&page, "qwen", "request_navigation", navigation.is_ok());
                                    }
                                    if let Err(error) = navigation {
                                        trace.record("navigation_failed", page_id);
                                        // A navigation chain can end on a provider challenge
                                        // shell (#2095). Trip the same breaker as below so the
                                        // provider is not retried into the challenge.
                                        if crate::provider_guard::is_challenge_page(&page) {
                                            provider_guard.disable_provider(provider.name(), "challenge page detected; manual review required");
                                            let _ = chunks.send(Err(anyhow::Error::new(providers::ProviderChallengeError::new(provider.name())))).await;
                                            return;
                                        }
                                        let _ = chunks.send(Err(error)).await;
                                        return;
                                    }
                                    trace.record("navigation_returned", page_id);
                                } else if setup.timing.reset_method.is_none() {
                                    setup.timing.reset_method = Some("none");
                                }
                                setup.timing.post_reset_path = navigation::audit_path(&page.url());
                                let settle_started = Instant::now();
                                if let Err(error) = providers::common::check_session(provider.name(), &page) {
                                    trace.record("session_precheck_failed", page_id);
                                    let _ = chunks.send(Err(error)).await;
                                    return;
                                }
                                if crate::provider_guard::is_challenge_page(&page) {
                                    provider_guard.disable_provider(provider.name(), "challenge page detected; manual review required");
                                    let _ = chunks.send(Err(anyhow::Error::new(providers::ProviderChallengeError::new(provider.name())))).await;
                                    return;
                                }
                                // A stale session may render a sign-in form on the
                                // provider's landing URL. Check account evidence
                                // before waiting for a composer, so a failed token
                                // refresh is not misdiagnosed as selector drift.
                                if provider == Provider::ChatGPT {
                                    observation::stage(Stage::AccountReadiness);
                                    let account_started = Instant::now();
                                    let skip_account = !just_opened
                                        && page.account_check_fresh(Duration::from_secs(
                                            warm_pages.account_check_ttl_secs,
                                        ));
                                    let account = if skip_account {
                                        Ok(())
                                    } else {
                                        let Some(account) = send_unless_disconnected(&chunks,
                                            providers::chatgpt::verify_credentials(&mut page)).await else {
                                            trace.record("account_check_consumer_closed", page_id);
                                            return;
                                        };
                                        account
                                    };
                                    setup.timing.account_check_ms = elapsed_ms(account_started);
                                    if let Err(error) = account {
                                        trace.record("account_check_failed", page_id);
                                        if providers::chatgpt::live_session_rejected(&error) {
                                            // ChatGPT rejected this page's session; a newer
                                            // saved session may be waiting behind the
                                            // live-page replay guard. Retire the page and its
                                            // dead cookies so the next attempt restores the
                                            // newest saved session on a fresh page.
                                            retire_rejected_live_session(
                                                &mut page, &browser_for_save, &applied_imports,
                                                provider, !execution_login_pages.borrow().is_empty(),
                                                providers::chatgpt::live_session_rejection_reason(&error),
                                            );
                                            trace.record("rejected_live_session_retired", page_id);
                                        }
                                        let _ = chunks.send(Err(error)).await;
                                        return;
                                    }
                                    if !skip_account {
                                        page.note_account_check();
                                    }
                                    trace.record("account_check_returned", page_id);
                                }
                                // #1329: a signed-out Meta AI page is a typed session
                                // expiry, not a composer/selector failure. Absent
                                // flags are not evidence either way and continue.
                                if provider == Provider::MetaAI {
                                    let account_started = Instant::now();
                                    let signed_out = providers::metaai::metaai_account_state(&mut page)
                                        == providers::metaai::MetaAiAccountState::SignedOut;
                                    setup.timing.account_check_ms = elapsed_ms(account_started);
                                    if signed_out {
                                        trace.record("account_check_failed", page_id);
                                        let _ = chunks
                                            .send(Err(anyhow::Error::new(super::ProviderSessionExpiredError)))
                                            .await;
                                        return;
                                    }
                                    page.note_account_check();
                                }
                                // #2176: Proton opens a saved session only under its /u/<slot>/ path.
                                if provider == Provider::Lumo {
                                    if let Err(error) = providers::lumo::open_signed_in_slot(&mut page).await {
                                        trace.record("lumo_slot_open_failed", page_id);
                                        let _ = chunks.send(Err(error)).await;
                                        return;
                                    }
                                }
                                setup.timing.settle_ms = elapsed_ms(settle_started);
                                observation::stage(Stage::ComposerReady);
                                let composer_timer = Timer::start(Step::ComposerReady);
                                let composer_started = Instant::now();
                                let Some(composer) = send_unless_disconnected(&chunks,
                                    providers::common::wait_for_selector(&mut page, &adapter.effective_selectors().input_refs(), providers::common::COMPOSER_READY_TIMEOUT_MS)).await else {
                                    trace.record("composer_wait_consumer_closed", page_id);
                                    return;
                                };
                                drop(composer_timer);
                                setup.timing.composer_ready_ms = elapsed_ms(composer_started);
                                let mut composer = composer;
                                if composer.is_err()
                                    && setup.timing.reset_method == Some("in_page_new_chat")
                                {
                                    // Nothing has been typed yet. Reload the landing
                                    // page and wait for a freshly bound composer.
                                    setup.timing.reset_method = Some("fallback");
                                    setup.timing.reset_fallback_reason = Some("composer_unbound");
                                    setup.timing.navigated = true;
                                    page.clear_bootstrap_403_before_navigation();
                                    if navigation::navigate_provider_document(
                                        &mut page,
                                        target_url,
                                        Duration::from_secs(30),
                                    )
                                    .await
                                    .is_ok()
                                    {
                                        composer = providers::common::wait_for_selector(
                                            &mut page,
                                            &adapter.effective_selectors().input_refs(),
                                            providers::common::COMPOSER_READY_TIMEOUT_MS,
                                        )
                                        .await;
                                        setup.timing.post_reset_path =
                                            navigation::audit_path(&page.url());
                                    }
                                }
                                if let Err(error) = composer {
                                    trace.record("composer_wait_failed", page_id);
                                    // #2278: keep the page as it was when the wait
                                    // gave up (only when raw capture is enabled).
                                    crate::browser::raw_capture::capture_dom_snapshot(
                                        &page,
                                        provider,
                                        "composer_wait_failed",
                                    );
                                    let classified = report_composer_preflight_failure(
                                        provider.name(),
                                        &page,
                                        page.observed_bootstrap_403(),
                                        &adapter.effective_selectors().input_refs(),
                                        error,
                                    );
                                    if classified
                                        .downcast_ref::<providers::ProviderChallengeError>()
                                        .is_some()
                                    {
                                        provider_guard.disable_provider(
                                            provider.name(),
                                            "challenge page detected; manual review required",
                                        );
                                    }
                                    let _ = chunks.send(Err(classified)).await;
                                    return;
                                }
                                trace.record("composer_wait_returned", page_id);
                                let ready = if thread_url.is_some() {
                                    provider_thread_navigation_ready(&page.url(), target_url, &page, adapter.as_ref())
                                } else {
                                    provider_landing_navigation_ready(&page.url(), target_url, &page, adapter.as_ref())
                                };
                                if !ready {
                                    let reason = if thread_url.is_none()
                                        && !pool_policy::landing_is_not_previous_thread(adapter.name(), &page.url()) {
                                        "provider landing redirected to an existing conversation; refusing cross-thread send"
                                    } else {
                                        "provider composer unavailable after navigation"
                                    };
                                    let _ = chunks.send(Err(anyhow::anyhow!(reason))).await;
                                    return;
                                }
                                // Login/session-expiry detection (Go concept,
                                // Rust form — Rust v1 had none): fail with a
                                // distinct session_expired error so the API
                                // can report it and the router can skip
                                // this provider.
                                if chunks.is_closed() { return; }
                                if let Err(e) = providers::common::check_session(provider.name(), &page) {
                                    let _ = chunks.send(Err(e)).await;
                                    return;
                                }
                                // Model selection (Go's biggest functional
                                // lead; Rust v1 never had it): new
                                // conversations only, before typing.
                                // Failure fails the attempt so the router
                                // can try the next provider.
                                if !has_history {
                                    observation::stage(Stage::ModelSelection);
                                    let _model_timer = Timer::start(Step::ModelSelection);
                                    let Some(model_selection) = send_unless_disconnected(
                                        &chunks,
                                        adapter.select_model(&mut page, &model),
                                    ).await else {
                                        trace.record("model_selection_consumer_closed", page_id);
                                        return;
                                    };
                                    if let Err(e) = model_selection {
                                        trace.record("model_selection_failed", page_id);
                                        let _ = chunks.send(Err(e)).await;
                                        return;
                                    }
                                    trace.record("model_selection_returned", page_id);
                                }
                                // A disconnected client must not start a send
                                // or generate a new saved provider session.
                                if chunks.is_closed() { return; }

                                let request_tag = trace
                                    .correlation
                                    .map(|c| c.request_id.to_string())
                                    .unwrap_or_else(|| "none".into());
                                crate::browser::raw_capture::capture_structure_snapshot(
                                    &page,
                                    provider,
                                    &format!("before_submit:{request_tag}"),
                                );
                                let mut leftover_turns =
                                    navigation::leftover_turn_count(&page, provider.name());
                                let (_, leftover_by_selector) =
                                    navigation::leftover_turn_counts(&page, provider.name());
                                setup.timing.pre_submit_leftover_turns = leftover_turns;
                                setup.timing.pre_submit_leftover_by_selector =
                                    Some(leftover_by_selector);
                                // Isolation is fail-closed: leftover turns after an
                                // in-page reset mean the previous conversation is
                                // still mounted. Fall back to a full navigation
                                // before typing or sending.
                                if setup.timing.fresh_chat
                                    && setup.timing.reset_method == Some("in_page_new_chat")
                                    && leftover_turns > 0
                                {
                                    setup.timing.reset_method = Some("fallback");
                                    setup.timing.reset_fallback_reason = Some("prior_turn");
                                    setup.timing.navigated = true;
                                    page.reset_in_page_reuses();
                                    page.clear_bootstrap_403_before_navigation();
                                    let Some(navigation) = send_unless_disconnected(
                                        &chunks,
                                        navigation::navigate_provider_document(
                                            &mut page,
                                            target_url,
                                            Duration::from_secs(30),
                                        ),
                                    )
                                    .await
                                    else {
                                        trace.record("navigation_consumer_closed", page_id);
                                        return;
                                    };
                                    if let Err(error) = navigation {
                                        trace.record("navigation_failed", page_id);
                                        let _ = chunks.send(Err(error)).await;
                                        return;
                                    }
                                    let Some(composer) = send_unless_disconnected(
                                        &chunks,
                                        providers::common::wait_for_selector(
                                            &mut page,
                                            &adapter.effective_selectors().input_refs(),
                                            providers::common::COMPOSER_READY_TIMEOUT_MS,
                                        ),
                                    )
                                    .await
                                    else {
                                        trace.record("composer_wait_consumer_closed", page_id);
                                        return;
                                    };
                                    if let Err(error) = composer {
                                        trace.record("composer_wait_failed", page_id);
                                        let _ = chunks.send(Err(error)).await;
                                        return;
                                    }
                                    leftover_turns =
                                        navigation::leftover_turn_count(&page, provider.name());
                                    let (_, leftover_by_selector) =
                                        navigation::leftover_turn_counts(&page, provider.name());
                                    setup.timing.pre_submit_leftover_turns = leftover_turns;
                                    setup.timing.pre_submit_leftover_by_selector =
                                        Some(leftover_by_selector);
                                    setup.timing.post_reset_path =
                                        navigation::audit_path(&page.url());
                                    if leftover_turns > 0 {
                                        page.retire_on_drop();
                                        let _ = chunks
                                            .send(Err(anyhow::anyhow!(
                                                "fresh chat still shows prior conversation turns after navigation"
                                            )))
                                            .await;
                                        return;
                                    }
                                    trace.record("in_page_new_chat_fallback", page_id);
                                }
                                if setup.timing.fresh_chat
                                    && setup.timing.reset_method == Some("in_page_new_chat")
                                {
                                    navigation::arm_conversation_gate(
                                        &page,
                                        pre_reset_thread_id.as_deref(),
                                        warm_pages.in_page_rewrite_new_conversation,
                                    );
                                }

                                // Observe completion while forwarding chunks. Only a
                                // successful done chunk triggers a session snapshot;
                                // expired/failed sends must never persist stale state.
                                let initial_url = page.url();
                                let terminal_chunks = chunks.clone();
                                let (save_tx, save_rx) = mpsc::channel::<Result<ProviderChunk>>(32);
                                // Forward and send within the same worker task.
                                // Receiver closure cancels the operation even if
                                // the forwarder already consumed its terminal.
                                let cancel_adapter = adapter.clone();
                                let mut terminal_url = None;
                                let mut observed_conversation_id = None;
                                trace.record("send_select_entered", page_id);
                                // ChatGPT can keep native SSE/WS resources alive after a
                                // failed or cancelled send. Fence the exact leased Page
                                // before entering the future, including task-drop paths.
                                // Successful terminal delivery is the only reuse permit.
                                if provider == Provider::ChatGPT {
                                    page.retire_on_drop();
                                }
                                // Register only on this exact leased page, before
                                // driving the send. The native op captures the token
                                // at its first poll and requires the matching page callback.
                                let dispatch_token = (provider == Provider::ChatGPT
                                    && crate::browser::network_tap::provider_network_tap_enabled(provider))
                                    .then(|| uuid::Uuid::new_v4().as_u128());
                                let dispatch_callback = dispatch_token.map(|token| {
                                    observation::native_dispatch_token(token);
                                    page.on_request(Arc::new(move |_| {
                                        obscura_js::ops::claim_native_receipt_dispatch(token);
                                    }))
                                });
                                let (cancelled, terminal) = obscura_js::ops::with_native_receipt_attempt(
                                    dispatch_token,
                                    run_send_and_forward(
                                    &terminal_chunks,
                                    save_rx,
                                    providers::run_send_with_terminal_url(
                                        adapter,
                                        &mut page,
                                        prompt,
                                        timeout,
                                        poll_tick,
                                        providers::ProviderSendPolicy {
                                            completion_idle,
                                            provider_guard,
                                            metrics: request_metrics.clone(),
                                            request_id: trace
                                                .correlation
                                                .map(|c| c.request_id.to_string()),
                                            pre_reset_thread_id: pre_reset_thread_id.clone(),
                                            reset_landing_url: (setup.timing.reset_method
                                                == Some("in_page_new_chat"))
                                            .then(|| provider.login_url().to_owned()),
                                        },
                                        save_tx,
                                        &mut terminal_url,
                                        &mut observed_conversation_id,
                                    ),
                                )).await;
                                if let Some(callback) = dispatch_callback {
                                    page.off_request(callback);
                                }
                                trace.record("forwarder_returned", page_id);
                                if cancelled {
                                    observation::consumer_cancelled();
                                    trace.record("backend_receiver_closed", page_id);
                                    // A handler timeout closes the receiver: the
                                    // #1864 hang ends here, not at no_terminal.
                                    if provider == Provider::ChatGPT || provider == Provider::Lumo {
                                        crate::browser::raw_capture::capture_dom_snapshot(
                                            &page,
                                            provider,
                                            "backend_receiver_closed",
                                        );
                                    }
                                    if provider == Provider::Lumo {
                                        page_session::log_qwen_navigation_probe(&page, "lumo", "backend_receiver_closed", false);
                                    }
                                    cancel_adapter.cancel_generation(&page);
                                    trace.record("cancel_hook_returned", page_id);
                                    providers::common::drive_page(&mut page, Duration::from_millis(100)).await;
                                    trace.record("cancel_drive_returned", page_id);
                                    return;
                                }
                                trace.record("send_loop_returned", page_id);
                                let gate_meta = navigation::conversation_gate_metadata(&page);
                                setup.timing.request_endpoint = gate_meta
                                    .get("endpoint")
                                    .and_then(|value| value.as_str())
                                    .map(str::to_owned);
                                setup.timing.request_previous_id_present = gate_meta
                                    .get("previousIdPresent")
                                    .and_then(|value| value.as_bool())
                                    .unwrap_or(false);
                                let post_submit_id = observed_conversation_id
                                    .clone()
                                    .or_else(|| {
                                        gate_meta
                                            .get("responseConversationId")
                                            .and_then(|value| value.as_str())
                                            .filter(|id| !id.is_empty())
                                            .map(str::to_owned)
                                    })
                                    .or_else(|| navigation::thread_id_from_url(&page.url()))
                                    .or_else(|| {
                                        page.evaluate("location.pathname")
                                            .as_str()
                                            .and_then(|path| {
                                                navigation::thread_id_from_url(&format!(
                                                    "https://{}{path}",
                                                    match provider {
                                                        Provider::Gemini => "gemini.google.com",
                                                        Provider::MetaAI => "www.meta.ai",
                                                        Provider::Lumo => "lumo.proton.me",
                                                        _ => "chatgpt.com",
                                                    }
                                                ))
                                            })
                                    });
                                setup.timing.post_submit_conversation_id = post_submit_id.clone();
                                let (user_turns, assistant_turns) =
                                    navigation::response_turn_counts(&page, provider.name());
                                setup.timing.post_response_user_turns = user_turns;
                                setup.timing.post_response_assistant_turns = assistant_turns;
                                page.note_turn_probe(user_turns, assistant_turns);
                                let earlier = page.seen_conversation_ids().to_vec();
                                let (blocked, saw_send, request_new, rewritten) =
                                    navigation::conversation_gate_result(&page);
                                setup.timing.leak_blocked = blocked;
                                setup.timing.request_rewritten = rewritten;
                                setup.timing.request_new_conversation = saw_send && request_new && !blocked;
                                let send_meta = navigation::conversation_gate_metadata(&page);
                                if !send_meta.is_null() {
                                    crate::browser::raw_capture::capture_send_metadata(
                                        provider,
                                        &send_meta,
                                    );
                                }
                                setup.timing.page_leak = blocked
                                    || navigation::page_leak_detected(
                                        setup.timing.fresh_chat,
                                        &earlier,
                                        post_submit_id.as_deref(),
                                        user_turns,
                                    );
                                if let Some(id) = post_submit_id.as_deref() {
                                    page.remember_conversation_id(id);
                                }
                                if pre_reset_thread_id.as_deref().is_some_and(|previous| {
                                    navigation::thread_id_from_url(&page.url()).as_deref()
                                        == Some(previous)
                                }) || setup.timing.page_leak
                                {
                                    setup.timing.leak_suspected = true;
                                    setup.timing.page_leak = true;
                                    page.retire_on_drop();
                                    trace.record("leak_suspected", page_id);
                                }
                                setup.finish();
                                // Save only after the send loop has finished and while
                                // this provider's page lock is still held. A cancelled send
                                // returns above without persisting a partial session.
                                if setup.timing.leak_suspected {
                                    if terminal.is_some() {
                                        let _ = chunks
                                            .send(Err(anyhow::anyhow!("leak_suspected")))
                                            .await;
                                    }
                                    return;
                                }
                                if let Some(terminal) = terminal {
                                    // Capture before the terminal event is visible to HTTP, while
                                    // the original attempt still owns the worker page lock.
                                    let current_url = page.url();
                                    if let Some(proof) = terminal_url.as_deref().and_then(|sample| {
                                        if !pool_policy::provider_thread_navigation_matches(&current_url, sample) {
                                            return None;
                                        }
                                        completed_thread_observation(
                                            provider, thread_url.as_deref(), &initial_url, sample,
                                        )
                                    }) {
                                        let _ = thread_observation.send(proof);
                                    }
                                    if terminal_chunks.send(Ok(terminal)).await.is_err() {
                                        trace.record("terminal_receiver_closed", page_id);
                                        return;
                                    }
                                    trace.record("terminal_forwarded", page_id);
                                    if provider == Provider::ChatGPT {
                                        page.permit_reuse();
                                    }
                                    observation::stage(Stage::SessionSnapshot);
                                    let _snapshot_timer = Timer::start(Step::SessionSnapshot);
                                    // A promoted private Page must persist cookies from
                                    // its own Browser, not the legacy shared worker jar.
                                    // Legacy pages intentionally retain the old fallback.
                                    let session_browser =
                                        page.browser_for_session_save(&browser_for_save);
                                    match session::save_session_if_changed(
                                        &session_browser,
                                        &page,
                                        &provider_name,
                                        &send_session_write_tracker,
                                    ).await {
                                        Ok(session::SessionSaveOutcome::DeferredRateLimited)
                                            if matches!(provider_name.as_str(), "chatgpt" | "metaai") =>
                                        {
                                            trace.record("snapshot_save_deferred", page_id);
                                            // The reply completed, but a rotated
                                            // credential snapshot is not durable.
                                            // Never log the cookie or fingerprint.
                                            tracing::warn!(
                                                provider = %provider_name,
                                                category = "session_snapshot_changed_write_deferred",
                                                "rotated session snapshot is not yet durable"
                                            );
                                        }
                                        Err(error) => {
                                            trace.record("snapshot_save_failed", page_id);
                                            tracing::warn!(
                                                provider = %provider_name,
                                                category = session_worker_failure_category(&error),
                                                "rotated session snapshot failed"
                                            );
                                        }
                                        Ok(session::SessionSaveOutcome::Unchanged) => {
                                            trace.record("snapshot_save_unchanged", page_id);
                                        }
                                        Ok(session::SessionSaveOutcome::Persisted) => {
                                            trace.record("snapshot_save_persisted", page_id);
                                        }
                                        Ok(session::SessionSaveOutcome::DeferredRateLimited) => {}
                                    }
                                } else {
                                    trace.record("no_terminal_observed", page_id);
                                    if provider == Provider::ChatGPT {
                                        crate::browser::raw_capture::capture_dom_snapshot(
                                            &page,
                                            provider,
                                            "no_terminal_observed",
                                        );
                                    }
                                    if saves_session_after_failed_attempt(provider) {
                                        let session_browser =
                                            page.browser_for_session_save(&browser_for_save);
                                        match session::save_session_if_changed(
                                            &session_browser,
                                            &page,
                                            &provider_name,
                                            &send_session_write_tracker,
                                        ).await {
                                            Ok(session::SessionSaveOutcome::Persisted) => {
                                                trace.record("failed_attempt_snapshot_persisted", page_id);
                                            }
                                            Ok(_) => {
                                                trace.record("failed_attempt_snapshot_not_persisted", page_id);
                                            }
                                            Err(error) => {
                                                trace.record("failed_attempt_snapshot_failed", page_id);
                                                tracing::warn!(
                                                    provider = %provider_name,
                                                    category = session_worker_failure_category(&error),
                                                    "rotated session snapshot after a failed attempt failed"
                                                );
                                            }
                                        }
                                    }
                                }
                                };
                                if provider == Provider::MetaAI {
                                    crate::metaai_timing::scope(timing_metrics, work).await;
                                } else if provider == Provider::ChatGPT {
                                    providers::chatgpt::attempt_diagnostics::scope(timing_metrics,work).await;
                                } else { work.await; }
                                // The inner future has returned, so its owned page
                                // lease and lock guards have been dropped. Remote
                                // termination and successful page restoration are separate.
                                trace.record("local_work_returned", None);
                            });
                        }
                        Command::SetPage { provider, open, reply } => {
                            let browser = browser.clone();
                            let pages = pages.clone();
                            let operation_gate = operation_gate.clone();
                            let applied_imports = applied_imports.clone();
                            let lock = locks.borrow().get(&provider).cloned();
                            tokio::task::spawn_local(async move {
                                let result = async {
                                    // Not a browser provider here: no page to open or close.
                                    let Some(lock) = lock else { return Ok(()) };
                                    let _operation = operation_gate.lock().await;
                                    let _page = lock.lock().await;
                                    if open {
                                        ensure_provider_page(&browser, &pages, provider).await?;
                                    } else {
                                        // As when the page cache evicts it. The next use reads
                                        // the session that the other version saved last.
                                        applied_imports.borrow_mut().remove(&provider);
                                        pages.borrow_mut().remove(&provider);
                                    }
                                    Ok(())
                                }.await;
                                let _ = reply.send(result);
                            });
                        }
                        Command::CurrentUrl { provider, reply } => {
                            let pages = pages.clone();
                            let lock = locks.borrow().get(&provider).cloned();
                            tokio::task::spawn_local(async move {
                                let result = if let Some(lock) = lock {
                                    let _guard = lock.lock().await;
                                    pages.borrow().get(&provider).map(|page| page.url())
                                        .ok_or_else(|| anyhow::anyhow!("provider page is cold"))
                                } else { Err(anyhow::anyhow!("provider is not enabled")) };
                                let _ = reply.send(result);
                            });
                        }
                        Command::VerifySession { provider, mut reply } => {
                            let pages = pages.clone();
                            let locks = locks.clone();
                            let registry = registry.clone();
                            let operation_gate = operation_gate.clone();
                            let login_pages = login_pages.clone();
                            let provider_sessions = provider_sessions.clone();
                            tokio::task::spawn_local(async move {
                                let result: Result<bool> = async {
                                    let lock = locks.borrow().get(&provider).cloned()
                                        .ok_or_else(|| anyhow::anyhow!("provider page lock missing"))?;
                                    let adapter = registry.get(&provider).cloned()
                                        .ok_or_else(|| anyhow::anyhow!("provider not enabled"))?;
                                    let observe = || {
                                        let Some(page) = pages.borrow().get(&provider).cloned() else {
                                            return Ok(false);
                                        };
                                        verify_session_page(provider, &page, adapter.as_ref())
                                    };
                                    if matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
                                        owned_readiness_probe(
                                            &provider_sessions, provider, &operation_gate, &lock,
                                            &mut reply, || !login_pages.borrow().is_empty(), observe,
                                        ).await
                                    } else {
                                        let _guard = lock.lock().await;
                                        observe()
                                    }
                                }.await;
                                let _ = reply.send(result);
                            });
                        }
                        Command::VerifyFirstPartyAccount { provider, mut reply } => {
                            let pages = pages.clone();
                            let locks = locks.clone();
                            let operation_gate = operation_gate.clone();
                            let login_pages = login_pages.clone();
                            let provider_sessions = provider_sessions.clone();
                            tokio::task::spawn_local(async move {
                                if reply.is_closed() { return; }
                                let result = if !matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
                                    FirstPartyAccountObservation {
                                        verdict: FirstPartyAccountVerdict::Unsupported,
                                        epoch: None,
                                    }
                                } else {
                                    let lock = locks.borrow().get(&provider).cloned();
                                    if let Some(lock) = lock {
                                        owned_account_probe(
                                            &provider_sessions, provider, &operation_gate, &lock,
                                            &mut reply, || !login_pages.borrow().is_empty(),
                                            || async {
                                                // Lease is restored when observation ends or is
                                                // cooperatively cancelled; no vault/state writes.
                                                let mut page = match PageLease::take(&pages, provider) {
                                                    Ok(page) => page,
                                                    Err(_) => return FirstPartyAccountVerdict::Unknown,
                                                };
                                                verify_existing_first_party_page(provider, &mut page).await
                                            },
                                        ).await
                                    } else {
                                        FirstPartyAccountObservation {
                                            verdict: FirstPartyAccountVerdict::Unknown,
                                            epoch: None,
                                        }
                                    }
                                };
                                let _ = reply.send(Ok(result));
                            });
                        }
                        Command::TestAdapter { provider, reply } => {
                            let browser = browser.clone();
                            let cfg = cfg.clone();
                            let registry = registry.clone();
                            let adapter_session_write_tracker = session_write_tracker.clone();
                            let operation_gate = operation_gate.clone();
                            tokio::task::spawn_local(async move {
                                let _operation = operation_gate.lock().await;
                                let mut report = TestAdapterReport::default();
                                let finish = |report: TestAdapterReport| {
                                    let _ = reply.send(Ok(report));
                                };
                                let Some(adapter) = registry.get(&provider).cloned() else {
                                    report.errors.push("provider not enabled".to_string());
                                    finish(report);
                                    return;
                                };
                                let isolated = test_adapter_uses_disposable_browser(provider);
                                // Fail closed on missing/unreadable saved credentials
                                // BEFORE opening a candidate page, bridge or network.
                                // Deferred provider behavior remains unchanged.
                                let session_file = match session::load_session_file(provider.name()) {
                                    Ok(file) => file,
                                    Err(error) => {
                                        record_test_adapter_error(&mut report, TestAdapterErrorPhase::SessionFileLoad, &error);
                                        if isolated {
                                            finish(report);
                                            return;
                                        }
                                        None
                                    }
                                };
                                if isolated && session_file.is_none() {
                                    report.errors.push("session_snapshot_missing".to_owned());
                                    finish(report);
                                    return;
                                }
                                // A new Page on a shared Browser is NOT an isolated
                                // context in the pinned Obscura engine. For the
                                // active providers, stage the test on a separate
                                // nonpersistent Browser, and keep both owners in
                                // this worker-local task through the entire probe.
                                let browser = match test_adapter_browser(&cfg, &browser, provider) {
                                    Ok(candidate) => candidate,
                                    Err(error) => {
                                        record_test_adapter_error(&mut report, TestAdapterErrorPhase::OpenPage, &error);
                                        finish(report);
                                        return;
                                    }
                                };
                                let mut page = match super::browser_factory::new_provider_page(&browser, provider).await {
                                    Ok(p) => p,
                                    Err(error) => {
                                        record_test_adapter_error(&mut report, TestAdapterErrorPhase::OpenPage, &error);
                                        finish(report);
                                        return;
                                    }
                                };
                                crate::browser::network_tap::attach_provider_network_tap(&mut page, provider);
                                if !record_test_adapter_restore_result(
                                    &mut report,
                                    "session restore failed",
                                    PageSession::open(
                                        &browser,
                                        &mut page,
                                        provider,
                                        session_file.as_ref(),
                                    )
                                    .await,
                                ) {
                                    finish(report);
                                    return;
                                }
                                providers::common::drive_page(&mut page, Duration::from_millis(1200)).await;
                                // Classify the landed page without exposing prompts,
                                // thread ids, account tokens or cookie values.
                                report.page = Some(sanitize_page_location(provider, &page.url()).to_owned());
                                report.restored_cookie_count =
                                    Some(session::provider_cookie_count(&browser, provider.name()));
                                // Phase 0 — session check.
                                if providers::common::is_login_page(&page) {
                                    report.errors.push("session expired: re-login required before running --test-adapter".to_string());
                                    finish(report);
                                    return;
                                }
                                report.session_ok = true;
                                // Selector probe over the full Rust v1
                                // arrays (snapshot, not Go's 5s waits —
                                // obscura query_selector is instant).
                                let effective = adapter.effective_selectors();
                                let inputs = effective.input_refs();
                                let sends = effective.send_refs();
                                let responses = effective.response_refs();
                                let sets: [(&str, &[&str]); 3] = [
                                    ("input", &inputs),
                                    ("send", &sends),
                                    ("response", &responses),
                                ];
                                report.probe = redact_test_adapter_probe(
                                    providers::common::probe_selector_groups(&page, &sets),
                                );
                                report.input_controls = diagnostic_input_controls(&page);
                                // Phase 1 — input (20s, Go's budget).
                                let input_sel = match providers::common::wait_for_selector(&mut page, sets[0].1, 20000).await {
                                    Ok(()) => diagnostic_input_selector(&page, sets[0].1).unwrap_or(sets[0].1[0]),
                                    Err(error) => {
                                        report.input_controls = diagnostic_input_controls(&page);
                                        record_test_adapter_error(&mut report, TestAdapterErrorPhase::InputSelector, &error);
                                        finish(report);
                                        return;
                                    }
                                };
                                report.input_found = true;
                                // Phase 2 — dummy prompt (Go RunAdapterTest).
                                const DUMMY: &str = "chat-gateway selector test — please reply with the word OK";
                                let input_result =
                                    providers::common::human_type_shared_with_provider(&page, &[input_sel], DUMMY, Some(provider.name())).await;
                                if let Err(error) = input_result {
                                    record_test_adapter_error(&mut report, TestAdapterErrorPhase::InputType, &error);
                                    finish(report);
                                    return;
                                }
                                providers::common::drive_page(&mut page, Duration::from_millis(400)).await;
                                report.input_controls = diagnostic_input_controls(&page);
                                report.typed_prompt_retained =
                                    Some(diagnostic_prompt_retained(&page, input_sel, DUMMY));
                                if report.typed_prompt_retained != Some(true) {
                                    report.errors.push("input: diagnostic prompt changed before send".to_string());
                                    finish(report);
                                    return;
                                }
                                // Only fixed, known control names enter diagnostics. Do not
                                // forward arbitrary upstream labels or input values.
                                for (label, selector) in [
                                    ("Send", "button[aria-label=\"Send\"]"),
                                    ("Send prompt", "button[aria-label=\"Send prompt\"]"),
                                    ("Send message", "button[aria-label=\"Send message\"]"),
                                    ("Mobile composer Send message", "form:has(textarea#mobile-composer-prompt[name=\"prompt\"]) button[aria-label=\"Send message\"]"),
                                    ("Submit", "button[aria-label=\"Submit\"]"),
                                    ("Submit prompt", "button[aria-label=\"Submit prompt\"]"),
                                    ("send-button test id", "button[data-testid=\"send-button\"]"),
                                    ("composer-submit-button test id", "button[data-testid=\"composer-submit-button\"]"),
                                ] {
                                    if page.query_selector(selector).is_some() { report.send_controls.push(label.into()); }
                                }
                                let baseline = adapter.response_text(&page).filter(|t| !t.is_empty());
                                // Phase 3 — send button or Enter (5s).
                                match providers::common::click_send_or_enter(&mut page, sets[1].1, input_sel, 5000).await {
                                    Ok(clicked) => report.send_clicked = clicked,
                                    Err(error) => {
                                        record_test_adapter_error(&mut report, TestAdapterErrorPhase::Send, &error);
                                        finish(report);
                                        return;
                                    }
                                }
                                // Phase 4 — up to 45s (Go) for a response
                                // token differing from baseline. Go drains
                                // a mutation-observer queue; obscura
                                // exposes no observer hook, so snapshot
                                // polling (the run_send technique) is the
                                // engine equivalent.
                                providers::common::drive_page(&mut page, Duration::from_millis(1500)).await;
                                let deadline = std::time::Instant::now() + Duration::from_secs(45);
                                while std::time::Instant::now() < deadline {
                                    if let Some(t) = adapter.response_text(&page) {
                                        if !t.is_empty() && Some(&t) != baseline.as_ref() {
                                            report.response_token = true;
                                            break;
                                        }
                                    }
                                    providers::common::drive_page(&mut page, Duration::from_millis(300)).await;
                                }
                                if !report.response_token {
                                    report.errors.push("response: no token within 45s".to_string());
                                } else if !isolated {
                                    // Legacy/deferred provider behavior unchanged.
                                    if let Err(error) =
                                        session::save_session_if_changed(&browser, &page, provider.name(), &adapter_session_write_tracker).await
                                    {
                                        tracing::warn!(provider = provider.name(), category = session_worker_failure_category(&error), "probe session snapshot failed");
                                    }
                                }
                                // An active-provider synthetic diagnostic must
                                // never rewrite the encrypted owner's snapshot.
                                finish(report);
                            });
                        }
                        Command::RefreshSession { provider, publish_ready, mut reply } => {
                            if reply.is_closed() { continue; }
                            let operation_gate = operation_gate.clone();
                            let applied_imports = applied_imports.clone();
                            let provider_sessions = provider_sessions.clone();
                            let browser = browser.clone();
                            let pages = pages.clone();
                            let locks = locks.clone();
                            let login_pages = login_pages.clone();
                            tokio::task::spawn_local(async move {
                                let ownership = std::cell::Cell::new(None);
                                let res: Result<()> = async {
                                    // Locks are initialized before command dispatch and
                                    // remain stable for the worker's lifetime.
                                    let lock = locks.borrow().get(&provider).cloned()
                                        .ok_or_else(|| anyhow::anyhow!("provider page lock missing"))?;
                                    let Some(admission) = owned_refresh_admission(
                                        &provider_sessions, provider, &operation_gate, &lock,
                                        &mut reply, || !login_pages.borrow().is_empty(),
                                    ).await? else { return Ok(()); };
                                    let (file, verification_epoch) = begin_owned_refresh(
                                        &provider_sessions, provider, admission.epoch, &ownership, || {
                                        // RefreshSession still mutates the legacy global Browser.
                                        // A prior isolated owner may have been evicted by the
                                        // one-Page LRU; never treat cold as permission to downgrade.
                                        pages.borrow().require_legacy_shared_replay_safe(provider)?;
                                        let file = session::load_session_file(provider.name())?
                                            .ok_or_else(|| anyhow::anyhow!("imported provider session is missing"))?;
                                        // Reject malformed metadata before touching live state.
                                        session::preflight_cookie_restore(&file, provider.name())?;
                                        // Obscura pages share a cookie jar. Once a provider has a
                                        // successfully applied live page, changing the snapshot
                                        // would mutate that jar before replacement verification.
                                        // Protect its prior session/proof until isolated staging
                                        // exists. Borrowed hashes never cross an await or log.
                                        let fingerprint = session::session_activation_fingerprint(&file, session::unix_now_secs())?;
                                        page_session::guard_verified_live_replay(
                                            provider,
                                            applied_imports.borrow().get(&provider).map(String::as_str),
                                            &fingerprint,
                                            pages.borrow().contains_key(&provider),
                                            provider_sessions.has_prior_positive_account_observation(
                                                provider.name(),
                                            ),
                                        )?;
                                            let changed = applied_imports.borrow().get(&provider) != Some(&fingerprint);
                                            Ok((file, changed))
                                        },
                                    )?;
                                    let verified_credentials = RefreshExecution {
                                        _admission: admission,
                                        registry: &provider_sessions,
                                        provider,
                                        ownership: &ownership,
                                        verification_epoch,
                                        publish_ready,
                                    }.complete(
                                        &applied_imports, &file,
                                        || async {
                                    // Active ownership was rotated atomically before replay.
                                    let mut page = super::browser_factory::new_provider_page(&browser, provider).await?;
                                    // Observe script fetch failures on the restored page too.
                                    let network_bootstrap_403 = crate::browser::network_tap::attach_provider_network_tap(&mut page, provider);
                                    page.goto(provider.login_url()).await?;
                                    let storage_cleared = page.evaluate(
                                        "(()=>{try{localStorage.clear();return true;}catch(_){return false;}})()"
                                    );
                                    if !storage_cleared.as_bool().unwrap_or(false) {
                                        anyhow::bail!("provider localStorage could not be cleared");
                                    }
                                    session::clear_provider_cookies(&browser, provider.name())?;
                                    PageSession::open(&browser, &mut page, provider, Some(&file)).await?;
                                    // Validate the same imported snapshot on the new
                                    // first-party page before replacing the warm page.
                                    let proof = verify_imported_account(provider, &mut page).await?;

                                            Ok(((Rc::new(page), network_bootstrap_403), proof))
                                        },
                                        |(replacement, network_bootstrap_403)| {
                                            pages.borrow_mut().insert_with_bootstrap_status(
                                                provider, replacement, network_bootstrap_403,
                                            );
                                            pages.borrow_mut().record_snapshot_replay(provider);
                                        },
                                        || async {
                                            let mut page = PageLease::take(&pages, provider)?;
                                            verify_imported_account(provider, &mut page).await
                                        },
                                    ).await?;
                                    if verified_credentials {
                                        tracing::info!(
                                            provider = provider.name(),
                                            stage = "imported_session_first_party_account_check",
                                            outcome = "verified",
                                            "imported provider page passed read-only session verification"
                                        );
                                    }
                                    Ok(())
                                }.await;
                                if let Err(error) = &res {
                                    publish_refresh_failure(&provider_sessions, provider, ownership.get(), error);
                                }
                                let _ = reply.send(res);
                            });
                        }
                        Command::UnlinkSession { provider, reply } => {
                            let browser = browser.clone();
                            let pages = pages.clone();
                            let locks = locks.clone();
                            let login_pages = login_pages.clone();
                            let login_meta = login_meta.clone();
                            let operation_gate = operation_gate.clone();
                            let applied_imports = applied_imports.clone();
                            let provider_sessions = provider_sessions.clone();
                            tokio::task::spawn_local(async move {
                                let _operation = operation_gate.lock().await;
                                let res: Result<bool> = async {
                                    let lock = locks.borrow().get(&provider).cloned()
                                        .unwrap_or_else(|| Rc::new(tokio::sync::Mutex::new(())));
                                    let _guard = lock.lock().await;
                                    complete_owned_unlink(&provider_sessions, provider, async {
                                    let mut page = super::browser_factory::new_provider_page(&browser, provider).await?;
                                    let network_bootstrap_403 = crate::browser::network_tap::attach_provider_network_tap(&mut page, provider);
                                    page.goto(provider.login_url()).await?;
                                    let storage_cleared = page.evaluate(
                                        "(()=>{try{localStorage.clear();return true;}catch(_){return false;}})()"
                                    );
                                    if !storage_cleared.as_bool().unwrap_or(false) {
                                        anyhow::bail!("provider localStorage could not be cleared");
                                    }
                                    session::clear_provider_cookies(&browser, provider.name())?;
                                    page.goto(provider.login_url()).await?;
                                    let removed = session::delete_session_snapshot(provider.name())?;
                                    // Commit only after deletion succeeds. If this provider
                                    // ever owned a private context, drop both the prior
                                    // context and this global cleanup Page rather than
                                    // caching a shared Page that bypasses the cold fence.
                                    applied_imports.borrow_mut().remove(&provider);
                                    pages.borrow_mut().finish_unlink(
                                        provider,
                                        Rc::new(page),
                                        network_bootstrap_403,
                                    );
                                    login_pages.borrow_mut().remove(&provider);
                                    login_meta.borrow_mut().remove(&provider);
                                    Ok(removed)
                                    }).await
                                }.await;
                                let _ = reply.send(res);
                            });
                        }
                        Command::LoginStart { provider, mut reply } => {
                            let browser = browser.clone();
                            let pages = pages.clone();
                            let login_pages = login_pages.clone();
                            let login_meta = login_meta.clone();
                            let operation_gate = operation_gate.clone();
                            let provider_sessions = provider_sessions.clone();
                            tokio::task::spawn_local(async move {
                                let _operation = if matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
                                    let Some(guard) = session_mutation_permit(&mut reply, &operation_gate).await else { return; };
                                    if reply.is_closed() { return; }
                                    guard
                                } else {
                                    operation_gate.lock().await
                                };
                                // Check before any legacy global page navigation or cookie mutation.
                                if let Err(error) = require_global_login_safe(&pages, provider) {
                                    let _ = reply.send(Err(error));
                                    return;
                                }
                                sweep_login_pages(&login_pages, &login_meta);
                                // A fresh login page per start (Go used an
                                // isolated temp profile for the same
                                // reason); any previous login page for
                                // this provider is dropped. Note the
                                // browser-wide cookie jar is shared with
                                // the warm pages, so a still-valid saved
                                // session may already show as logged in.
                                login_pages.borrow_mut().remove(&provider);
                                login_meta.borrow_mut().remove(&provider);
                                let res: Result<String> = async {
                                    // Navigation can change the account before promotion.
                                    if matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
                                        provider_sessions.begin_session_mutation(provider.name())
                                            .ok_or_else(|| anyhow::anyhow!("provider lifecycle unavailable"))?;
                                    }
                                    let mut page = super::browser_factory::new_provider_page(&browser, provider).await?;
                                    page.goto(provider.login_url()).await?;
                                    let url = page.url();
                                    login_pages.borrow_mut().insert(provider, Rc::new(page));
                                    login_meta.borrow_mut().insert(provider, LoginMeta { last_seen: Instant::now() });
                                    Ok(url)
                                }.await;
                                let _ = reply.send(res);
                            });
                        }
                        Command::LoginCancel { provider, reply } => {
                            let operation_gate = operation_gate.clone();
                            let login_pages = login_pages.clone();
                            let login_meta = login_meta.clone();
                            tokio::task::spawn_local(async move {
                                cancel_pending_login_after_browser_operations(
                                    &operation_gate,
                                    &login_pages,
                                    &login_meta,
                                    provider,
                                )
                                .await;
                                let _ = reply.send(Ok(()));
                            });
                        }
                        Command::LoginComplete { provider, mut reply } => {
                            let operation_gate = operation_gate.clone();
                            let browser = browser.clone();
                            let registry = registry.clone();
                            let pages = pages.clone();
                            let locks = locks.clone();
                            let login_pages = login_pages.clone();
                            let login_meta = login_meta.clone();
                            let login_session_write_tracker = session_write_tracker.clone();
                            let applied_imports = applied_imports.clone();
                            let provider_sessions = provider_sessions.clone();
                            tokio::task::spawn_local(async move {
                                // Serialize manual login snapshot writes + Page swaps
                                // with sends, refresh, unlink and subsequent LoginStart.
                                let Some(_operation) =
                                    session_mutation_permit(&mut reply, &operation_gate).await
                                else {
                                    return;
                                };
                                if reply.is_closed() {
                                    return;
                                }
                                sweep_login_pages(&login_pages, &login_meta);
                                let res: Result<LoginCompleted> = async {
                                    let Some(login_page) = login_pages.borrow().get(&provider).cloned() else {
                                        anyhow::bail!("no active login page for {} (press Start first)", provider.name());
                                    };
                                    // Serialize with in-flight sends so
                                    // the warm-page swap below cannot race
                                    // a send already running on the old
                                    // page. A send spawned just before this
                                    // swap still uses its cloned old page
                                    // for that one attempt; later sends use
                                    // the swapped page.
                                    let lock = locks.borrow().get(&provider).cloned()
                                        .unwrap_or_else(|| Rc::new(tokio::sync::Mutex::new(())));
                                    let Some(_guard) =
                                        session_mutation_permit(&mut reply, &lock).await
                                    else {
                                        return Err(anyhow::anyhow!("login_completion_abandoned"));
                                    };
                                    // A private owner might have been admitted after
                                    // LoginStart; no old global snapshot may overwrite it.
                                    require_global_login_safe(&pages, provider)?;
                                    if crate::provider_guard::is_challenge_page(&login_page) {
                                        anyhow::bail!("provider challenge requires manual completion before saving a session");
                                    }
                                    let adapter = registry.get(&provider)
                                        .ok_or_else(|| anyhow::anyhow!("provider adapter is not registered"))?;
                                    super::diagnostics::require_login_completion_ready(
                                        verify_session_page(provider, &login_page, adapter.as_ref())
                                    )?;
                                    let warning = complete_owned_login(
                                        &provider_sessions,
                                        provider,
                                        &applied_imports,
                                        session::save_session(
                                            &browser,
                                            &login_page,
                                            provider.name(),
                                            &login_session_write_tracker,
                                        ),
                                        || {
                                            pages.borrow_mut().insert(provider, login_page.clone());
                                            login_pages.borrow_mut().remove(&provider);
                                            login_meta.borrow_mut().remove(&provider);
                                        },
                                    ).await?;
                                    Ok(LoginCompleted {
                                        session_path: session::session_path(provider.name())?,
                                        warm_swapped: true,
                                        warning,
                                    })
                                }.await;
                                let _ = reply.send(res);
                            });
                        }
                        Command::LoginStatusAll { reply } => {
                            let login_pages = login_pages.clone();
                            let login_meta = login_meta.clone();
                            let registry = registry.clone();
                            tokio::task::spawn_local(async move {
                                sweep_login_pages(&login_pages, &login_meta);
                                let mut out = vec![];
                                for (provider, page) in login_pages.borrow().iter() {
                                    let provider = *provider;
                                    let page = page.clone();
                                    out.push(login_active_info(provider, &page, &registry));
                                }
                                let _ = reply.send(out);
                            });
                        }
                        Command::LoginView { provider, reply } => {
                            let login_pages = login_pages.clone();
                            let login_meta = login_meta.clone();
                            let registry = registry.clone();
                            tokio::task::spawn_local(async move {
                                sweep_login_pages(&login_pages, &login_meta);
                                touch_login_meta(&login_meta, provider);
                                let res = match login_pages.borrow().get(&provider).cloned() {
                                    Some(page) => Ok(build_login_view(provider, &page, &registry)),
                                    None => Ok(LoginView::inactive(provider.name())),
                                };
                                let _ = reply.send(res);
                            });
                        }
                        Command::LoginAct { provider, action, mut reply } => {
                            let browser = browser.clone();
                            let login_pages = login_pages.clone();
                            let login_meta = login_meta.clone();
                            let operation_gate = operation_gate.clone();
                            let pages = pages.clone();
                            let provider_sessions = provider_sessions.clone();
                            tokio::task::spawn_local(async move {
                                // Active login actions drive the same Browser as sends.
                                // Serialize them without changing deferred-provider behavior.
                                let _operation = if matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
                                    let Some(guard) = session_mutation_permit(&mut reply, &operation_gate).await else { return; };
                                    if reply.is_closed() { return; }
                                    if let Err(error) = require_global_login_safe(&pages, provider) {
                                        let _ = reply.send(Err(error));
                                        return;
                                    }
                                    Some(guard)
                                } else {
                                    None
                                };
                                sweep_login_pages(&login_pages, &login_meta);
                                touch_login_meta(&login_meta, provider);
                                let res: Result<String> = async {
                                    // A click/type/navigation may change the shared jar
                                    // even if the subsequent action fails.
                                    if matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
                                        provider_sessions.begin_session_mutation(provider.name())
                                            .ok_or_else(|| anyhow::anyhow!("provider lifecycle unavailable"))?;
                                    }
                                    match action {
                                        LoginAction::Click { selector } => {
                                            let Some(page) = login_pages.borrow().get(&provider).cloned() else {
                                                anyhow::bail!("no active login page for {}", provider.name());
                                            };
                                            login::validate_navigation_url_for_provider(provider.name(), &page.url())?;
                                            match page.query_selector(&selector) {
                                                Some(el) => { el.click()?; Ok(format!("clicked {selector}")) }
                                                None => anyhow::bail!("no element matches {selector}"),
                                            }
                                        }
                                        LoginAction::ClickButton { index } => {
                                            let Some(page) = login_pages.borrow().get(&provider).cloned() else {
                                                anyhow::bail!("no active login page for {}", provider.name());
                                            };
                                            login::validate_navigation_url_for_provider(provider.name(), &page.url())?;
                                            let js = format!(
                                                "(function(){{ var b=document.querySelectorAll('button, [role=\"button\"]')[{}]; if(!b) return false; b.click(); return true; }})()",
                                                index
                                            );
                                            if page.evaluate(&js).as_bool() == Some(true) {
                                                Ok(format!("clicked button #{index}"))
                                            } else {
                                                anyhow::bail!("no button #{index} on the page")
                                            }
                                        }
                                        // NOTE: `text` is used only to drive
                                        // human_type and is never logged,
                                        // stored, or echoed back.
                                        LoginAction::Type { selector, text } => {
                                            let Some(page) = login_pages.borrow().get(&provider).cloned() else {
                                                anyhow::bail!("no active login page for {}", provider.name());
                                            };
                                            login::validate_navigation_url_for_provider(provider.name(), &page.url())?;
                                            providers::common::human_type(&page, &[selector.as_str()], &text).await?;
                                            Ok(format!("typed into {selector}"))
                                        }
                                        LoginAction::Enter { selector } => {
                                            let Some(page) = login_pages.borrow().get(&provider).cloned() else {
                                                anyhow::bail!("no active login page for {}", provider.name());
                                            };
                                            login::validate_navigation_url_for_provider(provider.name(), &page.url())?;
                                            providers::common::press_enter(&page, &selector)?;
                                            Ok(format!("Enter dispatched on {selector}"))
                                        }
                                        LoginAction::Navigate { url } => {
                                            // Rc<Page> cannot goto (it needs
                                            // &mut), so navigation recreates
                                            // the page. Cookies survive
                                            // (browser-wide jar); page JS
                                            // state does not — acceptable
                                            // for SSO hops, which re-drive
                                            // from the URL.
                                            login_pages.borrow_mut().remove(&provider);
                                            let mut page = super::browser_factory::new_provider_page(&browser, provider).await?;
                                            page.goto(&url).await?;
                                            let final_url = page.url();
                                            // A trusted URL may redirect elsewhere. Never leave a
                                            // redirected, untrusted page available for relay actions.
                                            if let Err(error) = login::validate_navigation_url_for_provider(provider.name(), &final_url) {
                                                anyhow::bail!("navigation redirected outside provider/SSO allowlists: {error}");
                                            }
                                            login_pages.borrow_mut().insert(provider, Rc::new(page));
                                            Ok(format!("navigated to {final_url}"))
                                        }
                                    }
                                }.await;
                                let _ = reply.send(res);
                            });
                        }
                    }
                }
            }).await;
        });
    })
}

#[cfg(test)]
mod queued_send_cancellation_tests {
    use super::*;
    use crate::chat_backend::{AttemptCorrelation, WorkerReceiptStage};

    fn receipt_trace(provider: Provider, worker_id: uuid::Uuid) -> WorkerAttemptTrace {
        WorkerAttemptTrace {
            worker_id,
            worker_started: Instant::now(),
            command_received: Instant::now(),
            provider,
            correlation: AttemptCorrelation::new(
                &uuid::Uuid::new_v4().to_string(),
                uuid::Uuid::new_v4(),
            ),
        }
    }

    #[tokio::test]
    async fn replacement_command_channel_receipts_bind_actual_consumer() {
        use std::sync::atomic::AtomicUsize;

        let spawns = Arc::new(AtomicUsize::new(0));
        let spawner: BrowserWorkerSpawner = Arc::new(
            move |_cfg, mut commands, ready, worker_ready, registry, _, _| {
                let generation = spawns.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let _ready_guard = WorkerReadyGuard(worker_ready);
                    registry.invalidate_all_credentials();
                    let worker_id = uuid::Uuid::new_v4();
                    let _ = ready.send(Ok(()));
                    while let Some(command) = commands.blocking_recv() {
                        match command {
                            Command::Send {
                                provider,
                                chunks,
                                correlation,
                                worker_receipts,
                                ..
                            } => {
                                let trace = WorkerAttemptTrace {
                                    worker_id,
                                    worker_started: Instant::now(),
                                    command_received: Instant::now(),
                                    provider,
                                    correlation,
                                };
                                trace.emit_receipt(
                                    &chunks,
                                    &worker_receipts,
                                    WorkerReceiptStage::CommandReceived,
                                    None,
                                );
                                trace.emit_receipt(
                                    &chunks,
                                    &worker_receipts,
                                    WorkerReceiptStage::ExecutionAdmitted,
                                    trace.execution_epoch(&registry, false),
                                );
                                if generation == 0 {
                                    break;
                                }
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
        );
        let config: AppConfig = serde_yaml::from_str("providers: []").unwrap();
        let pool =
            ObscuraPool::new_with_worker_spawner(Arc::new(config), Default::default(), spawner)
                .await
                .unwrap();
        pool.warm_all().await.unwrap();

        // Both logical attempts are identified before the old worker exits.
        let request_id = uuid::Uuid::new_v4().to_string();
        let first = AttemptCorrelation::new(&request_id, uuid::Uuid::new_v4()).unwrap();
        let second = AttemptCorrelation::new(&request_id, uuid::Uuid::new_v4()).unwrap();
        let (old_events, _old_thread, mut old_receipts, _old_setup) = pool
            .send_stream_correlated(
                "chatgpt",
                "synthetic".into(),
                "chatgpt".into(),
                false,
                None,
                Some(first),
            )
            .await
            .unwrap();
        let old_command = tokio::time::timeout(Duration::from_secs(6), old_receipts.recv())
            .await
            .unwrap()
            .unwrap();
        let old_admission = tokio::time::timeout(Duration::from_secs(6), old_receipts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old_command.correlation, first);
        assert_eq!(old_admission.correlation, first);
        assert_eq!(old_command.worker_id, old_admission.worker_id);
        assert!(old_admission.execution_epoch.is_some());
        assert!(
            tokio::time::timeout(Duration::from_secs(6), old_receipts.recv())
                .await
                .unwrap()
                .is_none()
        );
        drop(old_events);

        tokio::time::timeout(Duration::from_secs(6), async {
            while pool.worker_generation() == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("replacement command channel must become ready");

        let (new_events, _new_thread, mut new_receipts, _new_setup) = pool
            .send_stream_correlated(
                "chatgpt",
                "synthetic".into(),
                "chatgpt".into(),
                false,
                None,
                Some(second),
            )
            .await
            .unwrap();
        let new_command = tokio::time::timeout(Duration::from_secs(6), new_receipts.recv())
            .await
            .unwrap()
            .unwrap();
        let new_admission = tokio::time::timeout(Duration::from_secs(6), new_receipts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(new_command.correlation, second);
        assert_eq!(new_admission.correlation, second);
        assert_eq!(new_command.worker_id, new_admission.worker_id);
        assert_ne!(new_admission.worker_id, old_admission.worker_id);
        assert_ne!(new_admission.execution_epoch, old_admission.execution_epoch);
        assert_eq!(
            new_admission.execution_epoch,
            pool.provider_sessions().execution_epoch("chatgpt")
        );
        assert_eq!(old_admission.stage, WorkerReceiptStage::ExecutionAdmitted);
        assert_eq!(new_admission.stage, WorkerReceiptStage::ExecutionAdmitted);
        assert_eq!(old_command.stage, WorkerReceiptStage::CommandReceived);
        assert_eq!(new_command.stage, WorkerReceiptStage::CommandReceived);
        assert_eq!(old_command.execution_epoch, None);
        assert_eq!(new_command.execution_epoch, None);
        assert!(
            tokio::time::timeout(Duration::from_secs(6), new_receipts.recv())
                .await
                .unwrap()
                .is_none()
        );
        drop(new_events);
        tokio::time::timeout(Duration::from_secs(6), pool.shutdown())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn queued_worker_receipt_samples_epoch_after_page_lock() {
        let registry = ProviderSessionRegistry::default();
        let old_worker = uuid::Uuid::new_v4();
        let replacement = receipt_trace(Provider::ChatGPT, uuid::Uuid::new_v4());
        let before = registry.execution_epoch("chatgpt");
        let (chunks, _consumer) = mpsc::channel::<Result<ProviderChunk>>(1);
        let (receipts, mut observations) = mpsc::channel(2);
        let lock = tokio::sync::Mutex::new(());
        let held = lock.lock().await;

        replacement.emit_receipt(
            &chunks,
            &receipts,
            WorkerReceiptStage::CommandReceived,
            None,
        );
        let command = observations.try_recv().unwrap();
        assert_ne!(command.worker_id, old_worker);
        assert_eq!(command.worker_id, replacement.worker_id);
        assert_eq!(command.execution_epoch, None);

        let (admitted, ()) = tokio::join!(
            biased;
            async {
                let guard = send_unless_disconnected(
                    &chunks,
                    acquire_page_lock(
                        &lock,
                        tokio::time::Instant::now() + Duration::from_secs(2),
                    ),
                )
                .await
                .unwrap()
                .unwrap();
                replacement.emit_receipt(
                    &chunks,
                    &receipts,
                    WorkerReceiptStage::ExecutionAdmitted,
                    replacement.execution_epoch(&registry, false),
                );
                drop(guard);
                observations.try_recv().unwrap()
            },
            async {
                registry.rotate_execution_epoch("chatgpt");
                drop(held);
            }
        );
        assert_eq!(admitted.correlation, command.correlation);
        assert_eq!(admitted.worker_id, command.worker_id);
        assert_eq!(admitted.stage, WorkerReceiptStage::ExecutionAdmitted);
        assert_ne!(admitted.execution_epoch, before);
        assert_eq!(
            admitted.execution_epoch,
            registry.execution_epoch("chatgpt")
        );
        assert_eq!(replacement.execution_epoch(&registry, true), None);
    }

    #[tokio::test]
    async fn cancelled_queued_worker_never_emits_execution_receipt() {
        let worker = receipt_trace(Provider::ChatGPT, uuid::Uuid::new_v4());
        let registry = ProviderSessionRegistry::default();
        let (chunks, consumer) = mpsc::channel::<Result<ProviderChunk>>(1);
        let (receipts, mut observations) = mpsc::channel(2);
        let lock = tokio::sync::Mutex::new(());
        let held = lock.lock().await;

        worker.emit_receipt(
            &chunks,
            &receipts,
            WorkerReceiptStage::CommandReceived,
            None,
        );
        let command = observations.try_recv().unwrap();
        assert_eq!(command.stage, WorkerReceiptStage::CommandReceived);

        let (admitted, ()) = tokio::join!(
            biased;
            async {
                let admission = send_unless_disconnected(
                    &chunks,
                    acquire_page_lock(
                        &lock,
                        tokio::time::Instant::now() + Duration::from_secs(2),
                    ),
                )
                .await;
                if let Some(Ok(_guard)) = admission {
                    worker.emit_receipt(
                        &chunks,
                        &receipts,
                        WorkerReceiptStage::ExecutionAdmitted,
                        worker.execution_epoch(&registry, false),
                    );
                    true
                } else {
                    false
                }
            },
            async {
                drop(consumer);
            }
        );
        assert!(!admitted);
        assert!(observations.try_recv().is_err());
        drop(held);
    }

    #[test]
    fn receipt_emitter_ignores_abandoned_or_deferred_commands() {
        let (chunks, consumer) = mpsc::channel::<Result<ProviderChunk>>(1);
        let (receipts, mut observations) = mpsc::channel(2);
        let worker = receipt_trace(Provider::ChatGPT, uuid::Uuid::new_v4());
        let deferred = receipt_trace(Provider::Claude, worker.worker_id);
        deferred.emit_receipt(
            &chunks,
            &receipts,
            WorkerReceiptStage::CommandReceived,
            None,
        );
        assert!(observations.try_recv().is_err());
        drop(consumer);
        worker.emit_receipt(
            &chunks,
            &receipts,
            WorkerReceiptStage::CommandReceived,
            None,
        );
        worker.emit_receipt(
            &chunks,
            &receipts,
            WorkerReceiptStage::ExecutionAdmitted,
            None,
        );
        assert!(observations.try_recv().is_err());
    }

    #[tokio::test]
    async fn already_disconnected_consumer_prevents_any_queued_side_effect() {
        let (tx, rx) = mpsc::channel::<Result<ProviderChunk>>(1);
        drop(rx);
        let ran = std::cell::Cell::new(false);
        let output = send_unless_disconnected(&tx, async {
            ran.set(true);
            7
        })
        .await;
        assert_eq!(output, None);
        assert!(
            !ran.get(),
            "abandoned command must not execute its operation"
        );
    }

    #[tokio::test]
    async fn disconnect_interrupts_in_progress_provider_wait() {
        let (tx, rx) = mpsc::channel::<Result<ProviderChunk>>(1);
        let (started_tx, started_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            send_unless_disconnected(&tx, async {
                let _ = started_tx.send(());
                std::future::pending::<()>().await
            })
            .await
        });
        started_rx.await.unwrap();
        drop(rx);
        let output = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("disconnection must cancel a blocked provider operation")
            .unwrap();
        assert_eq!(output, None);
    }

    #[tokio::test]
    async fn terminal_buffered_then_disconnect_cancels_pending_send() {
        let (chunks, receiver) = mpsc::channel::<Result<ProviderChunk>>(1);
        let (source_tx, source_rx) = mpsc::channel(1);
        let (sent_tx, sent_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            run_send_and_forward(&chunks, source_rx, async move {
                source_tx
                    .send(Ok(ProviderChunk {
                        content: "terminal".to_owned(),
                        done: true,
                        provider_tool_calls: 0,
                    }))
                    .await
                    .unwrap();
                // The source receiver is gone: the forwarder has already
                // consumed Done and returned before the HTTP disconnect.
                source_tx.closed().await;
                let _ = sent_tx.send(());
                std::future::pending::<()>().await;
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), sent_rx)
            .await
            .expect("forwarder must consume the terminal")
            .unwrap();
        drop(receiver);
        let (cancelled, _) = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("terminal must not detach cancellation from the send")
            .unwrap();
        assert!(cancelled);
    }

    #[tokio::test]
    async fn joined_forwarder_exits_when_consumer_closes_under_backpressure() {
        let (chunks, mut receiver) = mpsc::channel::<Result<ProviderChunk>>(1);
        let (source_tx, source_rx) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            run_send_and_forward(&chunks, source_rx, async move {
                for _ in 0..8 {
                    if source_tx
                        .send(Ok(ProviderChunk {
                            content: "partial".to_owned(),
                            done: false,
                            provider_tool_calls: 0,
                        }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .await
        });
        assert!(receiver.recv().await.unwrap().is_ok());
        drop(receiver);
        let (cancelled, terminal) = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("backpressured send and forwarder must both return")
            .unwrap();
        assert!(cancelled);
        assert!(terminal.is_none());
    }

    #[tokio::test]
    async fn busy_provider_page_lock_has_bounded_wait_and_recovers() {
        let lock = tokio::sync::Mutex::new(());
        let held = lock.lock().await;
        let error = acquire_page_lock(
            &lock,
            tokio::time::Instant::now() + Duration::from_millis(10),
        )
        .await
        .unwrap_err();
        assert!(error.downcast_ref::<ProviderBusyError>().is_some());
        drop(held);
        assert!(acquire_page_lock(
            &lock,
            tokio::time::Instant::now() + Duration::from_millis(50),
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn expired_shared_queue_deadline_rejects_second_page_lock_wait() {
        let lock = tokio::sync::Mutex::new(());
        let held = lock.lock().await;
        // The operation-gate stage may have consumed the queue budget before
        // page-lock admission. Do not grant another full queue timeout.
        let expired = tokio::time::Instant::now() - Duration::from_millis(1);
        let error = acquire_page_lock(&lock, expired).await.unwrap_err();
        assert!(error.downcast_ref::<ProviderBusyError>().is_some());
        drop(held);
    }

    #[tokio::test]
    async fn connected_consumer_allows_provider_operation() {
        let (tx, _rx) = mpsc::channel::<Result<ProviderChunk>>(1);
        let output = send_unless_disconnected(&tx, async { 7 }).await;
        assert_eq!(output, Some(7));
    }
}

#[cfg(test)]
mod login_cancel_gate_tests {
    use super::*;

    #[tokio::test]
    async fn cancel_waits_for_inflight_save_and_preserves_another_providers_login_page() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        browser
            .cookies()
            .set("SID=global-fixture; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        let chat_page = Rc::new(browser.new_page().await.unwrap());
        let weak = Rc::downgrade(&chat_page);
        let meta_page = Rc::new(browser.new_page().await.unwrap());
        let login_pages = Rc::new(RefCell::new(HashMap::from([
            (Provider::ChatGPT, chat_page),
            (Provider::MetaAI, meta_page),
        ])));
        let login_meta = Rc::new(RefCell::new(HashMap::from([
            (
                Provider::ChatGPT,
                LoginMeta {
                    last_seen: Instant::now(),
                },
            ),
            (
                Provider::MetaAI,
                LoginMeta {
                    last_seen: Instant::now(),
                },
            ),
        ])));
        let gate = tokio::sync::Mutex::new(());
        let completing_save = gate.lock().await;
        let cancel = cancel_pending_login_after_browser_operations(
            &gate,
            &login_pages,
            &login_meta,
            Provider::ChatGPT,
        );
        tokio::pin!(cancel);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut cancel)
            .await
            .is_err());
        assert!(login_pages.borrow().contains_key(&Provider::ChatGPT));
        assert!(login_meta.borrow().contains_key(&Provider::ChatGPT));
        drop(completing_save);
        tokio::time::timeout(Duration::from_secs(1), cancel)
            .await
            .unwrap();
        assert!(weak.upgrade().is_none(), "abandoned Page owner must drop");
        assert!(!login_pages.borrow().contains_key(&Provider::ChatGPT));
        assert!(!login_meta.borrow().contains_key(&Provider::ChatGPT));
        assert!(login_pages.borrow().contains_key(&Provider::MetaAI));
        assert!(login_meta.borrow().contains_key(&Provider::MetaAI));
        assert_eq!(browser.cookies().get_all()[0].value, "global-fixture");
    }

    #[tokio::test]
    async fn explicit_cancel_cleanup_still_commits_after_response_disconnects() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let login_page = Rc::new(browser.new_page().await.unwrap());
        let login_pages = Rc::new(RefCell::new(HashMap::from([(
            Provider::ChatGPT,
            login_page,
        )])));
        let login_meta = Rc::new(RefCell::new(HashMap::from([(
            Provider::ChatGPT,
            LoginMeta {
                last_seen: Instant::now(),
            },
        )])));
        let gate = tokio::sync::Mutex::new(());
        let active_login_complete = gate.lock().await;
        let (reply, receiver) = oneshot::channel::<Result<()>>();
        drop(receiver);
        // Cancellation is an explicit owner cleanup operation, unlike an
        // abandoned LoginComplete request. It is still committed after gate.
        let cancel = async {
            cancel_pending_login_after_browser_operations(
                &gate,
                &login_pages,
                &login_meta,
                Provider::ChatGPT,
            )
            .await;
            let _ = reply.send(Ok(()));
        };
        tokio::pin!(cancel);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut cancel)
            .await
            .is_err());
        assert!(login_pages.borrow().contains_key(&Provider::ChatGPT));
        drop(active_login_complete);
        tokio::time::timeout(Duration::from_secs(1), cancel)
            .await
            .unwrap();
        assert!(!login_pages.borrow().contains_key(&Provider::ChatGPT));
        assert!(!login_meta.borrow().contains_key(&Provider::ChatGPT));
    }
}

#[cfg(test)]
mod owned_account_probe_tests {
    use super::*;

    #[tokio::test]
    async fn account_probe_fences_both_positive_and_negative_observations() {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        for verdict in [
            FirstPartyAccountVerdict::Verified,
            FirstPartyAccountVerdict::ExplicitUnauthenticated,
        ] {
            let (mut reply, _receiver) = oneshot::channel();
            let observed = owned_account_probe(
                &registry,
                Provider::ChatGPT,
                &global,
                &page,
                &mut reply,
                || false,
                || async { verdict },
            )
            .await;
            assert_eq!(observed.current_verdict(&registry, "chatgpt"), verdict);
            assert_eq!(
                observed.current_verdict(&registry, "metaai"),
                FirstPartyAccountVerdict::Unknown
            );
            registry.reset_for_retry("chatgpt").unwrap();
            assert_eq!(
                observed.current_verdict(&registry, "chatgpt"),
                FirstPartyAccountVerdict::Unknown
            );
            let (mut reply, _receiver) = oneshot::channel();
            let stale = owned_account_probe(
                &registry,
                Provider::ChatGPT,
                &global,
                &page,
                &mut reply,
                || false,
                || async {
                    registry.record_unlinked("chatgpt");
                    verdict
                },
            )
            .await;
            assert_eq!(stale.verdict, FirstPartyAccountVerdict::Unknown);
        }
        assert!(!registry.credentials_verified("chatgpt"));
    }

    #[tokio::test]
    async fn account_probe_skips_pending_login_and_abandoned_request() {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        let (mut reply, _receiver) = oneshot::channel();
        let observed = owned_account_probe(
            &registry,
            Provider::ChatGPT,
            &global,
            &page,
            &mut reply,
            || true,
            || async { panic!("pending login must suppress account check") },
        )
        .await;
        assert_eq!(observed.verdict, FirstPartyAccountVerdict::Unknown);
        let held = global.lock().await;
        let (mut reply, receiver) = oneshot::channel();
        let probe = owned_account_probe(
            &registry,
            Provider::ChatGPT,
            &global,
            &page,
            &mut reply,
            || false,
            || async { panic!("abandoned account check must not observe") },
        );
        tokio::pin!(probe);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut probe)
            .await
            .is_err());
        drop(receiver);
        assert_eq!(probe.await.verdict, FirstPartyAccountVerdict::Unknown);
        drop(held);
    }

    #[tokio::test]
    async fn account_probe_releases_both_gates_on_inflight_disconnect() {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        let (mut reply, receiver) = oneshot::channel();
        let entered = std::cell::Cell::new(false);
        let probe = owned_account_probe(
            &registry,
            Provider::ChatGPT,
            &global,
            &page,
            &mut reply,
            || false,
            || async {
                entered.set(true);
                std::future::pending::<FirstPartyAccountVerdict>().await
            },
        );
        tokio::pin!(probe);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut probe)
            .await
            .is_err());
        assert!(entered.get());
        assert!(global.try_lock().is_err());
        assert!(page.try_lock().is_err());
        drop(receiver);
        assert_eq!(probe.await.verdict, FirstPartyAccountVerdict::Unknown);
        assert!(global.try_lock().is_ok());
        assert!(page.try_lock().is_ok());
    }

    #[test]
    fn worker_restart_invalidates_both_account_verdicts() {
        let registry = ProviderSessionRegistry::default();
        let epoch = registry.execution_epoch("chatgpt");
        registry.invalidate_all_credentials();
        for verdict in [
            FirstPartyAccountVerdict::Verified,
            FirstPartyAccountVerdict::ExplicitUnauthenticated,
        ] {
            let observation = FirstPartyAccountObservation { verdict, epoch };
            assert_eq!(
                observation.current_verdict(&registry, "chatgpt"),
                FirstPartyAccountVerdict::Unknown
            );
        }
    }

    #[test]
    fn account_verdict_without_actual_epoch_is_inconclusive() {
        let registry = ProviderSessionRegistry::default();
        for verdict in [
            FirstPartyAccountVerdict::Verified,
            FirstPartyAccountVerdict::ExplicitUnauthenticated,
        ] {
            let observed = FirstPartyAccountObservation {
                verdict,
                epoch: None,
            };
            assert_eq!(
                observed.current_verdict(&registry, "chatgpt"),
                FirstPartyAccountVerdict::Unknown
            );
        }
    }
}

#[cfg(test)]
mod owned_interactive_mutation_tests {
    use super::*;
    use crate::provider_state::ProviderSessionState;

    #[tokio::test]
    async fn failed_login_save_preserves_digest_and_does_not_promote() {
        let registry = ProviderSessionRegistry::default();
        let proof = registry.begin_credential_verification("chatgpt").unwrap();
        assert!(registry.record_credentials_verified("chatgpt", proof));
        registry.record_needs_login("chatgpt");
        let applied = RefCell::new(HashMap::from([(Provider::ChatGPT, "old".to_owned())]));
        let result = complete_owned_login(
            &registry,
            Provider::ChatGPT,
            &applied,
            async { Err::<(), _>(anyhow::anyhow!("private save failure")) },
            || panic!("failed save cannot promote"),
        )
        .await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "login_session_snapshot_save_failed"
        );
        assert_eq!(applied.borrow().get(&Provider::ChatGPT).unwrap(), "old");
        assert_eq!(
            registry.status("chatgpt").state,
            ProviderSessionState::NeedsLogin
        );
        assert!(!registry.credentials_verified("chatgpt"));
    }

    #[tokio::test]
    async fn committed_login_publishes_only_for_current_epoch() {
        for stale in [false, true] {
            let registry = ProviderSessionRegistry::default();
            let applied = RefCell::new(HashMap::from([
                (Provider::ChatGPT, "old".to_owned()),
                (Provider::MetaAI, "other".to_owned()),
            ]));
            let promoted = std::cell::Cell::new(false);
            let warning = complete_owned_login(
                &registry,
                Provider::ChatGPT,
                &applied,
                async {
                    if stale {
                        registry.reset_for_retry("chatgpt").unwrap();
                    }
                    Ok(())
                },
                || {
                    assert!(!applied.borrow().contains_key(&Provider::ChatGPT));
                    assert_eq!(
                        registry.status("chatgpt").state,
                        ProviderSessionState::Unknown
                    );
                    promoted.set(true);
                },
            )
            .await
            .unwrap();
            assert!(promoted.get());
            assert_eq!(warning.is_some(), stale);
            assert_eq!(applied.borrow().get(&Provider::MetaAI).unwrap(), "other");
            assert_eq!(
                registry.status("chatgpt").state,
                if stale {
                    ProviderSessionState::Unknown
                } else {
                    ProviderSessionState::Ready
                }
            );
            assert!(!registry.credentials_verified("chatgpt"));
        }
    }

    #[tokio::test]
    async fn unlink_publishes_after_cleanup_even_if_response_is_abandoned() {
        let registry = ProviderSessionRegistry::default();
        let proof = registry.begin_credential_verification("chatgpt").unwrap();
        assert!(registry.record_credentials_verified("chatgpt", proof));
        registry.record_success("chatgpt");
        let original = registry.execution_epoch("chatgpt").unwrap();
        let other = registry.execution_epoch("metaai");
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        let _operation = global.lock().await;
        let _page = page.lock().await;
        let (reply, receiver) = oneshot::channel::<Result<bool>>();
        let result = complete_owned_unlink(&registry, Provider::ChatGPT, async {
            assert!(!registry.credentials_verified("chatgpt"));
            assert!(registry.has_prior_positive_account_observation("chatgpt"));
            assert_eq!(
                registry.status("chatgpt").state,
                ProviderSessionState::Ready
            );
            drop(receiver);
            Ok(true)
        })
        .await;
        assert!(reply.send(result).is_err());
        assert_eq!(
            registry.status("chatgpt").state,
            ProviderSessionState::NeedsLogin
        );
        assert!(!registry.has_prior_positive_account_observation("chatgpt"));
        assert!(!registry.record_health_if_current("chatgpt", original, Ok(())));
        assert_eq!(registry.execution_epoch("metaai"), other);
        assert!(global.try_lock().is_err());
        assert!(page.try_lock().is_err());
    }

    #[tokio::test]
    async fn failed_unlink_preserves_replay_latch_without_positive_proof() {
        let registry = ProviderSessionRegistry::default();
        let proof = registry.begin_credential_verification("chatgpt").unwrap();
        assert!(registry.record_credentials_verified("chatgpt", proof));
        registry.record_success("chatgpt");
        let result = complete_owned_unlink(&registry, Provider::ChatGPT, async {
            Err(anyhow::anyhow!("synthetic cleanup failure"))
        })
        .await;
        assert!(result.is_err());
        assert!(!registry.credentials_verified("chatgpt"));
        assert!(registry.has_prior_positive_account_observation("chatgpt"));
        assert_eq!(
            registry.status("chatgpt").state,
            ProviderSessionState::Ready
        );
    }
}

#[cfg(test)]
mod owned_readiness_probe_tests {
    use super::*;
    use crate::provider_state::ProviderSessionState;

    #[tokio::test]
    async fn queued_probe_samples_epoch_only_after_both_gates() {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        let held = page.lock().await;
        let (mut reply, _receiver) = oneshot::channel();
        let probe = owned_readiness_probe(
            &registry,
            Provider::ChatGPT,
            &global,
            &page,
            &mut reply,
            || false,
            || Ok(true),
        );
        tokio::pin!(probe);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut probe)
            .await
            .is_err());
        assert!(global.try_lock().is_err());
        registry.reset_for_retry("chatgpt").unwrap();
        drop(held);
        assert!(probe.await.unwrap());
        assert_eq!(
            registry.status("chatgpt").state,
            ProviderSessionState::Ready
        );
        assert!(!registry.credentials_verified("chatgpt"));
    }

    #[tokio::test]
    async fn abandoned_or_interactive_probe_never_observes_or_publishes() {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        let held = global.lock().await;
        let (mut reply, receiver) = oneshot::channel();
        let probe = owned_readiness_probe(
            &registry,
            Provider::ChatGPT,
            &global,
            &page,
            &mut reply,
            || false,
            || panic!("cancelled probe must not observe"),
        );
        tokio::pin!(probe);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut probe)
            .await
            .is_err());
        drop(receiver);
        assert!(!probe.await.unwrap());
        drop(held);
        let (mut reply, _receiver) = oneshot::channel();
        assert!(!owned_readiness_probe(
            &registry,
            Provider::ChatGPT,
            &global,
            &page,
            &mut reply,
            || true,
            || panic!("interactive login must suppress observation"),
        )
        .await
        .unwrap());
        assert_eq!(
            registry.status("chatgpt").state,
            ProviderSessionState::Unknown
        );
    }

    #[tokio::test]
    async fn ambiguous_login_url_does_not_degrade_unknown() {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        for provider in [Provider::ChatGPT, Provider::MetaAI] {
            let before = registry.status(provider.name());
            let epoch = registry.execution_epoch(provider.name());
            let (mut reply, _receiver) = oneshot::channel();
            assert!(!owned_readiness_probe(
                &registry,
                provider,
                &global,
                &page,
                &mut reply,
                || false,
                || Err(anyhow::Error::new(ProviderSessionExpiredError)),
            )
            .await
            .unwrap());
            assert_eq!(registry.status(provider.name()), before);
            assert_eq!(registry.execution_epoch(provider.name()), epoch);
        }
    }

    #[tokio::test]
    async fn invalidation_during_observation_rejects_ready_and_failure() {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        for ready in [false, true] {
            let (mut reply, _receiver) = oneshot::channel();
            let observed = owned_readiness_probe(
                &registry,
                Provider::MetaAI,
                &global,
                &page,
                &mut reply,
                || false,
                || {
                    registry.record_unlinked("metaai");
                    if ready {
                        Ok(true)
                    } else {
                        Err(anyhow::Error::new(ProviderSessionExpiredError))
                    }
                },
            )
            .await
            .unwrap();
            assert!(!observed);
            assert_eq!(
                registry.status("metaai").state,
                ProviderSessionState::NeedsLogin
            );
        }
    }
}

#[cfg(test)]
mod refresh_cancellation_tests {
    use super::*;

    #[test]
    fn refresh_admission_defers_active_providers_without_invalidating_proof() {
        let registry = ProviderSessionRegistry::default();
        let proof = registry.begin_credential_verification("chatgpt").unwrap();
        assert!(registry.record_credentials_verified("chatgpt", proof));
        registry.record_success("chatgpt");
        for provider in [Provider::ChatGPT, Provider::MetaAI] {
            let before = registry.status(provider.name());
            let epoch = registry.execution_epoch(provider.name());
            assert!(refresh_admission_epoch(&registry, provider, true).is_err());
            assert_eq!(registry.execution_epoch(provider.name()), epoch);
            assert_eq!(registry.status(provider.name()), before);
            assert_eq!(
                refresh_admission_epoch(&registry, provider, false).unwrap(),
                epoch
            );
        }
        assert!(registry.credentials_verified("chatgpt"));
        assert!(registry.has_prior_positive_account_observation("chatgpt"));
        assert_eq!(
            refresh_admission_epoch(&registry, Provider::Claude, true).unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn refresh_disconnect_at_second_gate_releases_global_without_admission() {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        let held = page.lock().await;
        let (mut reply, receiver) = oneshot::channel();
        let checked = std::cell::Cell::new(false);
        let epoch = registry.execution_epoch("chatgpt");
        let pending = owned_refresh_admission(
            &registry,
            Provider::ChatGPT,
            &global,
            &page,
            &mut reply,
            || {
                checked.set(true);
                false
            },
        );
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut pending)
                .await
                .is_err()
        );
        assert!(global.try_lock().is_err());
        drop(receiver);
        assert!(pending.await.unwrap().is_none());
        assert!(!checked.get());
        assert!(global.try_lock().is_ok());
        assert_eq!(registry.execution_epoch("chatgpt"), epoch);
        drop(held);
    }

    #[tokio::test]
    async fn refresh_admission_observes_epoch_after_waiting_for_global_gate() {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        let held = global.lock().await;
        let (mut reply, _receiver) = oneshot::channel();
        let previous = registry.execution_epoch("chatgpt");
        let pending = owned_refresh_admission(
            &registry,
            Provider::ChatGPT,
            &global,
            &page,
            &mut reply,
            || false,
        );
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut pending)
                .await
                .is_err()
        );
        assert!(page.try_lock().is_ok());
        registry.invalidate_all_credentials();
        let current = registry.execution_epoch("chatgpt");
        assert_ne!(previous, current);
        drop(held);
        let admission = pending.await.unwrap().unwrap();
        assert_eq!(admission.epoch, current);
        assert!(global.try_lock().is_err());
        assert!(page.try_lock().is_err());
        drop(admission);
        assert!(global.try_lock().is_ok());
        assert!(page.try_lock().is_ok());
    }

    #[test]
    fn rejected_refresh_preflight_has_no_health_publication_owner() {
        let registry = ProviderSessionRegistry::default();
        let proof = registry.begin_credential_verification("chatgpt").unwrap();
        assert!(registry.record_credentials_verified("chatgpt", proof));
        registry.record_success("chatgpt");
        let before = registry.status("chatgpt");
        let epoch = registry.execution_epoch("chatgpt");
        let ownership = std::cell::Cell::new(None);
        let result =
            begin_owned_refresh::<()>(&registry, Provider::ChatGPT, epoch, &ownership, || {
                anyhow::bail!("synthetic snapshot preflight failure")
            });
        assert!(result.is_err());
        assert!(ownership.get().is_none());
        assert_eq!(registry.status("chatgpt"), before);
        assert_eq!(registry.execution_epoch("chatgpt"), epoch);
        assert!(registry.credentials_verified("chatgpt"));
    }

    #[test]
    fn refresh_preflight_cannot_claim_superseded_execution() {
        let registry = ProviderSessionRegistry::default();
        let admission_epoch = registry.execution_epoch("chatgpt");
        let ownership = std::cell::Cell::new(None);
        registry.invalidate_all_credentials();
        let current = registry.execution_epoch("chatgpt");
        assert_ne!(current, admission_epoch);
        let result = begin_owned_refresh(
            &registry,
            Provider::ChatGPT,
            admission_epoch,
            &ownership,
            || Ok(((), true)),
        );
        assert!(result.is_err());
        assert!(ownership.get().is_none());
        assert_eq!(registry.execution_epoch("chatgpt"), current);
    }

    #[derive(Clone, Copy)]
    enum RefreshInvalidation {
        Reset,
        Unlink,
        Restart,
    }

    async fn completion_fixture(invalidation: Option<RefreshInvalidation>, fail: bool) {
        let registry = ProviderSessionRegistry::default();
        let global = tokio::sync::Mutex::new(());
        let page = tokio::sync::Mutex::new(());
        let (mut reply, receiver) = oneshot::channel::<Result<()>>();
        let ownership = std::cell::Cell::new(None);
        let applied = RefCell::new(HashMap::from([
            (Provider::ChatGPT, "old-digest".to_owned()),
            (Provider::MetaAI, "other-digest".to_owned()),
        ]));
        let snapshot: session::SessionFile = serde_json::from_value(serde_json::json!({
            "cookies": [], "local_storage": {}, "ts": "synthetic"
        }))
        .unwrap();
        let digest =
            session::session_activation_fingerprint(&snapshot, session::unix_now_secs()).unwrap();
        let admission = owned_refresh_admission(
            &registry,
            Provider::ChatGPT,
            &global,
            &page,
            &mut reply,
            || false,
        )
        .await
        .unwrap()
        .unwrap();
        let (_, verification_epoch) = begin_owned_refresh(
            &registry,
            Provider::ChatGPT,
            admission.epoch,
            &ownership,
            || Ok(((), true)),
        )
        .unwrap();
        let execution_epoch = ownership.get().unwrap();
        let promotions = std::cell::Cell::new(0);
        let (started, observed_start) = oneshot::channel();
        let (release, finish_stage) = oneshot::channel();
        let run = RefreshExecution {
            _admission: admission,
            registry: &registry,
            provider: Provider::ChatGPT,
            ownership: &ownership,
            verification_epoch,
            publish_ready: true,
        }
        .complete(
            &applied,
            &snapshot,
            || async {
                started.send(()).unwrap();
                finish_stage.await.unwrap();
                if fail {
                    anyhow::bail!("synthetic-private-browser-error");
                }
                Ok(((), true))
            },
            |()| promotions.set(promotions.get() + 1),
            || async { panic!("changed snapshot must build a replacement") },
        );
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("stage completed before release: {result:?}"),
            started = observed_start => started.unwrap(),
        }
        assert!(global.try_lock().is_err());
        assert!(page.try_lock().is_err());
        assert_eq!(promotions.get(), 0);
        assert_eq!(
            applied.borrow().get(&Provider::ChatGPT).unwrap(),
            "old-digest"
        );

        // A disconnected reply cannot interrupt an already started stage.
        drop(receiver);
        assert!(reply.is_closed());
        if let Some(invalidation) = invalidation {
            match invalidation {
                RefreshInvalidation::Reset => {
                    registry.reset_for_retry("chatgpt").unwrap();
                }
                RefreshInvalidation::Unlink => registry.record_unlinked("chatgpt"),
                RefreshInvalidation::Restart => registry.invalidate_all_credentials(),
            }
            assert_ne!(registry.execution_epoch("chatgpt"), Some(execution_epoch));
            // A newer successful observation must survive either old outcome.
            if !matches!(invalidation, RefreshInvalidation::Unlink) {
                let proof = registry.begin_credential_verification("chatgpt").unwrap();
                assert!(registry.record_credentials_verified("chatgpt", proof));
                registry.record_success("chatgpt");
            }
        }
        let before = registry.status("chatgpt");
        let before_epoch = registry.execution_epoch("chatgpt");
        let before_proof = registry.credentials_verified("chatgpt");
        release.send(()).unwrap();
        let result = run.await;
        if let Err(error) = &result {
            publish_refresh_failure(&registry, Provider::ChatGPT, ownership.get(), error);
        }
        assert!(global.try_lock().is_ok());
        assert!(page.try_lock().is_ok());
        assert_eq!(
            applied.borrow().get(&Provider::MetaAI).unwrap(),
            "other-digest"
        );

        if fail {
            assert!(result.is_err());
            assert_eq!(promotions.get(), 0);
            assert_eq!(
                applied.borrow().get(&Provider::ChatGPT).unwrap(),
                "old-digest"
            );
        } else {
            assert_eq!(promotions.get(), 1);
            assert_eq!(applied.borrow().get(&Provider::ChatGPT).unwrap(), &digest);
            if invalidation.is_none() {
                assert!(result.unwrap());
                assert!(registry.credentials_verified("chatgpt"));
                assert_eq!(
                    registry.status("chatgpt").state,
                    crate::provider_state::ProviderSessionState::Ready
                );
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "session refresh ownership changed"
                );
                assert!(ownership.get().is_none());
            }
        }
        if invalidation.is_some() {
            assert_eq!(registry.status("chatgpt"), before);
            assert_eq!(registry.execution_epoch("chatgpt"), before_epoch);
            assert_eq!(registry.credentials_verified("chatgpt"), before_proof);
        } else if fail {
            let status = registry.status("chatgpt");
            assert_eq!(
                status.state,
                crate::provider_state::ProviderSessionState::Degraded
            );
            assert!(!format!("{status:?}").contains("synthetic-private-browser-error"));
        }
    }

    #[tokio::test]
    async fn disconnected_started_refresh_completes_and_promotes_once() {
        completion_fixture(None, false).await;
    }

    #[tokio::test]
    async fn stale_refresh_completion_does_not_publish_newer_readiness() {
        for invalidation in [
            RefreshInvalidation::Reset,
            RefreshInvalidation::Unlink,
            RefreshInvalidation::Restart,
        ] {
            completion_fixture(Some(invalidation), false).await;
        }
    }

    #[tokio::test]
    async fn failed_refresh_never_promotes_and_stale_failure_cannot_publish() {
        completion_fixture(None, true).await;
        for invalidation in [
            RefreshInvalidation::Reset,
            RefreshInvalidation::Unlink,
            RefreshInvalidation::Restart,
        ] {
            completion_fixture(Some(invalidation), true).await;
        }
    }

    #[tokio::test]
    async fn disconnected_refresh_does_not_acquire_an_available_lock() {
        let (mut tx, rx) = oneshot::channel::<Result<()>>();
        drop(rx);
        let lock = tokio::sync::Mutex::new(());
        assert!(session_mutation_permit(&mut tx, &lock).await.is_none());
    }

    #[tokio::test]
    async fn queued_refresh_disconnects_without_waiting_for_busy_provider() {
        let lock = Rc::new(tokio::sync::Mutex::new(()));
        let held = lock.lock().await;
        let (mut tx, rx) = oneshot::channel::<Result<()>>();
        let waiting = session_mutation_permit(&mut tx, &lock);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        drop(rx);
        assert!(tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .is_none());
        drop(held);
        assert!(lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn connected_refresh_can_activate_after_current_operation_finishes() {
        let lock = tokio::sync::Mutex::new(());
        let held = lock.lock().await;
        let (mut tx, _rx) = oneshot::channel::<Result<()>>();
        let waiting = session_mutation_permit(&mut tx, &lock);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        drop(held);
        assert!(waiting.await.is_some());
    }

    #[tokio::test]
    async fn login_complete_waits_for_shared_global_gate_before_provider_lock() {
        let operation_gate = tokio::sync::Mutex::new(());
        let provider_lock = tokio::sync::Mutex::new(());
        // Models a refresh/unlink with exclusive rights over the shared jar.
        let active_refresh = operation_gate.lock().await;
        let (mut reply, _rx) = oneshot::channel::<Result<LoginCompleted>>();
        let complete = async {
            let _operation = session_mutation_permit(&mut reply, &operation_gate)
                .await
                .expect("receiver is connected");
            let _provider = provider_lock.lock().await;
            true
        };
        tokio::pin!(complete);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut complete)
                .await
                .is_err()
        );
        // Cannot prematurely claim the provider lock while waiting for the
        // global Browser gate, preserving global -> provider lock ordering.
        assert!(provider_lock.try_lock().is_ok());
        drop(active_refresh);
        assert!(tokio::time::timeout(Duration::from_secs(1), complete)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn abandoned_login_complete_cannot_reopen_snapshot_after_unlink() {
        let operation_gate = tokio::sync::Mutex::new(());
        let active_unlink = operation_gate.lock().await;
        let (mut reply, rx) = oneshot::channel::<Result<LoginCompleted>>();
        let waiting = session_mutation_permit(&mut reply, &operation_gate);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        // The caller went away before a prior unlink finished. The pending
        // completion cannot acquire the gate after that unlink has committed.
        drop(rx);
        assert!(tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .is_none());
        drop(active_unlink);
        assert!(operation_gate.try_lock().is_ok());
    }

    #[tokio::test]
    async fn shared_gate_serializes_cross_provider_login_and_refresh() {
        let global = tokio::sync::Mutex::new(());
        let provider_a = tokio::sync::Mutex::new(());
        let provider_b = tokio::sync::Mutex::new(());
        let held_a = provider_a.lock().await;
        let (mut complete_reply, _receiver) = oneshot::channel::<Result<LoginCompleted>>();
        let complete = async {
            let _operation = session_mutation_permit(&mut complete_reply, &global)
                .await
                .unwrap();
            let _guard = provider_b.lock().await;
            true
        };
        tokio::pin!(complete);
        // A provider-A lock alone must not prevent provider B's commit:
        // only the global gate covers both providers' shared cookie jar.
        assert!(tokio::time::timeout(Duration::from_secs(1), complete)
            .await
            .unwrap());
        drop(held_a);
        assert!(global.try_lock().is_ok());
    }
}
