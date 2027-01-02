//! Embedded browser construction with existing storage and stealth defaults.
use crate::{config::AppConfig, session};
use anyhow::{anyhow, bail, Result};
use std::{rc::Rc, time::Duration};

pub(super) fn build_browser(cfg: &AppConfig) -> Result<obscura_core::Browser> {
    build_browser_with_storage(cfg, true)
}

/// Create a *separate* pinned Obscura Browser for a future candidate replay.
/// The published Browser::new_page() shares one BrowserContext cookie jar,
/// localStorage and IndexedDB with every other page on that Browser. A second
/// Browser (without storage_dir) owns fresh independent context state instead.
/// This factory does not import cookies, navigate or promote the candidate;
/// the live worker still owns the existing persistent Browser until #1385.
#[allow(dead_code)] // The staged-activation caller is a separate, gated issue (#1385).
pub(super) fn build_disposable_browser(cfg: &AppConfig) -> Result<obscura_core::Browser> {
    build_browser_with_storage(cfg, false)
}

fn build_browser_with_storage(cfg: &AppConfig, persistent: bool) -> Result<obscura_core::Browser> {
    let mut builder = obscura_core::Browser::builder().stealth(cfg.obscura.stealth);
    if let Some(user_agent) = cfg
        .obscura
        .user_agent
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        builder = builder.user_agent(user_agent.to_owned());
    }
    // Never pass either the explicit Obscura directory or the legacy Chrome
    // profile fallback to an isolated staging Browser. Even a failed candidate
    // must not read or write the live user's profile or cookie persistence.
    if persistent {
        let storage = cfg
            .obscura
            .storage_dir
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if cfg.server.chrome_profile_dir.is_empty() {
                    None
                } else {
                    Some(cfg.server.chrome_profile_dir.clone())
                }
            });
        if let Some(dir) = storage {
            builder = builder.storage_dir(shard_storage_dir(cfg, std::path::Path::new(&dir)));
        }
    }
    Ok(builder.build()?)
}

/// Each browser worker shard (#1912) saves its whole cookie jar and
/// localStorage on its own; two shards on one directory would overwrite each
/// other's `cookies.json`. A dedicated shard therefore owns
/// `<dir>/shards/<provider>`, seeded once from `<dir>` so it starts from the
/// same persisted state. The shared shard keeps `<dir>` itself.
fn shard_storage_dir(cfg: &AppConfig, dir: &std::path::Path) -> std::path::PathBuf {
    let label = super::shard_label(cfg);
    if label == super::SHARED_SHARD {
        return dir.to_path_buf();
    }
    let shard_dir = dir.join("shards").join(&label);
    if !shard_dir.exists() {
        if let Err(error) = seed_shard_storage(dir, &shard_dir) {
            tracing::warn!(shard = %label, %error, "browser shard storage seed failed; starting empty");
        }
    }
    shard_dir
}

fn seed_shard_storage(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    let cookies = from.join("cookies.json");
    if cookies.is_file() {
        std::fs::copy(&cookies, to.join("cookies.json"))?;
    }
    let local = from.join("localStorage");
    if local.is_dir() {
        let target = to.join("localStorage");
        std::fs::create_dir_all(&target)?;
        for entry in std::fs::read_dir(&local)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                std::fs::copy(entry.path(), target.join(entry.file_name()))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod shard_storage_tests {
    use super::*;

    #[test]
    fn dedicated_shard_gets_a_seeded_private_directory_and_shared_keeps_the_root() {
        let root_dir = std::env::temp_dir().join(format!(
            "chat-gateway-shard-storage-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root_dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = Cleanup(root_dir);
        std::fs::write(root.0.as_path().join("cookies.json"), "[]").unwrap();
        std::fs::create_dir_all(root.0.as_path().join("localStorage")).unwrap();
        std::fs::write(root.0.as_path().join("localStorage/origin.json"), "{}").unwrap();
        let dedicated: AppConfig = serde_yaml::from_str("providers:\n  - name: chatgpt\n").unwrap();
        let shared: AppConfig = serde_yaml::from_str("providers:\n  - name: manus\n").unwrap();

        assert_eq!(
            shard_storage_dir(&shared, root.0.as_path()),
            root.0.as_path()
        );
        let shard = shard_storage_dir(&dedicated, root.0.as_path());
        assert_eq!(shard, root.0.as_path().join("shards/chatgpt"));
        assert_eq!(
            std::fs::read_to_string(shard.join("cookies.json")).unwrap(),
            "[]"
        );
        assert!(shard.join("localStorage/origin.json").is_file());

        // Seeded once: later shared-root changes never overwrite the shard.
        std::fs::write(root.0.as_path().join("cookies.json"), "[1]").unwrap();
        let again = shard_storage_dir(&dedicated, root.0.as_path());
        assert_eq!(
            std::fs::read_to_string(again.join("cookies.json")).unwrap(),
            "[]"
        );
    }
}

/// Own a disposable candidate's page and cookie/context owner together.
/// The pinned V8-backed Page is !Send, so the pair must stay on the browser
/// worker's LocalSet. Field order drops the Page (and its bridge) first,
/// before the Browser and its independent cookie/localStorage context.
/// This is a staging *primitive*, never proof of imported account readiness.
#[must_use]
#[allow(dead_code)] // Production admission/atomic promotion is tracked in #1385.
pub(super) struct DisposableProviderStage {
    page: obscura_core::Page,
    browser: Rc<obscura_core::Browser>,
}

#[allow(dead_code)] // Only future gated RefreshSession can use these borrows.
impl DisposableProviderStage {
    pub(super) fn browser(&self) -> &obscura_core::Browser {
        &self.browser
    }

    pub(super) fn page_mut(&mut self) -> &mut obscura_core::Page {
        &mut self.page
    }

    /// Transfer ownership of the verified candidate as a single unit only
    /// after the production generation/consent gate in #1463 succeeds.
    pub(super) fn into_owned_parts(self) -> (obscura_core::Page, Rc<obscura_core::Browser>) {
        (self.page, self.browser)
    }
}

/// Allocate a new provider page only after the independent, nonpersistent
/// context exists. No navigation, credential import or side effects on the
/// live Browser occur. Do not promote only `page` without `browser`.
#[allow(dead_code)]
pub(super) async fn new_disposable_provider_stage(
    cfg: &AppConfig,
    provider: crate::providers::Provider,
) -> Result<DisposableProviderStage> {
    let browser = Rc::new(build_disposable_browser(cfg)?);
    let page = new_provider_page(&browser, provider).await?;
    Ok(DisposableProviderStage { page, browser })
}

/// Prepare a saved snapshot **only in a private, no-disk Browser**. This has
/// no reference to the live Browser, cached Page, auth registry or vault writer,
/// so a failed cookie setter, page navigation or cancellation cannot mutate
/// live credentials. Returned Page/browser is an unverified candidate, NEVER
/// a verified account or an authorization to promote it into production.
#[allow(dead_code)] // The generation-fenced RefreshSession caller is #1463.
pub(super) async fn stage_provider_saved_snapshot(
    cfg: &AppConfig,
    provider: crate::providers::Provider,
    snapshot: &session::SessionFile,
) -> Result<DisposableProviderStage> {
    if !matches!(
        provider,
        crate::providers::Provider::ChatGPT | crate::providers::Provider::MetaAI
    ) {
        bail!("candidate_provider_not_in_recovery_scope");
    }
    // An entirely empty snapshot has nothing to replay into a fresh Browser.
    // Do not misinterpret a subsequent anonymous page load as credential reuse.
    // Storage-only candidate material remains allowed but never proves login.
    if snapshot.cookies.is_empty() && snapshot.local_storage.is_empty() {
        bail!("candidate_snapshot_no_material");
    }
    // Keep source-owned validation before *any* Page allocation or navigation.
    // Discard untrusted error Display; this boundary never logs cookie metadata.
    session::preflight_cookie_restore(snapshot, provider.name()).map_err(|error| {
        if error
            .downcast_ref::<session::ProviderSnapshotNoApplicableMaterialError>()
            .is_some()
        {
            // The direct replay fence must not collapse the established
            // staged-candidate no-material verdict into malformed metadata.
            anyhow!("candidate_snapshot_no_applicable_provider_material")
        } else {
            anyhow!("candidate_cookie_preflight_rejected")
        }
    })?;
    // A cookie list containing only other providers' domains is not usable
    // material for this Page. Reject before allocating a private Browser or
    // navigating an anonymous site; storage-only candidates remain unverified.
    if !session::replay_candidate_has_applicable_material(snapshot, provider.name()) {
        bail!("candidate_snapshot_no_applicable_provider_material");
    }
    let mut staged = tokio::time::timeout(
        Duration::from_secs(10),
        new_disposable_provider_stage(cfg, provider),
    )
    .await
    .map_err(|_| anyhow!("candidate_browser_creation_timeout"))?
    .map_err(|_| anyhow!("candidate_browser_creation_failed"))?;
    // Same canonical cookie → navigate → origin storage → reload path as the
    // live worker, but the Browser is the isolated candidate, never shared.
    super::PageSession::open(
        staged.browser.as_ref(),
        &mut staged.page,
        provider,
        Some(snapshot),
    )
    .await
    .map_err(|_| anyhow!("candidate_warmup_failed"))?;
    Ok(staged)
}

/// Apply page-level compatibility before any provider script executes.
pub(super) async fn new_page(browser: &obscura_core::Browser) -> Result<obscura_core::Page> {
    let mut page = browser.new_page().await?;
    page.add_preload_script(include_str!("iframe_sandbox.js"));
    page.add_preload_script(include_str!("window_compat.js"));
    page.add_preload_script(include_str!("conversation_gate.js"));
    Ok(page)
}

/// Attach provider-scoped compatibility before any provider navigation.
/// Unrelated providers retain the original embedded browser transport.
pub(super) async fn new_provider_page(
    browser: &obscura_core::Browser,
    provider: crate::providers::Provider,
) -> Result<obscura_core::Page> {
    let mut page = new_page(browser).await?;
    if provider == crate::providers::Provider::ChatGPT {
        crate::browser::chatgpt_websocket::attach(browser, &mut page);
    } else if provider == crate::providers::Provider::MetaAI {
        page.add_preload_script(include_str!("metaai_response.js"));
        crate::browser::chatgpt_websocket::attach_metaai(browser, &mut page);
    }
    Ok(page)
}

#[cfg(test)]
mod compatibility_tests {

    #[tokio::test]
    async fn provider_scripts_can_assign_iframe_sandbox_before_and_after_navigation() {
        let html = r#"<!doctype html><script>
        'use strict';
        const frame = document.createElement('iframe');
        const original = frame.sandbox;
        try {
          frame.sandbox = 'allow-scripts';
          globalThis.sandboxContract = original === frame.sandbox &&
            frame.getAttribute('sandbox') === 'allow-scripts' &&
            frame.sandbox.contains('allow-scripts') &&
            !frame.sandbox.contains('allow-same-origin');
        } catch { globalThis.sandboxContract = false; }
        </script>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        let url = format!("data:text/html,{encoded}");
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = super::new_page(&browser).await.unwrap();
        for _ in 0..2 {
            page.goto(&url).await.unwrap();
            assert_eq!(
                page.evaluate("globalThis.sandboxContract"),
                serde_json::json!(true)
            );
        }
    }

    #[tokio::test]
    async fn window_origin_is_available_before_first_script_and_after_navigation() {
        let html = r#"<!doctype html><script>
        'use strict';
        globalThis.originCompat = typeof window.origin === 'string' &&
          window.origin === new URL(window.location.href).origin;
        </script>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        let url = format!("data:text/html,{encoded}");
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = super::new_page(&browser).await.unwrap();
        for _ in 0..2 {
            page.goto(&url).await.unwrap();
            assert_eq!(
                page.evaluate("globalThis.originCompat"),
                serde_json::json!(true),
                "the page must expose window.origin before app scripts execute"
            );
        }
    }
}

#[cfg(test)]
mod disposable_context_tests {
    use super::*;

    fn cfg(explicit_dir: &str, legacy_dir: &str) -> AppConfig {
        serde_yaml::from_str(&format!(
            "server:\n  chrome_profile_dir: '{legacy_dir}'\nobscura:\n  stealth: false\n  user_agent: 'Gateway Synthetic UA/1.0'\n  storage_dir: '{explicit_dir}'\nproviders: []\n"
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn disposable_browsers_never_inherit_or_mutate_live_cookie_jar() {
        let cfg: AppConfig =
            serde_yaml::from_str("obscura:\n  stealth: false\nproviders: []\n").unwrap();
        let live = build_browser(&cfg).unwrap();
        live.cookies()
            .set(
                "SID=fixture-live; Secure; HttpOnly; Path=/",
                "https://chatgpt.com/",
            )
            .unwrap();

        let candidate = build_disposable_browser(&cfg).unwrap();
        assert!(candidate.cookies().get_all().is_empty());
        candidate
            .cookies()
            .set(
                "SID=fixture-candidate; Secure; HttpOnly; Path=/",
                "https://chatgpt.com/",
            )
            .unwrap();
        candidate
            .cookies()
            .set(
                "SID=fixture-meta; Secure; HttpOnly; Path=/",
                "https://meta.ai/",
            )
            .unwrap();

        // Browser::new_page() is intentionally used through the same factory
        // preloads, but pages from *different* Browsers cannot share the jar.
        let mut candidate_page = new_page(&candidate).await.unwrap();
        let mut live_page = new_page(&live).await.unwrap();
        let offline = "data:text/html,%3Chtml%3E%3Cbody%3Efixture%3C%2Fbody%3E%3C%2Fhtml%3E";
        candidate_page.goto(offline).await.unwrap();
        live_page.goto(offline).await.unwrap();
        assert_eq!(
            candidate_page.evaluate("document.body.textContent"),
            serde_json::json!("fixture")
        );
        assert_eq!(
            live_page.evaluate("document.body.textContent"),
            serde_json::json!("fixture")
        );

        let live_cookies = live.cookies().get_all();
        assert_eq!(live_cookies.len(), 1);
        assert_eq!(live_cookies[0].value, "fixture-live");
        assert_eq!(candidate.cookies().get_all().len(), 2);
        drop(candidate_page);
        drop(candidate);
        assert_eq!(live.cookies().get_all().len(), 1);
        assert_eq!(live.cookies().get_all()[0].value, "fixture-live");

        let cold_candidate = build_disposable_browser(&cfg).unwrap();
        assert!(cold_candidate.cookies().get_all().is_empty());
    }

    #[tokio::test]
    async fn disposable_provider_stage_owns_browser_and_page_until_drop() {
        let cfg: AppConfig =
            serde_yaml::from_str("obscura:\n  stealth: false\nproviders: []\n").unwrap();
        let live = build_browser(&cfg).unwrap();
        live.cookies()
            .set("SID=fixture-live; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();

        let mut staged = new_disposable_provider_stage(&cfg, crate::providers::Provider::MetaAI)
            .await
            .unwrap();
        assert!(staged.browser().cookies().get_all().is_empty());
        staged
            .browser()
            .cookies()
            .set(
                "SID=fixture-candidate; Secure; Path=/",
                "https://chatgpt.com/",
            )
            .unwrap();
        staged
            .page_mut()
            .goto("data:text/html,%3Chtml%3E%3Cbody%3Eisolated%3C%2Fbody%3E%3C%2Fhtml%3E")
            .await
            .unwrap();
        assert_eq!(
            staged.page_mut().evaluate("document.body.textContent"),
            serde_json::json!("isolated")
        );

        // An abandoned candidate owns no part of the previous live jar.
        drop(staged);
        let cookies = live.cookies().get_all();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].value, "fixture-live");

        let cold = new_disposable_provider_stage(&cfg, crate::providers::Provider::MetaAI)
            .await
            .unwrap();
        assert!(cold.browser().cookies().get_all().is_empty());
    }

    #[tokio::test]
    async fn staging_does_not_read_or_write_either_configured_profile_directory() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-disposable-context-{}",
            uuid::Uuid::new_v4()
        ));
        let explicit = root.join("obscura");
        let fallback = root.join("chrome");
        let cfg = cfg(explicit.to_str().unwrap(), fallback.to_str().unwrap());
        {
            let candidate = build_disposable_browser(&cfg).unwrap();
            let mut page = new_page(&candidate).await.unwrap();
            page.goto("data:text/html,%3Chtml%3E%3C%2Fhtml%3E")
                .await
                .unwrap();
            assert_eq!(
                page.evaluate("navigator.userAgent"),
                serde_json::json!("Gateway Synthetic UA/1.0"),
            );
            candidate
                .cookies()
                .set("SID=fixture; Secure; Path=/", "https://chatgpt.com/")
                .unwrap();
            assert_eq!(candidate.cookies().get_all().len(), 1);
        }
        assert!(
            !explicit.exists(),
            "staging must not touch obscura.storage_dir"
        );
        assert!(
            !fallback.exists(),
            "staging must not touch chrome_profile_dir"
        );
        assert!(
            !root.exists(),
            "disposable context must not leave a profile"
        );
    }
}

#[cfg(test)]
mod staged_snapshot_preflight_tests {
    use super::*;
    use crate::providers::Provider;
    use serde_json::json;

    fn config() -> AppConfig {
        serde_yaml::from_str("obscura:\n  stealth: false\nproviders: []\n").unwrap()
    }

    fn cookie_with_invalid_same_site() -> session::SessionFile {
        serde_json::from_value(json!({
            "ts": "fixture",
            "local_storage": {},
            "cookies": [{
                "name": "SID",
                "value": "private-stage-fixture-do-not-log",
                "domain": ".chatgpt.com",
                "path": "/",
                "secure": true,
                "http_only": true,
                "same_site": "Invalid"
            }]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn malformed_snapshot_rejected_before_new_context_or_live_jar_mutation() {
        let cfg = config();
        let live = build_browser(&cfg).unwrap();
        live.cookies()
            .set("SID=live-value; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        let snapshot = cookie_with_invalid_same_site();
        let error = match stage_provider_saved_snapshot(&cfg, Provider::ChatGPT, &snapshot).await {
            Ok(_) => panic!("invalid cookie must not stage"),
            Err(error) => error,
        };
        assert_eq!(error.to_string(), "candidate_cookie_preflight_rejected");
        assert!(!error.to_string().contains("private-stage-fixture"));
        let actual = live.cookies().get_all();
        assert_eq!(actual.len(), 1);
        assert_eq!(actual[0].value, "live-value");
    }

    #[tokio::test]
    async fn foreign_only_cookie_snapshots_do_not_launch_provider_navigation() {
        let cfg = config();
        let live = build_browser(&cfg).unwrap();
        live.cookies()
            .set("SID=existing-live; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        for (provider, foreign_domain) in [
            (Provider::ChatGPT, ".meta.ai"),
            (Provider::MetaAI, ".chatgpt.com"),
            (Provider::ChatGPT, ".example.org"),
        ] {
            let snapshot: session::SessionFile = serde_json::from_value(json!({
                "ts": "synthetic",
                "local_storage": {},
                "cookies": [{
                    "name": "SID",
                    "value": "private-foreign-bearer-never-log",
                    "domain": foreign_domain,
                    "path": "/",
                    "secure": true,
                    "http_only": true
                }]
            }))
            .unwrap();
            let error = match stage_provider_saved_snapshot(&cfg, provider, &snapshot).await {
                Ok(_) => panic!("foreign cookie material must not be staged"),
                Err(error) => error,
            };
            assert_eq!(
                error.to_string(),
                "candidate_snapshot_no_applicable_provider_material"
            );
            assert!(!error.to_string().contains("private-foreign"));
        }
        assert_eq!(live.cookies().get_all().len(), 1);
        assert_eq!(live.cookies().get_all()[0].value, "existing-live");
    }

    #[test]
    fn supported_cookie_or_storage_presence_is_candidate_only_not_account_proof() {
        let live: session::SessionFile = serde_json::from_value(json!({
            "ts": "synthetic",
            "local_storage": {},
            "cookies": [{
                "name": "SID",
                "value": "private-valid-never-log",
                "domain": ".chatgpt.com",
                "path": "/",
                "secure": true,
                "http_only": true
            }]
        }))
        .unwrap();
        assert!(session::replay_candidate_has_applicable_material(
            &live, "chatgpt"
        ));
        assert!(!session::replay_candidate_has_applicable_material(
            &live, "metaai"
        ));
        let storage_only: session::SessionFile = serde_json::from_value(json!({
            "ts": "synthetic",
            "local_storage": {"synthetic-key": "private-storage-never-log"},
            "cookies": []
        }))
        .unwrap();
        assert!(session::replay_candidate_has_applicable_material(
            &storage_only,
            "chatgpt"
        ));
        assert!(session::replay_candidate_has_applicable_material(
            &storage_only,
            "metaai"
        ));
        // A genuinely expired cookie alone is not active session material.
        let expired: session::SessionFile = serde_json::from_value(json!({
            "ts": "synthetic",
            "local_storage": {},
            "cookies": [{
                "name": "SID",
                "value": "private-expired-never-log",
                "domain": ".chatgpt.com",
                "path": "/",
                "secure": true,
                "http_only": true,
                "expires": 100.0
            }]
        }))
        .unwrap();
        assert!(!session::replay_candidate_has_applicable_material(
            &expired, "chatgpt"
        ));
    }

    #[tokio::test]
    async fn empty_saved_snapshot_is_not_a_credential_candidate() {
        let cfg = config();
        let empty: session::SessionFile = serde_json::from_value(json!({
            "ts": "fixture", "local_storage": {}, "cookies": []
        }))
        .unwrap();
        for provider in [Provider::ChatGPT, Provider::MetaAI] {
            let error = match stage_provider_saved_snapshot(&cfg, provider, &empty).await {
                Ok(_) => panic!("empty candidate must not navigate"),
                Err(error) => error,
            };
            assert_eq!(error.to_string(), "candidate_snapshot_no_material");
        }
    }

    #[tokio::test]
    async fn deferred_provider_rejected_without_creating_or_loading_browser_context() {
        let cfg = config();
        let snapshot = cookie_with_invalid_same_site();
        for provider in [Provider::Grok, Provider::Gemini, Provider::Manus] {
            let error = match stage_provider_saved_snapshot(&cfg, provider, &snapshot).await {
                Ok(_) => panic!("deferred provider must not stage"),
                Err(error) => error,
            };
            assert_eq!(
                error.to_string(),
                "candidate_provider_not_in_recovery_scope"
            );
        }
    }

    #[tokio::test]
    async fn private_stage_transfer_preserves_same_browser_owner_as_page() {
        let cfg = config();
        let stage = new_disposable_provider_stage(&cfg, Provider::MetaAI)
            .await
            .unwrap();
        let (mut page, browser) = stage.into_owned_parts();
        browser
            .cookies()
            .set("SID=candidate-only; Secure; Path=/", "https://meta.ai/")
            .unwrap();
        page.goto("data:text/html,<body>staged</body>")
            .await
            .unwrap();
        assert_eq!(page.evaluate("document.body.textContent"), json!("staged"));
        assert_eq!(browser.cookies().get_all().len(), 1);
        let weak = Rc::downgrade(&browser);
        drop(page);
        drop(browser);
        assert!(weak.upgrade().is_none(), "candidate owner must be released");
    }
}

#[cfg(test)]
mod engine_regression_tests {
    #[tokio::test]
    async fn native_dispatch_claim_is_unavailable_outside_page_callback() {
        use obscura_js::ops::{claim_native_receipt_dispatch, with_native_receipt_attempt};

        assert!(!claim_native_receipt_dispatch(1));
        with_native_receipt_attempt(Some(1), async {
            assert!(!claim_native_receipt_dispatch(1));
            with_native_receipt_attempt(Some(2), async {
                assert!(!claim_native_receipt_dispatch(1));
                assert!(!claim_native_receipt_dispatch(2));
            })
            .await;
            assert!(!claim_native_receipt_dispatch(1));
        })
        .await;
    }

    #[tokio::test]
    async fn native_dispatch_reports_missing_scope_separately_from_missing_callback_claim() {
        use obscura_js::ops::{
            receipt_fixture_dispatch_binding, with_native_receipt_attempt, ObscuraState,
        };
        use std::{cell::RefCell, rc::Rc};

        let owner = Rc::new(RefCell::new(ObscuraState::new()));
        tokio::task::LocalSet::new()
            .run_until(with_native_receipt_attempt(Some(1), async {
                assert_eq!(
                    receipt_fixture_dispatch_binding(&owner),
                    Some("callback_unclaimed")
                );
                let separate_task_owner = owner.clone();
                tokio::task::spawn_local(async move {
                    assert_eq!(
                        receipt_fixture_dispatch_binding(&separate_task_owner),
                        Some("no_attempt_scope")
                    );
                })
                .await
                .unwrap();
            }))
            .await;
    }

    #[test]
    fn native_receipt_document_fence_rejects_stale_replacement_and_borrow() {
        use obscura_js::ops::{receipt_fixture_document_fence, ObscuraState};
        use std::{cell::RefCell, rc::Rc};

        let owner = Rc::new(RefCell::new(ObscuraState::new()));
        let replacement = Rc::new(RefCell::new(ObscuraState::new()));
        let current = receipt_fixture_document_fence(&owner).unwrap();
        assert!(current(&owner));
        assert!(
            !current(&replacement),
            "equal generation is not equal owner"
        );
        let held = owner.borrow_mut();
        assert!(!current(&owner), "borrow contention must fail closed");
        drop(held);
        assert!(current(&owner));
        owner.borrow_mut().document_generation += 1;
        assert!(!current(&owner), "same owner with newer document");
        let fresh = receipt_fixture_document_fence(&owner).unwrap();
        assert!(fresh(&owner));
        owner.borrow_mut().frame_id = 1;
        assert!(!fresh(&owner));
        assert!(receipt_fixture_document_fence(&owner).is_none());
        let weak = Rc::downgrade(&owner);
        drop(owner);
        assert!(weak.upgrade().is_none(), "receipt must not retain runtime");
        assert!(!fresh(&replacement));
    }

    #[tokio::test]
    async fn srcdoc_initialization_reenters_dom_without_aborting_provider_worker() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,%3Chtml%3E%3Cbody%3E%3C/body%3E%3C/html%3E")
            .await
            .unwrap();
        page.evaluate(r#"document.body.innerHTML = '<iframe srcdoc="<p>frame</p>"></iframe>';"#);
        page.settle(50).await;
        assert_eq!(
            page.evaluate("document.querySelector('iframe').contentDocument.body.textContent")
                .as_str(),
            Some("frame")
        );
        page.evaluate(
            r#"(() => {
                document.body.innerHTML = '';
                const frame = document.createElement('iframe');
                frame.srcdoc = '<body><span>inner</span></body>';
                document.body.appendChild(frame);
            })()"#,
        );
        page.settle(50).await;
        assert_eq!(
            page.evaluate(
                r#"(() => {
                    const span = document.querySelector('iframe').contentDocument.querySelector('span');
                    span.textContent = 'touched';
                    return span.textContent;
                })()"#,
            )
            .as_str(),
            Some("touched")
        );
    }

    // Compare the untouched pinned engine with the ChatGPT compatibility
    // preload. This fixture does not establish live provider causality.
    #[tokio::test]
    async fn pinned_chatgpt_pull_preload_preserves_observed_body_identity() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        for install_pull_preload in [false, true] {
            let mut page = browser.new_page().await.unwrap();
            page.goto("data:text/html,<body>synthetic response fixture</body>")
                .await
                .unwrap();
            if install_pull_preload {
                // Rewrite only the fixture origin; production scope is unchanged.
                let script = include_str!("chatgpt_streams.js")
                    .replace(
                        "location.protocol !== 'https:'",
                        "location.protocol !== 'data:'",
                    )
                    .replace("['chatgpt.com', 'www.chatgpt.com']", "['']");
                page.evaluate(&script);
                page.evaluate("globalThis.__firstBodyGetter = Object.getOwnPropertyDescriptor(Response.prototype, 'body').get");
                page.evaluate(&script);
                assert_eq!(
                    page.evaluate("Object.getOwnPropertyDescriptor(Response.prototype, 'body').get === globalThis.__firstBodyGetter")
                        .as_bool(),
                    Some(true)
                );
                assert_eq!(
                    page.evaluate("ReadableStream.__chatGatewayPullCompat === true")
                        .as_bool(),
                    Some(true)
                );
            }
            let result = page.evaluate(
                r#"(() => {
                    const response = new Response('synthetic first attempt');
                    const stream = response.body;
                    const before = response.body === stream;
                    stream.getReader();
                    const used = response.bodyUsed;
                    let after = 'different';
                    try {
                        if (response.body === stream) after = 'same';
                    } catch (_) {
                        after = 'throws';
                    }
                    const fresh = new Response('synthetic second attempt');
                    return {
                        before,
                        after,
                        used,
                        nullBody: new Response(null).body === null,
                        fresh: fresh.body !== stream && !fresh.bodyUsed
                    };
                })()"#,
            );
            assert_eq!(result["before"].as_bool(), Some(true));
            assert_eq!(
                result["after"].as_str(),
                Some(if install_pull_preload {
                    "same"
                } else {
                    "throws"
                })
            );
            assert_eq!(result["used"].as_bool(), Some(true));
            assert_eq!(result["nullBody"].as_bool(), Some(true));
            assert_eq!(result["fresh"].as_bool(), Some(true));
        }
    }

    #[tokio::test]
    async fn pinned_chatgpt_body_reader_lifecycle_survives_navigation() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        // Fixture-only origin substitution; run the actual production preload
        // before author scripts on each independent document.
        let script = include_str!("chatgpt_streams.js")
            .replace(
                "location.protocol !== 'https:'",
                "location.protocol !== 'data:'",
            )
            .replace("['chatgpt.com', 'www.chatgpt.com']", "['']");
        page.add_preload_script(&script);
        for url in [
            "data:text/html,<body>first lifecycle document</body>",
            "data:text/html,<body>second lifecycle document</body>",
        ] {
            page.goto(url).await.unwrap();
            assert_eq!(
                page.evaluate("globalThis.__cgLifecycleResult === undefined")
                    .as_bool(),
                Some(true)
            );
            page.evaluate(
                r#"(() => {
                    (async () => {
                        const response = new Response('first');
                        const stream = response.body;
                        const reader = stream.getReader();
                        const first = await reader.read();
                        const terminal = await reader.read();
                        let consumedRejected = false;
                        try { await response.text(); }
                        catch (_) { consumedRejected = true; }
                        const cancelled = new Response('discard');
                        const cancelledStream = cancelled.body;
                        const cancelledReader = cancelledStream.getReader();
                        await cancelledReader.cancel('fixture cancellation');
                        const cancelledTerminal = await cancelledReader.read();
                        const fresh = new Response('fresh');
                        const freshReader = fresh.body.getReader();
                        const freshChunk = await freshReader.read();
                        const freshTerminal = await freshReader.read();
                        globalThis.__cgLifecycleResult = {
                            first: !first.done && new TextDecoder().decode(first.value) === 'first',
                            terminal: terminal.done === true,
                            same: response.body === stream,
                            used: response.bodyUsed === true,
                            consumedRejected,
                            cancelled: cancelledTerminal.done === true &&
                                cancelled.body === cancelledStream,
                            fresh: !freshChunk.done &&
                                new TextDecoder().decode(freshChunk.value) === 'fresh' &&
                                freshTerminal.done === true &&
                                fresh.body !== cancelledStream && fresh.body !== stream
                        };
                    })().catch(() => {
                        globalThis.__cgLifecycleResult = {error: true};
                    });
                })()"#,
            );
            let mut result = serde_json::Value::Null;
            for _ in 0..20 {
                crate::providers::common::drive_page(
                    &mut page,
                    std::time::Duration::from_millis(50),
                )
                .await;
                result = page.evaluate("globalThis.__cgLifecycleResult ?? null");
                if !result.is_null() {
                    break;
                }
            }
            assert_eq!(
                result,
                serde_json::json!({
                    "first": true,
                    "terminal": true,
                    "same": true,
                    "used": true,
                    "consumedRejected": true,
                    "cancelled": true,
                    "fresh": true
                })
            );
        }
    }

    #[tokio::test]
    async fn pinned_chatgpt_consumed_body_getter_and_clone_cannot_replay() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let script = include_str!("chatgpt_streams.js")
            .replace(
                "location.protocol !== 'https:'",
                "location.protocol !== 'data:'",
            )
            .replace("['chatgpt.com', 'www.chatgpt.com']", "['']");
        page.add_preload_script(&script);
        page.goto("data:text/html,<body>consumed response fixture</body>")
            .await
            .unwrap();
        page.evaluate(
            r#"(() => {
                (async () => {
                    const rejects = action => {
                        try { action(); return false; }
                        catch (error) { return error instanceof TypeError; }
                    };
                    const original = new Response('fixture');
                    const copy = original.clone();
                    const stream = original.body;
                    const reader = stream.getReader();
                    const lockedCloneRejected = rejects(() => original.clone());
                    await reader.read();
                    await reader.read();
                    const consumedCloneRejected = rejects(() => original.clone());
                    const same = original.body === stream;
                    const independent = await copy.text() === 'fixture';
                    const textResponse = new Response('text');
                    const textStream = textResponse.body;
                    const text = await textResponse.text();
                    const jsonResponse = new Response('{"ok":true}');
                    const jsonStream = jsonResponse.body;
                    const json = await jsonResponse.json();
                    globalThis.__cgConsumedResult = {
                        lockedCloneRejected, consumedCloneRejected, same, independent,
                        text: text === 'text' && !!textStream &&
                            rejects(() => textResponse.body) &&
                            rejects(() => textResponse.clone()),
                        json: json.ok === true && !!jsonStream &&
                            rejects(() => jsonResponse.body) &&
                            rejects(() => jsonResponse.clone()),
                        nullClone: new Response(null).clone().body === null
                    };
                })().catch(() => { globalThis.__cgConsumedResult = {error: true}; });
            })()"#,
        );
        let mut result = serde_json::Value::Null;
        for _ in 0..20 {
            crate::providers::common::drive_page(&mut page, std::time::Duration::from_millis(50))
                .await;
            result = page.evaluate("globalThis.__cgConsumedResult ?? null");
            if !result.is_null() {
                break;
            }
        }
        assert_eq!(
            result,
            serde_json::json!({
                "lockedCloneRejected": true,
                "consumedCloneRejected": true,
                "same": true,
                "independent": true,
                "text": true,
                "json": true,
                "nullClone": true
            })
        );
    }

    #[tokio::test]
    async fn pinned_chatgpt_fetch_reader_preserves_split_http_sse_payload() {
        pinned_chatgpt_split_sse_fixture(false).await;
    }

    #[tokio::test]
    async fn pinned_chatgpt_stealth_fetch_reader_preserves_split_http_sse_payload() {
        pinned_chatgpt_split_sse_fixture(true).await;
    }

    /// Qwen peeks at the first SSE event of its completion stream and then
    /// re-wraps the rest in `new ReadableStream({ pull })` (#2144). The pinned
    /// engine never calls `pull()`, so without the preload the reply never
    /// reached the page and the request was cancelled.
    #[tokio::test]
    async fn pinned_qwen_peek_and_rewrap_stream_reads_the_whole_reply() {
        use axum::{body::Body, response::IntoResponse, routing::get, Router};
        use std::{convert::Infallible, time::Duration};

        async fn events() -> impl IntoResponse {
            let parts = [
                "data: {\"created\":1}\n\n",
                "data: {\"delta\":\"a\"}\n\n",
                "data: {\"delta\":\"b\"}\n\n",
                "data: [DONE]\n\n",
            ];
            let stream = futures_util::stream::unfold(0, move |index| async move {
                let part = parts.get(index)?;
                if index > 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Some((Ok::<_, Infallible>(*part), index + 1))
            });
            (
                [("content-type", "text/event-stream")],
                Body::from_stream(stream),
            )
        }

        let app = Router::new()
            .route(
                "/",
                get(|| async { axum::response::Html("<body>fixture</body>") }),
            )
            .route("/events", get(events));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let context =
            std::sync::Arc::new(obscura_browser::BrowserContext::with_storage_and_network(
                "qwen-loopback-fixture".to_owned(),
                None,
                false,
                None,
                None,
                true,
            ));
        let mut page = obscura_browser::Page::new("fixture-page".to_owned(), context);
        // Test-only scope substitution: the Qwen clause targets the loopback
        // origin and the ChatGPT hosts match nothing.
        let script = include_str!("chatgpt_streams.js")
            .replace(
                "location.protocol !== 'https:'",
                "location.protocol !== 'http:'",
            )
            .replace("['chatgpt.com', 'www.chatgpt.com']", "['']")
            .replace(
                "location.hostname === 'chat.qwen.ai'",
                "location.hostname === '127.0.0.1'",
            )
            .replace("['', '443']", &format!("['{}']", address.port()));
        page.add_preload_script(&script);
        let url = format!("http://{address}/");
        tokio::time::timeout(Duration::from_secs(5), page.navigate(&url))
            .await
            .expect("loopback navigation must finish")
            .unwrap();
        page.evaluate(
            r#"(() => {
                (async () => {
                    const response = await fetch('/events');
                    // Qwen's peek: read until the first complete event.
                    const source = response.body.getReader();
                    const decoder = new TextDecoder();
                    const seen = [];
                    let text = '';
                    for (;;) {
                        const { done, value } = await source.read();
                        if (value) { seen.push(value); text += decoder.decode(value, { stream: !done }); }
                        if (text.includes('\n\n') || done) break;
                    }
                    // Qwen's re-wrap: replay the peeked bytes, then pull the rest.
                    let replayed = false;
                    const total = seen.reduce((sum, part) => sum + part.byteLength, 0);
                    const head = new Uint8Array(total);
                    let offset = 0;
                    for (const part of seen) { head.set(part, offset); offset += part.byteLength; }
                    const stream = new ReadableStream({
                        async pull(controller) {
                            if (!replayed) { replayed = true; controller.enqueue(head); return; }
                            const { done, value } = await source.read();
                            if (done) controller.close(); else if (value) controller.enqueue(value);
                        },
                        cancel: () => source.cancel(),
                    });
                    const reader = stream.getReader();
                    let all = '';
                    for (let i = 0; i < 32; i++) {
                        const { done, value } = await reader.read();
                        if (done) break;
                        all += new TextDecoder().decode(value);
                    }
                    globalThis.__cgQwenResult = { events: (all.match(/data:/g) || []).length, done: all.includes('[DONE]') };
                })().catch((error) => { globalThis.__cgQwenResult = { error: String(error) }; });
            })()"#,
        );
        let mut result = serde_json::Value::Null;
        for _ in 0..60 {
            page.settle(50).await;
            result = page.evaluate("globalThis.__cgQwenResult ?? null");
            if !result.is_null() {
                break;
            }
        }
        server.abort();
        assert_eq!(
            result,
            serde_json::json!({ "events": 4, "done": true }),
            "{result}"
        );
    }

    async fn pinned_chatgpt_split_sse_fixture(stealth: bool) {
        use axum::{body::Body, response::IntoResponse, routing::get, Router};
        use std::{convert::Infallible, time::Duration};

        async fn events() -> impl IntoResponse {
            // A finite local HTTP stream splits an SSE frame across writes.
            // The pinned engine may buffer it; this test asserts the complete
            // reader payload, not incremental upstream delivery or timing.
            let parts = ["data: fir", "st\n\ndata: second\n\n", "data: [DONE]\n\n"];
            let stream = futures_util::stream::unfold(0, move |index| async move {
                let part = parts.get(index)?;
                if index > 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Some((Ok::<_, Infallible>(*part), index + 1))
            });
            (
                [("content-type", "text/event-stream")],
                Body::from_stream(stream),
            )
        }

        let app = Router::new()
            .route(
                "/",
                get(|| async { axum::response::Html("<body>fixture</body>") }),
            )
            .route("/events", get(events));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // Opt in only for this disposable fixture context. Never change
        // process-wide SSRF environment variables or production builders.
        let context =
            std::sync::Arc::new(obscura_browser::BrowserContext::with_storage_and_network(
                "chatgpt-loopback-fixture".to_owned(),
                None,
                stealth,
                None,
                None,
                true,
            ));
        let mut page = obscura_browser::Page::new("fixture-page".to_owned(), context);
        // Test-only scope substitution for the exact ephemeral loopback origin.
        let script = include_str!("chatgpt_streams.js")
            .replace(
                "location.protocol !== 'https:'",
                "location.protocol !== 'http:'",
            )
            .replace("['chatgpt.com', 'www.chatgpt.com']", "['127.0.0.1']")
            .replace("['', '443']", &format!("['{}']", address.port()));
        page.add_preload_script(&script);
        let url = format!("http://{address}/");
        tokio::time::timeout(Duration::from_secs(5), page.navigate(&url))
            .await
            .expect("loopback navigation must finish")
            .unwrap();
        assert_eq!(
            page.evaluate("ReadableStream.__chatGatewayPullCompat === true")
                .as_bool(),
            Some(true)
        );
        page.evaluate(
            r#"(() => {
                (async () => {
                    const response = await fetch('/events');
                    const clone = response.clone();
                    const cancelled = response.clone();
                    await cancelled.body.getReader().cancel();
                    const cloneText = clone.text();
                    const stream = response.body;
                    const reader = stream.getReader();
                    let text = '';
                    let done = false;
                    for (let i = 0; i < 32; i++) {
                        const part = await reader.read();
                        if (part.done) { done = true; break; }
                        text += new TextDecoder().decode(part.value);
                    }
                    let consumedRejected = false;
                    try { await response.text(); }
                    catch (_) { consumedRejected = true; }
                    globalThis.__cgFetchResult = {
                        status: response.status,
                        text,
                        done,
                        same: response.body === stream,
                        consumedRejected,
                        cloneText: await cloneText
                    };
                })().catch(() => { globalThis.__cgFetchResult = {error: true}; });
            })()"#,
        );
        let mut result = serde_json::Value::Null;
        for _ in 0..40 {
            page.settle(50).await;
            result = page.evaluate("globalThis.__cgFetchResult ?? null");
            if !result.is_null() {
                break;
            }
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert_eq!(
            result,
            serde_json::json!({
                "status": 200,
                "text": "data: first\n\ndata: second\n\ndata: [DONE]\n\n",
                "done": true,
                "same": true,
                "consumedRejected": true,
                "cloneText": "data: first\n\ndata: second\n\ndata: [DONE]\n\n"
            })
        );
    }

    #[tokio::test]
    async fn pinned_chatgpt_truncated_http_body_is_error_not_clean_eof() {
        pinned_chatgpt_truncated_sse_fixture(false).await;
    }

    #[tokio::test]
    async fn pinned_chatgpt_stealth_truncated_http_body_is_error_not_clean_eof() {
        pinned_chatgpt_truncated_sse_fixture(true).await;
    }

    async fn pinned_chatgpt_truncated_sse_fixture(stealth: bool) {
        use axum::{
            body::Body,
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        use std::{convert::Infallible, sync::Arc, time::Duration};

        async fn truncated(gate: Arc<tokio::sync::Notify>) -> impl IntoResponse {
            // Do not truncate until the actual first JS receipt is observed.
            // A timer could fail during headers and never exercise body reads.
            let first = futures_util::stream::once(async {
                Ok::<_, std::io::Error>("data: incomplete\n\n")
            });
            let failure = futures_util::stream::once(async move {
                gate.notified().await;
                Err::<&'static str, _>(std::io::Error::other("fixture body failure"))
            });
            let stream = futures_util::StreamExt::chain(first, failure);
            (
                [("content-type", "text/event-stream")],
                Body::from_stream(stream),
            )
        }

        async fn fresh() -> impl IntoResponse {
            let body = futures_util::stream::once(async {
                Ok::<_, Infallible>("data: fresh\n\ndata: [DONE]\n\n")
            });
            (
                [("content-type", "text/event-stream")],
                Body::from_stream(body),
            )
        }

        let gate = Arc::new(tokio::sync::Notify::new());
        let fail_body = Arc::clone(&gate);
        let app = Router::new()
            .route(
                "/",
                get(|| async { axum::response::Html("<body>error fixture</body>") }),
            )
            .route(
                "/backend-api/conversation",
                post(move || truncated(Arc::clone(&fail_body))),
            )
            .route("/fresh", get(fresh));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let context =
            std::sync::Arc::new(obscura_browser::BrowserContext::with_storage_and_network(
                "chatgpt-truncated-fixture".to_owned(),
                None,
                stealth,
                None,
                None,
                true,
            ));
        let mut page = obscura_browser::Page::new("error-fixture-page".to_owned(), context);
        let script = include_str!("chatgpt_streams.js")
            .replace(
                "location.protocol !== 'https:'",
                "location.protocol !== 'http:'",
            )
            .replace("['chatgpt.com', 'www.chatgpt.com']", "['127.0.0.1']")
            .replace("['', '443']", &format!("['{}']", address.port()));
        page.add_preload_script(&script);
        let origin = format!("http://{address}");
        let receipts = obscura_js::ops::NativeStreamReceiptFixture::begin(&origin);
        let url = format!("{origin}/");
        tokio::time::timeout(Duration::from_secs(5), page.navigate(&url))
            .await
            .expect("loopback navigation must finish")
            .unwrap();
        assert_eq!(
            page.evaluate("ReadableStream.__chatGatewayPullCompat === true")
                .as_bool(),
            Some(true)
        );
        page.evaluate(
            r#"(() => {
                (async () => {
                    let phase = 'fetch';
                    let failed = false;
                    let terminal = false;
                    try {
                        const response = await fetch('/backend-api/conversation', {method: 'POST'});
                        const reader = response.body.getReader();
                        phase = 'reader';
                        let prefix = '';
                        for (let i = 0; i < 32; i++) {
                            const part = await reader.read();
                            if (part.done) { terminal = true; break; }
                            prefix += new TextDecoder().decode(part.value);
                            globalThis.__cgTruncatedPrefix = prefix;
                        }
                    } catch (_) { failed = true; }
                    globalThis.__cgTruncated = {failed, terminal, phase};
                    if (!failed || terminal) return;
                    const response = await fetch('/fresh');
                    const stream = response.body;
                    const reader = stream.getReader();
                    let text = '';
                    let done = false;
                    for (let i = 0; i < 32; i++) {
                        const part = await reader.read();
                        if (part.done) { done = true; break; }
                        text += new TextDecoder().decode(part.value);
                    }
                    globalThis.__cgFreshAfterError = {
                        status: response.status, text, done,
                        same: response.body === stream
                    };
                })().catch(() => { globalThis.__cgFreshAfterError = {error: true}; });
            })()"#,
        );
        for _ in 0..40 {
            let next = tokio::time::Instant::now() + Duration::from_millis(50);
            page.settle(50).await;
            if page
                .evaluate("globalThis.__cgTruncatedPrefix === 'data: incomplete\\n\\n'")
                .as_bool()
                == Some(true)
            {
                break;
            }
            tokio::time::sleep_until(next).await;
        }
        assert_eq!(
            page.evaluate("globalThis.__cgTruncatedPrefix"),
            serde_json::json!("data: incomplete\n\n")
        );
        assert_eq!(
            page.evaluate("globalThis.__cgTruncated === undefined")
                .as_bool(),
            Some(true)
        );
        let before_error = receipts.events();
        let stages = |events: &[serde_json::Value]| {
            events
                .iter()
                .map(|event| event["stage"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            stages(&before_error),
            [
                "headers_observed",
                "resource_allocated",
                "first_read_start",
                "first_nonempty_native_result",
                "first_nonempty_js_branch_result",
            ]
        );
        gate.notify_one();

        let mut failed = serde_json::Value::Null;
        let mut recovery = serde_json::Value::Null;
        for _ in 0..40 {
            let next = tokio::time::Instant::now() + Duration::from_millis(50);
            page.settle(50).await;
            failed = page.evaluate("globalThis.__cgTruncated ?? null");
            recovery = page.evaluate("globalThis.__cgFreshAfterError ?? null");
            if !recovery.is_null() || failed["terminal"].as_bool() == Some(true) {
                break;
            }
            tokio::time::sleep_until(next).await;
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert_eq!(failed["failed"].as_bool(), Some(true), "{failed}");
        assert_eq!(failed["terminal"].as_bool(), Some(false), "{failed}");
        assert_eq!(failed["phase"], "reader");
        let events = receipts.events();
        assert_eq!(
            stages(&events),
            [
                "headers_observed",
                "resource_allocated",
                "first_read_start",
                "first_nonempty_native_result",
                "first_nonempty_js_branch_result",
                "read_error",
                "close_requested",
                "resource_dropped",
            ]
        );
        let terminal = &events[5];
        assert_eq!(terminal["outstanding"], 0);
        assert_eq!(terminal["peak"], 1);
        assert_eq!(terminal["bytes"], "data: incomplete\n\n".len());
        assert_eq!(terminal["js_receipt"], true);
        assert_eq!(terminal["rejected"], 0);
        assert_eq!(terminal["cancellation"], "not_observed");
        let transport = if stealth { "wreq" } else { "reqwest" };
        let mut previous_offset = 0;
        for event in &events {
            assert_eq!(event["sequence"], events[0]["sequence"]);
            assert_eq!(event["transport"], transport);
            assert_eq!(event["status"], 200);
            let offset = event["offset_us"].as_u64().unwrap();
            assert!(offset >= previous_offset);
            previous_offset = offset;
        }
        assert_eq!(
            recovery,
            serde_json::json!({
                "status": 200,
                "text": "data: fresh\n\ndata: [DONE]\n\n",
                "done": true,
                "same": true
            })
        );
    }

    #[tokio::test]
    async fn native_pull_body_limits_accumulate_across_gated_reads() {
        use axum::{body::Body, routing::get, Router};
        use futures_util::StreamExt;
        use obscura_net::client::ReqwestBodyReader;
        use obscura_net::wreq_client::StealthBodyReader;
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::{convert::Infallible, time::Duration};

        enum Reader {
            Reqwest(Box<ReqwestBodyReader>),
            Stealth(StealthBodyReader),
        }
        impl Reader {
            async fn read(&mut self) -> Result<Option<Vec<u8>>, obscura_net::ObscuraNetError> {
                match self {
                    Self::Reqwest(reader) => reader.read_chunk().await,
                    Self::Stealth(reader) => reader.read_chunk().await,
                }
            }
        }

        let gate = Arc::new(tokio::sync::Notify::new());
        let release = gate.clone();
        let app = Router::new().route(
            "/events",
            get(move || {
                let release = release.clone();
                async move {
                    let first = futures_util::stream::once(async { Ok::<_, Infallible>("abc") });
                    let last = futures_util::stream::once(async move {
                        release.notified().await;
                        Ok::<_, Infallible>("def")
                    });
                    Body::from_stream(first.chain(last))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let jar = Arc::new(obscura_net::CookieJar::new());
        let reqwest = obscura_net::ObscuraHttpClient::with_full_options(jar.clone(), None, true)
            .request_client()
            .await;
        let stealth = obscura_net::StealthHttpClient::with_proxy(jar, None, true);
        let url = format!("http://{address}/events");
        let parsed_url = url.parse().unwrap();

        // The second write is gated until the first three bytes are read,
        // so a single oversized chunk cannot accidentally satisfy this test.
        for use_stealth in [false, true] {
            for limit in [4, 6] {
                let mut reader = tokio::time::timeout(Duration::from_secs(5), async {
                    if use_stealth {
                        let response = stealth
                            .send_single_stream_headers_with_context(
                                "GET",
                                &parsed_url,
                                &HashMap::new(),
                                &[],
                                None,
                                false,
                                limit,
                            )
                            .await
                            .unwrap();
                        assert_eq!(response.status, 200);
                        Reader::Stealth(response.body)
                    } else {
                        let response = reqwest.get(&url).send().await.unwrap();
                        assert_eq!(response.status().as_u16(), 200);
                        Reader::Reqwest(Box::new(ReqwestBodyReader::new(response, limit).unwrap()))
                    }
                })
                .await
                .unwrap();

                let mut accepted = Vec::new();
                tokio::time::timeout(Duration::from_secs(2), async {
                    while accepted.len() < 3 {
                        let bytes = reader.read().await.unwrap().expect("first prefix");
                        accepted.extend_from_slice(&bytes);
                    }
                })
                .await
                .expect("first prefix must arrive before the second write");
                assert_eq!(accepted, b"abc");
                gate.notify_one();
                let failed = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        match reader.read().await {
                            Ok(Some(bytes)) => accepted.extend_from_slice(&bytes),
                            Ok(None) => break false,
                            Err(_) => break true,
                        }
                    }
                })
                .await
                .expect("terminal read must finish");
                assert!(accepted.len() <= limit);
                if limit == 4 {
                    assert!(failed, "cumulative limit must fail, not emit clean EOF");
                    assert!(reader.read().await.is_err());
                } else {
                    assert!(!failed, "exact limit must succeed");
                    assert_eq!(accepted, b"abcdef");
                    assert_eq!(reader.read().await.unwrap(), None);
                }
                assert_eq!(stealth.active_requests(), 0);
            }
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn native_reqwest_pull_body_reads_before_eof_and_handles_terminal_states() {
        use axum::{body::Body, routing::get, Router};
        use futures_util::StreamExt;
        use obscura_net::client::ReqwestBodyReader;
        use std::sync::Arc;
        use std::{convert::Infallible, time::Duration};

        let gate = Arc::new(tokio::sync::Notify::new());
        let release = gate.clone();
        let app = Router::new()
            .route(
                "/events",
                get(move || {
                    let release = release.clone();
                    async move {
                        let first =
                            futures_util::stream::once(async { Ok::<_, Infallible>("first") });
                        let last = futures_util::stream::once(async move {
                            release.notified().await;
                            Ok::<_, Infallible>("last")
                        });
                        Body::from_stream(first.chain(last))
                    }
                }),
            )
            .route("/finite", get(|| async { "buffered" }))
            .route(
                "/broken",
                get(|| async {
                    let first =
                        futures_util::stream::once(async { Ok::<_, std::io::Error>("abc") });
                    let last = futures_util::stream::once(async {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Err::<&'static str, _>(std::io::Error::other("fixture failure"))
                    });
                    Body::from_stream(first.chain(last))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = obscura_net::ObscuraHttpClient::with_full_options(
            Arc::new(obscura_net::CookieJar::new()),
            None,
            true,
        )
        .request_client()
        .await;
        let url = format!("http://{address}/events");
        let response = client.get(&url).send().await.unwrap();
        let mut reader = ReqwestBodyReader::new(response, 64).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), reader.read_chunk())
            .await
            .expect("first chunk before EOF")
            .unwrap()
            .unwrap();
        assert_eq!(first, b"first");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), reader.read_chunk())
                .await
                .is_err()
        );
        gate.notify_one();
        let last = tokio::time::timeout(Duration::from_secs(2), reader.read_chunk())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(last, b"last");
        assert_eq!(reader.read_chunk().await.unwrap(), None);
        assert_eq!(reader.read_chunk().await.unwrap(), None);

        let response = client.get(&url).send().await.unwrap();
        let mut cancelled = ReqwestBodyReader::new(response, 64).unwrap();
        cancelled.cancel();
        assert!(cancelled.read_chunk().await.is_err());
        assert!(cancelled.read_chunk().await.is_err());

        let response = client.get(&url).send().await.unwrap();
        let mut limited = ReqwestBodyReader::new(response, 4).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), limited.read_chunk())
                .await
                .unwrap()
                .is_err()
        );
        assert!(limited.read_chunk().await.is_err());

        let finite = format!("http://{address}/finite");
        let response = client.get(&finite).send().await.unwrap();
        assert!(ReqwestBodyReader::new(response, 4).is_err());
        let response = client.get(&finite).send().await.unwrap();
        let mut fresh = ReqwestBodyReader::new(response, 8).unwrap();
        let mut bytes = Vec::new();
        while let Some(chunk) = fresh.read_chunk().await.unwrap() {
            bytes.extend_from_slice(&chunk);
        }
        assert_eq!(bytes, b"buffered");

        let response = client
            .get(format!("http://{address}/broken"))
            .send()
            .await
            .unwrap();
        let mut broken = ReqwestBodyReader::new(response, 64).unwrap();
        let failed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match broken.read_chunk().await {
                    Ok(Some(_)) => {}
                    Ok(None) => break false,
                    Err(_) => break true,
                }
            }
        })
        .await
        .unwrap();
        assert!(failed);
        assert!(broken.read_chunk().await.is_err());
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn native_stealth_pull_body_reads_before_eof_and_releases_on_cancel() {
        use axum::{body::Body, response::IntoResponse, routing::get, Router};
        use futures_util::StreamExt;
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::{convert::Infallible, time::Duration};

        let gate = Arc::new(tokio::sync::Notify::new());
        let release = gate.clone();
        let app = Router::new()
            .route(
                "/events",
                get(move || {
                    let release = release.clone();
                    async move {
                        let first =
                            futures_util::stream::once(async { Ok::<_, Infallible>("first") });
                        let last = futures_util::stream::once(async move {
                            release.notified().await;
                            Ok::<_, Infallible>("last")
                        });
                        Body::from_stream(first.chain(last)).into_response()
                    }
                }),
            )
            .route("/finite", get(|| async { "buffered" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = obscura_net::StealthHttpClient::with_proxy(
            Arc::new(obscura_net::CookieJar::new()),
            None,
            true,
        );
        let url = format!("http://{address}/events").parse().unwrap();
        let mut response = tokio::time::timeout(
            Duration::from_secs(5),
            client.send_single_stream_headers_with_context(
                "GET",
                &url,
                &HashMap::new(),
                &[],
                None,
                false,
                64,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(client.active_requests(), 1);
        let first = tokio::time::timeout(Duration::from_secs(2), response.body.read_chunk())
            .await
            .expect("first read must finish before upstream EOF")
            .unwrap()
            .unwrap();
        assert_eq!(first, b"first");
        assert_eq!(client.active_requests(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), response.body.read_chunk())
                .await
                .is_err()
        );
        gate.notify_one();
        let last = tokio::time::timeout(Duration::from_secs(2), response.body.read_chunk())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(last, b"last");
        assert_eq!(response.body.read_chunk().await.unwrap(), None);
        assert_eq!(response.body.read_chunk().await.unwrap(), None);
        assert_eq!(client.active_requests(), 0);

        let mut cancelled = client
            .send_single_stream_headers_with_context(
                "GET",
                &url,
                &HashMap::new(),
                &[],
                None,
                false,
                64,
            )
            .await
            .unwrap();
        assert_eq!(client.active_requests(), 1);
        cancelled.body.cancel();
        assert_eq!(client.active_requests(), 0);
        assert!(cancelled.body.read_chunk().await.is_err());

        // Dropping an unread response must release the same ownership guard
        // without an explicit cancellation call or terminal network EOF.
        let unread = client
            .send_single_stream_headers_with_context(
                "GET",
                &url,
                &HashMap::new(),
                &[],
                None,
                false,
                64,
            )
            .await
            .unwrap();
        assert_eq!(client.active_requests(), 1);
        drop(unread);
        assert_eq!(client.active_requests(), 0);

        // The existing public buffered API must still collect exactly the
        // same bytes and release its guard on terminal completion.
        let buffered_url = format!("http://{address}/finite").parse().unwrap();
        let buffered = client
            .send_single_headers_with_context(
                "GET",
                &buffered_url,
                &HashMap::new(),
                &[],
                None,
                false,
                64,
            )
            .await
            .unwrap();
        assert_eq!(buffered.status, 200);
        assert_eq!(client.active_requests(), 1);
        assert_eq!(buffered.body.await.unwrap(), b"buffered");
        assert_eq!(client.active_requests(), 0);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn native_stealth_pull_body_limit_failure_is_terminal() {
        use axum::{body::Body, routing::get, Router};
        use futures_util::StreamExt;
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::{convert::Infallible, time::Duration};

        let app = Router::new().route(
            "/events",
            get(|| async {
                let first = futures_util::stream::once(async { Ok::<_, Infallible>("abc") });
                let last = futures_util::stream::once(async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Ok::<_, Infallible>("def")
                });
                Body::from_stream(first.chain(last))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = obscura_net::StealthHttpClient::with_proxy(
            Arc::new(obscura_net::CookieJar::new()),
            None,
            true,
        );
        let url = format!("http://{address}/events").parse().unwrap();
        let mut response = client
            .send_single_stream_headers_with_context(
                "GET",
                &url,
                &HashMap::new(),
                &[],
                None,
                false,
                4,
            )
            .await
            .unwrap();
        let mut accepted = 0;
        let failed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match response.body.read_chunk().await {
                    Ok(Some(chunk)) => accepted += chunk.len(),
                    Ok(None) => break false,
                    Err(_) => break true,
                }
            }
        })
        .await
        .unwrap();
        assert!(failed);
        assert!(accepted <= 4);
        assert_eq!(client.active_requests(), 0);
        assert!(response.body.read_chunk().await.is_err());
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    // The tracing callsite cache is process-wide even with thread-local
    // subscribers. Run each real-engine receipt fixture in its own test
    // process so unrelated parallel tracing tests cannot affect registration.
    // Keep the existing assertions in the child and require its exact test
    // to execute successfully; do not retry or skip a failing fixture.
    fn run_isolated_receipt_fixture(name: &str) -> bool {
        const CHILD: &str = "CHAT_GATEWAY_RECEIPT_FIXTURE_CHILD";
        let module = module_path!().split_once("::").unwrap().1;
        let test_name = format!("{module}::{name}");
        if std::env::var(CHILD).as_deref() == Ok(test_name.as_str()) {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name.as_str(), "--test-threads=1"])
            .env(CHILD, &test_name)
            .output()
            .expect("start isolated native receipt fixture");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed; 0 ignored"),
            "isolated fixture {test_name}: {}\n{stdout}\n{stderr}",
            output.status
        );
        false
    }

    #[tokio::test]
    async fn pinned_chatgpt_fetch_first_content_arrives_before_server_eof() {
        if run_isolated_receipt_fixture(
            "pinned_chatgpt_fetch_first_content_arrives_before_server_eof",
        ) {
            pinned_chatgpt_gated_sse_fixture(false).await;
        }
    }

    #[tokio::test]
    async fn pinned_chatgpt_stealth_fetch_first_content_arrives_before_server_eof() {
        if run_isolated_receipt_fixture(
            "pinned_chatgpt_stealth_fetch_first_content_arrives_before_server_eof",
        ) {
            pinned_chatgpt_gated_sse_fixture(true).await;
        }
    }

    async fn pinned_chatgpt_gated_sse_fixture(stealth: bool) {
        let token = uuid::Uuid::new_v4().as_u128();
        use crate::providers::chatgpt::attempt_diagnostics::with_native_receipt_fixture;

        // Keep the engine-driving future on the heap rather than embedding
        // its large state in several nested task-local/subscriber futures.
        let engine = Box::pin(pinned_chatgpt_gated_sse_fixture_bound(stealth, token));
        let report = with_native_receipt_fixture(
            token,
            obscura_js::ops::with_native_receipt_attempt(Some(token), engine),
        )
        .await;
        assert_eq!(report["native_stream_receipts"], "joined", "{report}");
        assert_eq!(
            report["javascript_stream_receipts"],
            "native_branch_result_joined"
        );
        assert_eq!(report["websocket_receipts"], "not_joined");
        let summary = &report["native_stream_summary"];
        assert_eq!(summary["rejected_events"], 0);
        let streams = summary["streams"].as_object().unwrap();
        assert_eq!(streams.len(), 1);
        let stream = streams.values().next().unwrap();
        assert_eq!(
            stream["transport"],
            if stealth { "wreq" } else { "reqwest" }
        );
        assert_eq!(stream["bytes"], "data: first\n\ndata: [DONE]\n\n".len());
        assert_eq!(stream["peak_outstanding_reads"], 1);
        assert_eq!(stream["outstanding_reads"], 0);
        assert_eq!(stream["terminal_status"], "clean_eof");
        assert_eq!(stream["resource_dropped"], true);
        assert!(stream["stage_offsets_us"]["clean_eof"].is_u64());
        assert!(stream["stage_offsets_us"]["resource_dropped"].is_u64());
    }

    async fn pinned_chatgpt_gated_sse_fixture_bound(stealth: bool, token: u128) {
        use axum::{
            body::Body,
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        use futures_util::StreamExt;
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        };
        use std::{convert::Infallible, time::Duration};

        // Keep the second SSE frame gated until JavaScript has observed the
        // first frame. A buffered-at-EOF implementation cannot pass.
        let first_polled = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(tokio::sync::Notify::new());
        let observed = first_polled.clone();
        let release = gate.clone();
        let app = Router::new()
            .route(
                "/",
                get(|| async { axum::response::Html("<body>gated fixture</body>") }),
            )
            .route(
                "/backend-api/conversation",
                post(move || {
                    let observed = observed.clone();
                    let release = release.clone();
                    async move {
                        let first = futures_util::stream::once(async move {
                            observed.store(true, Ordering::SeqCst);
                            Ok::<_, Infallible>("data: first\n\n")
                        });
                        let last = futures_util::stream::once(async move {
                            release.notified().await;
                            Ok::<_, Infallible>("data: [DONE]\n\n")
                        });
                        (
                            [("content-type", "text/event-stream")],
                            Body::from_stream(first.chain(last)),
                        )
                            .into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let context = Arc::new(obscura_browser::BrowserContext::with_storage_and_network(
            "chatgpt-gated-fixture".to_owned(),
            None,
            stealth,
            None,
            None,
            true,
        ));
        let mut page = obscura_browser::Page::new("gated-fixture-page".to_owned(), context);
        page.on_request(Arc::new(move |info| {
            if info.url.path() == "/backend-api/conversation" {
                assert!(!obscura_js::ops::claim_native_receipt_dispatch(token ^ 1));
                assert!(obscura_js::ops::claim_native_receipt_dispatch(token));
            }
        }));
        // Existing completion callbacks are not incremental receipts. Observe
        // only this loopback fetch, never navigation or another request.
        let completions = Arc::new(AtomicUsize::new(0));
        let observed_completions = Arc::clone(&completions);
        page.on_response(Arc::new(move |info, response| {
            if info.url.path() == "/backend-api/conversation"
                && response.url.path() == "/backend-api/conversation"
            {
                observed_completions.fetch_add(1, Ordering::SeqCst);
            }
        }));
        let script = include_str!("chatgpt_streams.js")
            .replace(
                "location.protocol !== 'https:'",
                "location.protocol !== 'http:'",
            )
            .replace("['chatgpt.com', 'www.chatgpt.com']", "['127.0.0.1']")
            .replace("['', '443']", &format!("['{}']", address.port()));
        page.add_preload_script(&script);
        let origin = format!("http://{address}");
        let receipts = obscura_js::ops::NativeStreamReceiptFixture::begin(&origin);
        let url = format!("{origin}/");
        tokio::time::timeout(Duration::from_secs(5), page.navigate(&url))
            .await
            .expect("loopback navigation must finish")
            .unwrap();
        assert_eq!(
            page.evaluate("ReadableStream.__chatGatewayPullCompat === true")
                .as_bool(),
            Some(true)
        );
        page.evaluate(
            r#"(() => {
                globalThis.__cgGated = {phase: 'fetch', first: false, done: false};
                (async () => {
                    const response = await fetch('/backend-api/conversation', {method: 'POST'});
                    const clone = response.clone();
                    const reader = response.body.getReader();
                    globalThis.__cgGated.phase = 'waiting_for_demand';
                    await new Promise(resolve => { globalThis.__cgStart = resolve; });
                    globalThis.__cgGated.phase = 'reader';
                    clone.text().then(
                        text => { globalThis.__cgCloneText = text; },
                        () => { globalThis.__cgCloneText = false; }
                    );
                    let text = '';
                    for (let i = 0; i < 32; i++) {
                        const part = await reader.read();
                        if (part.done) {
                            globalThis.__cgGated.done = true;
                            break;
                        }
                        text += new TextDecoder().decode(part.value);
                        globalThis.__cgGated.first = text.length > 0;
                        globalThis.__cgGated.prefix = text;
                    }
                    globalThis.__cgGated.text = text;
                })().catch(() => { globalThis.__cgGated.error = true; });
            })()"#,
        );
        for _ in 0..40 {
            let next = tokio::time::Instant::now() + Duration::from_millis(50);
            page.settle(50).await;
            if page
                .evaluate("globalThis.__cgGated.phase === 'waiting_for_demand'")
                .as_bool()
                == Some(true)
            {
                break;
            }
            tokio::time::sleep_until(next).await;
        }
        assert_eq!(
            page.evaluate("globalThis.__cgGated.phase").as_str(),
            Some("waiting_for_demand")
        );
        let before_demand = receipts.events();
        assert_eq!(before_demand.len(), 2, "{before_demand:?}");
        assert_eq!(before_demand[0]["stage"], "headers_observed");
        assert_eq!(before_demand[0]["dispatch_binding"], "claimed");
        assert_eq!(before_demand[1]["stage"], "resource_allocated");
        assert_eq!(before_demand[1]["reads"], 0);
        assert_eq!(before_demand[1]["peak"], 0);
        assert_eq!(before_demand[1]["js_receipt"], false);
        let report =
            crate::providers::chatgpt::attempt_diagnostics::native_receipt_fixture_snapshot();
        assert_eq!(
            report["native_stream_receipts"], "joined",
            "before demand: aggregate={report}, native={before_demand:?}"
        );
        let streams = report["native_stream_summary"]["streams"]
            .as_object()
            .unwrap();
        assert_eq!(streams.len(), 1);
        let stream = streams.values().next().unwrap();
        assert_eq!(stream["reads"], 0);
        assert_eq!(stream["terminal_status"], "not_observed");
        assert_eq!(report["javascript_stream_receipts"], "not_joined");
        page.evaluate("__cgStart()");

        // Wait for the complete first frame, not a transport chunk boundary.
        for _ in 0..40 {
            let next = tokio::time::Instant::now() + Duration::from_millis(50);
            page.settle(50).await;
            if page
                .evaluate("globalThis.__cgGated.prefix === 'data: first\\n\\n'")
                .as_bool()
                == Some(true)
            {
                break;
            }
            tokio::time::sleep_until(next).await;
        }
        assert!(first_polled.load(Ordering::SeqCst));
        let before_eof = page.evaluate("globalThis.__cgGated");
        let before_eof_receipts = receipts.events();
        let report =
            crate::providers::chatgpt::attempt_diagnostics::native_receipt_fixture_snapshot();
        assert_eq!(report["native_stream_receipts"], "joined", "{report}");
        let streams = report["native_stream_summary"]["streams"]
            .as_object()
            .unwrap();
        assert_eq!(streams.len(), 1);
        let stream = streams.values().next().unwrap();
        assert!(stream["stage_offsets_us"]["first_nonempty_js_branch_result"].is_u64());
        assert!(stream["stage_offsets_us"]["clean_eof"].is_null());
        assert_eq!(stream["terminal_status"], "not_observed");
        let observed_bytes = stream["bytes"].as_u64().unwrap();
        assert!((1..="data: first\n\n".len() as u64).contains(&observed_bytes));
        let completions_before_eof = completions.load(Ordering::SeqCst);
        gate.notify_one();
        let mut after_eof = serde_json::Value::Null;
        for _ in 0..40 {
            let next = tokio::time::Instant::now() + Duration::from_millis(50);
            page.settle(50).await;
            after_eof = page.evaluate("globalThis.__cgGated");
            if (after_eof["done"].as_bool() == Some(true)
                && page
                    .evaluate("globalThis.__cgCloneText !== undefined")
                    .as_bool()
                    == Some(true))
                || after_eof["error"].as_bool() == Some(true)
            {
                break;
            }
            tokio::time::sleep_until(next).await;
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());

        assert_eq!(
            completions_before_eof, 0,
            "completion is not a first-byte receipt"
        );
        assert_eq!(completions.load(Ordering::SeqCst), 1);
        assert_eq!(
            page.evaluate("globalThis.__cgCloneText"),
            serde_json::json!("data: first\n\ndata: [DONE]\n\n")
        );
        let stages = |events: &[serde_json::Value]| {
            events
                .iter()
                .map(|event| event["stage"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            stages(&before_eof_receipts),
            [
                "headers_observed",
                "resource_allocated",
                "first_read_start",
                "first_nonempty_native_result",
                "first_nonempty_js_branch_result",
            ]
        );
        let final_receipts = receipts.events();
        assert_eq!(
            stages(&final_receipts),
            [
                "headers_observed",
                "resource_allocated",
                "first_read_start",
                "first_nonempty_native_result",
                "first_nonempty_js_branch_result",
                "clean_eof",
                "close_requested",
                "resource_dropped",
            ]
        );
        let sequence = &final_receipts[0]["sequence"];
        let dispatch_token = format!("{token:032x}");
        let transport = if stealth { "wreq" } else { "reqwest" };
        let mut previous_offset = 0;
        for event in &final_receipts {
            assert_eq!(&event["sequence"], sequence);
            assert_eq!(
                event["document_generation"],
                final_receipts[0]["document_generation"]
            );
            assert!(event["document_generation"].is_u64());
            assert_eq!(event["dispatch_token"], dispatch_token);
            assert_eq!(event["transport"], transport);
            assert_eq!(event["status"], 200);
            assert_eq!(event["rejected"], 0);
            assert_eq!(event["cancellation"], "not_observed");
            let offset = event["offset_us"].as_u64().unwrap();
            assert!(offset >= previous_offset);
            previous_offset = offset;
        }
        let terminal = &final_receipts[5];
        assert_eq!(terminal["outstanding"], 0);
        assert_eq!(terminal["peak"], 1);
        assert_eq!(terminal["bytes"], "data: first\n\ndata: [DONE]\n\n".len());
        assert_eq!(terminal["js_receipt"], true);
        assert_eq!(before_eof["phase"], "reader", "{before_eof}");
        assert_eq!(before_eof["first"].as_bool(), Some(true), "{before_eof}");
        assert_eq!(before_eof["prefix"], "data: first\n\n", "{before_eof}");
        assert_eq!(before_eof["done"].as_bool(), Some(false), "{before_eof}");
        assert!(before_eof["error"].is_null(), "{before_eof}");
        assert_eq!(
            after_eof,
            serde_json::json!({
                "phase": "reader",
                "first": true,
                "done": true,
                "prefix": "data: first\n\ndata: [DONE]\n\n",
                "text": "data: first\n\ndata: [DONE]\n\n"
            })
        );
    }

    #[tokio::test]
    async fn pinned_chunk_coordinator_demand_retention_and_abandonment() {
        // Run the exact production coordinator in the pinned JS engine with
        // lexical transport/finalizer doubles. The private native bridge is
        // never exposed to page scripts. This proves calls at the coordinator
        // boundary, not kernel socket reads or nondeterministic GC scheduling.
        let bootstrap = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/vendor/obscura-native/obscura-js/js/bootstrap.js"
        ));
        let start = bootstrap
            .find("const _chunkBranchFinalizer = new FinalizationRegistry")
            .expect("production chunk coordinator must exist");
        let end = bootstrap[start..]
            .find("const _fetch = (async function _fetch")
            .expect("production coordinator boundary must exist")
            + start;
        let script = include_str!("chunk_body_fixture.js")
            .replace("// SOURCE_INSERT", &bootstrap[start..end]);
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<body>chunk coordinator fixture</body>")
            .await
            .unwrap();
        page.evaluate(&format!("(() => {{ {script} }})()"));
        let mut result = serde_json::Value::Null;
        for _ in 0..40 {
            page.settle(50).await;
            result = page.evaluate("globalThis.__cgChunkFixture ?? null");
            if !result.is_null() {
                break;
            }
        }
        assert_eq!(
            result,
            serde_json::json!({"ok": true, "reads": 8, "peak": 1, "closes": 5, "finishes": 7, "receipts": 2, "cancellations": 3})
        );
    }

    /// Scripted same-origin fetch()/XHR carry browser Fetch Metadata (#1903).
    async fn scripted_fetch_metadata_fixture(stealth: bool) {
        use axum::{
            http::HeaderMap,
            routing::{get, post},
            Router,
        };
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        type Seen = Arc<Mutex<Vec<(String, Option<String>, Option<String>, Option<String>)>>>;
        let seen: Seen = Arc::default();
        let sink = Arc::clone(&seen);
        let app = Router::new()
            .route(
                "/",
                get(|| async { axum::response::Html("<body>metadata fixture</body>") }),
            )
            .route(
                "/api/echo",
                post(move |headers: HeaderMap| {
                    let sink = Arc::clone(&sink);
                    async move {
                        let value = |name: &str| {
                            headers
                                .get(name)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned)
                        };
                        sink.lock().unwrap().push((
                            value("x-transport").unwrap_or_default(),
                            value("sec-fetch-site"),
                            value("sec-fetch-mode"),
                            value("sec-fetch-dest"),
                        ));
                        "ok"
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let context = Arc::new(obscura_browser::BrowserContext::with_storage_and_network(
            "fetch-metadata-fixture".to_owned(),
            None,
            stealth,
            None,
            None,
            true,
        ));
        let mut page = obscura_browser::Page::new("fetch-metadata-page".to_owned(), context);
        tokio::time::timeout(
            Duration::from_secs(5),
            page.navigate(&format!("http://{address}/")),
        )
        .await
        .expect("loopback navigation must finish")
        .unwrap();
        page.evaluate(
            r#"(() => {
                globalThis.__cgDone = false;
                (async () => {
                    await (await fetch('/api/echo', {method: 'POST', headers: {'x-transport': 'fetch'}, body: '{}'})).text();
                    await new Promise(resolve => {
                        const xhr = new XMLHttpRequest();
                        xhr.open('POST', '/api/echo');
                        xhr.setRequestHeader('x-transport', 'xhr');
                        xhr.onloadend = resolve;
                        xhr.send('{}');
                    });
                    globalThis.__cgDone = true;
                })().catch(() => { globalThis.__cgDone = 'error'; });
            })()"#,
        );
        for _ in 0..60 {
            page.settle(50).await;
            if page.evaluate("globalThis.__cgDone === true").as_bool() == Some(true) {
                break;
            }
        }
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        for (transport, site, mode, dest) in &seen {
            assert_eq!(
                site.as_deref(),
                Some("same-origin"),
                "{transport}: {seen:?}"
            );
            assert_eq!(mode.as_deref(), Some("cors"), "{transport}: {seen:?}");
            assert_eq!(dest.as_deref(), Some("empty"), "{transport}: {seen:?}");
        }
        server.abort();
    }

    #[tokio::test]
    async fn scripted_fetch_and_xhr_send_fetch_metadata() {
        scripted_fetch_metadata_fixture(false).await;
    }

    #[tokio::test]
    async fn stealth_scripted_fetch_and_xhr_send_fetch_metadata() {
        scripted_fetch_metadata_fixture(true).await;
    }

    #[tokio::test]
    async fn cancelled_stream_body_reaches_response_callbacks_once() {
        cancelled_stream_body_fixture(false).await;
    }

    #[tokio::test]
    async fn stealth_cancelled_stream_body_reaches_response_callbacks_once() {
        cancelled_stream_body_fixture(true).await;
    }

    /// #1875: a streamed SSE body the page cancels never reached clean EOF,
    /// so response callbacks (and the opt-in raw capture) never saw it.
    async fn cancelled_stream_body_fixture(stealth: bool) {
        use axum::{
            body::Body,
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        use futures_util::StreamExt;
        use std::sync::{Arc, Mutex};
        use std::{convert::Infallible, time::Duration};

        let app = Router::new()
            .route(
                "/",
                get(|| async { axum::response::Html("<body>cancel fixture</body>") }),
            )
            .route(
                "/held",
                post(|| async {
                    let first = futures_util::stream::once(async {
                        Ok::<_, Infallible>("data: partial\n\n")
                    })
                    .chain(futures_util::stream::once(async {
                        std::future::pending::<Result<&'static str, Infallible>>().await
                    }));
                    (
                        [("content-type", "text/event-stream")],
                        Body::from_stream(first),
                    )
                        .into_response()
                }),
            )
            .route(
                "/complete",
                post(|| async {
                    (
                        [("content-type", "text/event-stream")],
                        "data: whole\n\ndata: [DONE]\n\n",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let context = Arc::new(obscura_browser::BrowserContext::with_storage_and_network(
            "cancelled-stream-fixture".to_owned(),
            None,
            stealth,
            None,
            None,
            true,
        ));
        let mut page = obscura_browser::Page::new("cancelled-stream-page".to_owned(), context);
        // (path, body, terminal marker, request-header names) per response.
        type Seen = Vec<(String, String, Option<String>, Vec<String>)>;
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let sink = Arc::clone(&seen);
        page.on_response(Arc::new(move |info, response| {
            let path = response.url.path().to_owned();
            if path == "/held" || path == "/complete" {
                sink.lock().unwrap().push((
                    path,
                    String::from_utf8_lossy(&response.body).into_owned(),
                    response
                        .headers
                        .get(obscura_js::ops::STREAM_TERMINAL_HEADER)
                        .cloned(),
                    {
                        let mut names: Vec<_> = info
                            .headers
                            .keys()
                            .map(|k| k.to_ascii_lowercase())
                            .collect();
                        names.sort();
                        names
                    },
                ));
            }
        }));
        let url = format!("http://{address}/");
        tokio::time::timeout(Duration::from_secs(5), page.navigate(&url))
            .await
            .expect("loopback navigation must finish")
            .unwrap();
        page.evaluate(
            r#"(() => {
                globalThis.__cgCancelDone = false;
                (async () => {
                    const held = await fetch('/held', { method: 'POST' });
                    const reader = held.body.getReader();
                    await reader.read();
                    await reader.cancel();
                    const complete = await fetch('/complete', {
                        method: 'POST',
                        headers: { 'x-cg-request-probe': '1' },
                    });
                    await complete.text();
                    globalThis.__cgCancelDone = true;
                })().catch(() => { globalThis.__cgCancelDone = 'error'; });
            })()"#,
        );
        for _ in 0..60 {
            page.settle(50).await;
            let done = page
                .evaluate("globalThis.__cgCancelDone === true")
                .as_bool()
                == Some(true);
            if done && seen.lock().unwrap().len() >= 2 {
                break;
            }
        }
        let seen = seen.lock().unwrap().clone();
        let held: Vec<_> = seen.iter().filter(|(path, ..)| path == "/held").collect();
        assert_eq!(
            held.len(),
            1,
            "cancelled body is reported exactly once: {seen:?}"
        );
        assert!(held[0].1.contains("data: partial"), "{seen:?}");
        assert_eq!(held[0].2.as_deref(), Some("cancelled"), "{seen:?}");
        let complete: Vec<_> = seen
            .iter()
            .filter(|(path, ..)| path == "/complete")
            .collect();
        assert_eq!(complete.len(), 1, "{seen:?}");
        assert!(complete[0].1.contains("data: [DONE]"), "{seen:?}");
        assert_eq!(
            complete[0].2, None,
            "a clean EOF stays an ordinary response"
        );
        // Response callbacks carry the request's headers, not the response's.
        assert!(
            complete[0]
                .3
                .iter()
                .any(|name| name == "x-cg-request-probe"),
            "{seen:?}"
        );
        for (.., names) in &seen {
            assert!(!names.iter().any(|name| name == "content-type"), "{seen:?}");
        }
        server.abort();
    }

    #[tokio::test]
    async fn pinned_chatgpt_aborts_open_http_body_and_recovers_on_same_page() {
        pinned_chatgpt_abort_sse_fixture(false).await;
    }

    #[tokio::test]
    async fn pinned_chatgpt_stealth_aborts_open_http_body_and_recovers_on_same_page() {
        pinned_chatgpt_abort_sse_fixture(true).await;
    }

    // Native receipts are captured by the host-only fixture, independently of
    // the JavaScript result and server-side connection release.
    fn assert_native_cancel_receipts(events: &[serde_json::Value], stealth: bool, source: &str) {
        let stages = events
            .iter()
            .map(|event| event["stage"].as_str().unwrap())
            .collect::<Vec<_>>();
        let transport = if stealth { "wreq" } else { "reqwest" };
        assert_eq!(stages.first(), Some(&"headers_observed"), "{events:?}");
        assert_eq!(stages.get(1), Some(&"resource_allocated"), "{events:?}");
        assert!(stages.contains(&"first_read_start"), "{events:?}");
        assert!(
            stages.contains(&"first_nonempty_native_result"),
            "{events:?}"
        );
        assert!(
            stages.contains(&"first_nonempty_js_branch_result"),
            "{events:?}"
        );
        assert!(!stages.contains(&"clean_eof"), "{events:?}");
        assert_eq!(stages.last(), Some(&"resource_dropped"), "{events:?}");
        assert_eq!(
            stages
                .iter()
                .filter(|&&stage| stage == "js_cancellation_observed")
                .count(),
            usize::from(source != "not_observed"),
            "{events:?}"
        );
        let terminal = events.last().unwrap();
        assert_eq!(terminal["outstanding"], 0);
        assert_eq!(terminal["peak"], 1);
        assert_eq!(terminal["rejected"], 0);
        assert_eq!(terminal["cancellation"], source);
        assert_eq!(terminal["js_receipt"], true);
        let sequence = &events[0]["sequence"];
        let mut previous_offset = 0;
        for event in events {
            assert_eq!(&event["sequence"], sequence);
            assert_eq!(event["transport"], transport);
            assert_eq!(event["status"], 200);
            let offset = event["offset_us"].as_u64().unwrap();
            assert!(offset >= previous_offset);
            previous_offset = offset;
        }
        if source != "not_observed" {
            let observed = stages
                .iter()
                .position(|&stage| stage == "js_cancellation_observed")
                .unwrap();
            let close = stages
                .iter()
                .position(|&stage| stage == "close_requested")
                .unwrap();
            assert!(observed < close, "{events:?}");
        }
    }

    async fn pinned_chatgpt_abort_sse_fixture(stealth: bool) {
        use axum::{
            body::Body,
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        use futures_util::StreamExt;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use std::{convert::Infallible, time::Duration};

        // Keep the first response open indefinitely. Only the actual abort
        // may terminate the client attempt; EOF cannot masquerade as abort.
        struct HeldBodyDrop(Arc<AtomicBool>);

        impl Drop for HeldBodyDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let observed = started.clone();
        let release_signal = released.clone();
        let app = Router::new()
            .route(
                "/",
                get(|| async { axum::response::Html("<body>abort fixture</body>") }),
            )
            .route(
                "/backend-api/conversation",
                post(move || {
                    let observed = observed.clone();
                    let release_signal = release_signal.clone();
                    async move {
                        let first = futures_util::stream::once(async move {
                            observed.store(true, Ordering::SeqCst);
                            Ok::<_, Infallible>("data: interrupted\n\n")
                        });
                        let drop_guard = HeldBodyDrop(release_signal);
                        let held = first.chain(futures_util::stream::once(async move {
                            let _drop_guard = drop_guard;
                            std::future::pending::<Result<&'static str, Infallible>>().await
                        }));
                        (
                            [("content-type", "text/event-stream")],
                            Body::from_stream(held),
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/fresh",
                get(|| async {
                    (
                        [("content-type", "text/event-stream")],
                        "data: fresh\n\ndata: [DONE]\n\n",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // Local-network permission belongs only to this disposable context.
        let context = Arc::new(obscura_browser::BrowserContext::with_storage_and_network(
            "chatgpt-abort-fixture".to_owned(),
            None,
            stealth,
            None,
            None,
            true,
        ));
        let mut page = obscura_browser::Page::new("abort-fixture-page".to_owned(), context);
        let script = include_str!("chatgpt_streams.js")
            .replace(
                "location.protocol !== 'https:'",
                "location.protocol !== 'http:'",
            )
            .replace("['chatgpt.com', 'www.chatgpt.com']", "['127.0.0.1']")
            .replace("['', '443']", &format!("['{}']", address.port()));
        page.add_preload_script(&script);
        let origin = format!("http://{address}");
        let receipts = obscura_js::ops::NativeStreamReceiptFixture::begin(&origin);
        let url = format!("{origin}/");
        tokio::time::timeout(Duration::from_secs(5), page.navigate(&url))
            .await
            .expect("loopback navigation must finish")
            .unwrap();
        assert_eq!(
            page.evaluate("ReadableStream.__chatGatewayPullCompat === true")
                .as_bool(),
            Some(true)
        );
        page.evaluate(
            r#"(() => {
                globalThis.__cgAbortController = new AbortController();
                globalThis.__cgAbortPhase = 'fetch';
                (async () => {
                    try {
                        const response = await fetch('/backend-api/conversation', {
                            method: 'POST',
                            signal: __cgAbortController.signal
                        });
                        const clone = response.clone();
                        // Attach both handlers immediately: the clone must not
                        // silently complete or produce an unhandled rejection.
                        clone.text().then(
                            () => { globalThis.__cgCloneAbortResult = {completed: true}; },
                            error => { globalThis.__cgCloneAbortResult = {aborted: error.name === 'AbortError'}; }
                        );
                        const stream = response.body;
                        const reader = stream.getReader();
                        globalThis.__cgAbortPhase = 'reader';
                        // The pinned engine may resolve fetch before buffering
                        // the body. Read until error or EOF, not just one chunk.
                        for (let i = 0; i < 32; i++) {
                            if ((await reader.read()).done) break;
                        }
                        globalThis.__cgAbortResult = {completed: true};
                    } catch (error) {
                        globalThis.__cgAbortResult = {
                            aborted: error.name === 'AbortError',
                            phase: __cgAbortPhase
                        };
                    }
                })();
            })()"#,
        );
        for _ in 0..40 {
            page.settle(50).await;
            if started.load(Ordering::SeqCst)
                && receipts
                    .events()
                    .iter()
                    .any(|event| event["stage"] == "first_nonempty_js_branch_result")
                && page
                    .evaluate("globalThis.__cgAbortPhase === 'reader'")
                    .as_bool()
                    == Some(true)
            {
                break;
            }
        }
        assert!(
            started.load(Ordering::SeqCst),
            "server must begin delivering the held body before abort"
        );
        assert_eq!(
            page.evaluate("globalThis.__cgAbortPhase === 'reader'")
                .as_bool(),
            Some(true),
            "original reader and clone consumer must exist before abort"
        );
        assert_eq!(
            page.evaluate("globalThis.__cgCloneAbortResult === undefined")
                .as_bool(),
            Some(true),
            "clone consumption must still be pending"
        );
        assert_eq!(
            page.evaluate("globalThis.__cgAbortResult === undefined")
                .as_bool(),
            Some(true),
            "held request must still be pending"
        );
        assert!(
            !released.load(Ordering::SeqCst),
            "server response must remain owned before abort"
        );
        assert!(receipts
            .events()
            .iter()
            .any(|event| event["stage"] == "first_nonempty_js_branch_result"));
        page.evaluate("__cgAbortController.abort()");
        let mut aborted = serde_json::Value::Null;
        let mut clone_aborted = serde_json::Value::Null;
        for _ in 0..40 {
            page.settle(50).await;
            aborted = page.evaluate("globalThis.__cgAbortResult ?? null");
            clone_aborted = page.evaluate("globalThis.__cgCloneAbortResult ?? null");
            if !aborted.is_null() && !clone_aborted.is_null() {
                break;
            }
        }
        assert_eq!(aborted["aborted"].as_bool(), Some(true), "{aborted}");
        assert_eq!(aborted["phase"].as_str(), Some("reader"));
        assert_eq!(clone_aborted, serde_json::json!({"aborted": true}));

        // Observe ownership release while the page, browser context and
        // server are still alive. Neither EOF nor fixture teardown can pass.
        // settle() may return immediately at JS quiescence; allow the server
        // task to observe transport closure within the original 2s budget.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !released.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            let next = (tokio::time::Instant::now() + Duration::from_millis(50)).min(deadline);
            page.settle(50).await;
            tokio::time::sleep_until(next).await;
        }
        assert!(
            released.load(Ordering::SeqCst),
            "aborted HTTP response body must be dropped before fresh request"
        );

        assert_native_cancel_receipts(&receipts.events(), stealth, "abort_signal_delivered");
        page.evaluate(
            r#"(() => {
                (async () => {
                    const response = await fetch('/fresh');
                    const stream = response.body;
                    const reader = stream.getReader();
                    let text = '';
                    let done = false;
                    for (let i = 0; i < 32; i++) {
                        const part = await reader.read();
                        if (part.done) { done = true; break; }
                        text += new TextDecoder().decode(part.value);
                    }
                    globalThis.__cgRecovery = {
                        status: response.status,
                        text, done, same: response.body === stream
                    };
                })().catch(() => { globalThis.__cgRecovery = {error: true}; });
            })()"#,
        );
        let mut recovery = serde_json::Value::Null;
        for _ in 0..40 {
            page.settle(50).await;
            recovery = page.evaluate("globalThis.__cgRecovery ?? null");
            if !recovery.is_null() {
                break;
            }
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert_eq!(
            recovery,
            serde_json::json!({
                "status": 200,
                "text": "data: fresh\n\ndata: [DONE]\n\n",
                "done": true,
                "same": true
            })
        );
    }

    #[tokio::test]
    async fn pinned_chatgpt_reqwest_reader_cancel_releases_held_body() {
        pinned_chatgpt_release_sse_fixture(false, false).await;
    }

    #[tokio::test]
    async fn pinned_chatgpt_stealth_reader_cancel_releases_held_body() {
        pinned_chatgpt_release_sse_fixture(true, false).await;
    }

    #[tokio::test]
    async fn pinned_chatgpt_reqwest_page_drop_releases_held_body() {
        pinned_chatgpt_release_sse_fixture(false, true).await;
    }

    #[tokio::test]
    async fn pinned_chatgpt_stealth_page_drop_releases_held_body() {
        pinned_chatgpt_release_sse_fixture(true, true).await;
    }

    async fn pinned_chatgpt_release_sse_fixture(stealth: bool, destroy_page: bool) {
        use axum::{
            body::Body,
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        use futures_util::StreamExt;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use std::{convert::Infallible, time::Duration};

        // Keep the first response open indefinitely. Only the actual abort
        // may terminate the client attempt; EOF cannot masquerade as abort.
        struct HeldBodyDrop(Arc<AtomicBool>);

        impl Drop for HeldBodyDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let observed = started.clone();
        let release_signal = released.clone();
        let app = Router::new()
            .route(
                "/",
                get(|| async { axum::response::Html("<body>abort fixture</body>") }),
            )
            .route(
                "/backend-api/conversation",
                post(move || {
                    let observed = observed.clone();
                    let release_signal = release_signal.clone();
                    async move {
                        let first = futures_util::stream::once(async move {
                            observed.store(true, Ordering::SeqCst);
                            Ok::<_, Infallible>("data: interrupted\n\n")
                        });
                        let drop_guard = HeldBodyDrop(release_signal);
                        let held = first.chain(futures_util::stream::once(async move {
                            let _drop_guard = drop_guard;
                            std::future::pending::<Result<&'static str, Infallible>>().await
                        }));
                        (
                            [("content-type", "text/event-stream")],
                            Body::from_stream(held),
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/fresh",
                get(|| async {
                    (
                        [("content-type", "text/event-stream")],
                        "data: fresh\n\ndata: [DONE]\n\n",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // Local-network permission belongs only to this disposable context.
        let context = Arc::new(obscura_browser::BrowserContext::with_storage_and_network(
            "chatgpt-abort-fixture".to_owned(),
            None,
            stealth,
            None,
            None,
            true,
        ));
        let mut page =
            obscura_browser::Page::new("release-fixture-page".to_owned(), Arc::clone(&context));
        let script = include_str!("chatgpt_streams.js")
            .replace(
                "location.protocol !== 'https:'",
                "location.protocol !== 'http:'",
            )
            .replace("['chatgpt.com', 'www.chatgpt.com']", "['127.0.0.1']")
            .replace("['', '443']", &format!("['{}']", address.port()));
        page.add_preload_script(&script);
        let origin = format!("http://{address}");
        let receipts = obscura_js::ops::NativeStreamReceiptFixture::begin(&origin);
        let url = format!("{origin}/");
        tokio::time::timeout(Duration::from_secs(5), page.navigate(&url))
            .await
            .expect("loopback navigation must finish")
            .unwrap();
        assert_eq!(
            page.evaluate("ReadableStream.__chatGatewayPullCompat === true")
                .as_bool(),
            Some(true)
        );
        page.evaluate(
            r#"(() => {
                (async () => {
                    const response = await fetch('/backend-api/conversation', {method: 'POST'});
                    const reader = response.body.getReader();
                    globalThis.__cgHeldReader = reader;
                    const first = await reader.read();
                    globalThis.__cgHeldPrefix = !first.done && first.value.length > 0;
                    globalThis.__cgHeldPending = reader.read().then(
                        result => { globalThis.__cgHeldCancelled = result.done; },
                        () => { globalThis.__cgHeldCancelled = false; }
                    );
                })().catch(() => { globalThis.__cgHeldPrefix = false; });
            })()"#,
        );
        for _ in 0..40 {
            let next = tokio::time::Instant::now() + Duration::from_millis(50);
            page.settle(50).await;
            if page
                .evaluate("globalThis.__cgHeldPrefix === true")
                .as_bool()
                == Some(true)
            {
                break;
            }
            tokio::time::sleep_until(next).await;
        }
        assert!(started.load(Ordering::SeqCst));
        assert_eq!(
            page.evaluate("globalThis.__cgHeldPrefix").as_bool(),
            Some(true)
        );
        assert!(!released.load(Ordering::SeqCst));
        assert_eq!(
            page.evaluate("globalThis.__cgHeldCancelled === undefined")
                .as_bool(),
            Some(true)
        );
        if destroy_page {
            // Keep context and server alive. Page destruction, not context
            // shutdown or normal EOF, must release the outstanding resource.
            drop(page);
            page = obscura_browser::Page::new("replacement-page".to_owned(), context);
            page.add_preload_script(&script);
            tokio::time::timeout(Duration::from_secs(5), page.navigate(&url))
                .await
                .expect("replacement navigation must finish")
                .unwrap();
        } else {
            page.evaluate("__cgHeldReader.cancel()");
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !released.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            let next = (tokio::time::Instant::now() + Duration::from_millis(50)).min(deadline);
            page.settle(50).await;
            tokio::time::sleep_until(next).await;
        }
        assert!(released.load(Ordering::SeqCst), "held body leaked");
        if !destroy_page {
            for _ in 0..40 {
                page.settle(50).await;
                if page
                    .evaluate("globalThis.__cgHeldCancelled === true")
                    .as_bool()
                    == Some(true)
                {
                    break;
                }
            }
            assert_eq!(
                page.evaluate("globalThis.__cgHeldCancelled").as_bool(),
                Some(true)
            );
        } else {
            assert_eq!(
                page.evaluate("globalThis.__cgHeldReader === undefined")
                    .as_bool(),
                Some(true)
            );
        }
        assert_native_cancel_receipts(
            &receipts.events(),
            stealth,
            if destroy_page {
                "not_observed"
            } else {
                "last_branch_released"
            },
        );
        page.evaluate(
            r#"(() => {
                fetch('/fresh').then(response => response.text()).then(
                    text => { globalThis.__cgReleaseRecovery = text; },
                    () => { globalThis.__cgReleaseRecovery = false; }
                );
            })()"#,
        );
        let mut result = serde_json::Value::Null;
        for _ in 0..40 {
            page.settle(50).await;
            result = page.evaluate("globalThis.__cgReleaseRecovery ?? null");
            if !result.is_null() {
                break;
            }
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert_eq!(result, serde_json::json!("data: fresh\n\ndata: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn pinned_meta_response_body_keeps_the_original_consumed_stream() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<body>response contract fixture</body>")
            .await
            .unwrap();
        // Permit only this data-origin fixture; production script stays
        // exact-HTTPS Meta AI scoped and leaves native Response untouched.
        let script = include_str!("metaai_response.js")
            .replace(
                "location.protocol !== 'https:'",
                "location.protocol !== 'data:'",
            )
            .replace("['meta.ai', 'www.meta.ai']", "['']");
        page.evaluate(&script);
        let result = page.evaluate(
            r#"(() => {
                const response = new Response('synthetic body');
                const stream = response.body;
                stream.getReader();
                return {same: response.body === stream, used: response.bodyUsed};
            })()"#,
        );
        assert_eq!(result["same"].as_bool(), Some(true));
        assert_eq!(result["used"].as_bool(), Some(true));
    }
}
