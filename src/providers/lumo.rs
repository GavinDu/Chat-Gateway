use crate::config::ProviderConfig;
use crate::providers::common::{self, SelectorSet};
use crate::providers::{AdapterSelectors, SiteAdapter};
use anyhow::Result;
use async_trait::async_trait;
use obscura_core::Page;

/// Proton Lumo - lumo.proton.me. The page encrypts the chat itself; the gateway only drives the composer and reads the rendered answer.
pub struct LumoAdapter {
    pub cfg: ProviderConfig,
}

/// Generated from `provider-dom/lumo.yaml` by build.rs; edit the YAML.
pub(crate) mod dom {
    include!(concat!(env!("OUT_DIR"), "/provider_dom/lumo.rs"));
}

pub const SELECTORS: SelectorSet = SelectorSet {
    url: "https://lumo.proton.me",
    picker: dom::PICKER,
    input: dom::INPUT,
    send: dom::SEND,
    response: dom::RESPONSE,
    model_keywords: dom::MODEL_KEYWORDS,
    model_pairs: dom::MODEL_PAIRS,
};

#[async_trait(?Send)]
impl SiteAdapter for LumoAdapter {
    fn name(&self) -> &str {
        "lumo"
    }
    fn aliases(&self) -> &[String] {
        &self.cfg.models
    }
    fn strip_citations(&self) -> bool {
        false
    }

    async fn discover_models(&self, page: &mut Page) -> Result<Vec<String>> {
        common::discover_models(page, &SELECTORS, &self.cfg.models, &self.cfg.selectors).await
    }

    async fn send_prompt(&self, page: &mut Page, prompt: &str) -> Result<()> {
        let sent = common::send_prompt(
            self.name(),
            page,
            &SELECTORS.effective(&self.cfg.selectors),
            prompt,
        )
        .await;
        // Page errors around the send (content-free probe, #2176).
        crate::browser::pool::log_qwen_navigation_probe(page, "lumo", "after_send", sent.is_ok());
        sent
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

/// Proton serves each signed-in account under `/u/<slot>/` and keeps its
/// session as localStorage `ps-<slot>`; at the bare origin the app does not
/// open that session and shows no composer (#2176). Reads only key names.
const SESSION_SLOT_JS: &str = r#"(() => {
  try {
    if (location.origin !== 'https://lumo.proton.me') return null;
    const at = /^\/u\/([0-9])(?:\/|$)/.exec(location.pathname);
    const path = at ? 'slot' : location.pathname === '/' ? 'root'
      : /^\/guest(?:\/|$)/.test(location.pathname) ? 'guest' : 'other';
    const slots = [];
    for (let i = 0; i < localStorage.length; i++) {
      const key = /^ps-([0-9])$/.exec(localStorage.key(i) || '');
      if (key) slots.push(Number(key[1]));
    }
    slots.sort((a, b) => a - b);
    return JSON.stringify({ path, slots });
  } catch (_) { return null; }
})()"#;

/// The slot to open: the lowest saved one, unless already on a slot path.
fn slot_to_open(raw: &str) -> (Option<&'static str>, Option<u64>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (None, None);
    };
    let path = match value["path"].as_str() {
        Some("slot") => Some("slot"),
        Some("root") => Some("root"),
        Some("guest") => Some("guest"),
        Some("other") => Some("other"),
        _ => None,
    };
    if path == Some("slot") {
        return (path, None);
    }
    let slot = value["slots"]
        .as_array()
        .and_then(|slots| slots.first())
        .and_then(serde_json::Value::as_u64)
        .filter(|slot| *slot <= 9);
    (path, slot)
}

/// Open the signed-in Proton session slot before waiting for the composer.
pub(crate) async fn open_signed_in_slot(page: &mut Page) -> Result<()> {
    let raw = page.evaluate(SESSION_SLOT_JS);
    let (path, slot) = raw.as_str().map(slot_to_open).unwrap_or((None, None));
    // Content-free: a path category and a slot digit only.
    tracing::info!(
        provider = "lumo",
        path = path.unwrap_or("unknown"),
        slot,
        "Lumo page before the composer wait"
    );
    if let Some(slot) = slot {
        page.goto(&format!("https://lumo.proton.me/u/{slot}/"))
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod slot_tests {
    use super::slot_to_open;

    #[test]
    fn the_lowest_saved_slot_is_opened_unless_already_on_one() {
        assert_eq!(
            slot_to_open(r#"{"path":"root","slots":[1,3]}"#),
            (Some("root"), Some(1))
        );
        assert_eq!(
            slot_to_open(r#"{"path":"slot","slots":[1]}"#),
            (Some("slot"), None)
        );
        assert_eq!(
            slot_to_open(r#"{"path":"root","slots":[]}"#),
            (Some("root"), None)
        );
        assert_eq!(slot_to_open(r#"{"path":"x","slots":[12]}"#), (None, None));
        assert_eq!(slot_to_open("not json"), (None, None));
    }
}
