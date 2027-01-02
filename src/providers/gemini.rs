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
    new_chat: dom::NEW_CHAT,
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

#[cfg(test)]
mod redesigned_reply_tests {
    /// #2276: the 2026-12 redesign puts the reply in a
    /// `section[data-test-id=model-response]` whose first div holds the body
    /// and whose toolbar holds labelled buttons. Only the body is read, and
    /// the latest reply wins over an earlier one.
    #[tokio::test]
    async fn reads_the_latest_reply_body_without_toolbar_labels() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let turn = |body: &str| {
            format!(
                "<article><section data-test-id='user-query'><p>synthetic question</p></section>\
                 <section data-test-id='model-response'><div><div><p><span>{body}</span></p></div></div>\
                 <div role='toolbar' aria-label='actions'><button aria-label='copy'><span>Copy reply</span></button></div>\
                 </section></article>"
            )
        };
        let html = format!(
            "<html><body>{}{}</body></html>",
            turn("FIRST_REPLY"),
            turn("SYNTHETIC_RESPONSE")
        );
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let text = super::common::response_text(&page, super::SELECTORS.response);
        assert_eq!(text.as_deref().map(str::trim), Some("SYNTHETIC_RESPONSE"));
    }
}
