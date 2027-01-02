//! Provider thread reopening and safe landing-page navigation guards.
//!
//! Compare canonical provider URLs and require a loaded composer before
//! reusing a persisted thread or accepting a fresh provider landing route.
use super::pool_policy;
use crate::providers;

/// A saved thread URL is not enough to prove that its composer has loaded.
/// In particular, an SPA can publish the new address before replacing the
/// previous page. Wait for both the exact saved thread identity and the
/// provider's input before allowing a delta-only follow-up.
pub(super) fn provider_thread_navigation_ready(
    actual: &str,
    target: &str,
    page: &obscura_core::Page,
    adapter: &dyn providers::SiteAdapter,
) -> bool {
    let composer_ready = providers::common::visible_composer_exists(
        page,
        &adapter.effective_selectors().input_refs(),
    );
    thread_navigation_snapshot_ready(actual, target, composer_ready)
}

pub(super) fn thread_navigation_snapshot_ready(
    actual: &str,
    target: &str,
    composer_ready: bool,
) -> bool {
    composer_ready && pool_policy::provider_thread_navigation_matches(actual, target)
}

/// Landing pages can canonicalize the provider root to an app route. Accept
/// that redirect only on the same origin and only after the adapter composer
/// is present; thread URLs use the stricter path comparison above.
pub(super) fn provider_landing_navigation_ready(
    actual: &str,
    target: &str,
    page: &obscura_core::Page,
    adapter: &dyn providers::SiteAdapter,
) -> bool {
    let composer_ready = providers::common::visible_composer_exists(
        page,
        &adapter.effective_selectors().input_refs(),
    );
    landing_navigation_snapshot_ready(actual, target, adapter.name(), composer_ready)
}

/// The landing readiness decision is intentionally pure so the real browser
/// path uses the same safe-origin and fresh-thread rules exercised by CI.
pub(super) fn landing_navigation_snapshot_ready(
    actual: &str,
    target: &str,
    provider: &str,
    composer_ready: bool,
) -> bool {
    composer_ready
        && pool_policy::provider_thread_url_is_same_origin(actual, target)
        && pool_policy::landing_is_not_previous_thread(provider, actual)
}

#[cfg(test)]
mod provider_reopen_composer_tests {
    use super::{landing_navigation_snapshot_ready, thread_navigation_snapshot_ready};

    #[tokio::test]
    async fn navigation_uses_configured_visible_editor_not_hidden_builtin_match() {
        let cfg: crate::config::AppConfig = serde_yaml::from_str(
            r#"
providers:
  - name: chatgpt
    selectors:
      input:
        - "textarea#custom-ready"
"#,
        )
        .unwrap();
        let registry = crate::providers::build_registry(&cfg);
        let adapter = registry.get(&crate::providers::Provider::ChatGPT).unwrap();
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="prompt-textarea" contenteditable="true" style="display:none"></div>
            <textarea id="custom-ready">ready</textarea>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(super::provider_landing_navigation_ready(
            "https://chatgpt.com/",
            "https://chatgpt.com/",
            &page,
            adapter.as_ref()
        ));
        assert!(super::provider_thread_navigation_ready(
            "https://chatgpt.com/c/saved",
            "https://chatgpt.com/c/saved",
            &page,
            adapter.as_ref()
        ));

        // A stale built-in editor cannot bypass a disabled configured input.
        page.evaluate("document.querySelector('#prompt-textarea').style.display = 'block'");
        page.evaluate("document.querySelector('#custom-ready').disabled = true");
        assert!(!super::provider_landing_navigation_ready(
            "https://chatgpt.com/",
            "https://chatgpt.com/",
            &page,
            adapter.as_ref()
        ));
        assert!(!super::provider_thread_navigation_ready(
            "https://chatgpt.com/c/saved",
            "https://chatgpt.com/c/saved",
            &page,
            adapter.as_ref()
        ));
    }

    #[test]
    fn saved_thread_reopen_needs_matching_path_and_ready_composer() {
        assert!(!thread_navigation_snapshot_ready(
            "https://chatgpt.com/c/saved",
            "https://chatgpt.com/c/saved",
            false,
        ));
        assert!(!thread_navigation_snapshot_ready(
            "https://chatgpt.com/c/old",
            "https://chatgpt.com/c/saved",
            true,
        ));
        assert!(thread_navigation_snapshot_ready(
            "https://chatgpt.com/c/saved/?source=redirect",
            "https://chatgpt.com/c/saved",
            true,
        ));
    }

    #[test]
    fn fresh_landing_requires_verified_https_origin_and_fresh_thread() {
        assert!(landing_navigation_snapshot_ready(
            "https://chatgpt.com/?utm_source=home",
            "https://chatgpt.com/",
            "chatgpt",
            true,
        ));
        for untrusted in [
            "http://chatgpt.com/",
            "https://chatgpt.com@evil.example/",
            "https://chatgpt%2ecom/",
            "https://chatgpt.com/c/existing",
            "https://chatgpt.com/?conversation_id=existing",
        ] {
            assert!(!landing_navigation_snapshot_ready(
                untrusted,
                "https://chatgpt.com/",
                "chatgpt",
                true,
            ));
        }
        assert!(!landing_navigation_snapshot_ready(
            "https://chatgpt.com/",
            "https://chatgpt.com/",
            "chatgpt",
            false,
        ));
    }
}

/// Content-free snapshot of whether a page is a clean fresh conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FreshChatResetSnapshot<'a> {
    pub provider: &'a str,
    pub actual_url: &'a str,
    pub login_url: &'a str,
    pub previous_url: &'a str,
    pub composer_ready: bool,
    pub composer_empty: bool,
    pub response_count: usize,
    pub populated_count: usize,
    pub user_turn_count: usize,
    pub leftover_turn_count: usize,
    pub turn_probe_ok: bool,
    pub empty_state_marker: bool,
}

/// Fail-closed verifier for an in-page new-chat reset. A data: fixture URL
/// skips the HTTPS landing policy so offline SPA tests can exercise the DOM
/// checks; production pages are always HTTPS provider origins.
pub(super) fn fresh_chat_reset_ready(
    snapshot: FreshChatResetSnapshot<'_>,
) -> Result<(), &'static str> {
    if !snapshot.turn_probe_ok {
        return Err("turn_probe_failed");
    }
    if snapshot.leftover_turn_count > 0 {
        return Err("prior_turn");
    }
    if snapshot.response_count > 0 || snapshot.populated_count > 0 {
        return Err("prior_response");
    }
    if snapshot.user_turn_count > 0 {
        return Err("prior_user_turn");
    }
    if !snapshot.empty_state_marker {
        return Err("empty_state_unknown");
    }
    if !snapshot.composer_ready {
        return Err("composer_missing");
    }
    if !snapshot.composer_empty {
        return Err("composer_not_empty");
    }
    if previous_thread_still_visible(snapshot.previous_url, snapshot.actual_url) {
        return Err("thread_unchanged");
    }
    if snapshot.provider == "chatgpt"
        && !snapshot.actual_url.starts_with("data:")
        && snapshot
            .actual_url
            .parse::<axum::http::Uri>()
            .ok()
            .is_none_or(|uri| uri.path() != "/")
    {
        return Err("route");
    }
    if snapshot.actual_url.starts_with("data:") {
        return Ok(());
    }
    if !landing_navigation_snapshot_ready(
        snapshot.actual_url,
        snapshot.login_url,
        snapshot.provider,
        snapshot.composer_ready,
    ) {
        return Err("route");
    }
    Ok(())
}

fn previous_thread_still_visible(previous_url: &str, actual_url: &str) -> bool {
    let Some(previous_id) = thread_id_from_url(previous_url) else {
        return false;
    };
    thread_id_from_url(actual_url).is_some_and(|actual_id| actual_id == previous_id)
        || actual_url.contains(&previous_id)
}

pub(crate) fn thread_id_from_url(url: &str) -> Option<String> {
    let uri = url.parse::<axum::http::Uri>().ok()?;
    let path = uri.path();
    if path.contains("/c/") {
        if let Some(id) = path.rsplit("/c/").next() {
            let id = id.trim_matches('/');
            if !id.is_empty() {
                return Some(id.to_owned());
            }
        }
    }
    // Gemini conversations are /app/<id> or /u/<slot>/app/<id>. Bare /app is
    // the fresh landing.
    if let Some(index) = path.find("/app/") {
        let id = path[index + 5..].trim_matches('/');
        if !id.is_empty() && !id.contains('/') {
            return Some(id.to_owned());
        }
    }
    // Meta AI conversations are addressed as /prompt/<id>.
    if let Some(rest) = path.strip_prefix("/prompt/") {
        let id = rest.trim_matches('/');
        if !id.is_empty() && !id.contains('/') {
            return Some(id.to_owned());
        }
    }
    None
}

fn composer_is_empty(page: &obscura_core::Page, selectors: &[&str]) -> bool {
    let Ok(selectors) = serde_json::to_string(selectors) else {
        return false;
    };
    page.evaluate(&format!(
        r#"(() => {{
            for (const selector of {selectors}) {{
                for (const input of document.querySelectorAll(selector)) {{
                    if (input.getClientRects().length === 0) continue;
                    const text = (input.value ?? input.innerText ?? input.textContent ?? '').trim();
                    return text.length === 0;
                }}
            }}
            return false;
        }})()"#
    ))
    .as_bool()
        == Some(true)
}

fn clear_composer_draft(page: &obscura_core::Page, selectors: &[&str]) {
    let Ok(selectors) = serde_json::to_string(selectors) else {
        return;
    };
    let _ = page.evaluate(&format!(
        r#"(() => {{
            for (const selector of {selectors}) {{
                for (const input of document.querySelectorAll(selector)) {{
                    if (input.getClientRects().length === 0) continue;
                    if ('value' in input) input.value = '';
                    if (input.isContentEditable) input.textContent = '';
                    input.dispatchEvent(new Event('input', {{ bubbles: true }}));
                    return true;
                }}
            }}
            return false;
        }})()"#
    ));
}

fn user_turn_selector(provider: &str) -> &'static str {
    match provider {
        "gemini" => "[data-test-id=\"chat-history-container\"] user-query",
        "lumo" => "div.user-msg-container",
        "metaai" => "[data-testid=\"user-message\"], [data-message-author-role=\"user\"]",
        _ => "[data-transcript-key^=\"user-message\"], [data-user-message-bubble], h4[data-conversation-role=\"user\"], [data-message-author-role=\"user\"], [data-testid=\"user-message\"]",
    }
}

fn user_turn_count(page: &obscura_core::Page, provider: &str) -> usize {
    if provider == "chatgpt" {
        return chatgpt_role_count(page, "user") as usize;
    }
    let selector =
        serde_json::to_string(user_turn_selector(provider)).unwrap_or_else(|_| "\"\"".into());
    page.evaluate(&format!("document.querySelectorAll({selector}).length"))
        .as_u64()
        .unwrap_or(0) as usize
}

/// One live ChatGPT turn can match a transcript key, a bubble, and a heading.
/// Count the turn roots, not every matching node.
fn chatgpt_role_count(page: &obscura_core::Page, role: &str) -> u64 {
    let role_json = serde_json::to_string(role).unwrap_or_else(|_| "\"\"".into());
    let value = page.evaluate(&format!(
        r#"(() => {{
            const role = {role_json};
            const roots = new Set();
            const selectors = role === 'user'
                ? ['[data-transcript-key^="user-message"]', '[data-user-message-bubble]', 'h4[data-conversation-role="user"]', '[data-message-author-role="user"]']
                : ['[data-transcript-key^="assistant-message"]', 'h4[data-conversation-role="assistant"]', '[data-message-author-role="assistant"]'];
            for (const selector of selectors) {{
                for (const node of document.querySelectorAll(selector)) {{
                    if (node.closest('#pending-home-preview')) continue;
                    roots.add(node.closest('[data-turn-key], [data-transcript-key], [data-user-message-bubble], [data-request-input-activity-root]') || node);
                }}
            }}
            return roots.size;
        }})()"#
    ));
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|n| n as u64))
        .unwrap_or(0)
}

fn chatgpt_leftover_count(page: &obscura_core::Page) -> u64 {
    let value = page.evaluate(
        r#"(() => {
            const roots = new Set();
            for (const selector of ['[data-turn-key]', '[data-transcript-key]', '[data-user-message-bubble]', 'h4[data-conversation-role]', '[data-message-author-role]', '[data-turn]', '[data-message-id]']) {
                for (const node of document.querySelectorAll(selector)) {
                    if (node.closest('#pending-home-preview')) continue;
                    roots.add(node.closest('[data-turn-key], [data-transcript-key], [data-user-message-bubble], [data-request-input-activity-root]') || node);
                }
            }
            return roots.size;
        })()"#,
    );
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|n| n as u64))
        .unwrap_or(0)
}

/// Path only. Query strings and fragments stay out of audit spans.
pub(crate) fn audit_path(url: &str) -> Option<String> {
    let uri = url.parse::<axum::http::Uri>().ok()?;
    let path = uri.path();
    if path.is_empty() {
        None
    } else {
        Some(path.to_owned())
    }
}

pub(crate) fn leftover_turn_count(page: &obscura_core::Page, provider: &str) -> u64 {
    if provider == "chatgpt" {
        return chatgpt_leftover_count(page);
    }
    let selector =
        serde_json::to_string(leftover_turn_selector(provider)).unwrap_or_else(|_| "\"\"".into());
    page.evaluate(&format!("document.querySelectorAll({selector}).length"))
        .as_u64()
        .or_else(|| {
            page.evaluate(&format!("document.querySelectorAll({selector}).length"))
                .as_f64()
                .map(|n| n as u64)
        })
        .unwrap_or(0)
}

pub(crate) fn leftover_turn_counts(page: &obscura_core::Page, provider: &str) -> (u64, String) {
    let selectors: &[&str] = match provider {
        "gemini" => &[
            "user-query",
            "model-response",
            "section[data-test-id=\"model-response\"]",
            "[data-test-id=\"user-query\"]",
            ".user-query-container",
        ],
        "lumo" => &["div.user-msg-container", "div.assistant-msg-container"],
        "metaai" => &[
            "[data-testid=\"bot-message\"]",
            "[data-testid=\"user-message\"]",
            "div.prose",
            "[data-message-author-role]",
        ],
        _ => &[
            "[data-turn-key]",
            "[data-transcript-key]",
            "[data-user-message-bubble]",
            "h4[data-conversation-role]",
            "[data-message-author-role]",
            "[data-turn]",
            "article[data-testid^=\"conversation-turn\"]",
            "[data-message-id]",
        ],
    };
    let Ok(encoded) = serde_json::to_string(selectors) else {
        return (0, String::new());
    };
    let value = page.evaluate(&format!(
        r#"(() => {{
            const selectors = {encoded};
            return selectors.map(selector => {{
                try {{ return document.querySelectorAll(selector).length; }}
                catch (_) {{ return -1; }}
            }});
        }})()"#
    ));
    let counts = value.as_array().cloned().unwrap_or_default();
    let mut total = 0u64;
    let mut parts = Vec::new();
    for (selector, count) in selectors.iter().zip(counts.iter()) {
        let n = count
            .as_u64()
            .or_else(|| count.as_f64().map(|v| v as u64))
            .unwrap_or(0);
        total = total.saturating_add(n);
        parts.push(format!("{selector}={n}"));
    }
    (total, parts.join(","))
}

pub(crate) fn response_turn_counts(page: &obscura_core::Page, provider: &str) -> (u64, u64) {
    let (user, assistant) = match provider {
        "gemini" => (
            "[data-test-id=\"chat-history-container\"] user-query",
            "[data-test-id=\"chat-history-container\"] model-response",
        ),
        "lumo" => ("div.user-msg-container", "div.assistant-msg-container"),
        "metaai" => (
            "[data-testid=\"user-message\"], [data-message-author-role=\"user\"], [data-turn=\"user\"]",
            "[data-testid=\"bot-message\"], [data-message-author-role=\"assistant\"], [data-turn=\"assistant\"]",
        ),
        _ => (
            "[data-transcript-key^=\"user-message\"], [data-user-message-bubble], h4[data-conversation-role=\"user\"], [data-message-author-role=\"user\"], [data-turn=\"user\"]",
            "[data-transcript-key^=\"assistant-message\"], h4[data-conversation-role=\"assistant\"], [data-message-author-role=\"assistant\"], [data-turn=\"assistant\"]",
        ),
    };
    let user_json = serde_json::to_string(user).unwrap_or_else(|_| "\"\"".into());
    let assistant_json = serde_json::to_string(assistant).unwrap_or_else(|_| "\"\"".into());
    let value = page.evaluate(&format!(
        "(() => [document.querySelectorAll({user_json}).length, document.querySelectorAll({assistant_json}).length])()"
    ));
    if provider == "chatgpt" {
        return (
            chatgpt_role_count(page, "user"),
            chatgpt_role_count(page, "assistant"),
        );
    }
    let user_count = value
        .get(0)
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|n| n as u64)))
        .unwrap_or(0);
    let assistant_count = value
        .get(1)
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|n| n as u64)))
        .unwrap_or(0);
    (user_count, assistant_count)
}

/// Fresh-chat leak: the submitted conversation reused an earlier id on this
/// page, or the DOM still holds more than one user turn after the response.
pub(crate) fn page_leak_detected(
    fresh_chat: bool,
    earlier_ids: &[String],
    post_submit_id: Option<&str>,
    post_response_user_turns: u64,
) -> bool {
    if !fresh_chat {
        return false;
    }
    if post_submit_id.is_some_and(|id| earlier_ids.iter().any(|earlier| earlier == id)) {
        return true;
    }
    post_response_user_turns > 1
}

fn leftover_turn_selector(provider: &str) -> &'static str {
    match provider {
        "gemini" => "[data-test-id=\"chat-history-container\"] user-query, [data-test-id=\"chat-history-container\"] model-response",
        "lumo" => "div.user-msg-container, div.assistant-msg-container",
        "metaai" => "[data-testid=\"bot-message\"], [data-testid=\"user-message\"], div.prose, [data-message-author-role]",
        _ => "[data-turn-key], [data-transcript-key], [data-user-message-bubble], h4[data-conversation-role], [data-message-author-role], [data-turn], article[data-testid^=\"conversation-turn\"], [data-testid^=\"conversation-turn\"], [data-message-id]",
    }
}

fn empty_state_selector(provider: &str) -> &'static str {
    match provider {
        "gemini" => {
            "rich-textarea, div[data-test-id=\"prompt-input\"], div[contenteditable=\"true\"]"
        }
        "lumo" => "div.ProseMirror.composer[contenteditable=\"true\"], textarea.composer, [contenteditable=\"true\"].composer",
        "metaai" => "div[contenteditable=\"true\"][role=\"textbox\"]",
        // Live empty state is the hydrated home composer. Legacy fixtures
        // may still expose #prompt-textarea. The unhydrated shell is not enough.
        _ => "form[data-chatgpt-composer][data-composer-placement=\"home\"] div.ProseMirror[data-composer-markdown], #prompt-textarea, [data-testid=\"prompt-textarea\"]",
    }
}

fn chatgpt_empty_state(page: &obscura_core::Page) -> bool {
    page.evaluate(
        r#"(() => {
            const visible = el => {
                try { return !!el && el.getClientRects().length > 0; } catch (_) { return false; }
            };
            const home = Array.from(document.querySelectorAll('form[data-chatgpt-composer][data-composer-placement="home"]'))
                .find(form => visible(form) && visible(form.querySelector('div.ProseMirror[contenteditable="true"][data-composer-markdown], div.ProseMirror[contenteditable="true"]')));
            const legacy = visible(document.querySelector('#prompt-textarea, [data-testid="prompt-textarea"]'));
            if (!home && !legacy) return false;
            const leftover = Array.from(document.querySelectorAll('[data-turn-key], [data-transcript-key], [data-user-message-bubble]'))
                .some(node => !node.closest('#pending-home-preview'));
            if (leftover) return false;
            const path = location.pathname || '/';
            if (home && path !== '/' && !String(location.href || '').startsWith('data:')) return false;
            return true;
        })()"#,
    )
    .as_bool()
        == Some(true)
}

fn leftover_turn_probe(page: &obscura_core::Page, provider: &str) -> (bool, usize, bool) {
    let Ok(turns) = serde_json::to_string(leftover_turn_selector(provider)) else {
        return (false, 0, false);
    };
    let Ok(empty) = serde_json::to_string(empty_state_selector(provider)) else {
        return (false, 0, false);
    };
    let value = page.evaluate(&format!(
        r#"(() => {{
            try {{
                const leftover = document.querySelectorAll({turns}).length;
                const marker = Array.from(document.querySelectorAll({empty})).some(el => {{
                    try {{ return el.getClientRects().length > 0; }} catch (_) {{ return false; }}
                }});
                return {{ ok: true, leftover, marker }};
            }} catch (_) {{
                return {{ ok: false, leftover: 0, marker: false }};
            }}
        }})()"#
    ));
    let ok = value.get("ok").and_then(|v| v.as_bool()) == Some(true);
    let leftover = value.get("leftover").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let marker = value.get("marker").and_then(|v| v.as_bool()) == Some(true);
    (ok, leftover, marker)
}

fn current_reset_snapshot<'a>(
    page: &'a obscura_core::Page,
    adapter: &'a dyn providers::SiteAdapter,
    previous_url: &'a str,
    login_url: &'a str,
) -> (String, FreshChatResetSnapshot<'a>) {
    let actual = page.url();
    let selectors = adapter.effective_selectors();
    let inputs = selectors.input_refs();
    let responses = selectors.response_refs();
    let probe = providers::common::response_probe(page, &responses, false);
    let (turn_probe_ok, mut leftover_turn_count, mut empty_state_marker) =
        leftover_turn_probe(page, adapter.name());
    if adapter.name() == "chatgpt" {
        leftover_turn_count = chatgpt_leftover_count(page) as usize;
        empty_state_marker = chatgpt_empty_state(page);
    }
    let (response_count, populated_count) = if adapter.name() == "gemini" {
        let (users, assistants) = response_turn_counts(page, "gemini");
        (assistants as usize, assistants as usize + users as usize)
    } else {
        (probe.count, probe.populated_count)
    };
    let snapshot = FreshChatResetSnapshot {
        provider: adapter.name(),
        actual_url: "",
        login_url,
        previous_url,
        composer_ready: providers::common::visible_composer_exists(page, &inputs),
        composer_empty: composer_is_empty(page, &inputs),
        response_count,
        populated_count,
        user_turn_count: user_turn_count(page, adapter.name()),
        leftover_turn_count,
        turn_probe_ok,
        empty_state_marker,
    };
    (actual, snapshot)
}

fn snapshot_with_url<'a>(
    actual: &'a str,
    mut snapshot: FreshChatResetSnapshot<'a>,
) -> FreshChatResetSnapshot<'a> {
    snapshot.actual_url = actual;
    snapshot
}

/// Try an in-page new-chat reset. Any failed check returns a closed
/// reason so the caller can fall back to a full document navigation.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct InPageReset {
    pub method: &'static str,
    pub action: &'static str,
    pub dom_cleared: bool,
}

fn reset_report(
    page: &obscura_core::Page,
    provider: &str,
    method: &'static str,
    action: &'static str,
) -> InPageReset {
    InPageReset {
        method,
        action,
        dom_cleared: leftover_turn_count(page, provider) == 0,
    }
}

fn gemini_dialog_open(page: &obscura_core::Page) -> bool {
    page.query_selector("reset-chat-signed-out-dialog")
        .is_some()
}

fn gemini_reset_complete(page: &obscura_core::Page) -> bool {
    let path_ok = page.url().starts_with("data:")
        || page
            .url()
            .parse::<axum::http::Uri>()
            .ok()
            .is_some_and(|uri| uri.path() == "/app");
    path_ok
        && !gemini_dialog_open(page)
        && page.query_selector("modular-zero-state").is_some()
        && leftover_turn_count(page, "gemini") == 0
}

fn client_conversation_cleared(page: &obscura_core::Page, provider: &str) -> bool {
    if provider != "chatgpt" || page.url().starts_with("data:") {
        return true;
    }
    let path_home = page
        .url()
        .parse::<axum::http::Uri>()
        .ok()
        .is_some_and(|uri| uri.path() == "/");
    let current = page.evaluate(
        "document.querySelector('a[href*=\"/c/\"][aria-current=\"page\"], nav a[aria-current=\"page\"][href*=\"/c/\"]') ? 'busy' : 'clear'",
    );
    path_home && current.as_str() == Some("clear")
}

pub(super) async fn try_in_page_new_chat(
    page: &mut obscura_core::Page,
    adapter: &dyn providers::SiteAdapter,
    login_url: &str,
    timeout: std::time::Duration,
) -> Result<InPageReset, &'static str> {
    let previous_url = page.url();
    let effective = adapter.effective_selectors();
    let inputs = effective.input_refs();
    if !composer_is_empty(page, &inputs) {
        clear_composer_draft(page, &inputs);
    }
    let (actual, snapshot) = current_reset_snapshot(page, adapter, &previous_url, login_url);
    if fresh_chat_reset_ready(snapshot_with_url(&actual, snapshot)).is_ok() {
        return Ok(reset_report(page, adapter.name(), "zero_click", "none"));
    }
    let new_chat = effective.new_chat_refs();
    if new_chat.is_empty() {
        return Err("selector_missing");
    }
    if providers::common::click_first(page, &new_chat).is_err() {
        // A collapsed Lumo sidebar hides the New chat button. The shortcut
        // still starts a new chat, so a missing visible control is not final.
        if adapter.name() != "lumo" {
            return Err("selector_missing");
        }
        let _ = page.evaluate(
            "document.dispatchEvent(new KeyboardEvent('keydown', {key:'j', code:'KeyJ', metaKey:true, ctrlKey:true, bubbles:true}))",
        );
    }
    let mut action = "click";
    let mut confirmed_dialog = false;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut tried_shortcut = false;
    let mut tried_sidebar = false;
    loop {
        if !composer_is_empty(page, &inputs) {
            clear_composer_draft(page, &inputs);
        }
        let (actual, snapshot) = current_reset_snapshot(page, adapter, &previous_url, login_url);
        // A reset is accepted only when leftover turns are gone. ChatGPT home
        // preview nodes are excluded from the leftover count; every other
        // remaining turn fails closed so the caller can cold-navigate.
        if adapter.name() == "gemini" && gemini_dialog_open(page) && !confirmed_dialog {
            confirmed_dialog = true;
            let _ = providers::common::click_first(
                page,
                &["reset-chat-signed-out-dialog gem-button[data-test-id=\"confirm-button\"] > button"],
            );
            action = "click_confirm";
        }
        let ready = if adapter.name() == "gemini" {
            gemini_reset_complete(page)
        } else {
            fresh_chat_reset_ready(snapshot_with_url(&actual, snapshot)).is_ok()
                && client_conversation_cleared(page, adapter.name())
        };
        if ready {
            return Ok(reset_report(page, adapter.name(), "in_page_click", action));
        }
        if tokio::time::Instant::now() >= deadline {
            let (actual, snapshot) =
                current_reset_snapshot(page, adapter, &previous_url, login_url);
            if adapter.name() == "gemini" {
                if leftover_turn_count(page, "gemini") > 0 {
                    return Err("prior_turn");
                }
                if gemini_dialog_open(page) {
                    return Err("dialog_open");
                }
                if page.query_selector("modular-zero-state").is_none() {
                    return Err("empty_state_unknown");
                }
            }
            return Err(fresh_chat_reset_ready(snapshot_with_url(&actual, snapshot))
                .err()
                .unwrap_or("conversation_uncleared"));
        }
        if adapter.name() == "gemini" && gemini_dialog_open(page) {
            providers::common::drive_page(page, std::time::Duration::from_millis(100)).await;
            continue;
        }
        if !tried_shortcut {
            tried_shortcut = true;
            action = "shortcut";
            let shortcut = if adapter.name() == "lumo" {
                "document.dispatchEvent(new KeyboardEvent('keydown', {key:'j', code:'KeyJ', metaKey:true, ctrlKey:true, bubbles:true}))"
            } else {
                "document.dispatchEvent(new KeyboardEvent('keydown', {key:'o', code:'KeyO', metaKey:true, ctrlKey:true, shiftKey:true, bubbles:true}))"
            };
            let _ = page.evaluate(shortcut);
        } else if !tried_sidebar {
            tried_sidebar = true;
            action = "sidebar";
            let _ = providers::common::click_first(
                page,
                &[
                    "a[aria-label=\"New chat\"]",
                    "button[aria-label=\"New chat\"]",
                    "[aria-label=\"New chat\"]",
                ],
            );
        }
        providers::common::drive_page(page, std::time::Duration::from_millis(100)).await;
    }
}

pub(crate) fn arm_conversation_gate(
    page: &obscura_core::Page,
    previous: Option<&str>,
    rewrite: bool,
) {
    let previous = serde_json::to_string(previous.unwrap_or("")).unwrap_or_else(|_| "\"\"".into());
    let _ = page.evaluate(&format!(
        "(() => {{ const gate = window.__cgConversationGate; if (!gate) return false; gate.armed = true; gate.previous = {previous}; gate.rewrite = {rewrite}; gate.blocked = false; gate.rewritten = false; gate.sawSend = false; gate.requestNew = false; gate.meta = null; return true; }})()"
    ));
}

pub(crate) fn conversation_gate_result(page: &obscura_core::Page) -> (bool, bool, bool, bool) {
    let value = page.evaluate(
        "(() => { const gate = window.__cgConversationGate || {}; return { blocked: !!gate.blocked, sawSend: !!gate.sawSend, requestNew: !!gate.requestNew, rewritten: !!gate.rewritten }; })()",
    );
    (
        value.get("blocked").and_then(|v| v.as_bool()) == Some(true),
        value.get("sawSend").and_then(|v| v.as_bool()) == Some(true),
        value.get("requestNew").and_then(|v| v.as_bool()) == Some(true),
        value.get("rewritten").and_then(|v| v.as_bool()) == Some(true),
    )
}

pub(crate) fn conversation_gate_metadata(page: &obscura_core::Page) -> serde_json::Value {
    page.evaluate(
        "(() => { const gate = window.__cgConversationGate || {}; const meta = gate.meta || {}; if (gate.responseConversationId) meta.responseConversationId = gate.responseConversationId; return JSON.stringify(gate.meta ? meta : null); })()",
    )
    .as_str()
    .and_then(|text| serde_json::from_str(text).ok())
    .unwrap_or(serde_json::Value::Null)
}

/// After New chat, drive layout until the hydrated home composer is visible.
pub(super) async fn wait_for_home_composer(
    page: &mut obscura_core::Page,
    adapter: &dyn providers::SiteAdapter,
    timeout: std::time::Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let effective = adapter.effective_selectors();
    let inputs = effective.input_refs();
    loop {
        let path_ok = adapter.name() != "chatgpt"
            || page.url().starts_with("data:")
            || page
                .url()
                .parse::<axum::http::Uri>()
                .ok()
                .is_some_and(|uri| uri.path() == "/");
        if path_ok && providers::common::visible_composer_exists(page, &inputs) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        providers::common::drive_page(page, std::time::Duration::from_millis(50)).await;
    }
}

/// Unlike assigning window.location through evaluate, goto actually consumes
/// navigation work in the pinned browser and creates a fresh document.
pub(super) async fn navigate_provider_document(
    page: &mut obscura_core::Page,
    target: &str,
    timeout: std::time::Duration,
) -> anyhow::Result<()> {
    tokio::time::timeout(timeout, page.goto(target))
        .await
        .map_err(|_| anyhow::anyhow!("provider document navigation timed out"))??;
    Ok(())
}

#[cfg(test)]
mod real_navigation_tests {
    #[tokio::test]
    async fn same_address_navigation_replaces_the_previous_document() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let url = "data:text/html,<textarea id='composer'></textarea>";
        super::navigate_provider_document(&mut page, url, std::time::Duration::from_secs(2))
            .await
            .unwrap();
        page.evaluate("globalThis.oldDocumentMarker = true");
        super::navigate_provider_document(&mut page, url, std::time::Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(
            page.evaluate("typeof oldDocumentMarker"),
            serde_json::json!("undefined")
        );
        assert!(page.query_selector("#composer").is_some());
    }
}

#[cfg(test)]
mod fresh_chat_reset_tests {
    use super::{fresh_chat_reset_ready, try_in_page_new_chat, FreshChatResetSnapshot};

    fn clean() -> FreshChatResetSnapshot<'static> {
        FreshChatResetSnapshot {
            provider: "chatgpt",
            actual_url: "https://chatgpt.com/",
            login_url: "https://chatgpt.com/",
            previous_url: "https://chatgpt.com/c/thread-a",
            composer_ready: true,
            composer_empty: true,
            response_count: 0,
            populated_count: 0,
            user_turn_count: 0,
            leftover_turn_count: 0,
            turn_probe_ok: true,
            empty_state_marker: true,
        }
    }

    #[test]
    fn fresh_reset_accepts_clean_landing_and_rejects_leakage() {
        assert_eq!(fresh_chat_reset_ready(clean()), Ok(()));
        let mut leftover = clean();
        leftover.response_count = 1;
        leftover.populated_count = 1;
        assert_eq!(fresh_chat_reset_ready(leftover), Err("prior_response"));
        let mut user = clean();
        user.user_turn_count = 1;
        assert_eq!(fresh_chat_reset_ready(user), Err("prior_user_turn"));
        let mut draft = clean();
        draft.composer_empty = false;
        assert_eq!(fresh_chat_reset_ready(draft), Err("composer_not_empty"));
        let mut stuck = clean();
        stuck.actual_url = "https://chatgpt.com/c/thread-a";
        assert_eq!(fresh_chat_reset_ready(stuck), Err("thread_unchanged"));
        let mut gemini = clean();
        gemini.provider = "gemini";
        gemini.login_url = "https://gemini.google.com/app";
        gemini.previous_url = "https://gemini.google.com/app/thread-g";
        gemini.actual_url = "https://gemini.google.com/app/thread-g";
        assert_eq!(fresh_chat_reset_ready(gemini), Err("thread_unchanged"));
        gemini.actual_url = "https://gemini.google.com/app";
        assert_eq!(fresh_chat_reset_ready(gemini), Ok(()));
        let mut lumo = clean();
        lumo.provider = "lumo";
        lumo.login_url = "https://lumo.proton.me/";
        lumo.previous_url = "https://lumo.proton.me/u/1/c/thread-l";
        lumo.actual_url = "https://lumo.proton.me/u/1/c/thread-l";
        assert_eq!(fresh_chat_reset_ready(lumo), Err("thread_unchanged"));
        lumo.actual_url = "https://lumo.proton.me/u/1/";
        assert_eq!(fresh_chat_reset_ready(lumo), Ok(()));
        let mut meta = clean();
        meta.provider = "metaai";
        meta.login_url = "https://www.meta.ai/";
        meta.previous_url = "https://www.meta.ai/";
        meta.actual_url = "https://www.meta.ai/";
        meta.response_count = 1;
        assert_eq!(fresh_chat_reset_ready(meta), Err("prior_response"));
        let mut missing = clean();
        missing.composer_ready = false;
        missing.composer_empty = false;
        assert_eq!(fresh_chat_reset_ready(missing), Err("composer_missing"));
        let mut unknown = clean();
        unknown.empty_state_marker = false;
        assert_eq!(fresh_chat_reset_ready(unknown), Err("empty_state_unknown"));
        let mut leftover_turns = clean();
        leftover_turns.leftover_turn_count = 1;
        assert_eq!(fresh_chat_reset_ready(leftover_turns), Err("prior_turn"));
        let mut probe_failed = clean();
        probe_failed.turn_probe_ok = false;
        assert_eq!(
            fresh_chat_reset_ready(probe_failed),
            Err("turn_probe_failed")
        );
    }

    async fn fixture_page(html: &str) -> obscura_core::Page {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        page
    }

    fn adapter_for(
        name: &str,
        provider: crate::providers::Provider,
    ) -> std::sync::Arc<dyn crate::providers::SiteAdapter> {
        let cfg: crate::config::AppConfig =
            serde_yaml::from_str(&format!("providers:\n  - name: {name}\n")).unwrap();
        crate::providers::build_registry(&cfg)
            .get(&provider)
            .unwrap()
            .clone()
    }

    fn chatgpt_adapter() -> std::sync::Arc<dyn crate::providers::SiteAdapter> {
        adapter_for("chatgpt", crate::providers::Provider::ChatGPT)
    }

    #[test]
    fn new_chat_selectors_prefer_the_current_control_and_keep_fallbacks() {
        assert_eq!(
            crate::providers::chatgpt::SELECTORS
                .new_chat
                .first()
                .copied(),
            Some("button[data-initial-home-action=\"new-chat\"]")
        );
        assert!(crate::providers::chatgpt::SELECTORS
            .new_chat
            .contains(&"button[data-testid=\"create-new-chat-button\"]"));
        assert_eq!(
            crate::providers::gemini::SELECTORS
                .new_chat
                .first()
                .copied(),
            Some("a[href=\"/app\"][aria-label=\"New chat\"]")
        );
        assert!(!crate::providers::gemini::SELECTORS
            .new_chat
            .iter()
            .any(|selector| selector.contains("side-nav-sparkle-button")));
        assert_eq!(
            crate::providers::lumo::SELECTORS.new_chat.first().copied(),
            Some("button.sidebar-item-main-action[aria-label=\"New chat\"]")
        );
        assert_eq!(
            crate::providers::metaai::SELECTORS
                .new_chat
                .first()
                .copied(),
            Some("a[data-testid=\"new-chat-button\"]")
        );
    }

    #[tokio::test]
    async fn in_page_new_chat_click_clears_prior_turns_without_goto() {
        let mut page = fixture_page(
            r##"<html><body>
            <button data-initial-home-action="new-chat" onclick="
                document.querySelectorAll('[data-message-author-role]').forEach(n => n.remove());
                document.getElementById('prompt-textarea').textContent = '';
                history.pushState({}, '', '/');
                ">New chat</button>
            <div data-message-author-role="user">old prompt</div>
            <div data-message-author-role="assistant">old answer</div>
            <div id="prompt-textarea" contenteditable="true"></div>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(800),
        )
        .await;
        assert_eq!(
            outcome.as_ref().map(|reset| reset.method),
            Ok("in_page_click")
        );
        assert!(page
            .query_selector("[data-message-author-role='assistant']")
            .is_none());
    }

    #[tokio::test]
    async fn leaky_new_chat_click_fails_closed() {
        let mut page = fixture_page(
            r##"<html><body>
            <button data-initial-home-action="new-chat">New chat</button>
            <div data-message-author-role="assistant">CANARY-LEAK</div>
            <div id="prompt-textarea" contenteditable="true"></div>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(250),
        )
        .await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(page
            .evaluate("document.body.textContent")
            .as_str()
            .unwrap_or_default()
            .contains("CANARY-LEAK"));
    }

    #[tokio::test]
    async fn already_clean_landing_uses_zero_click_path() {
        let mut page = fixture_page(
            r##"<html><body>
            <div id="prompt-textarea" contenteditable="true"></div>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(250),
        )
        .await;
        assert_eq!(outcome.as_ref().map(|reset| reset.method), Ok("zero_click"));
    }

    #[tokio::test]
    async fn chatgpt_legacy_new_chat_selector_still_matches_as_fallback() {
        let mut page = fixture_page(
            r##"<html><body>
            <button data-testid="create-new-chat-button" onclick="
                document.querySelectorAll('[data-message-author-role]').forEach(n => n.remove());
                ">New chat</button>
            <div data-message-author-role="assistant">old answer</div>
            <div id="prompt-textarea" contenteditable="true"></div>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(800),
        )
        .await;
        assert_eq!(
            outcome.as_ref().map(|reset| reset.method),
            Ok("in_page_click")
        );
    }

    async fn assert_provider_reset(
        provider_name: &str,
        provider: crate::providers::Provider,
        login_url: &str,
        html: &str,
        leftover_selector: &str,
    ) {
        let mut page = fixture_page(html).await;
        let adapter = adapter_for(provider_name, provider);
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            login_url,
            std::time::Duration::from_millis(800),
        )
        .await;
        assert_eq!(
            outcome.as_ref().map(|reset| reset.method),
            Ok("in_page_click"),
            "{provider_name}"
        );
        assert!(
            page.query_selector(leftover_selector).is_none(),
            "{provider_name} leftover {leftover_selector}"
        );
    }

    #[tokio::test]
    async fn gemini_reset_requires_the_old_turns_to_clear() {
        let mut page = fixture_page(
            r##"<html><body>
            <a href="/app" aria-label="New chat">New chat</a>
            <main><infinite-scroller data-test-id="chat-history-container">
            <model-response>CANARY-LEAK</model-response>
            </infinite-scroller></main>
            <div contenteditable="true"></div>
            </body></html>"##,
        )
        .await;
        let adapter = adapter_for("gemini", crate::providers::Provider::Gemini);
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://gemini.google.com/app",
            std::time::Duration::from_millis(250),
        )
        .await;
        assert_eq!(outcome, Err("prior_turn"));
    }

    async fn assert_provider_leak_fails_closed(
        provider_name: &str,
        provider: crate::providers::Provider,
        login_url: &str,
        html: &str,
    ) {
        let mut page = fixture_page(html).await;
        let adapter = adapter_for(provider_name, provider);
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            login_url,
            std::time::Duration::from_millis(250),
        )
        .await;
        assert!(outcome.is_err(), "{provider_name}: {outcome:?}");
        assert!(page
            .evaluate("document.body.textContent")
            .as_str()
            .unwrap_or_default()
            .contains("CANARY-LEAK"));
    }

    #[tokio::test]
    async fn gemini_in_page_new_chat_clears_prior_turns() {
        assert_provider_reset(
            "gemini",
            crate::providers::Provider::Gemini,
            "https://gemini.google.com/app",
            r##"<html><body>
            <a href="/app" aria-label="New chat" onclick="
                document.querySelector('[data-test-id=chat-history-container]').innerHTML = '';
                document.body.insertAdjacentHTML('beforeend', '<modular-zero-state></modular-zero-state>');
                history.pushState({}, '', '/app');
                return false;">New chat</a>
            <main><infinite-scroller data-test-id="chat-history-container">
            <user-query>old prompt</user-query>
            <model-response>old answer</model-response>
            </infinite-scroller></main>
            <div contenteditable="true"></div>
            </body></html>"##,
            "[data-test-id=\"chat-history-container\"] model-response",
        )
        .await;
    }

    #[tokio::test]
    async fn gemini_new_chat_confirms_the_signed_out_dialog() {
        let mut page = fixture_page(
            r##"<html><body>
            <a href="/app" aria-label="New chat" onclick="
                document.body.insertAdjacentHTML('beforeend', `<reset-chat-signed-out-dialog>
                  <gem-button data-test-id='confirm-button'><button onclick=&quot;
                    document.querySelector('reset-chat-signed-out-dialog').remove();
                    document.querySelector('[data-test-id=chat-history-container]').innerHTML = '';
                    document.body.insertAdjacentHTML('beforeend', '<modular-zero-state></modular-zero-state>');
                    history.pushState({}, '', '/app');
                  &quot;>Confirm</button></gem-button>
                </reset-chat-signed-out-dialog>`);
                return false;">New chat</a>
            <main chat-app-orchestrator>
              <infinite-scroller data-test-id="chat-history-container">
                <user-query>old prompt</user-query>
                <model-response>old answer</model-response>
              </infinite-scroller>
            </main>
            <rich-textarea aria-label="Enter a prompt"></rich-textarea>
            </body></html>"##,
        )
        .await;
        let adapter = adapter_for("gemini", crate::providers::Provider::Gemini);
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://gemini.google.com/app",
            std::time::Duration::from_millis(800),
        )
        .await;
        assert_eq!(
            outcome.as_ref().map(|reset| reset.action),
            Ok("click_confirm")
        );
        assert!(page
            .query_selector("reset-chat-signed-out-dialog")
            .is_none());
        assert!(page
            .query_selector("[data-test-id=\"chat-history-container\"] model-response")
            .is_none());
    }

    #[tokio::test]
    async fn gemini_leaky_new_chat_fails_closed() {
        let mut page = fixture_page(
            r##"<html><body>
            <a href="/app" aria-label="New chat">New chat</a>
            <main><infinite-scroller data-test-id="chat-history-container">
            <model-response>CANARY-LEAK</model-response>
            </infinite-scroller></main>
            <div contenteditable="true"></div>
            </body></html>"##,
        )
        .await;
        let adapter = adapter_for("gemini", crate::providers::Provider::Gemini);
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://gemini.google.com/app",
            std::time::Duration::from_millis(250),
        )
        .await;
        assert!(outcome.is_err(), "{outcome:?}");
    }

    #[tokio::test]
    async fn lumo_in_page_new_chat_clears_prior_turns() {
        assert_provider_reset(
            "lumo",
            crate::providers::Provider::Lumo,
            "https://lumo.proton.me/",
            r##"<html><body>
            <button class="sidebar-item-main-action" aria-label="New chat" onclick="
                document.querySelectorAll('.assistant-msg-container, .user-msg-container').forEach(n => n.remove());
                ">New chat</button>
            <div class="user-msg-container">old prompt</div>
            <div class="assistant-msg-container">old answer</div>
            <textarea class="composer"></textarea>
            </body></html>"##,
            "div.assistant-msg-container",
        )
        .await;
    }

    #[tokio::test]
    async fn lumo_leaky_new_chat_fails_closed() {
        assert_provider_leak_fails_closed(
            "lumo",
            crate::providers::Provider::Lumo,
            "https://lumo.proton.me/",
            r##"<html><body>
            <button class="sidebar-item-main-action" aria-label="New chat">New chat</button>
            <div class="assistant-msg-container">CANARY-LEAK</div>
            <textarea class="composer"></textarea>
            </body></html>"##,
        )
        .await;
    }

    #[tokio::test]
    async fn metaai_in_page_new_chat_clears_prior_turns() {
        assert_provider_reset(
            "metaai",
            crate::providers::Provider::MetaAI,
            "https://www.meta.ai/",
            r##"<html><body>
            <a data-testid="new-chat-button" href="#" onclick="
                document.querySelectorAll('[data-testid=bot-message], [data-testid=user-message]').forEach(n => n.remove());
                return false;">New chat</a>
            <div data-testid="user-message">old prompt</div>
            <div data-testid="bot-message">old answer</div>
            <div contenteditable="true" role="textbox"></div>
            </body></html>"##,
            "div[data-testid=\"bot-message\"]",
        )
        .await;
    }

    #[tokio::test]
    async fn metaai_leaky_new_chat_fails_closed() {
        assert_provider_leak_fails_closed(
            "metaai",
            crate::providers::Provider::MetaAI,
            "https://www.meta.ai/",
            r##"<html><body>
            <a data-testid="new-chat-button" href="#">New chat</a>
            <div data-testid="bot-message">CANARY-LEAK</div>
            <div contenteditable="true" role="textbox"></div>
            </body></html>"##,
        )
        .await;
    }

    #[tokio::test]
    async fn chatgpt_conversation_turn_leftovers_fail_closed() {
        let mut page = fixture_page(
            r##"<html><body>
            <button data-initial-home-action="new-chat">New chat</button>
            <article data-testid="conversation-turn-2" data-turn="assistant">CANARY-LEAK</article>
            <div id="prompt-textarea" contenteditable="true"></div>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(250),
        )
        .await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(page
            .evaluate("document.body.textContent")
            .as_str()
            .unwrap_or_default()
            .contains("CANARY-LEAK"));
    }

    #[tokio::test]
    async fn chatgpt_home_prosemirror_counts_as_empty_state() {
        let mut page = fixture_page(
            r##"<html><body>
            <button data-initial-home-action="new-chat" onclick="
                document.querySelectorAll('[data-message-author-role]').forEach(n => n.remove());
                document.body.insertAdjacentHTML('beforeend',
                  '<form data-chatgpt-composer data-composer-placement=home><div class=ProseMirror contenteditable=true role=textbox data-composer-markdown></div></form>');
            ">New chat</button>
            <div data-message-author-role="assistant">old answer</div>
            <form data-chatgpt-composer>
              <div class="ProseMirror" contenteditable="true" role="textbox" data-composer-markdown></div>
            </form>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(800),
        )
        .await;
        assert_eq!(
            outcome.as_ref().map(|reset| reset.method),
            Ok("in_page_click")
        );
    }

    #[test]
    fn page_leak_uses_conversation_ids_and_user_turns() {
        assert!(!super::page_leak_detected(
            true,
            &["old".into()],
            Some("new"),
            1
        ));
        assert!(super::page_leak_detected(
            true,
            &["old".into()],
            Some("old"),
            1
        ));
        assert!(super::page_leak_detected(true, &[], Some("new"), 2));
        assert!(!super::page_leak_detected(
            false,
            &["old".into()],
            Some("old"),
            4
        ));
    }

    #[tokio::test]
    async fn live_chatgpt_turns_count_once_and_unhydrated_shell_is_not_ready() {
        let page = fixture_page(
            r##"<html><body>
            <div data-turn-key="u1" data-transcript-key="user-message-1">
              <h4 data-conversation-role="user">You</h4>
            </div>
            <div data-turn-key="a1" data-transcript-key="assistant-message-1">
              <h4 data-conversation-role="assistant">ChatGPT</h4>
            </div>
            <form data-chatgpt-composer data-composer-placement="thread">
              <div data-composer-input>
                <div class="ProseMirror" contenteditable="true" role="textbox" data-composer-markdown></div>
              </div>
            </form>
            </body></html>"##,
        )
        .await;
        assert_eq!(super::response_turn_counts(&page, "chatgpt"), (1, 1));
        assert_eq!(super::leftover_turn_count(&page, "chatgpt"), 2);

        let mut shell = fixture_page(
            r##"<html><body>
            <script id="pending-home-send"></script>
            <textarea data-pending-input-initialized></textarea>
            <div data-home-feed-composer></div>
            <button data-initial-home-action="new-chat">New chat</button>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut shell,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(250),
        )
        .await;
        assert_eq!(outcome, Err("empty_state_unknown"));
    }

    #[tokio::test]
    async fn home_preview_bubble_is_not_counted_as_a_user_turn() {
        let page = fixture_page(
            r##"<html><body>
            <div id="pending-home-preview">
              <div data-user-message-bubble>
                <h4 data-conversation-role="user">You</h4>
              </div>
            </div>
            <div data-turn-key="u1" data-transcript-key="user-message-1">
              <h4 data-conversation-role="user">You</h4>
            </div>
            </body></html>"##,
        )
        .await;
        assert_eq!(super::response_turn_counts(&page, "chatgpt").0, 1);
        assert_eq!(super::leftover_turn_count(&page, "chatgpt"), 1);
    }

    #[tokio::test]
    async fn chatgpt_home_preview_does_not_block_a_clean_reset() {
        let mut page = fixture_page(
            r##"<html><body>
            <button data-initial-home-action="new-chat" onclick="
                document.querySelectorAll('[data-turn-key]').forEach(n => n.remove());
                history.pushState({}, '', '/');
                ">New chat</button>
            <div id="pending-home-preview">
              <div data-user-message-bubble>
                <h4 data-conversation-role="user">You</h4>
              </div>
            </div>
            <div data-turn-key="a1" data-transcript-key="assistant-message-1">
              <h4 data-conversation-role="assistant">old answer</h4>
            </div>
            <div id="prompt-textarea" contenteditable="true"></div>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(800),
        )
        .await;
        assert_eq!(
            outcome.as_ref().map(|reset| reset.method),
            Ok("in_page_click")
        );
        assert_eq!(super::leftover_turn_count(&page, "chatgpt"), 0);
    }

    #[tokio::test]
    async fn in_flight_user_bubble_counts_as_a_leftover_turn() {
        let page = fixture_page(
            r##"<html><body>
            <div data-request-input-activity-root>
              <div data-user-message-bubble>
                <h4 data-conversation-role="user">You</h4>
              </div>
            </div>
            </body></html>"##,
        )
        .await;
        assert_eq!(super::leftover_turn_count(&page, "chatgpt"), 1);
        assert_eq!(super::response_turn_counts(&page, "chatgpt").0, 1);
    }

    #[tokio::test]
    async fn conversation_gate_blocks_a_send_that_carries_the_previous_id() {
        let mut page = fixture_page("<html><body></body></html>").await;
        page.evaluate(include_str!("conversation_gate.js"));
        super::arm_conversation_gate(&page, Some("old-thread"), false);
        let _ = page.evaluate(
            "fetch('https://chatgpt.com/backend-api/f/conversation', {method:'POST', body: JSON.stringify({conversation_id:'old-thread'})}).then(() => 'sent', () => 'blocked')",
        );
        crate::providers::common::drive_page(&mut page, std::time::Duration::from_millis(50)).await;
        let (was_blocked, saw_send, request_new, rewritten) =
            super::conversation_gate_result(&page);
        assert!(was_blocked, "old conversation id must be blocked");
        assert!(saw_send);
        assert!(!request_new);
        assert!(!rewritten);
        for url in [
            "https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate",
            "https://www.meta.ai/api/graphql",
            "https://lumo.proton.me/api/conversations/old-thread",
        ] {
            super::arm_conversation_gate(&page, Some("old-thread"), false);
            let _ = page.evaluate(&format!(
                "fetch({url:?}, {{method:'POST', body: 'conversation old-thread'}}).then(() => 'sent', () => 'blocked')"
            ));
            crate::providers::common::drive_page(&mut page, std::time::Duration::from_millis(30)).await;
            let (blocked, _, _, _) = super::conversation_gate_result(&page);
            assert!(blocked, "{url}");
        }
    }

    #[tokio::test]
    async fn conversation_gate_rewrites_a_chatgpt_send_that_names_the_old_conversation() {
        let mut page = fixture_page("<html><body></body></html>").await;
        page.evaluate(
            "globalThis.fetch = async (url, init) => { globalThis.sentBody = init && init.body; return new Response('data: {\"conversation_id\":\"fresh-thread\"}\\n', {status: 200, headers: {'content-type': 'text/event-stream'}}); }",
        );
        page.evaluate(include_str!("conversation_gate.js"));
        super::arm_conversation_gate(&page, Some("old-thread"), true);
        let _ = page.evaluate(
            "fetch('https://chatgpt.com/backend-api/f/conversation', {method:'POST', body: JSON.stringify({conversation_id:'old-thread', parent_message_id:'old-parent', messages:[{id:'m'}]})})",
        );
        crate::providers::common::drive_page(&mut page, std::time::Duration::from_millis(80)).await;
        let sent = page.evaluate("String(globalThis.sentBody || '')");
        let sent = sent.as_str().unwrap_or_default();
        assert!(!sent.contains("old-thread"), "{sent}");
        assert!(sent.contains("\"conversation_id\":null"), "{sent}");
        assert!(sent.contains("messages"), "{sent}");
        let (_, _, request_new, rewritten) = super::conversation_gate_result(&page);
        assert!(request_new);
        assert!(rewritten);
        let meta = super::conversation_gate_metadata(&page);
        assert_eq!(meta.get("status").and_then(|v| v.as_u64()), Some(200));
        assert_eq!(
            meta.get("conversation").and_then(|v| v.as_str()),
            Some("new")
        );
        assert!(meta.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0) > 0);
    }

    #[test]
    fn conversation_ids_include_gemini_slot_and_meta_prompt_urls() {
        assert_eq!(
            super::thread_id_from_url("https://gemini.google.com/u/0/app/thread-g").as_deref(),
            Some("thread-g")
        );
        assert_eq!(
            super::thread_id_from_url("https://www.meta.ai/prompt/thread-m").as_deref(),
            Some("thread-m")
        );
        assert_eq!(
            super::thread_id_from_url("https://lumo.proton.me/u/0/c/thread-l").as_deref(),
            Some("thread-l")
        );
    }

    #[tokio::test]
    async fn gemini_gate_reads_f_req_and_rejects_the_previous_conversation() {
        let mut page = fixture_page("<html><body></body></html>").await;
        page.evaluate(include_str!("conversation_gate.js"));
        super::arm_conversation_gate(&page, Some("old-gemini"), false);
        let _ = page.evaluate(
            "fetch('https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate', {method:'POST', body: 'f.req=' + encodeURIComponent(JSON.stringify(['old-gemini']))}).then(() => 'sent', () => 'blocked')",
        );
        crate::providers::common::drive_page(&mut page, std::time::Duration::from_millis(50)).await;
        let (blocked, saw_send, request_new, _) = super::conversation_gate_result(&page);
        assert!(blocked && saw_send && !request_new);
        let meta = super::conversation_gate_metadata(&page);
        assert_eq!(
            meta.get("endpoint").and_then(|v| v.as_str()),
            Some("gemini_stream")
        );
        assert_eq!(
            meta.get("previousIdPresent").and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[tokio::test]
    async fn structure_snapshot_script_returns_json_text() {
        let page =
            fixture_page("<html><body><form data-chatgpt-composer=\"\"></form></body></html>")
                .await;
        let value = page.evaluate(
            "JSON.stringify({ path: location.pathname, tree: { tag: document.documentElement.tagName } })",
        );
        let parsed: serde_json::Value =
            serde_json::from_str(value.as_str().expect("snapshot must be JSON text")).unwrap();
        assert_eq!(parsed["tree"]["tag"], "HTML");
    }

    #[tokio::test]
    async fn unmatched_empty_page_without_marker_fails_closed() {
        let mut page = fixture_page(
            r##"<html><body>
            <button data-initial-home-action="new-chat">New chat</button>
            <div>no composer marker</div>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(250),
        )
        .await;
        assert_eq!(outcome, Err("empty_state_unknown"));
    }

    #[tokio::test]
    async fn missing_new_chat_control_fails_closed() {
        let mut page = fixture_page(
            r##"<html><body>
            <div data-message-author-role="assistant">old answer</div>
            <div id="prompt-textarea" contenteditable="true"></div>
            </body></html>"##,
        )
        .await;
        let adapter = chatgpt_adapter();
        let outcome = try_in_page_new_chat(
            &mut page,
            adapter.as_ref(),
            "https://chatgpt.com/",
            std::time::Duration::from_millis(250),
        )
        .await;
        assert_eq!(outcome, Err("selector_missing"));
    }
}
