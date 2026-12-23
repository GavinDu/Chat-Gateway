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
/// On timeout carry on: the draft check still fails closed.
const HYDRATION_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
const HYDRATION_POLL: std::time::Duration = std::time::Duration::from_millis(200);
/// Only Qwen's own origin is waited on; any other document counts as ready.
pub(crate) const HYDRATED_COMPOSER_JS: &str = "(() => { if (location.origin !== 'https://chat.qwen.ai') return true; const t = document.querySelector('textarea'); return Boolean(t && Object.keys(t).some(k => k.startsWith('__reactProps$'))); })()";

async fn wait_for_hydrated_composer(page: &mut Page) {
    let started = std::time::Instant::now();
    while started.elapsed() < HYDRATION_WAIT {
        if page.evaluate(HYDRATED_COMPOSER_JS).as_bool() == Some(true) {
            return;
        }
        common::drive_page(page, HYDRATION_POLL).await;
    }
    tracing::warn!(
        provider = "qwen",
        stage = "composer_hydration",
        waited_ms = started.elapsed().as_millis() as u64,
        "Qwen composer did not hydrate before typing"
    );
}

#[cfg(test)]
mod hydration_tests {
    use super::HYDRATED_COMPOSER_JS;

    #[tokio::test]
    async fn hydration_marker_is_detected_only_on_a_react_owned_textarea() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,%3Ctextarea%3E%3C%2Ftextarea%3E")
            .await
            .unwrap();
        // Off Qwen's origin (fixtures, other providers) there is nothing to wait for.
        assert_eq!(page.evaluate(HYDRATED_COMPOSER_JS).as_bool(), Some(true));
        // The marker check itself, with the origin gate removed.
        let marker_only = HYDRATED_COMPOSER_JS.replace(
            "if (location.origin !== 'https://chat.qwen.ai') return true; ",
            "",
        );
        assert_ne!(marker_only, HYDRATED_COMPOSER_JS);
        assert_eq!(page.evaluate(&marker_only).as_bool(), Some(false));
        page.evaluate("document.querySelector('textarea')['__reactProps$abc'] = {}");
        assert_eq!(page.evaluate(&marker_only).as_bool(), Some(true));
    }
}
