use crate::metaai_timing::{Step as TimingStep, Timer as StepTimer};
use obscura_core::Page;
use std::time::Duration;

/// The distinct browser timeout phases are preserved as typed errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderTimeoutPhase {
    Submission,
    FirstContent,
    Generation,
}

impl ProviderTimeoutPhase {
    /// Only confirmed new assistant text advances from first-content to
    /// generation. A clicked Send, cleared composer or unchanged old answer
    /// alone cannot prove the current model began responding.
    pub fn after_submission(new_content_observed: bool) -> Self {
        if new_content_observed {
            Self::Generation
        } else {
            Self::FirstContent
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submission => "submission",
            Self::FirstContent => "first_content",
            Self::Generation => "generation",
        }
    }
}

#[cfg(test)]
mod provider_timeout_phase_tests {
    use super::ProviderTimeoutPhase;

    #[test]
    fn typed_timeout_distinguishes_no_first_content_from_partial_generation() {
        assert_eq!(ProviderTimeoutPhase::Submission.as_str(), "submission");
        let no_content = ProviderTimeoutPhase::after_submission(false);
        assert_eq!(no_content, ProviderTimeoutPhase::FirstContent);
        assert_eq!(no_content.as_str(), "first_content");
        let partial = ProviderTimeoutPhase::after_submission(true);
        assert_eq!(partial, ProviderTimeoutPhase::Generation);
        assert_eq!(partial.as_str(), "generation");
    }
}

#[derive(Debug)]
pub struct ProviderTimeoutError {
    provider: String,
    timeout: Duration,
    phase: ProviderTimeoutPhase,
}

impl ProviderTimeoutError {
    pub fn new(provider: &str, timeout: Duration, phase: ProviderTimeoutPhase) -> Self {
        Self {
            provider: provider.to_owned(),
            timeout,
            phase,
        }
    }
}

impl std::fmt::Display for ProviderTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.phase {
            ProviderTimeoutPhase::Submission => write!(
                f,
                "provider '{}' timed out while submitting the prompt after {:?}",
                self.provider, self.timeout
            ),
            ProviderTimeoutPhase::FirstContent => write!(
                f,
                "provider '{}' did not return new assistant content within {:?}",
                self.provider, self.timeout
            ),
            ProviderTimeoutPhase::Generation => write!(
                f,
                "provider '{}' did not complete within {:?}",
                self.provider, self.timeout
            ),
        }
    }
}

impl std::error::Error for ProviderTimeoutError {}

/// A framework-controlled editor discarded a draft after input dispatch.
/// Do not interpret synthetic input events as successful typing. This typed
/// error stays free of the prompt, cookies, page content, or browser URL.
#[derive(Debug)]
pub struct ProviderComposerInputRejectedError;

/// Raised only before any Send click, so the prompt was not sent.
#[derive(Debug)]
pub struct ProviderSendControlDisabledError;

impl std::fmt::Display for ProviderSendControlDisabledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider send control is disabled or composer is missing")
    }
}

impl std::error::Error for ProviderSendControlDisabledError {}

impl std::fmt::Display for ProviderComposerInputRejectedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider input did not retain the prompt after framework render")
    }
}

impl std::error::Error for ProviderComposerInputRejectedError {}

/// A syntactically successful Send click is not proof the provider accepted
/// this prompt. This is a distinct failure from a submission *timeout* or a
/// no-first-content timeout after acknowledged submission. The error carries
/// no prompt, page URL, cookies, DOM text, account identifier or model output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderSubmissionUnacknowledgedError;

impl ProviderSubmissionUnacknowledgedError {
    pub fn phase(self) -> ProviderTimeoutPhase {
        ProviderTimeoutPhase::Submission
    }
}

impl std::fmt::Display for ProviderSubmissionUnacknowledgedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider did not acknowledge prompt submission with a current-turn signal")
    }
}

impl std::error::Error for ProviderSubmissionUnacknowledgedError {}

/// The provider answered the prompt with its own usage-limit notice instead
/// of a reply (Qwen: a finished answer flagged `update_member` with a
/// `recovery_time`, #2217). Nothing was generated for the client, so other
/// providers may serve it. The notice text is never retained or exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderUsageLimitedError;

impl std::fmt::Display for ProviderUsageLimitedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider reported its usage limit instead of a reply")
    }
}

impl std::error::Error for ProviderUsageLimitedError {}

/// A provider produced a visible image-only assistant turn, which the current
/// text-only chat response contract cannot represent. This is terminal and
/// intentionally distinct from a generation timeout; no image URL or alt
/// text is retained or exposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderUnsupportedOutputError {
    provider: String,
}

impl ProviderUnsupportedOutputError {
    pub fn image_only(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
        }
    }
}

impl std::fmt::Display for ProviderUnsupportedOutputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "provider '{}' returned image-only content unsupported by the text response API",
            self.provider
        )
    }
}

impl std::error::Error for ProviderUnsupportedOutputError {}

/// The provider explicitly declined this turn (for example Meta AI's
/// "request was blocked by our security system" stream error). Terminal for
/// this provider and request; it says nothing about provider health. The
/// provider's message is never retained or exposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRefusedError {
    provider: String,
}

impl ProviderRefusedError {
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
        }
    }
}

impl std::fmt::Display for ProviderRefusedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "provider '{}' declined to answer this request",
            self.provider
        )
    }
}

impl std::error::Error for ProviderRefusedError {}

/// The provider reported a temporary block for this account or client (for
/// example ChatGPT's "unusual activity ... try again later" stream error,
/// #2081). Unlike a refusal this is about provider health: the gateway backs
/// off with a long cooldown and never works around it (#1873). The notice text
/// is never retained or exposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderBlockedError {
    provider: String,
}

impl ProviderBlockedError {
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
        }
    }
}

impl std::fmt::Display for ProviderBlockedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "provider '{}' reported a temporary block; backing off",
            self.provider
        )
    }
}

impl std::error::Error for ProviderBlockedError {}

#[cfg(test)]
mod unsupported_output_error_tests {
    use super::ProviderUnsupportedOutputError;

    #[test]
    fn image_only_output_is_a_redacted_typed_terminal_error() {
        let error = anyhow::Error::new(ProviderUnsupportedOutputError::image_only("metaai"));
        assert!(error
            .downcast_ref::<ProviderUnsupportedOutputError>()
            .is_some());
        assert_eq!(
            error.to_string(),
            "provider 'metaai' returned image-only content unsupported by the text response API"
        );
        for private in ["https://", "data:image", "alt text", "secret"] {
            assert!(!error.to_string().contains(private));
        }
    }
}

#[cfg(test)]
mod provider_submission_unacknowledged_error_tests {
    use super::{ProviderSubmissionUnacknowledgedError, ProviderTimeoutError};

    #[test]
    fn redacted_typed_error_is_distinct_from_timeout_and_does_not_echo_prompt() {
        let error = anyhow::Error::new(ProviderSubmissionUnacknowledgedError);
        let typed = error
            .downcast_ref::<ProviderSubmissionUnacknowledgedError>()
            .expect("unacknowledged submission must remain downcastable");
        assert_eq!(typed.phase().as_str(), "submission");
        assert!(error.downcast_ref::<ProviderTimeoutError>().is_none());
        assert_eq!(
            error.to_string(),
            "provider did not acknowledge prompt submission with a current-turn signal"
        );
        assert!(!error.to_string().contains("secret fixture prompt"));
    }
}

/// Static per-provider selector/URL data. Each adapter is a SelectorSet
/// plus the shared interaction logic in this module (ported from v1's
/// per-adapter discover/send bodies, re-expressed in the real obscura
/// API: query_selector instead of find_element, sync evaluate returning
/// serde_json::Value, Element::click synchronous, no type_str).
#[derive(Debug, Clone, Copy)]
pub struct SelectorSet {
    pub url: &'static str,
    pub picker: &'static [&'static str],
    pub input: &'static [&'static str],
    pub send: &'static [&'static str],
    pub response: &'static [&'static str],
    pub new_chat: &'static [&'static str],
    /// JS regex alternation used to filter discovered model labels.
    pub model_keywords: &'static str,
    /// Model-picker trigger→option pairs (Go's modelSelectors). Taken
    /// from Go's pairs for the 5 Go-covered providers; empty for
    /// grok/mistral/perplexity, which have no pair data anywhere —
    /// selection then no-ops gracefully (see select_model).
    pub model_pairs: &'static [(&'static str, &'static str)],
}

/// Effective selector data owned by each adapter. Keeping the same shared
/// send/response implementation avoids drift between configured and built-in paths.
#[derive(Debug, Clone)]
pub struct EffectiveSelectorSet {
    pub picker: Vec<String>,
    pub input: Vec<String>,
    pub send: Vec<String>,
    pub response: Vec<String>,
    pub new_chat: Vec<String>,
}

impl EffectiveSelectorSet {
    pub fn new(base: &SelectorSet, overrides: &crate::config::ProviderSelectorOverrides) -> Self {
        let collect = |original: &[&str], configured: &Option<Vec<String>>| {
            configured
                .clone()
                .unwrap_or_else(|| original.iter().map(|s| (*s).to_owned()).collect())
        };
        Self {
            picker: collect(base.picker, &overrides.picker),
            input: collect(base.input, &overrides.input),
            send: collect(base.send, &overrides.send),
            response: collect(base.response, &overrides.response),
            new_chat: collect(base.new_chat, &overrides.new_chat),
        }
    }

    pub fn input_refs(&self) -> Vec<&str> {
        self.input.iter().map(String::as_str).collect()
    }
    pub fn send_refs(&self) -> Vec<&str> {
        self.send.iter().map(String::as_str).collect()
    }
    pub fn response_refs(&self) -> Vec<&str> {
        self.response.iter().map(String::as_str).collect()
    }
    pub fn picker_refs(&self) -> Vec<&str> {
        self.picker.iter().map(String::as_str).collect()
    }
    pub fn new_chat_refs(&self) -> Vec<&str> {
        self.new_chat.iter().map(String::as_str).collect()
    }
    pub fn adapter_selectors(&self) -> crate::providers::AdapterSelectors {
        crate::providers::AdapterSelectors {
            input_selector: self.input.first().cloned().unwrap_or_default(),
            send_button: self.send.first().cloned().unwrap_or_default(),
            response_container: self.response.first().cloned().unwrap_or_default(),
            model_picker: self.picker.first().cloned().unwrap_or_default(),
        }
    }
}

impl SelectorSet {
    pub fn effective(
        &self,
        overrides: &crate::config::ProviderSelectorOverrides,
    ) -> EffectiveSelectorSet {
        EffectiveSelectorSet::new(self, overrides)
    }
}

/// Streaming indicator shared by all providers. Keep this valid CSS only;
/// text matching is handled by the explicit text-selector helper below.
pub const STREAMING_SELECTOR: &str = r#"[data-is-streaming="true"]"#;

/// Snapshot of the three DOM signals used by the response polling loop.
/// A single page evaluation keeps the signals from drifting across ticks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResponseProbe {
    pub text: Option<String>,
    pub count: usize,
    /// Nonempty visible roots of the selector that supplied `text`, not unrelated fallback selectors.
    pub populated_count: usize,
    pub streaming: bool,
    pub post_answer_affordance: bool,
    /// Count of `pre,code` elements in the responding node. Counts only,
    /// never code text: distinguishes "no code rendered" from "code rendered
    /// but invisible to text extraction" in completion forensics.
    pub code_nodes: usize,
    /// Total `textContent` length of those code containers. A byte count,
    /// never content: splits "empty code shell" (provider stub) from
    /// "content present but unrendered" (extraction blindness).
    pub code_text_len: usize,
    /// Count of visible, nontrivial image elements in the latest assistant turn.
    /// This is a count only; image URLs and alt text never leave the page.
    pub image_count: usize,
    /// Structural snapshot taken only when a code container's text is in the
    /// DOM but absent from the extracted text (extraction blindness). Tag
    /// names, class attributes, computed display/visibility/opacity, inline
    /// display, hidden/aria-hidden/inert flags, rect counts and text LENGTHS
    /// for the container, its ancestors up to the response root, and its
    /// direct children. Never text content. Compact JSON, capped at
    /// `CODE_BLINDNESS_MAX_BYTES`.
    pub code_blindness: Option<String>,
    /// UI control names (aria-label, data-testid, short label) visible in
    /// the current turn's scope when no reply-level done affordance was
    /// recognized. Control chrome only, capped; answer text and code are
    /// excluded. Diagnoses a provider UI change behind the 15 s grace (#136).
    pub reply_controls: Option<String>,
    /// Count of provider refusal frames the gateway bridge has delivered to
    /// this page (Meta AI). Compared against the pre-send baseline.
    pub provider_refusals: usize,
    /// Count of replies that finished without an answer (Meta AI, #2035).
    /// Compared against the pre-send baseline.
    pub empty_replies: usize,
    /// `(response_id, markdown)`: the latest provider-streamed Markdown the
    /// gateway bridge decoded for this page (Meta AI). Lossless where DOM
    /// extraction is not; adopted only for a response id absent at baseline.
    pub stream_reply: Option<(String, String)>,
    /// The provider marked `stream_reply` as the complete reply (Meta AI's
    /// end-of-stream frame). Only meaningful once the reply is adopted.
    pub stream_reply_done: bool,
    /// Set by `adopt_stream_reply` when the adopted reply is complete.
    pub stream_done: bool,
    /// Provider turn-complete notifications seen by this page (ChatGPT).
    /// Compared against the pre-send baseline.
    pub turn_completes: usize,
    pub url: String,
    pub challenge: bool,
}

impl ResponseProbe {
    /// Use the provider-streamed Markdown as this probe's reply text when it
    /// belongs to a response that did not exist at the pre-send baseline.
    /// A previous turn's reply (same id as baseline) is never adopted.
    /// Returns whether `text` now holds the provider-streamed reply.
    pub fn adopt_stream_reply(&mut self, baseline_id: Option<&str>) -> bool {
        if let Some((id, text)) = &self.stream_reply {
            if Some(id.as_str()) != baseline_id {
                self.text = Some(text.clone());
                self.stream_done = self.stream_reply_done;
                return true;
            }
        }
        false
    }

    pub fn stream_reply_id(&self) -> Option<&str> {
        self.stream_reply.as_ref().map(|(id, _)| id.as_str())
    }
}

/// A reply line that opens a fenced block without a language (``` alone).
pub(crate) fn has_unlabelled_code_fence(text: &str) -> bool {
    let mut open = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !open && rest.trim().is_empty() {
                return true;
            }
            open = !open;
        }
    }
    false
}

/// Content-free structure around each code block in the last reply: for the
/// code element and up to six ancestors, the tag, the first classes, and the
/// number and maximum length of text nodes outside the code. Never text.
pub(crate) fn code_block_structure_forensics(page: &Page) -> Option<String> {
    let value = page.evaluate(
        r#"(() => {
            // Outermost code-like elements, including one-line blocks.
            const codes = Array.from(document.querySelectorAll('pre, code, .cm-editor'))
                .filter(el => (el.textContent || '').trim() && !el.parentElement?.closest('pre, code, .cm-editor'))
                .slice(-2);
            return codes.map(code => {
                const chain = [];
                for (let cur = code, d = 0; cur && d <= 6; cur = cur.parentElement, d++) {
                    let texts = 0, maxLen = 0, controls = 0;
                    const walker = document.createTreeWalker(cur, NodeFilter.SHOW_TEXT);
                    for (let t = walker.nextNode(); t; t = walker.nextNode()) {
                        if (code.contains(t)) continue;
                        const v = (t.data || '').trim();
                        if (!v) continue;
                        texts++; maxLen = Math.max(maxLen, v.length);
                        if (t.parentElement && t.parentElement.closest('button, [role="button"]')) controls++;
                    }
                    const cls = String(cur.className && cur.className.baseVal === undefined ? cur.className : '').split(/\s+/).filter(Boolean).slice(0, 4).join('.');
                    chain.push(cur.tagName.toLowerCase() + (cls ? '.' + cls : '') + ' texts=' + texts + ' max=' + maxLen + ' inControls=' + controls);
                }
                // Nearest non-empty text node before the code in document
                // order: its length, its own tag/class chain and the depth at
                // which it meets the code's ancestry. No text.
                let preceding = 'none';
                const all = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
                let last = null;
                for (let t = all.nextNode(); t; t = all.nextNode()) {
                    if (code.contains(t)) break;
                    if ((t.data || '').trim()) last = t;
                }
                if (last) {
                    const own = [];
                    let meet = -1;
                    for (let cur = last.parentElement, d = 0; cur && d < 14; cur = cur.parentElement, d++) {
                        if (cur.contains(code)) { meet = d; break; }
                        const cls = String(cur.className && cur.className.baseVal === undefined ? cur.className : '').split(/\s+/).filter(Boolean).slice(0, 4).join('.');
                        own.push(cur.tagName.toLowerCase() + (cls ? '.' + cls : '') + (cur.matches('button, [role="button"]') ? '[control]' : ''));
                    }
                    let codeDepth = -1;
                    if (meet >= 0) {
                        const meetEl = (() => { let c = last.parentElement; for (let i = 0; i < meet; i++) c = c.parentElement; return c; })();
                        codeDepth = 0;
                        for (let c = code; c && c !== meetEl; c = c.parentElement) codeDepth++;
                    }
                    preceding = 'len=' + last.data.trim().length + ' meetUp=' + meet + ' codeDepth=' + codeDepth + ' chain=' + own.join(' < ');
                }
                return chain.join(' < ') + ' || preceding: ' + preceding;
            });
        })()"#,
    );
    if value.is_null() {
        return None;
    }
    let mut encoded = serde_json::to_string(&value).ok()?;
    encoded.truncate(3000);
    Some(encoded)
}

/// Content-free reply structure (#2276): how many elements each response
/// selector matches, and for the last few visible text-bearing elements
/// outside editors and controls, the tag/class chain (up to eight
/// ancestors) and the text length. Tells which container a renamed reply
/// uses without ever logging text.
pub(crate) fn response_structure_forensics(page: &Page, selectors: &[&str]) -> Option<String> {
    let selectors = serde_json::to_string(selectors).ok()?;
    let value = page.evaluate(&format!(
        r#"(() => {{
            const selectors = {selectors};
            const counts = selectors.map(sel => {{
                try {{ return [sel, document.querySelectorAll(sel).length]; }}
                catch (_) {{ return [sel, -1]; }}
            }});
            const name = el => {{
                const cls = String(el.className && el.className.baseVal === undefined ? el.className : '')
                    .split(/\s+/).filter(Boolean).slice(0, 3).join('.');
                const tid = el.getAttribute && el.getAttribute('data-test-id');
                return el.tagName.toLowerCase() + (cls ? '.' + cls : '') + (tid ? '[data-test-id=' + tid.slice(0, 40) + ']' : '');
            }};
            const skip = 'script, style, noscript, textarea, input, button, [role="button"], [contenteditable="true"], nav, header';
            const owners = [];
            const walker = document.createTreeWalker(document.body || document.documentElement, NodeFilter.SHOW_TEXT);
            for (let t = walker.nextNode(); t; t = walker.nextNode()) {{
                const parent = t.parentElement;
                if (!parent || !(t.data || '').trim() || parent.closest(skip)) continue;
                if (owners[owners.length - 1] !== parent) owners.push(parent);
            }}
            const tail = owners.slice(-4).map(el => {{
                const chain = [];
                for (let cur = el, d = 0; cur && cur !== document.body && d < 8; cur = cur.parentElement, d++) chain.push(name(cur));
                return 'len=' + (el.textContent || '').trim().length + ' ' + chain.join(' < ');
            }});
            return {{ counts, tail }};
        }})()"#
    ));
    if value.is_null() {
        return None;
    }
    let mut encoded = serde_json::to_string(&value).ok()?;
    if encoded.len() > 3000 {
        let mut end = 3000;
        while !encoded.is_char_boundary(end) {
            end -= 1;
        }
        encoded.truncate(end);
    }
    Some(encoded)
}

/// Upper bound for the logged code-blindness snapshot.
pub const CODE_BLINDNESS_MAX_BYTES: usize = 4096;

fn decode_code_blindness(value: Option<&serde_json::Value>) -> Option<String> {
    let value = value.filter(|value| value.is_object())?;
    let mut encoded = serde_json::to_string(value).ok()?;
    if encoded.len() > CODE_BLINDNESS_MAX_BYTES {
        let mut cut = CODE_BLINDNESS_MAX_BYTES;
        while !encoded.is_char_boundary(cut) {
            cut -= 1;
        }
        encoded.truncate(cut);
        encoded.push_str("…[truncated]");
    }
    Some(encoded)
}

pub(crate) fn decode_response_probe(value: serde_json::Value) -> ResponseProbe {
    let url = value
        .get("url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let url_challenge = crate::provider_guard::is_challenge_url(&url);
    ResponseProbe {
        text: value
            .get("text")
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
        // Obscura may deserialize a whole-number JS node count as 1.0.
        // Reuse the submission-count decoder so a new response isn't
        // mistaken for zero during generation polling.
        count: value
            .get("count")
            .and_then(decode_dom_count)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        populated_count: value
            .get("populatedCount")
            .and_then(decode_dom_count)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        // Counts and byte lengths only; code text never leaves the page.
        code_nodes: value
            .get("codeNodes")
            .and_then(decode_dom_count)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        code_text_len: value
            .get("codeTextLen")
            .and_then(decode_dom_count)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        image_count: value
            .get("imageCount")
            .and_then(decode_dom_count)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        code_blindness: decode_code_blindness(value.get("codeBlindness")),
        reply_controls: decode_code_blindness(value.get("replyControls")),
        provider_refusals: value
            .get("providerRefusals")
            .and_then(decode_dom_count)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        empty_replies: value
            .get("emptyReplies")
            .and_then(decode_dom_count)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        stream_reply: value.get("streamReply").and_then(|reply| {
            let id = reply.get("id")?.as_str()?;
            let text = reply.get("text")?.as_str()?;
            (!id.is_empty() && !text.is_empty()).then(|| (id.to_owned(), text.to_owned()))
        }),
        stream_reply_done: value
            .get("streamReply")
            .and_then(|reply| reply.get("done"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        stream_done: false,
        turn_completes: value
            .get("turnCompletes")
            .and_then(decode_dom_count)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        streaming: value
            .get("streaming")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        post_answer_affordance: value
            .get("postAnswerAffordance")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        url,
        challenge: url_challenge
            || value
                .get("challenge")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
    }
}

// The current ChatGPT response root contains multiple independently rendered
// Markdown blocks plus action buttons. Read only outermost visible answer
// blocks; never treat controls, hidden clones or user echoes as model text.
// The same expression is used by synchronous extraction and response polling.
//
// Obscura's pinned innerText now honors computed white-space. Keep response
// extraction on the engine's rendered-text path: hidden and non-rendered
// descendants remain excluded, while preformatted code retains its spacing.
//
// Interactive controls are never model text. A completed ChatGPT turn adds
// a "Reload response" button (and code blocks carry "Copy code"); their
// labels leaked into the final snapshot through innerText. When a read node
// contains a control, use the same walk as the pinned engine's innerText
// (computed display/visibility/white-space, <br>, <p> and block breaks) but
// skip control subtrees. This reads the live DOM without mutating it. If
// stripping would remove every visible character (e.g. a provider wrapping
// the whole message in a clickable element), keep the engine's innerText.
const RESPONSE_RENDERED_TEXT_JS: &str = r#"
    const RESPONSE_CONTROL = 'button, [role="button"]';
    const SCREEN_READER_ONLY = '.cdk-visually-hidden, .sr-only, .visually-hidden, .screen-reader-only';
    const responseBlockDisplays = new Set([
        'block', 'flow-root', 'flex', 'grid', 'list-item', 'table', 'table-caption',
    ]);
    const collectWithoutControls = (node, items, inheritedVisibility, inheritedWhiteSpace) => {
        if (node.nodeType === 3) {
            if (consumedCodeLabels.has(node)) return;
            if (inheritedVisibility === 'visible') {
                items.push({ text: node.data ?? '', whiteSpace: inheritedWhiteSpace });
            }
            return;
        }
        if (node.nodeType !== 1) return;
        if (node.matches(RESPONSE_CONTROL)) {
            // A control's own label is never model text, but a code block
            // wrapped in a clickable card (Meta AI's code view) is content.
            if (inheritedVisibility !== 'visible') return;
            for (const pre of node.querySelectorAll('pre')) {
                const outer = pre.parentElement && pre.parentElement.closest('pre');
                if (outer && node.contains(outer)) continue;
                let shown = true;
                for (let cur = pre; cur && cur !== node; cur = cur.parentElement) {
                    const curStyle = getComputedStyle(cur);
                    if (curStyle.display === 'none' || curStyle.visibility === 'hidden') { shown = false; break; }
                }
                const fenced = shown ? fencedCodeBlock(pre) : null;
                if (fenced !== null) items.push(2, { text: fenced, whiteSpace: 'pre' }, 2);
            }
            return;
        }
        const style = getComputedStyle(node);
        const display = style.display;
        if (display === 'none') return;
        // Screen-reader-only text (Gemini's "Gemini said" heading, #2107) is
        // never rendered for sighted readers and is never model text.
        if (node.matches(SCREEN_READER_ONLY)) return;
        if (style.position === 'absolute' && /rect\(\s*0(px)?[ ,]+0(px)?[ ,]+0(px)?[ ,]+0(px)?\s*\)/.test(style.clip || '')) return;
        const visibility = style.visibility || inheritedVisibility;
        const whiteSpace = style.whiteSpace || inheritedWhiteSpace;
        if (visibility === 'visible' && node.tagName === 'BR') {
            items.push('\n');
            return;
        }
        if (visibility === 'visible' && node.tagName === 'PRE') {
            const fenced = fencedCodeBlock(node);
            if (fenced !== null) {
                items.push(2, { text: fenced, whiteSpace: 'pre' }, 2);
                return;
            }
        }
        if (visibility === 'visible' && isStandaloneCodeBlock(node)) {
            const fenced = fencedCodeBlock(node);
            if (fenced !== null) {
                items.push(2, { text: fenced, whiteSpace: 'pre' }, 2);
                return;
            }
        }
        if (visibility === 'visible' && node.tagName === 'TABLE') {
            const table = markdownTable(node);
            if (table !== null) {
                items.push(2, { text: table, whiteSpace: 'pre' }, 2);
                return;
            }
        }
        if (visibility === 'visible' && node.tagName === 'CODE' && !node.closest('pre')) {
            const inline = String(node.textContent || '');
            if (inline && !inline.includes('\n')) {
                let tick = '`';
                while (inline.includes(tick)) tick += '`';
                const pad = inline.startsWith('`') || inline.endsWith('`') ? ' ' : '';
                items.push({ text: tick + pad + inline + pad + tick, whiteSpace: 'pre' });
                return;
            }
        }
        // A heading is Markdown structure: clients (an agent's compaction
        // template, #2083) match on Markdown section markers, not on bare
        // heading text.
        if (visibility === 'visible' && /^H[1-6]$/.test(node.tagName)) {
            items.push(2, { text: '#'.repeat(Number(node.tagName[1])) + ' ', whiteSpace: 'pre' });
            for (const child of node.childNodes) {
                collectWithoutControls(child, items, visibility, whiteSpace);
            }
            items.push(2);
            return;
        }
        if (visibility === 'visible' && node.tagName === 'LI') {
            const list = node.parentElement;
            let depth = 0;
            for (let cur = list; cur; cur = cur.parentElement) {
                if (cur.tagName === 'UL' || cur.tagName === 'OL') depth++;
            }
            let marker = '- ';
            if (list && list.tagName === 'OL') {
                const start = Number.parseInt(list.getAttribute('start') || '1', 10);
                const index = Array.from(list.children).filter(c => c.tagName === 'LI').indexOf(node);
                marker = String((Number.isFinite(start) ? start : 1) + Math.max(index, 0)) + '. ';
            }
            items.push(1, { text: '  '.repeat(Math.max(depth - 1, 0)) + marker, whiteSpace: 'pre' });
            for (const child of node.childNodes) {
                collectWithoutControls(child, items, visibility, whiteSpace);
            }
            items.push(1);
            return;
        }
        // A list item's own paragraph continues its marker line (Gemini
        // renders <li><p>text</p></li>); later paragraphs start a new line.
        const itemParagraph = node.tagName === 'P' && node.parentElement && node.parentElement.tagName === 'LI';
        const breaks = visibility === 'visible'
            ? (itemParagraph
                ? (node.previousElementSibling ? 1 : 0)
                : (node.tagName === 'P' ? 2 : (responseBlockDisplays.has(display) ? 1 : 0)))
            : 0;
        if (breaks) items.push(breaks);
        for (const child of node.childNodes) {
            collectWithoutControls(child, items, visibility, whiteSpace);
        }
        if (visibility !== 'visible') return;
        if (display === 'table-cell') items.push('\t');
        if (display === 'table-row') items.push('\n');
        if (breaks) items.push(breaks);
    };
    // A code block is Markdown, not laid-out text: emit a fenced block with
    // the language from a `language-*` class or the block's header label,
    // and drop that header (ChatGPT rendered "Python" as a bare first line
    // and lost the fences, so clients showed code as prose). The code body
    // uses the same visibility/white-space walk, so hidden descendants stay
    // excluded and indentation is kept. Returns null when there is no code.
    // A code block rendered without <pre> (a multi-line <code>, an element
    // carrying a language-* class, or a CodeMirror view) is still Markdown
    // code, not prose.
    const isStandaloneCodeBlock = node => {
        if (node.closest('pre')) return false;
        if (node.matches('.cm-editor')) return !!node.querySelector('.cm-content');
        if (node.tagName === 'CODE') {
            if (String(node.textContent || '').includes('\n')) return true;
            // A one-line code block is still a block: providers render it
            // preformatted or as its own block box, unlike inline code in
            // prose (live ChatGPT: a single-line block came back as a
            // "Python" label plus inline backticks).
            // Inline code inside prose (p, li, headings, cells) stays inline
            // even if a provider styles it preformatted.
            if (node.closest('p, li, h1, h2, h3, h4, h5, h6, td, th, blockquote')) return false;
            try {
                const cs = getComputedStyle(node);
                return /^(pre|pre-wrap|break-spaces)$/.test(cs.whiteSpace) || cs.display === 'block';
            } catch (_) { return false; }
        }
        return false;
    };
    // GitHub-flavoured Markdown table; cell text is flattened to one line
    // and pipes are escaped. Returns null for a table without rows.
    const markdownTable = table => {
        const rows = Array.from(table.querySelectorAll('tr'))
            .filter(row => row.closest('table') === table)
            .map(row => Array.from(row.children)
                .filter(cell => cell.tagName === 'TD' || cell.tagName === 'TH')
                .map(cell => textWithoutControls(cell).replace(/\s+/g, ' ').trim().replace(/\|/g, '\\|')))
            .filter(cells => cells.length > 0);
        if (!rows.length) return null;
        const width = Math.max(...rows.map(cells => cells.length));
        const line = cells => '| ' + Array.from({ length: width }, (_, i) => cells[i] ?? '').join(' | ') + ' |';
        return [line(rows[0]), line(Array(width).fill('---')), ...rows.slice(1).map(line)].join('\n');
    };
    // Language label shown in a code block's header, outside the code body.
    // A code block's header is the nearest ancestor (up to ten levels) whose
    // other text is only short header chrome: at most six nodes of at most
    // 40 chars (language label plus control words such as "Copy code").
    // Longer text means surrounding prose and stops the search. Returns the
    // container, its chrome text nodes and the language label, if any.
    const CODE_HEADER_WORDS = new Set(['copy', 'copy code', 'copied', 'copied!', 'edit', 'run', 'download', 'wrap', 'code', 'show more', 'show less', 'preview', 'expand', 'collapse']);
    const codeBlockHeader = code => {
        // Live ChatGPT: the header row shares an ancestor with the <pre> seven
        // levels up. Prose or another code block still stops the search.
        for (let cur = code.parentElement, depth = 0; cur && depth < 10; cur = cur.parentElement, depth++) {
            // An ancestor holding prose structure (or another code block) is
            // the reply, not this block's wrapper: stop.
            const proseOrOtherCode = Array.from(cur.querySelectorAll('p, li, h1, h2, h3, h4, h5, h6, blockquote, table, pre, code'))
                .some(el => !code.contains(el) && !el.contains(code));
            if (proseOrOtherCode) return null;
            const chrome = [];
            let prose = false;
            const walker = document.createTreeWalker(cur, NodeFilter.SHOW_TEXT);
            for (let text = walker.nextNode(); text; text = walker.nextNode()) {
                if (code.contains(text)) continue;
                const value = (text.data || '').trim();
                if (!value) continue;
                if (value.length > 40 || chrome.length >= 6) { prose = true; break; }
                chrome.push(text);
            }
            if (prose) return null;
            if (!chrome.length) continue;
            const label = chrome.find(text => {
                if (text.parentElement && text.parentElement.closest(RESPONSE_CONTROL)) return false;
                const value = text.data.trim().toLowerCase();
                return !CODE_HEADER_WORDS.has(value) && codeLanguage(value) !== '';
            }) || null;
            return { container: cur, chrome, label };
        }
        return null;
    };
    const codeHeaderLabel = (container, code) => {
        const header = codeBlockHeader(code);
        return header && header.container === container ? header.label : null;
    };
    const codeLanguage = value => {
        const lang = String(value || '').trim().toLowerCase();
        return /^[a-z0-9][a-z0-9+#._-]{0,23}$/.test(lang) ? lang : '';
    };
    const codeLabelContainer = code => {
        const header = codeBlockHeader(code);
        return header ? header.container : null;
    };
    // Header labels consumed as a fence language; never emitted as prose.
    const consumedCodeLabels = new Set();
    const markCodeLabels = root => {
        for (const code of root.querySelectorAll('pre, code, .cm-editor')) {
            if (code.tagName !== 'PRE' && !isStandaloneCodeBlock(code)) continue;
            if (code.tagName === 'PRE' && code.parentElement?.closest('pre')) continue;
            const header = codeBlockHeader(code);
            // All header chrome is part of the code block, never prose.
            if (header) for (const text of header.chrome) consumedCodeLabels.add(text);
        }
    };
    const codeHeaderLanguage = (container, code) => {
        const label = codeHeaderLabel(container, code);
        return label ? label.data.trim() : '';
    };
    const fencedCodeBlock = pre => {
        if (pre.matches && pre.matches('.cm-editor')) {
            const lines = Array.from(pre.querySelectorAll('.cm-line')).map(line => line.textContent || '');
            let lang = '';
            const match = /(?:^|\s)(?:language|lang)-([^\s]+)/.exec(String(pre.className || ''));
            if (match) lang = match[1];
            const label = codeLabelContainer(pre) ? codeHeaderLanguage(codeLabelContainer(pre), pre) : '';
            lang = (/^[a-z0-9][a-z0-9+#._-]{0,23}$/.test(String(lang || label).trim().toLowerCase()) ? String(lang || label).trim().toLowerCase() : '');
            const body = lines.join('\n').replace(/\s+$/, '');
            if (!body.trim()) return null;
            let fence = '```';
            while (body.includes(fence)) fence += '`';
            return fence + lang + '\n' + body + '\n' + fence;
        }
        if (pre.tagName === 'CODE' && !pre.closest('pre')) {
            // Header label lives in the code block's wrapper, not in <code>.
            const wrapper = codeLabelContainer(pre);
            const label = wrapper ? codeHeaderLanguage(wrapper, pre) : '';
            const classMatch = /(?:^|\s)(?:language|lang)-([^\s]+)/.exec(String(pre.className || ''));
            const raw = String((classMatch && classMatch[1]) || label).trim().toLowerCase();
            const lang = /^[a-z0-9][a-z0-9+#._-]{0,23}$/.test(raw) ? raw : '';
            let body = textWithoutControls(pre) || String(pre.textContent || '');
            body = body.replace(/^\n+/, '').replace(/\s+$/, '');
            if (!body.trim()) return null;
            let fence = '```';
            while (body.includes(fence)) fence += '`';
            return fence + lang + '\n' + body + '\n' + fence;
        }
        const code = pre.querySelector('code') || pre;
        const sanitize = value => {
            const lang = String(value || '').trim().toLowerCase();
            return /^[a-z0-9][a-z0-9+#._-]{0,23}$/.test(lang) ? lang : '';
        };
        let lang = '';
        for (const el of [code, pre]) {
            const match = /(?:^|\s)(?:language|lang)-([^\s]+)/.exec(el.className && el.className.baseVal === undefined ? el.className : '');
            if (match) { lang = sanitize(match[1]); if (lang) break; }
        }
        if (!lang) {
            // Header label outside <pre>, in the block's wrapper (live
            // ChatGPT streams a sibling "Python" header above the <pre>).
            const header = codeBlockHeader(pre);
            if (header && header.label) lang = sanitize(header.label.data);
        }
        if (!lang && code !== pre) {
            // Header label: visible text inside <pre> but outside <code>.
            const header = [];
            const walker = document.createTreeWalker(pre, NodeFilter.SHOW_TEXT);
            for (let text = walker.nextNode(); text; text = walker.nextNode()) {
                if (code.contains(text) || text.parentElement?.closest(RESPONSE_CONTROL)) continue;
                if ((text.data || '').trim()) header.push(text.data.trim());
            }
            if (header.length === 1) lang = sanitize(header[0]);
        }
        let body = textWithoutControls(code);
        if (!body.trim()) {
            // Live Meta AI (2026-12-13): a laid-out <pre class="chl"> whose
            // 92-char code body computes as entirely non-rendered in the
            // embedded engine (innerText 0) although the provider shows it.
            // A visible, laid-out code box is never meant to be empty, so
            // use the code's own text. Only when NOTHING walks visible:
            // partially hidden code keeps the strict walk above.
            const raw = String(code.textContent || '');
            if (!raw.trim() || !pre.getClientRects().length) return null;
            body = raw;
        }
        body = body.replace(/^\n+/, '').replace(/\s+$/, '');
        let fence = '```';
        while (body.includes(fence)) fence += '`';
        return fence + lang + '\n' + body + '\n' + fence;
    };
    const textWithoutControls = element => {
        const items = [];
        try { markCodeLabels(element); } catch (_) {}
        const rootWhiteSpace = getComputedStyle(element).whiteSpace || 'normal';
        for (const child of element.childNodes) {
            collectWithoutControls(child, items, 'visible', rootWhiteSpace);
        }
        let result = '';
        let pendingBreaks = 0;
        let pendingSpace = false;
        const flushBreaks = () => {
            if (pendingBreaks) {
                if (result) result += '\n'.repeat(pendingBreaks);
                pendingSpace = false;
            }
            pendingBreaks = 0;
        };
        const flushSpace = () => {
            if (pendingSpace && result && !result.endsWith('\n')) result += ' ';
            pendingSpace = false;
        };
        for (const item of items) {
            if (typeof item === 'number') {
                pendingBreaks = Math.max(pendingBreaks, item);
                continue;
            }
            if (typeof item === 'string') {
                if (!item) continue;
                flushBreaks();
                if (item === '\n') {
                    pendingSpace = false;
                    result += '\n';
                } else {
                    flushSpace();
                    result += item;
                }
                continue;
            }
            const mode = item.whiteSpace;
            if (mode === 'pre' || mode === 'pre-wrap' || mode === 'break-spaces') {
                if (item.text) {
                    flushBreaks();
                    flushSpace();
                    result += item.text;
                }
                continue;
            }
            const preLine = mode === 'pre-line';
            const text = String(item.text).replace(/\r\n?/g, '\n');
            for (let index = 0; index < text.length; index++) {
                const char = text[index];
                if (preLine && char === '\n') {
                    flushBreaks();
                    pendingSpace = false;
                    result += '\n';
                } else if (/[ \t\f\n\r]/.test(char)) {
                    pendingSpace = true;
                } else {
                    flushBreaks();
                    flushSpace();
                    result += char;
                }
            }
        }
        return result;
    };
    const visibleText = element => {
        const engine = element.innerText || '';
        let hasControl = false;
        try { hasControl = !!element.querySelector(RESPONSE_CONTROL + ', pre, li, table, code, h1, h2, h3, h4, h5, h6, .cm-editor, ' + SCREEN_READER_ONLY); } catch (_) {}
        if (!hasControl) return engine;
        let stripped = '';
        try { stripped = textWithoutControls(element); } catch (_) { return engine; }
        return stripped.trim() ? stripped : engine;
    };
    const renderedText = node => {
        const ordinary = () => node.querySelector('*')
            ? visibleText(node)
            : (node.textContent || '');
        if (!node.matches(__CHATGPT_RESPONSE_ROOT__)) return ordinary();
        const blocks = Array.from(node.querySelectorAll(__CHATGPT_MARKDOWN_BLOCK__))
            .filter(block => {
                const parentBlock = block.parentElement?.closest(__CHATGPT_MARKDOWN_BLOCK__);
                if (parentBlock && node.contains(parentBlock)) return false;
                if (!block.getClientRects().length ||
                    block.closest('button, [role="button"], [hidden], [inert], [aria-hidden="true"]')) return false;
                // Transparent answer clones remain laid out and have a rect;
                // unlike controls, they must never become response evidence.
                for (let current = block; current && node.contains(current); current = current.parentElement) {
                    const style = getComputedStyle(current);
                    if (style.visibility === 'hidden' || Number(style.opacity) === 0) return false;
                }
                return true;
            });
        return blocks.map(block => block.querySelector('*')
            ? visibleText(block)
            : (block.textContent || '')).join('\n\n');
    };
"#;

/// A selector or label as a JavaScript string literal for page scripts.
pub(crate) fn js_string(value: &str) -> String {
    serde_json::to_string(value).expect("a &str always serializes")
}

/// The rendered-text helper with ChatGPT's reply structure from provider-dom.
pub(crate) fn response_rendered_text_js() -> String {
    use crate::providers::chatgpt::dom;
    RESPONSE_RENDERED_TEXT_JS
        .replace("__CHATGPT_RESPONSE_ROOT__", &js_string(dom::RESPONSE_ROOT))
        .replace(
            "__CHATGPT_MARKDOWN_BLOCK__",
            &js_string(dom::MARKDOWN_BLOCK),
        )
}

/// Read response text, response-node count, and streaming state in one
/// JavaScript evaluation per polling tick.
pub fn response_probe(
    page: &Page,
    selectors: &[&str],
    check_body_challenge: bool,
) -> ResponseProbe {
    let Ok(selectors) = serde_json::to_string(selectors) else {
        return ResponseProbe::default();
    };
    let Ok(streaming_selector) = serde_json::to_string(STREAMING_SELECTOR) else {
        return ResponseProbe::default();
    };
    let nontransparent = nontransparent_ancestors_expression("el");
    let response_text_js = response_rendered_text_js();
    let chatgpt_response_root = js_string(crate::providers::chatgpt::dom::RESPONSE_ROOT);
    let script = format!(
        r#"(() => {{
            const selectors = {selectors};
            const visible = el => {{
                try {{
                    return el.getClientRects().length > 0 &&
                        window.getComputedStyle(el).visibility !== "hidden" &&
                        {nontransparent} &&
                        !el.closest('[hidden], [inert], [aria-hidden="true"]') &&
                        !el.disabled && !el.matches(':disabled') &&
                        !el.closest('fieldset[disabled], [aria-disabled="true"]');
                }} catch (_) {{ return false; }}
            }};
            // A visible wrapper can contain only hidden descendants. Raw
            // textContent must not become a fabricated provider response when
            // innerText is empty. Text-only roots are safe and preserve exact
            // newlines in the pinned embedded Obscura runtime.
            {response_text_js}
            const imageCountFor = node => {{
                if (!node) return 0;
                let images = [];
                try {{
                    if (node.matches && node.matches('img')) images.push(node);
                    images.push(...node.querySelectorAll('img'));
                }} catch (_) {{ return 0; }}
                return images.filter(image => {{
                    try {{
                        const rect = image.getBoundingClientRect();
                        // A visible, large image element is still an image-only
                        // output candidate when its URL is absent or failed to
                        // load. Fail closed with unsupported_output instead of
                        // waiting for a generic generation timeout.
                        return visible(image) && !image.closest('button, [role="button"]') &&
                            rect.width >= 64 && rect.height >= 64;
                    }} catch (_) {{ return false; }}
                }}).length;
            }};
            const nodes = new Set();
            let text = null;
            let lastResponseNode = null;
            let latestVisibleResponseNode = null;
            let populatedCount = 0;
            for (const selector of selectors) {{
                try {{
                    let matches = [];
                    if (selector.startsWith("text:")) {{
                        const parts = selector.slice(5).split("=");
                        if (parts.length >= 2 && parts[0]) {{
                            const tag = parts.shift();
                            const needle = parts.join("=");
                            matches = Array.from(document.querySelectorAll(tag)).filter(el =>
                                (renderedText(el).trim()).includes(needle)
                            );
                        }}
                    }} else {{
                        matches = Array.from(document.querySelectorAll(selector));
                    }}
                    matches = matches.filter(visible);
                    matches.forEach(node => nodes.add(node));
                    if (matches.length) latestVisibleResponseNode = matches[matches.length - 1];
                    if (text === null && matches.length) {{
                        // Frameworks can append a visible but empty assistant
                        // placeholder after a completed reply. Select the last
                        // non-whitespace response instead of treating that
                        // placeholder as the reply or hiding the earlier text.
                        for (let i = matches.length - 1; i >= 0; i -= 1) {{
                            const node = matches[i];
                            const content = renderedText(node);
                            const imageCount = imageCountFor(node);
                            if (content.trim() || imageCount > 0) {{
                                // The latest assistant root owns the result.
                                // Never fall back to old text when this turn
                                // contains only a visible image.
                                text = content.trim() ? content : null;
                                lastResponseNode = node;
                                // Count populated text OR image roots only
                                // within the selector supplying this turn.
                                populatedCount = matches.filter(item =>
                                    renderedText(item).trim() || imageCountFor(item) > 0
                                ).length;
                                break;
                            }}
                        }}
                    }}
                }} catch (_) {{}}
            }}
            // An image-only assistant turn has no rendered text, but must not
            // be treated as silence until the generic generation timeout.
            // Select the latest visible response root only when no text root
            // exists; image counting remains scoped to that one turn.
            if (!lastResponseNode && latestVisibleResponseNode) {{
                lastResponseNode = latestVisibleResponseNode;
                populatedCount = Array.from(nodes).filter(item => renderedText(item).trim() || imageCountFor(item) > 0).length;
            }}
            const imageCount = imageCountFor(lastResponseNode);
            // Hidden, disabled or unrelated Stop controls are not proof
            // of active streaming, just as hidden response nodes are not
            // evidence of a new provider answer.
            let streaming = false;
            try {{
                streaming = Array.from(document.querySelectorAll({streaming_selector})).some(visible);
            }} catch (_) {{}}
            if (!streaming) {{
                // A stale SPA Stop clone can have a box and label while CSS
                // makes the control inert. Do not treat that as active
                // generation. Passive data-is-streaming markers above are
                // intentionally not subject to pointer-actionability.
                const pointerEnabled = button => {{
                    try {{
                        for (let ancestor = button; ancestor; ancestor = ancestor.parentElement) {{
                            if (window.getComputedStyle(ancestor).pointerEvents === "none")
                                return false;
                        }}
                        return true;
                    }} catch (_) {{ return false; }}
                }};
                // Cancellation also recognizes ARIA role buttons. A real
                // active generation must not be mistaken for terminal just
                // because the provider rendered a non-<button> Stop control.
                streaming = Array.from(document.querySelectorAll("button, [role='button']"))
                    .some(button => visible(button) && pointerEnabled(button) &&
                        /^(stop|stop generating|stop generation|stop responding|stop response|stop answering)$/i.test(
                            (button.getAttribute("aria-label") || button.innerText || button.textContent || "").trim()
                        ));
            }}
            const url = String(location.href || "");
            const body = ({check_body_challenge} ? {challenge_text_js} : "").toLowerCase();
            // URL challenge detection runs in Rust using the shared host/path
            // classifier. Query values and chat text must not trip the guard.
            const challenge = ["verify you are human", "confirm you are not a robot", "unusual traffic", "complete the captcha", "security challenge", "checking your browser"].some(marker => body.includes(marker));
            let postAnswerAffordance = false;
            // Which affordance gate decided the outcome (#136 forensics).
            let affordanceScope = "none";
            let affordanceOtherReply = false;
            if (lastResponseNode) {{
                // Only explicit turn roots may attest completion. A generic
                // message-list or conversation wrapper can contain an earlier
                // Copy control alongside the current incomplete response.
                const scopeSelector = "article, [data-message-author-role='assistant'], [data-testid='assistant-message'], [data-testid^='assistant-message-'], [data-testid='conversation-turn'], [data-testid^='conversation-turn-'], [data-testid='message']";
                // A Copy/Retry control is terminal evidence ONLY when scoped to
                // the same visible response turn. Climbing past an <article>
                // can discover an old reply's Copy button in the conversation
                // root and falsely complete the current partial answer.
                let scope = null;
                try {{ scope = lastResponseNode.closest(scopeSelector); }} catch (_) {{}}
                // ChatGPT's current page has no recognized turn wrapper; the
                // reply control ("Reload response") sits INSIDE the matched
                // response node itself (live #136 forensics: turnScope=null,
                // nodeIsDil=false, control r=inside, pointer-enabled). Controls
                // inside the answer's own node belong to that answer, so the
                // node is its own scope. Nothing outside it is borrowed, and
                // code-copy controls are still excluded below.
                if (!scope) scope = lastResponseNode;
                if (scope) {{
                    affordanceScope = scope === lastResponseNode ? "response_root" : String(scope.tagName || "").toLowerCase();
                    // An <article> may wrap a whole conversation instead of
                    // one turn. If it contains another independent visible
                    // answer root, none of its buttons are attributable to
                    // this response. Nested selectors for this SAME reply
                    // are not independent sibling turns.
                    const hasOtherReply = Array.from(nodes).some(node =>
                        node !== lastResponseNode && scope.contains(node) &&
                        !lastResponseNode.contains(node) &&
                        !node.contains(lastResponseNode));
                    affordanceOtherReply = hasOtherReply;
                    if (!hasOtherReply) {{
                        let buttons = [];
                        try {{ buttons = Array.from(scope.querySelectorAll("button, [role='button']")); }} catch (_) {{}}
                        // The in-answer "Copy code" control is not proof that
                        // the assistant turn finished. Never classify by an
                        // unanchored substring across unrelated attributes.
                        const replyActions = /^(copy|copy response|copy answer|copy message|regenerate|regenerate response|reload response|retry|retry response|good response|bad response|thumbs up|thumbs down)$/;
                        const replyTestIds = /^(copy-(response|answer|message)(-button)?|(response|answer|message)-copy(-button)?|regenerate(-response)?-button|retry-response-button|thumbs-(up|down)(-button)?)$/;
                        const normalize = value => String(value || "").trim().toLowerCase().replace(/\s+/g, " ");
                        postAnswerAffordance = buttons.some(button => {{
                            if (!visible(button)) return false;
                            // A CSS-inert reply action is not evidence that
                            // generation finished. Scope this to reply actions:
                            // noninteractive response text may still be valid.
                            let pointerEnabled = true;
                            try {{
                                for (let ancestor = button; ancestor && ancestor.nodeType === 1; ancestor = ancestor.parentElement) {{
                                    if (window.getComputedStyle(ancestor).pointerEvents === 'none') {{
                                        pointerEnabled = false;
                                        break;
                                    }}
                                }}
                            }} catch (_) {{ pointerEnabled = false; }}
                            if (!pointerEnabled) return false;
                            const aria = normalize(button.getAttribute("aria-label"));
                            const label = normalize(button.innerText || button.textContent);
                            const testId = normalize(button.getAttribute("data-testid"));
                            // Code-block copy actions can have the same short
                            // "Copy" label as a completed response. Semantic
                            // code descendants and explicit code-copy test IDs
                            // are never a reply-level done signal.
                            if (button.closest("pre, code") ||
                                /^(copy-code|copy-code-button|code-copy|code-copy-button)$/.test(testId)) return false;
                            // An explicit aria-label contradicting a reply
                            // control is authoritative even if inner text or
                            // a broad test id happens to say "Copy".
                            if (aria && !replyActions.test(aria)) return false;
                            return replyActions.test(aria || label) ||
                                replyTestIds.test(testId);
                        }});
                    }}
                }}
                // An unrecognized turn root cannot safely borrow controls
                // from an ancestor. Retain the conservative idle fallback.
            }}
            // Code containers present without extractable text mean the
            // response rendered something text extraction cannot see.
            // Counts and byte lengths only, never markup or code content.
            // textContent ignores layout, so a positive length with static
            // extracted text means present-but-unrendered; zero length with
            // code nodes present means the provider left the shell empty.
            let codeNodes = 0;
            let codeTextLen = 0;
            const codeEls = [];
            try {{
                if (lastResponseNode) {{
                    if (lastResponseNode.matches && lastResponseNode.matches("pre, code")) codeEls.push(lastResponseNode);
                    codeEls.push(...lastResponseNode.querySelectorAll("pre, code"));
                    codeNodes = codeEls.length;
                    for (const el of codeEls) codeTextLen += (el.textContent || "").length;
                }}
            }} catch (_) {{}}
            // Extraction blindness forensics (epic #1815 #A): when a code
            // container's text sits in the DOM but not in the extracted
            // text, record WHY the engine withheld it. Structure only: tag,
            // class attribute, computed styles, flags, rect counts and text
            // lengths. Never code or response content.
            let codeBlindness = null;
            try {{
                if (lastResponseNode && codeTextLen > 0) {{
                    // Whitespace-free comparison: block layout inserts line
                    // breaks between a language label and the code body that
                    // textContent does not have, and vice versa.
                    const dense = value => String(value || "").replace(/\s+/g, "");
                    const extracted = dense(text);
                    const outermost = codeEls.filter(el => {{
                        const outer = el.parentElement && el.parentElement.closest("pre, code");
                        return !(outer && (outer === lastResponseNode || lastResponseNode.contains(outer)));
                    }});
                    const missing = outermost.filter(el => {{
                        // A fenced block drops the <pre> header label and
                        // copy control; only the code body must be present.
                        const body = el.tagName === "PRE" && el.querySelector("code") || el;
                        const raw = dense(body.textContent);
                        return raw && !extracted.includes(raw);
                    }});
                    if (missing.length) {{
                        const describe = el => {{
                            const style = window.getComputedStyle(el);
                            return {{
                                tag: String(el.tagName || "").toLowerCase(),
                                cls: String(el.getAttribute("class") || "").slice(0, 160),
                                display: style.display,
                                visibility: style.visibility,
                                opacity: style.opacity,
                                inlineDisplay: el.style ? String(el.style.display || "") : "",
                                hidden: el.hasAttribute("hidden"),
                                ariaHidden: el.getAttribute("aria-hidden"),
                                inert: el.hasAttribute("inert"),
                                rects: el.getClientRects().length,
                                textLen: String(el.textContent || "").length,
                                shownLen: String(el.innerText || "").length,
                                role: el.getAttribute("role"),
                                inControl: !!el.closest("button, [role='button']"),
                                // Counts of descendant computed displays and
                                // hidden visibility; no tags' text.
                                descendantDisplays: (() => {{
                                    const counts = {{}};
                                    for (const d of Array.from(el.querySelectorAll("*")).slice(0, 400)) {{
                                        const ds = window.getComputedStyle(d);
                                        const key = ds.display + (ds.visibility === "visible" ? "" : ":" + ds.visibility);
                                        counts[key] = (counts[key] || 0) + 1;
                                    }}
                                    return counts;
                                }})(),
                            }};
                        }};
                        codeBlindness = {{
                            missing: missing.length,
                            of: outermost.length,
                            samples: missing.slice(0, 2).map(el => {{
                                const chain = [];
                                for (let cur = el; cur && chain.length < 12; cur = cur.parentElement) {{
                                    chain.push(describe(cur));
                                    if (cur === lastResponseNode) break;
                                }}
                                return {{ chain, children: Array.from(el.children).slice(0, 8).map(describe) }};
                            }}),
                        }};
                    }}
                }}
            }} catch (_) {{}}
            // Reply-affordance forensics (#136): which controls exist when
            // none was recognized as a reply-level done signal. Names only.
            let replyControls = null;
            try {{
                if (lastResponseNode && !postAnswerAffordance) {{
                    const turnSelector = "article, [data-message-author-role='assistant'], [data-testid='assistant-message'], [data-testid^='assistant-message-'], [data-testid='conversation-turn'], [data-testid^='conversation-turn-'], [data-testid='message']";
                    let turn = null;
                    try {{ turn = lastResponseNode.closest(turnSelector); }} catch (_) {{}}
                    const root = turn || lastResponseNode.parentElement;
                    if (root) {{
                        const items = Array.from(root.querySelectorAll("button, [role='button']"))
                            .filter(button => visible(button) && !button.closest("pre, code, p, li, td, th"))
                            .slice(0, 16)
                            .map(button => ({{
                                a: String(button.getAttribute("aria-label") || "").slice(0, 48),
                                t: String(button.getAttribute("data-testid") || "").slice(0, 48),
                                l: String(button.innerText || "").trim().replace(/\s+/g, " ").slice(0, 24),
                                r: lastResponseNode.contains(button) ? "inside" : "outside",
                                pe: (() => {{
                                    try {{
                                        for (let ancestor = button; ancestor && ancestor.nodeType === 1; ancestor = ancestor.parentElement) {{
                                            if (window.getComputedStyle(ancestor).pointerEvents === "none") return false;
                                        }}
                                        return true;
                                    }} catch (_) {{ return false; }}
                                }})(),
                            }}));
                        let dil = false;
                        try {{ dil = lastResponseNode.matches({chatgpt_response_root}); }} catch (_) {{}}
                        replyControls = {{
                            turnScope: turn ? String(turn.tagName || "").toLowerCase() : null,
                            nodeIsDil: dil,
                            nodeCls: String(lastResponseNode.getAttribute("class") || "").slice(0, 120),
                            nodeTag: String(lastResponseNode.tagName || "").toLowerCase(),
                            affordanceScope,
                            otherReply: affordanceOtherReply,
                            count: items.length,
                            items,
                        }};
                    }}
                }}
            }} catch (_) {{}}
            const providerRefusals = Number(globalThis.__chatGatewayProviderRefusals) || 0;
            const turnCompletes = Number(globalThis.__chatGatewayTurnCompletes) || 0;
            const emptyReplies = Number(globalThis.__chatGatewayEmptyReplies) || 0;
            let streamReply = null;
            try {{
                const reply = globalThis.__chatGatewayStreamReply;
                if (reply && typeof reply.id === "string" && typeof reply.text === "string") {{
                    streamReply = {{ id: reply.id, text: reply.text, done: reply.done === true }};
                }}
            }} catch (_) {{}}
            return {{ text, count: nodes.size, populatedCount, streaming, postAnswerAffordance, url, challenge, codeNodes, codeTextLen, imageCount, codeBlindness, replyControls, providerRefusals, emptyReplies, streamReply, turnCompletes }};
        }})()"#,
        check_body_challenge = check_body_challenge,
        challenge_text_js = crate::provider_guard::NON_MESSAGE_CHALLENGE_TEXT_JS,
    );
    decode_response_probe(page.evaluate(&script))
}

#[cfg(test)]
mod transparent_response_probe_tests {
    use super::response_probe;

    #[tokio::test]
    async fn transparent_answer_and_stop_clones_do_not_replace_visible_turn() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><head><style>
            .transparent { opacity: 0; }
            .translucent { opacity: 0.5; }
        </style></head><body>
            <article id="old"><div class="answer">visible prior answer</div></article>
            <article id="ghost" class="transparent">
                <div class="answer">invisible ghost answer</div>
                <button aria-label="Stop generating">Stop</button>
            </article>
            <article><div class="answer" style="opacity:0">self-invisible answer</div></article>
            <button data-is-streaming="true" style="opacity:0">invisible streaming signal</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let prior = response_probe(&page, &[".answer"], false);
        assert_eq!(prior.text.as_deref(), Some("visible prior answer"));
        assert_eq!(
            prior.count, 1,
            "transparent reply must not raise root count"
        );
        assert_eq!(prior.populated_count, 1);
        assert!(
            !prior.streaming,
            "transparent Stop must not extend generation"
        );

        page.evaluate("document.querySelector('#ghost').className = 'translucent'");
        let new_turn = response_probe(&page, &[".answer"], false);
        assert_eq!(new_turn.text.as_deref(), Some("invisible ghost answer"));
        assert_eq!(new_turn.count, 2);
        assert_eq!(new_turn.populated_count, 2);
        assert!(
            new_turn.streaming,
            "nonzero-opacity Stop remains actionable"
        );
    }

    #[tokio::test]
    async fn transparent_copy_controls_cannot_certify_turn_completion() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><head><style>
            .transparent { opacity: 0; }
            .translucent { opacity: 0.5; }
        </style></head><body>
            <article>
                <div class="answer">partial answer</div>
                <section id="ghost-actions" class="transparent">
                    <button aria-label="Copy">Copy</button>
                </section>
                <button style="opacity:0" aria-label="Regenerate">Regenerate</button>
            </article>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let hidden = response_probe(&page, &[".answer"], false);
        assert_eq!(hidden.text.as_deref(), Some("partial answer"));
        assert!(
            !hidden.post_answer_affordance,
            "transparent Copy/Retry is not terminal evidence"
        );

        page.evaluate("document.querySelector('#ghost-actions').className = 'translucent'");
        let visible = response_probe(&page, &[".answer"], false);
        assert!(
            visible.post_answer_affordance,
            "nonzero-opacity same-turn Copy remains completion evidence"
        );
    }

    #[tokio::test]
    async fn code_containers_are_counted_and_visible_code_is_extracted() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div data-testid="bot-message"><p>Python</p><pre><code>print("FROBNICATE-123")</code></pre></div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        // MetaAI-shaped assistant node: whole-container innerText extraction
        // includes laid-out code text (fence markers are rendering, not text).
        let probe = response_probe(&page, &["div[data-testid=\"bot-message\"]"], false);
        assert!(
            probe
                .text
                .as_deref()
                .is_some_and(|t| t.contains("FROBNICATE-123")),
            "laid-out code content must be extractable, got {:?}",
            probe.text
        );
        assert_eq!(
            probe.code_nodes, 2,
            "nested pre+code both count; counts only, never code text"
        );
        // print("FROBNICATE-123") is 23 chars in each of pre and code.
        assert_eq!(probe.code_text_len, 46);
    }

    #[tokio::test]
    async fn hidden_code_is_counted_but_not_extracted_as_response() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div data-testid="bot-message"><p>Python</p><pre hidden><code>print("FROBNICATE-123")</code></pre></div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let probe = response_probe(&page, &["div[data-testid=\"bot-message\"]"], false);
        assert!(
            probe
                .text
                .as_deref()
                .is_some_and(|t| !t.contains("FROBNICATE-123")),
            "hidden code must not become response text, got {:?}",
            probe.text
        );
        assert_eq!(
            probe.code_nodes, 2,
            "hidden code still counts: present-but-invisible at completion is diagnosable"
        );
        // textContent ignores layout: the hidden code's 46 bytes are
        // measurable without ever becoming response text.
        assert_eq!(probe.code_text_len, 46);
        // Blindness forensics name the withholding element structurally.
        let snapshot = probe
            .code_blindness
            .as_deref()
            .expect("present-but-unextracted code must produce a structural snapshot");
        let parsed: serde_json::Value = serde_json::from_str(snapshot).unwrap();
        assert_eq!(parsed["missing"], 1);
        assert_eq!(parsed["samples"][0]["chain"][0]["tag"], "pre");
        assert_eq!(parsed["samples"][0]["chain"][0]["hidden"], true);
        assert_eq!(parsed["samples"][0]["chain"][0]["textLen"], 23);
        assert!(
            !snapshot.contains("FROBNICATE") && !snapshot.contains("print"),
            "snapshot must carry structure and lengths only, got {snapshot}"
        );
    }

    /// Live 2026-12-13 Meta AI turn: the answer was only the "Python"
    /// header of a code card; the code sat in `ur-code-block__content`.
    #[tokio::test]
    async fn code_block_inside_a_clickable_card_is_still_extracted() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><div class=\"markdown-content\">\
             <div class=\"ur-code-block\"><div>Python</div>\
             <div class=\"ur-code-block__content\" role=\"button\" tabindex=\"0\">\
             <div class=\"prose\"><pre class=\"chl\"><code>def g():\n    return 1</code></pre></div>\
             <span>Open</span></div></div></div></div>",
        )
        .await;
        let text = probe.text.expect("response text");
        assert!(
            text.contains("```\ndef g():\n    return 1\n```"),
            "code inside a clickable card is content, got {text:?}"
        );
        assert!(
            !text.contains("Open"),
            "control label stays excluded, got {text:?}"
        );
        assert_eq!(probe.code_blindness, None);
    }

    /// Live Meta AI: every token of a laid-out code block computed as
    /// non-rendered in the embedded engine, so only the "Python" header
    /// reached the answer. The visible code box's own text is used.
    #[tokio::test]
    async fn laid_out_code_box_whose_body_computes_hidden_uses_its_text() {
        let probe = probe_fixture(
            "<style>.chl span { display: none; }</style>\
             <div data-testid=\"bot-message\"><div class=\"ur-code-block\"><div>Python</div>\
             <div class=\"ur-code-block__content\"><pre class=\"chl\"><code>\
             <span>def g():</span>\n<span>    return 1</span></code></pre></div></div></div>",
        )
        .await;
        let text = probe.text.expect("response text");
        // The sibling header label now supplies the fence language and is
        // not repeated as prose.
        assert_eq!(
            text.trim(),
            "```python\ndef g():\n    return 1\n```",
            "got {text:?}"
        );
        assert_eq!(probe.code_blindness, None);
    }

    #[tokio::test]
    async fn hidden_code_inside_a_control_is_not_extracted() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Answer</p>\
             <button><pre style=\"display:none\"><code>GHOST-CODE-77</code></pre>Copy</button></div>",
        )
        .await;
        let text = probe.text.expect("response text");
        assert!(
            !text.contains("GHOST-CODE-77") && !text.contains("Copy"),
            "got {text:?}"
        );
    }

    async fn probe_fixture(body: &str) -> super::ResponseProbe {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = format!("<html><body>{body}</body></html>");
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        response_probe(&page, &["div[data-testid=\"bot-message\"]"], false)
    }

    #[tokio::test]
    async fn multiline_code_keeps_newlines_and_indentation() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Here is the helper:</p>\
             <pre><div>Python</div><code>def frobnicate(n):\n    if n:\n        return n * 2\n    return 0\n\nprint(frobnicate(21))\n</code></pre>\
             <p>Call it with any integer.</p></div>",
        )
        .await;
        let text = probe.text.expect("response text");
        assert!(
            text.contains(
                "def frobnicate(n):\n    if n:\n        return n * 2\n    return 0\n\nprint(frobnicate(21))"
            ),
            "code whitespace must survive extraction, got {text:?}"
        );
        assert!(text.starts_with("Here is the helper:"), "got {text:?}");
        assert!(
            text.trim_end().ends_with("Call it with any integer."),
            "got {text:?}"
        );
        assert!(
            text.contains("\n\n```python\ndef frobnicate(n):")
                && text.contains("print(frobnicate(21))\n```\n\n"),
            "the header label becomes the fence language, got {text:?}"
        );
        assert!(
            !text.contains("Python"),
            "header label is not code text, got {text:?}"
        );
        assert_eq!(
            probe.code_blindness, None,
            "fully extracted code is not blindness"
        );
    }

    #[tokio::test]
    async fn highlighted_multiline_code_keeps_whitespace() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><pre><code>\
             <span class=\"kw\">for</span> i <span class=\"kw\">in</span> <span class=\"fn\">range</span>(3):\n    \
             <span class=\"fn\">print</span>(i)</code></pre></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("```\nfor i in range(3):\n    print(i)\n```")
        );
    }

    /// Live 2026-12-13 OpenCode turn: ChatGPT's code block came back as a
    /// bare "Python" line plus code, so OpenCode rendered code as prose.
    #[tokio::test]
    async fn chatgpt_code_block_becomes_fenced_markdown_without_controls() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Use this:</p>\
             <pre><div><div>Python</div><button>Copy code</button></div>\
             <div><code class=\"whitespace-pre language-python\">def f(x):\n    return x + 1\n</code></div></pre>\
             <p>Done.</p></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("Use this:\n\n```python\ndef f(x):\n    return x + 1\n```\n\nDone.")
        );
    }

    #[tokio::test]
    async fn lists_keep_markdown_markers_and_nesting() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Steps:</p>\
             <ul><li>Repeated <strong>validation</strong></li>\
             <li>Repeated response<ul><li>nested detail</li></ul></li></ul>\
             <ol start=\"3\"><li>third</li><li>fourth</li></ol></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("Steps:\n\n- Repeated validation\n- Repeated response\n  - nested detail\n3. third\n4. fourth")
        );
    }

    #[tokio::test]
    async fn tables_become_markdown_tables() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><table><thead><tr><th>Provider</th><th>Transport</th></tr></thead>\
             <tbody><tr><td>ChatGPT</td><td>WebSocket</td></tr><tr><td>Meta AI</td><td>a | b</td></tr></tbody></table></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("| Provider | Transport |\n| --- | --- |\n| ChatGPT | WebSocket |\n| Meta AI | a \\| b |")
        );
    }

    #[tokio::test]
    async fn inline_code_keeps_backticks() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Run <code>cargo test</code> now.</p></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("Run `cargo test` now.")
        );
    }

    #[tokio::test]
    async fn code_block_without_pre_uses_its_header_language() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><div><div><span>Python</span></div>\
             <div><code style=\"white-space: pre\">import re\n\ndef f(s):\n    return s\n</code></div></div></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("```python\nimport re\n\ndef f(s):\n    return s\n```")
        );
    }

    #[tokio::test]
    async fn one_line_code_block_is_fenced_not_inline() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><div><div><span>Python</span></div>\
             <div><code style=\"white-space: pre\">def g(): return 'X'</code></div></div>\
             <p>Inline <code style=\"white-space: pre-wrap\">x</code> stays inline.</p></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("```python\ndef g(): return 'X'\n```\n\nInline `x` stays inline.")
        );
    }

    #[tokio::test]
    async fn deeply_nested_code_header_label_becomes_the_fence_language() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Here:</p><div class=\"block\">\
             <div class=\"header\"><div><span>Python</span></div><button>Copy</button></div>\
             <div class=\"body\"><div><div><code style=\"white-space: pre\">def g(): return 'X'</code></div></div></div>\
             </div></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("Here:\n\n```python\ndef g(): return 'X'\n```")
        );
    }

    #[tokio::test]
    async fn code_header_chrome_is_not_prose_and_supplies_the_language() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Here is the function you asked for.</p><div class=\"block\">\
             <div class=\"header\"><span>Python</span><div class=\"copy\"><span>Copy code</span></div></div>\
             <div class=\"body\"><div><code style=\"white-space: pre\">def g():\n    return 'X'</code></div></div>\
             </div></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("Here is the function you asked for.\n\n```python\ndef g():\n    return 'X'\n```")
        );
    }

    #[tokio::test]
    async fn pre_block_with_a_sibling_header_label_uses_it_as_the_language() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Code:</p><div class=\"block\">\
             <div class=\"header\"><span>Python</span><span>Copy code</span></div>\
             <pre><code>def g():\n    return 1</code></pre></div></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("Code:\n\n```python\ndef g():\n    return 1\n```")
        );
    }

    #[tokio::test]
    async fn chatgpt_code_header_seven_levels_above_pre_supplies_the_language() {
        // Shape from live forensics (#1894): the label sits in a header row
        // whose common ancestor with the <pre> is seven levels above it.
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Code:</p><div class=\"codeblock\">\
             <div class=\"flex items-center\"><div class=\"truncate\">Python</div><button>Copy code</button></div>\
             <div class=\"grid\"><div class=\"cell\"><div class=\"inline\"><div class=\"scroll\"><div class=\"relative\">\
             <div class=\"chatgpt-code-scrollport\"><pre class=\"m-0\"><code>def g():\n    return 1</code></pre>\
             </div></div></div></div></div></div></div></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("Code:\n\n```python\ndef g():\n    return 1\n```")
        );
    }

    #[tokio::test]
    async fn codemirror_block_becomes_fenced_code() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><div><div>python</div>\
             <div class=\"cm-editor\"><div class=\"cm-content\"><div class=\"cm-line\">def f():</div>\
             <div class=\"cm-line\">    return 1</div></div></div></div></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("```python\ndef f():\n    return 1\n```")
        );
    }

    #[tokio::test]
    async fn code_containing_a_fence_gets_a_longer_fence() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><pre><code class=\"language-markdown\">```\nx\n```</code></pre></div>",
        )
        .await;
        assert_eq!(
            probe.text.as_deref().map(str::trim),
            Some("````markdown\n```\nx\n```\n````")
        );
    }

    #[tokio::test]
    async fn whitespace_restoration_never_reveals_hidden_code_descendants() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>Snippet:</p>\
             <pre><code>first_line()\n<span hidden>GHOST-SECRET-42</span>\nlast_line()</code></pre></div>",
        )
        .await;
        let text = probe.text.expect("response text");
        assert!(
            !text.contains("GHOST-SECRET-42"),
            "hidden descendant must never be extracted, got {text:?}"
        );
        assert!(
            text.contains("first_line()") && text.contains("last_line()"),
            "got {text:?}"
        );
        let snapshot = probe
            .code_blindness
            .expect("partially withheld code is reported");
        assert!(!snapshot.contains("GHOST") && !snapshot.contains("first_line"));
    }

    #[tokio::test]
    async fn prose_without_code_is_unchanged() {
        let probe = probe_fixture(
            "<div data-testid=\"bot-message\"><p>One   spaced\nline.</p><p>Second paragraph.</p></div>",
        )
        .await;
        let text = probe.text.expect("response text");
        assert!(text.contains("Second paragraph."), "got {text:?}");
        assert!(
            !text.contains("One   spaced"),
            "prose whitespace stays engine-rendered, got {text:?}"
        );
        assert_eq!(probe.code_blindness, None);
    }

    #[tokio::test]
    async fn pointer_inert_reply_actions_cannot_certify_completion() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article>
                <div class="answer">still generating</div>
                <section id="inert-ancestor" style="pointer-events:none">
                    <button id="inherited" style="pointer-events:auto"
                        aria-label="Copy">Copy</button>
                </section>
                <button id="inert-self" style="pointer-events:none"
                    aria-label="Retry">Retry</button>
            </article>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let partial = response_probe(&page, &[".answer"], false);
        assert_eq!(partial.text.as_deref(), Some("still generating"));
        assert!(
            !partial.post_answer_affordance,
            "pointer-inert ancestor and self controls must not certify completion"
        );

        page.evaluate("document.querySelector('#inert-ancestor').style.pointerEvents = 'auto'");
        let done = response_probe(&page, &[".answer"], false);
        assert!(
            done.post_answer_affordance,
            "ordinary actionable same-turn Copy still certifies completion"
        );

        page.evaluate("document.querySelector('#inert-ancestor').style.pointerEvents = 'none'");
        page.evaluate("document.querySelector('#inert-self').style.pointerEvents = 'auto'");
        assert!(
            response_probe(&page, &[".answer"], false).post_answer_affordance,
            "actionable sibling Retry remains valid independently"
        );
        page.evaluate("document.querySelector('#inert-self').style.pointerEvents = 'none'");
        assert!(
            !response_probe(&page, &[".answer"], false).post_answer_affordance,
            "restoring both CSS blocks revokes terminal evidence"
        );
    }
}

#[cfg(test)]
mod chat_text_challenge_regression_tests {
    #[tokio::test]
    async fn assistant_quoting_challenge_phrases_does_not_trip_response_poller() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div data-message-author-role="assistant"><div class="answer">To verify you are human, follow the on-screen instructions</div></div>
            <textarea id="composer"></textarea>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let normal = super::response_probe(&page, &[".answer"], true);
        assert!(
            !normal.challenge,
            "response text must not be a challenge page"
        );
        assert_eq!(
            normal.text.as_deref(),
            Some("To verify you are human, follow the on-screen instructions")
        );
        page.evaluate(
            "document.body.insertAdjacentHTML('beforeend', '<h1>Security challenge</h1>')",
        );
        let blocked = super::response_probe(&page, &[".answer"], true);
        assert!(
            blocked.challenge,
            "visible verification UI must still block"
        );
    }
}

#[cfg(test)]
mod streaming_visibility_regression_tests {
    use super::response_probe;

    #[tokio::test]
    async fn hidden_stop_controls_and_unrelated_buttons_do_not_extend_generation() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><div class="answer">done</div><button id="stop" aria-label="Stop generating" style="display:none">Stop</button><span data-is-streaming="true" hidden></span><button aria-label="Stop sharing">Stop sharing</button></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let idle = response_probe(&page, &[".answer"], false);
        assert!(!idle.streaming, "hidden controls are not active generation");

        page.evaluate("document.querySelector('#stop').style.display = 'block'");
        let active = response_probe(&page, &[".answer"], false);
        assert!(
            active.streaming,
            "a visible Stop generating button is active"
        );
    }
    #[tokio::test]
    async fn css_pointer_inert_stop_clones_do_not_extend_streaming() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div class="answer">completed reply</div>
            <button style="pointer-events:none" aria-label="Stop generating">stale Stop</button>
            <section style="pointer-events:none">
                <button style="pointer-events:auto" aria-label="Stop responding">stale child</button>
            </section>
            <button id="new-stop" aria-label="Stop" hidden>Stop</button>
            <div id="stream-marker" data-is-streaming="true"
                style="pointer-events:none" hidden>generating</div>
            <button aria-label="Stop sharing">Stop sharing</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(
            !response_probe(&page, &[".answer"], false).streaming,
            "pointer-inert Stop clones and unrelated actions cannot imply generation"
        );

        page.evaluate("document.querySelector('#new-stop').hidden = false");
        assert!(
            response_probe(&page, &[".answer"], false).streaming,
            "a newly actionable exact Stop still indicates generation"
        );
        page.evaluate("document.querySelector('#new-stop').hidden = true");
        assert!(!response_probe(&page, &[".answer"], false).streaming);

        page.evaluate("document.querySelector('#stream-marker').hidden = false");
        assert!(
            response_probe(&page, &[".answer"], false).streaming,
            "a passive explicit streaming marker remains valid with pointer-events:none"
        );
        page.evaluate("document.querySelector('#stream-marker').hidden = true");
        assert!(!response_probe(&page, &[".answer"], false).streaming);
    }

    #[tokio::test]
    async fn actionable_aria_role_stop_matches_cancellation_streaming_policy() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div class="answer">partial assistant answer</div>
            <div id="role-stop" role="button" aria-label="Stop generating">Stop</div>
            <section id="inert-parent" style="pointer-events:none">
                <span id="inert-role-stop" role="button"
                    style="pointer-events:auto" aria-label="Stop responding">Stop</span>
            </section>
            <button id="native-stop" aria-label="Stop" hidden>Stop</button>
            <span id="marker" data-is-streaming="true"
                style="pointer-events:none" hidden>generating</span>
            <div role="button" aria-label="Stop sharing">Stop sharing</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(
            response_probe(&page, &[".answer"], false).streaming,
            "a visible actionable ARIA Stop button indicates active generation"
        );
        page.evaluate("document.getElementById('role-stop').hidden = true");
        assert!(
            !response_probe(&page, &[".answer"], false).streaming,
            "an inert-ancestor role button and unrelated Stop sharing cannot indicate streaming"
        );

        page.evaluate("document.getElementById('inert-parent').style.pointerEvents = 'auto'");
        assert!(
            response_probe(&page, &[".answer"], false).streaming,
            "an actionable role Stop nested in an enabled ancestor is recognized"
        );
        page.evaluate(
            "document.getElementById('inert-role-stop').setAttribute('aria-hidden','true')",
        );
        assert!(!response_probe(&page, &[".answer"], false).streaming);

        page.evaluate("document.getElementById('native-stop').hidden = false");
        assert!(
            response_probe(&page, &[".answer"], false).streaming,
            "native actionable Stop controls retain previous behavior"
        );
        page.evaluate("document.getElementById('native-stop').hidden = true");

        page.evaluate("document.getElementById('marker').hidden = false");
        assert!(
            response_probe(&page, &[".answer"], false).streaming,
            "passive nonclickable streaming markers remain valid"
        );
        page.evaluate("document.getElementById('marker').hidden = true");
        assert!(!response_probe(&page, &[".answer"], false).streaming);
    }

    #[tokio::test]
    async fn disabled_stop_and_hidden_copy_never_signal_progress_or_completion() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article><div class="answer">done</div><button id="copy" aria-label="Copy" hidden>Copy</button></article>
            <fieldset disabled><button id="stop" aria-label="Stop generating">Stop</button></fieldset>
            <div aria-disabled="true"><span data-is-streaming="true">stale indicator</span></div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let idle = response_probe(&page, &[".answer"], false);
        assert!(
            !idle.streaming,
            "disabled Stop controls must not indicate streaming"
        );
        assert!(
            !idle.post_answer_affordance,
            "a hidden Copy control cannot confirm completion"
        );
        page.evaluate("document.querySelector('#copy').hidden = false");
        let finished = response_probe(&page, &[".answer"], false);
        assert!(finished.post_answer_affordance);
        page.evaluate("document.querySelector('fieldset').disabled = false");
        let active = response_probe(&page, &[".answer"], false);
        assert!(active.streaming);
    }

    #[tokio::test]
    async fn copy_from_previous_turn_cannot_complete_latest_partial_response() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <section id="conversation">
              <article id="old"><div class="answer">completed earlier reply</div>
                <button id="old-copy" aria-label="Copy">Copy</button></article>
              <article id="current"><div><div class="answer">new partial reply</div></div>
                <button id="current-copy" aria-label="Copy" hidden>Copy</button></article>
            </section>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let before = response_probe(&page, &[".answer"], false);
        assert_eq!(before.text.as_deref(), Some("new partial reply"));
        assert!(
            !before.post_answer_affordance,
            "old article's visible Copy must not finish a new partial response"
        );
        page.evaluate("document.querySelector('#current-copy').hidden = false");
        let current = response_probe(&page, &[".answer"], false);
        assert!(
            current.post_answer_affordance,
            "same-article Copy is a scoped post-answer signal"
        );
        page.evaluate("document.querySelector('#current-copy').disabled = true");
        let disabled = response_probe(&page, &[".answer"], false);
        assert!(
            !disabled.post_answer_affordance,
            "disabled current Copy must not borrow an enabled old Copy"
        );
    }

    #[tokio::test]
    async fn message_list_cannot_borrow_previous_reply_copy_control() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div data-testid="message-list">
                <div class="answer">previous complete reply</div>
                <button aria-label="Copy">Copy old answer</button>
                <div class="answer">current partial reply</div>
            </div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let probe = response_probe(&page, &[".answer"], false);
        assert_eq!(probe.text.as_deref(), Some("current partial reply"));
        assert!(
            !probe.post_answer_affordance,
            "message-list is a conversation wrapper, not a reply turn"
        );
    }

    #[tokio::test]
    async fn conversation_article_with_two_reply_roots_cannot_claim_done() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><article>
            <div class="answer">previous complete reply</div>
            <button aria-label="Copy">Copy old answer</button>
            <div class="answer">current partial reply</div>
        </article></body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let probe = response_probe(&page, &[".answer"], false);
        assert_eq!(probe.count, 2);
        assert!(
            !probe.post_answer_affordance,
            "conversation-wide article must not borrow old Copy"
        );
    }

    #[tokio::test]
    async fn explicit_assistant_turn_owns_its_completion_control() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><div data-testid="message-list">
            <div data-testid="assistant-message-previous">
                <div class="answer">previous complete reply</div>
                <button aria-label="Copy">Copy old answer</button>
            </div>
            <div data-testid="assistant-message-current">
                <div class="answer">current partial reply</div>
                <button id="current-copy" aria-label="Copy" hidden>Copy</button>
            </div>
        </div></body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let partial = response_probe(&page, &[".answer"], false);
        assert!(
            !partial.post_answer_affordance,
            "the previous turn's Copy cannot finish the current turn"
        );
        page.evaluate("document.querySelector('#current-copy').hidden = false");
        let finished = response_probe(&page, &[".answer"], false);
        assert!(
            finished.post_answer_affordance,
            "the current explicit assistant turn may own its Copy control"
        );
    }

    #[tokio::test]
    async fn in_answer_copy_code_and_unrelated_retry_do_not_finish_reply() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article data-message-author-role="assistant">
              <div class="answer">still generating a code example</div>
              <button id="code-copy" aria-label="Copy code">Copy</button>
              <button id="copyright">Copyright notice</button>
              <button id="upload-retry">Retry upload</button>
              <button id="reply-copy" aria-label="Copy" hidden>Copy</button>
            </article>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let partial = response_probe(&page, &[".answer"], false);
        assert!(
            !partial.post_answer_affordance,
            "Copy code, copyright and upload retry are not reply completion"
        );
        page.evaluate("document.querySelector('#reply-copy').hidden = false");
        let done = response_probe(&page, &[".answer"], false);
        assert!(
            done.post_answer_affordance,
            "exact current-turn Copy remains supported"
        );
        page.evaluate("document.querySelector('#reply-copy').disabled = true");
        let disabled = response_probe(&page, &[".answer"], false);
        assert!(
            !disabled.post_answer_affordance,
            "disabled Copy cannot certify generation completion"
        );
    }

    #[tokio::test]
    async fn reply_level_testid_is_distinct_from_code_copy_metadata() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article><div class="answer">partial response</div>
              <button id="code" data-testid="copy-code-button">Copy code</button>
              <button id="reply" data-testid="copy-response-button" hidden></button>
            </article>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(!response_probe(&page, &[".answer"], false).post_answer_affordance);
        page.evaluate("document.querySelector('#reply').hidden = false");
        assert!(
            response_probe(&page, &[".answer"], false).post_answer_affordance,
            "a narrowly named response-level test id remains usable"
        );
        page.evaluate("document.querySelector('#reply').setAttribute('aria-label','Copy code')");
        assert!(
            !response_probe(&page, &[".answer"], false).post_answer_affordance,
            "contradictory Copy code aria label must fail closed even with response testid"
        );
    }

    #[tokio::test]
    async fn copy_buttons_in_semantic_code_blocks_do_not_finish_reply() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article data-message-author-role="assistant">
              <div class="answer">generating code output</div>
              <pre><button id="code-copy" aria-label="Copy">Copy</button>
                <code><span role="button" aria-label="Copy">Copy</span></code>
              </pre>
              <button id="code-action" data-testid="copy-code-button" aria-label="Copy">Copy</button>
              <button id="reply-action" aria-label="Copy" hidden>Copy</button>
            </article>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(
            !response_probe(&page, &[".answer"], false).post_answer_affordance,
            "code-descendant and code-copy testid controls cannot complete reply"
        );
        page.evaluate("document.querySelector('#reply-action').hidden = false");
        assert!(
            response_probe(&page, &[".answer"], false).post_answer_affordance,
            "exact reply-level Copy outside semantic code block still works"
        );
        page.evaluate("document.querySelector('#reply-action').disabled = true");
        assert!(
            !response_probe(&page, &[".answer"], false).post_answer_affordance,
            "disabled reply Copy must not borrow an adjacent code Copy"
        );
    }

    #[tokio::test]
    async fn missing_turn_root_fails_closed_for_post_answer_affordance() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><section>
            <div class="answer">incomplete response without known turn root</div>
            <button aria-label="Copy">Copy older message</button>
        </section></body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let probe = response_probe(&page, &[".answer"], false);
        assert!(
            !probe.post_answer_affordance,
            "a generic parent container cannot prove completion"
        );
    }

    #[tokio::test]
    async fn visible_empty_trailing_response_does_not_hide_last_populated_reply() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article><div class="answer">previous reply</div></article>
            <article><div class="answer" id="placeholder">  </div></article>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let previous = response_probe(&page, &[".answer"], false);
        assert_eq!(previous.text.as_deref(), Some("previous reply"));
        assert_eq!(
            previous.populated_count, 1,
            "blank placeholder must not count as a populated response root"
        );
        assert_eq!(
            previous.count, 2,
            "visible placeholders still count as nodes"
        );

        page.evaluate("document.querySelector('#placeholder').textContent = 'new reply'");
        let new_reply = response_probe(&page, &[".answer"], false);
        assert_eq!(new_reply.text.as_deref(), Some("new reply"));
        assert_eq!(new_reply.populated_count, 2);

        page.evaluate("document.querySelectorAll('.answer')[0].textContent = '  '");
        page.evaluate("document.querySelector('#placeholder').textContent = '  '");
        let blank = response_probe(&page, &[".answer"], false);
        assert_eq!(
            blank.text, None,
            "whitespace cannot masquerade as generated text"
        );
    }

    #[tokio::test]
    async fn populated_fallback_selector_cannot_certify_old_primary_text() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article><div class="answer">prior answer</div></article>
            <article><div class="fallback">another selector answer</div></article>
            <article><div class="answer" id="fresh" hidden>new current reply</div></article>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let probe = response_probe(&page, &[".answer", ".fallback"], false);
        assert_eq!(probe.text.as_deref(), Some("prior answer"));
        assert_eq!(probe.count, 2);
        assert_eq!(
            probe.populated_count, 1,
            "the lower-priority fallback may not reset the old reply tracker"
        );
        page.evaluate("document.querySelector('#fresh').hidden = false");
        let next = response_probe(&page, &[".answer", ".fallback"], false);
        assert_eq!(next.text.as_deref(), Some("new current reply"));
        assert_eq!(next.populated_count, 2);
    }

    #[tokio::test]
    async fn hidden_assistant_node_does_not_override_visible_response_or_count() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><article><div class="answer">visible answer</div><div class="answer" hidden>stale hidden answer</div></article></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let response = response_probe(&page, &[".answer"], false);
        assert_eq!(response.text.as_deref(), Some("visible answer"));
        assert_eq!(response.count, 1);
        page.evaluate("document.querySelector('.answer').hidden = true");
        let hidden = response_probe(&page, &[".answer"], false);
        assert_eq!(hidden.text, None);
        assert_eq!(hidden.count, 0);
    }
}

/// Parse the internal `text:TAG=NEEDLE` selector syntax. This is deliberately
/// not CSS: Obscura's selector engine must never receive Playwright-only pseudos.
fn text_selector_parts(selector: &str) -> Option<(&str, &str)> {
    let rest = selector.strip_prefix("text:")?;
    let (tag, needle) = rest.split_once('=')?;
    if tag.is_empty() || needle.is_empty() {
        return None;
    }
    Some((tag, needle))
}

#[cfg(test)]
fn text_selector_matches(page: &Page, selector: &str) -> bool {
    let Some((tag, needle)) = text_selector_parts(selector) else {
        return false;
    };
    let Ok(tag) = serde_json::to_string(tag) else {
        return false;
    };
    let Ok(needle) = serde_json::to_string(needle) else {
        return false;
    };
    page.evaluate(&format!(
        "Array.from(document.querySelectorAll({tag})).some(el => ((el.innerText || el.textContent || '').trim()).includes({needle}))"
    ))
    .as_bool() == Some(true)
}

fn click_text_selector(page: &Page, selector: &str) -> anyhow::Result<bool> {
    let Some((tag, needle)) = text_selector_parts(selector) else {
        return Ok(false);
    };
    let tag = serde_json::to_string(tag)?;
    let needle = serde_json::to_string(needle)?;
    // Text selector clicks are used for model pickers. An old, transparent
    // or pointer-inert clone is not an actionable picker, even if it has a
    // layout box and matching label text.
    let nontransparent = nontransparent_ancestors_expression("el");
    let pointer_enabled = pointer_enabled_ancestors_expression("el");
    let clicked = page.evaluate(&format!(
        "(() => {{ const el = Array.from(document.querySelectorAll({tag})).find(el => {{ try {{ return ((el.innerText || el.textContent || '').trim()).includes({needle}) && el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden' && {pointer_enabled} && {nontransparent} && !el.disabled && !el.matches(':disabled') && !el.readOnly && !el.closest('[hidden], [inert], [aria-hidden=\"true\"], [aria-disabled=\"true\"], [aria-readonly=\"true\"], fieldset[disabled]'); }} catch (_) {{ return false; }} }}); if (!el) return false; el.click(); return true; }})()"
    ));
    Ok(clicked.as_bool() == Some(true))
}

#[cfg(test)]
pub fn element_exists(page: &Page, selector: &str) -> bool {
    if text_selector_parts(selector).is_some() {
        text_selector_matches(page, selector)
    } else {
        page.query_selector(selector).is_some()
    }
}

/// A login input, checkbox or upload control is not a chat composer even
/// when a user-supplied selector happens to match it. Only native text/search
/// inputs and textareas, or elements effectively contenteditable, can accept
/// a chat prompt. Follow the closest explicit contenteditable value: a child can override an
/// ancestor's false value, while an unannotated SPA placeholder is never an
/// editor. Use DOM attributes rather than relying on engine-specific
/// isContentEditable support in the pinned embedded browser.
fn editable_composer_condition(element: &str) -> String {
    format!(
        "({element}.tagName === 'TEXTAREA' || ({element}.tagName === 'INPUT' && ({element}.type === 'text' || {element}.type === 'search')) || ({element}.tagName !== 'INPUT' && (() => {{ let node = {element}; while (node) {{ const value = node.getAttribute('contenteditable'); if (value !== null && value !== 'inherit') return value === '' || value === 'true' || value === 'plaintext-only'; node = node.parentElement; }} return false; }})()))"
    )
}

/// An editor may have a box and pointer events yet be invisible because an
/// ancestor is entirely transparent. Opacity does not inherit, so inspect
/// the whole parent chain. Translucent (nonzero) editors stay actionable.
fn nontransparent_ancestors_expression(element: &str) -> String {
    // Use a local name distinct from common callers' `node` argument.
    // `let node = node` is a JavaScript temporal-dead-zone self-reference,
    // which makes every visibility probe fail closed even for visible roots.
    format!(
        "(() => {{ for (let opacityAncestor = {element}; opacityAncestor; opacityAncestor = opacityAncestor.parentElement) {{ if (Number(window.getComputedStyle(opacityAncestor).opacity) === 0) return false; }} return true; }})()"
    )
}

/// A programmatic click bypasses CSS pointer-event hit-testing. Reject a
/// stale Send control under any CSS pointer-inert ancestor, even when the
/// button itself overrides the inherited style to pointer-events:auto.
/// Only the Meta AI and Gemini chat editors, and Gemini's Send button inside
/// its input-area container or reached by the browser hit test (#2276), have
/// reviewed exceptions.
/// Keep the JS loop-local distinct from callers' button/input names.
fn pointer_enabled_ancestors_expression(element: &str) -> String {
    let metaai_editor =
        crate::providers::metaai::page_script(include_str!("metaai_composer_pointer.js"))
            .replace("__ELEMENT__", element);
    let gemini_editor = include_str!("gemini_composer_pointer.js").replace("__ELEMENT__", element);
    format!(
        "(() => {{ for (let pointerAncestor = {element}; pointerAncestor; pointerAncestor = pointerAncestor.parentElement) {{ if (window.getComputedStyle(pointerAncestor).pointerEvents === 'none') return {metaai_editor} || {gemini_editor}; }} return true; }})()"
    )
}

/// Content-free report of which actionability checks each composer
/// candidate fails, for provider bring-up (#2083, #2084). Per selector index:
/// match count, then for at most three matches the tag name, a fixed role
/// class, the contenteditable class, box size in whole pixels and one boolean
/// per check used by [`visible_composer_exists`]. Never text, values,
/// attribute contents, URLs or class names.
pub fn composer_candidate_report(page: &Page, selectors: &[&str]) -> String {
    let Ok(selectors) = serde_json::to_string(selectors) else {
        return String::new();
    };
    let editable = editable_composer_condition("el");
    let nontransparent = nontransparent_ancestors_expression("el");
    let pointer_enabled = pointer_enabled_ancestors_expression("el");
    let script = format!(
        r#"(() => {{
            const out = [];
            const roles = ["textbox", "combobox", "searchbox"];
            const ce = el => {{
                const v = el.getAttribute("contenteditable");
                if (v === null) return "absent";
                return ["", "true", "false", "plaintext-only", "inherit"].includes(v) ? (v || "true") : "other";
            }};
            ({selectors}).forEach((selector, index) => {{
                let matches = [];
                try {{ matches = Array.from(document.querySelectorAll(selector)); }} catch (_) {{ out.push({{s: index, error: true}}); return; }}
                out.push({{s: index, n: Math.min(matches.length, 999)}});
                for (const el of matches.slice(0, 3)) {{
                    try {{
                        const rect = el.getBoundingClientRect();
                        const role = el.getAttribute("role");
                        out.push({{
                            s: index,
                            tag: String(el.tagName || "").toLowerCase().replace(/[^a-z0-9-]/g, "").slice(0, 32),
                            role: role === null ? "none" : (roles.includes(role) ? role : "other"),
                            ce: ce(el),
                            w: Math.round(rect.width), h: Math.round(rect.height),
                            editable: Boolean({editable}),
                            rects: el.getClientRects().length > 0,
                            visible: window.getComputedStyle(el).visibility !== "hidden",
                            pointer: Boolean({pointer_enabled}),
                            opaque: Boolean({nontransparent}),
                            hidden_ancestor: Boolean(el.closest('[hidden], [inert], [aria-hidden="true"], [aria-disabled="true"], [aria-readonly="true"]')),
                            disabled: Boolean(el.disabled || el.matches(":disabled") || el.closest("fieldset[disabled]")),
                            readonly: Boolean(el.readOnly || el.getAttribute("aria-readonly") === "true"),
                            shadow_children: Boolean(el.shadowRoot)
                        }});
                    }} catch (_) {{ out.push({{s: index, error: true}}); }}
                }}
            }});
            return JSON.stringify(out.slice(0, 24));
        }})()"#
    );
    page.evaluate(&script)
        .as_str()
        .map(str::to_owned)
        .unwrap_or_default()
}

/// Content-free facts about each visible Send control candidate, logged when
/// Send reads as disabled (#2276). Per selector index: match count, then for
/// at most three matches the tag name, box size in whole pixels and one
/// boolean per check of the disabled test, plus how many pointer-inert
/// ancestors there are, how many are Gemini's known layout wrapper, and
/// whether the browser hit test at the centre lands on the control. Never
/// text, values, attribute contents, URLs or class names.
pub fn send_control_report(page: &Page, selectors: &[&str]) -> String {
    let Ok(selectors) = serde_json::to_string(selectors) else {
        return String::new();
    };
    let pointer_enabled = pointer_enabled_ancestors_expression("el");
    let nontransparent = nontransparent_ancestors_expression("el");
    let script = format!(
        r#"(() => {{
            const out = [];
            ({selectors}).forEach((selector, index) => {{
                let matches = [];
                try {{ matches = Array.from(document.querySelectorAll(selector)); }} catch (_) {{ out.push({{s: index, error: true}}); return; }}
                out.push({{s: index, n: Math.min(matches.length, 999)}});
                for (const el of matches.slice(0, 3)) {{
                    try {{
                        const rect = el.getBoundingClientRect();
                        let inert = 0;
                        let wrapper = 0;
                        for (let node = el.parentElement; node; node = node.parentElement) {{
                            if (window.getComputedStyle(node).pointerEvents !== "none") continue;
                            inert++;
                            if (node.matches(".input-area-container")) wrapper++;
                        }}
                        let hit = false;
                        if (rect.width > 0 && rect.height > 0) {{
                            const target = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
                            hit = !!target && (target === el || el.contains(target));
                        }}
                        out.push({{
                            s: index,
                            tag: String(el.tagName || "").toLowerCase().replace(/[^a-z0-9-]/g, "").slice(0, 32),
                            w: Math.round(rect.width), h: Math.round(rect.height),
                            rects: el.getClientRects().length > 0,
                            visible: window.getComputedStyle(el).visibility !== "hidden",
                            disabled: Boolean(el.disabled || el.matches(":disabled")),
                            fieldset_disabled: Boolean(el.closest("fieldset[disabled]")),
                            aria_disabled: el.getAttribute("aria-disabled") === "true",
                            aria_disabled_ancestor: Boolean(el.parentElement && el.parentElement.closest('[aria-disabled="true"]')),
                            inert_ancestor: Boolean(el.closest("[inert]")),
                            aria_hidden_ancestor: Boolean(el.closest('[aria-hidden="true"]')),
                            self_pointer_auto: window.getComputedStyle(el).pointerEvents === "auto",
                            pointer_inert_ancestors: Math.min(inert, 99),
                            known_wrappers: Math.min(wrapper, 99),
                            pointer: Boolean({pointer_enabled}),
                            opaque: Boolean({nontransparent}),
                            hit
                        }});
                    }} catch (_) {{ out.push({{s: index, error: true}}); }}
                }}
            }});
            return JSON.stringify(out.slice(0, 24));
        }})()"#
    );
    page.evaluate(&script)
        .as_str()
        .map(str::to_owned)
        .unwrap_or_default()
}

/// A DOM match alone is not a usable chat composer. Login/status probes
/// must ignore hidden, disabled and read-only inputs left in SPA shells.
/// This reports UI readiness only, never proof of account authentication.
pub fn visible_composer_exists(page: &Page, selectors: &[&str]) -> bool {
    let Ok(selectors) = serde_json::to_string(selectors) else {
        return false;
    };
    let editable = editable_composer_condition("input");
    let nontransparent = nontransparent_ancestors_expression("input");
    let pointer_enabled = pointer_enabled_ancestors_expression("input");
    let script = format!(
        r#"(() => {{
            for (const selector of {selectors}) {{
                try {{
                    for (const input of document.querySelectorAll(selector)) {{
                        if ({editable} &&
                            input.getClientRects().length > 0 &&
                            window.getComputedStyle(input).visibility !== "hidden" &&
                            {pointer_enabled} &&
                            {nontransparent} &&
                            !input.closest('[hidden], [inert], [aria-hidden="true"], [aria-disabled="true"], [aria-readonly="true"]') &&
                            !input.disabled && !input.matches(':disabled') &&
                            !input.closest('fieldset[disabled]') && !input.readOnly &&
                            input.getAttribute("aria-disabled") !== "true" &&
                            input.getAttribute("aria-readonly") !== "true" &&
                            input.getAttribute("contenteditable") !== "false") return true;
                    }}
                }} catch (_) {{}}
            }}
            return false;
        }})()"#
    );
    page.evaluate(&script).as_bool() == Some(true)
}

/// Choose the first actionable input from a selector that may match
/// both a hidden sizing placeholder and the actual visible composer.
fn visible_input_query(selector_js: &str) -> String {
    let editable = editable_composer_condition("el");
    let nontransparent = nontransparent_ancestors_expression("el");
    let pointer_enabled = pointer_enabled_ancestors_expression("el");
    format!(
        "Array.from(document.querySelectorAll({selector_js})).find(el => {editable} && el.getClientRects().length > 0 && window.getComputedStyle(el).visibility !== 'hidden' && {pointer_enabled} && {nontransparent} && !el.closest('[hidden], [inert], [aria-hidden=\"true\"], [aria-disabled=\"true\"], [aria-readonly=\"true\"]') && !el.disabled && !el.matches(':disabled') && !el.closest('fieldset[disabled]') && !el.readOnly && el.getAttribute('aria-disabled') !== 'true' && el.getAttribute('aria-readonly') !== 'true' && el.getAttribute('contenteditable') !== 'false')"
    )
}

/// Fail closed when multiple search, thread, or dialog editors are actionable.
/// A single editor matching multiple configured selectors counts only once.
fn actionable_composer_count_expression(selectors: &[&str]) -> anyhow::Result<String> {
    let selectors = serde_json::to_string(selectors)?;
    let editable = editable_composer_condition("el");
    let nontransparent = nontransparent_ancestors_expression("el");
    let pointer_enabled = pointer_enabled_ancestors_expression("el");
    Ok(format!(
        r#"(() => {{
            const matches = new Set();
            for (const selector of {selectors}) {{
                try {{
                    for (const el of document.querySelectorAll(selector)) {{
                        if ({editable} &&
                            el.getClientRects().length > 0 &&
                            window.getComputedStyle(el).visibility !== 'hidden' &&
                            {pointer_enabled} &&
                            {nontransparent} &&
                            !el.closest('[hidden], [inert], [aria-hidden="true"], [aria-disabled="true"], [aria-readonly="true"]') &&
                            !el.disabled && !el.matches(':disabled') &&
                            !el.closest('fieldset[disabled]') &&
                            !el.readOnly && el.getAttribute('aria-disabled') !== 'true' &&
                            el.getAttribute('aria-readonly') !== 'true' &&
                            el.getAttribute('contenteditable') !== 'false') {{
                            matches.add(el);
                        }}
                    }}
                }} catch (_) {{}}
            }}
            return matches.size;
        }})()"#
    ))
}

fn require_unique_actionable_composer(page: &Page, selectors: &[&str]) -> anyhow::Result<()> {
    let expr = actionable_composer_count_expression(selectors)?;
    if page.evaluate(&expr).as_f64() == Some(1.0) {
        Ok(())
    } else {
        anyhow::bail!("provider actionable composer ambiguous or unavailable")
    }
}

#[cfg(test)]
mod pointer_inert_composer_ancestors_tests {
    use super::{actionable_composer_count_expression, human_type, visible_composer_exists};

    #[tokio::test]
    async fn quill_editor_receives_fenced_prompt_as_plain_line_blocks() {
        // A Quill-like editor whose paste handler converts Markdown fences,
        // as Gemini's does (#2083): the prompt must not go through paste.
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="q" class="ql-editor" contenteditable="true" role="textbox" style="white-space: pre-wrap"><p><br></p></div>
            <script>
              window.pastes = 0;
              document.getElementById('q').addEventListener('paste', e => { e.preventDefault(); window.pastes++; });
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let prompt = "Example:\n```rust\n    let x = \"<a>\";\n```\n\nDone \"quoted\" text.";
        let typed = super::human_type_with_provider(&mut page, &["#q"], prompt, None).await;
        let draft = page.evaluate(&format!(
            "(() => {{ const el = document.querySelector('#q'); return {}; }})()",
            super::composer_draft_expression("el")
        ));
        assert!(typed.is_ok(), "{typed:?} draft={draft}");
        assert_eq!(page.evaluate("window.pastes").as_f64(), Some(0.0));
        assert_eq!(
            page.evaluate("document.querySelector('#q').querySelectorAll('p').length")
                .as_f64(),
            Some(6.0)
        );
        assert_eq!(
            page.evaluate("document.querySelectorAll('#q p')[2].textContent")
                .as_str(),
            Some("    let x = \"<a>\";")
        );
    }

    #[tokio::test]
    async fn lexical_editor_receives_the_prompt_through_its_paste_handler() {
        // Gemini's Lexical composer (#2275): a paste handler that inserts
        // text/plain as one paragraph per line, as Lexical does.
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="x" data-test-id="prompt-input" data-lexical-editor="true" contenteditable="true" role="textbox" style="white-space: pre-wrap"><p><br></p></div>
            <script>
              window.pastes = 0;
              window.selectionChanges = 0;
              document.addEventListener('selectionchange', () => { window.selectionChanges++; });
              const x = document.getElementById('x');
              x.addEventListener('paste', e => {
                e.preventDefault();
                window.pastes++;
                const text = e.clipboardData.getData('text/plain');
                x.replaceChildren(...text.split('\n').map(line => {
                  const p = document.createElement('p');
                  if (line) p.textContent = line; else p.appendChild(document.createElement('br'));
                  return p;
                }));
              });
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let prompt = "first line\n\n    indented \"quoted\" line";
        let typed = super::human_type_with_provider(&mut page, &["#x"], prompt, None).await;
        assert!(typed.is_ok(), "{typed:?}");
        assert_eq!(page.evaluate("window.pastes").as_f64(), Some(1.0));
        assert!(
            page.evaluate("window.selectionChanges")
                .as_f64()
                .unwrap_or(0.0)
                >= 1.0
        );
        assert_eq!(
            page.evaluate("document.querySelectorAll('#x p').length")
                .as_f64(),
            Some(3.0)
        );
    }

    #[tokio::test]
    async fn lexical_editor_that_ignores_the_paste_is_rejected() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="x" data-lexical-editor="true" contenteditable="true" role="textbox"><p><br></p></div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let error = super::human_type_with_provider(&mut page, &["#x"], "one\ntwo", None)
            .await
            .unwrap_err();
        assert!(error
            .downcast_ref::<super::ProviderComposerInputRejectedError>()
            .is_some());
    }

    #[tokio::test]
    async fn quill_editor_that_discards_the_blocks_is_rejected() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="q" class="ql-editor" contenteditable="true" role="textbox"><p><br></p></div>
            <script>
              const q = document.getElementById('q');
              q.addEventListener('input', () => { q.innerHTML = '<p><br></p>'; });
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let error =
            super::human_type_with_provider(&mut page, &["#q"], "first line\nsecond line", None)
                .await
                .unwrap_err();
        assert!(!error.to_string().is_empty());
    }

    #[tokio::test]
    async fn gemini_editor_exception_is_limited_to_the_gemini_origin() {
        // The Gemini layout (a pointer-inert container whose composer
        // re-enables pointer events) stays rejected on any other origin.
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div style="pointer-events:none"><div style="pointer-events:auto">
                <div id="editor" contenteditable="true" role="textbox">x</div>
            </div></div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(!visible_composer_exists(&page, &["#editor"]));
    }

    #[tokio::test]
    async fn css_pointer_inert_ancestor_never_becomes_actionable_input() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <section id="stale-panel" style="pointer-events:none">
                <textarea id="ghost" style="pointer-events:auto"></textarea>
            </section>
            <form><textarea id="live"></textarea></form>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(
            !visible_composer_exists(&page, &["#ghost"]),
            "an explicitly pointer-enabled ghost still has a blocked ancestor"
        );
        assert!(visible_composer_exists(&page, &["#ghost", "#live"]));
        let count = actionable_composer_count_expression(&["#ghost", "textarea", "#live"]).unwrap();
        assert_eq!(
            page.evaluate(&count).as_f64(),
            Some(1.0),
            "a valid editor matched twice must count once; ghost excluded"
        );
        human_type(&page, &["#ghost", "#live"], "private fixture input")
            .await
            .unwrap();
        assert_eq!(
            page.evaluate("document.querySelector('#ghost').value")
                .as_str(),
            Some("")
        );
        assert_eq!(
            page.evaluate("document.querySelector('#live').value")
                .as_str(),
            Some("private fixture input")
        );

        page.evaluate("document.querySelector('#live').hidden = true");
        assert!(!visible_composer_exists(&page, &["#ghost", "#live"]));
        assert!(
            human_type(&page, &["#ghost"], "other private input")
                .await
                .is_err(),
            "stale ancestor cannot become eligible just because valid editor disappears"
        );
        assert_eq!(
            page.evaluate("document.querySelector('#ghost').value")
                .as_str(),
            Some("")
        );
        page.evaluate("document.querySelector('#stale-panel').style.pointerEvents = 'auto'");
        assert!(visible_composer_exists(&page, &["#ghost"]));
        assert_eq!(
            page.evaluate(&actionable_composer_count_expression(&["#ghost"]).unwrap())
                .as_f64(),
            Some(1.0)
        );
    }
}

/// The pinned Obscura engine may attach a synthetic `value` property to a
/// contenteditable node without mutating the visible DOM or its framework
/// model. Only native input/textarea controls may prove draft retention by
/// value. All other actionable contenteditables must prove *visible* text.
/// This expression is reused at typing, Send, and submission snapshot time.
fn composer_draft_expression(element: &str) -> String {
    let reader = include_str!("composer_text.js").trim();
    format!(
        "({element}.tagName === 'TEXTAREA' || {element}.tagName === 'INPUT' ? {element}.value : ({reader})({element}))"
    )
}

/// Preserve visible Meta AI text-node whitespace through paste verification.
/// Read-only: hidden text and separate block paragraphs cannot authorize a send.
pub(crate) fn metaai_composer_retains_prompt(
    page: &Page,
    selector: &str,
    prompt: &str,
) -> anyhow::Result<bool> {
    let el = visible_input_query(&serde_json::to_string(selector)?);
    let expected = serde_json::to_string(prompt)?;
    let reader = include_str!("metaai_composer_text.js");
    let retained = page.evaluate(&format!(
        "(() => {{ const editor = {el}; const value = ({reader})(editor); return value !== null && value === {expected}; }})()"
    ));
    Ok(retained.as_bool() == Some(true))
}

/// Re-read the actionable composer after framework renders, not just after
/// the initial typing event. Never log the prompt when the value changes.
pub(crate) fn composer_retains_prompt(
    page: &Page,
    selector: &str,
    prompt: &str,
) -> anyhow::Result<bool> {
    let selector_js = serde_json::to_string(selector)?;
    let el_js = visible_input_query(&selector_js);
    let prompt_js = serde_json::to_string(prompt)?;
    let draft = composer_draft_expression("el");
    Ok(page
        .evaluate(&format!(
            "(() => {{ const el = {el_js}; if (!el) return false; const value = {draft}; return value === {prompt_js}; }})()"
        ))
        .as_bool()
        == Some(true))
}

/// Content-free summary of why a composer draft differs from the prompt.
/// Reports lengths, the first differing UTF-16 index, a bounded list of
/// typographic substitutions as code points ONLY when both characters are in
/// a punctuation/space allowlist (e.g. `U+0022>U+201C`, an editor smart-quote
/// rule), and a count of all other differing positions. Never prompt or
/// draft text.
pub(crate) fn composer_mismatch_summary(
    page: &Page,
    selector: &str,
    prompt: &str,
) -> anyhow::Result<Option<String>> {
    let selector_js = serde_json::to_string(selector)?;
    let el_js = visible_input_query(&selector_js);
    let prompt_js = serde_json::to_string(prompt)?;
    let draft = composer_draft_expression("el");
    let value = page.evaluate(&format!(
        r#"(() => {{
            const el = {el_js};
            if (!el) return {{ missing: true }};
            const draft = String({draft});
            const prompt = {prompt_js};
            const typographic = /["'` «»‐-―‘-‟…′″‹›− 　 \t\n-]/;
            const hex = c => 'U+' + c.codePointAt(0).toString(16).toUpperCase().padStart(4, '0');
            let first = -1;
            const subs = {{}};
            let other = 0;
            const n = Math.min(draft.length, prompt.length);
            for (let i = 0; i < n; i++) {{
                if (draft[i] === prompt[i]) continue;
                if (first < 0) first = i;
                if (typographic.test(prompt[i]) && typographic.test(draft[i])) {{
                    const key = hex(prompt[i]) + '>' + hex(draft[i]);
                    subs[key] = (subs[key] || 0) + 1;
                }} else {{
                    other++;
                }}
            }}
            if (first < 0 && draft.length !== prompt.length) first = n;
            const lines = value => value.split('\n').length;
            const blankLines = value => (value.match(/\n\s*\n/g) || []).length;
            let blocks = 0;
            try {{ blocks = el.children.length; }} catch (_) {{}}
            const prefix = prompt.slice(0, Math.min(24, prompt.length));
            return {{
                promptLines: lines(prompt),
                draftLines: lines(draft),
                promptBlankLines: blankLines(prompt),
                draftBlankLines: blankLines(draft),
                editorBlocks: blocks,
                prefixRepeatAt: prefix ? draft.indexOf(prefix, 1) : -1,
                promptLen: prompt.length,
                draftLen: draft.length,
                firstDiff: first,
                substitutions: Object.entries(subs).slice(0, 8).map(([k, v]) => k + 'x' + v).join(','),
                otherDiffs: other,
            }};
        }})()"#
    ));
    if value.is_null() {
        return Ok(None);
    }
    let mut encoded = serde_json::to_string(&value)?;
    encoded.truncate(512);
    Ok(Some(encoded))
}

#[cfg(test)]
mod send_control_facts_tests {
    async fn page_with(html: &str) -> (obscura_core::Browser, obscura_core::Page) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        (browser, page)
    }

    #[tokio::test]
    async fn send_control_report_names_disabled_checks_without_content() {
        let (_browser, page) = page_with(
            r#"<html><body>
            <button id="dis" disabled aria-label="private-label" class="private-class">private-text</button>
            <div style="pointer-events:none" class="input-area-container">
                <button id="aria" aria-disabled="true" style="pointer-events:auto">private-text</button>
            </div>
        </body></html>"#,
        )
        .await;
        let report = super::send_control_report(&page, &["#dis", "#aria", "#none", "[bad"]);
        let rows: Vec<serde_json::Value> = serde_json::from_str(&report).unwrap();
        let element = |s: u64| {
            rows.iter()
                .find(|row| row["s"] == s && row.get("tag").is_some())
                .cloned()
                .unwrap()
        };
        assert_eq!(element(0)["tag"], "button");
        assert_eq!(element(0)["disabled"], true);
        assert_eq!(element(0)["aria_disabled"], false);
        assert_eq!(element(0)["pointer_inert_ancestors"], 0);
        assert_eq!(element(1)["disabled"], false);
        assert_eq!(element(1)["aria_disabled"], true);
        assert_eq!(element(1)["self_pointer_auto"], true);
        assert_eq!(element(1)["pointer_inert_ancestors"], 1);
        assert_eq!(element(1)["known_wrappers"], 1);
        assert!(rows.iter().any(|row| row["s"] == 2 && row["n"] == 0));
        assert!(rows
            .iter()
            .any(|row| row["s"] == 3 && (row["error"] == true || row["n"] == 0)));
        for private in ["private", "label", "class", "text"] {
            assert!(!report.contains(private), "{private}");
        }
    }

    fn gemini_send_exception() -> String {
        // The data: test page has an opaque origin; the origin gate is
        // covered by the live provider, the layout rules are tested here.
        include_str!("gemini_composer_pointer.js")
            .replace("__ELEMENT__", "document.querySelector('#send')")
            .replace("'https://gemini.google.com'", "location.origin")
    }

    #[tokio::test]
    async fn gemini_send_under_renamed_inert_wrapper_is_accepted_when_hit_test_reaches_it() {
        let (_browser, page) = page_with(
            r#"<html><body>
            <div class="renamed-wrapper" style="pointer-events:none">
                <button id="send" aria-label="Send message" style="pointer-events:auto;width:40px;height:40px">S</button>
            </div>
        </body></html>"#,
        )
        .await;
        assert_eq!(
            page.evaluate(&gemini_send_exception()).as_bool(),
            Some(true)
        );
    }

    #[tokio::test]
    async fn gemini_send_covered_by_an_overlay_is_rejected() {
        let (_browser, page) = page_with(
            r#"<html><body>
            <div class="renamed-wrapper" style="pointer-events:none">
                <button id="send" aria-label="Send message" style="pointer-events:auto;width:40px;height:40px">S</button>
            </div>
            <div style="position:fixed;left:0;top:0;width:100vw;height:100vh;z-index:10;background:#fff"></div>
        </body></html>"#,
        )
        .await;
        assert_eq!(
            page.evaluate(&gemini_send_exception()).as_bool(),
            Some(false)
        );
    }

    #[tokio::test]
    async fn gemini_exception_never_accepts_other_buttons_or_inert_send() {
        let (_browser, page) = page_with(
            r#"<html><body>
            <div style="pointer-events:none">
                <button id="send" aria-label="Upload" style="pointer-events:auto;width:40px;height:40px">S</button>
            </div>
        </body></html>"#,
        )
        .await;
        assert_eq!(
            page.evaluate(&gemini_send_exception()).as_bool(),
            Some(false)
        );
        let (_browser, page) = page_with(
            r#"<html><body>
            <div style="pointer-events:none">
                <button id="send" aria-label="Send message" style="width:40px;height:40px">S</button>
            </div>
        </body></html>"#,
        )
        .await;
        assert_eq!(
            page.evaluate(&gemini_send_exception()).as_bool(),
            Some(false)
        );
    }
}

#[cfg(test)]
mod visible_composer_tests {
    use super::{click_send_or_enter, visible_composer_exists};

    #[tokio::test]
    async fn composer_rejection_facts_describe_the_editor_without_text() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><div id=c class=ql-editor contenteditable=true role=textbox><p>secret-draft-text</p></div></body></html>")
            .await
            .unwrap();
        let facts = super::composer_rejection_facts(&page, "#c");
        let value: serde_json::Value = serde_json::from_str(&facts).unwrap();
        assert_eq!(value["found"], true, "{facts}");
        assert_eq!(value["tag"], "div");
        assert_eq!(value["qlEditor"], true);
        assert_eq!(value["role"], "textbox");
        assert_eq!(value["children"], 1);
        assert!(!facts.contains("secret"), "{facts}");
        let missing = super::composer_rejection_facts(&page, "#absent");
        assert!(missing.contains("\"found\":false"), "{missing}");
    }

    #[tokio::test]
    async fn composer_candidate_report_names_failing_checks_without_content() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="ok" contenteditable="true" role="textbox" aria-label="private-label">private-draft</div>
            <div id="ro" contenteditable="false" class="private-class">x</div>
            <textarea id="dis" disabled placeholder="private-placeholder"></textarea>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let report =
            super::composer_candidate_report(&page, &["#ok", "#ro", "#dis", "#none", "[bad"]);
        let rows: Vec<serde_json::Value> = serde_json::from_str(&report).unwrap();
        let element = |s: u64| {
            rows.iter()
                .find(|row| row["s"] == s && row.get("tag").is_some())
                .cloned()
                .unwrap()
        };
        assert_eq!(element(0)["role"], "textbox");
        assert_eq!(element(0)["ce"], "true");
        assert_eq!(element(0)["editable"], true);
        assert_eq!(element(1)["ce"], "false");
        assert_eq!(element(1)["editable"], false);
        assert_eq!(element(2)["tag"], "textarea");
        assert_eq!(element(2)["disabled"], true);
        assert!(rows.iter().any(|row| row["s"] == 3 && row["n"] == 0));
        // An invalid selector is reported as an error or as no matches.
        assert!(rows
            .iter()
            .any(|row| row["s"] == 4 && (row["error"] == true || row["n"] == 0)));
        for private in ["private", "label", "placeholder", "draft", "class"] {
            assert!(!report.contains(private), "{private}");
        }
    }

    #[tokio::test]
    async fn perplexity_ambiguous_visible_editors_fail_closed_and_overrides_deduplicate() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="thread" class="candidate"></textarea>
            <textarea id="search" class="candidate"></textarea>
            <textarea id="hidden" class="candidate" hidden></textarea>
            <textarea id="readonly" class="candidate" readonly></textarea>
            <input type="email" class="candidate">
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let inputs = &["textarea.candidate", "#thread", ".candidate"];
        assert!(super::require_unique_actionable_composer(&page, inputs).is_err());
        page.evaluate("document.querySelector('#search').setAttribute('hidden', '')");
        assert!(super::require_unique_actionable_composer(&page, inputs).is_ok());
        page.evaluate("document.querySelector('#thread').setAttribute('disabled', '')");
        assert!(super::require_unique_actionable_composer(&page, inputs).is_err());
        page.evaluate("document.querySelector('#thread').removeAttribute('disabled')");
        page.evaluate("document.querySelector('#search').removeAttribute('hidden')");
        assert!(super::require_unique_actionable_composer(&page, &["#thread"]).is_ok());
        assert!(super::require_unique_actionable_composer(&page, &["#search", "#thread"]).is_err());
    }

    #[tokio::test]
    async fn zero_opacity_composer_and_ancestor_clones_are_not_actionable() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><head><style>
            .transparent { opacity: 0; }
            .translucent { opacity: 0.5; }
            </style></head><body>
            <section id="ghost-root" class="transparent">
                <textarea id="ghost-text"></textarea>
                <div id="ghost-rich" contenteditable="true" role="textbox">Old ghost</div>
            </section>
            <textarea id="self-ghost" style="opacity:0"></textarea>
            <section class="translucent"><textarea id="active"></textarea></section>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(!visible_composer_exists(
            &page,
            &["#ghost-text", "#ghost-rich", "#self-ghost"]
        ));
        assert!(visible_composer_exists(&page, &["#active"]));
        assert!(
            super::require_unique_actionable_composer(
                &page,
                &["#ghost-text", "#ghost-rich", "#self-ghost", "#active"]
            )
            .is_ok(),
            "fully transparent editors may not count as actionable"
        );
        let error = super::human_type(&page, &["#ghost-text"], "sensitive prompt")
            .await
            .expect_err("a transparent editor must not accept synthetic typing");
        assert!(!error.to_string().contains("sensitive prompt"));
        assert_eq!(
            page.evaluate("document.querySelector('#ghost-text').value")
                .as_str(),
            Some("")
        );
        assert!(super::human_type(&page, &["#active"], "visible draft")
            .await
            .is_ok());
        assert_eq!(
            page.evaluate("document.querySelector('#active').value")
                .as_str(),
            Some("visible draft")
        );

        page.evaluate("document.querySelector('#ghost-root').className = 'translucent'");
        assert!(visible_composer_exists(&page, &["#ghost-text"]));
        assert!(visible_composer_exists(&page, &["#ghost-rich"]));
        assert!(
            super::require_unique_actionable_composer(&page, &["#ghost-text", "#active"]).is_err(),
            "two nontransparent editors must fail closed as ambiguous"
        );
    }

    #[tokio::test]
    async fn pointer_events_disabled_composers_are_not_ready_or_synthetic_type_targets() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <section id="locked-root" style="pointer-events:none">
                <textarea id="locked"></textarea>
                <div id="rich" contenteditable="true" role="textbox">Old draft</div>
            </section>
            <textarea id="active"></textarea>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(!visible_composer_exists(&page, &["#locked", "#rich"]));
        assert!(visible_composer_exists(&page, &["#locked", "#active"]));
        assert!(
            super::require_unique_actionable_composer(&page, &["#locked", "#rich", "#active"])
                .is_ok(),
            "a pointer-disabled clone must not count as a second actionable editor"
        );

        let error = super::human_type(&page, &["#locked"], "private draft")
            .await
            .expect_err("pointer-disabled editor must not be selected for typing");
        assert!(!error.to_string().contains("private draft"));
        assert_eq!(
            page.evaluate("document.querySelector('#locked').value")
                .as_str(),
            Some("")
        );
        assert!(super::human_type(&page, &["#active"], "allowed draft")
            .await
            .is_ok());
        assert_eq!(
            page.evaluate("document.querySelector('#active').value")
                .as_str(),
            Some("allowed draft")
        );

        page.evaluate("document.querySelector('#locked-root').style.pointerEvents = 'auto'");
        assert!(visible_composer_exists(&page, &["#locked"]));
        assert!(visible_composer_exists(&page, &["#rich"]));
        assert!(
            super::require_unique_actionable_composer(&page, &["#locked", "#active"]).is_err(),
            "two currently clickable composers must still fail closed as ambiguous"
        );
        page.evaluate("document.querySelector('#locked').disabled = true");
        assert!(
            super::require_unique_actionable_composer(&page, &["#locked", "#active"]).is_ok(),
            "only a genuinely actionable editor remains"
        );
    }

    #[tokio::test]
    async fn hidden_disabled_and_readonly_composers_are_not_reported_ready() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><textarea id="hidden" style="display:none"></textarea><textarea id="disabled" disabled></textarea><textarea id="readonly" readonly></textarea><fieldset disabled><textarea id="fieldset-disabled"></textarea></fieldset><div id="noneditable" contenteditable="false" role="textbox">stale</div><div id="aria-readonly" contenteditable="true" aria-readonly="true">stale</div><textarea id="visible"></textarea></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(!visible_composer_exists(
            &page,
            &[
                "#hidden",
                "#disabled",
                "#readonly",
                "#fieldset-disabled",
                "#noneditable",
                "#aria-readonly"
            ]
        ));
        assert!(visible_composer_exists(&page, &["#hidden", "#visible"]));
        page.evaluate("document.querySelector('#visible').hidden = true");
        assert!(!visible_composer_exists(&page, &["#visible"]));
    }
    #[tokio::test]
    async fn login_and_nontext_inputs_cannot_masquerade_as_chat_composer() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <input id="email" type="email" value="account@example.test">
            <input id="password" type="password" value="credential">
            <input id="checkbox" type="checkbox" value="untouched">
            <input id="search" type="search">
            <input id="text" type="text">
            <textarea id="textarea"></textarea>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(!visible_composer_exists(
            &page,
            &["#email", "#password", "#checkbox"]
        ));
        assert!(visible_composer_exists(
            &page,
            &["#search", "#text", "#textarea"]
        ));
        super::human_type(
            &page,
            &["#email, #password, #checkbox, #text"],
            "safe draft",
        )
        .await
        .unwrap();
        assert_eq!(
            page.evaluate("document.querySelector('#text').value")
                .as_str(),
            Some("safe draft")
        );
        assert_eq!(
            page.evaluate("document.querySelector('#password').value")
                .as_str(),
            Some("credential")
        );
        assert_eq!(
            page.evaluate("document.querySelector('#checkbox').value")
                .as_str(),
            Some("untouched")
        );
    }

    #[tokio::test]
    async fn noneditable_dom_placeholders_cannot_win_composer_selection() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="plain" role="textbox">Looks like an input</div>
            <div contenteditable="false"><div id="blocked" class="editor">Locked</div></div>
            <div aria-readonly="true"><div id="readonly-child" contenteditable="true">Read only</div></div>
            <div contenteditable="true"><div id="editable" class="editor">Can edit</div></div>
            <div contenteditable="false"><div id="override" contenteditable="true">Explicit opt-in</div></div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(!visible_composer_exists(
            &page,
            &["#plain", "#blocked", "#readonly-child"]
        ));
        assert!(visible_composer_exists(&page, &["#editable", "#override"]));

        // The actual typing and retention helpers share visible_input_query.
        // They must skip the first fake match instead of targeting its content.
        let query = super::visible_input_query(r#"'#blocked, #editable' "#.trim());
        let selected = page.evaluate(&format!(
            "(() => {{ const el = {query}; return el ? el.id : ''; }})()"
        ));
        assert_eq!(selected.as_str(), Some("editable"));
    }

    #[tokio::test]
    async fn inherited_aria_disabled_composer_cannot_dispatch_send_or_enter() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="wrapper" aria-disabled="true"><form>
              <textarea id="prompt">draft</textarea>
              <button id="send" type="button" onclick="window.sent=(window.sent||0)+1">Send</button>
            </form></div>
            <script>
              window.enters=0;
              document.querySelector('#prompt').addEventListener('keydown',()=>window.enters++);
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(!visible_composer_exists(&page, &["#prompt"]));
        assert!(
            click_send_or_enter(&mut page, &["#send"], "#prompt", 250)
                .await
                .is_err(),
            "an aria-disabled ancestor must refuse send even via Enter fallback"
        );
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.enters || 0").as_f64(), Some(0.0));

        page.evaluate("document.querySelector('#wrapper').removeAttribute('aria-disabled')");
        assert!(visible_composer_exists(&page, &["#prompt"]));
        assert!(click_send_or_enter(&mut page, &["#send"], "#prompt", 250)
            .await
            .unwrap());
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(1.0));
    }
}

#[cfg(test)]
mod response_probe_tests {
    use super::{decode_response_probe, ResponseProbe};

    #[test]
    fn challenge_probe_does_not_disable_provider_for_query_text() {
        let query = serde_json::json!({
            "url": "https://gemini.google.com/app?prompt=security%20challenge",
            "challenge": false
        });
        assert!(!decode_response_probe(query).challenge);
        let challenge = serde_json::json!({
            "url": "https://chatgpt.com/cdn-cgi/challenge-platform/h/g/",
            "challenge": false
        });
        assert!(decode_response_probe(challenge).challenge);
        let body = serde_json::json!({
            "url": "https://chatgpt.com/",
            "challenge": true
        });
        assert!(decode_response_probe(body).challenge);
    }

    #[test]
    fn decodes_response_probe_fields_and_handles_malformed_values() {
        assert_eq!(
            decode_response_probe(serde_json::json!({
                "text": "answer",
                "count": 4,
                "streaming": true,
                "postAnswerAffordance": true,
                "url": "https://provider.example/challenge",
                "challenge": true
            })),
            ResponseProbe {
                text: Some("answer".to_string()),
                count: 4,
                populated_count: 0,
                streaming: true,
                post_answer_affordance: true,
                code_nodes: 0,
                code_text_len: 0,
                image_count: 0,
                code_blindness: None,
                reply_controls: None,
                provider_refusals: 0,
                empty_replies: 0,
                stream_reply: None,
                stream_reply_done: false,
                stream_done: false,
                turn_completes: 0,
                url: "https://provider.example/challenge".to_owned(),
                challenge: true,
            }
        );
        assert_eq!(
            decode_response_probe(serde_json::json!({"text": "", "count": -1})),
            ResponseProbe::default()
        );
        // Obscura's JS bridge emits whole numeric DOM counts as floats.
        // Polling must agree with submission acknowledgement on those counts.
        assert_eq!(
            decode_response_probe(serde_json::json!({"count": 3.0})).count,
            3
        );
        assert_eq!(
            decode_response_probe(serde_json::json!({"populatedCount": 2.0})).populated_count,
            2
        );
        assert_eq!(
            decode_response_probe(serde_json::json!({"populatedCount": -1})).populated_count,
            0
        );
        assert_eq!(
            decode_response_probe(serde_json::json!({"count": 2.5})).count,
            0
        );
        assert_eq!(
            decode_response_probe(serde_json::json!({"count": "4"})).count,
            0
        );
        // Code-container counts are metadata only.
        assert_eq!(
            decode_response_probe(serde_json::json!({"codeNodes": 2.0})).code_nodes,
            2
        );
        assert_eq!(
            decode_response_probe(serde_json::json!({"codeTextLen": 24.0})).code_text_len,
            24
        );
        assert_eq!(decode_response_probe(serde_json::json!({})).code_nodes, 0);
    }
}

/// Advance browser tasks while preserving the configured wall-clock poll
/// interval. settle is a maximum budget and may return immediately when idle;
/// counting those fast returns as elapsed ticks would truncate responses.
pub async fn drive_page(page: &mut Page, duration: Duration) {
    drive_page_timed(
        page,
        duration,
        TimingStep::BrowserSettle,
        TimingStep::BrowserSleep,
    )
    .await;
}

pub(crate) async fn drive_page_timed(
    page: &mut Page,
    duration: Duration,
    settle: TimingStep,
    sleep: TimingStep,
) {
    let deadline = tokio::time::Instant::now() + duration;
    {
        let _timer = StepTimer::start(settle);
        page.settle(duration.as_millis().max(1).min(u64::MAX as u128) as u64)
            .await;
    }
    let _timer = StepTimer::start(sleep);
    tokio::time::sleep_until(deadline).await;
}

/// How long a provider page may take to show an actionable composer.
/// ChatGPT and Meta AI pages in the embedded engine began taking longer
/// than 15 s on 2026-12-29 while the editor was usable right after the
/// wait gave up (#2278); the first-output wait still bounds the attempt.
pub(crate) const COMPOSER_READY_TIMEOUT_MS: u64 = 45_000;

/// Wait for an actionable composer, not merely a stale hidden input node.
pub async fn wait_for_selector(
    page: &mut Page,
    selectors: &[&str],
    timeout_ms: u64,
) -> anyhow::Result<()> {
    let start = std::time::Instant::now();
    while start.elapsed().as_millis() < timeout_ms as u128 {
        let ready = {
            let _timer = StepTimer::start(TimingStep::ComposerProbe);
            visible_composer_exists(page, selectors)
        };
        if ready {
            return Ok(());
        }
        drive_page_timed(
            page,
            Duration::from_millis(150),
            TimingStep::ComposerSettle,
            TimingStep::ComposerSleep,
        )
        .await;
    }
    anyhow::bail!("timeout waiting for actionable provider composer")
}

/// Click the first actionable configured model-picker control. Resolve,
/// validate and click CSS selectors in one browser evaluation so a SPA
/// transition cannot invalidate a prior Rust-side actionability check.
/// Text selectors already use a single-evaluation click.
pub fn click_first(page: &Page, selectors: &[&str]) -> anyhow::Result<()> {
    for sel in selectors {
        if text_selector_parts(sel).is_some() {
            if click_text_selector(page, sel)? {
                return Ok(());
            }
        } else {
            let selector_js = serde_json::to_string(sel)?;
            let nontransparent = nontransparent_ancestors_expression("el");
            let pointer_enabled = pointer_enabled_ancestors_expression("el");
            let clicked = page.evaluate(&format!(
                r#"(() => {{
                    try {{
                        const el = document.querySelector({selector_js});
                        if (!el) return false;
                        const actionable = () =>
                            document.querySelector({selector_js}) === el &&
                            el.getClientRects().length > 0 &&
                            window.getComputedStyle(el).visibility !== 'hidden' &&
                            {pointer_enabled} &&
                            {nontransparent} &&
                            !el.closest('[hidden], [inert], [aria-hidden="true"], [aria-disabled="true"], [aria-readonly="true"], fieldset[disabled]') &&
                            !el.disabled && !el.matches(':disabled') &&
                            !el.readOnly &&
                            el.getAttribute('aria-disabled') !== 'true' &&
                            el.getAttribute('aria-readonly') !== 'true';
                        if (!actionable()) return false;
                        // Preserve native-click's scroll/focus preparation where
                        // the embedded DOM supports it. Either may synchronously
                        // rerender or disable the control, so recheck its identity
                        // and entire ancestor chain after each operation.
                        if (typeof el.scrollIntoView === 'function') {{
                            try {{ el.scrollIntoView({{ block: 'center', inline: 'nearest' }}); }}
                            catch (_) {{ /* optional scroll unsupported in embedded DOM */ }}
                        }}
                        if (!actionable()) return false;
                        if (typeof el.focus === 'function') el.focus();
                        if (!actionable()) return false;
                        el.click();
                        return true;
                    }} catch (_) {{ return false; }}
                }})()"#
            ));
            if clicked.as_bool() == Some(true) {
                return Ok(());
            }
        }
    }
    anyhow::bail!("none of selectors matched: {:?}", selectors)
}

#[cfg(test)]
mod picker_pointer_inert_ancestor_tests {
    use super::{click_first, click_text_selector};

    #[tokio::test]
    async fn css_pointer_inert_model_picker_clone_never_receives_a_click() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <section id="old-panel" style="pointer-events:none">
                <button id="ghost" style="pointer-events:auto"
                    onclick="window.ghostClicks=(window.ghostClicks||0)+1">Sonar</button>
            </section>
            <button id="real"
                onclick="window.realClicks=(window.realClicks||0)+1">Sonar</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(click_text_selector(&page, "text:button=Sonar").unwrap());
        assert_eq!(page.evaluate("window.ghostClicks || 0").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.realClicks || 0").as_f64(), Some(1.0));

        click_first(&page, &["#ghost", "#real"]).unwrap();
        assert_eq!(page.evaluate("window.ghostClicks || 0").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.realClicks || 0").as_f64(), Some(2.0));

        page.evaluate("document.querySelector('#real').hidden = true");
        assert!(!click_text_selector(&page, "text:button=Sonar").unwrap());
        assert!(click_first(&page, &["#ghost", "#real"]).is_err());
        assert_eq!(page.evaluate("window.ghostClicks || 0").as_f64(), Some(0.0));

        page.evaluate("document.querySelector('#old-panel').style.pointerEvents = 'auto'");
        assert!(click_text_selector(&page, "text:button=Sonar").unwrap());
        assert_eq!(page.evaluate("window.ghostClicks || 0").as_f64(), Some(1.0));
    }
    #[tokio::test]
    async fn text_picker_skips_readonly_clones_and_never_clicks_blocked_only() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <button id="self-readonly" aria-readonly="true"
                onclick="window.selfClicks=(window.selfClicks||0)+1">Model Next</button>
            <section aria-readonly="true">
                <button id="ancestor-readonly"
                    onclick="window.ancestorClicks=(window.ancestorClicks||0)+1">Model Next</button>
            </section>
            <button id="live" onclick="window.liveClicks=(window.liveClicks||0)+1">Model Next</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(click_text_selector(&page, "text:button=Model Next").unwrap());
        assert_eq!(page.evaluate("window.selfClicks || 0").as_f64(), Some(0.0));
        assert_eq!(
            page.evaluate("window.ancestorClicks || 0").as_f64(),
            Some(0.0)
        );
        assert_eq!(page.evaluate("window.liveClicks || 0").as_f64(), Some(1.0));

        page.evaluate("document.querySelector('#live').setAttribute('aria-readonly', 'true')");
        assert!(!click_text_selector(&page, "text:button=Model Next").unwrap());
        assert_eq!(page.evaluate("window.liveClicks || 0").as_f64(), Some(1.0));
    }

    #[tokio::test]
    async fn css_picker_rechecks_synchronous_focus_invalidation_and_rerender() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <section id="disabled-after-focus">
                <button id="poison" onfocus="this.parentElement.style.pointerEvents='none'"
                    onclick="window.poisonClicks=(window.poisonClicks||0)+1">Old</button>
            </section>
            <button id="replaced" onfocus="this.setAttribute('id','retired');var successor=document.createElement('button');successor.setAttribute('id','replaced');successor.textContent='New';this.parentElement.insertBefore(successor,this)"
                onclick="window.replacedClicks=(window.replacedClicks||0)+1">Old</button>
            <button id="valid" onclick="window.validClicks=(window.validClicks||0)+1">Valid</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        // A focus handler can disable the entire ancestor after the first
        // check but before click. No stale programmatic click is permitted.
        click_first(&page, &["#poison", "#valid"]).unwrap();
        assert_eq!(
            page.evaluate("window.poisonClicks || 0").as_f64(),
            Some(0.0)
        );
        assert_eq!(page.evaluate("window.validClicks || 0").as_f64(), Some(1.0));

        // Replacement during focus must not click either the detached node
        // or its newly inserted (not previously validated) same-ID successor.
        click_first(&page, &["#replaced", "#valid"]).unwrap();
        assert_eq!(
            page.evaluate("window.replacedClicks || 0").as_f64(),
            Some(0.0)
        );
        assert_eq!(page.evaluate("window.validClicks || 0").as_f64(), Some(2.0));
        assert_eq!(
            page.evaluate("document.querySelector('#retired') !== null")
                .as_bool(),
            Some(true)
        );
        assert_eq!(
            page.evaluate("document.querySelector('#replaced').textContent === 'New'")
                .as_bool(),
            Some(true)
        );

        page.evaluate("document.querySelector('#valid').hidden = true");
        assert!(click_first(&page, &["#poison", "#valid"]).is_err());
        assert_eq!(
            page.evaluate("window.poisonClicks || 0").as_f64(),
            Some(0.0)
        );
    }
}

/// Focus the first matching input and type into it. Obscura has no
/// type_str: clicking focuses the element, then the text is inserted into
/// document.activeElement, dispatching input/change events so
/// framework-controlled inputs observe the change.
///
/// Two Go concepts, in merged form: the dispatched InputEvent carries
/// Go's `inputType: 'insertText'` + `data` fields (free, and
/// framework-observable), and plain TEXTAREA or INPUT composers use the
/// native value setter branch instead of execCommand. Everything else
/// uses editor-scoped Range selection + execCommand insertText. That dispatch
/// does NOT establish valid visible draft retention by itself.
/// Paste the remaining queued ChatGPT chunks one per event-loop turn, each
/// at the caret the previous paste left. Returns `"pasted"` once the queue
/// is drained, or `"editor-unsupported"` if the editor stopped handling
/// pastes (the composer vanished or a paste was not consumed); exact draft
/// verification still decides afterwards.
async fn paste_queued_chunks(page: &mut Page, el_js: &str) -> serde_json::Value {
    let next = paste_next_chunk_js(el_js);
    loop {
        drive_page(page, CHATGPT_PASTE_CHUNK_SETTLE).await;
        let status = page.evaluate(&next);
        if status.as_str() != Some("pasted-more") {
            return status;
        }
    }
}

fn paste_next_chunk_js(el_js: &str) -> String {
    format!(
        r#"(() => {{
            const queue = globalThis.__chatGatewayPasteQueue;
            const done = () => {{ try {{ delete globalThis.__chatGatewayPasteQueue; }} catch (_) {{}} }};
            if (!Array.isArray(queue)) return 'pasted';
            const el = {el_js};
            if (!el) {{ done(); return 'editor-unsupported'; }}
            const part = queue.shift();
            if (part === undefined) {{ done(); return 'pasted'; }}
            const clipboard = {{
                types: ['text/plain'], files: [], items: [],
                getData(kind) {{ return kind === 'text/plain' || kind === 'Text' ? part : ''; }}
            }};
            const paste = new ClipboardEvent('paste', {{ bubbles: true, cancelable: true, composed: true }});
            Object.defineProperty(paste, 'clipboardData', {{ value: clipboard }});
            if (el.dispatchEvent(paste)) {{ done(); return 'editor-unsupported'; }}
            if (queue.length === 0) {{ done(); return 'pasted'; }}
            return 'pasted-more';
        }})()"#
    )
}

/// Gemini's Quill editor applies a consumed paste on a later event-loop
/// turn, sometimes after more than one chunk-settle interval (#2083: a short
/// prompt failed verification after 100 ms but was fully present after
/// 1.5 s). Drive the page until the draft matches, bounded; exact
/// verification in `finish_typing` still decides.
const PASTE_DRAFT_SETTLE_MAX: Duration = Duration::from_secs(2);

async fn settle_pasted_draft(page: &mut Page, selector: &str, text: &str) {
    let started = std::time::Instant::now();
    while started.elapsed() < PASTE_DRAFT_SETTLE_MAX {
        if composer_retains_prompt(page, selector, text).unwrap_or(false) {
            return;
        }
        drive_page(page, Duration::from_millis(100)).await;
    }
}

/// Event-loop time between consecutive paste chunks.
const CHATGPT_PASTE_CHUNK_SETTLE: Duration = Duration::from_millis(100);

pub async fn human_type(page: &Page, selectors: &[&str], text: &str) -> anyhow::Result<()> {
    human_type_shared_with_provider(page, selectors, text, None).await
}

pub(crate) async fn submit_metaai_focused(page: &mut Page, prompt: &str) -> anyhow::Result<()> {
    let expected = serde_json::to_string(prompt)?;
    let read = crate::providers::metaai::page_script(include_str!("metaai_user_turn.js"))
        .replace("__COMPOSER_TEXT__", include_str!("metaai_composer_text.js"))
        .replace("__PROMPT__", &expected);
    let dispatch_timer = StepTimer::start(TimingStep::SendDispatch);
    let before = page.evaluate(&read)["count"].as_f64().unwrap_or(0.0);
    let send = crate::providers::metaai::page_script(include_str!("metaai_keyboard_send.js"))
        .replace("__COMPOSER_TEXT__", include_str!("metaai_composer_text.js"))
        .replace("__PROMPT__", &expected);
    let status = page.evaluate(&send);
    if status.as_str() != Some("dispatched") {
        anyhow::bail!("Meta AI send unavailable, disabled, ambiguous or draft changed");
    }
    drop(dispatch_timer);
    let _ack_timer = StepTimer::start(TimingStep::SubmissionAck);
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    // #2300: one more chance each for an Enter that did not submit (the
    // exact prompt is still the only draft) and for a submitted prompt whose
    // user turn renders late (the draft cleared). Neither can send twice.
    let mut resent = false;
    let mut extended = false;
    loop {
        drive_page_timed(
            page,
            Duration::from_millis(100),
            TimingStep::AckSettle,
            TimingStep::AckSleep,
        )
        .await;
        let _probe_timer = StepTimer::start(TimingStep::AckProbe);
        require_page_provider_origin("metaai", page)?;
        let after = page.evaluate(&read);
        if after["valid"] == true
            && after["draft_empty"] == true
            && after["count"].as_f64().unwrap_or(0.0) > before
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            let no_new_turn =
                after["valid"] == true && after["count"].as_f64().unwrap_or(0.0) <= before;
            if !resent && no_new_turn && after["draft_intact"] == true {
                resent = true;
                tracing::warn!(
                    provider = "metaai",
                    "Enter did not submit within 5 s; sending once more"
                );
                if page.evaluate(&send).as_str() != Some("dispatched") {
                    return Err(anyhow::Error::new(ProviderSubmissionUnacknowledgedError));
                }
                deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                continue;
            }
            if !extended && no_new_turn && after["draft_empty"] == true {
                extended = true;
                tracing::warn!(
                    provider = "metaai",
                    "draft cleared but no user turn within the window; waiting 10 s more"
                );
                deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                continue;
            }
            return Err(anyhow::Error::new(ProviderSubmissionUnacknowledgedError));
        }
    }
}

pub(crate) async fn type_provider_prompt(
    page: &mut Page,
    selectors: &[&str],
    text: &str,
    provider: Option<&str>,
) -> anyhow::Result<()> {
    if provider == Some("metaai") {
        let paste_timer = StepTimer::start(TimingStep::PasteDispatch);
        let selector = selectors
            .iter()
            .copied()
            .find(|selector| visible_composer_exists(page, &[*selector]))
            .ok_or_else(|| anyhow::anyhow!("actionable provider composer unavailable"))?;
        let script = crate::providers::metaai::page_script(include_str!("metaai_paste.js"))
            .replace("__SELECTOR__", &serde_json::to_string(selector)?)
            .replace("__PROMPT__", &serde_json::to_string(text)?);
        if page.evaluate(&script).as_bool() != Some(true) {
            return Err(anyhow::Error::new(ProviderComposerInputRejectedError));
        }
        drop(paste_timer);
        let _retention_timer = StepTimer::start(TimingStep::InputRetention);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            drive_page_timed(
                page,
                Duration::from_millis(50),
                TimingStep::RetentionSettle,
                TimingStep::RetentionSleep,
            )
            .await;
            let retained = {
                let _timer = StepTimer::start(TimingStep::RetentionProbe);
                metaai_composer_retains_prompt(page, selector, text)?
            };
            if retained {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(anyhow::Error::new(ProviderComposerInputRejectedError));
            }
        }
    }
    human_type_with_provider(page, selectors, text, provider).await
}

/// Everything needed to finish one typing attempt after its insertion script.
struct TypingDispatch<'a> {
    selector: &'a str,
    el_js: String,
    script: String,
    preexisting_draft_chars: u64,
}

/// Typing with the page owned mutably: a long ChatGPT prompt is pasted one
/// chunk per event-loop turn (#1864).
pub(crate) async fn human_type_with_provider(
    page: &mut Page,
    selectors: &[&str],
    text: &str,
    expected_provider: Option<&str>,
) -> anyhow::Result<()> {
    let dispatch = prepare_typing(page, selectors, text, expected_provider).await?;
    let mut typed = page.evaluate(&dispatch.script);
    if typed.as_str() == Some("pasted-more") {
        typed = paste_queued_chunks(page, &dispatch.el_js).await;
    }
    if expected_provider == Some("gemini") && matches!(typed.as_str(), Some("pasted" | "blocks")) {
        settle_pasted_draft(page, dispatch.selector, text).await;
    }
    finish_typing(page, text, expected_provider, dispatch, typed).await
}

/// Typing into a shared page (login forms; short text). The page cannot be
/// driven here, so any queued chunks are pasted back-to-back as before.
pub(crate) async fn human_type_shared_with_provider(
    page: &Page,
    selectors: &[&str],
    text: &str,
    expected_provider: Option<&str>,
) -> anyhow::Result<()> {
    let dispatch = prepare_typing(page, selectors, text, expected_provider).await?;
    let mut typed = page.evaluate(&dispatch.script);
    while typed.as_str() == Some("pasted-more") {
        typed = page.evaluate(&paste_next_chunk_js(&dispatch.el_js));
    }
    finish_typing(page, text, expected_provider, dispatch, typed).await
}

async fn prepare_typing<'a>(
    page: &Page,
    selectors: &[&'a str],
    text: &str,
    expected_provider: Option<&str>,
) -> anyhow::Result<TypingDispatch<'a>> {
    let selector = selectors
        .iter()
        .copied()
        .find(|selector| visible_composer_exists(page, &[*selector]))
        .ok_or_else(|| anyhow::anyhow!("actionable provider composer disappeared before typing"))?;
    let selector_js = serde_json::to_string(selector)?;
    let el_js = visible_input_query(&selector_js);
    // An unsupported scoped contenteditable edit must fail closed. Setting
    // synthetic .value or raw textContent may look correct while bypassing
    // framework/ProseMirror state; do not dispatch input/change on that path.
    // The DOM Range is confined to the selected editor, not the entire page.
    // Preserve Obscura's native click for ordinary single inputs. When the
    // first matching node is hidden, avoid clicking that stale placeholder;
    // the JS input path below focuses the visible match instead.
    let preexisting_draft_chars = page
        .evaluate(&format!(
            "(() => {{ const el = {el_js}; if (!el) return 0; return String({}).length; }})()",
            composer_draft_expression("el")
        ))
        .as_f64()
        .unwrap_or(0.0) as u64;
    let first_is_actionable = page.evaluate(&format!(
        "(() => {{ const el = {el_js}; return !!el && el === document.querySelector({selector_js}); }})()"
    ));
    if first_is_actionable.as_bool() == Some(true) {
        click_first(page, &[selector])?;
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    let text_js = serde_json::to_string(text)?;
    let route_guard = provider_origin_guard_js(expected_provider)?;
    let composer_guard = if matches!(expected_provider, Some("perplexity" | "manus")) {
        let count = actionable_composer_count_expression(selectors)?;
        format!("if ({count} !== 1) return 'ambiguous-composer';")
    } else {
        String::new()
    };
    // The previously successful first-party ChatGPT form uses a controlled
    // ProseMirror paste handler. Its native paste acknowledgment is useful
    // only if the exact rendered draft survives the existing verification.
    // Never set a synthetic value or textContent for failed rich-text edits.
    let chatgpt_form_composer = js_string(crate::providers::chatgpt::dom::FORM_COMPOSER);
    let chatgpt_paste_js = format!(
        r#"if (el.matches({chatgpt_form_composer})) {{
            // A follow-up request can find a stale draft restored into the
            // editor. ProseMirror keeps its own selection and syncs it from
            // the DOM only on selectionchange, so the DOM range above alone
            // left the paste appended after the old draft (live #1829:
            // draft = 690 stale chars + the 663-char prompt). Ask the editor
            // itself to select everything (its Mod-a keymap, Mod as
            // ProseMirror resolves it) so the paste replaces the draft. Only
            // when the editor is non-empty; exact verification still decides.
            try {{
                if ((el.textContent || '').length > 0) {{
                    const mac = /Mac|iP(hone|[oa]d)/.test(navigator.platform || '');
                    document.dispatchEvent(new Event('selectionchange'));
                    el.dispatchEvent(new KeyboardEvent('keydown', {{
                        key: 'a', code: 'KeyA', keyCode: 65, which: 65,
                        metaKey: mac, ctrlKey: !mac, bubbles: true, cancelable: true,
                    }}));
                }}
            }} catch (_) {{}}
            // ChatGPT moves one long paste out of the editor (live: a 15 KB
            // OpenCode prompt was retained for ~120 ms, then the draft was
            // gone), so long text is pasted as consecutive bounded chunks.
            // Each later paste lands at the caret the previous one left.
            // Boundaries never split a surrogate pair or touch a newline,
            // and exact verification of the whole draft still decides.
            // A chunk ends after a space when one is near: a chunk that
            // ended inside a word starting with "/" opened ChatGPT's
            // command menu, which refused the next paste (live: a file path
            // cut after "/pr"). Coding prompts are full of such paths.
            const pasteChunks = (full, limit) => {{
                const out = [];
                let start = 0;
                while (full.length - start > limit) {{
                    let end = start + limit;
                    const unsafe = i => /[\n\r]/.test(full[i - 1]) || /[\n\r]/.test(full[i])
                        || (full.charCodeAt(i) & 0xFC00) === 0xDC00;
                    for (let cut = end; cut > start + limit / 2; cut--) {{
                        if (full[cut - 1] === ' ' && !unsafe(cut)) {{ end = cut; break; }}
                    }}
                    while (end > start + 1 && unsafe(end)) end--;
                    if (end <= start + 1) {{
                        end = start + limit;
                        while (end < full.length && unsafe(end)) end++;
                    }}
                    out.push(full.slice(start, end));
                    start = end;
                }}
                out.push(full.slice(start));
                return out.filter(part => part.length > 0);
            }};
            // Only the first chunk is pasted here. A browser never delivers
            // two pastes inside one task: ChatGPT's editor schedules React
            // work after a paste (e.g. rendering a link node), and a second
            // synchronous paste re-entered that render (live #1864: React
            // #327, then a 30 s hang). The rest is queued and pasted one per
            // event-loop turn by the caller.
            try {{
                const parts = pasteChunks({text}, {chunk});
                const first = parts.shift();
                const clipboard = {{
                    types: ['text/plain'], files: [], items: [],
                    getData(kind) {{ return kind === 'text/plain' || kind === 'Text' ? first : ''; }}
                }};
                const paste = new ClipboardEvent('paste', {{ bubbles: true, cancelable: true, composed: true }});
                Object.defineProperty(paste, 'clipboardData', {{ value: clipboard }});
                if (!el.dispatchEvent(paste)) {{
                    Object.defineProperty(globalThis, '__chatGatewayPasteQueue', {{ value: parts, configurable: true, writable: true, enumerable: false }});
                    return parts.length > 0 ? 'pasted-more' : 'pasted';
                }}
            }} catch (_) {{}}
        }}"#,
        text = text_js,
        chunk = CHATGPT_PASTE_CHUNK_CHARS,
    );
    // Gemini's composer is a Quill editor (#2083). Obscura implements no
    // execCommand editing, and a synthetic paste goes through Gemini's paste
    // conversion, which turns Markdown code fences into its own code blocks:
    // agent prompts (tool docs with ``` fences) then fail exact draft
    // verification. Write the prompt as one plain block per line instead;
    // Quill's mutation observer adopts the blocks into its model, exactly
    // as it does for native typing. The caller drives the page before exact
    // draft verification decides.
    //
    // Gemini replaced Quill with a Lexical editor (#2275): Lexical reverts
    // DOM edits it did not make, so line blocks cannot work there. Its paste
    // handler inserts text/plain as its own paragraphs (the path Meta AI's
    // Lexical composer already uses). Lexical syncs its selection from the
    // DOM on selectionchange, so announce the range selected above first.
    // Exact draft verification still decides.
    let gemini_paste_js = format!(
        r#"if (el.getAttribute('data-lexical-editor') === 'true') {{
            try {{
                document.dispatchEvent(new Event('selectionchange'));
                const whole = {text};
                const clipboard = {{
                    types: ['text/plain'], files: [], items: [],
                    getData(kind) {{ return kind === 'text/plain' || kind === 'Text' ? whole : ''; }}
                }};
                const paste = new ClipboardEvent('paste', {{ bubbles: true, cancelable: true, composed: true }});
                Object.defineProperty(paste, 'clipboardData', {{ value: clipboard }});
                if (!el.dispatchEvent(paste)) return 'pasted';
            }} catch (_) {{}}
            return 'editor-unsupported';
        }}
        if (el.matches('.ql-editor')) {{
            try {{
                const whole = {text};
                const doc = el.ownerDocument;
                const blocks = whole.split('\n').map(line => {{
                    const block = doc.createElement('p');
                    if (line) block.textContent = line; else block.appendChild(doc.createElement('br'));
                    return block;
                }});
                el.replaceChildren(...blocks);
                el.dispatchEvent(new InputEvent('input', {{ bubbles: true, inputType: 'insertText' }}));
                return 'blocks';
            }} catch (_) {{}}
            return 'editor-unsupported';
        }}"#,
        text = text_js,
    );
    // Do not route framework-specific paste events through other adapters.
    // Data-URL fixtures can exercise the helpers without a provider origin.
    let fixture = cfg!(test) && expected_provider.is_none();
    let chatgpt_paste = if expected_provider == Some("chatgpt") || fixture {
        chatgpt_paste_js
    } else {
        String::new()
    };
    let gemini_paste = if expected_provider == Some("gemini") || fixture {
        gemini_paste_js
    } else {
        String::new()
    };
    let js = format!(
        "(function() {{ {route_guard} {composer_guard} var el = {el_js}; if (!el) return false; el.focus(); if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {{ try {{ var prototype = el.tagName === 'INPUT' ? window.HTMLInputElement.prototype : window.HTMLTextAreaElement.prototype; var setter = Object.getOwnPropertyDescriptor(prototype, 'value').set; setter.call(el, {text}); }} catch (e) {{ el.value = {text}; }} el.dispatchEvent(new InputEvent('input', {{ bubbles: true, inputType: 'insertText', data: {text} }})); el.dispatchEvent(new Event('change', {{ bubbles: true }})); return true; }} var selection = window.getSelection(); if (!selection) return false; try {{ var range = document.createRange(); range.selectNodeContents(el); selection.removeAllRanges(); selection.addRange(range); }} catch (e) {{ return false; }} {chatgpt_paste} {gemini_paste} var ok = false; try {{ ok = document.execCommand('insertText', false, {text}); }} catch (e) {{}} if (!ok) return 'editor-unsupported'; el.dispatchEvent(new InputEvent('input', {{ bubbles: true, inputType: 'insertText', data: {text} }})); el.dispatchEvent(new Event('change', {{ bubbles: true }})); return 'exec'; }})()",
        text = text_js,
        el_js = el_js,
    );
    Ok(TypingDispatch {
        selector,
        el_js,
        script: js,
        preexisting_draft_chars,
    })
}

/// Content-free facts about the composer a rejected insertion targeted
/// (#2275): which branch rejected it, and the element's tag, editor class,
/// editability, role and child count. Never text.
fn composer_rejection_facts(page: &Page, selector: &str) -> String {
    let Ok(selector_js) = serde_json::to_string(selector) else {
        return "{}".to_owned();
    };
    let el_js = visible_input_query(&selector_js);
    let value = page.evaluate(&format!(
        r#"(() => {{
            try {{
                const el = {el_js};
                if (!el) return {{ found: false }};
                return {{
                    found: true,
                    tag: String(el.tagName || '').toLowerCase().slice(0, 32),
                    qlEditor: !!(el.matches && el.matches('.ql-editor')),
                    hasQlEditorChild: !!(el.querySelector && el.querySelector('.ql-editor')),
                    contentEditable: !!el.isContentEditable,
                    role: String(el.getAttribute && el.getAttribute('role') || '').slice(0, 16),
                    children: el.children ? el.children.length : -1,
                }};
            }} catch (_) {{ return {{ error: true }}; }}
        }})()"#
    ));
    let mut encoded = serde_json::to_string(&value).unwrap_or_default();
    encoded.truncate(256);
    encoded
}

fn log_composer_rejection(page: &Page, selector: &str, provider: Option<&str>, branch: &str) {
    let facts = composer_rejection_facts(page, selector);
    if let Some(known) = provider.and_then(crate::providers::Provider::from_name) {
        crate::browser::capture_dom_snapshot(page, known, "composer_rejected");
    }
    tracing::warn!(
        provider = provider.unwrap_or("unknown"),
        stage = "draft_verification",
        branch,
        facts = facts.as_str(),
        "composer rejected the prompt (content-free facts)"
    );
}

async fn finish_typing(
    page: &Page,
    text: &str,
    expected_provider: Option<&str>,
    dispatch: TypingDispatch<'_>,
    typed: serde_json::Value,
) -> anyhow::Result<()> {
    let TypingDispatch {
        selector,
        preexisting_draft_chars,
        ..
    } = dispatch;
    if typed.as_str() == Some("off-provider") {
        anyhow::bail!("provider left its chat origin before typing");
    }
    if typed.as_str() == Some("ambiguous-composer") {
        anyhow::bail!("provider actionable composer ambiguous or unavailable");
    }
    if typed.as_str() == Some("editor-unsupported") {
        log_composer_rejection(page, selector, expected_provider, "editor_unsupported");
        return Err(anyhow::Error::new(ProviderComposerInputRejectedError));
    }
    // Which insertion path ran, for content-free draft forensics only.
    let insert_path = match typed.as_str() {
        Some("pasted") => "paste",
        Some("blocks") => "line_blocks",
        Some("exec") => "exec_command",
        _ if typed.as_bool() == Some(true) => "value_setter",
        _ => anyhow::bail!("typing into the provider input failed"),
    };
    // Controlled editors may discard synthetic input on their next render.
    // A successful event dispatch alone is not evidence that the prompt stuck.
    tokio::time::sleep(Duration::from_millis(120)).await;
    if !composer_retains_prompt(page, selector, text)? {
        log_composer_rejection(page, selector, expected_provider, insert_path);
        if let Ok(Some(summary)) = composer_mismatch_summary(page, selector, text) {
            tracing::warn!(
                provider = expected_provider.unwrap_or("unknown"),
                stage = "draft_verification",
                insert_path,
                preexisting_draft_chars,
                mismatch = summary.as_str(),
                "composer draft differs from prompt (content-free summary)"
            );
        }
        return Err(anyhow::Error::new(ProviderComposerInputRejectedError));
    }
    Ok(())
}

#[cfg(test)]
mod scoped_contenteditable_selection_tests {
    #[tokio::test]
    async fn auto_keeps_provider_default_without_touching_the_picker() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><button aria-label="model">Llama</button></body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        // "auto" means routing already picked the provider by rank; the page
        // keeps its default model. A picker attempt would wait out the
        // trigger timeout and fail closed, so success proves the no-op.
        // No configured alias may be named "auto" for this to hold.
        let pairs = &[("button[aria-label='model']", "[role='option']")];
        for model in ["auto", "AUTO", " Auto "] {
            super::select_model(&mut page, pairs, model, &["llama".to_owned()])
                .await
                .unwrap();
        }
        // A pinned unknown model still fails closed instead of sending on an
        // arbitrary model.
        assert!(
            super::select_model(&mut page, &[], "does-not-exist", &["llama".to_owned()])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn scoped_selection_never_overwrites_unrelated_editor_or_page_text() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <h1 id="outside-heading">Original heading</h1>
            <div id="outside" contenteditable="true">Unrelated editor</div>
            <div id="target" contenteditable="true"><p>Old draft</p></div>
            <button id="send" type="button" onclick="window.sent=true">Send</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        page.evaluate("document.querySelector('#outside').focus()");
        let error = super::human_type(&page, &["#target"], "scoped draft")
            .await
            .unwrap_err();
        assert!(error
            .downcast_ref::<super::ProviderComposerInputRejectedError>()
            .is_some());
        // The pinned Obscura contenteditable implementation can expose a
        // synthetic retained value without updating visible nested markup.
        // That provider-input correctness gap is tracked separately in #988.
        // This atomic fixture verifies only that text selection never
        // overwrites unrelated page content or dispatches a Send click.
        assert_eq!(
            page.evaluate("document.querySelector('#outside').textContent")
                .as_str(),
            Some("Unrelated editor")
        );
        assert_eq!(
            page.evaluate("document.querySelector('#outside-heading').textContent")
                .as_str(),
            Some("Original heading")
        );
        assert_eq!(
            page.evaluate("window.sent === true").as_bool(),
            Some(false),
            "typing must not submit the prompt or click a send button"
        );
    }

    #[tokio::test]
    async fn unsupported_rich_editor_never_mutates_raw_dom_or_synthetic_value() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="target" contenteditable="true"><p>Original nested draft</p></div>
            <button id="send" type="button" onclick="window.sent=true">Send</button>
            <script>
                const editor = document.querySelector('#target');
                editor.value = 'original synthetic value';
                window.editorInputs = 0;
                window.editorChanges = 0;
                editor.addEventListener('input', () => window.editorInputs++);
                editor.addEventListener('change', () => window.editorChanges++);
                document.execCommand = function() { return false; };
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let error = super::human_type(&page, &["#target"], "secret multiline\n新 prompt")
            .await
            .unwrap_err();
        assert!(error
            .downcast_ref::<super::ProviderComposerInputRejectedError>()
            .is_some());
        assert!(!error.to_string().contains("secret"));
        assert_eq!(
            page.evaluate("document.querySelector('#target').innerHTML")
                .as_str(),
            Some("<p>Original nested draft</p>")
        );
        assert_eq!(
            page.evaluate("document.querySelector('#target').value")
                .as_str(),
            Some("original synthetic value")
        );
        assert_eq!(page.evaluate("window.editorInputs").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.editorChanges").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.sent === true").as_bool(), Some(false));
    }

    #[tokio::test]
    async fn native_textarea_still_accepts_exact_multiline_unicode() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="native"></textarea>
            <script>
                window.nativeInputs = 0;
                document.querySelector('#native').addEventListener(
                    'input', () => window.nativeInputs++);
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let prompt = "你好\n\nemoji ☃️";
        super::human_type(&page, &["#native"], prompt)
            .await
            .unwrap();
        assert_eq!(
            page.evaluate("document.querySelector('#native').value")
                .as_str(),
            Some(prompt)
        );
        assert_eq!(page.evaluate("window.nativeInputs").as_f64(), Some(1.0));
    }
}

/// Dispatch an Enter keypress sequence on the element matching
/// `selector`. Obscura exposes no keyboard API, so this is necessarily
/// an approximation of Go's rod pressEnter: synthetic KeyboardEvents,
/// not trusted keystrokes. Frameworks listening only to trusted input
/// may ignore it.
pub fn press_enter(page: &Page, selector: &str) -> anyhow::Result<()> {
    press_enter_with_provider(page, selector, None)
}

fn press_enter_with_provider(
    page: &Page,
    selector: &str,
    expected_provider: Option<&str>,
) -> anyhow::Result<()> {
    let sel_js = serde_json::to_string(selector)?;
    let el_js = visible_input_query(&sel_js);
    let route_guard = provider_origin_guard_js(expected_provider)?;
    let js = format!(
        "(function() {{ {route_guard} var el = {el_js}; if (!el) return false; el.focus(); ['keydown','keypress','keyup'].forEach(function(t) {{ el.dispatchEvent(new KeyboardEvent(t, {{key:'Enter', code:'Enter', keyCode:13, which:13, bubbles:true, cancelable:true}})); }}); return true; }})()"
    );
    let result = page.evaluate(&js);
    if result.as_str() == Some("off-provider") {
        anyhow::bail!("provider left its chat origin before Enter fallback");
    }
    if result.as_bool() != Some(true) {
        anyhow::bail!("press Enter failed: input element not found");
    }
    Ok(())
}

/// Click the send button if one matches within `timeout_ms`, else
/// dispatch Enter on the input (Go's send fallback). Returns true when
/// a button was clicked, false when Enter was used.
pub async fn click_send_or_enter(
    page: &mut Page,
    send_selectors: &[&str],
    input_selector: &str,
    timeout_ms: u64,
) -> anyhow::Result<bool> {
    click_send_or_enter_checked(page, send_selectors, input_selector, timeout_ms, None).await
}

/// For production sends, verify the draft inside the same page evaluation as
/// the click. A controlled editor may rerender during the send-button wait:
/// an earlier retention check is not safe evidence of the *current* draft.
async fn click_send_or_enter_checked(
    page: &mut Page,
    send_selectors: &[&str],
    input_selector: &str,
    timeout_ms: u64,
    expected_prompt: Option<&str>,
) -> anyhow::Result<bool> {
    click_send_or_enter_checked_with_policy(
        page,
        send_selectors,
        input_selector,
        timeout_ms,
        expected_prompt,
        true,
        None,
    )
    .await
}

/// Controlled ChatGPT/Grok/Qwen/Manus editors cannot rely on synthetic Enter:
/// a missing Send control must not trigger an untrusted keystroke sequence.
/// Keep the existing legacy fallback only for the other provider adapters.
async fn click_send_or_enter_checked_with_policy(
    page: &mut Page,
    send_selectors: &[&str],
    input_selector: &str,
    timeout_ms: u64,
    expected_prompt: Option<&str>,
    allow_untrusted_enter: bool,
    expected_provider: Option<&str>,
) -> anyhow::Result<bool> {
    click_send_or_enter_checked_with_unique_composer(
        page,
        send_selectors,
        input_selector,
        timeout_ms,
        expected_prompt,
        SendClickPolicy {
            allow_untrusted_enter,
            expected_provider,
            unique_input_selectors: None,
        },
    )
    .await
}

struct SendClickPolicy<'a> {
    allow_untrusted_enter: bool,
    expected_provider: Option<&'a str>,
    unique_input_selectors: Option<&'a [&'a str]>,
}

/// Multi-editor Send guard. The earlier composer check is not enough when
/// a controlled SPA renders a second visible editor while Send is pending.
/// The click check runs inside the same synchronous evaluation as the click.
async fn click_send_or_enter_checked_with_unique_composer(
    page: &mut Page,
    send_selectors: &[&str],
    input_selector: &str,
    timeout_ms: u64,
    expected_prompt: Option<&str>,
    policy: SendClickPolicy<'_>,
) -> anyhow::Result<bool> {
    let SendClickPolicy {
        allow_untrusted_enter,
        expected_provider,
        unique_input_selectors,
    } = policy;
    let start = std::time::Instant::now();
    let input_js = serde_json::to_string(input_selector)?;
    let input_expr = visible_input_query(&input_js);
    let expected_js = serde_json::to_string(&expected_prompt)?;
    let draft = composer_draft_expression("input");
    let route_guard = provider_origin_guard_js(expected_provider)?;
    let nontransparent_button = nontransparent_ancestors_expression("button");
    let pointer_enabled_button = pointer_enabled_ancestors_expression("button");
    let composer_guard = if let Some(inputs) = unique_input_selectors {
        let expr = actionable_composer_count_expression(inputs)?;
        format!("if ({expr} !== 1) return 'ambiguous-composer';")
    } else {
        String::new()
    };
    while start.elapsed().as_millis() < timeout_ms as u128 {
        for selector in send_selectors {
            let selector_js = serde_json::to_string(selector)?;
            let js = format!(
                "(() => {{ {route_guard} {composer_guard} const input = {input_expr}; if (!input) return 'missing'; const expected = {expected_js}; if (expected !== null && {draft} !== expected) return 'changed'; const inputForm = input.form || input.closest('form'); let root = input; for (let depth = 0; root && depth < 12; depth++, root = root.parentElement) {{ if (root.tagName === 'BODY' || root.tagName === 'HTML') break; const eligible = Array.from(root.querySelectorAll({selector_js})).filter(button => {{ const buttonForm = button.form || button.closest('form'); return (!buttonForm || buttonForm === inputForm) && button.getClientRects().length && window.getComputedStyle(button).visibility !== 'hidden' && {pointer_enabled_button} && {nontransparent_button} && !button.closest('[inert], [hidden], [aria-hidden=true], [aria-disabled=true]') && !button.disabled && !button.matches(':disabled') && !button.closest('fieldset[disabled]') && button.getAttribute('aria-disabled') !== 'true'; }}); if (eligible.length > 1) return 'ambiguous-send'; if (eligible.length === 1) {{ eligible[0].click(); return 'clicked'; }} if (root.tagName === 'FORM') break; }} const form = input.form || input.closest('form'); if (form && form.id) {{ const eligible = Array.from(document.querySelectorAll({selector_js})).filter(button => button.tagName === 'BUTTON' && (button.form === form || button.getAttribute('form') === form.id) && !form.contains(button) && button.getClientRects().length && window.getComputedStyle(button).visibility !== 'hidden' && {pointer_enabled_button} && {nontransparent_button} && !button.closest('[inert], [hidden], [aria-hidden=true], [aria-disabled=true]') && !button.disabled && !button.matches(':disabled') && !button.closest('fieldset[disabled]') && button.getAttribute('aria-disabled') !== 'true'); if (eligible.length > 1) return 'ambiguous-send'; if (eligible.length === 1) {{ eligible[0].click(); return 'clicked'; }} }} return 'waiting'; }})()"
            );
            match page.evaluate(&js).as_str() {
                Some("clicked") => return Ok(true),
                Some("off-provider") => {
                    anyhow::bail!("provider left its chat origin before Send click")
                }
                Some("ambiguous-composer") => {
                    anyhow::bail!("provider actionable composer ambiguous or unavailable")
                }
                Some("ambiguous-send") => {
                    anyhow::bail!("provider actionable Send control ambiguous or unavailable")
                }
                Some("changed" | "missing") if expected_prompt.is_some() => {
                    anyhow::bail!("provider draft changed or disappeared while waiting for send")
                }
                _ => {}
            }
        }
        drive_page(page, Duration::from_millis(150)).await;
    }
    // Recheck after the final asynchronous wait before any Enter fallback.
    if let Some(inputs) = unique_input_selectors {
        require_unique_actionable_composer(page, inputs)?;
    }
    // A disabled send control is an explicit refusal by the application.
    // Synthetic Enter is not trusted and must not bypass that state.
    let send_js = serde_json::to_string(send_selectors)?;
    let disabled = page.evaluate(&format!(
        "(() => {{ const input = {input_expr}; if (!input) return true; const selectors = {send_js}; const inputForm = input.form || input.closest('form'); let root = input; for (let depth = 0; root && depth < 12; depth++, root = root.parentElement) {{ if (root.tagName === 'BODY' || root.tagName === 'HTML') break; for (const selector of selectors) {{ for (const button of root.querySelectorAll(selector)) {{ const buttonForm = button.form || button.closest('form'); if (buttonForm && buttonForm !== inputForm) continue; if (button.getClientRects().length && window.getComputedStyle(button).visibility !== 'hidden' && !button.closest('[aria-hidden=true]') && (button.disabled || !!button.closest('[inert]') || button.matches(':disabled') || !!button.closest('fieldset[disabled]') || button.getAttribute('aria-disabled') === 'true' || !!button.closest('[aria-disabled=true]') || !{pointer_enabled_button})) return true; }} }} if (root.tagName === 'FORM') break; }} const form = input.form || input.closest('form'); if (form && form.id) {{ for (const selector of selectors) {{ for (const button of document.querySelectorAll(selector)) {{ if (button.tagName !== 'BUTTON' || (button.form !== form && button.getAttribute('form') !== form.id) || form.contains(button)) continue; if (button.getClientRects().length && window.getComputedStyle(button).visibility !== 'hidden' && !button.closest('[aria-hidden=true]') && (button.disabled || !!button.closest('[inert]') || button.matches(':disabled') || !!button.closest('fieldset[disabled]') || button.getAttribute('aria-disabled') === 'true' || !!button.closest('[aria-disabled=true]') || !{pointer_enabled_button})) return true; }} }} }} return false; }})()"
    ));
    if disabled.as_bool() == Some(true) {
        tracing::warn!(
            provider = expected_provider.unwrap_or("unknown"),
            send_controls = %send_control_report(page, send_selectors),
            composer = %composer_candidate_report(page, &[input_selector]),
            "provider send control reads disabled; content-free facts (#2276)"
        );
        return Err(anyhow::Error::new(ProviderSendControlDisabledError));
    }
    // The composer can also change while we wait for a send control that is
    // absent. Never dispatch synthetic Enter against a different draft.
    if let Some(expected) = expected_prompt {
        if !composer_retains_prompt(page, input_selector, expected)? {
            anyhow::bail!("provider draft changed or disappeared before Enter fallback");
        }
    }
    // Missing controls are not permission to synthesize keyboard input on
    // ChatGPT/Grok/Qwen/Manus: those editors must offer an actionable Send button.
    if !allow_untrusted_enter {
        anyhow::bail!(
            "provider Send control unavailable; synthetic Enter is not a supported submission path"
        );
    }
    // Enter dispatch remains a best-effort legacy fallback for other sites.
    press_enter_with_provider(page, input_selector, expected_provider)?;
    Ok(false)
}

#[cfg(test)]
mod manus_unique_composer_tests {
    use super::{send_prompt, EffectiveSelectorSet};

    fn selectors() -> EffectiveSelectorSet {
        EffectiveSelectorSet {
            picker: vec![],
            input: vec!["textarea".to_owned(), "#chat".to_owned()],
            send: vec!["#send".to_owned()],
            response: vec![],
            new_chat: vec![],
        }
    }

    #[tokio::test]
    async fn two_actionable_manus_editors_reject_before_any_private_input_or_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html data-chat-gateway-test-fixture><body>
            <form><textarea id="chat"></textarea>
                <button id="send" type="button" onclick="window.sent=true">Send</button>
            </form>
            <textarea id="search"></textarea>
            <textarea id="hidden" hidden></textarea>
            <textarea id="readonly" readonly></textarea>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let error = send_prompt("manus", &mut page, &selectors(), "private prompt")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ambiguous"));
        assert!(!error.to_string().contains("private prompt"));
        assert_eq!(
            page.evaluate("document.querySelector('#chat').value")
                .as_str(),
            Some("")
        );
        assert_eq!(
            page.evaluate("document.querySelector('#search').value")
                .as_str(),
            Some("")
        );
        assert_eq!(page.evaluate("window.sent === true").as_bool(), Some(false));
    }

    #[tokio::test]
    async fn framework_revealing_second_manus_editor_prevents_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html data-chat-gateway-test-fixture><body>
            <form><textarea id="chat"></textarea>
                <button id="send" type="button" onclick="window.sent=true">Send</button>
            </form>
            <textarea id="dialog" hidden></textarea>
            <script>
                document.querySelector('#chat').addEventListener('input', () => {
                    document.querySelector('#dialog').hidden = false;
                });
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let error = send_prompt("manus", &mut page, &selectors(), "private prompt")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ambiguous"));
        assert_eq!(
            page.evaluate("document.querySelector('#chat').value")
                .as_str(),
            Some("private prompt")
        );
        assert_eq!(
            page.evaluate("document.querySelector('#dialog').hidden")
                .as_bool(),
            Some(false)
        );
        assert_eq!(page.evaluate("window.sent === true").as_bool(), Some(false));
    }
}

#[cfg(test)]
mod draft_at_click_tests {
    use super::{click_send_or_enter_checked, click_send_or_enter_checked_with_policy};

    #[tokio::test]
    async fn form_less_panel_rejects_two_actionable_send_buttons_before_click() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <section id="panel">
                <textarea id="prompt">private draft</textarea>
                <button id="wrong" class="send" type="button"
                    onclick="window.wrong++">Another task</button>
                <button id="right" class="send" type="button"
                    onclick="window.sent++">Send</button>
                <button class="send" hidden type="button">Hidden</button>
                <button class="send" disabled type="button">Disabled</button>
            </section>
            <script>
                window.wrong = 0; window.sent = 0; window.enters = 0;
                document.querySelector('#prompt').addEventListener(
                    'keydown', () => { window.enters++; });
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let error = click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            100,
            Some("private draft"),
            true,
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Send control ambiguous"));
        assert!(!error.to_string().contains("private draft"));
        assert_eq!(page.evaluate("window.wrong").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.sent").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.enters").as_f64(), Some(0.0));

        // Only one visible enabled candidate remains; it is still legitimate
        // even though hidden and disabled clones match the same selector.
        page.evaluate("document.querySelector('#wrong').disabled = true");
        assert!(click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            100,
            Some("private draft"),
            false,
            None,
        )
        .await
        .unwrap());
        assert_eq!(page.evaluate("window.wrong").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.sent").as_f64(), Some(1.0));
    }

    #[tokio::test]
    async fn form_associated_external_send_controls_must_be_unambiguous() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <form id="target"><textarea id="prompt">draft</textarea></form>
            <form id="other"><textarea>unrelated</textarea></form>
            <button form="other" class="send" type="button"
                onclick="window.other++">Unrelated form</button>
            <button id="wrong" form="target" class="send" type="button"
                onclick="window.wrong++">Another task</button>
            <button id="right" form="target" class="send" type="button"
                onclick="window.sent++">Send</button>
            <script>
                window.other = 0; window.wrong = 0; window.sent = 0;
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let error = click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            100,
            Some("draft"),
            false,
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Send control ambiguous"));
        for key in ["other", "wrong", "sent"] {
            assert_eq!(
                page.evaluate(&format!("window.{key}")).as_f64(),
                Some(0.0),
                "ambiguous external Send must never click a candidate"
            );
        }

        page.evaluate("document.querySelector('#wrong').hidden = true");
        assert!(click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            100,
            Some("draft"),
            false,
            None,
        )
        .await
        .unwrap());
        assert_eq!(page.evaluate("window.other").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.wrong").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.sent").as_f64(), Some(1.0));
    }

    #[tokio::test]
    async fn perplexity_send_click_rejects_newly_ambiguous_editors_atomically() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <form><textarea id="thread" class="candidate">draft</textarea>
                <button id="send" type="button" onclick="window.sent=true">Send</button>
            </form>
            <textarea id="search" class="candidate"></textarea>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let result = super::click_send_or_enter_checked_with_unique_composer(
            &mut page,
            &["#send"],
            "#thread",
            100,
            Some("draft"),
            super::SendClickPolicy {
                allow_untrusted_enter: true,
                expected_provider: None,
                unique_input_selectors: Some(&["textarea.candidate", "#thread"]),
            },
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("ambiguous"));
        assert_eq!(page.evaluate("window.sent === true").as_bool(), Some(false));

        // The same editor matched by two configured selectors counts once.
        page.evaluate("document.querySelector('#search').setAttribute('hidden', '')");
        let clicked = super::click_send_or_enter_checked_with_unique_composer(
            &mut page,
            &["#send"],
            "#thread",
            100,
            Some("draft"),
            super::SendClickPolicy {
                allow_untrusted_enter: true,
                expected_provider: None,
                unique_input_selectors: Some(&["textarea.candidate", "#thread"]),
            },
        )
        .await
        .unwrap();
        assert!(clicked);
        assert_eq!(page.evaluate("window.sent === true").as_bool(), Some(true));
    }

    #[tokio::test]
    async fn css_pointer_inert_send_ancestors_block_click_and_legacy_enter() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        for html in [
            r#"<html><body><form id="target">
                <textarea id="prompt">draft</textarea>
                <section style="pointer-events:none">
                    <button id="send" type="button" style="pointer-events:auto"
                        onclick="window.sent++">Send</button>
                </section>
                <script>
                    window.sent = 0; window.enters = 0;
                    document.querySelector('#prompt').addEventListener(
                        'keydown', () => window.enters++);
                </script>
            </form></body></html>"#,
            r#"<html><body>
                <form id="target"><textarea id="prompt">draft</textarea></form>
                <section style="pointer-events:none">
                    <button form="target" id="send" type="button"
                        style="pointer-events:auto"
                        onclick="window.sent++">Send</button>
                </section>
                <script>
                    window.sent = 0; window.enters = 0;
                    document.querySelector('#prompt').addEventListener(
                        'keydown', () => window.enters++);
                </script>
            </body></html>"#,
        ] {
            let mut page = browser.new_page().await.unwrap();
            let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
            page.goto(&format!("data:text/html,{encoded}"))
                .await
                .unwrap();
            let error = click_send_or_enter_checked_with_policy(
                &mut page,
                &["#send"],
                "#prompt",
                80,
                Some("draft"),
                true,
                None,
            )
            .await
            .expect_err("CSS pointer-inert Send ancestor cannot authorize click or Enter");
            assert!(error.to_string().contains("send control is disabled"));
            assert!(!error.to_string().contains("draft"));
            assert_eq!(page.evaluate("window.sent").as_f64(), Some(0.0));
            assert_eq!(page.evaluate("window.enters").as_f64(), Some(0.0));
        }
    }

    #[tokio::test]
    async fn unrelated_css_inert_send_does_not_block_target_forms_actionable_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <form id="target"><textarea id="prompt">draft</textarea>
                <button class="send" type="button"
                    onclick="window.targetSent++">Send</button>
            </form>
            <form id="unrelated"></form>
            <section style="pointer-events:none">
                <button form="unrelated" class="send" type="button"
                    style="pointer-events:auto"
                    onclick="window.unrelatedSent++">Send</button>
            </section>
            <script>window.targetSent=0;window.unrelatedSent=0;</script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let clicked = click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            80,
            Some("draft"),
            true,
            None,
        )
        .await
        .unwrap();
        assert!(clicked);
        assert_eq!(page.evaluate("window.targetSent").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("window.unrelatedSent").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn inert_send_controls_never_authorize_legacy_enter() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        for html in [
            r#"<html><body><form>
                <textarea id="prompt">draft</textarea>
                <section inert><button id="send" type="button"
                    onclick="window.sent++">Send</button></section>
                <script>
                    window.sent = 0; window.enters = 0;
                    document.querySelector('#prompt').addEventListener(
                        'keydown', () => window.enters++);
                </script>
            </form></body></html>"#,
            r#"<html><body>
                <form id="target"><textarea id="prompt">draft</textarea></form>
                <section inert><button form="target" id="send" type="button"
                    onclick="window.sent++">Send</button></section>
                <script>
                    window.sent = 0; window.enters = 0;
                    document.querySelector('#prompt').addEventListener(
                        'keydown', () => window.enters++);
                </script>
            </body></html>"#,
        ] {
            let mut page = browser.new_page().await.unwrap();
            let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
            page.goto(&format!("data:text/html,{encoded}"))
                .await
                .unwrap();
            let error = click_send_or_enter_checked_with_policy(
                &mut page,
                &["#send"],
                "#prompt",
                80,
                Some("draft"),
                true,
                None,
            )
            .await
            .expect_err("inert Send must be treated as disabled");
            assert!(error.to_string().contains("send control is disabled"));
            assert!(!error.to_string().contains("draft"));
            assert_eq!(page.evaluate("window.sent").as_f64(), Some(0.0));
            assert_eq!(page.evaluate("window.enters").as_f64(), Some(0.0));
        }
    }

    #[tokio::test]
    async fn unrelated_or_hidden_inert_send_does_not_block_actionable_target() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <form id="target">
                <textarea id="prompt">draft</textarea>
                <button id="active" class="send" type="button"
                    onclick="window.sent++">Send</button>
                <button class="send" type="button" hidden inert>Hidden</button>
            </form>
            <form id="unrelated"></form>
            <section inert><button form="unrelated" class="send" type="button">
                Unrelated</button></section>
            <script>window.sent = 0;</script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            80,
            Some("draft"),
            true,
            None,
        )
        .await
        .unwrap());
        assert_eq!(page.evaluate("window.sent").as_f64(), Some(1.0));
    }

    #[tokio::test]
    async fn css_blocked_send_never_authorizes_legacy_enter_fallback() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        for html in [
            r#"<html><body><form>
                <textarea id="prompt">draft</textarea>
                <section style="pointer-events:none">
                    <button id="send" type="button" onclick="window.sent++">Send</button>
                </section>
                <script>
                    window.sent = 0; window.enters = 0;
                    document.querySelector('#prompt').addEventListener(
                        'keydown', () => window.enters++);
                </script>
            </form></body></html>"#,
            r#"<html><body>
                <form id="target"><textarea id="prompt">draft</textarea></form>
                <form id="unrelated"></form>
                <button form="unrelated" class="send" type="button"
                    onclick="window.unrelated++">Other form</button>
                <button id="send" class="send" form="target" type="button"
                    style="pointer-events:none" onclick="window.sent++">Send</button>
                <script>
                    window.sent = 0; window.unrelated = 0; window.enters = 0;
                    document.querySelector('#prompt').addEventListener(
                        'keydown', () => window.enters++);
                </script>
            </body></html>"#,
        ] {
            let mut page = browser.new_page().await.unwrap();
            let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
            page.goto(&format!("data:text/html,{encoded}"))
                .await
                .unwrap();
            let error = click_send_or_enter_checked_with_policy(
                &mut page,
                &["#send"],
                "#prompt",
                80,
                Some("draft"),
                true,
                None,
            )
            .await
            .expect_err("CSS-blocked Send cannot enable legacy synthetic Enter");
            assert!(
                error.to_string().contains("send control is disabled"),
                "the refusal must identify the blocked Send without leaking the draft: {error}"
            );
            assert!(!error.to_string().contains("draft"));
            assert_eq!(page.evaluate("window.sent").as_f64(), Some(0.0));
            assert_eq!(page.evaluate("window.enters").as_f64(), Some(0.0));
            assert_eq!(page.evaluate("window.unrelated || 0").as_f64(), Some(0.0));
        }
    }

    #[tokio::test]
    async fn unrelated_css_blocked_send_does_not_disable_missing_target_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <form id="target"><textarea id="prompt">draft</textarea></form>
            <form id="other"></form>
            <button class="send" form="other" type="button"
                style="pointer-events:none">Unrelated</button>
            <script>
                window.enters = 0;
                document.querySelector('#prompt').addEventListener(
                    'keydown', () => window.enters++);
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(!click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            80,
            Some("draft"),
            true,
            None,
        )
        .await
        .unwrap());
        assert!(page.evaluate("window.enters").as_f64().unwrap_or(0.0) > 0.0);
    }

    #[tokio::test]
    async fn transparent_send_clones_must_not_be_clicked_or_make_send_ambiguous() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><head><style>
            .transparent { opacity: 0; }
            .translucent { opacity: 0.5; }
        </style></head><body>
            <form>
                <textarea id="prompt">draft</textarea>
                <section id="ghost-root" class="transparent">
                    <button class="send" type="button" onclick="window.ghost++">Ghost</button>
                </section>
                <button class="send" type="button" style="opacity:0"
                    onclick="window.selfGhost++">Self ghost</button>
                <button id="active" class="send" type="button"
                    onclick="window.sent++">Send</button>
            </form>
            <script>window.ghost = 0; window.selfGhost = 0; window.sent = 0;</script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            100,
            Some("draft"),
            false,
            None,
        )
        .await
        .unwrap());
        assert_eq!(page.evaluate("window.sent").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("window.ghost").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.selfGhost").as_f64(), Some(0.0));

        page.evaluate("document.querySelector('#ghost-root').className = 'translucent'");
        let error = click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            100,
            Some("draft"),
            false,
            None,
        )
        .await
        .expect_err("two nontransparent Send controls must fail closed");
        assert!(error.to_string().contains("Send control ambiguous"));
        assert!(!error.to_string().contains("draft"));
        assert_eq!(page.evaluate("window.sent").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("window.ghost").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn transparent_external_form_send_is_not_selected_over_visible_target() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><head><style>
            .transparent { opacity: 0; }
        </style></head><body>
            <form id="target"><textarea id="prompt">draft</textarea></form>
            <form id="unrelated"></form>
            <section class="transparent">
                <button form="target" class="send" type="button"
                    onclick="window.ghost++">Ghost</button>
            </section>
            <button form="unrelated" class="send" type="button"
                onclick="window.unrelated++">Other</button>
            <button id="active" form="target" class="send" type="button"
                onclick="window.sent++">Send</button>
            <script>window.ghost = 0; window.unrelated = 0; window.sent = 0;</script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            100,
            Some("draft"),
            false,
            None,
        )
        .await
        .unwrap());
        assert_eq!(page.evaluate("window.sent").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("window.ghost").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.unrelated").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn pointer_events_blocked_send_is_not_clicked_or_bypassed() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form>
            <textarea id="prompt">draft</textarea>
            <button id="send" type="button" style="pointer-events:none"
                onclick="window.sent=true">Send</button>
        </form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let result = click_send_or_enter_checked_with_policy(
            &mut page,
            &["#send"],
            "#prompt",
            100,
            Some("draft"),
            false,
            None,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(page.evaluate("window.sent === true").as_bool(), Some(false));
    }

    #[tokio::test]
    async fn foreign_redirect_cannot_click_matching_send_button() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form>
            <textarea id="prompt">draft</textarea>
            <button id="send" type="button" onclick="window.sent=(window.sent||0)+1">Send</button>
        </form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let error = click_send_or_enter_checked_with_policy(
            &mut page,
            &["#send"],
            "#prompt",
            100,
            Some("draft"),
            false,
            Some("chatgpt"),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("chat origin"));
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(0.0));
        // The same fixture with no provider route binding can still use the
        // ordinary click path; refusal above is about the foreign origin.
        assert!(click_send_or_enter_checked_with_policy(
            &mut page,
            &["#send"],
            "#prompt",
            100,
            Some("draft"),
            true,
            None,
        )
        .await
        .unwrap());
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(1.0));
    }

    #[tokio::test]
    async fn missing_send_control_never_dispatches_untrusted_enter_for_guarded_providers() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form>
            <textarea id="prompt">expected draft</textarea>
            <script>
                window.enters = 0;
                document.querySelector('#prompt').addEventListener('keydown', () => window.enters++);
            </script>
        </form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let error = click_send_or_enter_checked_with_policy(
            &mut page,
            &["#missing-send"],
            "#prompt",
            100,
            Some("expected draft"),
            false,
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("synthetic Enter"));
        assert_eq!(page.evaluate("window.enters || 0").as_f64(), Some(0.0));
        assert_eq!(
            page.evaluate("document.querySelector('#prompt').value")
                .as_str(),
            Some("expected draft")
        );
        // The same harmless fixture still exercises the legacy path when
        // explicitly opted in for providers without strict acknowledgement.
        assert!(!click_send_or_enter_checked_with_policy(
            &mut page,
            &["#missing-send"],
            "#prompt",
            100,
            Some("expected draft"),
            true,
            None,
        )
        .await
        .unwrap());
        assert!(page.evaluate("window.enters || 0").as_f64().unwrap_or(0.0) > 0.0);
    }

    #[tokio::test]
    async fn changed_draft_must_not_click_enabled_button_or_dispatch_enter() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form>
            <textarea id="prompt">changed by framework</textarea>
            <button id="send" type="button" onclick="window.sent=(window.sent||0)+1">Send</button>
            <script>
                window.enters = 0;
                document.querySelector('#prompt').addEventListener('keydown', () => window.enters++);
            </script>
        </form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let error = click_send_or_enter_checked(
            &mut page,
            &["#send"],
            "#prompt",
            200,
            Some("original draft"),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("provider draft changed"));
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.enters || 0").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn external_form_associated_send_button_is_used_without_cross_composer_click() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <form id="unrelated"><textarea>other draft</textarea></form>
            <button form="unrelated" class="send" type="button"
                onclick="window.other=(window.other||0)+1">Wrong composer</button>
            <form id="target"><textarea id="prompt">current draft</textarea></form>
            <button form="target" class="send" type="button"
                onclick="window.sent=(window.sent||0)+1">Send</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(click_send_or_enter_checked(
            &mut page,
            &["button.send"],
            "#prompt",
            300,
            Some("current draft"),
        )
        .await
        .unwrap());
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("window.other || 0").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn shared_panel_cannot_click_a_different_forms_send_button() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="panel">
                <textarea id="prompt">current draft</textarea>
                <form id="other"><button class="send" type="button"
                    onclick="window.other++">Wrong form</button></form>
                <button class="send" type="button"
                    onclick="window.sent++">Current composer</button>
            </div>
            <script>window.other=0; window.sent=0;</script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(click_send_or_enter_checked(
            &mut page,
            &["button.send"],
            "#prompt",
            250,
            Some("current draft"),
        )
        .await
        .unwrap());
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("window.other || 0").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn unrelated_disabled_form_does_not_masquerade_as_our_disabled_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="panel">
                <textarea id="prompt">current draft</textarea>
                <form id="other"><button class="send" type="button" disabled
                    onclick="window.other++">Wrong form</button></form>
            </div>
            <script>window.other=0;</script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let error = click_send_or_enter_checked_with_policy(
            &mut page,
            &["button.send"],
            "#prompt",
            100,
            Some("current draft"),
            false,
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("synthetic Enter"));
        assert_eq!(page.evaluate("window.other || 0").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn disabled_external_form_send_must_not_trigger_enter_fallback() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <form id="target"><textarea id="prompt">current draft</textarea></form>
            <button form="target" id="send" type="button" disabled
                onclick="window.sent=(window.sent||0)+1">Send</button>
            <script>
                window.enters=0;
                document.querySelector('#prompt').addEventListener('keydown',
                    () => { window.enters++; });
            </script>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let error = click_send_or_enter_checked(
            &mut page,
            &["#send"],
            "#prompt",
            200,
            Some("current draft"),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("disabled"));
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.enters || 0").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn unchanged_draft_can_click_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form>
            <textarea id="prompt">original draft</textarea>
            <button id="send" type="button" onclick="window.sent=(window.sent||0)+1">Send</button>
        </form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(click_send_or_enter_checked(
            &mut page,
            &["#send"],
            "#prompt",
            200,
            Some("original draft")
        )
        .await
        .unwrap());
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(1.0));
    }
}

fn matching_model_labels(labels: Vec<String>, keywords: &str) -> anyhow::Result<Vec<String>> {
    let matcher = regex::RegexBuilder::new(keywords)
        .case_insensitive(true)
        .build()?;
    Ok(normalize_model_labels(labels)
        .into_iter()
        .filter(|label| matcher.is_match(label))
        .collect())
}

/// Classify actual authentication redirects, not incidental keywords in
/// article paths, query strings, or conversation IDs. A login URL is evidence
/// of expired auth; an absent composer alone is not.
pub fn is_login_url(url: &str) -> bool {
    let Ok(uri) = url.parse::<axum::http::Uri>() else {
        return false;
    };
    // An unverified foreign HTTP page or malformed authority must never
    // become proof that the requested provider's authenticated session expired.
    if !safe_provider_https_authority(&uri) {
        return false;
    }
    let host = uri
        .host()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    // Only enumerated identity destinations are trusted; arbitrary Auth0
    // tenants cannot prove that this provider's session has expired.
    // Source-verify any tenant-specific SSO hosts under issue #1090.
    if matches!(
        host.as_str(),
        "accounts.google.com"
            | "accounts.x.com"
            | "login.microsoftonline.com"
            | "account.proton.me"
    ) {
        return true;
    }
    // Root /login on a foreign origin is an unexpected navigation, not
    // provider-auth proof. The caller's strict origin gate reports that
    // category without embedding URL, account identity or prompt material.
    if provider_origin_for_url(url).is_none() {
        return false;
    }
    // Authenticate only explicit root-level routes. A chat conversation ID
    // such as /c/login, /chat/auth, or /app/oauth is not a login redirect.
    // Nested provider-specific auth routes need observed first-party evidence.
    let root_path = uri.path().strip_prefix('/').unwrap_or_default();
    let root_segment = root_path.split('/').next().unwrap_or_default();
    // Lumo sends a visitor without a session to its guest chat, not to a
    // login route.
    if host == "lumo.proton.me" && root_segment.eq_ignore_ascii_case("guest") {
        return true;
    }
    matches!(
        root_segment.to_ascii_lowercase().as_str(),
        "login" | "signin" | "sign-in" | "auth" | "oauth" | "oauth2" | "authorize" | "sso"
    )
}

/// An explicit login route on a *different* recognized provider cannot
/// prove that the requested provider's session expired. Let the strict
/// provider-origin fence report unexpected navigation instead. The
/// allowlisted cross-provider SSO hosts remain separately tracked by #1090.
pub(crate) fn login_url_matches_provider(provider: &str, url: &str) -> bool {
    is_login_url(url) && provider_origin_for_url(url).is_none_or(|actual| actual == provider)
}

pub fn is_login_page(page: &Page) -> bool {
    is_login_url(&page.url())
}

#[cfg(test)]
mod login_url_classification_tests {
    use super::{is_login_url, login_url_matches_provider};

    #[test]
    fn recognizes_explicit_provider_and_sso_redirects() {
        for url in [
            "https://accounts.google.com/v3/signin/challenge",
            "https://accounts.x.com/",
            "https://chatgpt.com/auth/login",
            "https://claude.ai/login?next=%2Fnew",
            "https://login.microsoftonline.com/tenant/oauth2/authorize",
            "https://www.perplexity.ai/signin",
            "https://manus.im/auth/login",
            "https://grok.com/oauth2/authorize",
        ] {
            assert!(is_login_url(url), "missed authentication redirect: {url}");
        }
    }

    #[test]
    fn every_known_provider_root_login_is_authenticated_only_on_its_own_origin() {
        for (provider, url) in [
            ("qwen", "https://chat.qwen.ai/login"),
            ("metaai", "https://www.meta.ai/login"),
            ("claude", "https://claude.ai/signin"),
            ("chatgpt", "https://chatgpt.com/auth/login"),
            ("gemini", "https://gemini.google.com/login"),
            ("grok", "https://grok.com/oauth2/authorize"),
            ("mistral", "https://chat.mistral.ai/login"),
            ("perplexity", "https://www.perplexity.ai/signin"),
            ("manus", "https://manus.im/auth/login"),
            ("lumo", "https://lumo.proton.me/guest"),
        ] {
            assert_eq!(
                super::provider_origin_for_url(url),
                Some(provider),
                "login route must remain first-party: {provider}"
            );
            assert!(
                is_login_url(url),
                "known provider login not recognized: {url}"
            );
        }
    }

    #[test]
    fn lumo_guest_chat_and_proton_account_mean_signed_out_only_there() {
        assert!(is_login_url("https://lumo.proton.me/guest"));
        assert!(is_login_url("https://account.proton.me/lumo"));
        assert!(login_url_matches_provider(
            "lumo",
            "https://lumo.proton.me/guest"
        ));
        assert!(!login_url_matches_provider(
            "qwen",
            "https://lumo.proton.me/guest"
        ));
        // A signed-in Lumo slot or conversation is not a login redirect.
        assert!(!is_login_url("https://lumo.proton.me/u/1/"));
        assert!(!is_login_url("https://lumo.proton.me/u/1/c/guest"));
        // Another provider's /guest path is not a login route.
        assert!(!is_login_url("https://chat.qwen.ai/guest"));
    }

    #[test]
    fn recognized_cross_provider_login_cannot_expire_another_provider() {
        let logins = [
            ("qwen", "https://chat.qwen.ai/login"),
            ("metaai", "https://www.meta.ai/login"),
            ("claude", "https://claude.ai/signin"),
            ("chatgpt", "https://chatgpt.com/auth/login"),
            ("gemini", "https://gemini.google.com/login"),
            ("grok", "https://grok.com/oauth2/authorize"),
            ("mistral", "https://chat.mistral.ai/login"),
            ("perplexity", "https://www.perplexity.ai/signin"),
            ("manus", "https://manus.im/auth/login"),
        ];
        for (requested, _) in logins {
            for (actual, url) in logins {
                assert_eq!(
                    login_url_matches_provider(requested, url),
                    requested == actual,
                    "login for {actual} must not expire {requested}"
                );
            }
        }
        // Explicitly enumerated SSO hosts retain their previous behavior;
        // tenant-specific SSO awaits source-verified evidence (#1090).
        for url in [
            "https://accounts.google.com/v3/signin/challenge",
            "https://login.microsoftonline.com/tenant/oauth2/authorize",
        ] {
            assert!(login_url_matches_provider("chatgpt", url));
        }
        for url in [
            "https://login.attacker.invalid/home",
            "https://manus.im.attacker.invalid/login",
            "http://chatgpt.com/auth/login",
        ] {
            assert!(!login_url_matches_provider("chatgpt", url));
        }
    }

    #[test]
    fn unknown_login_paths_and_malformed_authorities_are_not_session_expiry() {
        for url in [
            "https://attacker.invalid/login",
            "https://auth.attacker.invalid/login",
            "https://login.attacker.invalid/",
            "https://another.invalid/oauth2/authorize",
            "https://accounts.google.com.attacker.invalid/login",
            "https://unrelated.invalid/auth",
            "http://accounts.google.com/",
            "http://chatgpt.com/auth/login",
            "https://chatgpt.com:444/login",
            "https://chatgpt.com:65536/login",
            "https://visitor@chatgpt.com/login",
            "https://accounts.google.com:65536/",
            "https://user@accounts.x.com/",
            "https://login.microsoftonline.com.attacker.invalid/authorize",
            "https://manus.im:444/auth/login",
            "https://www.meta.ai../login",
        ] {
            assert!(
                !is_login_url(url),
                "unverified auth origin classified: {url}"
            );
        }
    }

    #[test]
    fn arbitrary_auth0_tenants_cannot_expire_unrelated_provider_sessions() {
        for url in [
            "https://tenant.auth0.com/profile",
            "https://login.auth0.com/authorize",
            "https://attacker-tenant.auth0.com/oauth",
            "https://auth0.com.attacker.invalid/login",
        ] {
            assert!(
                !is_login_url(url),
                "unverified tenant is not known SSO: {url}"
            );
            for provider in ["chatgpt", "grok", "manus", "claude", "gemini"] {
                assert!(
                    !login_url_matches_provider(provider, url),
                    "unverified Auth0 tenant must not expire {provider}"
                );
            }
        }
    }

    #[test]
    fn does_not_treat_unrelated_url_text_as_expired_authentication() {
        for url in [
            "https://chatgpt.com/c/authoring",
            "https://grok.com/author",
            "https://gemini.google.com/app?q=auth",
            "https://chatgpt.com/c/login",
            "https://grok.com/chat/auth",
            "https://gemini.google.com/app/authorize",
            "https://manus.im/app/oauth",
            "https://claude.ai/new/signin",
            "https://www.perplexity.ai/search/sso",
            "https://chat.qwen.ai/c/oauth2",
            "https://claude.ai/new?redirect=https%3A%2F%2Fauth.openai.com%2Flogin",
            "https://login.attacker.invalid/home",
            "https://auth.attacker.invalid/profile",
            "https://LOGIN.UNKNOWN.invalid/",
            "https://login.microsoftonline.com.attacker.invalid/",
            "https://tenant.auth0.com.attacker.invalid/home",
            "https://tenant.auth0.com/profile",
            "https://login.auth0.com/authorize",
            "https://attacker-tenant.auth0.com/oauth",
            "http://auth.unknown.invalid/",
            "https://auth.other.invalid/chat/login",
            "https://accounts.x.com.attacker.invalid/",
            "data:text/html,<textarea></textarea>",
        ] {
            assert!(!is_login_url(url), "false login detection: {url}");
        }
    }
}

pub fn check_session(provider: &str, page: &Page) -> anyhow::Result<()> {
    if login_url_matches_provider(provider, &page.url()) {
        return Err(anyhow::Error::new(
            crate::browser::pool::ProviderSessionExpiredError,
        ));
    }
    Ok(())
}

/// Go discovery normalization (discovery.go normalizeModelOption +
/// isNonModelLabel), as a post-processing step on Rust v1's scraped
/// labels: first non-empty line, whitespace-collapsed, at most 120
/// chars, dropping the 14 non-model labels. Rust v1's config-alias
/// merge is kept (Go's discovered-only return is NOT adopted).
pub const NON_MODEL_LABELS: &[&str] = &[
    "selected",
    "current",
    "select",
    "close",
    "cancel",
    "settings",
    "new chat",
    "new conversation",
    "search",
    "more",
    "home",
    "explore",
    "recent",
    "history",
];

pub fn normalize_model_option(raw: &str) -> Option<String> {
    let first = raw.lines().find(|l| !l.trim().is_empty())?;
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.len() > 120 {
        return None;
    }
    if NON_MODEL_LABELS
        .iter()
        .any(|l| l.eq_ignore_ascii_case(&collapsed))
    {
        return None;
    }
    Some(collapsed)
}

pub fn normalize_model_labels(labels: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in labels {
        if let Some(n) = normalize_model_option(&l) {
            if !out.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
                out.push(n);
            }
        }
    }
    out
}

/// Model selection in the send path — Go's TrySelectModel +
/// selectRequestedModel (base.go) in Rust form. Blank model, or a model
/// equal (case-insensitive, trimmed) to a default alias, skips the UI
/// entirely. Otherwise, per pair: trigger click (3s budget) → 400ms →
/// first option whose text CONTAINS the alias (case-insensitive) →
/// click → 300ms → Escape + next pair on miss. Returns Err when a
/// selection was attempted and every pair missed, so the caller can
/// fail the attempt and let the router try the next provider.
pub async fn select_model(
    page: &mut Page,
    pairs: &[(&str, &str)],
    model: &str,
    default_aliases: &[String],
) -> anyhow::Result<()> {
    let model = model.trim();
    if model.is_empty() {
        return Ok(());
    }
    // "auto" means keep the provider page's default model: routing already
    // picked the provider by rank, so there is nothing to select in the UI.
    // Failing closed here would defeat pool failover for every auto request.
    if model.eq_ignore_ascii_case("auto") {
        return Ok(());
    }
    if default_aliases
        .iter()
        .any(|a| a.trim().eq_ignore_ascii_case(model))
    {
        return Ok(());
    }
    let target_js = serde_json::to_string(&model.to_lowercase())?;
    for (trigger, options) in pairs {
        let found = {
            let start = std::time::Instant::now();
            let mut hit = false;
            while start.elapsed().as_millis() < 3000 {
                if let Some(el) = page.query_selector(trigger) {
                    el.click()?;
                    hit = true;
                    break;
                }
                drive_page(page, Duration::from_millis(150)).await;
            }
            hit
        };
        if !found {
            continue;
        }
        drive_page(page, Duration::from_millis(400)).await;
        let opt_js = serde_json::to_string(options)?;
        let js = format!(
            "(function() {{ var els = document.querySelectorAll({}); for (var i = 0; i < els.length; i++) {{ var t = (els[i].innerText || els[i].textContent || ''); if (t.toLowerCase().indexOf({}) !== -1) {{ els[i].click(); return t; }} }} return null; }})()",
            opt_js, target_js
        );
        let v = page.evaluate(&js);
        if !v.is_null() {
            drive_page(page, Duration::from_millis(300)).await;
            return Ok(());
        }
        // Miss: Escape (synthetic, as with Enter — no keyboard API),
        // then the next pair.
        let _ = page.evaluate("(function() { var el = document.activeElement || document.body; el.dispatchEvent(new KeyboardEvent('keydown', {key:'Escape', code:'Escape', keyCode:27, which:27, bubbles:true, cancelable:true})); return true; })()");
    }
    anyhow::bail!("model '{model}' could not be selected in the provider UI");
}

/// Selector probe for --test-adapter: first matching selector per
/// group, or None when every selector in the group missed. Obscura's
/// query_selector is an instant snapshot of the loaded page, unlike
/// Go's ProbeSelectors which waited up to 5s per selector — probe
/// results therefore describe the page's current state only.
pub fn probe_selector_groups(
    page: &Page,
    groups: &[(&str, &[&str])],
) -> Vec<(String, Option<String>)> {
    groups
        .iter()
        .map(|(role, selectors)| {
            let hit = selectors
                .iter()
                .find(|s| page.query_selector(s).is_some())
                .map(|s| s.to_string());
            (role.to_string(), hit)
        })
        .collect()
}

/// Text of the last visible non-empty element matching `selector`,
/// or None when no actionable response is present. Old hidden SPA nodes
/// must not override the latest visible assistant response or satisfy probes.
pub fn last_element_text(page: &Page, selector: &str) -> Option<String> {
    let sel_js = serde_json::to_string(selector).ok()?;
    let nontransparent = nontransparent_ancestors_expression("node");
    let response_text_js = response_rendered_text_js();
    let js = format!(
        r#"(() => {{
            const nodes = Array.from(document.querySelectorAll({sel_js}));
            {response_text_js}
            for (let i = nodes.length - 1; i >= 0; i--) {{
                const node = nodes[i];
                if (!node.getClientRects().length ||
                    window.getComputedStyle(node).visibility === 'hidden' ||
                    !{nontransparent} ||
                    node.closest('[hidden], [inert], [aria-hidden="true"], [aria-disabled="true"], fieldset[disabled]') ||
                    node.disabled || node.matches(':disabled')) continue;
                const value = renderedText(node);
                if (value.trim()) return value;
            }}
            return null;
        }})()"#
    );
    page.evaluate(&js).as_str().map(str::to_owned)
}

/// Response text for an adapter: first response selector (in fallback
/// order) that currently yields non-empty text.
pub fn response_text(page: &Page, selectors: &[&str]) -> Option<String> {
    for sel in selectors {
        if let Some(t) = last_element_text(page, sel) {
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

#[cfg(test)]
mod hidden_child_response_text_tests {
    use super::{last_element_text, response_probe, response_text};

    #[tokio::test]
    async fn headings_and_paragraph_list_items_read_as_markdown() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><div class="answer">
            <h2>Objective</h2><ul><li><p>Ship the change</p></li><li><p>Keep tests</p><p>green</p></li></ul>
            <h3>Work State</h3><p>Done.</p>
        </div></body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert_eq!(
            response_probe(&page, &[".answer"], false).text.as_deref(),
            Some(
                "## Objective\n\n- Ship the change\n- Keep tests\ngreen\n\n### Work State\n\nDone."
            )
        );
    }

    #[tokio::test]
    async fn screen_reader_only_heading_is_not_part_of_the_answer() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><head><style>
            .sr { position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0 0 0 0); }
        </style></head><body>
            <div class="answer"><h2 class="cdk-visually-hidden">Gemini said</h2><p>PONG</p></div>
            <div class="answer2"><span class="sr sr-only">Assistant said</span><p>PING</p></div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert_eq!(
            response_probe(&page, &[".answer"], false).text.as_deref(),
            Some("PONG")
        );
        assert_eq!(
            response_probe(&page, &[".answer2"], false).text.as_deref(),
            Some("PING")
        );
    }

    #[tokio::test]
    async fn nested_hidden_child_must_not_be_used_as_assistant_answer() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div class="answer" id="real">legitimate earlier answer</div>
            <div class="answer" id="nested">
                <span hidden>secret hidden</span>
                <span aria-hidden="true" style="display:none">secret aria</span>
                <span style="display:none">secret css</span>
            </div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert_eq!(
            response_probe(&page, &[".answer"], false).text.as_deref(),
            Some("legitimate earlier answer")
        );
        assert_eq!(
            last_element_text(&page, ".answer").as_deref(),
            Some("legitimate earlier answer")
        );
        assert_eq!(
            response_text(&page, &[".answer"]).as_deref(),
            Some("legitimate earlier answer")
        );

        page.evaluate("document.querySelector('#real').hidden = true");
        assert!(
            response_probe(&page, &[".answer"], false).text.is_none(),
            "hidden nested child must not become response poll text"
        );
        assert!(last_element_text(&page, ".answer").is_none());
        assert!(response_text(&page, &[".answer"]).is_none());

        page.evaluate(
            "document.querySelector('#nested').innerHTML = '<span>visible nested answer</span>'",
        );
        assert_eq!(
            response_probe(&page, &[".answer"], false).text.as_deref(),
            Some("visible nested answer")
        );
        assert_eq!(
            response_text(&page, &[".answer"]).as_deref(),
            Some("visible nested answer")
        );
        page.evaluate("document.querySelector('#nested').textContent = 'plain text answer'");
        assert_eq!(
            response_probe(&page, &[".answer"], false).text.as_deref(),
            Some("plain text answer")
        );
        assert_eq!(
            last_element_text(&page, ".answer").as_deref(),
            Some("plain text answer")
        );
    }
}

#[cfg(test)]
mod last_visible_response_text_tests {
    #[tokio::test]
    async fn hidden_and_disabled_last_nodes_cannot_override_real_response() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div class="answer">visible answer</div>
            <div class="answer" hidden>stale hidden answer</div>
            <div aria-hidden="true"><div class="answer">stale aria answer</div></div>
            <div aria-disabled="true"><div class="answer">stale disabled answer</div></div>
            <div class="answer" style="visibility:hidden">stale style answer</div>
            </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert_eq!(
            super::last_element_text(&page, ".answer").as_deref(),
            Some("visible answer")
        );
        assert_eq!(
            super::response_text(&page, &[".answer"]).as_deref(),
            Some("visible answer")
        );
        page.evaluate("document.querySelector('.answer').hidden = true");
        assert!(super::last_element_text(&page, ".answer").is_none());
        assert!(super::response_text(&page, &[".answer"]).is_none());
    }

    #[tokio::test]
    async fn trailing_empty_visible_node_does_not_hide_earlier_answer() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><div class='answer'>answer</div><div class='answer'></div></body></html>")
            .await
            .unwrap();
        assert_eq!(
            super::last_element_text(&page, ".answer").as_deref(),
            Some("answer")
        );
    }
    #[tokio::test]
    async fn transparent_assistant_clones_match_response_probe_visibility() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div class="answer" id="live">visible reply</div>
            <div class="answer" id="ghost-self" style="opacity:0">stale self</div>
            <section style="opacity:0">
                <div class="answer" id="ghost-child">stale ancestor</div>
            </section>
            <div class="answer" id="translucent" style="opacity:0.4">translucent reply</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        for expected in ["translucent reply", "visible reply"] {
            assert_eq!(
                super::last_element_text(&page, ".answer").as_deref(),
                Some(expected)
            );
            assert_eq!(
                super::response_text(&page, &[".answer"]).as_deref(),
                Some(expected)
            );
            assert_eq!(
                super::response_probe(&page, &[".answer"], false)
                    .text
                    .as_deref(),
                Some(expected)
            );
            page.evaluate("document.querySelector('#translucent').style.opacity = '0'");
        }

        page.evaluate("document.querySelector('#live').style.opacity = '0'");
        assert!(super::last_element_text(&page, ".answer").is_none());
        assert!(super::response_text(&page, &[".answer"]).is_none());
        assert!(super::response_probe(&page, &[".answer"], false)
            .text
            .is_none());
    }
}

/// Model discovery is read-only, but a redirected login or unrelated page
/// must never supply model picker labels to a different provider's catalog.
/// Reuse the exact origin policy already enforced for prompt submission.
fn require_model_discovery_origin(page: &Page, set: &SelectorSet) -> anyhow::Result<()> {
    let provider = provider_origin_for_url(set.url)
        .ok_or_else(|| anyhow::anyhow!("provider model discovery configuration origin invalid"))?;
    check_session(provider, page)?;
    require_page_provider_origin(provider, page)
}

/// Discover models without sending a message (v1 body): navigate, open
/// the model picker, scrape visible labels filtered by keyword regex,
/// merge with the configured aliases.
pub async fn discover_models(
    page: &mut Page,
    set: &SelectorSet,
    cfg_models: &[String],
    overrides: &crate::config::ProviderSelectorOverrides,
) -> anyhow::Result<Vec<String>> {
    page.goto(set.url).await?;
    drive_page(page, Duration::from_millis(1200)).await;
    require_model_discovery_origin(page, set)?;

    // Try to open model picker without sending message
    let effective = set.effective(overrides);
    for sel in effective.picker_refs() {
        if click_first(page, &[sel]).is_ok() {
            drive_page(page, Duration::from_millis(600)).await;
            require_model_discovery_origin(page, set)?;
            break;
        }
    }
    require_model_discovery_origin(page, set)?;

    // Extract visible model labels (obscura evaluate takes an expression
    // and returns a Value synchronously, so call the v1 arrow function)
    let js_fn = r#"() => {
        const texts = [];
        document.querySelectorAll('[role="option"], [data-testid*="model"], button, li, div').forEach(el => {
            const t = el.innerText?.trim();
            if (t && t.length < 40 && /(KEYWORDS)/i.test(t)) texts.push(t);
        });
        return [...new Set(texts)].slice(0, 20);
    }"#.replace("KEYWORDS", set.model_keywords);
    let discovered: Vec<String> =
        serde_json::from_value(page.evaluate(&format!("({})()", js_fn))).unwrap_or_default();
    // Go discovery normalization as a post-processing step (see above).
    let discovered = matching_model_labels(discovered, set.model_keywords)?;

    if discovered.is_empty() {
        Ok(cfg_models.to_vec())
    } else {
        // Merge with configured aliases (Rust v1 behavior; Go's
        // discovered-only return is deliberately NOT adopted).
        let mut merged = cfg_models.to_vec();
        for m in discovered {
            if !merged.iter().any(|x| x.eq_ignore_ascii_case(&m)) {
                merged.push(m);
            }
        }
        Ok(merged)
    }
}

#[cfg(test)]
mod model_discovery_origin_tests {
    use super::{require_model_discovery_origin, SelectorSet};

    #[tokio::test]
    async fn off_provider_model_picker_requires_explicit_test_only_fixture() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <button aria-label="model">Choose model</button>
            <div role="option">misleading model option</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        for spec in crate::providers::ADAPTERS {
            let error = require_model_discovery_origin(&page, spec.selectors).unwrap_err();
            assert!(
                error.to_string().contains("chat origin unavailable"),
                "{} must reject a foreign model picker",
                spec.id
            );
            assert!(!error.to_string().contains("misleading model option"));
        }

        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );
        for spec in crate::providers::ADAPTERS {
            assert!(
                require_model_discovery_origin(&page, spec.selectors).is_ok(),
                "{} must accept a deliberately marked offline data fixture",
                spec.id
            );
        }
        let invalid = SelectorSet {
            url: "https://wrong-provider.invalid/",
            ..crate::providers::manus::SELECTORS
        };
        let error = require_model_discovery_origin(&page, &invalid).unwrap_err();
        assert!(error.to_string().contains("configuration origin invalid"));
        assert!(!error.to_string().contains("wrong-provider.invalid"));
    }
}

/// ChatGPT, Grok, Qwen and Manus require an observable composer/response
/// transition to acknowledge a send. Match actual provider hosts and Grok's alternate X
/// route, never incidental substrings in query parameters or attacker hosts.
/// A parsed HTTP authority can report no u16 port for an *invalid* literal
/// such as :65536. Compare the complete authority so an overflowing, empty,
/// noncanonical or malformed port can never masquerade as a missing port.
/// This check is shared by submission and all-provider route classification.
fn safe_provider_https_authority(uri: &axum::http::Uri) -> bool {
    if uri.scheme_str() != Some("https") {
        return false;
    }
    let Some(authority) = uri.authority() else {
        return false;
    };
    let Some(host) = uri.host() else {
        return false;
    };
    // Preserve a single fully-qualified DNS trailing dot (the browser's
    // location guard does too), but never normalize two or more away.
    if host.is_empty() || host.ends_with("..") {
        return false;
    }
    authority.as_str().eq_ignore_ascii_case(host)
        || authority
            .as_str()
            .eq_ignore_ascii_case(&format!("{host}:443"))
}

pub(crate) fn submission_provider_for_url(url: &str) -> Option<&'static str> {
    let Ok(uri) = url.parse::<axum::http::Uri>() else {
        return None;
    };
    if !safe_provider_https_authority(&uri) {
        return None;
    }
    let host = uri
        .host()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    match host.as_str() {
        "chatgpt.com" | "www.chatgpt.com" => Some("chatgpt"),
        "grok.com" | "www.grok.com" => Some("grok"),
        "chat.qwen.ai" => Some("qwen"),
        "manus.im" | "www.manus.im" => Some("manus"),
        "x.com" | "www.x.com" if uri.path() == "/i/grok" || uri.path().starts_with("/i/grok/") => {
            Some("grok")
        }
        _ => None,
    }
}

/** Declare a closed set of browser origins for all provider adapters.
 * A matching generic text box on an unrelated page is never authorization
 * to type. ChatGPT/Grok/Qwen retain their separate strict submission contract.
 */
fn provider_origin_for_url(url: &str) -> Option<&'static str> {
    if let Some(provider) = submission_provider_for_url(url) {
        return Some(provider);
    }
    let uri = url.parse::<axum::http::Uri>().ok()?;
    if !safe_provider_https_authority(&uri) {
        return None;
    }
    match uri
        .host()?
        .trim_end_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "claude.ai" | "www.claude.ai" => Some("claude"),
        "gemini.google.com" => Some("gemini"),
        "chat.qwen.ai" => Some("qwen"),
        "www.meta.ai" | "meta.ai" => Some("metaai"),
        "chat.mistral.ai" => Some("mistral"),
        "www.perplexity.ai" | "perplexity.ai" => Some("perplexity"),
        "manus.im" | "www.manus.im" => Some("manus"),
        "lumo.proton.me" => Some("lumo"),
        _ => None,
    }
}

/// Reject every unrecognized origin, regardless of matching page selectors.
fn require_provider_origin(provider: &str, url: &str) -> anyhow::Result<()> {
    if provider_origin_for_url(url) == Some(provider) {
        Ok(())
    } else {
        anyhow::bail!("provider chat origin unavailable before prompt dispatch")
    }
}

/// Only an explicit in-memory fixture can bypass real-origin navigation in
/// unit tests. The check is removed from production builds entirely.
#[cfg(test)]
fn is_provider_test_fixture(page: &Page) -> bool {
    page.url().starts_with("data:text/html,")
        && page
            .evaluate("document.documentElement.hasAttribute('data-chat-gateway-test-fixture')")
            .as_bool()
            == Some(true)
}

pub(crate) fn require_page_provider_origin(provider: &str, page: &Page) -> anyhow::Result<()> {
    #[cfg(test)]
    if is_provider_test_fixture(page) {
        return Ok(());
    }
    require_provider_origin(provider, &page.url())
}

/// Both URLs must belong to the same expected HTTPS provider. The probe's
/// `location.href` was captured atomically with its response text; a later
/// `Page::url()` reading alone cannot attest to that earlier DOM snapshot.
pub(crate) fn require_response_origin_pair(
    provider: &str,
    page_url: &str,
    snapshot_url: &str,
) -> anyhow::Result<()> {
    require_provider_origin(provider, page_url)?;
    require_provider_origin(provider, snapshot_url)
}

/// Only explicitly tagged offline data fixtures bypass the pair in test
/// builds. In production, the DOM snapshot and current page must *both*
/// independently satisfy the fixed nine-provider origin policy.
pub(crate) fn require_response_probe_origins(
    provider: &str,
    page: &Page,
    snapshot_url: &str,
) -> anyhow::Result<()> {
    #[cfg(test)]
    if is_provider_test_fixture(page) {
        return Ok(());
    }
    require_response_origin_pair(provider, &page.url(), snapshot_url)
}

/// Inline page guard reused for typing *and* the atomic Send click. A
/// Rust-side check before an await is insufficient if navigation occurs
/// while a framework-controlled composer is settling.
pub(crate) fn provider_origin_guard_js(expected_provider: Option<&str>) -> anyhow::Result<String> {
    let provider = serde_json::to_string(&expected_provider)?;
    Ok(format!(
        r#"const expectedProvider = {provider};
           if (expectedProvider !== null) {{
               // The pinned embedded browser exposes Location fields but
               // does not implement the WHATWG URL constructor.
               const currentUrl = location;
               if (!currentUrl || !currentUrl.hostname) return 'off-provider';
               const host = currentUrl.hostname.toLowerCase().replace(/\.$/, '');
               const path = currentUrl.pathname;
               let actualProvider = null;
               switch (host) {{
                   case 'chatgpt.com': case 'www.chatgpt.com': actualProvider = 'chatgpt'; break;
                   case 'grok.com': case 'www.grok.com': actualProvider = 'grok'; break;
                   case 'x.com': case 'www.x.com':
                       if (path === '/i/grok' || path.startsWith('/i/grok/')) actualProvider = 'grok';
                       break;
                   case 'claude.ai': case 'www.claude.ai': actualProvider = 'claude'; break;
                   case 'gemini.google.com': actualProvider = 'gemini'; break;
                   case 'chat.qwen.ai': actualProvider = 'qwen'; break;
                   case 'www.meta.ai': case 'meta.ai': actualProvider = 'metaai'; break;
                   case 'chat.mistral.ai': actualProvider = 'mistral'; break;
                   case 'www.perplexity.ai': case 'perplexity.ai': actualProvider = 'perplexity'; break;
                   case 'manus.im': case 'www.manus.im': actualProvider = 'manus'; break;
                   case 'lumo.proton.me': actualProvider = 'lumo'; break;
               }}
               if (currentUrl.protocol !== 'https:' || currentUrl.username ||
                   currentUrl.password || (currentUrl.port && currentUrl.port !== '443') ||
                   actualProvider !== expectedProvider) return 'off-provider';
           }}"#
    ))
}

#[cfg(test)]
mod all_provider_origin_fence_tests {
    use super::{
        provider_origin_for_url, provider_origin_guard_js, require_provider_origin,
        require_response_origin_pair,
    };

    #[test]
    fn reply_snapshot_and_current_page_must_both_be_expected_https_provider() {
        for spec in crate::providers::ADAPTERS {
            assert!(
                require_response_origin_pair(spec.id, spec.url, spec.url).is_ok(),
                "{} must allow its own configured site on both views",
                spec.id
            );
            for bad_snapshot in [
                "https://unrelated.invalid/c/old-reply",
                "http://chatgpt.com/c/previous",
                "https://chatgpt.com:65536/c/previous",
                "https://attacker@chatgpt.com/c/previous",
                "https://chatgpt.com.attacker.invalid/c/previous",
            ] {
                let err = require_response_origin_pair(spec.id, spec.url, bad_snapshot)
                    .expect_err("foreign snapshot cannot borrow the permitted current page");
                assert!(err.to_string().contains("chat origin unavailable"));
                assert!(!err.to_string().contains(bad_snapshot));
            }
            let wrong_provider_url = crate::providers::ADAPTERS
                .iter()
                .find(|other| other.id != spec.id)
                .expect("there are nine distinct adapters")
                .url;
            assert!(
                require_response_origin_pair(spec.id, spec.url, wrong_provider_url).is_err(),
                "another known provider is not the expected assistant snapshot"
            );
            assert!(
                require_response_origin_pair(spec.id, "https://unrelated.invalid/", spec.url)
                    .is_err(),
                "a valid snapshot cannot bless a foreign current page"
            );
        }
    }

    #[test]
    fn current_catalog_provider_urls_map_to_their_exact_adapter_identity() {
        for spec in crate::providers::ADAPTERS {
            assert_eq!(
                provider_origin_for_url(spec.url),
                Some(spec.id),
                "catalog provider {} has an unrecognized model/chat URL",
                spec.id
            );
        }
    }

    #[test]
    fn every_provider_has_explicit_matching_https_origin() {
        for (provider, url) in [
            ("chatgpt", "https://chatgpt.com/c/abc"),
            ("chatgpt", "https://www.chatgpt.com/"),
            ("grok", "https://grok.com/chat/abc"),
            ("grok", "https://x.com/i/grok/abc"),
            ("claude", "https://claude.ai/new"),
            ("gemini", "https://gemini.google.com/app"),
            ("qwen", "https://chat.qwen.ai/"),
            ("metaai", "https://www.meta.ai/"),
            ("mistral", "https://chat.mistral.ai/chat"),
            ("perplexity", "https://www.perplexity.ai/search/abc"),
            ("manus", "https://manus.im/app"),
        ] {
            assert_eq!(provider_origin_for_url(url), Some(provider), "{url}");
            require_provider_origin(provider, url).unwrap();
        }
    }

    #[test]
    fn rejects_cross_provider_redirects_and_spoofed_origins() {
        for (provider, url) in [
            ("qwen", "https://chatgpt.com/c/abc"),
            ("claude", "https://manus.im/app"),
            (
                "perplexity",
                "https://www.perplexity.ai.attacker.invalid/search",
            ),
            ("metaai", "https://attacker.invalid/?next=www.meta.ai"),
            ("gemini", "https://gemini.google.com@attacker.invalid/app"),
            ("manus", "http://manus.im/app"),
            ("mistral", "https://chat.mistral.ai:8443/chat"),
            ("grok", "https://x.com/home"),
            ("chatgpt", "data:text/html,hello"),
            ("qwen", "about:blank"),
        ] {
            assert_ne!(provider_origin_for_url(url), Some(provider), "{url}");
            assert!(require_provider_origin(provider, url).is_err(), "{url}");
        }
    }

    #[test]
    fn noncanonical_or_overflowed_port_never_authorizes_provider_origin() {
        use super::submission_provider_for_url;

        for url in [
            "https://chatgpt.com:65536/c/abc",
            "https://grok.com:65536/chat",
            "https://x.com:65536/i/grok",
            "https://chat.qwen.ai:0443/",
            "https://manus.im:443junk/app",
            "https://www.manus.im:/app",
            "https://claude.ai:65536/new",
            "https://gemini.google.com:0443/app",
            "https://www.meta.ai:65536/",
            "https://chat.mistral.ai:65536/",
            "https://www.perplexity.ai:65536/search",
            "https://user:password@manus.im/app",
            "https://chatgpt.com../c",
            "https://www.meta.ai../",
            "https://chatgpt.com.attacker.invalid/c",
            "http://chatgpt.com/c",
        ] {
            assert_eq!(provider_origin_for_url(url), None, "{url}");
            assert_eq!(submission_provider_for_url(url), None, "{url}");
        }

        for (provider, url) in [
            ("chatgpt", "https://chatgpt.com:443/c/abc"),
            ("grok", "https://x.com:443/i/grok/thread"),
            ("qwen", "https://chat.qwen.ai:443/"),
            ("manus", "https://www.manus.im:443/app"),
            ("claude", "https://CLAUDE.AI:443/new"),
            ("gemini", "https://gemini.google.com:443/app"),
            ("metaai", "https://www.meta.ai:443/"),
            ("mistral", "https://chat.mistral.ai:443/"),
            ("perplexity", "https://www.perplexity.ai:443/search"),
        ] {
            assert_eq!(provider_origin_for_url(url), Some(provider), "{url}");
        }
    }

    #[tokio::test]
    async fn redirected_composer_cannot_receive_prompt_or_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><form><textarea id='prompt'></textarea><button id='send' type='button' onclick='window.sent=true'>Send</button></form></body></html>").await.unwrap();
        let error =
            super::human_type_with_provider(&mut page, &["#prompt"], "private draft", Some("qwen"))
                .await
                .unwrap_err();
        assert!(error.to_string().contains("chat origin"));
        assert!(!error.to_string().contains("private draft"));
        assert_eq!(
            page.evaluate("document.querySelector('#prompt').value")
                .as_str(),
            Some("")
        );

        page.evaluate("document.querySelector('#prompt').value = 'private draft'");
        let rejected = super::click_send_or_enter_checked_with_policy(
            &mut page,
            &["#send"],
            "#prompt",
            100,
            Some("private draft"),
            true,
            Some("qwen"),
        )
        .await
        .unwrap_err();
        assert!(rejected.to_string().contains("chat origin"));
        assert_eq!(page.evaluate("window.sent === true").as_bool(), Some(false));

        let enter = super::press_enter_with_provider(&page, "#prompt", Some("qwen")).unwrap_err();
        assert!(enter.to_string().contains("chat origin"));
    }

    #[test]
    fn inline_page_guard_declares_every_provider_and_embedded_safe_location() {
        // The embedded VM does not support a synthetic WHATWG URL/Location
        // object with ordinary browser property semantics. Verify the route
        // cases against parsed Rust URIs above and exercise actual foreign
        // page rejection in redirected_composer_cannot_receive_prompt_or_send.
        let guard = provider_origin_guard_js(Some("qwen")).unwrap();
        assert!(guard.contains("const currentUrl = location;"));
        assert!(!guard.contains("new URL("));
        // Every registered provider, so a new one cannot be left out (#2176:
        // Lumo was missing, and every prompt stopped as `off-provider`).
        for provider in crate::providers::Provider::all() {
            let name = provider.name();
            let named = format!("actualProvider = '{name}'");
            assert!(guard.contains(&named), "missing inline route for {name}");
            let host = provider
                .login_url()
                .parse::<axum::http::Uri>()
                .unwrap()
                .host()
                .unwrap()
                .to_owned();
            assert!(
                guard.contains(&format!("case '{host}'")),
                "missing inline host {host} for {name}"
            );
        }
        assert!(guard.contains("currentUrl.protocol !== 'https:'"));
        assert!(guard.contains("currentUrl.username"));
        assert!(guard.contains("currentUrl.port"));
    }
}

fn requires_submission_acknowledgement(url: &str) -> bool {
    submission_provider_for_url(url).is_some()
}

/// A browser page recognized as ChatGPT, Grok or Qwen must never be operated by
/// another adapter simply because it exposes a matching generic composer.
/// This is NOT an all-provider origin allowlist: unknown origins still need
/// their own provider-specific browser-route checks and live evidence.
#[cfg(test)]
fn require_matching_known_provider_origin(adapter: &str, url: &str) -> anyhow::Result<()> {
    if submission_provider_for_url(url).is_some_and(|observed| observed != adapter) {
        anyhow::bail!("provider adapter does not match current chat origin");
    }
    Ok(())
}

#[cfg(test)]
mod provider_adapter_origin_consistency_tests {
    use super::require_matching_known_provider_origin as require;

    #[test]
    fn recognized_chat_origins_accept_only_the_matching_adapter() {
        for (url, expected) in [
            ("https://chatgpt.com/c/abc", "chatgpt"),
            ("https://www.chatgpt.com/", "chatgpt"),
            ("https://grok.com/chat/123", "grok"),
            ("https://x.com/i/grok/thread/123", "grok"),
            ("https://www.x.com/i/grok", "grok"),
            ("https://chat.qwen.ai/chat/abc", "qwen"),
        ] {
            assert!(require(expected, url).is_ok());
            for wrong in ["manus", "claude", "qwen", "chatgpt", "grok"] {
                if wrong == expected {
                    continue;
                }
                let error = require(wrong, url).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "provider adapter does not match current chat origin"
                );
                assert!(!error.to_string().contains(url));
            }
        }
    }

    #[test]
    fn unrelated_and_spoofed_urls_are_not_mistaken_for_known_provider_origins() {
        // No match is NOT authorization to send: unknown providers retain
        // separate unresolved signed-in route acceptance.
        for url in [
            "https://chatgpt.com.attacker.invalid/c/abc",
            "https://x.com/home?q=/i/grok",
            "https://grok.com.attacker.invalid/",
            "http://chatgpt.com/",
            "https://chatgpt.com:8443/",
            "data:text/html,<textarea>grok.com</textarea>",
        ] {
            assert!(require("manus", url).is_ok(), "{url}");
        }
    }
}

/// A composer's DOM selectors are not trusted evidence of a ChatGPT/Grok/Qwen
/// origin. Reject unrelated pages before input or click, and preserve the
/// typed expired-session error for explicit authentication redirects.
pub fn require_submission_provider_route(provider: &str, page: &Page) -> anyhow::Result<()> {
    check_session(provider, page)?;
    // Unit fixtures need to exercise the real adapters without live network
    // access. This exception exists only in test builds and requires an
    // explicit marker on an in-memory data: document, never a provider page.
    #[cfg(test)]
    if page.url().starts_with("data:text/html,")
        && page
            .evaluate("document.documentElement.hasAttribute('data-chat-gateway-test-fixture')")
            .as_bool()
            == Some(true)
    {
        return Ok(());
    }
    if submission_provider_for_url(&page.url()) != Some(provider) {
        anyhow::bail!("provider chat origin unavailable before prompt submission");
    }
    Ok(())
}

#[cfg(test)]
mod provider_submission_route_tests {
    use super::requires_submission_acknowledgement;

    #[test]
    fn requires_ack_on_real_chatgpt_and_both_grok_routes() {
        for url in [
            "https://chatgpt.com/",
            "https://chatgpt.com/c/abcdef",
            "https://grok.com/",
            "https://grok.com/chat/123",
            "https://x.com/i/grok",
            "https://x.com/i/grok/",
            "https://www.x.com/i/grok/conversation/123",
            "https://chat.qwen.ai/",
            "https://chat.qwen.ai/chat/abc",
        ] {
            assert!(
                requires_submission_acknowledgement(url),
                "missing acknowledgement guard for {url}"
            );
        }
    }

    #[test]
    fn chatgpt_and_grok_routes_remain_distinct_across_provider_navigation() {
        use super::submission_provider_for_url;
        assert_eq!(
            submission_provider_for_url("https://chatgpt.com/c/abc"),
            Some("chatgpt")
        );
        assert_eq!(
            submission_provider_for_url("https://grok.com/chat/abc"),
            Some("grok")
        );
        assert_eq!(
            submission_provider_for_url("https://x.com/i/grok/abc"),
            Some("grok")
        );
        assert_eq!(
            submission_provider_for_url("https://chat.qwen.ai/chat/abc"),
            Some("qwen")
        );
        assert_ne!(
            submission_provider_for_url("https://chatgpt.com/"),
            submission_provider_for_url("https://x.com/i/grok")
        );
        for url in [
            "http://chatgpt.com/",
            "https://chatgpt.com:8443/",
            "https://x.com/home",
            "https://chatgpt.com.attacker.invalid/",
        ] {
            assert!(submission_provider_for_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn qwen_strict_submission_scope_never_accepts_spoofed_host_or_enter_only() {
        for url in ["https://chat.qwen.ai/", "https://chat.qwen.ai/chat/current"] {
            assert_eq!(super::submission_provider_for_url(url), Some("qwen"));
            assert!(requires_submission_acknowledgement(url));
        }
        for url in [
            "http://chat.qwen.ai/",
            "https://chat.qwen.ai:8443/",
            "https://chat.qwen.ai.attacker.invalid/",
            "https://elsewhere.invalid/?origin=chat.qwen.ai",
        ] {
            assert_ne!(super::submission_provider_for_url(url), Some("qwen"));
            assert!(!requires_submission_acknowledgement(url));
        }
        // Strict send_prompt requires actionable Send and prompt-bound snapshot,
        // never a best-effort synthetic Enter fallback.
    }

    #[test]
    fn manus_strict_submission_scope_rejects_spoofed_origin() {
        for url in ["https://manus.im/app", "https://www.manus.im/app"] {
            assert_eq!(super::submission_provider_for_url(url), Some("manus"));
            assert!(requires_submission_acknowledgement(url));
        }
        for url in [
            "http://manus.im/app",
            "https://manus.im:8443/app",
            "https://manus.im.attacker.invalid/app",
            "https://elsewhere.invalid/?next=manus.im",
        ] {
            assert_ne!(super::submission_provider_for_url(url), Some("manus"));
            assert!(!requires_submission_acknowledgement(url));
        }
    }

    #[tokio::test]
    async fn unrelated_page_with_matching_send_button_cannot_serve_as_chatgpt() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(
            "data:text/html,<html><body><textarea id='prompt'>draft</textarea><button id='send'>Send</button></body></html>",
        )
        .await
        .unwrap();
        let error = super::require_submission_provider_route("chatgpt", &page).unwrap_err();
        assert!(error.to_string().contains("chat origin unavailable"));
    }

    #[test]
    fn ignores_urls_with_provider_names_only_in_queries_or_subdomains() {
        for url in [
            "https://example.test/?next=https%3A%2F%2Fgrok.com",
            "https://grok.com.attacker.invalid/",
            "https://chatgpt.com.attacker.invalid/",
            "https://x.com/home?q=%2Fi%2Fgrok",
            "https://x.com/i/grokish",
            "https://claude.ai/",
            "data:text/html,<div>grok.com</div>",
        ] {
            assert!(
                !requires_submission_acknowledgement(url),
                "incorrect provider acknowledgement guard for {url}"
            );
        }
    }
}

/// Largest single synthetic paste into the ChatGPT composer, in UTF-16
/// units. One paste of a ~15 KB prompt is moved out of the editor shortly
/// after it lands; bounded consecutive pastes keep the draft in place.
pub(crate) const CHATGPT_PASTE_CHUNK_CHARS: usize = 2_000;

/// Content-free composer state when a retained draft later disappears:
/// editor length and attachment-like tiles in the composer form (counts and
/// booleans only). Distinguishes "moved into an attachment" from "cleared".
fn composer_disappearance_forensics(page: &Page, selector: &str) -> Option<String> {
    let selector_js = serde_json::to_string(selector).ok()?;
    let el_js = visible_input_query(&selector_js);
    let draft = composer_draft_expression("el");
    let composer_form = js_string(crate::providers::chatgpt::dom::COMPOSER_FORM);
    let value = page.evaluate(&format!(
        r#"(() => {{
            const el = {el_js};
            const form = (el && el.closest('form')) || document.querySelector({composer_form});
            const count = q => {{ try {{ return form ? form.querySelectorAll(q).length : -1; }} catch (_) {{ return -1; }} }};
            const formText = form ? String(form.innerText || form.textContent || '') : '';
            return {{
                editorPresent: !!el,
                editorChars: el ? String({draft}).length : -1,
                formPresent: !!form,
                attachmentTestIds: count('[data-testid*="attachment" i],[data-testid*="file" i]'),
                removeFileButtons: count('button[aria-label*="remove" i]'),
                images: count('img'),
                pastedTextLabel: /pasted text/i.test(formText),
                fileInputsWithFiles: form ? Array.from(form.querySelectorAll('input[type=file]')).filter(i => i.files && i.files.length > 0).length : -1,
            }};
        }})()"#
    ));
    if value.is_null() {
        return None;
    }
    let mut encoded = serde_json::to_string(&value).ok()?;
    encoded.truncate(512);
    Some(encoded)
}

/// Content-free structure of the composer editor after a failed submission
/// (#1864): element counts by tag, computed display/white-space/position of
/// non-paragraph elements, link count and how many characters sit inside
/// links, non-editable widgets, images, and the page's element count.
/// Counts, tag names and CSS keywords only; never text.
fn composer_structure_forensics(page: &Page, selector: &str) -> Option<String> {
    let selector_js = serde_json::to_string(selector).ok()?;
    let el_js = visible_input_query(&selector_js);
    let value = page.evaluate(&format!(
        r#"(() => {{
            const ed = {el_js};
            if (!ed) return {{ editorPresent: false, docElements: document.getElementsByTagName('*').length }};
            const tags = {{}}, styles = {{}};
            let links = 0, linkChars = 0, linkDescendants = 0, nonEditable = 0, images = 0;
            const all = Array.from(ed.querySelectorAll('*')).slice(0, 5000);
            for (const n of all) {{
                const tag = String(n.tagName || '').toLowerCase();
                tags[tag] = (tags[tag] || 0) + 1;
                if (n.getAttribute('contenteditable') === 'false') nonEditable++;
                if (tag === 'img' || tag === 'svg' || tag === 'iframe') images++;
                if (tag === 'a') {{
                    links++;
                    linkChars += String(n.textContent || '').length;
                    linkDescendants += n.querySelectorAll('*').length;
                }}
                if (tag !== 'p' && tag !== 'br') {{
                    try {{
                        const cs = window.getComputedStyle(n);
                        const key = tag + ':' + cs.display + ':' + cs.whiteSpace + ':' + cs.position;
                        styles[key] = (styles[key] || 0) + 1;
                    }} catch (_) {{}}
                }}
            }}
            let editorStyle = '';
            try {{
                const cs = window.getComputedStyle(ed);
                editorStyle = cs.display + ':' + cs.whiteSpace + ':' + cs.overflowY + ':' + cs.wordBreak + ':' + cs.overflowWrap;
            }} catch (_) {{}}
            return {{
                editorPresent: true,
                editorChars: String(ed.textContent || '').length,
                paragraphs: ed.querySelectorAll('p').length,
                elements: all.length,
                tags, styles, editorStyle,
                links, linkChars, linkDescendants, nonEditable, images,
                docElements: document.getElementsByTagName('*').length,
            }};
        }})()"#
    ));
    if value.is_null() {
        return None;
    }
    let mut encoded = serde_json::to_string(&value).ok()?;
    if encoded.len() > 2048 {
        let mut cut = 2048;
        while !encoded.is_char_boundary(cut) {
            cut -= 1;
        }
        encoded.truncate(cut);
    }
    Some(encoded)
}

/// Content-free page state for a composer timeout (#2084, #2102): where the
/// page ended up and what kind of page it is, never its text. Only the first
/// path segment is kept (thread ids are dropped); everything else is counts
/// or flags.
pub(crate) const COMPOSER_WAIT_PAGE_STATE_JS: &str = r#"(() => { try {
    const first = '/' + (location.pathname.split('/')[1] || '');
    const visible = el => el.getClientRects().length > 0;
    const count = selector => Array.from(document.querySelectorAll(selector)).filter(visible).length;
    return {
        path: first.replace(/[^A-Za-z0-9/_-]/g, '').slice(0, 24),
        ready: document.readyState,
        elements: document.querySelectorAll('*').length,
        textareas: count('textarea'),
        editables: count('[contenteditable="true"]'),
        password_inputs: count('input[type="password"]'),
        email_inputs: count('input[type="email"], input[name*="email" i]'),
        captcha_script: Array.from(document.scripts).some(s => /captcha/i.test(s.src || '')),
        dialogs: count('[role="dialog"], dialog[open], [aria-modal="true"]'),
    };
} catch (_) { return null; } })()"#;

/// Wait for the input, type the prompt, click send (v1 send steps 1-3;
/// the response stream is polled by providers::run_send).
/// ChatGPT's composer pacing notice (#2269): a visible status message inside
/// the composer form that asks to try again later, shown while Send stays
/// unavailable. Only a boolean leaves the page; the notice text is never
/// retained or exposed.
pub(crate) fn chatgpt_composer_pacing_notice(page: &Page) -> bool {
    page.evaluate(
        r#"(() => {
            for (const el of document.querySelectorAll('form[data-chatgpt-composer] [role="status"]')) {
                if (el.closest('[hidden], [aria-hidden="true"]')) continue;
                if (el.getClientRects().length === 0) continue;
                if (/try again/i.test(el.textContent || "")) return true;
            }
            return false;
        })()"#,
    )
    .as_bool()
        == Some(true)
}

#[cfg(test)]
mod chatgpt_pacing_notice_tests {
    use super::chatgpt_composer_pacing_notice;

    async fn page_with(body: &str) -> (obscura_core::Browser, obscura_core::Page) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = format!("<html><body>{body}</body></html>");
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        (browser, page)
    }

    #[tokio::test]
    async fn detects_visible_try_again_status_in_the_composer() {
        let (_browser, page) = page_with(
            r#"<form data-chatgpt-composer=""><aside role="status"><div>Synthetic pacing notice. Try again in 3 minutes.</div></aside><textarea></textarea><button disabled>Send</button></form>"#,
        )
        .await;
        assert!(chatgpt_composer_pacing_notice(&page));
    }

    #[tokio::test]
    async fn ignores_other_hidden_or_outside_status_messages() {
        for body in [
            r#"<form data-chatgpt-composer=""><aside role="status">Synthetic upgrade offer</aside></form>"#,
            r#"<form data-chatgpt-composer=""><aside role="status" hidden>Try again in 3 minutes.</aside></form>"#,
            r#"<form data-chatgpt-composer=""><div aria-hidden="true"><aside role="status">Try again in 3 minutes.</aside></div></form>"#,
            r#"<aside role="status">Try again in 3 minutes.</aside><form data-chatgpt-composer=""></form>"#,
            r#"<form><aside role="status">Try again in 3 minutes.</aside></form>"#,
        ] {
            let (_browser, page) = page_with(body).await;
            assert!(!chatgpt_composer_pacing_notice(&page), "{body}");
        }
    }
}

pub async fn send_prompt(
    provider: &str,
    page: &mut Page,
    set: &EffectiveSelectorSet,
    prompt: &str,
) -> anyhow::Result<()> {
    let initial_url = page.url();
    check_session(provider, page)?;
    require_page_provider_origin(provider, page)?;
    #[cfg(test)]
    let send_guard_provider = if is_provider_test_fixture(page) {
        None
    } else {
        Some(provider)
    };
    #[cfg(not(test))]
    let send_guard_provider = Some(provider);
    let verify_submission = requires_submission_acknowledgement(&initial_url);
    let expected_submission_provider = submission_provider_for_url(&initial_url);
    let inputs = set.input_refs();
    let composer_timer = StepTimer::start(TimingStep::ComposerWait);
    wait_for_selector(page, &inputs, COMPOSER_READY_TIMEOUT_MS)
        .await
        .inspect_err(|_| {
            let page_state = page.evaluate(COMPOSER_WAIT_PAGE_STATE_JS).to_string();
            let candidates = composer_candidate_report(page, &inputs);
            tracing::warn!(
                provider = provider,
                stage = "composer_wait",
                outcome = "timeout_or_error",
                page_state = page_state.as_str(),
                candidates = candidates.as_str(),
                "provider composer diagnostic"
            );
        })?;
    drop(composer_timer);
    // Waiting can redirect into a *different recognized provider* that
    // exposes a similar editor. Never type the requested provider's prompt
    // into another provider's composer.
    check_session(provider, page)?;
    require_page_provider_origin(provider, page)?;
    // A search/dialog editor can coexist with a thread editor. Never pick
    // whichever is first without a source-grounded thread-scoped selector.
    if matches!(provider, "perplexity" | "manus") {
        require_unique_actionable_composer(page, &inputs)?;
    }
    // Waiting for the composer can navigate to a foreign site containing an
    // equally generic input. Verify the initial provider before typing.
    if let Some(provider) = expected_submission_provider {
        require_submission_provider_route(provider, page)?;
    }
    let fill_timer = StepTimer::start(TimingStep::InputFill);
    if let Err(error) = type_provider_prompt(page, &inputs, prompt, send_guard_provider).await {
        tracing::warn!(
            provider = provider,
            stage = "input_dispatch",
            outcome = "failed",
            "provider composer diagnostic"
        );
        return Err(error);
    }
    drop(fill_timer);
    {
        let _timer = StepTimer::start(TimingStep::InputSettle);
        drive_page_timed(
            page,
            Duration::from_millis(200),
            TimingStep::InputSettleEngine,
            TimingStep::InputSettleSleep,
        )
        .await;
    }
    let validation_timer = StepTimer::start(TimingStep::DraftValidation);
    check_session(provider, page)?;
    require_page_provider_origin(provider, page)?;
    if matches!(provider, "perplexity" | "manus") {
        require_unique_actionable_composer(page, &inputs)?;
    }
    let input_sel = inputs
        .iter()
        .copied()
        .find(|s| visible_composer_exists(page, &[*s]))
        .unwrap_or(inputs[0]);
    // The provider may re-render or clear the composer while the browser is
    // settling after typing. Never click Send with a missing or changed draft.
    let retained = if provider == "metaai" {
        metaai_composer_retains_prompt(page, input_sel, prompt)?
    } else {
        composer_retains_prompt(page, input_sel, prompt)?
    };
    if !retained {
        let mismatch = composer_mismatch_summary(page, input_sel, prompt)
            .ok()
            .flatten()
            .unwrap_or_default();
        let composer = composer_disappearance_forensics(page, input_sel).unwrap_or_default();
        let candidates = composer_candidate_report(page, &inputs);
        tracing::warn!(
            provider = provider,
            stage = "framework_render",
            outcome = "draft_not_retained",
            prompt_chars = prompt.chars().count(),
            mismatch = mismatch.as_str(),
            composer = composer.as_str(),
            candidates = candidates.as_str(),
            "provider composer diagnostic"
        );
        return Err(anyhow::Error::new(ProviderComposerInputRejectedError));
    }
    check_session(provider, page)?;
    require_page_provider_origin(provider, page)?;
    if let Some(provider) = expected_submission_provider {
        require_submission_provider_route(provider, page)?;
    }
    if matches!(provider, "perplexity" | "manus") {
        require_unique_actionable_composer(page, &inputs)?;
    }
    drop(validation_timer);
    if provider == "metaai" {
        return submit_metaai_focused(page, prompt).await;
    }
    let sends = set.send_refs();
    // The click/Enter dispatch is not proof that a controlled SPA accepted
    // the prompt. ChatGPT, Grok, Qwen and Manus require a visible transition.
    let baseline = if verify_submission {
        Some(submission_snapshot(page, input_sel, &set.response_refs())?)
    } else {
        None
    };
    if verify_submission {
        let result = if provider == "manus" {
            // The same unique-editor gate must run atomically with the click.
            // A task dialog may become visible while the Send button settles.
            click_send_or_enter_checked_with_unique_composer(
                page,
                &sends,
                input_sel,
                5_000,
                Some(prompt),
                SendClickPolicy {
                    allow_untrusted_enter: false,
                    expected_provider: send_guard_provider,
                    unique_input_selectors: Some(&inputs),
                },
            )
            .await
        } else {
            click_send_or_enter_checked_with_policy(
                page,
                &sends,
                input_sel,
                5_000,
                Some(prompt),
                false,
                send_guard_provider,
            )
            .await
        };
        if let Err(error) = result {
            tracing::warn!(
                provider = provider,
                stage = "send_control",
                outcome = "unavailable_or_rejected",
                "provider composer diagnostic"
            );
            // ChatGPT paces a busy account with a "try again in N minutes"
            // notice above the composer and keeps Send unavailable (#2269).
            // Honour it as a provider block (long backoff, failover), never
            // retry into it every few seconds (#1873).
            if provider == "chatgpt" && chatgpt_composer_pacing_notice(page) {
                tracing::warn!(
                    provider = provider,
                    stage = "send_control",
                    outcome = "pacing_notice",
                    "provider composer diagnostic"
                );
                return Err(anyhow::Error::new(ProviderBlockedError::new(provider)));
            }
            return Err(error);
        }
    } else if matches!(provider, "perplexity" | "manus") {
        click_send_or_enter_checked_with_unique_composer(
            page,
            &sends,
            input_sel,
            5_000,
            Some(prompt),
            SendClickPolicy {
                // A lone Perplexity Ask/search editor is not evidence of
                // thread submission. Require the composer-scoped Send
                // control; synthetic Enter could submit a different form.
                allow_untrusted_enter: false,
                expected_provider: send_guard_provider,
                unique_input_selectors: Some(&inputs),
            },
        )
        .await?;
    } else {
        click_send_or_enter_checked_with_policy(
            page,
            &sends,
            input_sel,
            5_000,
            Some(prompt),
            true,
            send_guard_provider,
        )
        .await?;
    }
    if let Some(before) = baseline {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            drive_page(page, Duration::from_millis(150)).await;
            if submission_provider_for_url(&page.url()) != expected_submission_provider {
                check_session("browser", page)?;
                anyhow::bail!(
                    "provider left its chat origin before prompt submission was acknowledged"
                );
            }
            let after = submission_snapshot(page, input_sel, &set.response_refs())?;
            if submission_observed_for_adapter(provider, page, &before, &after, prompt)? {
                tracing::debug!(
                    provider = provider,
                    stage = "submission",
                    outcome = "acknowledged",
                    "provider composer diagnostic"
                );
                return Ok(());
            }
        }
        let error = ProviderSubmissionUnacknowledgedError;
        let structure = if provider == "chatgpt" {
            composer_structure_forensics(page, input_sel).unwrap_or_default()
        } else {
            String::new()
        };
        tracing::warn!(
            provider = provider,
            stage = error.phase().as_str(),
            outcome = "not_acknowledged",
            composer = structure.as_str(),
            "provider composer diagnostic"
        );
        return Err(anyhow::Error::new(error));
    }
    Ok(())
}

/// Capture only DOM transition signals; no prompt content is logged.
fn submission_snapshot(
    page: &Page,
    input_selector: &str,
    response_selectors: &[&str],
) -> anyhow::Result<SubmissionSnapshot> {
    let input = serde_json::to_string(input_selector)?;
    let input_expr = visible_input_query(&input);
    let draft = composer_draft_expression("el");
    let responses = serde_json::to_string(response_selectors)?;
    let nontransparent = nontransparent_ancestors_expression("node");
    let js = format!(
        r#"(() => {{
            const el = {input_expr};
            const value = el ? {draft} : null;
            const responses = {responses};
            const visible = node => {{
                try {{
                    return node.getClientRects().length > 0 &&
                        window.getComputedStyle(node).visibility !== "hidden" &&
                        {nontransparent} &&
                        !node.closest('[hidden], [inert], [aria-hidden="true"]') &&
                        !node.disabled && !node.matches(':disabled') &&
                        !node.closest('fieldset[disabled], [aria-disabled="true"]');
                }} catch (_) {{ return false; }}
            }};
            const nodes = new Set();
            for (const selector of responses) {{
                try {{ document.querySelectorAll(selector).forEach(node => {{ if (visible(node)) nodes.add(node); }}); }} catch (_) {{}}
            }}
            // Clear-on-click alone can happen when a controlled SPA drops an
            // unsubmitted draft. A newly rendered visible user turn, unlike
            // an empty composer, is positive evidence of application uptake.
            const userTurns = new Set();
            for (const selector of [
                '[data-message-author-role="user"]',
                '[data-testid="user-message"]',
                '[data-testid="message-user"]',
                '[data-turn="user"]',
                '[data-transcript-key^="user-message"]',
                '[data-user-message-bubble]',
                'h4[data-conversation-role="user"]'
            ]) {{
                try {{ document.querySelectorAll(selector).forEach(node => {{
                    if (visible(node)) userTurns.add(node);
                }}); }} catch (_) {{}}
            }}
            // Visible response nodes and actionable generation controls
            // are additional evidence of a submission transition.
            // A visually present but CSS pointer-inert Stop clone is not
            // positive evidence that THIS submitted prompt began generating.
            // Keep explicit first-party data-is-streaming state independent:
            // those markers may be noninteractive response containers.
            const actionableStop = button => {{
                if (!visible(button)) return false;
                try {{
                    for (let ancestor = button; ancestor; ancestor = ancestor.parentElement) {{
                        if (window.getComputedStyle(ancestor).pointerEvents === 'none') return false;
                    }}
                }} catch (_) {{ return false; }}
                return true;
            }};
            const streaming = Array.from(document.querySelectorAll('[data-is-streaming="true"]')).some(visible) ||
                Array.from(document.querySelectorAll("button")).some(button => actionableStop(button) &&
                    /^(stop|stop generating|stop generation|stop responding|stop response|stop answering)$/i.test(
                        (button.getAttribute("aria-label") || button.innerText || button.textContent || "").trim()
                    ));
            return {{ inputPresent: !!el, inputEmpty: value !== null && !value.trim(), responseCount: nodes.size,
                userTurnCount: userTurns.size, streaming }};
        }})()"#
    );
    let v = page.evaluate(&js);
    Ok(SubmissionSnapshot {
        input_present: v
            .get("inputPresent")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        input_empty: v
            .get("inputEmpty")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        // Obscura's JS bridge may represent integer DOM counts as JSON floats.
        // Failing to decode 1.0 hid a new assistant node and caused false
        // submission timeouts for controlled composers that retain their text.
        response_count: v
            .get("responseCount")
            .and_then(decode_dom_count)
            .unwrap_or(0),
        user_turn_count: v
            .get("userTurnCount")
            .and_then(decode_dom_count)
            .unwrap_or(0),
        streaming: v
            .get("streaming")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
    })
}

#[cfg(test)]
mod pointer_inert_submission_stop_tests {
    use super::{submission_observed_for_adapter, submission_snapshot};

    #[tokio::test]
    async fn css_inert_stop_clones_never_prove_a_fresh_submission() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="prompt">private test draft</textarea>
            <section id="stop-root">
                <button id="stop" aria-label="Stop generating" hidden>Stop</button>
            </section>
            <article><div class="answer">old reply</div></article>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let before = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(!before.streaming);

        page.evaluate(
            "document.querySelector('#stop').hidden=false; document.querySelector('#stop').style.pointerEvents='none'; document.querySelector('#prompt').value=''",
        );
        let disabled = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(
            !disabled.streaming,
            "pointer-inert Stop cannot signal fresh generation"
        );

        page.evaluate(
            "document.body.insertAdjacentHTML('beforeend', '<article><div class=answer>hydrated reply</div></article>')",
        );
        let hydrated = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(hydrated.response_count, before.response_count + 1);
        assert!(
            !submission_observed_for_adapter(
                "grok",
                &page,
                &before,
                &hydrated,
                "private test draft"
            )
            .unwrap(),
            "old response hydration and pointer-inert Stop must not acknowledge Send"
        );

        page.evaluate(
            "document.querySelector('#stop').style.pointerEvents='auto'; document.querySelector('#stop-root').style.pointerEvents='none'",
        );
        assert!(
            !submission_snapshot(&page, "#prompt", &[".answer"])
                .unwrap()
                .streaming,
            "inert ancestor blocks Stop despite child override"
        );
        // A fresh actionable Stop must be distinguishable from a stale
        // framework clone whose CSS/layout state was changed in place.
        page.evaluate(
            r#"(() => {
                const root = document.querySelector('#stop-root');
                root.style.pointerEvents = 'auto';
                root.innerHTML = '<button id="stop" aria-label="Stop generating">Stop</button>';
            })()"#,
        );
        let enabled_diagnostic = page.evaluate(
            r#"(() => {
                const button = document.querySelector('#stop');
                const root = document.querySelector('#stop-root');
                return {
                    rect: !!button?.getClientRects().length,
                    hidden: !!button?.hidden,
                    buttonPointer: getComputedStyle(button).pointerEvents,
                    rootPointer: getComputedStyle(root).pointerEvents
                };
            })()"#,
        );
        assert!(
            submission_snapshot(&page, "#prompt", &[".answer"])
                .unwrap()
                .streaming,
            "fresh actionable Stop remains supported; fixture CSS: {enabled_diagnostic:?}"
        );

        page.evaluate(
            "document.querySelector('#stop').hidden=true; document.querySelector('#stop-root').setAttribute('data-is-streaming','true')",
        );
        assert!(
            submission_snapshot(&page, "#prompt", &[".answer"])
                .unwrap()
                .streaming,
            "explicit streaming-state marker remains independent of Stop actionability"
        );
    }
}

/// For ChatGPT, Grok and the previously strict adapters, an assistant node count
/// increase plus an emptied composer can reflect SPA history hydration over
/// an unaccepted draft. Require a fresh prompt-bound user turn or a newly
/// activated generation indicator. Do not infer a completed new turn from
/// previously rendered assistant content alone.
fn submission_observed_for_adapter(
    provider: &str,
    page: &Page,
    before: &SubmissionSnapshot,
    after: &SubmissionSnapshot,
    prompt: &str,
) -> anyhow::Result<bool> {
    if matches!(provider, "chatgpt" | "qwen" | "grok" | "manus")
        && after.user_turn_count <= before.user_turn_count
        && !(after.streaming && !before.streaming)
    {
        return Ok(false);
    }
    submission_observed_for_prompt(page, before, after, prompt)
}

/// A new user-turn node may come from unrelated SPA history hydration. Only
/// accept a user-turn-only acknowledgement when the *last visible turn* shows
/// this prompt. The comparison stays in the page; no prompt text is returned
/// to the caller or written to logs. New answer/generation transitions retain
/// their separate acknowledgement paths.
fn submission_observed_for_prompt(
    page: &Page,
    before: &SubmissionSnapshot,
    after: &SubmissionSnapshot,
    prompt: &str,
) -> anyhow::Result<bool> {
    if !submission_accepted(before, after) {
        return Ok(false);
    }
    let response_transition =
        after.response_count > before.response_count || (after.streaming && !before.streaming);
    // An unrelated history turn can arrive alongside newly hydrated answer
    // nodes. When a new user turn exists, it must belong to this prompt even
    // if a response/generation transition was also observed.
    if after.user_turn_count <= before.user_turn_count {
        // History hydration can insert a visible assistant node while a
        // framework-controlled editor still holds the unsent draft. Without
        // a new user turn we need evidence the draft was consumed, or that
        // the provider entered *new* active generation. A response count
        // increase alone must not acknowledge an unrelated historical reply.
        let draft_consumed = !before.input_empty && (!after.input_present || after.input_empty);
        let generation_started = after.streaming && !before.streaming;
        return Ok(response_transition && (draft_consumed || generation_started));
    }
    let user_turn_transition = !before.input_empty && (!after.input_present || after.input_empty);
    if !user_turn_transition && !response_transition {
        return Ok(false);
    }
    let prompt_js = serde_json::to_string(prompt)?;
    let nontransparent = nontransparent_ancestors_expression("node");
    let matched = page.evaluate(&format!(
        r#"(() => {{
            const expected = {prompt_js};
            // Whitespace collapse can acknowledge a DIFFERENT prompt: a
            // multiline rich-text request is not the same as one line.
            // Only canonicalize transport CRLF/CR, preserving all other
            // intentional Unicode, spaces, indentation and line breaks.
            const canonical = text => (text || '').replace(/\r\n?/g, '\n');
            if (!expected || !expected.trim()) return false;
            const turns = Array.from(document.querySelectorAll(
                '[data-message-author-role="user"], [data-testid="user-message"], [data-testid="message-user"], [data-turn="user"], [data-transcript-key^="user-message"], [data-user-message-bubble], h4[data-conversation-role="user"]'
            )).filter(node => {{
                try {{
                    return node.getClientRects().length > 0 &&
                        window.getComputedStyle(node).visibility !== 'hidden' &&
                        {nontransparent} &&
                        !node.closest('[hidden], [inert], [aria-hidden="true"], [aria-disabled="true"]');
                }} catch (_) {{ return false; }}
            }});
            if (!turns.length) return false;
            const last = turns[turns.length - 1];
            // For a text-only turn, rendered innerText may collapse meaningful
            // newlines/spaces. Its actual text node preserves the submitted
            // prompt. For nested markup, require rendered text so invisible
            // child nodes cannot spoof a matching user turn.
            const hasNestedElements = !!last.querySelector('*');
            const actual = hasNestedElements
                ? (last.innerText || '')
                : (last.textContent || '');
            return canonical(actual) === canonical(expected);
        }})()"#
    ));
    Ok(matched.as_bool() == Some(true))
}

// The Obscura JS bridge can encode a whole DOM count as a JSON float.
fn decode_dom_count(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0 && *n < u64::MAX as f64 && n.fract() == 0.0)
            .map(|n| n as u64)
    })
}

#[derive(Debug, Clone, Copy)]
struct SubmissionSnapshot {
    input_present: bool,
    input_empty: bool,
    response_count: u64,
    user_turn_count: u64,
    streaming: bool,
}

fn submission_accepted(before: &SubmissionSnapshot, after: &SubmissionSnapshot) -> bool {
    // A cleared draft alone is not proof that the provider received a turn.
    // A newly visible user turn plus a cleared/unmounted composer is stronger
    // evidence than either transition in isolation.
    let user_turn_ack = after.user_turn_count > before.user_turn_count
        && !before.input_empty
        && (!after.input_present || after.input_empty);
    user_turn_ack
        || after.response_count > before.response_count
        || (after.streaming && !before.streaming)
}

#[cfg(test)]
mod strict_fresh_submission_ack_tests {
    use super::*;

    #[tokio::test]
    async fn old_answer_hydration_with_cleared_draft_is_not_submission() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <form><textarea id="prompt">first line
  second line</textarea></form>
            <article><div class="answer">old assistant answer</div></article>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let prompt = "first line\n  second line";
        let before = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(before.response_count, 1);
        assert_eq!(before.user_turn_count, 0);
        assert!(!before.input_empty);

        // The app may hydrate an old assistant turn and separately clear an
        // unaccepted controlled draft. Neither is proof Send was accepted.
        page.evaluate(
            r#"(() => {
            document.querySelector('#prompt').value = '';
            document.body.insertAdjacentHTML('beforeend',
                '<article><div class="answer">hydrated history</div></article>');
        })()"#,
        );
        let hydrated = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(hydrated.response_count, 2);
        assert!(hydrated.input_empty);
        for provider in ["grok", "chatgpt"] {
            assert!(
                !submission_observed_for_adapter(provider, &page, &before, &hydrated, prompt)
                    .unwrap(),
                "hydrated history cannot acknowledge {provider} Send"
            );
        }

        // Only a fresh visible prompt-bound user turn proves actual uptake.
        page.evaluate(
            r#"(() => {
            const turn = document.createElement('div');
            turn.id = 'new-user-turn';
            turn.setAttribute('data-testid', 'user-message');
            turn.textContent = 'first line\n  second line';
            document.body.appendChild(turn);
        })()"#,
        );
        let with_user = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(with_user.user_turn_count, 1);
        for provider in ["grok", "chatgpt"] {
            assert!(
                submission_observed_for_adapter(provider, &page, &before, &with_user, prompt)
                    .unwrap(),
                "matching exact multiline user turn acknowledges {provider} prompt"
            );
        }

        page.evaluate(
            "document.querySelector('#new-user-turn').textContent = 'wrong previous turn'",
        );
        let wrong_user = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        for provider in ["grok", "chatgpt"] {
            assert!(
                !submission_observed_for_adapter(provider, &page, &before, &wrong_user, prompt)
                    .unwrap(),
                "a different user turn cannot acknowledge {provider} prompt"
            );
        }
    }

    #[tokio::test]
    async fn only_fresh_not_inherited_stop_can_acknowledge_without_user_turn() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="prompt">some draft</textarea>
            <button id="stop" aria-label="Stop generating">Stop</button>
            <div class="answer">older answer</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let before_active = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(before_active.streaming);
        page.evaluate(
            r#"(() => {
            document.querySelector('#prompt').value = '';
            document.body.insertAdjacentHTML('beforeend',
                '<div class="answer">hydrated historic answer</div>');
        })()"#,
        );
        let inherited = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(inherited.streaming);
        for provider in ["grok", "chatgpt"] {
            assert!(
                !submission_observed_for_adapter(
                    provider,
                    &page,
                    &before_active,
                    &inherited,
                    "some draft"
                )
                .unwrap(),
                "preexisting Stop is not fresh {provider} generation"
            );
        }

        page.evaluate("document.querySelector('#stop').hidden = true");
        page.evaluate("document.querySelector('#prompt').value = 'some draft'");
        let before_inactive = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(!before_inactive.streaming);
        page.evaluate("document.querySelector('#stop').hidden = false");
        let freshly_active = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(freshly_active.streaming);
        for provider in ["grok", "chatgpt"] {
            assert!(
                submission_observed_for_adapter(
                    provider,
                    &page,
                    &before_inactive,
                    &freshly_active,
                    "some draft"
                )
                .unwrap(),
                "freshly active generation may acknowledge {provider} before a user turn"
            );
        }
    }
}

#[cfg(test)]
mod perplexity_enter_fallback_tests {
    use super::*;

    #[tokio::test]
    async fn a_lone_ask_search_editor_never_submits_via_synthetic_enter() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form id="search">
            <textarea id="ask" placeholder="Ask anything"></textarea>
            </form><script>
            window.enterCount = 0;
            document.querySelector('#ask').addEventListener('keydown', event => {
                if (event.key === 'Enter') window.enterCount++;
            });
            </script></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );
        let set = EffectiveSelectorSet {
            picker: vec![],
            input: vec!["#ask".to_owned()],
            send: vec!["button[aria-label='Submit']".to_owned()],
            response: vec![],
            new_chat: vec![],
        };
        let error = send_prompt("perplexity", &mut page, &set, "private fixture request")
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("synthetic Enter is not a supported submission path"),
            "an Ask/search editor with no explicit thread Send must fail closed"
        );
        assert_eq!(page.evaluate("window.enterCount").as_f64(), Some(0.0));
        assert_eq!(
            page.evaluate("document.querySelector('#ask').value")
                .as_str(),
            Some("private fixture request"),
            "no rejected draft is silently entered or lost"
        );
    }

    #[tokio::test]
    async fn one_actionable_perplexity_send_still_clicks_without_enter() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form id="thread">
            <textarea id="ask" placeholder="Ask follow-up"></textarea>
            <button type="button" aria-label="Submit" id="send"
              onclick="window.clickCount++">Send</button>
            </form><script>
            window.enterCount = 0; window.clickCount = 0;
            document.querySelector('#ask').addEventListener('keydown', event => {
                if (event.key === 'Enter') window.enterCount++;
            });
            </script></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );
        let set = EffectiveSelectorSet {
            picker: vec![],
            input: vec!["#ask".to_owned()],
            send: vec!["button[aria-label='Submit']".to_owned()],
            response: vec![],
            new_chat: vec![],
        };
        send_prompt("perplexity", &mut page, &set, "private fixture request")
            .await
            .expect("a unique actionable thread Send remains supported");
        assert_eq!(page.evaluate("window.clickCount").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("window.enterCount").as_f64(), Some(0.0));
    }
}

#[cfg(test)]
mod pre_send_retention_tests {
    #[tokio::test]
    async fn late_framework_clear_after_typing_does_not_click_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form>
            <textarea id="prompt"></textarea>
            <button id="send" type="button" onclick="window.sent=(window.sent||0)+1">Send</button>
            </form><script>
            document.querySelector('#prompt').addEventListener('input', () => {
                setTimeout(() => { document.querySelector('#prompt').value = ''; }, 220);
            });
            </script></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let overrides = crate::config::ProviderSelectorOverrides {
            input: Some(vec!["#prompt".to_owned()]),
            send: Some(vec!["#send".to_owned()]),
            ..Default::default()
        };
        let selectors = crate::providers::chatgpt::SELECTORS.effective(&overrides);
        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );
        let result = super::send_prompt("chatgpt", &mut page, &selectors, "user draft").await;
        assert!(result.is_err(), "a cleared draft must not be submitted");
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(0.0));
    }
}

#[cfg(test)]
mod composer_rejected_input_tests {
    use super::ProviderComposerInputRejectedError;

    #[tokio::test]
    async fn framework_draft_rejection_is_typed_and_contains_no_prompt() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><textarea id="prompt"></textarea>
            <script>
              document.querySelector('#prompt').addEventListener('input', () => {
                  document.querySelector('#prompt').value = '';
              });
            </script></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let error = super::human_type(&page, &["#prompt"], "private-message")
            .await
            .unwrap_err();
        assert!(error
            .downcast_ref::<ProviderComposerInputRejectedError>()
            .is_some());
        assert!(!error.to_string().contains("private-message"));
        assert_eq!(
            error.to_string(),
            "provider input did not retain the prompt after framework render"
        );
    }

    #[tokio::test]
    async fn synthetic_value_spoof_on_nested_contenteditable_never_authorizes_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <form>
              <div id="target" role="textbox" contenteditable="true"><p>Old draft</p></div>
              <button id="send" type="button" onclick="window.sendCount=(window.sendCount||0)+1">Send</button>
            </form>
            <div id="other" contenteditable="true">Unrelated draft</div>
            <div id="empty" contenteditable="true"></div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        page.evaluate(r#"document.querySelector('#target').value = 'private message';"#);
        assert_eq!(
            page.evaluate("document.querySelector('#target').value")
                .as_str(),
            Some("private message")
        );
        assert!(!super::composer_retains_prompt(&page, "#target", "private message").unwrap());
        page.evaluate("document.querySelector('#empty').value = 'private message'");
        let snapshot = super::submission_snapshot(&page, "#empty", &[".assistant"]).unwrap();
        assert!(
            snapshot.input_empty,
            "synthetic value on an empty contenteditable must not count as a real draft"
        );
        let rejected_click = super::click_send_or_enter_checked_with_policy(
            &mut page,
            &["#send"],
            "#target",
            250,
            Some("private message"),
            false,
            None,
        )
        .await;
        assert!(
            rejected_click.is_err(),
            "last-moment Send check must reject synthetic value"
        );
        assert_eq!(page.evaluate("window.sendCount || 0").as_f64(), Some(0.0));
        let error = super::human_type(&page, &["#target"], "private message")
            .await
            .unwrap_err();
        assert!(error
            .downcast_ref::<ProviderComposerInputRejectedError>()
            .is_some());
        assert!(!error.to_string().contains("private message"));
        assert_eq!(page.evaluate("window.sendCount || 0").as_f64(), Some(0.0));
        assert_eq!(
            page.evaluate("document.querySelector('#other').textContent")
                .as_str(),
            Some("Unrelated draft")
        );
    }

    #[test]
    fn read_only_draft_contract_never_uses_synthetic_value_for_contenteditable() {
        let expression = super::composer_draft_expression("input");
        assert!(expression.contains("input.tagName === 'TEXTAREA'"));
        assert!(expression.contains("input.tagName === 'INPUT'"));
        // Contenteditables are read through the visible-text reader, which
        // honors white-space instead of Obscura's collapsing innerText.
        assert!(expression.contains(include_str!("composer_text.js").trim()));
        assert!(expression.ends_with("(input))"));
        assert!(!expression.contains("'value' in"));
        assert!(!expression.contains("input.value : (input.value"));
    }

    #[tokio::test]
    async fn controlled_contenteditable_draft_with_disabled_send_is_not_submitted() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="prompt" contenteditable="true"></div>
            <button id="send" disabled>Send</button>
            <script>
                const editor = document.querySelector('#prompt');
                // The embedded browser's execCommand path may not fire an
                // input event. A controlled editor can also restore its
                // canonical empty document on a later framework render.
                setInterval(() => {
                    editor.textContent = '';
                    document.querySelector('#send').disabled = true;
                }, 10);
            </script></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        // The pinned embedded browser may retain a synthetic DOM draft even
        // when the controlled editor never enables submission. DOM retention
        // is not proof that the framework accepted the prompt.
        let error = super::human_type(&page, &["#prompt"], "private-message")
            .await
            .unwrap_err();
        assert!(error
            .downcast_ref::<ProviderComposerInputRejectedError>()
            .is_some());
        assert!(!error.to_string().contains("private-message"));
        assert_eq!(
            page.evaluate("document.querySelector('#send').disabled")
                .as_bool(),
            Some(true)
        );
        // The data: fixture is intentionally not a ChatGPT origin. Exercise
        // the strict ChatGPT/Grok send policy directly: send_prompt only
        // enables that policy on an authenticated provider route.
        let result = super::click_send_or_enter_checked_with_policy(
            &mut page,
            &["#send"],
            "#prompt",
            250,
            Some("private-message"),
            false,
            None,
        )
        .await;
        assert!(
            result.is_err(),
            "disabled Send must never acknowledge a prompt"
        );
        assert!(!result.unwrap_err().to_string().contains("private-message"));
    }
}

#[cfg(test)]
mod native_input_setter_tests {
    #[tokio::test]
    async fn html_input_composer_uses_native_value_setter_for_controlled_frameworks() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><input id='prompt' type='text'></body></html>")
            .await
            .unwrap();
        // Simulate a framework-installed own-property value setter. Direct
        // assignment can fool its value tracker into discarding a synthetic
        // input event; the native prototype setter must bypass that trap.
        page.evaluate(
            r#"(() => {
                const el = document.querySelector('#prompt');
                const native = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
                window.directWrites = 0;
                window.inputEvents = 0;
                Object.defineProperty(el, 'value', {
                    configurable: true,
                    get() { return native.get.call(this); },
                    set(value) {
                        window.directWrites++;
                        native.set.call(this, value);
                    }
                });
                // Some webviews do not support execCommand('insertText').
                Object.defineProperty(document, 'execCommand', {
                    configurable: true, value: () => false
                });
                el.addEventListener('input', () => {
                    window.inputEvents++;
                    window.lastInput = el.value;
                });
                return true;
            })()"#,
        );
        super::human_type(&page, &["#prompt"], "input draft")
            .await
            .unwrap();
        assert_eq!(
            page.evaluate("window.lastInput").as_str(),
            Some("input draft")
        );
        assert_eq!(page.evaluate("window.directWrites").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.inputEvents").as_f64(), Some(1.0));
    }
}

#[cfg(test)]
mod prompt_bound_submission_tests {
    use super::{
        submission_observed_for_adapter, submission_observed_for_prompt, submission_snapshot,
    };

    #[tokio::test]
    async fn unrelated_hydrated_turn_cannot_acknowledge_a_cleared_draft() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="prompt">fixture request</textarea>
            <div data-message-author-role="user">older turn</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let before = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        page.evaluate(
            r#"(() => {
                document.querySelector('#prompt').value = '';
                document.body.insertAdjacentHTML('beforeend',
                    '<div data-message-author-role="user">unrelated history load</div>');
                return true;
            })()"#,
        );
        let after = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(super::submission_accepted(&before, &after));
        assert!(
            !submission_observed_for_prompt(&page, &before, &after, "fixture request").unwrap()
        );

        // A matching latest visible user message is accepted only after the
        // composer transition and a new user turn.
        page.evaluate("document.body.lastElementChild.textContent = 'fixture request'");
        assert!(submission_observed_for_prompt(&page, &before, &after, "fixture request").unwrap());

        // An unrelated last visible message must defeat an older matching turn.
        page.evaluate(
            "document.body.insertAdjacentHTML('beforeend', '<div data-testid=\"user-message\">other request</div>')",
        );
        assert!(
            !submission_observed_for_prompt(&page, &before, &after, "fixture request").unwrap()
        );
    }

    #[tokio::test]
    async fn opacity_zero_turns_and_stop_clones_cannot_acknowledge_a_dropped_draft() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="prompt">original draft</textarea>
            <div data-message-author-role="user">earlier user turn</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let before = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(before.user_turn_count, 1);
        assert_eq!(before.response_count, 0);
        assert!(!before.streaming);

        page.evaluate(
            r#"(() => {
                document.querySelector('#prompt').value = '';
                // A SPA may retain opacity-zero transition shells after
                // a draft is dropped. Their user/assistant/Stop nodes cannot
                // certify application acceptance of the prompt.
                const wrapper = document.createElement('section');
                wrapper.id = 'ghost-wrapper';
                wrapper.style.opacity = '0';
                wrapper.innerHTML = '<div data-testid="user-message">request</div>' +
                    '<div class="answer">ghost answer</div>' +
                    '<button aria-label="Stop generating">Stop</button>';
                document.body.appendChild(wrapper);
                const selfGhost = document.createElement('div');
                selfGhost.setAttribute('data-testid', 'user-message');
                selfGhost.style.opacity = '0';
                selfGhost.textContent = 'request';
                document.body.appendChild(selfGhost);
            })()"#,
        );
        let ghosts_only = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(ghosts_only.user_turn_count, before.user_turn_count);
        assert_eq!(ghosts_only.response_count, before.response_count);
        assert!(
            !ghosts_only.streaming,
            "invisible Stop is not new generation"
        );
        assert!(!super::submission_accepted(&before, &ghosts_only));
        assert!(!submission_observed_for_prompt(&page, &before, &ghosts_only, "request").unwrap());

        page.evaluate(
            r#"(() => {
                const visibleTurn = document.createElement('div');
                visibleTurn.setAttribute('data-testid', 'user-message');
                visibleTurn.style.opacity = '0.5';
                visibleTurn.style.whiteSpace = 'pre-wrap';
                visibleTurn.textContent = 'request';
                document.body.appendChild(visibleTurn);
            })()"#,
        );
        let accepted = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(accepted.user_turn_count, before.user_turn_count + 1);
        assert!(!accepted.streaming);
        assert!(submission_observed_for_prompt(&page, &before, &accepted, "request").unwrap());

        // A newer invisible unrelated turn cannot hide the last *visible*
        // prompt-bound turn or make it look like a different request.
        page.evaluate(
            r#"(() => {
                const ghost = document.createElement('div');
                ghost.setAttribute('data-message-author-role', 'user');
                ghost.style.opacity = '0';
                ghost.textContent = 'different private request';
                document.body.appendChild(ghost);
            })()"#,
        );
        let after_trailing_ghost = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(
            after_trailing_ghost.user_turn_count,
            accepted.user_turn_count
        );
        assert!(
            submission_observed_for_prompt(&page, &before, &after_trailing_ghost, "request")
                .unwrap(),
            "the last nontransparent user turn is still the submitted request"
        );

        // Non-zero-opacity user turns remain visible and prevent accepting
        // an older match once a newer distinct turn actually appears.
        page.evaluate("document.body.lastElementChild.style.opacity = '0.5'");
        let newer_real_turn = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(
            newer_real_turn.user_turn_count,
            accepted.user_turn_count + 1
        );
        assert!(
            !submission_observed_for_prompt(&page, &before, &newer_real_turn, "request").unwrap()
        );
    }

    #[tokio::test]
    async fn user_turn_evidence_preserves_multiline_unicode_and_significant_spacing() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="prompt">original request</textarea>
            <div data-message-author-role="user">older turn</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let before = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        page.evaluate(
            r#"(() => {
                document.querySelector('#prompt').value = '';
                const turn = document.createElement('div');
                turn.setAttribute('data-message-author-role', 'user');
                // Preserve significant layout newlines as real visible text.
                turn.style.whiteSpace = 'pre-wrap';
                turn.textContent = 'line one line two';
                document.body.appendChild(turn);
            })()"#,
        );
        let after = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(after.user_turn_count > before.user_turn_count);
        assert!(
            !submission_observed_for_prompt(&page, &before, &after, "line one\nline two").unwrap()
        );

        // A framework-rendered actual multiline turn can acknowledge it.
        page.evaluate("document.body.lastElementChild.textContent = 'line one\\nline two'");
        assert!(
            submission_observed_for_prompt(&page, &before, &after, "line one\nline two").unwrap()
        );
        assert!(
            !submission_observed_for_prompt(&page, &before, &after, "line one line two").unwrap()
        );
        assert!(
            !submission_observed_for_prompt(&page, &before, &after, "line one  line two").unwrap()
        );
        assert!(
            !submission_observed_for_prompt(&page, &before, &after, "line one\n line two").unwrap()
        );

        // CRLF is only a transport line ending; the actual significant
        // newline, emoji and non-ASCII characters remain exact.
        page.evaluate("document.body.lastElementChild.textContent = '你好\\n\\nemoji ☃️'");
        assert!(
            submission_observed_for_prompt(&page, &before, &after, "你好\r\n\r\nemoji ☃️").unwrap()
        );
        assert!(!submission_observed_for_prompt(&page, &before, &after, "你好 emoji ☃️").unwrap());
        assert!(
            !submission_observed_for_prompt(&page, &before, &after, "你好\n\nemoji ☃").unwrap()
        );

        // Hidden nested text must never become a user-turn acknowledgement
        // simply because innerText is empty and textContent is populated.
        page.evaluate(
            "document.body.lastElementChild.innerHTML = '<span hidden>secret-hidden</span>'",
        );
        assert!(!submission_observed_for_prompt(&page, &before, &after, "secret-hidden").unwrap());
    }

    #[tokio::test]
    async fn an_unrelated_new_user_turn_blocks_even_a_new_response_node() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="prompt">expected prompt</textarea>
            <div data-message-author-role="user">old prompt</div>
            <div class="answer">old reply</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let before = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        page.evaluate(
            r#"(() => {
                document.querySelector('#prompt').value = '';
                document.body.insertAdjacentHTML('beforeend',
                    '<div data-message-author-role="user">unrelated hydration</div><div class="answer">hydrated response</div>');
                return true;
            })()"#,
        );
        let after = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(after.response_count > before.response_count);
        assert!(after.user_turn_count > before.user_turn_count);
        assert!(
            !submission_observed_for_prompt(&page, &before, &after, "expected prompt").unwrap()
        );
        page.evaluate(
            "document.querySelectorAll('[data-message-author-role=\"user\"]')[1].textContent = 'expected prompt'",
        );
        assert!(submission_observed_for_prompt(&page, &before, &after, "expected prompt").unwrap());
    }

    #[tokio::test]
    async fn hydrated_response_without_draft_consumption_cannot_acknowledge_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(
            "data:text/html,<html><body><textarea id='prompt'>draft</textarea></body></html>",
        )
        .await
        .unwrap();
        let before = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        // A background history load is not evidence that a click submitted
        // this unchanged draft, even when a new assistant DOM node appears.
        page.evaluate(
            "document.body.insertAdjacentHTML('beforeend', '<div class=\"answer\">old reply</div>')",
        );
        let hydrated = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(super::submission_accepted(&before, &hydrated));
        assert!(!submission_observed_for_prompt(&page, &before, &hydrated, "draft").unwrap());

        // If the composer clears in addition to a new response, the provider
        // has a second observable submission transition.
        page.evaluate("document.querySelector('#prompt').value = ''");
        let consumed = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(submission_observed_for_prompt(&page, &before, &consumed, "draft").unwrap());
    }

    #[tokio::test]
    async fn qwen_style_send_ack_rejects_unchanged_draft_and_history_hydration() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="qwen-prompt">fresh request</textarea>
            <div data-testid="user-message">old request</div>
            <div class="answer">old answer</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let before = submission_snapshot(&page, "#qwen-prompt", &[".answer"]).unwrap();
        assert!(
            !submission_observed_for_adapter("qwen", &page, &before, &before, "fresh request")
                .unwrap()
        );

        // History hydration while the draft remains cannot certify that an
        // unrelated completed answer belongs to the current request.
        page.evaluate(r#"document.body.insertAdjacentHTML('beforeend', '<div class="answer">hydrated old answer</div>')"#);
        let hydrated = submission_snapshot(&page, "#qwen-prompt", &[".answer"]).unwrap();
        assert!(!submission_observed_for_adapter(
            "qwen",
            &page,
            &before,
            &hydrated,
            "fresh request"
        )
        .unwrap());

        // Even if the composer drops its value while historical content
        // hydrates, Qwen has no prompt-correlated acceptance signal yet.
        page.evaluate("document.querySelector('#qwen-prompt').value = ''");
        let dropped = submission_snapshot(&page, "#qwen-prompt", &[".answer"]).unwrap();
        assert!(!submission_observed_for_adapter(
            "qwen",
            &page,
            &before,
            &dropped,
            "fresh request"
        )
        .unwrap());

        // A dropped draft and the wrong user's turn must not count as success.
        page.evaluate("document.querySelector('#qwen-prompt').value = ''");
        page.evaluate(r#"document.body.insertAdjacentHTML('beforeend', '<div data-testid="user-message">unrelated request</div>')"#);
        let unrelated = submission_snapshot(&page, "#qwen-prompt", &[".answer"]).unwrap();
        assert!(!submission_observed_for_adapter(
            "qwen",
            &page,
            &before,
            &unrelated,
            "fresh request"
        )
        .unwrap());
        page.evaluate("document.body.lastElementChild.textContent = 'fresh request'");
        assert!(submission_observed_for_adapter(
            "qwen",
            &page,
            &before,
            &unrelated,
            "fresh request"
        )
        .unwrap());
    }

    #[tokio::test]
    async fn manus_chat_ack_requires_current_prompt_not_history_hydration() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <textarea id="manus">fresh chat</textarea>
            <div class="answer">old output</div>
            <div data-testid="user-message">old turn</div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let before = submission_snapshot(&page, "#manus", &[".answer"]).unwrap();
        page.evaluate(r#"document.body.insertAdjacentHTML('beforeend', '<div class="answer">hydrated output</div>')"#);
        page.evaluate("document.querySelector('#manus').value = ''");
        let hydrated = submission_snapshot(&page, "#manus", &[".answer"]).unwrap();
        assert!(
            !submission_observed_for_adapter("manus", &page, &before, &hydrated, "fresh chat")
                .unwrap()
        );

        page.evaluate(r#"document.body.insertAdjacentHTML('beforeend', '<div data-testid="user-message">unrelated</div>')"#);
        let wrong = submission_snapshot(&page, "#manus", &[".answer"]).unwrap();
        assert!(
            !submission_observed_for_adapter("manus", &page, &before, &wrong, "fresh chat")
                .unwrap()
        );
        page.evaluate("document.body.lastElementChild.textContent = 'fresh chat'");
        assert!(
            submission_observed_for_adapter("manus", &page, &before, &wrong, "fresh chat").unwrap()
        );
    }

    #[tokio::test]
    async fn newly_started_generation_acknowledges_without_clearing_draft() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(
            "data:text/html,<html><body><textarea id='prompt'>draft</textarea></body></html>",
        )
        .await
        .unwrap();
        let before = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        page.evaluate(
            "document.body.insertAdjacentHTML('beforeend', '<button aria-label=\"Stop generating\">Stop</button>')",
        );
        let after = submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(after.streaming && !before.streaming);
        assert!(submission_observed_for_prompt(&page, &before, &after, "draft").unwrap());
    }
}

#[cfg(test)]
mod submission_transition_tests {
    use super::{submission_accepted, SubmissionSnapshot};

    #[test]
    fn dispatch_without_state_change_is_not_submission() {
        let before = SubmissionSnapshot {
            input_present: true,
            input_empty: false,
            response_count: 2,
            user_turn_count: 1,
            streaming: false,
        };
        assert!(!submission_accepted(&before, &before));
        assert!(!submission_accepted(
            &before,
            &SubmissionSnapshot {
                input_present: false,
                ..before
            }
        ));
        assert!(!submission_accepted(
            &before,
            &SubmissionSnapshot {
                input_empty: true,
                ..before
            }
        ));
        assert!(submission_accepted(
            &before,
            &SubmissionSnapshot {
                user_turn_count: 2,
                input_empty: true,
                ..before
            }
        ));
        assert!(submission_accepted(
            &before,
            &SubmissionSnapshot {
                response_count: 3,
                ..before
            }
        ));
        assert!(submission_accepted(
            &before,
            &SubmissionSnapshot {
                streaming: true,
                ..before
            }
        ));
    }

    #[tokio::test]
    async fn cleared_draft_without_new_visible_user_turn_does_not_acknowledge_submission() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form>
            <textarea id="prompt">draft</textarea>
            <button id="send" type="button" onclick="document.querySelector('#prompt').value=''">Send</button>
            <div data-message-author-role="user">previous turn</div>
        </form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let before = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(before.user_turn_count, 1);
        assert!(
            super::click_send_or_enter(&mut page, &["#send"], "#prompt", 400)
                .await
                .unwrap()
        );
        let cleared = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(cleared.input_empty);
        assert!(!super::submission_accepted(&before, &cleared));

        page.evaluate("document.body.insertAdjacentHTML('beforeend', '<div data-message-author-role=\\\"user\\\" hidden>new turn</div>')");
        let hidden = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(!super::submission_accepted(&before, &hidden));

        page.evaluate(
            "document.querySelector('[data-message-author-role=user][hidden]').hidden = false",
        );
        let accepted = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(accepted.user_turn_count, 2);
        assert!(super::submission_accepted(&before, &accepted));
    }

    #[tokio::test]
    async fn mobile_form_submission_is_acknowledged_by_new_response_node() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><form id='chat'><textarea id='mobile'>draft</textarea><button type='submit'>Send</button></form><script>document.querySelector('#chat').addEventListener('submit',function(e){e.preventDefault();const response=document.createElement('div');response.className='answer';response.textContent='OK';document.body.appendChild(response);});</script></body></html>")
            .await
            .unwrap();
        let before = super::submission_snapshot(&page, "#mobile", &[".answer"]).unwrap();
        assert_eq!(before.response_count, 0);
        assert!(!before.input_empty);
        assert!(
            super::click_send_or_enter(&mut page, &["button[type='submit']"], "#mobile", 400)
                .await
                .unwrap()
        );
        let after = super::submission_snapshot(&page, "#mobile", &[".answer"]).unwrap();
        assert_eq!(
            after.response_count, 1,
            "Obscura may decode DOM counts as 1.0"
        );
        assert!(!after.input_empty, "the fixture intentionally retains text");
        assert!(super::submission_accepted(&before, &after));
    }

    #[tokio::test]
    async fn selects_visible_enabled_send_when_earlier_matches_are_hidden_or_disabled() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form><textarea id="prompt">draft</textarea><button class="send" type="button" style="display:none" onclick="window.hiddenClicks=(window.hiddenClicks||0)+1">hidden</button><button class="send" type="button" disabled>disabled</button><button class="send" type="button" onclick="window.visibleClicks=(window.visibleClicks||0)+1">send</button></form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(
            super::click_send_or_enter(&mut page, &["button.send"], "#prompt", 400)
                .await
                .unwrap(),
            "a visible enabled send must be selected before Enter fallback"
        );
        assert_eq!(
            page.evaluate("window.hiddenClicks || 0").as_f64(),
            Some(0.0)
        );
        assert_eq!(
            page.evaluate("window.visibleClicks || 0").as_f64(),
            Some(1.0)
        );
    }

    #[tokio::test]
    async fn deeply_nested_composer_finds_form_send_without_synthetic_enter() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        // The send control is a sibling of eight nested editor wrappers.
        let wrappers = "<div>".repeat(8);
        let closers = "</div>".repeat(8);
        let html = format!(
            "<html><body><form><button type='button' id='send' onclick='window.sent=(window.sent||0)+1'>Send</button>{wrappers}<textarea id='prompt'>message</textarea>{closers}</form><script>window.entered=0;document.querySelector('#prompt').addEventListener('keydown',()=>window.entered++)</script></body></html>"
        );
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(
            super::click_send_or_enter(&mut page, &["#send"], "#prompt", 450)
                .await
                .unwrap(),
            "deep composer must click its actual send control"
        );
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("window.entered || 0").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn hidden_or_unrelated_stop_control_does_not_acknowledge_submission() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form><textarea id="prompt">draft</textarea><button id="stop" aria-label="Stop generating" style="display:none">Stop</button><button aria-label="Stop sharing">Stop sharing</button><span data-is-streaming="true" hidden></span></form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let baseline = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(!baseline.streaming);
        assert!(!baseline.input_empty);
        // Simulate the SPA inserting an unrelated Stop control after click:
        // without a new assistant node this must still not count as an ack.
        page.evaluate(
            "document.querySelector('[aria-label=\"Stop sharing\"]').setAttribute('data-test', 'unchanged')",
        );
        let unrelated = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(!super::submission_accepted(&baseline, &unrelated));

        // A genuinely visible generation Stop is an observable transition.
        page.evaluate("document.querySelector('#stop').style.display = 'block'");
        let active = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(active.streaming);
        assert!(super::submission_accepted(&baseline, &active));
    }

    #[tokio::test]
    async fn disabled_stop_cannot_acknowledge_unchanged_composer() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form>
            <textarea id="prompt">draft</textarea>
            <fieldset disabled><button id="stop" aria-label="Stop generating">Stop</button></fieldset>
            <span aria-disabled="true"><span data-is-streaming="true"></span></span>
        </form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let before = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(!before.streaming);
        page.evaluate("document.querySelector('fieldset').setAttribute('data-changed', 'yes')");
        let after = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(!super::submission_accepted(&before, &after));
        page.evaluate("document.querySelector('fieldset').disabled = false");
        let streaming = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(super::submission_accepted(&before, &streaming));
    }

    #[tokio::test]
    async fn hidden_response_node_does_not_acknowledge_an_unchanged_draft() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><textarea id="prompt">draft</textarea><div class="answer">old</div></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let before = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert_eq!(before.response_count, 1);
        page.evaluate("document.body.insertAdjacentHTML('beforeend', '<div class=\"answer\" hidden>old</div>')");
        let hidden = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(!super::submission_accepted(&before, &hidden));
        page.evaluate("document.querySelector('.answer[hidden]').hidden = false");
        let visible = super::submission_snapshot(&page, "#prompt", &[".answer"]).unwrap();
        assert!(super::submission_accepted(&before, &visible));
    }

    #[test]
    fn numeric_dom_counts_reject_nan_and_fractional_values() {
        assert_eq!(super::decode_dom_count(&serde_json::json!(3.0)), Some(3));
        assert_eq!(super::decode_dom_count(&serde_json::json!(3)), Some(3));
        assert_eq!(super::decode_dom_count(&serde_json::json!(3.25)), None);
        assert_eq!(super::decode_dom_count(&serde_json::json!(-1.0)), None);
        assert_eq!(super::decode_dom_count(&serde_json::json!("3")), None);
    }

    #[test]
    fn preexisting_streaming_is_not_new_acknowledgement() {
        let before = SubmissionSnapshot {
            input_present: true,
            input_empty: false,
            response_count: 1,
            user_turn_count: 0,
            streaming: true,
        };
        assert!(!submission_accepted(&before, &before));
    }
}

#[cfg(test)]
mod text_selector_tests {
    use super::text_selector_parts;

    #[tokio::test]
    async fn text_click_skips_hidden_and_disabled_send_controls() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <button hidden onclick="window.clicked='hidden'">Send</button>
            <button disabled onclick="window.clicked='disabled'">Send</button>
            <div aria-disabled="true"><button onclick="window.clicked='ancestor'">Send</button></div>
            <button id="valid" onclick="window.clicked='valid'">Send</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(super::click_text_selector(&page, "text:button=Send").unwrap());
        assert_eq!(page.evaluate("window.clicked").as_str(), Some("valid"));
        page.evaluate("document.querySelector('#valid').disabled = true");
        assert!(!super::click_text_selector(&page, "text:button=Send").unwrap());
    }

    #[tokio::test]
    async fn text_picker_skips_opacity_zero_self_ancestor_and_pointer_inert_clones() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <button style="opacity:0" onclick="window.picked='ghost-self'">Choose model</button>
            <section style="opacity:0">
                <button onclick="window.picked='ghost-parent'">Choose model</button>
            </section>
            <button style="pointer-events:none" onclick="window.picked='pointer-inert'">Choose model</button>
            <div style="pointer-events:none">
                <button onclick="window.picked='pointer-parent'">Choose model</button>
            </div>
            <button id="valid" style="opacity:0.5" onclick="window.picked='visible'">Choose model</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(
            super::click_text_selector(&page, "text:button=Choose model").unwrap(),
            "the translucent actionable picker must remain click-supported"
        );
        assert_eq!(page.evaluate("window.picked").as_str(), Some("visible"));
        page.evaluate(
            "(() => { window.picked = 'unchanged'; document.querySelector('#valid').style.pointerEvents='none'; })()",
        );
        assert!(
            !super::click_text_selector(&page, "text:button=Choose model").unwrap(),
            "only invisible and pointer-inert controls must not be clicked"
        );
        assert_eq!(page.evaluate("window.picked").as_str(), Some("unchanged"));
    }

    #[tokio::test]
    async fn css_picker_native_click_rejects_hidden_inert_and_transparent_first_matches() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <button id="hidden" hidden onclick="window.clicked='hidden'">Model</button>
            <button id="disabled" disabled onclick="window.clicked='disabled'">Model</button>
            <section style="opacity:0">
                <button id="ghost-parent" onclick="window.clicked='ghost-parent'">Model</button>
            </section>
            <button id="ghost-self" style="opacity:0" onclick="window.clicked='ghost-self'">Model</button>
            <div style="pointer-events:none">
                <button id="pointer-parent" onclick="window.clicked='pointer-parent'">Model</button>
            </div>
            <button id="pointer-self" style="pointer-events:none" onclick="window.clicked='pointer-self'">Model</button>
            <div inert><button id="inert" onclick="window.clicked='inert'">Model</button></div>
            <button id="valid" style="opacity:0.5" onclick="window.clicked='valid'">Model</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        for selector in [
            "#hidden",
            "#disabled",
            "#ghost-parent",
            "#ghost-self",
            "#pointer-parent",
            "#pointer-self",
            "#inert",
        ] {
            assert!(
                super::click_first(&page, &[selector]).is_err(),
                "nonactionable first CSS selector unexpectedly clicked: {selector}"
            );
            assert_eq!(page.evaluate("window.clicked || ''").as_str(), Some(""));
        }
        assert!(super::click_first(
            &page,
            &["#hidden", "#pointer-parent", "#ghost-self", "#valid"]
        )
        .is_ok());
        assert_eq!(page.evaluate("window.clicked").as_str(), Some("valid"));

        // The first matching CSS node must be actionable. Never silently
        // click a hidden first clone or pick an arbitrary later clone when
        // only one selector was configured.
        page.evaluate("window.clicked = ''");
        assert!(
            super::click_first(&page, &["button"]).is_err(),
            "an invisible first match must fail closed"
        );
        assert_eq!(page.evaluate("window.clicked").as_str(), Some(""));
        assert!(super::click_first(&page, &["#valid"]).is_ok());
        assert_eq!(page.evaluate("window.clicked").as_str(), Some("valid"));
    }

    #[test]
    fn selector_override_is_role_specific_and_preserves_defaults() {
        let base = &crate::providers::chatgpt::SELECTORS;
        let override_cfg = crate::config::ProviderSelectorOverrides {
            input: Some(vec!["textarea[data-test='new-composer']".into()]),
            ..Default::default()
        };
        let effective = base.effective(&override_cfg);
        assert_eq!(
            effective.input_refs(),
            vec!["textarea[data-test='new-composer']"]
        );
        assert_eq!(effective.send_refs(), base.send);
        assert_eq!(effective.response_refs(), base.response);
    }

    #[test]
    fn parses_internal_text_selector() {
        assert_eq!(
            text_selector_parts("text:button=Stop"),
            Some(("button", "Stop"))
        );
        assert_eq!(
            text_selector_parts("text:div=Mistral Large"),
            Some(("div", "Mistral Large"))
        );
    }

    #[test]
    fn rejects_empty_or_css_like_text_selector() {
        assert_eq!(text_selector_parts("text:button="), None);
        assert_eq!(text_selector_parts("text:=Stop"), None);
        assert_eq!(text_selector_parts(r#"button:has-text("Stop")"#), None);
        assert_eq!(text_selector_parts("button[aria-label*=Stop]"), None);
    }

    #[test]
    fn provider_selectors_do_not_use_playwright_only_text_pseudos() {
        let sets = [
            &crate::providers::qwen::SELECTORS,
            &crate::providers::metaai::SELECTORS,
            &crate::providers::claude::SELECTORS,
            &crate::providers::chatgpt::SELECTORS,
            &crate::providers::gemini::SELECTORS,
            &crate::providers::grok::SELECTORS,
            &crate::providers::mistral::SELECTORS,
            &crate::providers::perplexity::SELECTORS,
        ];
        for selectors in sets {
            for selector in selectors
                .picker
                .iter()
                .chain(selectors.input.iter())
                .chain(selectors.send.iter())
                .chain(selectors.response.iter())
            {
                assert!(
                    !selector.contains(":has-text("),
                    "{} still uses a Playwright-only selector",
                    selectors.url
                );
                assert!(
                    !matches!(
                        *selector,
                        "button[type=\"submit\"]"
                            | "button[type=\"submit\"]:has(svg)"
                            | "button:has(svg)"
                            | "button:has(mat-icon)"
                    ),
                    "{} still uses a generic send-button selector",
                    selectors.url
                );
            }
        }
    }
}

#[cfg(test)]
mod browser_event_loop_tests {
    #[tokio::test]
    async fn disabled_send_button_never_dispatches_enter() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><form><textarea id='prompt'></textarea><button id='send' disabled>Send</button></form><script>window.enterCount=0;document.querySelector('#prompt').addEventListener('keydown',()=>window.enterCount++)</script></body></html>")
            .await
            .unwrap();
        let result = super::click_send_or_enter(&mut page, &["#send"], "#prompt", 200).await;
        assert!(result.is_err());
        assert_eq!(page.evaluate("window.enterCount").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn inherited_disabled_send_control_is_not_clicked_or_bypassed_by_enter() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><form><textarea id='prompt'></textarea><fieldset disabled><button id='send' onclick='window.sent=(window.sent||0)+1'>Send</button></fieldset></form><script>window.enterCount=0;document.querySelector('#prompt').addEventListener('keydown',()=>window.enterCount++)</script></body></html>")
            .await
            .unwrap();
        assert!(
            super::click_send_or_enter(&mut page, &["#send"], "#prompt", 200)
                .await
                .is_err(),
            "a button in a disabled fieldset is not an actionable send control"
        );
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("window.enterCount").as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn hidden_duplicate_input_is_never_typed_or_used_for_send() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form><textarea class="prompt" style="display:none" onclick="window.hiddenClicks=(window.hiddenClicks||0)+1"></textarea><textarea class="prompt"></textarea><button id="send" type="button" onclick="window.sent=(window.sent||0)+1">Send</button></form></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        super::wait_for_selector(&mut page, &["textarea.prompt"], 500)
            .await
            .unwrap();
        super::human_type(&page, &["textarea.prompt"], "visible message")
            .await
            .unwrap();
        assert_eq!(
            page.evaluate(
                "Array.from(document.querySelectorAll('textarea.prompt')).map(el => el.value)"
            ),
            serde_json::json!(["", "visible message"])
        );
        let baseline = super::submission_snapshot(&page, "textarea.prompt", &[".answer"]).unwrap();
        assert!(
            !baseline.input_empty,
            "read the visible input, not the hidden autosizer"
        );
        assert!(
            super::click_send_or_enter(&mut page, &["#send"], "textarea.prompt", 500)
                .await
                .unwrap(),
            "send must use the visible input's enclosing form"
        );
        assert_eq!(page.evaluate("window.sent || 0").as_f64(), Some(1.0));
        assert_eq!(
            page.evaluate("window.hiddenClicks || 0").as_f64(),
            Some(0.0)
        );
    }

    #[tokio::test]
    async fn hidden_or_disabled_input_does_not_short_circuit_composer_wait() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><textarea id='hidden' hidden></textarea><textarea id='disabled' disabled></textarea></body></html>")
            .await
            .unwrap();
        assert!(
            super::wait_for_selector(&mut page, &["#hidden", "#disabled"], 200)
                .await
                .is_err(),
            "non-actionable inputs must not count as composer readiness"
        );
        page.evaluate("document.querySelector('#hidden').hidden = false");
        super::wait_for_selector(&mut page, &["#hidden", "#disabled"], 500)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delayed_composer_is_observed_by_selector_wait() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><script>globalThis.fixtureLoaded=true</script></body></html>")
            .await
            .unwrap();
        assert_eq!(
            page.evaluate("globalThis.fixtureLoaded"),
            serde_json::json!(true)
        );
        assert_eq!(page.evaluate("(() => { setTimeout(() => { const input = document.createElement('textarea'); input.setAttribute('id', 'delayed'); document.body.appendChild(input); }, 20); return true; })()"), serde_json::json!(true));
        super::wait_for_selector(&mut page, &["#delayed"], 600)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod idle_browser_wait_tests {
    #[tokio::test]
    async fn idle_browser_pump_retains_the_poll_grace_instead_of_busy_spinning() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<script>globalThis.ready=true</script>")
            .await
            .unwrap();
        let started = std::time::Instant::now();
        super::drive_page(&mut page, std::time::Duration::from_millis(100)).await;
        assert!(started.elapsed() >= std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
mod discovered_label_tests {
    #[test]
    fn a_model_keyword_in_later_ui_text_does_not_advertise_the_heading_as_a_model() {
        let labels = vec![
            "Where should we start?\nGemini".into(),
            "Gemini 2.0 Flash".into(),
        ];
        assert_eq!(
            super::matching_model_labels(labels, "gemini|flash").unwrap(),
            vec!["Gemini 2.0 Flash"]
        );
    }
}

// Offline DOM contract test: exercise the *actual adapter selectors* against
// synthetic fixtures, not just data-contract markers. These examples do not
// make any claim about the current authenticated provider websites.
#[cfg(test)]
mod provider_fixture_selector_tests {
    use super::SelectorSet;

    fn fixture_url(html: &str) -> String {
        let mut uri = String::from("data:text/html,");
        for byte in html.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                uri.push(char::from(byte));
            } else {
                use std::fmt::Write as _;
                write!(uri, "%{byte:02X}").expect("encoding fixture URL");
            }
        }
        uri
    }

    #[tokio::test]
    async fn every_provider_fixture_matches_registered_input_send_and_response_selectors() {
        let fixtures: &[(&str, &SelectorSet, &str, &str, &str)] = &[
            (
                "qwen",
                &crate::providers::qwen::SELECTORS,
                include_str!("../../tests/fixtures/qwen/idle.html"),
                include_str!("../../tests/fixtures/qwen/streaming.html"),
                include_str!("../../tests/fixtures/qwen/done.html"),
            ),
            (
                "metaai",
                &crate::providers::metaai::SELECTORS,
                include_str!("../../tests/fixtures/metaai/idle.html"),
                include_str!("../../tests/fixtures/metaai/streaming.html"),
                include_str!("../../tests/fixtures/metaai/done.html"),
            ),
            (
                "claude",
                &crate::providers::claude::SELECTORS,
                include_str!("../../tests/fixtures/claude/idle.html"),
                include_str!("../../tests/fixtures/claude/streaming.html"),
                include_str!("../../tests/fixtures/claude/done.html"),
            ),
            (
                "chatgpt",
                &crate::providers::chatgpt::SELECTORS,
                include_str!("../../tests/fixtures/chatgpt/idle.html"),
                include_str!("../../tests/fixtures/chatgpt/streaming.html"),
                include_str!("../../tests/fixtures/chatgpt/done.html"),
            ),
            (
                "gemini",
                &crate::providers::gemini::SELECTORS,
                include_str!("../../tests/fixtures/gemini/idle.html"),
                include_str!("../../tests/fixtures/gemini/streaming.html"),
                include_str!("../../tests/fixtures/gemini/done.html"),
            ),
            (
                "grok",
                &crate::providers::grok::SELECTORS,
                include_str!("../../tests/fixtures/grok/idle.html"),
                include_str!("../../tests/fixtures/grok/streaming.html"),
                include_str!("../../tests/fixtures/grok/done.html"),
            ),
            (
                "manus",
                &crate::providers::manus::SELECTORS,
                include_str!("../../tests/fixtures/manus/idle.html"),
                include_str!("../../tests/fixtures/manus/streaming.html"),
                include_str!("../../tests/fixtures/manus/done.html"),
            ),
            (
                "mistral",
                &crate::providers::mistral::SELECTORS,
                include_str!("../../tests/fixtures/mistral/idle.html"),
                include_str!("../../tests/fixtures/mistral/streaming.html"),
                include_str!("../../tests/fixtures/mistral/done.html"),
            ),
            (
                "perplexity",
                &crate::providers::perplexity::SELECTORS,
                include_str!("../../tests/fixtures/perplexity/idle.html"),
                include_str!("../../tests/fixtures/perplexity/streaming.html"),
                include_str!("../../tests/fixtures/perplexity/done.html"),
            ),
        ];
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        for (name, selectors, idle, streaming, done) in fixtures {
            for (state, html, expect_response) in [
                ("idle", *idle, false),
                ("streaming", *streaming, true),
                ("done", *done, true),
            ] {
                page.goto(&fixture_url(html)).await.unwrap();
                assert!(
                    selectors
                        .input
                        .iter()
                        .any(|selector| super::element_exists(&page, selector)),
                    "{name}/{state} has no matching registered input selector"
                );
                assert!(
                    selectors
                        .send
                        .iter()
                        .any(|selector| super::element_exists(&page, selector)),
                    "{name}/{state} has no matching registered send selector"
                );
                assert_eq!(
                    selectors
                        .response
                        .iter()
                        .any(|selector| super::element_exists(&page, selector)),
                    expect_response,
                    "{name}/{state} has unexpected response selector behavior"
                );
            }
        }
    }
}

#[cfg(test)]
mod visible_response_image_tests {
    use super::response_probe;

    const PIXEL_GIF: &str = "data:image/gif;base64,R0lGODlhAQABAAD/ACwAAAAAAQABAAACADs=";

    async fn probe(html: &str) -> super::ResponseProbe {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let document = format!("<html data-chat-gateway-test-fixture><body>{html}</body></html>");
        let encoded: String = document
            .bytes()
            .map(|byte| format!("%{byte:02X}"))
            .collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        response_probe(&page, &[".answer"], false)
    }

    #[tokio::test]
    async fn image_only_turn_is_detected_without_exposing_image_metadata() {
        let result = probe(&format!(
            r#"<article><div class="answer"><img alt="private synthetic alt" src="{PIXEL_GIF}" style="width:128px;height:128px"></div></article>"#
        ))
        .await;
        assert!(result.text.is_none());
        assert_eq!(result.image_count, 1);
        assert_eq!(result.populated_count, 1);
        let serialized = format!("{result:?}");
        assert!(!serialized.contains(PIXEL_GIF));
        assert!(!serialized.contains("private synthetic alt"));
    }

    #[tokio::test]
    async fn mixed_text_and_image_preserves_text_and_counts_image() {
        let result = probe(&format!(
            r#"<article><div class="answer"><p>synthetic visible explanation</p><img alt="private synthetic alt" src="{PIXEL_GIF}" style="width:128px;height:128px"></div></article>"#
        ))
        .await;
        assert_eq!(
            result.text.as_deref(),
            Some("synthetic visible explanation")
        );
        assert_eq!(result.image_count, 1);
    }

    #[tokio::test]
    async fn hidden_images_and_tiny_icons_are_not_output_images() {
        let result = probe(&format!(
            r#"<article><div class="answer"><img src="{PIXEL_GIF}" hidden style="width:128px;height:128px"><img src="{PIXEL_GIF}" style="width:16px;height:16px"></div></article>"#
        ))
        .await;
        assert!(result.text.is_none());
        assert_eq!(result.image_count, 0);
    }

    #[tokio::test]
    async fn visible_image_without_a_source_url_is_still_unsupported_output() {
        let result = probe(
            r#"<article><div class="answer"><img alt="synthetic image without source" style="width:128px;height:128px"></div></article>"#,
        )
        .await;
        assert!(result.text.is_none());
        assert_eq!(result.image_count, 1);
    }

    #[tokio::test]
    async fn prior_turn_image_cannot_be_borrowed_by_latest_text_turn() {
        let result = probe(&format!(
            r#"<article><div class="answer"><img src="{PIXEL_GIF}" style="width:128px;height:128px"></div></article><article><div class="answer">latest text response</div></article>"#
        ))
        .await;
        assert_eq!(result.text.as_deref(), Some("latest text response"));
        assert_eq!(result.image_count, 0);
    }
}

#[cfg(test)]
mod composer_reader_equivalence_tests {
    use obscura_core::Browser;

    #[tokio::test]
    async fn composer_readers_match_engine_inner_text_for_pre_wrap_drafts() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="editor" contenteditable="true" style="white-space: pre-wrap">  alpha<br>    beta<span style="display:none">SYNTHETIC-HIDDEN-CODE</span></div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let engine = page.evaluate("document.querySelector('#editor').innerText");
        let chatgpt = page.evaluate(&format!(
            "({})(document.querySelector('#editor'))",
            include_str!("composer_text.js")
        ));
        let metaai = page.evaluate(&format!(
            "({})(document.querySelector('#editor'))",
            include_str!("metaai_composer_text.js")
        ));

        assert_eq!(engine.as_str(), Some("  alpha\n    beta"));
        assert_eq!(
            chatgpt, engine,
            "ChatGPT composer reader must match engine rendering"
        );
        assert_eq!(
            metaai, engine,
            "Meta AI composer reader must match engine rendering"
        );
    }
}

#[cfg(test)]
mod composer_mismatch_summary_tests {
    use super::composer_mismatch_summary;

    #[tokio::test]
    async fn summary_names_typographic_substitutions_without_prompt_text() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        // An editor that applied a smart-quote rule and altered one letter.
        let html = "<html><body><div id=\"ed\" contenteditable=\"true\">say \u{201C}SECRETX-OK\u{201D}</div></body></html>";
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let summary = composer_mismatch_summary(&page, "#ed", "say \"SECRET1-OK\"")
            .unwrap()
            .unwrap();
        assert!(summary.contains("U+0022>U+201Cx1"), "{summary}");
        assert!(summary.contains("U+0022>U+201Dx1"), "{summary}");
        assert!(summary.contains("\"otherDiffs\":1"), "{summary}");
        assert!(summary.contains("\"firstDiff\":4"), "{summary}");
        for leaked in ["SECRET", "say", "-OK"] {
            assert!(
                !summary.contains(leaked),
                "summary leaked {leaked}: {summary}"
            );
        }
    }
}

#[cfg(test)]
mod chatgpt_stale_draft_tests {
    /// Models the live #1829 failure: an editor that keeps its own cursor
    /// (like ProseMirror), ignores a programmatic DOM range, and inserts a
    /// paste at that cursor unless its own select-all keymap ran first.
    const EDITOR: &str = r#"<html><body>
        <form data-chatgpt-composer>
          <div class="ProseMirror" contenteditable="true" role="textbox" style="white-space: pre-wrap"><p>STALE-DRAFT</p></div>
          <button aria-label="Send">Send</button>
        </form>
        <script>
          const editor = document.querySelector('.ProseMirror');
          let selectAll = false;
          editor.addEventListener('keydown', event => {
            const mac = /Mac|iP(hone|[oa]d)/.test(navigator.platform || '');
            if (event.key === 'a' && (mac ? event.metaKey : event.ctrlKey)) {
              selectAll = true;
              event.preventDefault();
            }
          });
          editor.addEventListener('paste', event => {
            event.preventDefault();
            const text = event.clipboardData.getData('text/plain');
            const p = document.createElement('p');
            p.textContent = text;
            if (selectAll) editor.replaceChildren(p);
            else editor.appendChild(p);
            selectAll = false;
          });
        </script>
      </body></html>"#;

    fn url(html: &str) -> String {
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        format!("data:text/html,{encoded}")
    }

    #[tokio::test]
    async fn paste_replaces_a_restored_stale_draft_instead_of_appending() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(&url(EDITOR)).await.unwrap();
        let editor =
            "form[data-chatgpt-composer] div.ProseMirror[contenteditable='true'][role='textbox']";
        super::human_type(&page, &[editor], "SYNTHETIC-FOLLOW-UP")
            .await
            .expect("stale draft must be replaced, not appended to");
        let text = page.evaluate("document.querySelector('.ProseMirror').textContent");
        assert_eq!(text.as_str(), Some("SYNTHETIC-FOLLOW-UP"));
    }

    #[tokio::test]
    async fn empty_editor_receives_no_synthetic_select_all() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = EDITOR.replace("<p>STALE-DRAFT</p>", "").replace(
            "selectAll = true;",
            "selectAll = true; window.sawSelectAll = true;",
        );
        page.goto(&url(&html)).await.unwrap();
        let editor =
            "form[data-chatgpt-composer] div.ProseMirror[contenteditable='true'][role='textbox']";
        super::human_type(&page, &[editor], "SYNTHETIC-FIRST")
            .await
            .unwrap();
        assert_eq!(
            page.evaluate("window.sawSelectAll === true").as_bool(),
            Some(false)
        );
    }
}

#[cfg(test)]
mod reply_control_forensics_tests {
    use super::response_probe;

    #[tokio::test]
    async fn unrecognized_turn_controls_are_reported_by_name_without_answer_text() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article data-message-author-role="assistant">
              <div class="markdown"><p>SYNTHETIC-ANSWER <button>inline-SECRET</button></p>
                <pre><button>Copy code</button><code>x</code></pre></div>
              <div><button aria-label="Rerun answer" data-testid="rerun-turn-action-button">R</button>
                   <button data-testid="share-turn-action">Share</button></div>
            </article></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let probe = response_probe(
            &page,
            &["[data-message-author-role='assistant'] .markdown"],
            false,
        );
        assert!(!probe.post_answer_affordance);
        let controls = probe.reply_controls.expect("controls reported");
        assert!(controls.contains("rerun-turn-action-button"), "{controls}");
        assert!(controls.contains("Rerun answer"), "{controls}");
        assert!(controls.contains("share-turn-action"), "{controls}");
        assert!(controls.contains("\"turnScope\":\"article\""), "{controls}");
        for leaked in ["SYNTHETIC-ANSWER", "inline-SECRET", "Copy code"] {
            assert!(!controls.contains(leaked), "leaked {leaked}: {controls}");
        }
    }

    #[tokio::test]
    async fn recognized_affordance_reports_no_controls() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <article data-message-author-role="assistant">
              <div class="markdown"><p>answer</p></div>
              <button aria-label="Copy response">C</button>
            </article></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let probe = response_probe(
            &page,
            &["[data-message-author-role='assistant'] .markdown"],
            false,
        );
        assert!(probe.post_answer_affordance);
        assert_eq!(probe.reply_controls, None);
    }
}

#[cfg(test)]
mod stream_reply_adoption_tests {
    use super::ResponseProbe;

    fn probe(dom: &str, stream: Option<(&str, &str)>) -> ResponseProbe {
        ResponseProbe {
            text: Some(dom.to_owned()),
            stream_reply: stream.map(|(id, text)| (id.to_owned(), text.to_owned())),
            ..ResponseProbe::default()
        }
    }

    #[test]
    fn a_new_responses_streamed_markdown_replaces_lossy_dom_text() {
        let mut current = probe(
            "Provider\nTransport",
            Some(("resp-2", "| Provider | Transport |")),
        );
        current.adopt_stream_reply(Some("resp-1"));
        assert_eq!(current.text.as_deref(), Some("| Provider | Transport |"));
        let mut first_turn = probe("dom", Some(("resp-1", "**md**")));
        first_turn.adopt_stream_reply(None);
        assert_eq!(first_turn.text.as_deref(), Some("**md**"));
    }

    #[test]
    fn a_completed_stream_reply_signals_done_only_for_a_new_turn() {
        let mut current = probe("dom", Some(("resp-2", "**md**")));
        current.stream_reply_done = true;
        current.adopt_stream_reply(Some("resp-1"));
        assert!(current.stream_done);
        let mut stale = probe("dom", Some(("resp-1", "old")));
        stale.stream_reply_done = true;
        stale.adopt_stream_reply(Some("resp-1"));
        assert!(!stale.stream_done);
    }

    #[test]
    fn the_previous_turns_streamed_reply_is_never_adopted() {
        let mut stale = probe("dom text", Some(("resp-1", "old reply")));
        stale.adopt_stream_reply(Some("resp-1"));
        assert_eq!(stale.text.as_deref(), Some("dom text"));
        let mut none = probe("dom text", None);
        none.adopt_stream_reply(Some("resp-1"));
        assert_eq!(none.text.as_deref(), Some("dom text"));
    }
}

#[cfg(test)]
mod response_structure_forensics_tests {
    #[tokio::test]
    async fn reply_structure_reports_counts_and_chains_without_text() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><div contenteditable=true>secret-draft</div><chat-turn class='turn done'><div class=answer data-test-id=reply-body><p>secret-reply</p></div></chat-turn><button>secret-label</button></body></html>")
            .await
            .unwrap();
        let summary =
            super::response_structure_forensics(&page, &["model-response", "chat-turn"]).unwrap();
        assert!(!summary.contains("secret"), "{summary}");
        let value: serde_json::Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(value["counts"][0][1], 0, "{summary}");
        assert_eq!(value["counts"][1][1], 1, "{summary}");
        let tail = value["tail"].as_array().unwrap();
        assert_eq!(tail.len(), 1, "{summary}");
        let chain = tail[0].as_str().unwrap();
        assert!(
            chain.starts_with(
                "len=12 p < div.answer[data-test-id=reply-body] < chat-turn.turn.done"
            ),
            "{summary}"
        );
    }
}

#[cfg(test)]
mod composer_structure_forensics_tests {
    #[tokio::test]
    async fn structure_summary_counts_links_without_text() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><form><div id=ed contenteditable=true><p>secret-a <a href='docs/x.md'><code>secret-link</code></a></p><p>secret-b</p></div></form></body></html>")
            .await
            .unwrap();
        let summary = super::composer_structure_forensics(&page, "#ed").unwrap();
        assert!(!summary.contains("secret"), "{summary}");
        let value: serde_json::Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(value["links"], 1);
        assert_eq!(value["linkChars"], 11);
        assert_eq!(value["paragraphs"], 2);
        assert_eq!(value["tags"]["code"], 1);
    }
}

#[cfg(test)]
mod inline_layout_cost_tests {
    /// CPU time consumed by the calling thread so far. Layout runs on the
    /// test's own thread, so this budget ignores time spent waiting for a
    /// core while the rest of the suite runs in parallel (#2273).
    fn thread_cpu_time() -> std::time::Duration {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid, writable timespec for the call's duration.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        assert_eq!(rc, 0, "clock_gettime(CLOCK_THREAD_CPUTIME_ID) failed");
        std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }

    /// Live #1864: one ChatGPT inline formatting context held ~900 inline
    /// owners, and line breaking scanned every boundary event against every
    /// owner box per line, so a full layout took ~15 s and the watchdog
    /// killed the send. 600 owners take ~1.3 s in a debug build with the
    /// vendored obscura-render fix and ~50 s without it. The budget is
    /// thread CPU time, not wall-clock time, so a loaded machine running the
    /// full suite does not fail it (#2273).
    #[tokio::test]
    async fn many_inline_owners_in_one_paragraph_lay_out_quickly() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><p id=p style='width:320px'></p></body></html>")
            .await
            .unwrap();
        page.evaluate(
            "(() => { const p = document.getElementById('p'); \
             for (let i = 0; i < 600; i++) { const s = document.createElement('span'); \
             s.textContent = 'word' + i + ' '; p.appendChild(s); } return 1; })()",
        );
        let started = thread_cpu_time();
        let height = page.evaluate("document.getElementById('p').getBoundingClientRect().height");
        let elapsed = thread_cpu_time().saturating_sub(started);
        assert!(height.as_f64().unwrap_or(0.0) > 100.0, "{height}");
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "inline layout of 600 owners took {elapsed:?} of thread CPU time"
        );
    }
}

#[cfg(test)]
mod unlabelled_fence_tests {
    use super::has_unlabelled_code_fence;

    #[test]
    fn detects_only_opening_fences_without_a_language() {
        assert!(has_unlabelled_code_fence(
            "Python\n\n```\ndef g(): pass\n```"
        ));
        assert!(!has_unlabelled_code_fence("```python\ndef g(): pass\n```"));
        assert!(!has_unlabelled_code_fence("no code here"));
    }
}

#[cfg(test)]
mod composer_wait_page_state_tests {
    #[tokio::test]
    async fn page_state_reports_counts_and_first_path_segment_only() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form><input type="email" value="private@example.com"><input type="password"></form><p>private text</p></body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let state = page.evaluate(super::COMPOSER_WAIT_PAGE_STATE_JS);
        assert_eq!(state["password_inputs"].as_f64(), Some(1.0), "{state}");
        assert_eq!(state["email_inputs"].as_f64(), Some(1.0), "{state}");
        assert_eq!(state["textareas"].as_f64(), Some(0.0), "{state}");
        let text = state.to_string();
        assert!(!text.contains("private"), "{text}");
    }
}
