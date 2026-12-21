use crate::config::ProviderConfig;
use crate::providers::common::{self, SelectorSet};
use crate::providers::{AdapterSelectors, SiteAdapter};
use anyhow::Result;
use async_trait::async_trait;
use obscura_core::Page;

/// Gemini - gemini.google.com. rich-textarea custom element; <model-response> answers.
pub struct GeminiAdapter {
    pub cfg: ProviderConfig,
}

/// Generated from `provider-dom/gemini.yaml` by build.rs; edit the YAML.
pub(crate) mod dom {
    include!(concat!(env!("OUT_DIR"), "/provider_dom/gemini.rs"));
}

pub const SELECTORS: SelectorSet = SelectorSet {
    url: "https://gemini.google.com",
    picker: dom::PICKER,
    input: dom::INPUT,
    send: dom::SEND,
    response: dom::RESPONSE,
    model_keywords: dom::MODEL_KEYWORDS,
    model_pairs: dom::MODEL_PAIRS,
};

#[async_trait(?Send)]
impl SiteAdapter for GeminiAdapter {
    fn name(&self) -> &str {
        "gemini"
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
