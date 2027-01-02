use crate::config::ProviderConfig;
use crate::providers::common::{self, SelectorSet};
use crate::providers::{AdapterSelectors, SiteAdapter};
use anyhow::Result;
use async_trait::async_trait;
use obscura_core::Page;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    new_chat: dom::NEW_CHAT,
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
        let selectors = SELECTORS.effective(&self.cfg.selectors);
        let mut sent = common::send_prompt(self.name(), page, &selectors, prompt).await;
        if sent.as_ref().err().is_some_and(|error| {
            error
                .downcast_ref::<common::ProviderComposerInputRejectedError>()
                .is_some()
        }) {
            // The editor can drop the first fill. Retry once, and only submit
            // if the composer then holds the prompt.
            sent = common::send_prompt(self.name(), page, &selectors, prompt).await;
        }
        // Page errors around the send (content-free probe, #2176).
        crate::browser::pool::log_qwen_navigation_probe(page, "lumo", "after_send", sent.is_ok());
        sent
    }

    fn response_text(&self, page: &Page) -> Option<String> {
        common::response_text(
            page,
            &SELECTORS.effective(&self.cfg.selectors).response_refs(),
        )
        .and_then(|text| answer_without_status(&text))
    }

    fn response_probe(&self, page: &Page, check_body_challenge: bool) -> common::ResponseProbe {
        let mut probe = common::response_probe(
            page,
            &self.effective_selectors().response_refs(),
            check_body_challenge,
        );
        probe.text = probe.text.as_deref().and_then(answer_without_status);
        probe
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

/// Thinking and tool-status labels are not the answer. A reply that is only
/// one of these labels is still in progress.
fn answer_without_status(text: &str) -> Option<String> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next()?;
    let status = first.starts_with("Worked through your question")
        || first.starts_with("Thought this through");
    if !status {
        return Some(text.trim().to_owned());
    }
    let rest = lines.collect::<Vec<_>>().join("\n");
    if rest.is_empty() {
        None
    } else {
        Some(rest)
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

/// What the Lumo page read from its own `GET /api/ai/v1/limits` during the
/// slot load (#2226). Lumo's web app disables Send when the free tier's
/// remaining count is 0 (its weekly limit).
const LIMIT_UNKNOWN: u8 = 0;
const LIMIT_AVAILABLE: u8 = 1;
const LIMIT_USED_UP: u8 = 2;
/// The page fetches its limits early in the load; past this, carry on as before.
const LIMITS_WAIT: Duration = Duration::from_secs(5);
const LIMITS_POLL: Duration = Duration::from_millis(100);

/// Lumo's remaining-message endpoint, first-party host only.
fn is_limits_response(host: &str, path: &str) -> bool {
    host.eq_ignore_ascii_case("lumo.proton.me") && path == "/api/ai/v1/limits"
}

/// `{"limits":{"lite":N,...}}`: the free tier's remaining messages. Lumo
/// itself treats a number 0 as used up and null or a positive number as
/// available. Anything else is not evidence.
fn limits_state(body: &[u8]) -> Option<u8> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    match value.get("limits")?.get("lite")? {
        serde_json::Value::Null => Some(LIMIT_AVAILABLE),
        lite => {
            let remaining = lite.as_f64()?;
            if remaining > 0.0 {
                Some(LIMIT_AVAILABLE)
            } else if remaining == 0.0 {
                Some(LIMIT_USED_UP)
            } else {
                None
            }
        }
    }
}

/// No messages left means Send stays disabled: a usage limit, not a page
/// fault. The prompt is never typed, other providers may serve it, and the
/// limit signal (#2217) keeps Lumo off for the rest of the day.
fn limit_check(state: u8) -> Result<()> {
    if state == LIMIT_USED_UP {
        tracing::warn!(
            provider = "lumo",
            "Lumo reports no messages left; not sending until its limit resets"
        );
        return Err(anyhow::Error::new(common::ProviderUsageLimitedError));
    }
    Ok(())
}

/// Proton's session refresh, first-party host only, answered with a client
/// error other than 429: the saved refresh token was rejected (#2310).
fn is_refresh_rejected(method: &str, host: &str, path: &str, status: u16) -> bool {
    method.eq_ignore_ascii_case("POST")
        && host.eq_ignore_ascii_case("lumo.proton.me")
        && path == "/api/auth/refresh"
        && (400..500).contains(&status)
        && status != 429
}

/// A rejected session refresh, or the app falling back to its guest page
/// after the saved slot was opened, means the Proton session is gone. Only
/// the owner can sign in again, so report a typed session expiry (needs_login)
/// before any prompt is typed instead of waiting out the composer (#2310).
fn session_check(refresh_rejected: bool, path_after: Option<&str>) -> Result<()> {
    if refresh_rejected || path_after == Some("guest") {
        tracing::warn!(
            provider = "lumo",
            refresh_rejected,
            path = path_after.unwrap_or("unknown"),
            "Lumo session expired; not sending until the owner signs in again"
        );
        return Err(anyhow::Error::new(
            crate::browser::pool::ProviderSessionExpiredError,
        ));
    }
    Ok(())
}

/// Open the signed-in Proton session slot before waiting for the composer.
/// The slot load is watched for Lumo's own limits response; only the derived
/// state is kept, never the body.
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
        let state = Arc::new(AtomicU8::new(LIMIT_UNKNOWN));
        let observed = Arc::clone(&state);
        let rejected = Arc::new(AtomicBool::new(false));
        let refresh_seen = Arc::clone(&rejected);
        let hook = page.on_response(Arc::new(move |info, response| {
            let host = response.url.host_str().unwrap_or("");
            if response.status == 200 && is_limits_response(host, response.url.path()) {
                if let Some(seen) = limits_state(&response.body) {
                    observed.store(seen, Ordering::Relaxed);
                }
            }
            if is_refresh_rejected(&info.method, host, info.url.path(), response.status) {
                refresh_seen.store(true, Ordering::Relaxed);
            }
        }));
        let opened = page
            .goto(&format!("https://lumo.proton.me/u/{slot}/"))
            .await;
        let started = Instant::now();
        while opened.is_ok()
            && state.load(Ordering::Relaxed) == LIMIT_UNKNOWN
            && !rejected.load(Ordering::Relaxed)
            && started.elapsed() < LIMITS_WAIT
        {
            common::drive_page(page, LIMITS_POLL).await;
        }
        page.off_response(hook);
        opened?;
        let after = page.evaluate(SESSION_SLOT_JS);
        let (after_path, _) = after.as_str().map(slot_to_open).unwrap_or((None, None));
        session_check(rejected.load(Ordering::Relaxed), after_path)?;
        limit_check(state.load(Ordering::Relaxed))?;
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

#[cfg(test)]
mod limit_tests {
    use super::{
        answer_without_status, is_limits_response, limit_check, limits_state, LIMIT_AVAILABLE,
        LIMIT_UNKNOWN, LIMIT_USED_UP,
    };

    #[test]
    fn thinking_status_labels_are_not_the_answer() {
        assert_eq!(answer_without_status("Worked through your question"), None);
        assert_eq!(answer_without_status("Thought this through"), None);
        assert_eq!(
            answer_without_status("Worked through your question\nThe token is abc."),
            Some("The token is abc.".into())
        );
        assert_eq!(
            answer_without_status("The token is abc."),
            Some("The token is abc.".into())
        );
    }
    use crate::providers::common::ProviderUsageLimitedError;

    #[test]
    fn only_lumo_limits_endpoint_is_observed() {
        assert!(is_limits_response("lumo.proton.me", "/api/ai/v1/limits"));
        assert!(!is_limits_response("lumo.proton.me", "/api/ai/v1/models"));
        assert!(!is_limits_response(
            "lumo.proton.me.example",
            "/api/ai/v1/limits"
        ));
        assert!(!is_limits_response("proton.me", "/api/ai/v1/limits"));
    }

    #[test]
    fn zero_lite_messages_is_used_up_and_null_or_positive_is_available() {
        assert_eq!(
            limits_state(br#"{"limits":{"lite":0,"max":0,"images":20}}"#),
            Some(LIMIT_USED_UP)
        );
        assert_eq!(
            limits_state(br#"{"limits":{"lite":12,"max":0}}"#),
            Some(LIMIT_AVAILABLE)
        );
        assert_eq!(
            limits_state(br#"{"limits":{"lite":null}}"#),
            Some(LIMIT_AVAILABLE)
        );
        assert_eq!(limits_state(br#"{"limits":{"max":0}}"#), None);
        assert_eq!(limits_state(br#"{"limits":{"lite":"0"}}"#), None);
        assert_eq!(limits_state(b"not json"), None);
    }

    #[test]
    fn only_used_up_messages_stop_the_attempt_as_a_usage_limit() {
        let error = limit_check(LIMIT_USED_UP).unwrap_err();
        assert!(error.downcast_ref::<ProviderUsageLimitedError>().is_some());
        assert!(limit_check(LIMIT_AVAILABLE).is_ok());
        assert!(limit_check(LIMIT_UNKNOWN).is_ok());
    }
}

#[cfg(test)]
mod session_tests {
    use super::{is_refresh_rejected, session_check};
    use crate::browser::pool::ProviderSessionExpiredError;

    #[test]
    fn only_a_rejected_first_party_refresh_counts() {
        assert!(is_refresh_rejected(
            "POST",
            "lumo.proton.me",
            "/api/auth/refresh",
            400
        ));
        assert!(is_refresh_rejected(
            "post",
            "lumo.proton.me",
            "/api/auth/refresh",
            422
        ));
        assert!(!is_refresh_rejected(
            "POST",
            "lumo.proton.me",
            "/api/auth/refresh",
            200
        ));
        assert!(!is_refresh_rejected(
            "POST",
            "lumo.proton.me",
            "/api/auth/refresh",
            429
        ));
        assert!(!is_refresh_rejected(
            "POST",
            "lumo.proton.me",
            "/api/auth/refresh",
            503
        ));
        assert!(!is_refresh_rejected(
            "GET",
            "lumo.proton.me",
            "/api/auth/refresh",
            400
        ));
        assert!(!is_refresh_rejected(
            "POST",
            "lumo.proton.me",
            "/api/core/v4/users",
            401
        ));
        assert!(!is_refresh_rejected(
            "POST",
            "proton.me.example",
            "/api/auth/refresh",
            400
        ));
    }

    #[test]
    fn a_rejected_refresh_or_the_guest_page_is_a_session_expiry() {
        for (rejected, path) in [(true, Some("slot")), (false, Some("guest")), (true, None)] {
            let error = session_check(rejected, path).unwrap_err();
            assert!(error
                .downcast_ref::<ProviderSessionExpiredError>()
                .is_some());
        }
        assert!(session_check(false, Some("slot")).is_ok());
        assert!(session_check(false, Some("root")).is_ok());
        assert!(session_check(false, None).is_ok());
    }
}
