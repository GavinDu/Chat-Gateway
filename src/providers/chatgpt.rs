use crate::config::ProviderConfig;
use crate::providers::common::{self, SelectorSet};
use crate::providers::{AdapterSelectors, SiteAdapter};
use anyhow::Result;
use async_trait::async_trait;
use obscura_core::Page;

pub(crate) mod attempt_diagnostics;
pub(crate) mod reply_stream;
mod session_readiness;

/// Read-only first-party account verification on an *actual* Obscura page.
/// This cannot prove Chrome capture parity, but rejects unsupported/expired
/// imported sessions before they are marked successfully activated.
pub(crate) async fn verify_credentials(page: &mut Page) -> Result<()> {
    session_readiness::wait(page).await
}

/// The page's live session was rejected by ChatGPT itself: an explicit
/// sign-out or an error reported by its session endpoint. Keeping that page
/// preserves nothing, so the worker retires it and the next attempt restores
/// the newest saved session instead.
pub(crate) fn live_session_rejected(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<session_readiness::SessionRejectedError>()
        .is_some()
        || error
            .downcast_ref::<crate::browser::pool::ProviderSessionExpiredError>()
            .is_some()
}

/// Fixed label of why the live session was rejected, for content-free logs.
pub(crate) fn live_session_rejection_reason(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<session_readiness::SessionRejectedError>()
        .map(|rejected| rejected.reason)
        .unwrap_or("needs_login")
}

/// ChatGPT - chatgpt.com. Contenteditable #prompt-textarea; markdown response divs.
pub struct ChatGPTAdapter {
    pub cfg: ProviderConfig,
}

/// Generated from `provider-dom/chatgpt.yaml` by build.rs; edit the YAML.
pub(crate) mod dom {
    include!(concat!(env!("OUT_DIR"), "/provider_dom/chatgpt.rs"));
}

pub const SELECTORS: SelectorSet = SelectorSet {
    url: "https://chatgpt.com",
    picker: dom::PICKER,
    input: dom::INPUT,
    send: dom::SEND,
    response: dom::RESPONSE,
    model_keywords: dom::MODEL_KEYWORDS,
    model_pairs: dom::MODEL_PAIRS,
};

/// A redesign fallback belongs to one actionable first-party chat form, not
/// an unrelated search box, modal dialog, or duplicate editor.
fn require_unambiguous_form_composer(page: &Page) -> Result<()> {
    let safe = page.evaluate(
        &r#"(() => {
            const candidates = Array.from(document.querySelectorAll(__FORM_COMPOSER__)).filter(el => {
                try {
                    return el.getClientRects().length > 0 &&
                        getComputedStyle(el).visibility !== 'hidden' &&
                        getComputedStyle(el).pointerEvents !== 'none' &&
                        !el.closest('[hidden], [inert], [aria-hidden="true"], [aria-disabled="true"], [aria-readonly="true"]');
                } catch (_) { return false; }
            });
            return candidates.length === 0 || (candidates.length === 1 &&
                !candidates[0].closest('dialog, [role="dialog"], [role="search"]'));
        })()"#
            .replace("__FORM_COMPOSER__", &common::js_string(dom::FORM_COMPOSER)),
    );
    anyhow::ensure!(
        safe.as_bool() == Some(true),
        "ChatGPT composer is ambiguous or belongs to a dialog"
    );
    Ok(())
}

#[async_trait(?Send)]
impl SiteAdapter for ChatGPTAdapter {
    fn name(&self) -> &str {
        "chatgpt"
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
        common::require_submission_provider_route("chatgpt", page)?;
        require_unambiguous_form_composer(page)?;
        // A visible ChatGPT editor is not proof of a usable authenticated
        // session. Verify the first-party session before typing any prompt;
        // do not let cookies or selector presence imply a valid login.
        session_readiness::wait(page).await?;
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
mod imported_chatgpt_session_tests {
    use super::*;

    async fn page_with_first_party_fixture(script: &str) -> Page {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(
            "data:text/html,<html data-chat-gateway-test-fixture><body>session</body></html>",
        )
        .await
        .unwrap();
        page.evaluate(script);
        page
    }

    #[tokio::test]
    async fn imported_page_checks_first_party_session_without_sending_chat() {
        let mut page = page_with_first_party_fixture(
            r#"(() => { globalThis.accountFetches = 0; globalThis.fetch = async (url, options) => {
                accountFetches++;
                if (url !== '/api/auth/session' || options.credentials !== 'include') {
                    throw new Error('unexpected');
                }
                return new Response(JSON.stringify({
                    user: {fixture: true}, accessToken: 'synthetic-private-not-real',
                    expires: new Date(Date.now() + 60000).toISOString()
                }));
            }; })()"#,
        )
        .await;
        verify_credentials(&mut page).await.unwrap();
        assert_eq!(page.evaluate("accountFetches").as_f64(), Some(1.0));
    }

    #[tokio::test]
    async fn malformed_whitespace_only_session_token_does_not_verify_imported_page() {
        let mut page = page_with_first_party_fixture(
            r#"globalThis.fetch = async (url, options) => {
                if (url !== '/api/auth/session' || options.credentials !== 'include') {
                    throw new Error('invalid synthetic account request');
                }
                return new Response(JSON.stringify({
                    user: {fixture: true}, accessToken: '   ',
                    expires: new Date(Date.now() + 60000).toISOString()
                }));
            };"#,
        )
        .await;
        let error = verify_credentials(&mut page).await.unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::browser::pool::ProviderSessionExpiredError>()
                .is_none(),
            "malformed account response is not proven logout"
        );
        assert!(error.to_string().contains("unavailable"));
        assert!(!error.to_string().contains("accessToken"));
        assert!(!error.to_string().contains("fixture"));
    }

    #[tokio::test]
    async fn explicit_session_rejection_and_403_remain_distinct() {
        for (status, expected_login) in [(401, true), (403, false)] {
            let mut page = page_with_first_party_fixture(&format!(
                "globalThis.fetch = async () => new Response('{{}}', {{status:{status}}});"
            ))
            .await;
            let error = verify_credentials(&mut page).await.unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<crate::browser::pool::ProviderSessionExpiredError>()
                    .is_some(),
                expected_login
            );
            assert!(!error.to_string().contains("private"));
        }
    }
}

#[cfg(test)]
mod current_chatgpt_dom_tests {
    use super::*;

    fn page_url(html: &str) -> String {
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        format!("data:text/html,{encoded}")
    }

    #[tokio::test]
    async fn current_assistant_root_extracts_visible_blocks_without_actions_or_echoes() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article data-message-author-role="user">user echo</article>
            <article data-message-author-role="assistant">
              <div class="DilRenderer-new DilResponseRoot-current">
                <div class="MarkdownRoot-first"><p>first block</p></div>
                <div class="MarkdownRoot-second"><p>second block</p></div>
                <div class="MarkdownRoot-hidden" hidden>hidden secret</div>
                <div class="MarkdownRoot-opacity" style="opacity:0">transparent secret</div>
                <button>Reload response</button>
              </div>
              <button aria-label="Copy response">Copy</button>
            </article>
            <div class="DilResponseRoot-stale" hidden>stale response</div>
            <div class="DilResponseRoot-pending"></div>
            </body></html>"#;
        page.goto(&page_url(html)).await.unwrap();
        let text = common::response_text(&page, SELECTORS.response).unwrap();
        assert_eq!(text, "first block\n\nsecond block");
        let probe = common::response_probe(&page, SELECTORS.response, false);
        assert_eq!(probe.text.as_deref(), Some(text.as_str()));
        assert!(!text.contains("user echo"));
        assert!(!text.contains("Copy"));
        assert!(!text.contains("Reload"));
        assert!(!text.contains("hidden secret"));
        assert!(!text.contains("transparent secret"));
        assert!(!text.contains("stale"));
    }

    #[tokio::test]
    async fn scoped_chatgpt_paste_handler_retains_rendered_prompt_before_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(&page_url(
            r#"<html><body>
                <div id="unrelated" contenteditable="true">untouched</div>
                <form data-chatgpt-composer>
                  <div class="ProseMirror" contenteditable="true" role="textbox"></div>
                  <button id="send" aria-label="Send" disabled>Send</button>
                </form>
              </body></html>"#,
        ))
        .await
        .unwrap();
        page.evaluate(
            r#"(() => {
                const editor = document.querySelector('form .ProseMirror');
                editor.addEventListener('paste', event => {
                    event.preventDefault();
                    editor.textContent = event.clipboardData.getData('text/plain');
                    document.querySelector('#send').disabled = false;
                });
            })()"#,
        );
        let editor =
            "form[data-chatgpt-composer] div.ProseMirror[contenteditable='true'][role='textbox']";
        common::human_type(&page, &[editor], "Reply exactly OK")
            .await
            .unwrap();
        assert_eq!(
            page.evaluate("document.querySelector('form .ProseMirror').textContent")
                .as_str(),
            Some("Reply exactly OK")
        );
        assert_eq!(
            page.evaluate("document.querySelector('#unrelated').textContent")
                .as_str(),
            Some("untouched")
        );
        assert_eq!(
            page.evaluate("document.querySelector('#send').disabled")
                .as_bool(),
            Some(false)
        );
    }

    /// Fixture editor that appends each paste at the caret (the end) and,
    /// like live ChatGPT, moves any single paste over 4,000 characters out
    /// of the editor shortly after it lands.
    const DIVERTING_EDITOR: &str = r#"<html><body>
        <form data-chatgpt-composer>
          <div class="ProseMirror" contenteditable="true" role="textbox"></div>
          <button id="send" aria-label="Send">Send</button>
        </form></body></html>"#;
    const DIVERTING_HANDLER: &str = r#"(() => {
        window.__chunks = [];
        const editor = document.querySelector('form .ProseMirror');
        editor.addEventListener('paste', event => {
            event.preventDefault();
            const part = event.clipboardData.getData('text/plain');
            window.__chunks.push(part);
            editor.textContent += part;
            if (part.length > 4000) {
                setTimeout(() => { editor.textContent = ''; }, 0);
            }
        });
    })()"#;
    const CHATGPT_EDITOR: &str =
        "form[data-chatgpt-composer] div.ProseMirror[contenteditable='true'][role='textbox']";

    async fn diverting_page() -> (obscura_core::Browser, obscura_core::Page) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(&page_url(DIVERTING_EDITOR)).await.unwrap();
        page.evaluate(DIVERTING_HANDLER);
        (browser, page)
    }

    fn pasted_chunks(page: &obscura_core::Page) -> Vec<String> {
        page.evaluate("window.__chunks")
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn long_chatgpt_prompt_is_pasted_in_bounded_chunks_and_retained() {
        let (_browser, page) = diverting_page().await;
        // ~15 KB like the OpenCode build-agent prompt, with astral chars
        // that a naive UTF-16 split would cut in half.
        let prompt = (0..1400)
            .map(|i| format!("word{i} \u{1F600}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(prompt.encode_utf16().count() > 10_000);
        common::human_type(&page, &[CHATGPT_EDITOR], &prompt)
            .await
            .unwrap();
        assert!(common::composer_retains_prompt(&page, CHATGPT_EDITOR, &prompt).unwrap());
        let chunks = pasted_chunks(&page);
        assert!(chunks.len() >= 5, "{}", chunks.len());
        assert_eq!(chunks.concat(), prompt);
        for chunk in &chunks {
            assert!(chunk.encode_utf16().count() <= common::CHATGPT_PASTE_CHUNK_CHARS);
        }
    }

    #[tokio::test]
    async fn chatgpt_paste_chunks_never_split_at_a_newline() {
        let (_browser, page) = diverting_page().await;
        let prompt: String = (0..900)
            .map(|i| format!("line {i} of a synthetic prompt\n"))
            .collect();
        // Multi-line retention is covered elsewhere; only the dispatched
        // chunk boundaries matter here.
        let _ = common::human_type(&page, &[CHATGPT_EDITOR], &prompt).await;
        let chunks = pasted_chunks(&page);
        assert!(chunks.len() > 1);
        assert_eq!(chunks.concat(), prompt);
        for pair in chunks.windows(2) {
            assert!(!pair[0].ends_with('\n') && !pair[1].starts_with('\n'));
        }
    }

    /// Live ChatGPT opens its command menu while the caret is inside a word
    /// that starts with "/", and the menu refuses the next paste.
    const COMMAND_MENU_HANDLER: &str = r#"(() => {
        window.__chunks = [];
        const editor = document.querySelector('form .ProseMirror');
        editor.addEventListener('paste', event => {
            if (/(^|\s)\/\w*$/.test(editor.textContent)) return;
            event.preventDefault();
            const part = event.clipboardData.getData('text/plain');
            window.__chunks.push(part);
            editor.textContent += part;
        });
    })()"#;

    #[tokio::test]
    async fn chatgpt_paste_chunks_never_end_inside_a_slash_word() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        for tail in ["/pr", "/", "/private"] {
            let mut page = browser.new_page().await.unwrap();
            page.goto(&page_url(DIVERTING_EDITOR)).await.unwrap();
            page.evaluate(COMMAND_MENU_HANDLER);
            // The old fixed-size cut falls right after `tail`.
            let filler = "word ".repeat(common::CHATGPT_PASTE_CHUNK_CHARS / 5);
            let before = &filler[..common::CHATGPT_PASTE_CHUNK_CHARS - tail.len()];
            let before = format!("{} ", &before[..before.len() - 1]);
            let prompt = format!(
                "{before}{tail}ivate/tmp/a.py is the file. {}",
                filler.trim_end()
            );
            common::human_type(&page, &[CHATGPT_EDITOR], &prompt)
                .await
                .unwrap_or_else(|error| panic!("{tail}: {error}"));
            let chunks = pasted_chunks(&page);
            assert!(chunks.len() > 1, "{tail}");
            assert_eq!(chunks.concat(), prompt, "{tail}");
            for chunk in &chunks {
                assert!(chunk.encode_utf16().count() <= common::CHATGPT_PASTE_CHUNK_CHARS);
            }
        }
    }

    /// Pasted lines stay out of layout only while the rest is pasted.
    #[tokio::test]
    async fn pasted_paragraphs_leave_layout_until_the_prompt_is_complete() {
        let (_browser, page) = diverting_page().await;
        page.evaluate(
            r#"(() => {
            window.__visible = [];
            const old = document.querySelector('form .ProseMirror');
            const editor = old.cloneNode(false);
            old.replaceWith(editor);
            editor.addEventListener('paste', event => {
                event.preventDefault();
                window.__visible.push(Array.from(editor.children)
                    .filter(p => p.getClientRects().length > 0).length);
                const lines = event.clipboardData.getData('text/plain').split('\n');
                if (editor.lastChild) editor.lastChild.append(lines.shift());
                for (const line of lines) {
                    const p = document.createElement('p');
                    p.textContent = line;
                    editor.append(p);
                }
            });
        })()"#,
        );
        let prompt = (0..160)
            .map(|line| format!("line {line} of a longer synthetic prompt"))
            .collect::<Vec<_>>()
            .join("\n");
        common::human_type(&page, &[CHATGPT_EDITOR], &prompt)
            .await
            .unwrap();
        // Before each later chunk only the caret's paragraph has a box.
        assert_eq!(
            page.evaluate("JSON.stringify(window.__visible)").as_str(),
            Some("[0,1,1]")
        );
        // The finished draft is fully visible again.
        assert_eq!(
            page.evaluate("Array.from(document.querySelectorAll('form .ProseMirror > p')).filter(p => p.getClientRects().length > 0).length").as_f64(),
            Some(160.0)
        );
        assert!(page
            .evaluate("document.querySelector('#chat-gateway-draft-layout')")
            .is_null());
    }

    #[tokio::test]
    async fn short_chatgpt_prompt_is_still_one_paste() {
        let (_browser, page) = diverting_page().await;
        common::human_type(&page, &[CHATGPT_EDITOR], "Reply exactly OK")
            .await
            .unwrap();
        assert_eq!(pasted_chunks(&page), vec!["Reply exactly OK".to_owned()]);
    }

    /// Like live ChatGPT rendering a link node (#1864), each paste schedules
    /// framework work that finishes on a later task. A paste arriving while
    /// that work is pending is a re-entrant render (React #327 live).
    const REENTRANT_HANDLER: &str = r#"(() => {
        window.__chunks = [];
        window.__reentered = false;
        window.__busy = false;
        const editor = document.querySelector('form .ProseMirror');
        editor.addEventListener('paste', event => {
            event.preventDefault();
            if (window.__busy) window.__reentered = true;
            window.__busy = true;
            const part = event.clipboardData.getData('text/plain');
            window.__chunks.push(part);
            editor.textContent += part;
            setTimeout(() => { window.__busy = false; }, 0);
        });
    })()"#;

    async fn reentrant_page() -> (obscura_core::Browser, obscura_core::Page) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(&page_url(DIVERTING_EDITOR)).await.unwrap();
        page.evaluate(REENTRANT_HANDLER);
        (browser, page)
    }

    fn long_prompt_with_link() -> String {
        let body = (0..400)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        format!("Follow [`docs/GUIDE.md`](docs/GUIDE.md) first. {body}")
    }

    #[tokio::test]
    async fn long_chatgpt_prompt_pastes_one_chunk_per_event_loop_turn() {
        let (_browser, mut page) = reentrant_page().await;
        let prompt = long_prompt_with_link();
        common::human_type_with_provider(&mut page, &[CHATGPT_EDITOR], &prompt, None)
            .await
            .unwrap();
        assert!(common::composer_retains_prompt(&page, CHATGPT_EDITOR, &prompt).unwrap());
        let chunks = pasted_chunks(&page);
        assert!(chunks.len() > 1, "{}", chunks.len());
        assert_eq!(chunks.concat(), prompt);
        assert_eq!(page.evaluate("window.__reentered").as_bool(), Some(false));
        // The private queue does not outlive the attempt.
        assert_eq!(
            page.evaluate("typeof globalThis.__chatGatewayPasteQueue")
                .as_str(),
            Some("undefined")
        );
    }

    /// Control: the old back-to-back dispatch (still used for short text on
    /// shared login pages) re-enters the editor's pending work.
    #[tokio::test]
    async fn back_to_back_chunk_pastes_reenter_pending_editor_work() {
        let (_browser, page) = reentrant_page().await;
        let prompt = long_prompt_with_link();
        common::human_type(&page, &[CHATGPT_EDITOR], &prompt)
            .await
            .unwrap();
        assert_eq!(page.evaluate("window.__reentered").as_bool(), Some(true));
    }

    /// Characterization for the independent review (2026-12-11): the
    /// retained-draft check reads Obscura `innerText`, which collapses
    /// whitespace even under `white-space: pre-wrap` and turns `<p>` lines
    /// into blank-line-separated paragraphs. A visible, correctly retained
    /// multi-line or indented draft must not be reported as rejected.
    #[tokio::test]
    async fn retained_multiline_and_indented_drafts_are_recognized() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(&page_url(
            r#"<html><body>
                <form data-chatgpt-composer>
                  <div id="text" class="ProseMirror" contenteditable="true" role="textbox" style="white-space: pre-wrap"></div>
                </form>
                <form data-chatgpt-composer>
                  <div id="paras" class="ProseMirror" contenteditable="true" role="textbox" style="white-space: pre-wrap"></div>
                </form>
              </body></html>"#,
        ))
        .await
        .unwrap();
        let prompt = "def f():\n    return  1\nend";
        // One text node holding the prompt verbatim.
        page.evaluate(&format!(
            "document.querySelector('#text').textContent = {}",
            serde_json::to_string(prompt).unwrap()
        ));
        // One <p> per line, the shape a ProseMirror paste produces.
        page.evaluate(&format!(
            "(() => {{ const el = document.querySelector('#paras'); for (const line of {}.split('\\n')) {{ el.appendChild(document.createElement('p')).textContent = line; }} }})()",
            serde_json::to_string(prompt).unwrap()
        ));
        for selector in ["#text", "#paras"] {
            assert!(
                common::composer_retains_prompt(&page, selector, prompt).unwrap(),
                "{selector}: visible retained draft reported as rejected"
            );
        }
        // Fail closed: a draft whose whitespace really differs is rejected.
        page.evaluate("document.querySelector('#text').textContent = 'def f():\\n return 1\\nend'");
        assert!(!common::composer_retains_prompt(&page, "#text", prompt).unwrap());
        // Fail closed: hidden text never authorizes a send.
        page.evaluate("document.querySelector('#paras').firstChild.style.display = 'none'");
        assert!(!common::composer_retains_prompt(&page, "#paras", prompt).unwrap());
    }

    #[tokio::test]
    async fn form_composer_rejects_multiple_visible_candidates_and_dialogs() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <input type="search" value="unrelated">
            <form data-chatgpt-composer>
              <div class="ProseMirror" contenteditable="true" role="textbox"></div>
              <button aria-label="Send">Send</button>
            </form></body></html>"#;
        page.goto(&page_url(html)).await.unwrap();
        assert!(require_unambiguous_form_composer(&page).is_ok());
        assert!(common::visible_composer_exists(&page, SELECTORS.input));
        page.evaluate("document.body.insertAdjacentHTML('beforeend', document.querySelector('form').outerHTML)");
        assert!(require_unambiguous_form_composer(&page).is_err());
        page.evaluate("document.querySelectorAll('form')[1].remove(); document.querySelector('form').setAttribute('role', 'dialog')");
        assert!(require_unambiguous_form_composer(&page).is_err());
    }
}

#[cfg(test)]
mod response_control_label_tests {
    use super::*;

    fn page_url(html: &str) -> String {
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        format!("data:text/html,{encoded}")
    }

    async fn extract(html: &str) -> (String, Option<String>) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(&page_url(html)).await.unwrap();
        let text = common::response_text(&page, SELECTORS.response).unwrap_or_default();
        let probe = common::response_probe(&page, SELECTORS.response, false);
        (text, probe.text)
    }

    /// Live 2026-12-13 canary: streaming emitted the answer, then the final
    /// snapshot after completion appended the 15-byte "Reload response"
    /// control label. Controls inside an answer block are not model text.
    #[tokio::test]
    async fn completed_turn_controls_inside_answer_blocks_are_not_extracted() {
        let (text, probe) = extract(
            r#"<html><body><article data-message-author-role="assistant">
              <div class="DilResponseRoot-current">
                <div class="MarkdownRoot-a"><p>SYNTHETIC-ANSWER</p>
                  <div><button><span>Reload response</span></button></div>
                </div>
              </div></article></body></html>"#,
        )
        .await;
        assert_eq!(text, "SYNTHETIC-ANSWER");
        assert_eq!(probe.as_deref(), Some("SYNTHETIC-ANSWER"));
    }

    #[tokio::test]
    async fn fallback_assistant_root_drops_control_labels_and_code_copy_buttons() {
        let (text, probe) = extract(
            r#"<html><body><div data-message-author-role="assistant">
              <p>Here is code:</p>
              <pre><div>python<button>Copy code</button></div><code>def f():
    return 1</code></pre>
              <div role="button" tabindex="0">Reload response</div>
            </div></body></html>"#,
        )
        .await;
        assert!(!text.contains("Reload response"), "{text:?}");
        assert!(!text.contains("Copy code"), "{text:?}");
        assert!(text.contains("def f():\n    return 1"), "{text:?}");
        assert!(text.starts_with("Here is code:"), "{text:?}");
        assert_eq!(probe.as_deref(), Some(text.as_str()));
    }

    #[tokio::test]
    async fn control_stripping_keeps_hidden_code_hidden() {
        let (text, _) = extract(
            r#"<html><body><div data-message-author-role="assistant">
              <p>visible</p><button>Copy</button>
              <pre style="display:none"><code>SYNTHETIC-HIDDEN-CODE</code></pre>
              <span style="visibility:hidden">SYNTHETIC-INVISIBLE</span>
            </div></body></html>"#,
        )
        .await;
        assert_eq!(text, "visible");
    }

    #[tokio::test]
    async fn message_wrapped_entirely_in_a_clickable_element_is_not_erased() {
        let (text, _) = extract(
            r#"<html><body><div data-message-author-role="assistant">
              <div role="button" tabindex="0"><p>SYNTHETIC-WRAPPED-ANSWER</p></div>
            </div></body></html>"#,
        )
        .await;
        assert_eq!(text, "SYNTHETIC-WRAPPED-ANSWER");
    }
}

#[cfg(test)]
mod dil_reply_affordance_tests {
    use super::*;

    async fn probe(html: &str) -> common::ResponseProbe {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        common::response_probe(&page, SELECTORS.response, false)
    }

    /// Live shape (#136): a DilResponseRoot with no turn wrapper whose only
    /// control is an unlabelled "Reload response" button.
    #[tokio::test]
    async fn reload_response_inside_dil_root_is_a_reply_affordance() {
        let probe = probe(
            r#"<html><body><main><div class="DilResponseRoot-x">
                <div class="MarkdownRoot-a"><p>SYNTHETIC</p></div>
                <button>Reload response</button>
            </div></main></body></html>"#,
        )
        .await;
        assert_eq!(probe.text.as_deref(), Some("SYNTHETIC"));
        assert!(probe.post_answer_affordance);
    }

    /// Live shape (#136 forensics on c9d15869): the matched response node is
    /// a plain div (not a DilResponseRoot, no turn wrapper) that contains
    /// the "Reload response" control.
    #[tokio::test]
    async fn reload_response_inside_a_plain_response_node_is_a_reply_affordance() {
        let probe = probe(
            r#"<html><body><main><div class="markdown prose w-full">
                <p>SYNTHETIC</p><div><button>Reload response</button></div>
            </div></main></body></html>"#,
        )
        .await;
        assert_eq!(probe.text.as_deref(), Some("SYNTHETIC"));
        assert!(probe.post_answer_affordance);
    }

    #[tokio::test]
    async fn dil_root_never_borrows_controls_or_counts_code_copy() {
        // A parent that also holds an earlier response root is not an
        // attributable scope: the old turn's Reload must not complete this.
        let shared = probe(
            r#"<html><body><main>
              <div class="DilResponseRoot-old"><div class="MarkdownRoot-a"><p>OLD</p></div></div>
              <button>Reload response</button>
              <div class="DilResponseRoot-new"><div class="MarkdownRoot-a"><p>NEW</p></div></div>
            </main></body></html>"#,
        )
        .await;
        assert_eq!(shared.text.as_deref(), Some("NEW"));
        assert!(!shared.post_answer_affordance);
        // A control outside the response node is never borrowed.
        for html in [
            r#"<html><body><main><div class="turn-wrap"><div class="DilResponseRoot-x">
                <div class="MarkdownRoot-a"><p>SYNTHETIC</p></div>
            </div><button>Reload response</button></div></main></body></html>"#,
            r#"<html><body><main><div class="markdown"><p>SYNTHETIC</p></div>
                <button>Reload response</button></main></body></html>"#,
        ] {
            assert!(!probe(html).await.post_answer_affordance, "{html}");
        }
        // A code block's Copy control is never a reply-level signal.
        let code_copy = probe(
            r#"<html><body><main><div class="DilResponseRoot-x">
                <div class="MarkdownRoot-a"><pre><button>Copy</button><code>x</code></pre></div>
            </div></main></body></html>"#,
        )
        .await;
        assert!(!code_copy.post_answer_affordance);
    }
}
