use crate::config::ProviderConfig;
use crate::providers::common::{self, SelectorSet};
use crate::providers::{AdapterSelectors, SiteAdapter};
use anyhow::Result;
use async_trait::async_trait;
use obscura_core::Page;

/// An observed first-party Meta AI document HTTP 403 at browser bootstrap.
/// This is not a login-expiry signal and does not reveal page or account data.
#[derive(Debug)]
pub struct MetaAiDocumentDeniedError;

impl std::fmt::Display for MetaAiDocumentDeniedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Meta AI document denied by HTTP 403 before composer readiness")
    }
}

impl std::error::Error for MetaAiDocumentDeniedError {}

/// Account state from Meta AI's own server-rendered document (#1329).
///
/// The first-party `GET https://www.meta.ai/` document embeds its viewer
/// state in the Next.js flight payload (`self.__next_f`): `isAuthenticated`,
/// `isLoggedIn` and `isLoggedOut` booleans. Signed in requires all three to
/// agree. An anonymous reply, a WebSocket upgrade or cookies are never
/// evidence. The read is in-page and read-only: no request, navigation or
/// chat, and only fixed boolean categories leave the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetaAiAccountState {
    SignedIn,
    SignedOut,
    /// Flags absent, conflicting or off-origin: never a verdict.
    Undetermined,
}

/// Returns `{"origin": bool, "<flag>": "true"|"false"|"absent"|"conflict"}`.
pub(crate) const METAAI_ACCOUNT_STATE_JS: &str = r#"(() => {
  const origin = location.protocol === 'https:' && location.hostname === 'www.meta.ai';
  const result = { origin };
  if (!origin) return result;
  const chunks = [];
  const flight = self.__next_f;
  if (Array.isArray(flight)) {
    for (const entry of flight) {
      if (Array.isArray(entry) && typeof entry[1] === 'string') chunks.push(entry[1]);
    }
  }
  if (!chunks.length) {
    for (const script of document.querySelectorAll('script:not([src])')) chunks.push(script.textContent || '');
  }
  for (const key of ['isAuthenticated', 'isLoggedIn', 'isLoggedOut']) {
    const pattern = new RegExp('\\\\?"' + key + '\\\\?":(true|false)\\b', 'g');
    const seen = new Set();
    for (const chunk of chunks) for (const match of chunk.matchAll(pattern)) seen.add(match[1]);
    result[key] = seen.size === 0 ? 'absent' : (seen.size === 1 ? [...seen][0] : 'conflict');
  }
  return result;
})()"#;

/// Classify the fixed-shape result of [`METAAI_ACCOUNT_STATE_JS`].
pub(crate) fn classify_metaai_account_state(observed: &serde_json::Value) -> MetaAiAccountState {
    if observed["origin"] != serde_json::Value::Bool(true) {
        return MetaAiAccountState::Undetermined;
    }
    let flag = |key: &str| observed[key].as_str().unwrap_or("absent");
    match (
        flag("isAuthenticated"),
        flag("isLoggedIn"),
        flag("isLoggedOut"),
    ) {
        ("true", "true", "false" | "absent") => MetaAiAccountState::SignedIn,
        ("false" | "absent", "false", "true" | "absent")
        | ("false" | "absent", "absent", "true") => MetaAiAccountState::SignedOut,
        _ => MetaAiAccountState::Undetermined,
    }
}

/// Read the account state of an existing Meta AI page.
pub(crate) fn metaai_account_state(page: &mut Page) -> MetaAiAccountState {
    if common::require_page_provider_origin("metaai", page).is_err() {
        return MetaAiAccountState::Undetermined;
    }
    classify_metaai_account_state(&page.evaluate(METAAI_ACCOUNT_STATE_JS))
}

/// Meta AI - www.meta.ai. Model switcher shows Llama 4 variants.
pub struct MetaAIAdapter {
    pub cfg: ProviderConfig,
}

/// Generated from `provider-dom/metaai.yaml` by build.rs; edit the YAML.
pub(crate) mod dom {
    include!(concat!(env!("OUT_DIR"), "/provider_dom/metaai.rs"));
}

/// A Meta AI page script with its selectors from `provider-dom/metaai.yaml`.
/// Apply before any caller data (a prompt) is substituted into the source.
pub(crate) fn page_script(source: &str) -> String {
    source
        .replace("__METAAI_EDITOR__", &common::js_string(dom::EDITOR))
        .replace(
            "__METAAI_LEXICAL_EDITOR__",
            &common::js_string(dom::LEXICAL_EDITOR),
        )
        .replace(
            "__METAAI_USER_TURN_CANDIDATES__",
            &common::js_string(dom::USER_TURN_CANDIDATES),
        )
        .replace("__METAAI_REPLY_BODY__", &common::js_string(dom::REPLY_BODY))
}

pub const SELECTORS: SelectorSet = SelectorSet {
    url: "https://www.meta.ai",
    picker: dom::PICKER,
    input: dom::INPUT,
    send: dom::SEND,
    response: dom::RESPONSE,
    new_chat: dom::NEW_CHAT,
    model_keywords: dom::MODEL_KEYWORDS,
    model_pairs: dom::MODEL_PAIRS,
};

#[async_trait(?Send)]
impl SiteAdapter for MetaAIAdapter {
    fn name(&self) -> &str {
        "metaai"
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

    fn response_probe(&self, page: &Page, check_body_challenge: bool) -> common::ResponseProbe {
        without_status_label(common::response_probe(
            page,
            &self.effective_selectors().response_refs(),
            check_body_challenge,
        ))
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

/// Between thinking and its answer the page shows only this control. It was
/// delivered as the whole answer when no answer followed (#2035).
const THINKING_LABEL: &str = "Show thinking";

fn without_status_label(mut probe: common::ResponseProbe) -> common::ResponseProbe {
    if probe
        .text
        .as_deref()
        .is_some_and(|text| text.trim() == THINKING_LABEL)
    {
        probe.text = None;
    }
    probe
}

#[cfg(test)]
mod status_label_tests {
    use super::{common::ResponseProbe, without_status_label};

    #[test]
    fn only_the_bare_thinking_label_is_dropped() {
        let text = |text: &str| {
            without_status_label(ResponseProbe {
                text: Some(text.to_owned()),
                ..ResponseProbe::default()
            })
            .text
        };
        assert_eq!(text("Show thinking\n"), None);
        assert_eq!(
            text("Show thinking about it").as_deref(),
            Some("Show thinking about it")
        );
        assert_eq!(text("answer").as_deref(), Some("answer"));
    }
}

#[cfg(test)]
mod account_state_tests {
    use super::{classify_metaai_account_state, MetaAiAccountState};
    use serde_json::json;

    #[test]
    fn signed_in_needs_every_first_party_flag_to_agree() {
        let observed = |a: &str, l: &str, o: &str| json!({"origin": true, "isAuthenticated": a, "isLoggedIn": l, "isLoggedOut": o});
        assert_eq!(
            classify_metaai_account_state(&observed("true", "true", "false")),
            MetaAiAccountState::SignedIn
        );
        assert_eq!(
            classify_metaai_account_state(&observed("false", "false", "true")),
            MetaAiAccountState::SignedOut
        );
        assert_eq!(
            classify_metaai_account_state(&observed("absent", "absent", "true")),
            MetaAiAccountState::SignedOut
        );
        for (a, l, o) in [
            ("true", "true", "true"),       // contradictory
            ("conflict", "true", "false"),  // mixed values on one page
            ("absent", "absent", "absent"), // schema changed or not loaded
            ("false", "true", "false"),     // half signed in
            ("true", "false", "false"),
        ] {
            assert_eq!(
                classify_metaai_account_state(&observed(a, l, o)),
                MetaAiAccountState::Undetermined,
                "{a} {l} {o}"
            );
        }
        let mut foreign = observed("true", "true", "false");
        foreign["origin"] = json!(false);
        assert_eq!(
            classify_metaai_account_state(&foreign),
            MetaAiAccountState::Undetermined
        );
        assert_eq!(
            classify_metaai_account_state(&json!(null)),
            MetaAiAccountState::Undetermined
        );
    }

    #[tokio::test]
    async fn in_page_reader_extracts_only_flag_categories_from_flight_and_scripts() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body>fixture</body></html>")
            .await
            .unwrap();
        // The reader refuses any page that is not https://www.meta.ai.
        assert_eq!(
            page.evaluate(super::METAAI_ACCOUNT_STATE_JS),
            json!({"origin": false})
        );
        // Same scan, with the origin gate rewritten for the local fixture.
        let reader = super::METAAI_ACCOUNT_STATE_JS.replace(
            "location.protocol === 'https:' && location.hostname === 'www.meta.ai'",
            "true",
        );
        page.evaluate(
            r#"self.__next_f = [[0], [1, '{"viewer":{"isAuthenticated":true,"isLoggedIn":true}}'],
                [1, '{"shell":{"isLoggedOut":false,"token":"synthetic-not-real"}}']]"#,
        );
        assert_eq!(
            page.evaluate(&reader),
            json!({"origin": true, "isAuthenticated": "true", "isLoggedIn": "true", "isLoggedOut": "false"})
        );
        page.evaluate(
            r#"(() => { self.__next_f = undefined;
                const s = document.createElement('script');
                s.type = 'application/json';
                s.textContent = '{\"isLoggedIn\":false,\"isLoggedIn\":true}';
                document.body.appendChild(s); return true; })()"#,
        );
        assert_eq!(
            page.evaluate(&reader),
            json!({"origin": true, "isAuthenticated": "absent", "isLoggedIn": "conflict", "isLoggedOut": "absent"})
        );
    }
}

#[cfg(test)]
mod native_flow_regressions {
    use crate::providers::common;
    use obscura_core::{Browser, Page};

    async fn fixture(page: &mut Page, body: &str) {
        let html = format!("<html><body>{body}</body></html>");
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
    }

    fn script(source: &str, origin: &str, prompt: &str) -> String {
        super::page_script(source)
            .replace("__COMPOSER_TEXT__", include_str!("metaai_composer_text.js"))
            .replace("location.origin", &serde_json::to_string(origin).unwrap())
            .replace("__PROMPT__", &serde_json::to_string(prompt).unwrap())
    }

    #[tokio::test]
    async fn visible_multiline_turn_excludes_draft_assistant_and_hidden_text() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        fixture(
            &mut page,
            r#"<main>
            <div id="turn"><div><span>line one
line two</span><span hidden>hidden secret</span></div></div>
            <div class="prose">line one
line two</div>
            <nav><div>line one
line two</div></nav>
            <div style="opacity:0">line one
line two</div>
            <div contenteditable="true" role="textbox" data-lexical-editor="true"></div>
        </main>"#,
        )
        .await;
        let read = script(
            include_str!("metaai_user_turn.js"),
            "https://www.meta.ai",
            "line one\nline two",
        );
        let value = page.evaluate(&read);
        assert_eq!(value["count"], 1);
        assert_eq!(value["draft_empty"], true);
        assert_eq!(value["draft_intact"], false);
        let foreign = script(
            include_str!("metaai_user_turn.js"),
            "https://foreign.invalid",
            "line one\nline two",
        );
        assert_eq!(page.evaluate(&foreign)["valid"], false);
        page.evaluate(
            "document.querySelector('[contenteditable]').textContent='line one\\nline two'",
        );
        assert_eq!(page.evaluate(&read)["count"], 1);
        assert_eq!(page.evaluate(&read)["draft_empty"], false);
        assert_eq!(page.evaluate(&read)["draft_intact"], true);
        page.evaluate("document.querySelector('[contenteditable]').textContent='line one'");
        assert_eq!(page.evaluate(&read)["draft_intact"], false);
        page.evaluate("document.querySelector('#turn').hidden=true");
        assert_eq!(page.evaluate(&read)["count"], 0);
    }

    #[tokio::test]
    async fn focused_keyboard_send_is_single_and_fails_closed() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        fixture(&mut page, r#"<main><section style="pointer-events:none">
            <div id="editor" contenteditable="true" role="textbox" data-lexical-editor="true" style="pointer-events:auto">fixture prompt</div>
            <button aria-label="Send">Send</button></section></main>"#).await;
        page.evaluate("(() => {globalThis.calls=0;const editor=document.querySelector('#editor');editor.focus();editor.addEventListener('keydown',event=>{if(event.key==='Enter'){globalThis.calls++;event.preventDefault();}});return true;})()");
        let send = script(
            include_str!("metaai_keyboard_send.js"),
            "https://www.meta.ai",
            "fixture prompt",
        );
        assert_eq!(page.evaluate(&send), "dispatched", "{}", page.evaluate("JSON.stringify({focused:document.activeElement===document.querySelector('#editor'),rect:document.querySelector('#editor').getClientRects().length,styles:Array.from(document.querySelectorAll('html,body,main,section,#editor')).map(n=>({tag:n.tagName,opacity:getComputedStyle(n).opacity,visibility:getComputedStyle(n).visibility}))})"));
        assert_eq!(page.evaluate("globalThis.calls").as_f64(), Some(1.0));
        page.evaluate("document.querySelector('button').setAttribute('disabled','')");
        assert_eq!(page.evaluate(&send), "send_disabled");
        page.evaluate("(() => {document.querySelector('button').removeAttribute('disabled');document.querySelector('#editor').textContent='changed';return true;})()");
        assert_eq!(page.evaluate(&send), "draft_changed");
        page.evaluate("(() => {document.querySelector('#editor').textContent='fixture prompt';document.body.insertAdjacentHTML('beforeend','<div aria-modal=\"true\">Modal</div>');return true;})()");
        assert_eq!(page.evaluate(&send), "modal");
        assert_eq!(page.evaluate("globalThis.calls").as_f64(), Some(1.0));
        let foreign = script(
            include_str!("metaai_keyboard_send.js"),
            "https://foreign.invalid",
            "fixture prompt",
        );
        assert_eq!(page.evaluate(&foreign), "off_origin");
    }

    #[tokio::test]
    async fn paste_focuses_unfocused_composer_and_rechecks_focus_mutations() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        let body = r#"<main><section>
            <div id="editor" contenteditable="true" role="textbox" data-lexical-editor="true"></div>
            <button aria-label="Send">Send</button></section></main>"#;
        let paste = script(
            include_str!("metaai_paste.js"),
            "https://www.meta.ai",
            "line one\n你好 👋 \"quoted\"",
        )
        .replace("__SELECTOR__", "'#editor'");
        fixture(&mut page, body).await;
        page.evaluate(
            r#"(() => {
            globalThis.pastes = 0;
            const editor = document.querySelector('#editor');
            editor.addEventListener('paste', event => {
                globalThis.pastes++;
                editor.textContent = event.clipboardData.getData('text/plain');
                event.preventDefault();
            });
            return true;
        })()"#,
        );
        assert_ne!(page.evaluate("document.activeElement.id"), "editor");
        assert_eq!(
            page.evaluate(&paste),
            true,
            "an unfocused actionable editor must accept paste"
        );
        assert_eq!(page.evaluate("globalThis.pastes").as_f64(), Some(1.0));
        assert_eq!(
            page.evaluate("document.querySelector('#editor').textContent"),
            "line one\n你好 👋 \"quoted\""
        );

        // Focus handlers can replace, disable or obscure the selected editor.
        // Never dispatch to a stale node or a newly introduced editor.
        for mutation in [
            "editor.setAttribute('aria-disabled','true')",
            "editor.removeAttribute('data-lexical-editor')",
            "editor.replaceWith(editor.cloneNode(true))",
            "document.body.insertAdjacentHTML('beforeend','<div aria-modal=\"true\">Modal</div>')",
            "editor.blur()",
            "editor.insertAdjacentHTML('afterend','<div id=\"editor\" contenteditable=\"true\" role=\"textbox\" data-lexical-editor=\"true\"></div>')",
        ] {
            fixture(&mut page, body).await;
            let setup = format!(r#"(() => {{
                globalThis.pastes = 0;
                const editor = document.querySelector('#editor');
                editor.addEventListener('paste', event => {{ globalThis.pastes++; event.preventDefault(); }});
                editor.addEventListener('focus', () => {{ {mutation}; }});
                return true;
            }})()"#);
            page.evaluate(&setup);
            assert_eq!(page.evaluate(&paste), false, "focus mutation must reject paste");
            assert_eq!(page.evaluate("globalThis.pastes").as_f64(), Some(0.0));
        }
    }

    #[tokio::test]
    async fn focused_editor_helper_can_be_embedded_with_caller_named_el() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        fixture(&mut page, r#"<section style="pointer-events:none"><div id="editor" contenteditable="true" role="textbox" data-lexical-editor="true" style="pointer-events:auto">draft</div></section>"#).await;
        page.evaluate("document.querySelector('#editor').focus()");
        let helper = super::page_script(include_str!("metaai_composer_pointer.js"))
            .replace("location.origin", "'https://www.meta.ai'")
            .replace("__ELEMENT__", "el");
        let probe =
            format!("(() => {{ const el=document.querySelector('#editor'); return {helper}; }})()");
        assert_eq!(page.evaluate(&probe), true);
        page.evaluate("document.querySelector('#editor').setAttribute('aria-readonly','true')");
        assert_eq!(page.evaluate(&probe), false);
    }
    #[tokio::test]
    async fn composer_preserves_opencode_formatting_and_rejects_hidden_or_changed_text() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        fixture(&mut page, r#"<main><section>
            <div id="editor" contenteditable="true" role="textbox" data-lexical-editor="true" style="white-space:pre-wrap"><span></span></div>
            <button aria-label="Send">Send</button>
        </section></main>"#).await;
        let expected = "line one\n    line two\n\tline three 👋";
        let value = serde_json::to_string(expected).unwrap();
        page.evaluate(&format!(
            "document.querySelector('#editor span').textContent={value}"
        ));
        // The shared reader no longer collapses pre-wrap whitespace, so it
        // agrees with the Meta AI reader on this retained draft.
        assert!(common::composer_retains_prompt(&page, "#editor", expected).unwrap());
        assert!(common::metaai_composer_retains_prompt(&page, "#editor", expected).unwrap());
        assert!(!common::metaai_composer_retains_prompt(
            &page,
            "#editor",
            "line one line two line three 👋"
        )
        .unwrap());
        page.evaluate(r#"(() => {const editor=document.querySelector('#editor');editor.focus();editor.addEventListener('keydown',event=>{if(event.key==='Enter')event.preventDefault();});return true;})()"#);
        let send = script(
            include_str!("metaai_keyboard_send.js"),
            "https://www.meta.ai",
            expected,
        );
        assert_eq!(page.evaluate(&send), "dispatched");
        page.evaluate("document.querySelector('#editor span').style.display='none'");
        assert!(!common::metaai_composer_retains_prompt(&page, "#editor", expected).unwrap());
        assert_eq!(page.evaluate(&send), "draft_changed");
        page.evaluate("document.querySelector('#editor').innerHTML='<span>line one</span><br><span>    line two</span><br><span>\\tline three 👋</span>'");
        assert!(common::metaai_composer_retains_prompt(&page, "#editor", expected).unwrap());
        page.evaluate(
            "document.querySelector('#editor').innerHTML='<p>line one</p><p>line two</p>'",
        );
        assert!(
            !common::metaai_composer_retains_prompt(&page, "#editor", "line oneline two").unwrap()
        );
    }
}
