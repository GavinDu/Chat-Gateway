use crate::config::ProviderConfig;
use crate::providers::common::{self, SelectorSet};
use crate::providers::{AdapterSelectors, SiteAdapter};
use anyhow::Result;
use async_trait::async_trait;
use obscura_core::Page;

/// Qwen - chat.qwen.ai. Model dropdown top-left; discovered labels like qwen3-235b.
pub struct QwenAdapter {
    pub cfg: ProviderConfig,
}

/// Generated from `provider-dom/qwen.yaml` by build.rs; edit the YAML.
pub(crate) mod dom {
    include!(concat!(env!("OUT_DIR"), "/provider_dom/qwen.rs"));
}

pub const SELECTORS: SelectorSet = SelectorSet {
    url: "https://chat.qwen.ai",
    picker: dom::PICKER,
    input: dom::INPUT,
    send: dom::SEND,
    response: dom::RESPONSE,
    model_keywords: dom::MODEL_KEYWORDS,
    model_pairs: dom::MODEL_PAIRS,
};

#[async_trait(?Send)]
impl SiteAdapter for QwenAdapter {
    fn name(&self) -> &str {
        "qwen"
    }
    fn aliases(&self) -> &[String] {
        &self.cfg.models
    }
    fn model_pairs(&self) -> &[(&str, &str)] {
        SELECTORS.model_pairs
    }

    async fn select_model(&self, page: &mut Page, model: &str) -> Result<()> {
        common::select_model(page, SELECTORS.model_pairs, model, &self.cfg.models).await
    }
    fn strip_citations(&self) -> bool {
        false
    }

    async fn discover_models(&self, page: &mut Page) -> Result<Vec<String>> {
        common::discover_models(page, &SELECTORS, &self.cfg.models, &self.cfg.selectors).await
    }

    async fn send_prompt(&self, page: &mut Page, prompt: &str) -> Result<()> {
        wait_for_hydrated_composer(page).await;
        common::send_prompt(
            self.name(),
            page,
            &SELECTORS.effective(&self.cfg.selectors),
            prompt,
        )
        .await
    }

    fn response_text(&self, page: &Page) -> Option<String> {
        common::response_text(
            page,
            &SELECTORS.effective(&self.cfg.selectors).response_refs(),
        )
    }

    fn selectors(&self) -> AdapterSelectors {
        SELECTORS.effective(&self.cfg.selectors).adapter_selectors()
    }
    fn selector_set(&self) -> &common::SelectorSet {
        &SELECTORS
    }
    fn effective_selectors(&self) -> common::EffectiveSelectorSet {
        SELECTORS.effective(&self.cfg.selectors)
    }
}

/// Qwen server-renders its textarea before React hydrates it. Text typed
/// into the pre-hydration element is discarded when React takes over, so the
/// draft check then sees an empty composer (#2084). React marks hydrated DOM
/// nodes with `__reactProps$` keys; wait for that on the textarea, bounded.
///
/// Signed in, the page also reloads itself shortly after the session restore
/// (observed live: two extra document loads within ~3 s), which discards a
/// draft typed into an already hydrated textarea. So the hydrated composer
/// must also survive a settle window on the same document; a reload is
/// detected by `performance.timeOrigin` changing, without writing anything
/// into the page. On timeout carry on: the draft check still fails closed.
const HYDRATION_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
const HYDRATION_POLL: std::time::Duration = std::time::Duration::from_millis(200);
const HYDRATION_SETTLE: std::time::Duration = std::time::Duration::from_millis(2500);
/// `off` (not Qwen's origin: fixtures, other providers), `hydrated` or
/// `pending`, plus the current document's time origin.
pub(crate) const HYDRATED_COMPOSER_JS: &str = "(() => { const doc = performance.timeOrigin; if (location.origin !== 'https://chat.qwen.ai') return { state: 'off', doc }; const t = document.querySelector('textarea'); return { state: (t && Object.keys(t).some(k => k.startsWith('__reactProps$'))) ? 'hydrated' : 'pending', doc }; })()";

async fn wait_for_hydrated_composer(page: &mut Page) {
    let started = std::time::Instant::now();
    let mut document: Option<f64> = None;
    let mut reloads = 0u32;
    let mut hydrated_since: Option<std::time::Instant> = None;
    while started.elapsed() < HYDRATION_WAIT {
        let probe = page.evaluate(HYDRATED_COMPOSER_JS);
        let state = probe
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("pending");
        if state == "off" {
            return;
        }
        let current = probe.get("doc").and_then(|v| v.as_f64());
        if current != document {
            if document.is_some() {
                reloads += 1;
            }
            document = current;
            hydrated_since = None;
        }
        if state == "hydrated" {
            let since = *hydrated_since.get_or_insert_with(std::time::Instant::now);
            if since.elapsed() >= HYDRATION_SETTLE {
                tracing::info!(
                    provider = "qwen",
                    stage = "composer_hydration",
                    waited_ms = started.elapsed().as_millis() as u64,
                    reloads,
                    "Qwen composer hydrated and settled"
                );
                return;
            }
        } else {
            hydrated_since = None;
        }
        common::drive_page(page, HYDRATION_POLL).await;
    }
    tracing::warn!(
        provider = "qwen",
        stage = "composer_hydration",
        waited_ms = started.elapsed().as_millis() as u64,
        reloads,
        "Qwen composer did not hydrate and settle before typing"
    );
}

#[cfg(test)]
mod hydration_tests {
    use super::HYDRATED_COMPOSER_JS;

    fn state(page: &obscura_core::Page, script: &str) -> (String, Option<f64>) {
        let probe = page.evaluate(script);
        (
            probe["state"].as_str().unwrap_or_default().to_string(),
            probe["doc"].as_f64(),
        )
    }

    #[tokio::test]
    async fn hydration_probe_reports_marker_state_and_document_identity() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,%3Ctextarea%3E%3C%2Ftextarea%3E")
            .await
            .unwrap();
        // Off Qwen's origin (fixtures, other providers) there is nothing to wait for.
        let (off, first_doc) = state(&page, HYDRATED_COMPOSER_JS);
        assert_eq!(off, "off");
        assert!(first_doc.is_some(), "time origin identifies the document");
        // The marker check itself, with the origin gate removed.
        let marker_only = HYDRATED_COMPOSER_JS.replace(
            "if (location.origin !== 'https://chat.qwen.ai') return { state: 'off', doc }; ",
            "",
        );
        assert_ne!(marker_only, HYDRATED_COMPOSER_JS);
        assert_eq!(state(&page, &marker_only).0, "pending");
        page.evaluate("document.querySelector('textarea')['__reactProps$abc'] = {}");
        assert_eq!(state(&page, &marker_only).0, "hydrated");
        // A reload is a new document with a new time origin.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        page.goto("data:text/html,%3Ctextarea%3E%3C%2Ftextarea%3E")
            .await
            .unwrap();
        let (_, second_doc) = state(&page, &marker_only);
        assert!(second_doc.is_some());
        assert_ne!(
            first_doc, second_doc,
            "navigation must change the document identity"
        );
        assert_eq!(state(&page, &marker_only).0, "pending");
    }
}

#[cfg(test)]
mod xhr_page_accessor_tests {
    /// Monitoring SDKs on provider pages (Qwen: Alibaba's API tracker)
    /// install getter-only XHR response accessors on the prototype. Obscura's
    /// own XHR bookkeeping threw on them, so every Qwen API call failed as
    /// "Network Error" and the signed-in page looped between `/` and its
    /// sign-in route. Both open() and the completion path must keep working.
    #[tokio::test]
    async fn xhr_survives_page_installed_getter_only_response_accessors() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<p>fixture</p>").await.unwrap();
        let opened = page.evaluate(
            r#"(() => {
                // The page keeps the original descriptors, as a monitoring SDK
                // does, and reads the real state through them.
                const original = {};
                for (const name of ['readyState', 'status', 'statusText', 'responseText', 'responseURL', 'response']) {
                    original[name] = Object.getOwnPropertyDescriptor(XMLHttpRequest.prototype, name);
                    Object.defineProperty(XMLHttpRequest.prototype, name, { get() { return 'page-accessor'; }, configurable: true });
                }
                window.__xhr = null;
                try {
                    const x = new XMLHttpRequest();
                    // A refused address exercises the completion path offline.
                    x.open('GET', 'http://127.0.0.1:9/refused');
                    const afterOpen = original.readyState.get.call(x);
                    x.onloadend = () => {
                        window.__xhr = {
                            done: original.readyState.get.call(x),
                            status: original.status.get.call(x),
                        };
                    };
                    x.send();
                    return afterOpen;
                } catch (e) {
                    return 'throw: ' + e.message;
                }
            })()"#,
        );
        assert_eq!(opened.as_f64(), Some(1.0), "{opened}");
        for _ in 0..40 {
            crate::providers::common::drive_page(&mut page, std::time::Duration::from_millis(50))
                .await;
            if !page.evaluate("window.__xhr").is_null() {
                break;
            }
        }
        let result = page.evaluate("window.__xhr");
        assert_eq!(result["done"].as_f64(), Some(4.0), "{result}");
        assert_eq!(result["status"].as_f64(), Some(0.0), "{result}");
    }

    /// Alibaba's tracker on chat.qwen.ai wraps native XHR prototype accessors
    /// and calls the original descriptor's get/set. Obscura had no prototype
    /// accessors, so `new XMLHttpRequest()` threw on the live page (#2144).
    #[tokio::test]
    async fn xhr_works_through_page_wrappers_of_native_accessors() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<p>fixture</p>").await.unwrap();
        let opened = page.evaluate(
            r#"(() => {
                const proto = XMLHttpRequest.prototype;
                const base = {};
                for (const name of ['responseType', 'readyState', 'onreadystatechange']) {
                    base[name] = Object.getOwnPropertyDescriptor(proto, name);
                    Object.defineProperty(proto, name, {
                        get() { return base[name].get.call(this); },
                        set: base[name].set ? function (value) { base[name].set.call(this, value); } : undefined,
                        configurable: true,
                    });
                }
                window.__xhr = null;
                try {
                    const x = new XMLHttpRequest();
                    x.responseType = 'json';
                    x.open('GET', 'http://127.0.0.1:9/refused');
                    x.onreadystatechange = () => {
                        if (x.readyState === 4) window.__xhr = { done: x.readyState, type: x.responseType };
                    };
                    x.send();
                    return x.readyState;
                } catch (e) {
                    return 'throw: ' + e.message;
                }
            })()"#,
        );
        assert_eq!(opened.as_f64(), Some(1.0), "{opened}");
        for _ in 0..40 {
            crate::providers::common::drive_page(&mut page, std::time::Duration::from_millis(50))
                .await;
            if !page.evaluate("window.__xhr").is_null() {
                break;
            }
        }
        let result = page.evaluate("window.__xhr");
        assert_eq!(result["done"].as_f64(), Some(4.0), "{result}");
        assert_eq!(result["type"].as_str(), Some("json"), "{result}");
    }
}
