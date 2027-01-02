pub mod chatgpt;
pub mod claude;
pub mod common;
pub mod gemini;
pub mod grok;
pub mod lumo;
pub mod manus;
pub mod metaai;
pub mod mistral;
pub mod perplexity;
pub mod qwen;

use crate::chat_backend::multimodal::Modality;
use crate::config::{AppConfig, ProviderConfig};
use anyhow::Result;
use async_trait::async_trait;
use obscura_core::Page;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// One streamed piece of a provider response.
#[derive(Debug, Clone)]
pub struct ProviderChunk {
    pub content: String,
    pub done: bool,
    /// On the terminal chunk: calls the provider made to its own tools
    /// during the attempt (#1984). Zero otherwise.
    pub provider_tool_calls: u32,
}

/// Browser-side challenge signal. Keep a typed error all the way through
/// the backend mapping rather than classifying provider-controlled text.
#[derive(Debug)]
pub struct ProviderChallengeError {
    provider: String,
}

impl ProviderChallengeError {
    pub fn new(provider: &str) -> Self {
        Self {
            provider: provider.to_owned(),
        }
    }
}

impl std::fmt::Display for ProviderChallengeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "provider '{}' disabled after challenge page detection; manual review required",
            self.provider
        )
    }
}

impl std::error::Error for ProviderChallengeError {}

fn provider_challenge_error(provider: &str) -> anyhow::Error {
    anyhow::Error::new(ProviderChallengeError::new(provider))
}

/// Typed auth failure for a redirect observed during prompt dispatch or
/// response polling. Only the structured URL classifier may make this
/// determination; query text and chat content are not authentication proof.
fn login_redirect_error(provider: &str, url: &str) -> Option<anyhow::Error> {
    common::login_url_matches_provider(provider, url)
        .then(|| anyhow::Error::new(crate::browser::pool::ProviderSessionExpiredError))
}

/// Both the periodic and final completion samples must classify a new
/// first-party authentication redirect. A stable old SPA reply may otherwise
/// survive in the same origin while the route changes to /auth/login.
fn probe_login_redirect_error(
    provider: &str,
    probe: &common::ResponseProbe,
) -> Option<anyhow::Error> {
    login_redirect_error(provider, &probe.url)
}

/// Primary selectors for an adapter (diagnostics + readiness reporting).
// Selector metadata is retained for upcoming adapter contract/readiness diagnostics.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct AdapterSelectors {
    pub input_selector: String,
    pub send_button: String,
    pub response_container: String,
    pub model_picker: String,
}

/// The 10 supported providers (v2's enum, kept in providers:: where the
/// adapters live; browser::pool re-exports it).
#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug)]
pub enum Provider {
    Qwen,
    MetaAI,
    Claude,
    ChatGPT,
    Gemini,
    Grok,
    Manus,
    Mistral,
    Perplexity,
    Lumo,
}

impl Provider {
    pub fn name(&self) -> &'static str {
        ADAPTERS
            .iter()
            .find(|spec| spec.provider == *self)
            .map(|spec| spec.id)
            .expect("every Provider variant must have an adapter catalog row")
    }

    pub fn from_name(name: &str) -> Option<Provider> {
        ADAPTERS
            .iter()
            .find(|spec| spec.id == name)
            .map(|spec| spec.provider)
    }

    pub fn login_url(&self) -> &'static str {
        ADAPTERS
            .iter()
            .find(|spec| spec.provider == *self)
            .map(|spec| spec.url)
            .expect("every Provider variant must have an adapter catalog row")
    }

    pub fn all() -> Vec<Provider> {
        ADAPTERS.iter().map(|spec| spec.provider).collect()
    }
}

/// Provider adapter contract. `?Send` because adapters run on the
/// browser thread (see browser::pool) where obscura pages live.
#[async_trait(?Send)]
pub trait SiteAdapter: Send + Sync {
    fn name(&self) -> &str;
    // Kept in the adapter contract for provider catalog diagnostics.
    #[allow(dead_code)]
    fn aliases(&self) -> &[String];
    /// Perplexity answers carry [1][2] citation markers; strip them.
    fn strip_citations(&self) -> bool {
        false
    }

    /// Discover models without sending a message - reads the picker.
    async fn discover_models(&self, page: &mut Page) -> Result<Vec<String>>;

    /// Model-picker trigger→option pairs (Go's modelSelectors data).
    /// Default: none — selection no-ops, which is Rust v1 behavior.
    // Picker metadata is consumed by providers that implement UI model selection.
    #[allow(dead_code)]
    fn model_pairs(&self) -> &[(&str, &str)] {
        &[]
    }

    /// Select a model in the provider UI before typing. Default: no-op
    /// (Rust v1 behavior — no selection). Providers with pair data
    /// delegate to common::select_model; failure fails the attempt so
    /// the router can try the next provider.
    async fn select_model(&self, _page: &mut Page, _model: &str) -> Result<()> {
        Ok(())
    }

    /// Wait for the input, type the prompt, click send.
    async fn send_prompt(&self, page: &mut Page, prompt: &str) -> Result<()>;

    /// Current full text of the (last) response, if present.
    fn response_text(&self, page: &Page) -> Option<String>;

    /// Fetch text, node count, and streaming state in one page evaluation.
    fn response_probe(&self, page: &Page, check_body_challenge: bool) -> common::ResponseProbe {
        common::response_probe(
            page,
            &self.effective_selectors().response_refs(),
            check_body_challenge,
        )
    }

    /// Completion strategy selected by this provider's adapter catalog row.
    fn done_signal(&self) -> DoneSignal {
        ADAPTERS
            .iter()
            .find(|spec| spec.id == self.name())
            .map(|spec| spec.done)
            .unwrap_or(DoneSignal::StableResponseText)
    }

    /// Best-effort cancellation when the HTTP consumer disconnects.
    /// Providers with a Stop control use the shared selector; adapters may
    /// override this method when their UI needs a different action.
    fn cancel_generation(&self, page: &Page) {
        // A reused SPA can retain hidden/disabled Stop buttons, and may also
        // show unrelated controls such as "Stop sharing". Clicking the first
        // DOM match is not a reliable generation cancellation.
        // The provider-origin check and the Stop click must run within
        // one DOM evaluation, not a Rust URL read followed by a later click.
        let route_guard = match common::provider_origin_guard_js(Some(self.name())) {
            Ok(guard) => guard,
            Err(_) => return,
        };
        // Test-only escape hatch for explicitly tagged offline data fixtures;
        // the production build always requires the strict HTTPS origin.
        #[cfg(test)]
        let route_guard = format!(
            "if (!(location.protocol === 'data:' && document.documentElement.hasAttribute('data-chat-gateway-test-fixture'))) {{ {route_guard} }}"
        );
        let js = r#"(() => {
                __CG_EXPECTED_PROVIDER_ORIGIN_GUARD__
                for (const button of document.querySelectorAll('button, [role="button"]')) {
                    const label = (button.getAttribute("aria-label") || button.innerText || button.textContent || "").trim();
                    if (!/^(stop|stop generating|stop generation|stop responding|stop response|stop answering)$/i.test(label)) continue;
                    try {
                        if (!button.getClientRects().length ||
                            window.getComputedStyle(button).visibility === "hidden" ||
                            button.closest('[hidden], [inert], [aria-hidden="true"]') ||
                            button.disabled || button.matches(':disabled') ||
                            button.closest('fieldset[disabled], [aria-disabled="true"]')) continue;
                        // A hidden CSS or pointer-inert previous-turn Stop
                        // clone may still receive programmatic click(), then
                        // shadow the real action later in document order.
                        let actionable = true;
                        for (let ancestor = button; ancestor; ancestor = ancestor.parentElement) {
                            const style = window.getComputedStyle(ancestor);
                            if (style.pointerEvents === "none" || Number(style.opacity) === 0) {
                                actionable = false;
                                break;
                            }
                        }
                        if (!actionable) continue;
                        button.click();
                        return true;
                    } catch (_) {}
                }
                return false;
            })()"#
            .replace("__CG_EXPECTED_PROVIDER_ORIGIN_GUARD__", &route_guard);
        let _ = page.evaluate(&js);
    }

    fn selectors(&self) -> AdapterSelectors;

    /// Retained compatibility hook for adapter-specific built-in selector
    /// metadata. Runtime readiness and --test-adapter use effective_selectors
    /// so configuration overrides are never bypassed.
    #[allow(dead_code)]
    fn selector_set(&self) -> &common::SelectorSet;
    fn effective_selectors(&self) -> common::EffectiveSelectorSet;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamSignal {
    SharedStopControl,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoneSignal {
    /// Require the conservative idle grace after response text stabilizes.
    StableResponseText,
    /// If a generation indicator was observed, a stable disappearance is an
    /// explicit completion signal; otherwise use the conservative fallback.
    StopControlDisappeared,
}
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadSupport {
    UrlAddressable,
    SidebarClick,
    None,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypingStrategy {
    SharedComposer,
}

/// Whether a provider was shown to follow the client tool protocol. Unknown
/// is not support: it is never inferred from another provider or from
/// scripted tests, only from recorded live turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilitySupport {
    Supported,
    Unknown,
}

/// Client tool support of an adapter with the evidence for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientToolSupport {
    pub support: CapabilitySupport,
    /// Date and issue of the live evidence, or why there is none.
    pub evidence: &'static str,
}

impl ClientToolSupport {
    const UNVERIFIED: Self = Self {
        support: CapabilitySupport::Unknown,
        evidence: "no live tool-call evidence",
    };
}

/// Capabilities of a provider as `/v1/models` reports them.
pub(crate) fn capabilities_json(provider: &str) -> Option<serde_json::Value> {
    let spec = ADAPTERS.iter().find(|spec| spec.id == provider)?;
    let names = |modalities: &[Modality]| {
        modalities
            .iter()
            .map(|modality| format!("{modality:?}").to_ascii_lowercase())
            .collect::<Vec<_>>()
    };
    Some(serde_json::json!({
        "client_tools": match spec.client_tools.support {
            CapabilitySupport::Supported => "supported",
            CapabilitySupport::Unknown => "unknown",
        },
        "client_tools_evidence": spec.client_tools.evidence,
        "input": names(spec.input_modalities),
        "output": names(spec.output_modalities),
    }))
}

type AdapterFactory = fn(ProviderConfig) -> Arc<dyn SiteAdapter>;

#[allow(dead_code)]
pub struct AdapterSpec {
    pub provider: Provider,
    pub id: &'static str,
    pub url: &'static str,
    pub selectors: &'static common::SelectorSet,
    pub model_pairs: &'static [(&'static str, &'static str)],
    pub strip_citations: bool,
    pub streaming: StreamSignal,
    pub done: DoneSignal,
    pub threads: ThreadSupport,
    pub input_modalities: &'static [Modality],
    pub output_modalities: &'static [Modality],
    pub client_tools: ClientToolSupport,
    pub typing: TypingStrategy,
    factory: AdapterFactory,
}

#[derive(Clone, Copy)]
struct AdapterContract {
    strip_citations: bool,
    done: DoneSignal,
    threads: ThreadSupport,
    input_modalities: &'static [Modality],
    output_modalities: &'static [Modality],
    client_tools: ClientToolSupport,
}

const fn adapter_spec(
    provider: Provider,
    id: &'static str,
    selectors: &'static common::SelectorSet,
    contract: AdapterContract,
    factory: AdapterFactory,
) -> AdapterSpec {
    AdapterSpec {
        provider,
        id,
        url: selectors.url,
        selectors,
        model_pairs: selectors.model_pairs,
        strip_citations: contract.strip_citations,
        streaming: StreamSignal::SharedStopControl,
        done: contract.done,
        threads: contract.threads,
        input_modalities: contract.input_modalities,
        output_modalities: contract.output_modalities,
        client_tools: contract.client_tools,
        typing: TypingStrategy::SharedComposer,
        factory,
    }
}

pub const ADAPTERS: &[AdapterSpec] = &[
    adapter_spec(
        Provider::Qwen,
        "qwen",
        &qwen::SELECTORS,
        AdapterContract {
            strip_citations: false,
            done: DoneSignal::StableResponseText,
            threads: ThreadSupport::None,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport::UNVERIFIED,
        },
        |cfg| Arc::new(qwen::QwenAdapter { cfg }),
    ),
    adapter_spec(
        Provider::MetaAI,
        "metaai",
        &metaai::SELECTORS,
        AdapterContract {
            strip_citations: false,
            done: DoneSignal::StableResponseText,
            threads: ThreadSupport::SidebarClick,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport {
                support: CapabilitySupport::Unknown,
                evidence: "one small live call 2026-12-18; refuses agent-sized prompts (#1873)",
            },
        },
        |cfg| Arc::new(metaai::MetaAIAdapter { cfg }),
    ),
    adapter_spec(
        Provider::Claude,
        "claude",
        &claude::SELECTORS,
        AdapterContract {
            strip_citations: false,
            done: DoneSignal::StopControlDisappeared,
            threads: ThreadSupport::UrlAddressable,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport::UNVERIFIED,
        },
        |cfg| Arc::new(claude::ClaudeAdapter { cfg }),
    ),
    adapter_spec(
        Provider::ChatGPT,
        "chatgpt",
        &chatgpt::SELECTORS,
        AdapterContract {
            strip_citations: false,
            done: DoneSignal::StopControlDisappeared,
            threads: ThreadSupport::UrlAddressable,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport {
                support: CapabilitySupport::Supported,
                evidence: "live OpenCode tool loops 2026-12-18, account default model (#1984)",
            },
        },
        |cfg| Arc::new(chatgpt::ChatGPTAdapter { cfg }),
    ),
    adapter_spec(
        Provider::Gemini,
        "gemini",
        &gemini::SELECTORS,
        AdapterContract {
            strip_citations: false,
            done: DoneSignal::StableResponseText,
            threads: ThreadSupport::None,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport::UNVERIFIED,
        },
        |cfg| Arc::new(gemini::GeminiAdapter { cfg }),
    ),
    adapter_spec(
        Provider::Grok,
        "grok",
        &grok::SELECTORS,
        AdapterContract {
            strip_citations: false,
            done: DoneSignal::StableResponseText,
            threads: ThreadSupport::None,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport::UNVERIFIED,
        },
        |cfg| Arc::new(grok::GrokAdapter { cfg }),
    ),
    adapter_spec(
        Provider::Manus,
        "manus",
        &manus::SELECTORS,
        AdapterContract {
            strip_citations: false,
            done: DoneSignal::StableResponseText,
            threads: ThreadSupport::None,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport::UNVERIFIED,
        },
        |cfg| Arc::new(manus::ManusAdapter { cfg }),
    ),
    adapter_spec(
        Provider::Mistral,
        "mistral",
        &mistral::SELECTORS,
        AdapterContract {
            strip_citations: false,
            done: DoneSignal::StableResponseText,
            threads: ThreadSupport::None,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport::UNVERIFIED,
        },
        |cfg| Arc::new(mistral::MistralAdapter { cfg }),
    ),
    adapter_spec(
        Provider::Perplexity,
        "perplexity",
        &perplexity::SELECTORS,
        AdapterContract {
            strip_citations: true,
            done: DoneSignal::StableResponseText,
            threads: ThreadSupport::None,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport::UNVERIFIED,
        },
        |cfg| Arc::new(perplexity::PerplexityAdapter { cfg }),
    ),
    adapter_spec(
        Provider::Lumo,
        "lumo",
        &lumo::SELECTORS,
        AdapterContract {
            strip_citations: false,
            done: DoneSignal::StableResponseText,
            threads: ThreadSupport::None,
            input_modalities: &[Modality::Text],
            output_modalities: &[Modality::Text],
            client_tools: ClientToolSupport::UNVERIFIED,
        },
        |cfg| Arc::new(lumo::LumoAdapter { cfg }),
    ),
];

/// Whether an adapter can safely resume a conversation by navigating to a
/// provider-owned thread URL. Sidebar-driven adapters must use replay until
/// their thread-selection behavior is implemented and fixture-tested.
/// Largest prompt, in bytes, ChatGPT's page takes in reasonable time. Its
/// editor measures the whole draft again after every paste, so entering the
/// text took 5.5 s for 15 KB, 80 s for 64 KB, and 96 KB never got an answer
/// within 280 s (#2031, #1918). Meta AI answered 125 KB in 26 s.
const CHATGPT_PROMPT_COMFORT_BYTES: usize = 32_000;

/// Put providers that are slow to take a prompt of this size behind the
/// others, keeping both orders. They still serve it when nobody else can.
/// Returns the moved providers.
pub(crate) fn prefer_for_prompt_size(
    prompt_bytes: usize,
    candidates: &mut Vec<String>,
) -> Vec<String> {
    if prompt_bytes <= CHATGPT_PROMPT_COMFORT_BYTES {
        return Vec::new();
    }
    let (slow, others): (Vec<String>, Vec<String>) = candidates
        .drain(..)
        .partition(|provider| provider == Provider::ChatGPT.name());
    let moved = if others.is_empty() {
        Vec::new()
    } else {
        slow.clone()
    };
    candidates.extend(others);
    candidates.extend(slow);
    moved
}

pub fn supports_url_addressable_threads(provider: Provider) -> bool {
    ADAPTERS
        .iter()
        .find(|spec| spec.provider == provider)
        .is_some_and(|spec| spec.threads == ThreadSupport::UrlAddressable)
}

fn adapter_for(provider: Provider, cfg: ProviderConfig) -> Arc<dyn SiteAdapter> {
    let spec = ADAPTERS
        .iter()
        .find(|spec| spec.provider == provider)
        .expect("every Provider variant must have an adapter catalog row");
    (spec.factory)(cfg)
}

/// Registry of adapters for the enabled, known providers in the config.
pub fn build_registry(cfg: &AppConfig) -> HashMap<Provider, Arc<dyn SiteAdapter>> {
    let mut map = HashMap::new();
    for p in &cfg.providers {
        if !p.enabled {
            continue;
        }
        if let Some(provider) = Provider::from_name(&p.name) {
            map.insert(provider, adapter_for(provider, p.clone()));
        }
    }
    map
}

#[derive(Debug, PartialEq, Eq)]
enum DeltaObservation {
    NoText,
    WaitingForNewResponse,
    InvalidBoundary,
    Delta(String),
    Stable,
}

/// Split rendered text into sealed blocks and the trailing still-rendering/// block. A block ends at a blank line; only sealed blocks are ever
/// emitted. Providers re-render markdown in place while streaming (a closing
/// `**` turns literal asterisks into bold, a ``` fence becomes a code
/// block), and those rewrites land in the block still being written.
/// Holding it back keeps the emitted prefix append-only by construction.
/// Minimum gap between provider keepalives. Changed page text with nothing
/// safe to emit still proves generation is ongoing; an empty not-done chunk
/// carries that activity to the gateway stall cutoff without yielding noise.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);

fn split_sealed_held(text: &str) -> (&str, &str) {
    match text.rfind("\n\n") {
        Some(idx) => text.split_at(idx + 2),
        None => ("", text),
    }
}

/// Tracks byte offsets without ever slicing a UTF-8 string at an invalid
/// boundary. Baseline text is from the previous answer on a reused page.
///
/// Only sealed (blank-line-terminated) blocks are emitted; the trailing
/// block is held back and replaced on every poll, then flushed when the
/// provider turn completes. A rewrite of already-emitted text still yields
/// `InvalidBoundary` — that path is now counted and warned on instead of
/// passing as provider silence — but rewrites of the held block, the
/// observed markdown failure mode, never reject.
struct ResponseDeltaTracker {
    baseline: Option<String>,
    // Prefix of the current snapshot already emitted this turn. Always a
    // sealed prefix, so held-block rewrites cannot invalidate it.
    emitted: String,
    // Trailing still-rendering block: replaced on every poll, flushed once
    // at completion. Never emitted piecemeal.
    held: String,
    // Last raw snapshot, for `Stable` detection. Completion needs static
    // text; comparing against the raw snapshot (not the emitted prefix)
    // preserves terminal detection while holding text back.
    last_snapshot: String,
    // Set once the tracker switched to the provider stream reply.
    rebased: bool,
}

impl ResponseDeltaTracker {
    fn new(baseline: Option<String>) -> Self {
        Self {
            baseline,
            emitted: String::new(),
            held: String::new(),
            last_snapshot: String::new(),
            rebased: false,
        }
    }

    /// Release the held trailing block for the terminal completion chunk.
    /// Completion always follows static text, so the held block is final.
    fn flush(&mut self) -> String {
        std::mem::take(&mut self.held)
    }

    /// Switch to the provider's authoritative stream reply when it does not
    /// continue what was already emitted from page text. The emitted prefix
    /// is always sealed (ends at a blank line), so the reply follows it as a
    /// new paragraph; the never-emitted held block is dropped. At most once
    /// per turn, so a flapping source cannot repeat the reply.
    fn rebase_onto_stream_reply(&mut self, text: &str) -> bool {
        if self.rebased || self.emitted.is_empty() || text.starts_with(self.emitted.as_str()) {
            return false;
        }
        self.rebased = true;
        self.baseline = None;
        self.emitted.clear();
        self.held.clear();
        self.last_snapshot.clear();
        true
    }

    fn observe(&mut self, text: &str) -> DeltaObservation {
        if text.is_empty() {
            return DeltaObservation::NoText;
        }
        if let Some(baseline) = &self.baseline {
            if text == baseline {
                return DeltaObservation::WaitingForNewResponse;
            }
            // Anchor the already-seen baseline so the previous answer is
            // never re-emitted; only content past it can become output.
            // When the baseline extends into the held block, nothing is
            // sealed yet and the whole snapshot is held for later polls.
            let base_len = text
                .strip_prefix(baseline.as_str())
                .map(|_| baseline.len())
                .unwrap_or(0);
            let (sealed, held) = split_sealed_held(text);
            let emit_from = base_len.min(sealed.len());
            let delta = sealed[emit_from..].to_string();
            self.emitted = sealed.to_owned();
            self.held = held.to_owned();
            self.last_snapshot = text.to_owned();
            self.baseline = None;
            return DeltaObservation::Delta(delta);
        }
        if text == self.last_snapshot {
            return DeltaObservation::Stable;
        }
        self.last_snapshot = text.to_owned();
        let (sealed, held) = split_sealed_held(text);
        // A provider may replace or shorten rendered DOM text. Never treat
        // such sealed-region rewrites as stable, or append an unrelated
        // suffix to already-streamed content. The held block is exempt:
        // replacing it is the normal streaming path, not a boundary break.
        if !sealed.starts_with(&self.emitted) {
            return DeltaObservation::InvalidBoundary;
        }
        let delta = sealed[self.emitted.len()..].to_string();
        self.emitted = sealed.to_owned();
        self.held = held.to_owned();
        DeltaObservation::Delta(delta)
    }
}

/// Incrementally remove provider-supplied numeric citations without making
/// output depend on DOM polling boundaries. Retain only an incomplete trailing
/// bracket-and-digits candidate, never the entire provider response.
struct CitationDeltaFilter {
    pending: String,
    suffix: regex::Regex,
}

impl CitationDeltaFilter {
    // Large malformed/unfinished bracket sequences must not buffer arbitrary
    // response text while waiting for a closing bracket.
    const MAX_PENDING_BYTES: usize = 128;

    fn new() -> Self {
        Self {
            pending: String::new(),
            suffix: regex::Regex::new(r"\[\p{Nd}*$").expect("static citation suffix regex"),
        }
    }

    fn push(&mut self, delta: &str, complete: &regex::Regex) -> String {
        let mut combined = std::mem::take(&mut self.pending);
        combined.push_str(delta);
        if let Some(candidate) = self.suffix.find(&combined) {
            if combined.len() - candidate.start() <= Self::MAX_PENDING_BYTES {
                self.pending = combined.split_off(candidate.start());
            }
        }
        complete.replace_all(&combined, "").into_owned()
    }

    /// An unfinished citation marker is literal content, not a matched
    /// citation. Flush it before sending the successful terminal chunk.
    fn finish(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod citation_delta_filter_tests {
    use super::CitationDeltaFilter;

    fn collect(parts: &[&str]) -> String {
        let complete = regex::Regex::new(r"\[\d+\]").unwrap();
        let mut filter = CitationDeltaFilter::new();
        let mut output = String::new();
        for part in parts {
            output.push_str(&filter.push(part, &complete));
        }
        output.push_str(&filter.finish());
        output
    }

    #[test]
    fn numeric_citations_are_removed_across_chunk_boundaries() {
        for chunks in [
            vec!["See [", "12]", " text [", "3]", " done"],
            vec!["See [12] text [3] done"],
            vec!["See ", "[1", "2] text ", "[3", "] done"],
        ] {
            assert_eq!(collect(&chunks), "See  text  done");
        }
    }

    #[test]
    fn non_citation_text_and_incomplete_brackets_remain_exact() {
        assert_eq!(collect(&["arr[", "abc] and [", "42"]), "arr[abc] and [42");
        assert_eq!(collect(&["plain ", "[", "x]"]), "plain [x]");
        assert_eq!(collect(&["text ", "["]), "text [");
    }

    #[test]
    fn unicode_decimal_citations_use_the_same_regex_semantics() {
        assert_eq!(collect(&["before [", "١", "٢] after"]), "before  after");
        assert_eq!(collect(&["A[1] B[", "٣]"]), "A B");
    }

    #[test]
    fn lookbehind_is_bounded_and_overlong_unclosed_candidate_is_literal() {
        let digits = "7".repeat(CitationDeltaFilter::MAX_PENDING_BYTES + 12);
        let original = format!("hello [{digits}");
        let parts = ["hello [", digits.as_str()];
        assert_eq!(collect(&parts), original);
        let complete = regex::Regex::new(r"\[\d+\]").unwrap();
        let mut filter = CitationDeltaFilter::new();
        let output = filter.push(&original, &complete);
        assert_eq!(output, original);
        assert!(filter.pending.is_empty());
    }
}

fn is_new_response_node(baseline_count: usize, current_count: usize) -> bool {
    current_count > baseline_count
}

/// The complete visible text of a turn that is the provider's own failure
/// notice rather than model output (live 2026-12-13: ChatGPT rendered
/// "This response couldn't load" and the gateway returned it as the answer).
/// Exact whole-text matches only, so a reply that merely quotes one of these
/// sentences is never discarded.
fn is_provider_failure_notice(provider: &str, text: Option<&str>) -> bool {
    crate::provider_error_notice::is_failure_notice(provider, text)
}

#[cfg(test)]
mod chatgpt_reply_source_tests {
    use super::{
        adopt_chatgpt_reply_source, chatgpt_reply_source_blocked, chatgpt_reply_source_pending,
    };
    use crate::providers::chatgpt::reply_stream::ReplyStream;
    use crate::providers::common::decode_response_probe;
    use std::sync::Mutex;

    const ANSWER: &[u8] = br#"data: {"v":{"message":{"id":"m","author":{"role":"assistant"},"recipient":"all","channel":"final","content":{"content_type":"text","parts":["The answer."]}}}}

data: [DONE]

"#;

    fn notice_probe() -> crate::providers::common::ResponseProbe {
        decode_response_probe(
            serde_json::json!({"text": "This response couldn\u{2019}t load", "count": 1}),
        )
    }

    #[test]
    fn render_failure_notice_waits_for_and_adopts_the_reply_stream() {
        let source = Mutex::new(ReplyStream::default());
        source.lock().unwrap().request_started();
        let mut probe = notice_probe();
        // Stream still open: not adoptable yet, and the notice must wait.
        assert!(chatgpt_reply_source_pending(Some(&source)));
        assert!(!adopt_chatgpt_reply_source(Some(&source), "", &mut probe));
        source.lock().unwrap().response_finished(ANSWER);
        assert!(!chatgpt_reply_source_pending(Some(&source)));
        assert!(adopt_chatgpt_reply_source(Some(&source), "", &mut probe));
        assert_eq!(probe.text.as_deref(), Some("The answer."));
        assert!(probe.stream_done);
    }

    #[test]
    fn the_finished_stream_replaces_page_text_it_does_not_contradict() {
        let source = Mutex::new(ReplyStream::default());
        source.lock().unwrap().request_started();
        source.lock().unwrap().response_finished(ANSWER);
        let mut rendered =
            decode_response_probe(serde_json::json!({"text": "Page text", "count": 1}));
        // The client already has text the stream answer does not continue.
        assert!(!adopt_chatgpt_reply_source(
            Some(&source),
            "Page text\n\n",
            &mut rendered
        ));
        assert_eq!(rendered.text.as_deref(), Some("Page text"));
        assert!(adopt_chatgpt_reply_source(
            Some(&source),
            "The ",
            &mut rendered
        ));
        assert_eq!(rendered.text.as_deref(), Some("The answer."));
        let mut probe = notice_probe();
        assert!(!adopt_chatgpt_reply_source(None, "", &mut probe));
        assert!(!chatgpt_reply_source_pending(None));
        assert!(!chatgpt_reply_source_blocked(None));
        let blocked = Mutex::new(ReplyStream::default());
        blocked.lock().unwrap().response_finished(
            b"data: {\"error\": \"synthetic\", \"error_code\": null}\n\ndata: [DONE]\n\n",
        );
        assert!(chatgpt_reply_source_blocked(Some(&blocked)));
        // A stream that ended without an answer stays a failure.
        let empty = Mutex::new(ReplyStream::default());
        empty.lock().unwrap().request_started();
        empty.lock().unwrap().response_finished(b"data: [DONE]\n\n");
        assert!(!chatgpt_reply_source_pending(Some(&empty)));
        assert!(!adopt_chatgpt_reply_source(Some(&empty), "", &mut probe));
    }
}

#[cfg(test)]
mod provider_failure_notice_tests {
    use super::is_provider_failure_notice;

    #[test]
    fn chatgpt_failure_notices_are_recognized_only_as_the_whole_text() {
        for text in [
            "This response couldn\u{2019}t load",
            "This response couldn't load.",
            "  Something went wrong while generating the response. ",
            "There was an error generating a response",
        ] {
            assert!(is_provider_failure_notice("chatgpt", Some(text)), "{text}");
        }
        for text in [
            "The UI said: This response couldn't load",
            "This response couldn't load because the file was too big; here is a summary.",
            "",
        ] {
            assert!(!is_provider_failure_notice("chatgpt", Some(text)), "{text}");
        }
        assert!(!is_provider_failure_notice("chatgpt", None));
        // ChatGPT-specific wording stays ChatGPT-only; generic notices such as
        // "something went wrong" are recognized on every provider.
        assert!(!is_provider_failure_notice(
            "metaai",
            Some("This response couldn't load")
        ));
    }

    #[test]
    fn gemini_failure_notice_is_recognized_with_or_without_its_heading() {
        for text in [
            "I encountered an error doing what you asked. Could you try again?",
            "Gemini said\n\nI encountered an error doing what you asked. Could you try again?",
            "  Something went wrong. Please try again. ",
            "I'm having a hard time fulfilling your request. Can I help you with something else instead?",
            "I seem to be encountering an error. Can I try something else for you?",
        ] {
            assert!(is_provider_failure_notice("gemini", Some(text)), "{text}");
        }
        for text in [
            "Gemini said\n\nPONG",
            "I encountered an error doing what you asked, so here is a workaround.",
        ] {
            assert!(!is_provider_failure_notice("gemini", Some(text)), "{text}");
        }
        assert!(!is_provider_failure_notice(
            "chatgpt",
            Some("I encountered an error doing what you asked. Could you try again?")
        ));
    }
}

/// A blank newly rendered assistant placeholder raises the total count but
/// leaves the last populated reply pointing at the PREVIOUS turn.
fn has_unpopulated_new_response_placeholder(
    baseline_count: usize,
    current_count: usize,
    baseline_populated_count: usize,
    current_populated_count: usize,
) -> bool {
    is_new_response_node(baseline_count, current_count)
        && current_populated_count <= baseline_populated_count
}

/// Reset only after a genuinely populated new response root arrives.
/// Reused-node responses still use the existing baseline / streaming contract.
fn should_reset_response_tracker(
    already_detected: bool,
    baseline_count: usize,
    current_count: usize,
    baseline_populated_count: usize,
    current_populated_count: usize,
) -> bool {
    !already_detected
        && is_new_response_node(baseline_count, current_count)
        && current_populated_count > baseline_populated_count
}

/// If an empty placeholder was observed, its disappearance must not revive
/// the earlier answer as a completion after a transient Stop indicator.
fn stale_baseline_after_disappearing_placeholder(
    saw_placeholder: bool,
    populated_new_root_detected: bool,
    old_text: Option<&str>,
    current_text: Option<&str>,
) -> bool {
    saw_placeholder && !populated_new_root_detected && current_text == old_text
}

/// Avoid evaluating the DOM for response-node counts after the new response
/// node has already been detected; the count remains elevated on every poll.
fn should_probe_response_count(response_node_detected: bool) -> bool {
    !response_node_detected
}

/// An inherited Stop control at the baseline cannot prove the next request
/// generated the same text again. Require an observable inactive->active
/// transition before allowing the identical-answer fallback. This is a
/// bounded safety signal, not full accepted-turn or DOM root identity.
#[derive(Debug, Clone, Copy)]
struct FreshStopSignal {
    saw_inactive: bool,
    saw_fresh_active: bool,
}

impl FreshStopSignal {
    fn new(baseline_active: bool) -> Self {
        Self {
            saw_inactive: !baseline_active,
            saw_fresh_active: false,
        }
    }

    fn observe(&mut self, active: bool) {
        if !active {
            self.saw_inactive = true;
        } else if self.saw_inactive {
            self.saw_fresh_active = true;
        }
    }

    fn saw_fresh_generation(&self) -> bool {
        self.saw_fresh_active
    }
}

/// Challenge-page body extraction is slower than URL inspection; sample it every five polls.
fn should_check_body_challenge(poll_count: u32) -> bool {
    poll_count.is_multiple_of(5)
}

/// The attempt's own completion stream was answered with a bot-validation
/// block (Qwen/Alibaba, #2217). The page's captcha modal does not always
/// match the DOM challenge markers, and the composer looks merely
/// unacknowledged; the WAF rejected the prompt, so this is a challenge.
fn reply_source_validation_blocked(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) -> bool {
    source
        .and_then(|source| source.lock().ok())
        .is_some_and(|source| source.validation_blocked())
}

/// The attempt's own completion stream was the provider's usage-limit
/// notice (Qwen, #2217): no reply exists and the prompt was not served.
fn reply_source_rate_limited(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) -> bool {
    source
        .and_then(|source| source.lock().ok().map(|source| source.rate_limited()))
        .unwrap_or(false)
}

fn reply_source_started(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) -> bool {
    source
        .and_then(|source| source.lock().ok().map(|source| source.stream_started()))
        .unwrap_or(false)
}

fn reply_source_conversation_id(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) -> Option<String> {
    source.and_then(|source| {
        source
            .lock()
            .ok()
            .and_then(|source| source.conversation_id().map(str::to_owned))
    })
}

fn reply_source_usage_limited(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) -> bool {
    source
        .and_then(|source| source.lock().ok())
        .is_some_and(|source| source.usage_limited())
}

fn probe_has_challenge(probe: &common::ResponseProbe) -> bool {
    // The shared classifier only recognizes challenge hosts and path segments.
    // Never trip the sticky circuit breaker because a prompt, chat title or
    // redirect target contains the word "challenge" in URL query parameters.
    probe.challenge || crate::provider_guard::is_challenge_url(&probe.url)
}

#[cfg(test)]
mod response_poller_challenge_tests {
    use super::*;

    #[test]
    fn ignores_prompt_and_chat_title_keywords() {
        for url in [
            "https://chatgpt.com/c/challenge-essay",
            "https://gemini.google.com/app?prompt=security%20challenge",
            "https://grok.com/chat?q=captcha",
            "https://grok.com/chat?next=https%3A%2F%2Fexample.test%2Fcheckpoint",
            "https://challenges.cloudflare.com.attacker.invalid/chat",
        ] {
            assert!(
                !probe_has_challenge(&common::ResponseProbe {
                    url: url.to_owned(),
                    ..Default::default()
                }),
                "normal conversation must not trip circuit breaker: {url}"
            );
        }
    }

    #[test]
    fn recognizes_real_challenge_routes_and_dom_proof() {
        for url in [
            "https://challenges.cloudflare.com/",
            "https://example.test/cdn-cgi/challenge-platform/h/g/",
            "https://example.test/verify-human",
            "https://example.test/checkpoint?next=/chat",
        ] {
            assert!(probe_has_challenge(&common::ResponseProbe {
                url: url.to_owned(),
                ..Default::default()
            }));
        }
        assert!(probe_has_challenge(&common::ResponseProbe {
            url: "https://chatgpt.com/".to_owned(),
            challenge: true,
            ..Default::default()
        }));
    }
}

#[cfg(test)]
mod send_auth_redirect_tests {
    use super::login_redirect_error;
    use crate::browser::pool::ProviderSessionExpiredError;

    #[test]
    fn auth_routes_use_typed_session_expiry_during_submission_and_polling() {
        for url in [
            "https://chatgpt.com/auth/login?next=%2Fc",
            "https://accounts.x.com/",
            "https://login.microsoftonline.com/tenant/oauth2/authorize",
        ] {
            let error = login_redirect_error("chatgpt", url).expect("explicit auth redirect");
            assert!(error
                .downcast_ref::<ProviderSessionExpiredError>()
                .is_some());
        }
    }

    #[test]
    fn final_response_snapshot_must_reject_auth_route_at_unchanged_old_text() {
        use crate::providers::common::ResponseProbe;
        let initial = ResponseProbe {
            url: "https://chatgpt.com/c/turn".to_owned(),
            text: Some("previous answer".to_owned()),
            count: 1,
            populated_count: 1,
            ..ResponseProbe::default()
        };
        let mut final_probe = initial.clone();
        final_probe.url = "https://chatgpt.com/auth/login".to_owned();
        // Text and counts can remain stable during an SPA auth transition.
        assert!(super::final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &final_probe,
            super::DoneSignal::StableResponseText,
            false,
            false,
        ));
        let error = super::probe_login_redirect_error("chatgpt", &final_probe)
            .expect("a final first-party auth route must override stable stale text");
        assert!(error
            .downcast_ref::<ProviderSessionExpiredError>()
            .is_some());
        assert!(
            super::probe_login_redirect_error("chatgpt", &initial).is_none(),
            "normal final conversation sample must not be an auth redirect"
        );
        final_probe.url =
            "https://chatgpt.com/c/turn?next=https%3A%2F%2Faccounts.google.com%2F".into();
        assert!(super::probe_login_redirect_error("chatgpt", &final_probe).is_none());
        final_probe.url = "https://attacker.invalid/login".into();
        assert!(
            super::probe_login_redirect_error("chatgpt", &final_probe).is_none(),
            "unknown origin remains a redacted off-provider error, not expired auth"
        );
    }

    #[test]
    fn another_known_provider_login_never_reports_requested_session_expired() {
        for (expected, actual_url) in [
            ("chatgpt", "https://manus.im/auth/login"),
            ("manus", "https://chatgpt.com/auth/login"),
            ("claude", "https://www.meta.ai/login"),
            ("grok", "https://gemini.google.com/login"),
        ] {
            assert!(
                login_redirect_error(expected, actual_url).is_none(),
                "different provider login is unexpected navigation, not auth expiry"
            );
            let probe = crate::providers::common::ResponseProbe {
                url: actual_url.to_owned(),
                ..Default::default()
            };
            assert!(super::probe_login_redirect_error(expected, &probe).is_none());
        }
        assert!(login_redirect_error("manus", "https://manus.im/auth/login").is_some());
        assert!(login_redirect_error("chatgpt", "https://chatgpt.com/auth/login").is_some());
    }

    #[test]
    fn normal_conversations_and_redirect_strings_are_not_auth_failures() {
        for url in [
            "https://chatgpt.com/c/authoring",
            "https://grok.com/chat?next=https%3A%2F%2Faccounts.x.com%2Flogin",
            "https://accounts.x.com.attacker.invalid/",
            "https://gemini.google.com/app?q=auth",
            "data:text/html,<p>Login</p>",
        ] {
            assert!(
                login_redirect_error("chatgpt", url).is_none(),
                "false expiry: {url}"
            );
        }
    }
}

/// Completion is a two-snapshot decision. A new token, DOM node, or resumed
/// streaming indicator between the idle poll and the final challenge check
/// invalidates completion. Otherwise a provider can append text just after
/// the last delta and have the gateway commit a truncated turn.
fn final_probe_confirms_completion(
    initial_text: &str,
    initial_count: usize,
    initial_populated_count: usize,
    final_probe: &common::ResponseProbe,
    done_signal: DoneSignal,
    saw_streaming: bool,
    confirmed_post_answer_affordance: bool,
) -> bool {
    if final_probe.streaming
        || final_probe.text.as_deref() != Some(initial_text)
        || final_probe.count != initial_count
        || final_probe.populated_count != initial_populated_count
    {
        // A blank/newly populated root can change without changing the
        // total node count or the earlier turn's last nonempty text.
        return false;
    }
    // A fast explicit-done path must not accept a final snapshot in which the
    // completed-answer control has disappeared. Otherwise use the configured
    // conservative fallback as before.
    if done_signal == DoneSignal::StopControlDisappeared
        && saw_streaming
        && confirmed_post_answer_affordance
    {
        return final_probe.post_answer_affordance;
    }
    true
}

/// Generic send + stream-poll loop shared by all adapters. Poll response
/// text at the configured interval and finish only after a conservative
/// time-based idle grace period with no streaming indicator, or at timeout.
/// The grace period tolerates long reasoning/search pauses between deltas.
/// Runs on the browser thread; chunks leave via the channel.
#[cfg(test)]
const COMPLETION_IDLE_TICKS: u32 = 43; // 15-second grace at the default 350ms poll tick.
#[cfg(test)]
const EXPLICIT_DONE_IDLE_TICKS: u32 = 3; // One-second grace at the default poll tick.

/// Settle time after a provider stream explicitly marked the reply complete.
const STREAM_DONE_IDLE: Duration = Duration::from_secs(1);

fn conversation_id_from_url(url: &str) -> Option<String> {
    let uri = url.parse::<axum::http::Uri>().ok()?;
    let path = uri.path();
    if path.contains("/c/") {
        let id = path.rsplit("/c/").next()?.trim_matches('/');
        if !id.is_empty() {
            return Some(id.to_owned());
        }
    }
    if let Some(rest) = path.strip_prefix("/app/") {
        let id = rest.trim_matches('/');
        if !id.is_empty() && !id.contains('/') {
            return Some(id.to_owned());
        }
    }
    None
}

fn post_submit_reused_previous_thread(previous: Option<&str>, url: &str) -> bool {
    previous.is_some_and(|previous| {
        conversation_id_from_url(url).is_some_and(|current| current == previous)
    })
}

fn confirm_consecutive_signal(previous: bool, current: bool, saw_absent_since_send: bool) -> bool {
    // A copy/feedback button left over from the previous answer must not
    // count as the terminal affordance for the new generation.
    saw_absent_since_send && previous && current
}

fn ticks_for_grace(grace: Duration, poll_tick: Duration) -> u32 {
    let tick_ms = poll_tick.as_millis().max(1);
    let grace_ms = grace.as_millis();
    grace_ms.div_ceil(tick_ms).min(u32::MAX as u128) as u32
}

fn completion_idle_ticks(
    done_signal: DoneSignal,
    saw_streaming: bool,
    post_answer_affordance: bool,
    poll_tick: Duration,
    completion_idle: Duration,
) -> u32 {
    let grace = match done_signal {
        DoneSignal::StableResponseText => completion_idle,
        DoneSignal::StopControlDisappeared if saw_streaming && post_answer_affordance => {
            Duration::from_secs(1)
        }
        // Never infer completion from disappearance alone: require a known
        // post-answer affordance, otherwise retain the configured fallback.
        DoneSignal::StopControlDisappeared => completion_idle,
    };
    ticks_for_grace(grace, poll_tick)
}

fn completion_ready(
    stable_ticks: u32,
    streaming: bool,
    done_signal: DoneSignal,
    saw_streaming: bool,
    post_answer_affordance: bool,
    poll_tick: Duration,
    completion_idle: Duration,
) -> bool {
    stable_ticks
        >= completion_idle_ticks(
            done_signal,
            saw_streaming,
            post_answer_affordance,
            poll_tick,
            completion_idle,
        )
        && !streaming
}

/// Per-request runtime policy shared with the browser send loop.
pub struct ProviderSendPolicy {
    pub completion_idle: Duration,
    pub provider_guard: crate::provider_guard::ProviderGuard,
    pub metrics: crate::metrics::MetricsRegistry,
    /// Gateway request UUID for joining send-loop lines (completion,
    /// stall/cancel snapshots) to chat lifecycle lines. Counted, never
    /// content: the loop never sees prompts or responses as text.
    pub request_id: Option<String>,
    /// Previous conversation id captured before an in-page new-chat reset.
    /// After submit, the first response URL must not reuse this id.
    pub pre_reset_thread_id: Option<String>,
    /// When an in-page reset was used, an unconfirmed submit with no new
    /// user turn may reload this landing URL and submit once more.
    pub reset_landing_url: Option<String>,
}

/// After any adapter accepts Send, a later redirect to an unrelated
/// origin must never be treated as a provider response or terminal state.
/// Use the complete nine-provider HTTPS origin policy from the Send path:
/// the strict submission-acknowledgment classifier recognizes only four.
fn require_expected_response_origin(provider: &str, page: &Page) -> anyhow::Result<()> {
    common::require_page_provider_origin(provider, page)
}

/// A page can navigate after the DOM probe captured assistant text. Check the
/// atomically captured probe URL as well as the current page URL; do not allow
/// an earlier foreign response to inherit a later permitted page location.
fn require_expected_response_snapshot_origin(
    provider: &str,
    page: &Page,
    snapshot_url: &str,
) -> anyhow::Result<()> {
    common::require_response_probe_origins(provider, page, snapshot_url)
}

/// A challenge-looking URL or overlay on a foreign page must not persistently
/// disable the requested provider. Only its own strict HTTPS page or a
/// narrowly known external verification endpoint may trip the sticky breaker.
/// The returned off-provider error contains no URL, prompt or page content.
fn untrusted_challenge_origin_error(provider: &str, page: &Page) -> Option<anyhow::Error> {
    if crate::provider_guard::is_known_external_challenge_url(&page.url()) {
        return None;
    }
    require_expected_response_origin(provider, page).err()
}

/// A polling DOM snapshot can precede a navigation to a different page.
/// Challenge evidence may persistently disable a provider only if *both*
/// URL observations belong to the expected provider or known HTTPS verifier.
/// Do not let an off-provider verification overlay borrow the later page URL.
fn challenge_probe_urls_attributable(
    provider: &str,
    current_url: &str,
    snapshot_url: &str,
) -> bool {
    common::require_response_origin_pair(provider, current_url, snapshot_url).is_ok()
        || (crate::provider_guard::is_known_external_challenge_url(current_url)
            && crate::provider_guard::is_known_external_challenge_url(snapshot_url))
}

fn untrusted_challenge_probe_origin_error(
    provider: &str,
    page: &Page,
    snapshot_url: &str,
) -> Option<anyhow::Error> {
    #[cfg(test)]
    if common::require_response_probe_origins(provider, page, snapshot_url).is_ok() {
        // Existing explicitly marked in-memory offline test fixtures only.
        return None;
    }
    if challenge_probe_urls_attributable(provider, &page.url(), snapshot_url) {
        None
    } else {
        Some(anyhow::anyhow!(
            "provider chat origin unavailable before prompt dispatch"
        ))
    }
}

#[cfg(test)]
mod response_origin_guard_tests {
    use super::require_expected_response_origin;

    #[tokio::test]
    async fn foreign_challenge_overlay_must_not_stick_to_unrelated_adapter() {
        use crate::provider_guard::ProviderGuard;

        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body><div>Verify you are human</div></body></html>")
            .await
            .unwrap();
        let guard = ProviderGuard::default();
        assert!(crate::provider_guard::is_challenge_page(&page));
        for spec in crate::providers::ADAPTERS {
            let error = super::untrusted_challenge_origin_error(spec.id, &page)
                .expect("foreign challenge-looking page is not provider proof");
            assert!(
                error.to_string().contains("chat origin unavailable"),
                "{} unexpectedly trusted off-provider challenge",
                spec.id
            );
            assert_eq!(
                guard.provider_disabled_reason(spec.id),
                None,
                "a foreign challenge page cannot stick the provider breaker"
            );
        }

        // The offline fixture exemption is explicitly test-only. It does not
        // widen any production provider or external challenge origin.
        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );
        assert!(super::untrusted_challenge_origin_error("manus", &page).is_none());
    }

    #[test]
    fn challenge_sticky_attribution_requires_both_url_samples_to_be_trusted() {
        for spec in crate::providers::ADAPTERS {
            assert!(
                super::challenge_probe_urls_attributable(spec.id, spec.url, spec.url),
                "{} genuine challenge overlay on own site is attributable",
                spec.id
            );
            for bad_url in [
                "https://attacker.invalid/captcha",
                "https://www.manus.im.attacker.invalid/captcha",
                "http://manus.im/captcha",
                "https://user@manus.im/captcha",
                "https://manus.im:65536/captcha",
                "https://accounts.google.com.attacker.invalid/v3/signin/challenge",
            ] {
                assert!(
                    !super::challenge_probe_urls_attributable(spec.id, spec.url, bad_url),
                    "{} may not disable after an untrusted captured challenge snapshot",
                    spec.id
                );
                assert!(
                    !super::challenge_probe_urls_attributable(spec.id, bad_url, spec.url),
                    "{} may not disable after an untrusted current URL",
                    spec.id
                );
            }
        }
        let provider = "manus";
        for verifier in [
            "https://challenges.cloudflare.com/captcha",
            "https://challenge.cloudflare.com/",
            "https://accounts.google.com/v3/signin/challenge",
        ] {
            assert!(
                super::challenge_probe_urls_attributable(provider, verifier, verifier),
                "known external HTTPS verifier remains attributable"
            );
            assert!(
                !super::challenge_probe_urls_attributable(
                    provider,
                    verifier,
                    "https://attacker.invalid/captcha"
                ),
                "a known verifier cannot bless an arbitrary captured URL"
            );
            assert!(
                !super::challenge_probe_urls_attributable(provider, verifier, "https://manus.im/"),
                "inconsistent verifier/first-party samples are not sticky proof"
            );
        }
    }

    #[tokio::test]
    async fn foreign_challenge_cannot_disable_manus_at_request_entry() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = "<html><body><div role='dialog'>Verify you are human</div></body></html>";
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(crate::provider_guard::is_challenge_page(&page));

        let guard = crate::provider_guard::ProviderGuard::default();
        let cfg: crate::config::ProviderConfig = serde_yaml::from_str("name: manus").unwrap();
        let adapter: std::sync::Arc<dyn super::SiteAdapter> =
            std::sync::Arc::new(crate::providers::manus::ManusAdapter { cfg });
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        super::run_send(
            adapter,
            &mut page,
            "never dispatch this prompt".to_owned(),
            std::time::Duration::from_millis(100),
            std::time::Duration::from_millis(50),
            super::ProviderSendPolicy {
                completion_idle: std::time::Duration::from_millis(150),
                provider_guard: guard.clone(),
                metrics: crate::metrics::MetricsRegistry::default(),
                request_id: None,
                pre_reset_thread_id: None,
                reset_landing_url: None,
            },
            sender,
        )
        .await;
        let error = receiver.recv().await.unwrap().unwrap_err();
        assert!(error.to_string().contains("chat origin unavailable"));
        assert_eq!(guard.provider_disabled_reason("manus"), None);
        assert!(
            receiver.try_recv().is_err(),
            "no assistant content may escape"
        );
    }

    #[tokio::test]
    async fn response_snapshot_origin_uses_explicit_offline_fixture_only_in_tests() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = "<html><body><div class='answer'>old reply</div></body></html>";
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        for spec in crate::providers::ADAPTERS {
            assert!(
                super::require_expected_response_snapshot_origin(
                    spec.id,
                    &page,
                    "https://unrelated.invalid/c/old"
                )
                .is_err(),
                "{} must not trust a foreign data page just because it has a reply selector",
                spec.id
            );
        }
        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );
        for spec in crate::providers::ADAPTERS {
            assert!(
                super::require_expected_response_snapshot_origin(
                    spec.id,
                    &page,
                    "data:text/html,offline"
                )
                .is_ok(),
                "{} must preserve explicitly tagged offline test fixture access",
                spec.id
            );
        }
    }

    #[tokio::test]
    async fn foreign_page_with_response_nodes_cannot_complete_strict_provider() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto(
            "data:text/html,<html><body><div class='assistant-message'>unrelated content</div></body></html>",
        )
        .await
        .unwrap();
        // All nine adapters must refuse foreign-page assistant text, not
        // merely the ChatGPT/Grok paths that were guarded originally.
        for provider in [
            "chatgpt",
            "grok",
            "claude",
            "gemini",
            "qwen",
            "metaai",
            "manus",
            "mistral",
            "perplexity",
            "lumo",
        ] {
            let error = require_expected_response_origin(provider, &page).unwrap_err();
            assert!(
                error.to_string().contains("chat origin unavailable"),
                "{provider}"
            );
            assert!(!error.to_string().contains("unrelated content"));
        }

        // Keep the explicit synthetic fixture exception restricted to tests.
        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );
        for provider in [
            "chatgpt",
            "grok",
            "claude",
            "gemini",
            "qwen",
            "metaai",
            "manus",
            "mistral",
            "perplexity",
            "lumo",
        ] {
            assert!(
                require_expected_response_origin(provider, &page).is_ok(),
                "{provider}"
            );
        }
    }
}

#[cfg(test)]
mod baseline_provenance_before_send_tests {
    use super::{AdapterSelectors, ProviderSendPolicy, SiteAdapter};
    use crate::providers::common::{self, EffectiveSelectorSet, ResponseProbe, SelectorSet};
    use anyhow::Result;
    use obscura_core::Page;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::time::Duration;

    struct BaselineSpyAdapter {
        cfg: crate::config::ProviderConfig,
        sends: Arc<AtomicUsize>,
        forced_probe: Option<ResponseProbe>,
    }

    #[async_trait::async_trait(?Send)]
    impl SiteAdapter for BaselineSpyAdapter {
        fn name(&self) -> &str {
            "manus"
        }
        fn aliases(&self) -> &[String] {
            &self.cfg.models
        }
        async fn discover_models(&self, _page: &mut Page) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        async fn send_prompt(&self, _page: &mut Page, _prompt: &str) -> Result<()> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn response_text(&self, _page: &Page) -> Option<String> {
            None
        }
        fn response_probe(&self, page: &Page, challenge: bool) -> ResponseProbe {
            self.forced_probe
                .clone()
                .unwrap_or_else(|| common::response_probe(page, &[".answer"], challenge))
        }
        fn selectors(&self) -> AdapterSelectors {
            self.effective_selectors().adapter_selectors()
        }
        fn selector_set(&self) -> &SelectorSet {
            &crate::providers::manus::SELECTORS
        }
        fn effective_selectors(&self) -> EffectiveSelectorSet {
            crate::providers::manus::SELECTORS.effective(&self.cfg.selectors)
        }
    }

    async fn exercise_baseline(
        html: &str,
        forced_probe: Option<ResponseProbe>,
    ) -> (anyhow::Error, usize, Option<&'static str>) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let sends = Arc::new(AtomicUsize::new(0));
        let cfg = serde_yaml::from_str("name: manus").unwrap();
        let guard = crate::provider_guard::ProviderGuard::default();
        let adapter: Arc<dyn SiteAdapter> = Arc::new(BaselineSpyAdapter {
            cfg,
            sends: Arc::clone(&sends),
            forced_probe,
        });
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        super::run_send(
            adapter,
            &mut page,
            "private prompt must never leave foreign baseline".to_owned(),
            Duration::from_millis(75),
            Duration::from_millis(20),
            ProviderSendPolicy {
                completion_idle: Duration::from_millis(75),
                provider_guard: guard.clone(),
                metrics: crate::metrics::MetricsRegistry::default(),
                request_id: None,
                pre_reset_thread_id: None,
                reset_landing_url: None,
            },
            sender,
        )
        .await;
        let error = receiver
            .recv()
            .await
            .expect("a rejection must be emitted")
            .expect_err("untrusted baseline or bounded test timeout cannot succeed");
        assert!(
            receiver.try_recv().is_err(),
            "baseline failure cannot be followed by assistant output"
        );
        (
            error,
            sends.load(Ordering::SeqCst),
            guard.provider_disabled_reason("manus"),
        )
    }

    #[tokio::test]
    async fn foreign_baseline_refuses_to_dispatch_prompt_even_with_visible_reply() {
        let html = "<html><body><div class='answer'>foreign old answer</div></body></html>";
        let (error, sends, disabled) = exercise_baseline(html, None).await;
        assert!(error.to_string().contains("chat origin unavailable"));
        assert!(!error.to_string().contains("foreign old answer"));
        assert!(!error.to_string().contains("private prompt"));
        assert_eq!(sends, 0, "no prompt may reach a foreign baseline adapter");
        assert_eq!(disabled, None);
    }

    #[tokio::test]
    async fn untrusted_captcha_baseline_cannot_stick_manus_breaker_or_send() {
        let html = "<html><body><div class='answer'>foreign content</div></body></html>";
        let probe = ResponseProbe {
            url: "https://attacker.invalid/captcha".into(),
            challenge: true,
            text: Some("Verify you are human".into()),
            ..ResponseProbe::default()
        };
        let (error, sends, disabled) = exercise_baseline(html, Some(probe)).await;
        assert!(error.to_string().contains("chat origin unavailable"));
        assert_eq!(sends, 0);
        assert_eq!(disabled, None);
    }

    #[tokio::test]
    async fn explicit_test_only_fixture_still_reaches_the_spy_adapter() {
        let html = "<html data-chat-gateway-test-fixture><body><div class='answer'>previous</div></body></html>";
        let (error, sends, disabled) = exercise_baseline(html, None).await;
        assert_eq!(
            sends, 1,
            "an explicit in-memory fixture may reach mock Send"
        );
        assert!(
            error
                .downcast_ref::<common::ProviderTimeoutError>()
                .is_some(),
            "a mock Send without a reply must finish by typed timeout"
        );
        assert_eq!(disabled, None);
    }
}

#[cfg(test)]
mod closed_consumer_before_dispatch_tests {
    use super::{AdapterSelectors, ProviderChunk, ProviderSendPolicy, SiteAdapter};
    use crate::providers::common::{self, EffectiveSelectorSet, ResponseProbe, SelectorSet};
    use anyhow::Result;
    use obscura_core::Page;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use std::time::Duration;
    use tokio::sync::mpsc;

    type HeldReceiver = Arc<Mutex<Option<mpsc::Receiver<Result<ProviderChunk>>>>>;

    struct DisconnectSpy {
        cfg: crate::config::ProviderConfig,
        sends: Arc<AtomicUsize>,
        drop_receiver_on_baseline: Option<HeldReceiver>,
        hang_after_send: bool,
        revoke_origin_before_hang: bool,
        show_fresh_stop_after_send: bool,
    }

    #[async_trait::async_trait(?Send)]
    impl SiteAdapter for DisconnectSpy {
        fn name(&self) -> &str {
            "qwen"
        }

        fn aliases(&self) -> &[String] {
            &self.cfg.models
        }

        async fn discover_models(&self, _page: &mut Page) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        async fn send_prompt(&self, page: &mut Page, _prompt: &str) -> Result<()> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            if self.show_fresh_stop_after_send {
                page.evaluate("document.querySelector('#send-stop').hidden = false");
            }
            if self.revoke_origin_before_hang {
                page.evaluate(
                    "document.documentElement.removeAttribute('data-chat-gateway-test-fixture')",
                );
            }
            if self.hang_after_send {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(anyhow::Error::new(
                common::ProviderSubmissionUnacknowledgedError,
            ))
        }

        fn response_text(&self, _page: &Page) -> Option<String> {
            None
        }

        fn response_probe(&self, page: &Page, challenge: bool) -> ResponseProbe {
            if let Some(receiver) = &self.drop_receiver_on_baseline {
                let _ = receiver.lock().unwrap().take();
            }
            common::response_probe(page, &[".answer"], challenge)
        }

        fn selectors(&self) -> AdapterSelectors {
            self.effective_selectors().adapter_selectors()
        }

        fn selector_set(&self) -> &SelectorSet {
            &crate::providers::qwen::SELECTORS
        }

        fn effective_selectors(&self) -> EffectiveSelectorSet {
            crate::providers::qwen::SELECTORS.effective(&self.cfg.selectors)
        }
    }

    async fn test_page(browser: &obscura_core::Browser) -> Page {
        let mut page = browser.new_page().await.unwrap();
        let html = "<html data-chat-gateway-test-fixture><body><div class='answer'>old response</div></body></html>";
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        page
    }

    fn spy(
        sends: &Arc<AtomicUsize>,
        drop_receiver_on_baseline: Option<HeldReceiver>,
    ) -> Arc<dyn SiteAdapter> {
        Arc::new(DisconnectSpy {
            cfg: serde_yaml::from_str("name: qwen").unwrap(),
            sends: Arc::clone(sends),
            drop_receiver_on_baseline,
            hang_after_send: false,
            revoke_origin_before_hang: false,
            show_fresh_stop_after_send: false,
        })
    }

    async fn send(
        adapter: Arc<dyn SiteAdapter>,
        page: &mut Page,
        sender: mpsc::Sender<Result<ProviderChunk>>,
    ) {
        send_with_timeout(adapter, page, sender, Duration::from_millis(80)).await;
    }

    async fn send_with_timeout(
        adapter: Arc<dyn SiteAdapter>,
        page: &mut Page,
        sender: mpsc::Sender<Result<ProviderChunk>>,
        timeout: Duration,
    ) {
        super::run_send(
            adapter,
            page,
            "private test prompt".to_owned(),
            timeout,
            Duration::from_millis(20),
            ProviderSendPolicy {
                completion_idle: Duration::from_millis(80),
                provider_guard: crate::provider_guard::ProviderGuard::default(),
                metrics: crate::metrics::MetricsRegistry::default(),
                request_id: None,
                pre_reset_thread_id: None,
                reset_landing_url: None,
            },
            sender,
        )
        .await;
    }

    #[tokio::test]
    async fn in_page_send_failure_retries_once_on_the_landing_page() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = test_page(&browser).await;
        let landing = page.url();
        let sends = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::channel(4);
        super::run_send(
            spy(&sends, None),
            &mut page,
            "private test prompt".to_owned(),
            Duration::from_millis(80),
            Duration::from_millis(20),
            ProviderSendPolicy {
                completion_idle: Duration::from_millis(80),
                provider_guard: crate::provider_guard::ProviderGuard::default(),
                metrics: crate::metrics::MetricsRegistry::default(),
                request_id: None,
                pre_reset_thread_id: Some("old-thread".into()),
                reset_landing_url: Some(landing),
            },
            tx,
        )
        .await;
        assert_eq!(sends.load(Ordering::SeqCst), 2);
        let error = rx
            .recv()
            .await
            .expect("retry still reports the failure")
            .unwrap_err();
        assert!(error
            .downcast_ref::<common::ProviderSubmissionUnacknowledgedError>()
            .is_some());
    }

    #[tokio::test]
    async fn receiver_closed_at_entry_never_dispatches_a_prompt() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = test_page(&browser).await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = mpsc::channel(8);
        drop(receiver);

        send(spy(&attempts, None), &mut page, sender).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn receiver_closed_during_baseline_never_reaches_send_prompt() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = test_page(&browser).await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = mpsc::channel(8);
        let holder = Arc::new(Mutex::new(Some(receiver)));

        send(spy(&attempts, Some(Arc::clone(&holder))), &mut page, sender).await;
        assert!(holder.lock().unwrap().is_none());
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
    }

    async fn exercise_disconnect_while_submission_pending(
        revoke_origin: bool,
        reveal_fresh_stop: bool,
        baseline_stop_active: bool,
    ) -> f64 {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = test_page(&browser).await;
        page.evaluate(
            r#"document.body.insertAdjacentHTML('beforeend',
               '<button id="send-stop" aria-label="Stop generating" hidden onclick="window.stopHits=(window.stopHits||0)+1">Stop</button>')"#,
        );
        if baseline_stop_active {
            page.evaluate("document.querySelector('#send-stop').hidden = false");
        }
        let attempts = Arc::new(AtomicUsize::new(0));
        let adapter: Arc<dyn SiteAdapter> = Arc::new(DisconnectSpy {
            cfg: serde_yaml::from_str("name: qwen").unwrap(),
            sends: Arc::clone(&attempts),
            drop_receiver_on_baseline: None,
            hang_after_send: true,
            revoke_origin_before_hang: revoke_origin,
            show_fresh_stop_after_send: reveal_fresh_stop,
        });
        let (sender, receiver) = mpsc::channel(8);
        let observer = Arc::clone(&attempts);
        let disconnect = async move {
            while observer.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            drop(receiver);
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(
                send_with_timeout(adapter, &mut page, sender, Duration::from_secs(5)),
                disconnect,
            );
        })
        .await
        .expect("consumer closure must interrupt the hung submission promptly");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        page.evaluate("window.stopHits || 0")
            .as_f64()
            .unwrap_or(0.0)
    }

    #[tokio::test]
    async fn mid_submission_disconnect_drops_send_future_and_requests_stop() {
        assert_eq!(
            exercise_disconnect_while_submission_pending(false, true, false).await,
            1.0,
            "a hung acknowledged Send must not outlive its disconnected consumer"
        );
    }

    #[tokio::test]
    async fn mid_submission_disconnect_never_clicks_an_untrusted_page() {
        assert_eq!(
            exercise_disconnect_while_submission_pending(true, true, false).await,
            0.0,
            "redirected/foreign page cannot receive the abandoned Stop action"
        );
    }

    #[tokio::test]
    async fn mid_submission_disconnect_does_not_cancel_without_fresh_stream_signal() {
        assert_eq!(
            exercise_disconnect_while_submission_pending(false, false, false).await,
            0.0,
            "an inherited or absent Stop cannot certify a dispatched new generation"
        );
    }

    #[tokio::test]
    async fn mid_submission_disconnect_does_not_cancel_inherited_active_stop() {
        assert_eq!(
            exercise_disconnect_while_submission_pending(false, true, true).await,
            0.0,
            "a pre-existing active Stop must not be attributed to a new request"
        );
    }

    #[tokio::test]
    async fn live_consumer_still_reaches_adapter_and_receives_typed_error() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = test_page(&browser).await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let (sender, mut receiver) = mpsc::channel(8);

        send(spy(&attempts, None), &mut page, sender).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let err = receiver
            .recv()
            .await
            .expect("live receiver should obtain adapter result")
            .expect_err("mock adapter intentionally rejects unacknowledged Send");
        assert!(err
            .downcast_ref::<common::ProviderSubmissionUnacknowledgedError>()
            .is_some());
    }
}

#[cfg(test)]
mod submission_timeout_cancellation_tests {
    use super::{AdapterSelectors, ProviderSendPolicy, SiteAdapter};
    use crate::providers::common::{self, EffectiveSelectorSet, SelectorSet};
    use anyhow::Result;
    use obscura_core::Page;
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Clone, Copy)]
    enum MockSubmissionOutcome {
        Timeout,
        Unacknowledged,
        PreSendInputRejected,
    }

    struct HangingSubmissionAdapter {
        cfg: crate::config::ProviderConfig,
        revoke_fixture_before_timeout: bool,
        show_challenge_before_timeout: bool,
        outcome: MockSubmissionOutcome,
    }

    #[async_trait::async_trait(?Send)]
    impl SiteAdapter for HangingSubmissionAdapter {
        fn name(&self) -> &str {
            "qwen"
        }

        fn aliases(&self) -> &[String] {
            &self.cfg.models
        }

        async fn discover_models(&self, _page: &mut Page) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        async fn send_prompt(&self, page: &mut Page, _prompt: &str) -> Result<()> {
            if matches!(self.outcome, MockSubmissionOutcome::PreSendInputRejected) {
                return Err(anyhow::Error::new(
                    common::ProviderComposerInputRejectedError,
                ));
            }
            page.evaluate("window.sendAttempts = (window.sendAttempts || 0) + 1");
            if self.revoke_fixture_before_timeout {
                // Simulate navigation to an untrusted origin without relying
                // on external network or a live authenticated provider.
                page.evaluate(
                    "document.documentElement.removeAttribute('data-chat-gateway-test-fixture')",
                );
            }
            if self.show_challenge_before_timeout {
                page.evaluate(
                    "document.body.insertAdjacentHTML('beforeend', '<div role=dialog>Verify you are human</div>')",
                );
            }
            if matches!(self.outcome, MockSubmissionOutcome::Unacknowledged) {
                return Err(anyhow::Error::new(
                    common::ProviderSubmissionUnacknowledgedError,
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            Ok(())
        }

        fn response_text(&self, _page: &Page) -> Option<String> {
            None
        }

        fn selectors(&self) -> AdapterSelectors {
            self.effective_selectors().adapter_selectors()
        }

        fn selector_set(&self) -> &SelectorSet {
            &crate::providers::qwen::SELECTORS
        }

        fn effective_selectors(&self) -> EffectiveSelectorSet {
            crate::providers::qwen::SELECTORS.effective(&self.cfg.selectors)
        }
    }

    async fn exercise_submission(
        stop_markup: &str,
        revoke_fixture: bool,
        outcome: MockSubmissionOutcome,
    ) -> (f64, f64) {
        exercise_submission_with_challenge(stop_markup, revoke_fixture, false, outcome).await
    }

    async fn exercise_submission_with_challenge(
        stop_markup: &str,
        revoke_fixture: bool,
        show_challenge: bool,
        outcome: MockSubmissionOutcome,
    ) -> (f64, f64) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html =
            format!("<html data-chat-gateway-test-fixture><body>{stop_markup}</body></html>");
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let adapter: Arc<dyn SiteAdapter> = Arc::new(HangingSubmissionAdapter {
            cfg: serde_yaml::from_str("name: qwen").unwrap(),
            revoke_fixture_before_timeout: revoke_fixture,
            show_challenge_before_timeout: show_challenge,
            outcome,
        });
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        super::run_send(
            adapter,
            &mut page,
            "private prompt used only for this offline test".to_owned(),
            Duration::from_millis(40),
            Duration::from_millis(10),
            ProviderSendPolicy {
                completion_idle: Duration::from_millis(40),
                provider_guard: crate::provider_guard::ProviderGuard::default(),
                metrics: crate::metrics::MetricsRegistry::default(),
                request_id: None,
                pre_reset_thread_id: None,
                reset_landing_url: None,
            },
            sender,
        )
        .await;
        let error = receiver
            .recv()
            .await
            .expect("submission must emit a terminal typed error")
            .expect_err("a rejected or timed-out submission must not succeed");
        match outcome {
            MockSubmissionOutcome::Unacknowledged => {
                assert!(
                    error
                        .downcast_ref::<common::ProviderSubmissionUnacknowledgedError>()
                        .is_some(),
                    "a rejected submission must preserve its downcastable error"
                );
            }
            MockSubmissionOutcome::PreSendInputRejected => {
                assert!(
                    error
                        .downcast_ref::<common::ProviderComposerInputRejectedError>()
                        .is_some(),
                    "an input failure must preserve its typed error"
                );
            }
            MockSubmissionOutcome::Timeout => {
                assert!(
                    error
                        .downcast_ref::<common::ProviderTimeoutError>()
                        .is_some(),
                    "submission timeout remains downcastable"
                );
                assert!(error.to_string().contains("timed out while submitting"));
            }
        }
        assert!(!error.to_string().contains("private prompt"));
        assert!(
            receiver.try_recv().is_err(),
            "timed-out submission must not emit assistant success"
        );
        (
            page.evaluate("window.sendAttempts || 0")
                .as_f64()
                .unwrap_or(0.0),
            page.evaluate("window.cancelClicks || 0")
                .as_f64()
                .unwrap_or(0.0),
        )
    }

    #[tokio::test]
    async fn stalled_submission_requests_stop_before_warm_page_reuse() {
        let stop = r#"<button aria-label="Stop generating" type="button"
            onclick="window.cancelClicks=(window.cancelClicks||0)+1">Stop</button>"#;
        let (attempts, cancels) =
            exercise_submission(stop, false, MockSubmissionOutcome::Timeout).await;
        assert_eq!(attempts, 1.0);
        assert_eq!(cancels, 1.0, "cancel one genuine in-flight generation");
    }

    #[tokio::test]
    async fn timeout_never_clicks_unrelated_stop_or_foreign_page_control() {
        let unrelated = r#"<button type="button" aria-label="Stop sharing"
            onclick="window.cancelClicks=(window.cancelClicks||0)+1">Stop sharing</button>"#;
        let (attempts, cancels) =
            exercise_submission(unrelated, false, MockSubmissionOutcome::Timeout).await;
        assert_eq!(attempts, 1.0);
        assert_eq!(cancels, 0.0);

        let foreign = r#"<button aria-label="Stop generating" type="button"
            onclick="window.cancelClicks=(window.cancelClicks||0)+1">Stop</button>"#;
        let (attempts, cancels) =
            exercise_submission(foreign, true, MockSubmissionOutcome::Timeout).await;
        assert_eq!(attempts, 1.0);
        assert_eq!(
            cancels, 0.0,
            "lost provider origin must block cancellation side effects"
        );
    }

    #[tokio::test]
    async fn submission_timeout_never_cancels_a_visible_challenge_dialog() {
        let stop = r#"<button aria-label="Stop generating" type="button"
            onclick="window.cancelClicks=(window.cancelClicks||0)+1">Stop</button>"#;
        let (attempts, cancels) =
            exercise_submission_with_challenge(stop, false, true, MockSubmissionOutcome::Timeout)
                .await;
        assert_eq!(attempts, 1.0);
        assert_eq!(
            cancels, 0.0,
            "an on-provider verification overlay must block all Stop cleanup"
        );
    }

    #[tokio::test]
    async fn rejected_submission_cancels_possible_generation_without_losing_typed_error() {
        let stop = r#"<button aria-label="Stop generating" type="button"
            onclick="window.cancelClicks=(window.cancelClicks||0)+1">Stop</button>"#;
        let (attempts, cancels) =
            exercise_submission(stop, false, MockSubmissionOutcome::Unacknowledged).await;
        assert_eq!(attempts, 1.0);
        assert_eq!(
            cancels, 1.0,
            "a rejected acknowledgement may follow a real Send click"
        );

        let (attempts, cancels) =
            exercise_submission(stop, true, MockSubmissionOutcome::Unacknowledged).await;
        assert_eq!(attempts, 1.0);
        assert_eq!(
            cancels, 0.0,
            "a foreign or untrusted page must never receive a cancellation click"
        );
    }

    #[tokio::test]
    async fn input_rejected_before_send_does_not_cancel_inherited_generation() {
        let stop = r#"<button aria-label="Stop generating" type="button"
            onclick="window.cancelClicks=(window.cancelClicks||0)+1">Stop</button>"#;
        let (attempts, cancels) =
            exercise_submission(stop, false, MockSubmissionOutcome::PreSendInputRejected).await;
        assert_eq!(
            attempts, 0.0,
            "no Send was attempted before input rejection"
        );
        assert_eq!(
            cancels, 0.0,
            "pre-Send errors must not click an inherited Stop control"
        );
    }

    #[tokio::test]
    async fn rejected_submission_does_not_click_unrelated_stop_sharing() {
        let unrelated = r#"<button type="button" aria-label="Stop sharing"
            onclick="window.cancelClicks=(window.cancelClicks||0)+1">Stop sharing</button>"#;
        let (attempts, cancels) =
            exercise_submission(unrelated, false, MockSubmissionOutcome::Unacknowledged).await;
        assert_eq!(attempts, 1.0);
        assert_eq!(cancels, 0.0);
    }
}

/// A stale or redirected page may expose an unrelated visible "Stop".
/// Never click that page while cleaning up the previous provider request.
/// This is a best-effort current-origin fence; actual first-party browser
/// cancellation and cross-navigation atomicity still need live evidence.
fn cancel_generation_if_trusted(adapter: &dyn SiteAdapter, page: &Page) {
    if login_redirect_error(adapter.name(), &page.url()).is_none()
        && require_expected_response_origin(adapter.name(), page).is_ok()
        && !crate::provider_guard::is_challenge_page(page)
    {
        adapter.cancel_generation(page);
    }
}

#[cfg(test)]
mod post_send_cancel_origin_tests {
    use super::{cancel_generation_if_trusted, qwen};
    use obscura_core::Page;

    async fn fixture() -> (obscura_core::Browser, Page) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html data-chat-gateway-test-fixture><body>
            <button aria-label="Stop generating" id="active-stop"
                onclick="window.stopCount=(window.stopCount||0)+1">Stop</button>
            <button aria-label="Stop sharing"
                onclick="window.unrelatedCount=(window.unrelatedCount||0)+1">Stop sharing</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        (browser, page)
    }

    #[tokio::test]
    async fn trusted_post_send_cancellation_clicks_only_real_stop() {
        let (_browser, page) = fixture().await;
        let adapter = qwen::QwenAdapter {
            cfg: serde_yaml::from_str("name: qwen").unwrap(),
        };
        cancel_generation_if_trusted(&adapter, &page);
        assert_eq!(page.evaluate("window.stopCount || 0").as_f64(), Some(1.0));
        assert_eq!(
            page.evaluate("window.unrelatedCount || 0").as_f64(),
            Some(0.0)
        );

        page.evaluate("document.querySelector('#active-stop').disabled = true");
        cancel_generation_if_trusted(&adapter, &page);
        assert_eq!(
            page.evaluate("window.stopCount || 0").as_f64(),
            Some(1.0),
            "disabled Stop clones cannot be clicked"
        );
    }

    #[tokio::test]
    async fn cancellation_skips_lost_origin_and_challenge_page() {
        let (_browser, page) = fixture().await;
        let adapter = qwen::QwenAdapter {
            cfg: serde_yaml::from_str("name: qwen").unwrap(),
        };
        page.evaluate("document.documentElement.removeAttribute('data-chat-gateway-test-fixture')");
        cancel_generation_if_trusted(&adapter, &page);
        assert_eq!(
            page.evaluate("window.stopCount || 0").as_f64(),
            Some(0.0),
            "off-provider DOM must not receive a Stop click"
        );

        page.evaluate("document.documentElement.setAttribute('data-chat-gateway-test-fixture','')");
        page.evaluate(
            "document.body.insertAdjacentHTML('beforeend','<h1>Security challenge</h1>')",
        );
        cancel_generation_if_trusted(&adapter, &page);
        assert_eq!(
            page.evaluate("window.stopCount || 0").as_f64(),
            Some(0.0),
            "verification UI must not receive unrelated cleanup clicks"
        );
    }
}

#[cfg(test)]
pub async fn run_send(
    adapter: Arc<dyn SiteAdapter>,
    page: &mut Page,
    prompt: String,
    timeout: Duration,
    poll_tick: Duration,
    policy: ProviderSendPolicy,
    chunks: mpsc::Sender<Result<ProviderChunk>>,
) {
    let mut terminal_url = None;
    let mut observed_conversation_id = None;
    run_send_with_terminal_url(
        adapter,
        page,
        prompt,
        timeout,
        poll_tick,
        policy,
        chunks,
        &mut terminal_url,
        &mut observed_conversation_id,
    )
    .await;
}

/// Margin past one `completion_idle` window so the stable-text completion
/// fallback (which fires after exactly `completion_idle` of quiet) wins the
/// race against the grace expiry.
const COMPLETION_GRACE_MARGIN: Duration = Duration::from_secs(5);

/// An answer that is already arriving may finish past `timeout`: while fresh
/// content landed within the last completion window, allow at most one more
/// window (#1937). Live: ChatGPT Thinking produced its first and only 7.5 KB
/// delta at 144 s of a 150 s cap; the cap discarded the complete answer
/// before its completion signal. A stall still fails at the idle cutoff, and
/// a never-started response still fails at `timeout`.
fn completion_grace_active(
    elapsed: Duration,
    timeout: Duration,
    completion_idle: Duration,
    last_delta_at: Option<Instant>,
) -> bool {
    let window = completion_idle.saturating_add(COMPLETION_GRACE_MARGIN);
    last_delta_at.is_some_and(|at| at.elapsed() < window)
        && elapsed < timeout.saturating_add(window)
}

/// Record the URL from the same DOM probe that confirmed terminal response
/// completion, not a later independent page read.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_send_with_terminal_url(
    adapter: Arc<dyn SiteAdapter>,
    page: &mut Page,
    prompt: String,
    timeout: Duration,
    poll_tick: Duration,
    policy: ProviderSendPolicy,
    chunks: mpsc::Sender<Result<ProviderChunk>>,
    terminal_url: &mut Option<String>,
    observed_conversation_id: &mut Option<String>,
) {
    *observed_conversation_id = None;
    let metrics = policy.metrics.clone();
    let request_id_for_log = policy.request_id.clone();
    let provider_name = adapter.name().to_owned();
    // ChatGPT: observe this attempt's own conversation stream, so an answer
    // whose rich-markup render fails in the page can still be delivered
    // (#1933). Observers are page-scoped and removed when the attempt ends.
    // Qwen: the same per-attempt observation of its completion stream is
    // the reply itself (#2144); its page markup is not a stable source.
    let qwen = adapter.name() == "qwen";
    let reply_source = (adapter.name() == "chatgpt" || qwen).then(|| {
        let is_reply = if qwen {
            chatgpt::reply_stream::is_qwen_reply_stream_request
        } else {
            chatgpt::reply_stream::is_reply_stream_request
        };
        let source = Arc::new(std::sync::Mutex::new(
            chatgpt::reply_stream::ReplyStream::default(),
        ));
        let on_request = Arc::clone(&source);
        let request_id = page.on_request(Arc::new(move |info| {
            if is_reply(&info.method, &info.url) {
                if let Ok(mut source) = on_request.lock() {
                    source.request_started();
                }
            }
        }));
        let on_response = Arc::clone(&source);
        let response_id = page.on_response(Arc::new(move |info, response| {
            if is_reply(&info.method, &info.url) {
                if let Ok(mut source) = on_response.lock() {
                    source.note_http_status(response.status);
                    if qwen {
                        source.qwen_response_finished(&response.body);
                    } else {
                        source.response_finished(&response.body);
                    }
                }
            }
        }));
        (source, request_id, response_id)
    });
    run_send_loop(
        adapter,
        page,
        prompt,
        timeout,
        poll_tick,
        policy,
        chunks,
        terminal_url,
        reply_source.as_ref().map(|(source, _, _)| source.as_ref()),
    )
    .await;
    if let Some((source, request_id, response_id)) = reply_source {
        *observed_conversation_id = reply_source_conversation_id(Some(source.as_ref()));
        page.off_request(request_id);
        page.off_response(response_id);
        let calls = source
            .lock()
            .map(|source| source.provider_tool_calls())
            .unwrap_or_default();
        if !calls.is_empty() {
            for (tool, count) in &calls {
                metrics.record_provider_tool_use(&provider_name, tool, u64::from(*count));
            }
            tracing::warn!(
                request_id = ?request_id_for_log,
                provider = %provider_name,
                tools = ?calls,
                "provider ran its own tools during the turn; their actions are outside the gateway (#1984, #1872)"
            );
        }
    }
}

/// How long a page that stopped generating may wait for the attempt's
/// still-open reply stream before its own text (or "couldn't load" notice)
/// counts.
const CHATGPT_RENDER_FAILURE_STREAM_GRACE: Duration = Duration::from_secs(120);

/// Once the attempt's own conversation stream ended with a final answer, use
/// that answer instead of the page's text. It is exact, while the page may
/// show only a "couldn't load" notice (#1933), and after a class rename the
/// page text was one paragraph or bullet of the answer (#2026). `emitted` is
/// what the client already has: an answer that does not continue it is left
/// alone.
fn adopt_chatgpt_reply_source(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
    emitted: &str,
    probe: &mut common::ResponseProbe,
) -> bool {
    let Some(source) = source else {
        return false;
    };
    let Some((_, text)) = source.lock().ok().and_then(|source| source.final_reply()) else {
        return false;
    };
    if !text.starts_with(emitted) {
        return false;
    }
    probe.text = Some(text);
    probe.stream_done = true;
    true
}

/// Total calls the provider made to its own tools so far in this attempt.
fn reply_source_tool_calls(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) -> u32 {
    source
        .and_then(|source| source.lock().ok())
        .map(|source| {
            source
                .provider_tool_calls()
                .iter()
                .map(|(_, count)| *count)
                .sum()
        })
        .unwrap_or(0)
}

/// The attempt's conversation stream is still open: the page's text is not
/// yet the answer, and a "couldn't load" notice is not yet a final failure.
fn chatgpt_reply_source_pending(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) -> bool {
    source
        .and_then(|source| {
            source
                .lock()
                .ok()
                .map(|source| source.pending() && !source.done())
        })
        .unwrap_or(false)
}

/// The attempt's conversation stream ended with a provider error frame and
/// no answer (#2081).
fn chatgpt_reply_source_blocked(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) -> bool {
    source
        .and_then(|source| source.lock().ok().map(|source| source.blocked()))
        .unwrap_or(false)
}

/// The provider's own error code for this attempt, as a sanitized label.
fn chatgpt_reply_source_error_code(
    source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) -> Option<String> {
    source
        .and_then(|source| source.lock().ok())
        .and_then(|source| source.error_code().map(str::to_owned))
}

/// Sent once into the same Meta AI chat when a turn shows no reply
/// (#2143): the owner found that a plain "continue" makes Meta AI answer.
/// The request itself is never reworded.
const SAME_THREAD_FOLLOW_UP: &str = "continue";

/// How long before the send timeout the late reply-structure snapshot is
/// logged. The request deadline starts slightly before this loop's clock, so
/// the snapshot must come well before `timeout` to be logged at all.
const LATE_STRUCTURE_LEAD: Duration = Duration::from_secs(25);

#[allow(clippy::too_many_arguments)]
async fn run_send_loop(
    adapter: Arc<dyn SiteAdapter>,
    page: &mut Page,
    prompt: String,
    timeout: Duration,
    poll_tick: Duration,
    policy: ProviderSendPolicy,
    chunks: mpsc::Sender<Result<ProviderChunk>>,
    terminal_url: &mut Option<String>,
    reply_source: Option<&std::sync::Mutex<chatgpt::reply_stream::ReplyStream>>,
) {
    *terminal_url = None;
    use crate::metaai_timing::{Step, Timer};
    use chatgpt::attempt_diagnostics::{self as observation, Stage};
    observation::stage(Stage::EntryGuards);
    let entry_timer = Timer::start(Step::EntryGuards);
    let ProviderSendPolicy {
        completion_idle,
        provider_guard,
        metrics,
        request_id: loop_request_id,
        pre_reset_thread_id,
        reset_landing_url,
    } = policy;
    // A disconnected HTTP consumer must never cause a new provider Send.
    // The later polling-loop check cannot undo a prompt already dispatched.
    if chunks.is_closed() {
        return;
    }
    if crate::provider_guard::is_challenge_page(page) {
        if let Some(error) = untrusted_challenge_origin_error(adapter.name(), page) {
            let _ = chunks.send(Err(error)).await;
            return;
        }
        provider_guard.disable_provider(
            adapter.name(),
            "challenge page detected; manual review required",
        );
        let _ = chunks
            .send(Err(provider_challenge_error(adapter.name())))
            .await;
        return;
    }
    if let Some(error) = login_redirect_error(adapter.name(), &page.url()) {
        let _ = chunks.send(Err(error)).await;
        return;
    }

    // Baseline snapshot (Go concept, Rust form): capture the response
    // text BEFORE sending, so pre-existing text on a reused warm page
    // is never emitted as new. Rust v1 had no baseline (last_len
    // started at 0); this fixes that stale-text bug while keeping
    // Rust v1's 350ms / stability / indicator completion.
    let done_signal = adapter.done_signal();
    drop(entry_timer);
    observation::stage(Stage::Baseline);
    let baseline_probe = {
        let _timer = Timer::start(Step::BaselineProbe);
        adapter.response_probe(page, true)
    };
    // The assistant baseline is part of the security-sensitive provenance
    // for this request. Verify the same-DOM-sample URL and the current page
    // before trusting prior reply text or handing the new prompt to an adapter.
    // Navigation may have occurred since the earlier entry guard.
    if probe_has_challenge(&baseline_probe) {
        if let Some(error) =
            untrusted_challenge_probe_origin_error(adapter.name(), page, &baseline_probe.url)
        {
            let _ = chunks.send(Err(error)).await;
            return;
        }
        provider_guard.disable_provider(
            adapter.name(),
            "challenge page detected; manual review required",
        );
        let _ = chunks
            .send(Err(provider_challenge_error(adapter.name())))
            .await;
        return;
    }
    if let Some(auth_error) = probe_login_redirect_error(adapter.name(), &baseline_probe) {
        let _ = chunks.send(Err(auth_error)).await;
        return;
    }
    if let Err(error) =
        require_expected_response_snapshot_origin(adapter.name(), page, &baseline_probe.url)
    {
        let _ = chunks.send(Err(error)).await;
        return;
    }
    observation::baseline(&baseline_probe);
    let baseline_stream_reply_id = baseline_probe.stream_reply_id().map(str::to_owned);
    // The provider's own stream marked this turn's reply complete (Meta AI).
    // That is an explicit done signal: the 15 s idle grace is then only a
    // one-second settle (#136). The two-snapshot final check still applies.
    let mut turn_stream_done = false;
    let mut logged_unlabelled_fence = false;
    let mut reply_source_adopted = false;
    let mut page_idle_since: Option<Instant> = None;
    let baseline_response_count = baseline_probe.count;
    let baseline_populated_count = baseline_probe.populated_count;
    let baseline = baseline_probe.text.filter(|t| !t.is_empty());
    let identical_answer_fallback = baseline.clone();
    let mut baseline = baseline;

    // Apply the same timeout budget to prompt submission and response
    // polling; otherwise a stuck selector/input action can hang indefinitely
    // before the existing polling timeout even starts.
    // The receiver can disappear during the synchronous baseline probe.
    // Recheck at the final handoff before any provider-side input mutation.
    if chunks.is_closed() {
        return;
    }
    let mut start = Instant::now();
    let mut cold_retried = false;
    // The consumer may disconnect after Send was clicked but before the
    // framework reports an acknowledged submission. Drop the incomplete
    // mutable-page future before using the page for guarded Stop cleanup.
    observation::stage(Stage::Submission);
    let submission_timer = Timer::start(Step::Submission);
    let mut submission = tokio::select! {
        result = tokio::time::timeout(timeout, adapter.send_prompt(page, &prompt)) => Some(result),
        _ = chunks.closed() => None,
    };
    // An in-page reset can leave a remounted composer unbound. If Send was
    // not confirmed and the page still shows no new user turn and no new
    // conversation id, reload the landing page and submit once more so the
    // client does not receive delivery_unknown from the reset.
    if reply_source_rate_limited(reply_source) {
        let _ = chunks
            .send(Err(anyhow::Error::new(common::ProviderUsageLimitedError)))
            .await;
        return;
    }
    if adapter.name() == "chatgpt"
        && matches!(submission.as_ref(), Some(Ok(Err(error))) if error.is::<common::ProviderSubmissionUnacknowledgedError>())
        && reply_source_started(reply_source)
    {
        submission = Some(Ok(Ok(())));
    }
    let gate_blocked = page
        .evaluate("!!(window.__cgConversationGate && window.__cgConversationGate.blocked)")
        .as_bool()
        == Some(true);
    if let Some(landing) = reset_landing_url.as_deref() {
        let submit_failed = match submission.as_ref() {
            Some(Ok(Err(error))) => {
                !error.is::<common::ProviderUsageLimitedError>()
                    && login_redirect_error(adapter.name(), &page.url()).is_none()
            }
            Some(Err(_)) => true,
            _ => false,
        };
        if gate_blocked || submit_failed {
            tracing::warn!(
                provider = adapter.name(),
                leak_blocked = gate_blocked,
                "in-page reset send failed; reloading a cold page and submitting once"
            );
            cancel_generation_if_trusted(adapter.as_ref(), page);
            if page.goto(landing).await.is_ok() {
                common::drive_page(page, Duration::from_millis(200)).await;
                let _ = page.evaluate(
                    "(() => { const gate = window.__cgConversationGate; if (gate) { gate.armed = false; gate.blocked = false; } return true; })()",
                );
                submission = tokio::select! {
                    result = tokio::time::timeout(timeout, adapter.send_prompt(page, &prompt)) => Some(result),
                    _ = chunks.closed() => None,
                };
            }
        }
    }
    drop(submission_timer);
    let Some(submission) = submission else {
        // The framework may have been typing an editor when the consumer
        // disconnected, before any Send click. Do not cancel an inherited
        // previous-turn Stop: only a fresh inactive-to-active stream signal
        // on the expected provider page permits best-effort cleanup.
        let new_stream = !baseline_probe.streaming
            && require_expected_response_origin(adapter.name(), page).is_ok()
            && adapter.response_probe(page, false).streaming;
        if new_stream {
            cancel_generation_if_trusted(adapter.as_ref(), page);
        }
        tracing::debug!(
            provider = adapter.name(),
            fresh_stream = new_stream,
            "client disconnected during submission"
        );
        return;
    };
    match submission {
        Ok(Ok(())) => {
            observation::submission_returned();
            if post_submit_reused_previous_thread(pre_reset_thread_id.as_deref(), &page.url()) {
                cancel_generation_if_trusted(adapter.as_ref(), page);
                let _ = chunks.send(Err(anyhow::anyhow!("leak_suspected"))).await;
                return;
            }
        }
        Ok(Err(error)) => {
            // A provider can redirect to manual verification while the
            // composer is being typed or the Send control is settling.
            // Preserve the typed challenge category rather than exposing
            // a misleading missing-composer or submission error.
            if reply_source_usage_limited(reply_source) {
                let _ = chunks
                    .send(Err(anyhow::Error::new(common::ProviderUsageLimitedError)))
                    .await;
            } else if crate::provider_guard::is_challenge_page(page)
                || reply_source_validation_blocked(reply_source)
            {
                if let Some(error) = untrusted_challenge_origin_error(adapter.name(), page) {
                    let _ = chunks.send(Err(error)).await;
                    return;
                }
                provider_guard.disable_provider(
                    adapter.name(),
                    "challenge page detected; manual review required",
                );
                let _ = chunks
                    .send(Err(provider_challenge_error(adapter.name())))
                    .await;
            } else if let Some(auth_error) = login_redirect_error(adapter.name(), &page.url()) {
                let _ = chunks.send(Err(auth_error)).await;
            } else {
                // A typed failed acknowledgement can follow an actual Send
                // click. The remote model may still be generating. Preserve
                // the original typed error, but first request best-effort
                // cancellation only while the page still belongs to this
                // provider. Do not interact with unrelated redirected pages.
                if error.is::<common::ProviderSubmissionUnacknowledgedError>() {
                    cancel_generation_if_trusted(adapter.as_ref(), page);
                }
                let _ = chunks.send(Err(error)).await;
            }
            return;
        }
        Err(_) => {
            metrics.record_provider_timeout(adapter.name(), "submission");
            // Send may already have been clicked before a framework ack hung.
            // Best-effort cancel so a warm page cannot retain that generation.
            // Never click a Stop control after navigation to an off-provider
            // page or authentication redirect, and keep the original timeout.
            cancel_generation_if_trusted(adapter.as_ref(), page);
            let _ = chunks
                .send(Err(anyhow::Error::new(common::ProviderTimeoutError::new(
                    adapter.name(),
                    timeout,
                    common::ProviderTimeoutPhase::Submission,
                ))))
                .await;
            return;
        }
    }

    let citation_re = adapter
        .strip_citations()
        .then(|| regex::Regex::new(r"\[\d+\]").expect("static regex"));
    let mut citation_filter = citation_re.as_ref().map(|_| CitationDeltaFilter::new());
    let mut tracker = ResponseDeltaTracker::new(baseline.take());
    // First time the final probe showed ChatGPT's "couldn't load" notice
    // while the attempt's reply stream was still open (#1933).
    let mut render_failed_since: Option<Instant> = None;
    let mut stable_ticks = 0u32;
    let mut last_delta_at: Option<Instant> = None;
    let mut fresh_stop = FreshStopSignal::new(baseline_probe.streaming);
    let mut previous_post_answer_affordance = false;
    let mut saw_post_answer_affordance_absent = !baseline_probe.post_answer_affordance;
    let mut response_node_detected = false;
    let mut saw_unpopulated_placeholder = false;
    let mut poll_count = 0u32;
    // Last observed streaming-indicator state, for the terminal stall
    // snapshot below. Counts only, never response text.
    let mut last_streaming: Option<bool> = None;
    // Sealed-region rewrites the holdback cannot absorb. Counted for the
    // stall/cancel snapshots so a capture bug can never again pass as
    // provider silence.
    let mut rejected_polls = 0u32;
    // Last raw snapshot text, for keepalive detection below.
    let mut last_poll_text: Option<String> = None;
    // Last poll that sent anything (delta or keepalive), pacing keepalives.
    let mut last_chunk_at: Option<Instant> = None;
    let mut emitted_content_yet = false;
    // Bytes actually sent this turn (sealed deltas + citation tail + terminal
    // flush), for truncation forensics at completion.
    let mut emitted_bytes = 0usize;
    let mut flushed_bytes = 0usize;
    // Last confirmed turn-level affordance, for the completion summary below.
    // Assigned every poll; read at terminal completion.
    let mut confirmed_post_answer_affordance: bool;
    // Most code containers seen in any poll snapshot. Counts only, never
    // code text: present-but-invisible code at completion is diagnosable.
    let mut max_code_nodes = 0usize;
    // Most code-container textContent bytes seen. A byte count, never
    // content: splits "empty code shell" from "content present but
    // unrendered" when extracted text lacks the code.
    let mut max_code_text_len = 0usize;
    // Latest structural snapshot of code text present in the DOM but absent
    // from extraction (epic #1815 #A). Structure and lengths only.
    let mut last_code_blindness: Option<String> = None;
    // Latest reply-control snapshot from the authoritative final probe.
    let mut last_reply_controls: Option<String> = None;
    let mut refusal_baseline = baseline_probe.provider_refusals;
    let mut empty_baseline = baseline_probe.empty_replies;
    let mut same_thread_follow_up_sent = false;
    // One content-free reply-structure snapshot shortly before the deadline
    // (#2276). The request deadline closes the channel and drops this future
    // without reaching the cancellation or timeout snapshots below, so a
    // reply the response selectors never match would leave no page facts.
    let mut late_structure_logged = false;

    loop {
        if chunks.is_closed() {
            cancel_generation_if_trusted(adapter.as_ref(), page);
            // Warn, not debug: a cancelled send loop is always an
            // unfinished generation, and the snapshot is the only record of
            // what the page last showed. Volume is bounded by failure rate.
            tracing::warn!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                polls = poll_count,
                stable_ticks,
                last_streaming_seen = ?last_streaming,
                secs_since_last_delta = last_delta_at.map(|at| at.elapsed().as_secs()),
                rejected_polls,
                max_code_nodes,
                max_code_text_len,
                code_blindness = last_code_blindness.as_deref(),
                saw_generation = fresh_stop.saw_fresh_generation(),
                response_node_detected,
                saw_unpopulated_placeholder,
                "send loop cancelled before terminal completion"
            );
            return;
        }

        if start.elapsed() > timeout
            && !completion_grace_active(start.elapsed(), timeout, completion_idle, last_delta_at)
        {
            // Distinguish a send that never yielded fresh assistant content
            // from an answer whose partial text arrived but never completed.
            // Neither path is successful; preserving the typed failure prevents
            // committing stale or incomplete assistant turns.
            let phase = common::ProviderTimeoutPhase::after_submission(last_delta_at.is_some());
            metrics.record_provider_timeout(adapter.name(), phase.as_str());
            // Sanitized stall snapshot: fixed-shape poll counters only, never
            // response text. A frozen streaming indicator with static text is
            // a provider-side stall; a missing indicator with static text that
            // never completed points at terminal detection instead.
            tracing::warn!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                polls = poll_count,
                stable_ticks,
                last_streaming_seen = ?last_streaming,
                secs_since_last_delta = last_delta_at.map(|at| at.elapsed().as_secs()),
                rejected_polls,
                max_code_nodes,
                max_code_text_len,
                code_blindness = last_code_blindness.as_deref(),
                saw_generation = fresh_stop.saw_fresh_generation(),
                response_node_detected,
                saw_unpopulated_placeholder,
                "provider send timed out without terminal response"
            );
            // The request is terminal, but the remote composer may still be
            // generating. Stop it before another send reuses this warm page.
            // Cancellation is best effort; the timeout remains an error.
            cancel_generation_if_trusted(adapter.as_ref(), page);
            if last_delta_at.is_none() && !cold_retried {
                cold_retried = true;
                if let Some(landing) = reset_landing_url.as_deref() {
                    tracing::warn!(
                        provider = adapter.name(),
                        "in-page reset produced no reply; reloading a cold page and submitting once"
                    );
                    if page.goto(landing).await.is_ok() {
                        common::drive_page(page, Duration::from_millis(200)).await;
                        let retry =
                            tokio::time::timeout(timeout, adapter.send_prompt(page, &prompt)).await;
                        if matches!(retry, Ok(Ok(()))) {
                            // Give the cold page one more bounded wait by
                            // continuing the same loop from a fresh start.
                            start = Instant::now();
                            continue;
                        }
                    }
                }
            }
            let _ = chunks
                .send(Err(anyhow::Error::new(common::ProviderTimeoutError::new(
                    adapter.name(),
                    timeout,
                    phase,
                ))))
                .await;
            // Do not fall through to the unconditional "generation complete"
            // log after a terminal error. An expired response is never done.
            return;
        }

        let after_content = last_delta_at.is_some();
        observation::stage(if after_content {
            Stage::AfterContent
        } else {
            Stage::FirstContent
        });
        common::drive_page_timed(
            page,
            poll_tick,
            if after_content {
                Step::AfterContentSettle
            } else {
                Step::FirstContentSettle
            },
            if after_content {
                Step::AfterContentSleep
            } else {
                Step::FirstContentSleep
            },
        )
        .await;
        let poll_started = Instant::now();
        poll_count = poll_count.saturating_add(1);
        // Body text extraction is expensive on large pages; keep URL checks on every
        // tick, but inspect challenge text every five polls (~1.75 seconds).
        let check_body_challenge = should_check_body_challenge(poll_count);
        let mut probe = {
            let _timer = Timer::start(if after_content {
                Step::AfterContentProbe
            } else {
                Step::FirstContentProbe
            });
            adapter.response_probe(page, check_body_challenge)
        };
        if !late_structure_logged
            && last_delta_at.is_none()
            && start.elapsed() + LATE_STRUCTURE_LEAD >= timeout
        {
            late_structure_logged = true;
            let selectors = adapter.effective_selectors();
            let structure = common::response_structure_forensics(page, &selectors.response_refs())
                .unwrap_or_default();
            tracing::warn!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                polls = poll_count,
                secs_since_start = start.elapsed().as_secs(),
                response_node_detected,
                saw_generation = fresh_stop.saw_fresh_generation(),
                structure = structure.as_str(),
                "no reply content seen near the deadline (structure only)"
            );
            // #2276: keep the page as it was, so the renamed reply container
            // can be found locally (only when raw capture is enabled).
            if let Some(known) = Provider::from_name(adapter.name()) {
                crate::browser::capture_dom_snapshot(page, known, "no_reply_near_deadline");
            }
        }
        let adopted_stream_reply = probe.adopt_stream_reply(baseline_stream_reply_id.as_deref());
        let page_text_len = probe.text.as_deref().map_or(0, str::len);
        if adopt_chatgpt_reply_source(reply_source, &tracker.emitted, &mut probe)
            && !reply_source_adopted
        {
            reply_source_adopted = true;
            // The stream belongs to this attempt: this is the new answer, even
            // if it repeats the previous one. The page may draw it only later,
            // and that new element must not restart the reply.
            tracker.baseline = None;
            response_node_detected = true;
            tracing::info!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                polls = poll_count,
                page_text_len,
                reply_len = probe.text.as_deref().map_or(0, str::len),
                "using the provider reply stream as the answer"
            );
        }
        // An agentic turn renders narration ("I'm creating ...") before its
        // tool calls; that page text may already be streamed when the
        // provider's own reply arrives and does not continue it. Keep the
        // sent narration as a finished paragraph and stream the reply after
        // it, instead of rejecting every reply update as a rewrite (#1942).
        if adopted_stream_reply
            && probe
                .text
                .as_deref()
                .is_some_and(|text| tracker.rebase_onto_stream_reply(text))
        {
            tracing::info!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                polls = poll_count,
                "provider stream reply does not continue the streamed page text; appending it"
            );
        }
        // ChatGPT renders a transient structure mid-stream (a label line plus
        // an unlabelled fence) that is sealed before the final block renders.
        // Record its content-free shape the first time it appears (#1894).
        if !logged_unlabelled_fence
            && probe
                .text
                .as_deref()
                .is_some_and(common::has_unlabelled_code_fence)
        {
            logged_unlabelled_fence = true;
            if let Some(structure) = common::code_block_structure_forensics(page) {
                tracing::info!(
                    provider = adapter.name(),
                    request_id = ?loop_request_id,
                    polls = poll_count,
                    structure = structure.as_str(),
                    "code block without a language mid-stream (content-free structure)"
                );
            }
        }
        turn_stream_done |=
            probe.stream_done || probe.turn_completes > baseline_probe.turn_completes;
        let completion_idle = if turn_stream_done {
            completion_idle.min(STREAM_DONE_IDLE)
        } else {
            completion_idle
        };
        observation::poll(&probe, identical_answer_fallback.as_deref());
        max_code_nodes = max_code_nodes.max(probe.code_nodes);
        max_code_text_len = max_code_text_len.max(probe.code_text_len);
        if probe.code_blindness.is_some() {
            last_code_blindness.clone_from(&probe.code_blindness);
        }
        metrics.record_browser_poll(
            adapter.name(),
            1,
            poll_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        );
        let _processing_timer = Timer::start(if after_content {
            Step::AfterContentProcessing
        } else {
            Step::FirstContentProcessing
        });
        if reply_source_usage_limited(reply_source) {
            let _ = chunks
                .send(Err(anyhow::Error::new(common::ProviderUsageLimitedError)))
                .await;
            return;
        }
        if probe_has_challenge(&probe) || reply_source_validation_blocked(reply_source) {
            if let Some(error) =
                untrusted_challenge_probe_origin_error(adapter.name(), page, &probe.url)
            {
                let _ = chunks.send(Err(error)).await;
                return;
            }
            provider_guard.disable_provider(
                adapter.name(),
                "challenge page detected; manual review required",
            );
            let _ = chunks
                .send(Err(provider_challenge_error(adapter.name())))
                .await;
            return;
        }
        // A login redirect after Send must not look like a slow model or
        // allow the previous warm-page response to complete successfully.
        if let Some(auth_error) = probe_login_redirect_error(adapter.name(), &probe) {
            let _ = chunks.send(Err(auth_error)).await;
            return;
        }
        if let Err(error) =
            require_expected_response_snapshot_origin(adapter.name(), page, &probe.url)
        {
            let _ = chunks.send(Err(error)).await;
            return;
        }
        // Observe Stop visibility even while a new blank reply placeholder
        // is pending; the placeholder itself must not reset/stream old text.
        fresh_stop.observe(probe.streaming);
        // The provider declined this turn (bridge-recognized refusal frame
        // after the pre-send baseline). No reply will follow: end now with a
        // typed error so the slot is released and the pool can fail over,
        // instead of holding the provider until the generation timeout.
        if probe.provider_refusals > refusal_baseline {
            if adapter.name() == "metaai" && !same_thread_follow_up_sent && !emitted_content_yet {
                same_thread_follow_up_sent = true;
                tracing::warn!(
                    provider = adapter.name(),
                    request_id = ?loop_request_id,
                    polls = poll_count,
                    "turn shows no reply; sending one same-thread follow-up (#2143)"
                );
                let sent = tokio::time::timeout(
                    Duration::from_secs(60),
                    adapter.send_prompt(page, SAME_THREAD_FOLLOW_UP),
                )
                .await;
                if matches!(sent, Ok(Ok(()))) {
                    refusal_baseline = probe.provider_refusals;
                    empty_baseline = probe.empty_replies;
                    continue;
                }
            }
            tracing::warn!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                polls = poll_count,
                elapsed_ms = start.elapsed().as_millis(),
                "provider declined the turn; ending without waiting for a reply"
            );
            let _ = chunks
                .send(Err(anyhow::Error::new(common::ProviderRefusedError::new(
                    adapter.name(),
                ))))
                .await;
            return;
        }
        // The provider's own conversation stream ended the turn with an error
        // frame and no answer (a temporary block, #2081). Polling the page
        // until the timeout only re-sends into the block; end now so the pool
        // records the block, backs off and fails over.
        if chatgpt_reply_source_blocked(reply_source) {
            tracing::warn!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                // A bounded label (or "other"); never the notice text.
                error_code = chatgpt_reply_source_error_code(reply_source).as_deref(),
                polls = poll_count,
                elapsed_ms = start.elapsed().as_millis(),
                "provider reported a temporary block; ending without waiting for a reply"
            );
            let _ = chunks
                .send(Err(anyhow::Error::new(common::ProviderBlockedError::new(
                    adapter.name(),
                ))))
                .await;
            return;
        }
        // The provider finished this turn without an answer (#2035). Nothing
        // more will come, so end it now and let the pool retry or fail over.
        if probe.empty_replies > empty_baseline {
            if adapter.name() == "metaai" && !same_thread_follow_up_sent && !emitted_content_yet {
                same_thread_follow_up_sent = true;
                tracing::warn!(
                    provider = adapter.name(),
                    request_id = ?loop_request_id,
                    polls = poll_count,
                    "turn shows no reply; sending one same-thread follow-up (#2143)"
                );
                let sent = tokio::time::timeout(
                    Duration::from_secs(60),
                    adapter.send_prompt(page, SAME_THREAD_FOLLOW_UP),
                )
                .await;
                if matches!(sent, Ok(Ok(()))) {
                    refusal_baseline = probe.provider_refusals;
                    empty_baseline = probe.empty_replies;
                    continue;
                }
            }
            tracing::warn!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                polls = poll_count,
                elapsed_ms = start.elapsed().as_millis(),
                "provider finished the turn without an answer"
            );
            let _ = chunks
                .send(Err(anyhow::anyhow!(
                    "provider finished the turn without an answer"
                )))
                .await;
            return;
        }
        if !response_node_detected
            && has_unpopulated_new_response_placeholder(
                baseline_response_count,
                probe.count,
                baseline_populated_count,
                probe.populated_count,
            )
        {
            // The probe still returns the old populated answer while a new
            // blank placeholder is visible. Neither reset/stream the old
            // answer nor grant it terminal idle or Copy-control progress.
            saw_unpopulated_placeholder = true;
            stable_ticks = 0;
            previous_post_answer_affordance = false;
            continue;
        }
        if should_probe_response_count(response_node_detected)
            && should_reset_response_tracker(
                response_node_detected,
                baseline_response_count,
                probe.count,
                baseline_populated_count,
                probe.populated_count,
            )
        {
            // A *populated* new DOM node proves the response root changed,
            // even when its text repeats the prior answer verbatim. Latch
            // once; resetting on every poll would repeat the full delta.
            response_node_detected = true;
            tracker = ResponseDeltaTracker::new(None);
        }

        // A visible image-only response is a terminal unsupported-output
        // condition, not provider silence. Require evidence of a new turn:
        // a newly populated response root or an image absent from baseline.
        // Mixed text/image replies continue through the ordinary text path.
        let new_image_only_turn = probe.text.is_none()
            && probe.image_count > 0
            && (response_node_detected
                || probe.populated_count > baseline_populated_count
                || probe.image_count > baseline_probe.image_count);
        if new_image_only_turn {
            let _ = chunks
                .send(Err(anyhow::Error::new(
                    common::ProviderUnsupportedOutputError::image_only(adapter.name()),
                )))
                .await;
            return;
        }

        if stale_baseline_after_disappearing_placeholder(
            saw_unpopulated_placeholder,
            response_node_detected,
            identical_answer_fallback.as_deref(),
            probe.text.as_deref(),
        ) {
            // A canceled/rerendered empty new root is not evidence that the
            // previous answer was generated again. Wait for new content or
            // fail with the existing typed first-content timeout.
            stable_ticks = 0;
            previous_post_answer_affordance = false;
            continue;
        }

        let streaming = probe.streaming;
        last_streaming = Some(streaming);
        if !probe.post_answer_affordance {
            saw_post_answer_affordance_absent = true;
        }
        // Only observations after the stop control disappears count toward
        // the two-tick terminal signal. Earlier buttons may belong to a
        // previous response, or coexist with an ongoing generation.
        let current_completed_affordance = !streaming && probe.post_answer_affordance;
        confirmed_post_answer_affordance = confirm_consecutive_signal(
            previous_post_answer_affordance,
            current_completed_affordance,
            saw_post_answer_affordance_absent,
        );
        previous_post_answer_affordance = current_completed_affordance;

        // Page text is not the answer while the attempt's reply stream is
        // open (#2026). Bounded, in case the stream outlives a finished page.
        if chatgpt_reply_source_pending(reply_source) {
            if streaming {
                page_idle_since = None;
            }
            if page_idle_since.get_or_insert_with(Instant::now).elapsed()
                < CHATGPT_RENDER_FAILURE_STREAM_GRACE
            {
                stable_ticks = 0;
                continue;
            }
        }

        if post_submit_reused_previous_thread(pre_reset_thread_id.as_deref(), &page.url()) {
            cancel_generation_if_trusted(adapter.as_ref(), page);
            let _ = chunks.send(Err(anyhow::anyhow!("leak_suspected"))).await;
            return;
        }

        if let Some(txt) = probe.text {
            // Changed text with nothing safe to emit yet (held-block churn
            // or a sealed rewrite) still proves the provider is generating.
            // A paced empty keepalive carries that activity to the gateway
            // stall cutoff, which otherwise only sees emitted content.
            // Empty + not-done never carries content and is never persisted.
            let churned = last_poll_text.as_deref() != Some(txt.as_str());
            last_poll_text = Some(txt.clone());
            let keepalive_due = churned
                && emitted_content_yet
                && last_chunk_at.is_some_and(|at| at.elapsed() >= KEEPALIVE_INTERVAL);
            match tracker.observe(&txt) {
                DeltaObservation::NoText => {
                    // Only consecutive, valid response snapshots can accrue
                    // completion confidence. A transient empty view
                    // invalidates both the idle grace and fast-done signal.
                    stable_ticks = 0;
                    previous_post_answer_affordance = false;
                    continue;
                }
                DeltaObservation::InvalidBoundary => {
                    // A sealed-region rewrite the holdback cannot absorb.
                    // Counted for the stall/cancel snapshots (see fix #3):
                    // repeated rejections are a capture bug, not silence.
                    rejected_polls = rejected_polls.saturating_add(1);
                    stable_ticks = 0;
                    previous_post_answer_affordance = false;
                    if keepalive_due {
                        last_chunk_at = Some(Instant::now());
                        if chunks
                            .send(Ok(ProviderChunk {
                                content: String::new(),
                                done: false,
                                provider_tool_calls: 0,
                            }))
                            .await
                            .is_err()
                        {
                            cancel_generation_if_trusted(adapter.as_ref(), page);
                            return;
                        }
                    }
                    continue;
                }
                DeltaObservation::WaitingForNewResponse => {
                    // Some providers reuse a response node and can return the
                    // exact same text on consecutive turns. Once a generation
                    // indicator has been observed, allow a full idle grace for
                    // that indicator to disappear before treating the unchanged
                    // baseline as the new answer.
                    if fresh_stop.saw_fresh_generation() && !streaming {
                        stable_ticks += 1;
                    } else {
                        stable_ticks = 0;
                        continue;
                    }
                    if stable_ticks
                        >= completion_idle_ticks(
                            done_signal,
                            fresh_stop.saw_fresh_generation(),
                            confirmed_post_answer_affordance,
                            poll_tick,
                            completion_idle,
                        )
                    {
                        // Sample the full body immediately before completion, even
                        // when this poll is not one of the periodic body checks.
                        let final_probe_started = Instant::now();
                        let mut final_probe = {
                            let _timer = Timer::start(Step::FinalProbe);
                            adapter.response_probe(page, true)
                        };
                        final_probe.adopt_stream_reply(baseline_stream_reply_id.as_deref());
                        adopt_chatgpt_reply_source(
                            reply_source,
                            &tracker.emitted,
                            &mut final_probe,
                        );
                        metrics.record_browser_poll(
                            adapter.name(),
                            1,
                            final_probe_started
                                .elapsed()
                                .as_millis()
                                .min(u64::MAX as u128) as u64,
                        );
                        if probe_has_challenge(&final_probe) {
                            if let Some(error) = untrusted_challenge_probe_origin_error(
                                adapter.name(),
                                page,
                                &final_probe.url,
                            ) {
                                let _ = chunks.send(Err(error)).await;
                                return;
                            }
                            provider_guard.disable_provider(
                                adapter.name(),
                                "challenge page detected; manual review required",
                            );
                            let _ = chunks
                                .send(Err(provider_challenge_error(adapter.name())))
                                .await;
                            return;
                        }
                        if let Some(auth_error) =
                            probe_login_redirect_error(adapter.name(), &final_probe)
                        {
                            let _ = chunks.send(Err(auth_error)).await;
                            return;
                        }
                        if let Err(error) = require_expected_response_snapshot_origin(
                            adapter.name(),
                            page,
                            &final_probe.url,
                        ) {
                            let _ = chunks.send(Err(error)).await;
                            return;
                        }
                        if !final_probe_confirms_completion(
                            &txt,
                            probe.count,
                            probe.populated_count,
                            &final_probe,
                            done_signal,
                            fresh_stop.saw_fresh_generation(),
                            confirmed_post_answer_affordance,
                        ) {
                            // Continue polling rather than emitting the old
                            // answer or an incomplete terminal event.
                            stable_ticks = 0;
                            continue;
                        }
                        if let Some(answer) = &identical_answer_fallback {
                            let answer = if let Some(re) = &citation_re {
                                re.replace_all(answer, "").to_string()
                            } else {
                                answer.clone()
                            };
                            if !answer.is_empty() {
                                observation::verified_identical_reply();
                            }
                            if chunks
                                .send(Ok(ProviderChunk {
                                    content: answer,
                                    done: false,
                                    provider_tool_calls: 0,
                                }))
                                .await
                                .is_err()
                            {
                                cancel_generation_if_trusted(adapter.as_ref(), page);
                                return;
                            }
                        }
                        metrics.record_completion_reason(
                            adapter.name(),
                            done_signal == DoneSignal::StopControlDisappeared
                                && fresh_stop.saw_fresh_generation()
                                && confirmed_post_answer_affordance,
                        );
                        if let Some(last_delta_at) = last_delta_at {
                            metrics.record_provider_tail(
                                adapter.name(),
                                last_delta_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
                            );
                        }
                        if let Some(filter) = citation_filter.as_mut() {
                            let suffix = filter.finish();
                            if !suffix.is_empty()
                                && chunks
                                    .send(Ok(ProviderChunk {
                                        content: suffix,
                                        done: false,
                                        provider_tool_calls: 0,
                                    }))
                                    .await
                                    .is_err()
                            {
                                cancel_generation_if_trusted(adapter.as_ref(), page);
                                return;
                            }
                        }
                        *terminal_url = Some(final_probe.url.clone());
                        observation::terminal_attempted();
                        let _ = chunks
                            .send(Ok(ProviderChunk {
                                content: String::new(),
                                done: true,
                                provider_tool_calls: reply_source_tool_calls(reply_source),
                            }))
                            .await;
                        break;
                    }
                    continue;
                }
                DeltaObservation::Delta(mut delta) => {
                    if let (Some(re), Some(filter)) =
                        (citation_re.as_ref(), citation_filter.as_mut())
                    {
                        delta = filter.push(&delta, re);
                    }
                    stable_ticks = 0;
                    if !delta.is_empty() {
                        observation::first_content();
                        last_delta_at = Some(Instant::now());
                        emitted_content_yet = true;
                        last_chunk_at = Some(Instant::now());
                        emitted_bytes = emitted_bytes.saturating_add(delta.len());
                        if chunks
                            .send(Ok(ProviderChunk {
                                content: delta,
                                done: false,
                                provider_tool_calls: 0,
                            }))
                            .await
                            .is_err()
                        {
                            cancel_generation_if_trusted(adapter.as_ref(), page);
                            return; // receiver gone
                        }
                    } else if keepalive_due {
                        // Held-block churn: the snapshot changed but nothing
                        // is sealed yet. Keepalive (see above).
                        last_chunk_at = Some(Instant::now());
                        if chunks
                            .send(Ok(ProviderChunk {
                                content: String::new(),
                                done: false,
                                provider_tool_calls: 0,
                            }))
                            .await
                            .is_err()
                        {
                            cancel_generation_if_trusted(adapter.as_ref(), page);
                            return; // receiver gone
                        }
                    }
                    continue;
                }
                DeltaObservation::Stable => {
                    if streaming {
                        stable_ticks = 0;
                    } else {
                        stable_ticks += 1;
                    }
                }
            }

            // Require a stopped indicator and stable text. Providers with a
            // verified post-answer affordance can finish after a short grace;
            // all other cases retain the conservative ~15s fallback.
            if completion_ready(
                stable_ticks,
                streaming,
                done_signal,
                fresh_stop.saw_fresh_generation(),
                confirmed_post_answer_affordance,
                poll_tick,
                completion_idle,
            ) {
                // A final full-body check closes the gap between periodic
                // sampling and declaring the provider turn complete.
                let final_probe_started = Instant::now();
                let mut final_probe = {
                    let _timer = Timer::start(Step::FinalProbe);
                    adapter.response_probe(page, true)
                };
                final_probe.adopt_stream_reply(baseline_stream_reply_id.as_deref());
                adopt_chatgpt_reply_source(reply_source, &tracker.emitted, &mut final_probe);
                metrics.record_browser_poll(
                    adapter.name(),
                    1,
                    final_probe_started
                        .elapsed()
                        .as_millis()
                        .min(u64::MAX as u128) as u64,
                );
                max_code_nodes = max_code_nodes.max(final_probe.code_nodes);
                max_code_text_len = max_code_text_len.max(final_probe.code_text_len);
                // The final probe is authoritative: blindness that cleared
                // before completion must not be reported as current.
                last_code_blindness.clone_from(&final_probe.code_blindness);
                last_reply_controls.clone_from(&final_probe.reply_controls);
                if probe_has_challenge(&final_probe) {
                    if let Some(error) = untrusted_challenge_probe_origin_error(
                        adapter.name(),
                        page,
                        &final_probe.url,
                    ) {
                        let _ = chunks.send(Err(error)).await;
                        return;
                    }
                    provider_guard.disable_provider(
                        adapter.name(),
                        "challenge page detected; manual review required",
                    );
                    let _ = chunks
                        .send(Err(provider_challenge_error(adapter.name())))
                        .await;
                    return;
                }
                if let Some(auth_error) = probe_login_redirect_error(adapter.name(), &final_probe) {
                    let _ = chunks.send(Err(auth_error)).await;
                    return;
                }
                if let Err(error) = require_expected_response_snapshot_origin(
                    adapter.name(),
                    page,
                    &final_probe.url,
                ) {
                    let _ = chunks.send(Err(error)).await;
                    return;
                }
                if !final_probe_confirms_completion(
                    &txt,
                    probe.count,
                    probe.populated_count,
                    &final_probe,
                    done_signal,
                    fresh_stop.saw_fresh_generation(),
                    confirmed_post_answer_affordance,
                ) {
                    stable_ticks = 0;
                    continue;
                }
                // The page shows ChatGPT's "couldn't load" notice while this
                // attempt's own reply stream is still open: the render failed,
                // the answer may not have. Keep waiting for the stream (#1933);
                // the attempt deadline still bounds the wait.
                if emitted_bytes == 0
                    && is_provider_failure_notice(adapter.name(), final_probe.text.as_deref())
                    && chatgpt_reply_source_pending(reply_source)
                    && render_failed_since
                        .get_or_insert_with(Instant::now)
                        .elapsed()
                        < CHATGPT_RENDER_FAILURE_STREAM_GRACE
                {
                    stable_ticks = 0;
                    continue;
                }
                // Nothing was streamed yet and the whole "answer" is the
                // provider's own failure bubble: a failed turn, not a reply.
                if emitted_bytes == 0
                    && is_provider_failure_notice(adapter.name(), final_probe.text.as_deref())
                {
                    tracing::warn!(
                        provider = adapter.name(),
                        request_id = ?loop_request_id,
                        polls = poll_count,
                        "provider rendered its own failure notice instead of a reply"
                    );
                    let notice = final_probe.text.as_deref().unwrap_or("").trim();
                    let _ = chunks
                        .send(Err(anyhow::anyhow!(
                            "{}",
                            crate::provider_error_notice::notice_error_message(notice)
                        )))
                        .await;
                    return;
                }
                metrics.record_completion_reason(
                    adapter.name(),
                    done_signal == DoneSignal::StopControlDisappeared
                        && fresh_stop.saw_fresh_generation()
                        && confirmed_post_answer_affordance,
                );
                // Release the held trailing block before the terminal event.
                // Completion follows static text, so the held block is final;
                // without this flush, single-block answers would end silently.
                let flushed = tracker.flush();
                if !flushed.is_empty() {
                    let mut delta = flushed;
                    if let (Some(re), Some(filter)) =
                        (citation_re.as_ref(), citation_filter.as_mut())
                    {
                        delta = filter.push(&delta, re);
                    }
                    if !delta.is_empty() {
                        observation::first_content();
                        last_delta_at = Some(Instant::now());
                        flushed_bytes = flushed_bytes.saturating_add(delta.len());
                        if chunks
                            .send(Ok(ProviderChunk {
                                content: delta,
                                done: false,
                                provider_tool_calls: 0,
                            }))
                            .await
                            .is_err()
                        {
                            cancel_generation_if_trusted(adapter.as_ref(), page);
                            return;
                        }
                    }
                }
                // The tail runs from the last emitted content (now the flush,
                // when present) to the terminal event.
                if let Some(last_delta_at) = last_delta_at {
                    metrics.record_provider_tail(
                        adapter.name(),
                        last_delta_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    );
                }
                if let Some(filter) = citation_filter.as_mut() {
                    let suffix = filter.finish();
                    emitted_bytes = emitted_bytes.saturating_add(suffix.len());
                    if !suffix.is_empty()
                        && chunks
                            .send(Ok(ProviderChunk {
                                content: suffix,
                                done: false,
                                provider_tool_calls: 0,
                            }))
                            .await
                            .is_err()
                    {
                        cancel_generation_if_trusted(adapter.as_ref(), page);
                        return;
                    }
                }
                *terminal_url = Some(final_probe.url.clone());
                observation::terminal_attempted();
                let _ = chunks
                    .send(Ok(ProviderChunk {
                        content: String::new(),
                        done: true,
                        provider_tool_calls: reply_source_tool_calls(reply_source),
                    }))
                    .await;
                break;
            }
        } else {
            // DOM rerendering can temporarily hide the response altogether.
            // Do not preserve idle ticks or a fast-done signal across this gap.
            stable_ticks = 0;
            previous_post_answer_affordance = false;
        }
    }

    // Completion path forensics: stable_ticks distinguishes the 1s explicit
    // done (Stop gone + confirmed affordance) from the 15s idle fallback;
    // emitted/flushed bytes distinguish a true stub from a truncated turn;
    // code nodes distinguish "no code rendered" from extraction blindness.
    tracing::info!(
        provider = adapter.name(),
        request_id = ?loop_request_id,
        stable_ticks,
        done_signal = ?done_signal,
        saw_streaming = fresh_stop.saw_fresh_generation(),
        post_affordance = confirmed_post_answer_affordance,
        polls = poll_count,
        emitted_bytes,
        flushed_bytes,
        rejected_polls,
        max_code_nodes,
        max_code_text_len,
        total_ms = start.elapsed().as_millis(),
        "generation complete"
    );
    // Both completion branches end here: if the reply has an unlabelled code
    // fence, record the code block's content-free DOM structure (#1894).
    if last_poll_text
        .as_deref()
        .is_some_and(common::has_unlabelled_code_fence)
    {
        if let Some(structure) = common::code_block_structure_forensics(page) {
            tracing::info!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                structure = structure.as_str(),
                "code block without a language (content-free structure)"
            );
        }
    }
    if !confirmed_post_answer_affordance {
        if let Some(controls) = last_reply_controls.as_deref() {
            tracing::info!(
                provider = adapter.name(),
                request_id = ?loop_request_id,
                stable_ticks,
                reply_controls = controls,
                "turn completed without a recognized reply affordance (control names only)"
            );
        }
    }
    if let Some(snapshot) = last_code_blindness.as_deref() {
        // A completed turn whose code text never reached extraction is a
        // silent truncation. Warn with the structural snapshot so the cause
        // (which ancestor or child the engine withheld) is diagnosable from
        // logs alone, without capturing page markup or user content.
        tracing::warn!(
            provider = adapter.name(),
            request_id = ?loop_request_id,
            max_code_nodes,
            max_code_text_len,
            code_blindness = snapshot,
            "code text present in DOM but missing from extracted response"
        );
    }
}

#[cfg(test)]
mod response_delta_tracker_tests {
    use super::*;

    #[test]
    fn identical_answer_requires_fresh_post_baseline_stop_edge() {
        let mut idle_baseline = FreshStopSignal::new(false);
        assert!(!idle_baseline.saw_fresh_generation());
        idle_baseline.observe(false);
        assert!(!idle_baseline.saw_fresh_generation());
        idle_baseline.observe(true);
        assert!(idle_baseline.saw_fresh_generation());
        idle_baseline.observe(false);
        assert!(idle_baseline.saw_fresh_generation());

        let mut inherited_stop = FreshStopSignal::new(true);
        inherited_stop.observe(true);
        inherited_stop.observe(true);
        inherited_stop.observe(false);
        assert!(
            !inherited_stop.saw_fresh_generation(),
            "the previous turn's Stop disappearing is not a new generation"
        );

        inherited_stop.observe(true);
        assert!(
            inherited_stop.saw_fresh_generation(),
            "an observed post-baseline inactive-to-active edge permits repeated text"
        );
        inherited_stop.observe(false);
        assert!(inherited_stop.saw_fresh_generation());

        let no_stop = FreshStopSignal::new(false);
        assert!(!no_stop.saw_fresh_generation());
    }

    #[test]
    fn inherited_stop_must_not_release_baseline_text_tracker() {
        let mut tracker = ResponseDeltaTracker::new(Some("previous answer".to_owned()));
        let mut stop = FreshStopSignal::new(true);
        stop.observe(true);
        stop.observe(false);
        assert_eq!(
            tracker.observe("previous answer"),
            DeltaObservation::WaitingForNewResponse
        );
        assert!(
            !stop.saw_fresh_generation(),
            "unchanged old text and inherited Stop cannot certify a new answer"
        );
        // A truly populated fresh root still uses its independent count
        // evidence even when the previous Stop was active.
        assert!(should_reset_response_tracker(false, 1, 2, 1, 2));
        tracker = ResponseDeltaTracker::new(None);
        // Single-block answers are held until completion: nothing sealed yet.
        assert_eq!(
            tracker.observe("previous answer"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.flush(), "previous answer");
    }

    #[test]
    fn response_node_count_detects_new_node_but_not_reused_node() {
        assert!(!is_new_response_node(3, 3));
        assert!(is_new_response_node(3, 4));
        assert!(!is_new_response_node(4, 3));
    }

    #[test]
    fn response_count_probe_stops_after_new_node_is_detected() {
        assert!(should_probe_response_count(false));
        assert!(!should_probe_response_count(true));
    }

    #[test]
    fn challenge_body_scan_is_sampled_every_five_polls() {
        assert!(!should_check_body_challenge(1));
        assert!(!should_check_body_challenge(4));
        assert!(should_check_body_challenge(5));
        assert!(!should_check_body_challenge(6));
        assert!(should_check_body_challenge(10));
    }

    #[test]
    fn response_tracker_resets_only_once_after_new_node() {
        let mut tracker = ResponseDeltaTracker::new(Some("old answer".to_string()));
        if should_reset_response_tracker(false, 3, 4, 3, 4) {
            tracker = ResponseDeltaTracker::new(None);
        }
        assert_eq!(
            tracker.observe("same answer"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.flush(), "same answer");

        // The DOM node remains present on later polls, but must not reset the
        // tracker again or cause the same complete answer to be emitted twice.
        assert!(!should_reset_response_tracker(true, 3, 4, 3, 4));
        assert_eq!(tracker.observe("same answer"), DeltaObservation::Stable);
        assert!(!should_reset_response_tracker(false, 3, 3, 3, 3));
    }

    #[test]
    fn blank_new_placeholder_never_resets_or_completes_previous_reply() {
        let mut tracker = ResponseDeltaTracker::new(Some("old".to_owned()));
        assert!(has_unpopulated_new_response_placeholder(1, 2, 1, 1));
        assert!(!should_reset_response_tracker(false, 1, 2, 1, 1));
        assert_eq!(
            tracker.observe("old"),
            DeltaObservation::WaitingForNewResponse
        );

        // When the newly inserted response root is populated, the tracker
        // may reset and emit exactly one new answer.
        assert!(!has_unpopulated_new_response_placeholder(1, 2, 1, 2));
        assert!(should_reset_response_tracker(false, 1, 2, 1, 2));
        tracker = ResponseDeltaTracker::new(None);
        assert_eq!(
            tracker.observe("fresh"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.flush(), "fresh");
        assert_eq!(tracker.observe("fresh"), DeltaObservation::Stable);
        assert!(!should_reset_response_tracker(true, 1, 2, 1, 2));

        // Repeated same text is legitimate ONLY after the new root actually
        // contains a response, not on the preceding empty placeholder.
        tracker = ResponseDeltaTracker::new(None);
        assert_eq!(
            tracker.observe("old"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.flush(), "old");
        assert!(!has_unpopulated_new_response_placeholder(1, 1, 1, 1));
        assert!(!should_reset_response_tracker(false, 1, 1, 1, 1));

        // A transient placeholder disappearing after Stop cannot certify
        // the old reply as a new identical answer.
        assert!(stale_baseline_after_disappearing_placeholder(
            true,
            false,
            Some("old"),
            Some("old")
        ));
        assert!(!stale_baseline_after_disappearing_placeholder(
            true,
            false,
            Some("old"),
            Some("fresh")
        ));
        assert!(!stale_baseline_after_disappearing_placeholder(
            true,
            true,
            Some("old"),
            Some("old")
        ));
    }

    #[test]
    fn waits_when_reused_page_still_shows_old_answer() {
        let mut tracker = ResponseDeltaTracker::new(Some("same answer".to_string()));
        assert_eq!(
            tracker.observe("same answer"),
            DeltaObservation::WaitingForNewResponse
        );
        assert_eq!(
            tracker.observe("same answer"),
            DeltaObservation::WaitingForNewResponse
        );
        assert_eq!(
            tracker.observe("same answer plus new text"),
            DeltaObservation::Delta(String::new())
        );
        // Nothing sealed yet: the whole snapshot is held, and the previous
        // answer is never re-emitted.
        assert_eq!(tracker.flush(), "same answer plus new text");
    }

    #[test]
    fn markdown_rewrite_in_held_block_never_rejects() {
        // The reported MetaAI failure: a closing `**` re-renders earlier
        // text, permanently breaking the append-only prefix. The rewrite
        // lands in the held trailing block, so every poll is accepted and
        // emitted + flushed bytes reconstruct the final text exactly.
        let mut tracker = ResponseDeltaTracker::new(None);
        assert_eq!(
            tracker.observe("**Pla"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(
            tracker.observe("**Plan**"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(
            tracker.observe("**Plan**\n\nNext"),
            DeltaObservation::Delta("**Plan**\n\n".to_string())
        );
        assert_eq!(
            tracker.observe("**Plan**\n\nNext"),
            DeltaObservation::Stable
        );
        assert_eq!(tracker.flush(), "Next");
    }

    #[test]
    fn sealed_region_rewrite_still_rejected() {
        // A rewrite of already-emitted text cannot be streamed or undone,
        // so it stays rejected (and counted by the caller) instead of
        // corrupting the emitted prefix.
        let mut tracker = ResponseDeltaTracker::new(None);
        assert_eq!(
            tracker.observe("Intro\n\n**Pla"),
            DeltaObservation::Delta("Intro\n\n".to_string())
        );
        assert_eq!(
            tracker.observe("CHANGED\n\n**Pla"),
            DeltaObservation::InvalidBoundary
        );
    }

    #[test]
    fn stream_reply_after_streamed_narration_is_appended_not_dropped() {
        // #1942 (Meta AI agent turn): page narration is streamed before the
        // tool calls; the provider's own reply then arrives and does not
        // continue it. Before the fix every reply update was rejected and
        // only the held narration fragment was flushed as "complete".
        let mut tracker = ResponseDeltaTracker::new(None);
        let mut output = String::new();
        let narration = "I'm building a scaffold.\n\nI'm creating ";
        if let DeltaObservation::Delta(delta) = tracker.observe(narration) {
            output.push_str(&delta);
        }
        assert_eq!(output, "I'm building a scaffold.\n\n");
        let reply =
            "Set up the scaffold.\n\n- [README](container:///e2e/README.md)\n\n```\ne2e/runs/\n```";
        assert_eq!(tracker.observe(reply), DeltaObservation::InvalidBoundary);
        assert!(tracker.rebase_onto_stream_reply(reply));
        if let DeltaObservation::Delta(delta) = tracker.observe(reply) {
            output.push_str(&delta);
        }
        output.push_str(&tracker.flush());
        assert_eq!(output, format!("I'm building a scaffold.\n\n{reply}"));
        // Once per turn, and never when the reply already continues output.
        assert!(!tracker.rebase_onto_stream_reply("something else"));
        let mut continuing = ResponseDeltaTracker::new(None);
        let _ = continuing.observe("Intro\n\nmore");
        assert!(!continuing.rebase_onto_stream_reply("Intro\n\nmore text"));
        assert!(!ResponseDeltaTracker::new(None).rebase_onto_stream_reply("x"));
    }

    #[test]
    fn baseline_previous_answer_never_reemitted() {
        // The previous answer anchors the prefix but is never sent again;
        // only content past it becomes sealed output.
        let mut tracker = ResponseDeltaTracker::new(Some("old answer".to_owned()));
        assert_eq!(
            tracker.observe("old answer\n\nnew tail"),
            DeltaObservation::Delta("\n\n".to_string())
        );
        assert_eq!(tracker.flush(), "new tail");
    }

    #[test]
    fn sealed_blocks_stream_incrementally_with_exact_reconstruction() {
        let mut tracker = ResponseDeltaTracker::new(None);
        let mut emitted = String::new();
        for (snapshot, expected_delta) in [("A\n\nB", "A\n\n"), ("A\n\nB\n\nC", "B\n\n")] {
            match tracker.observe(snapshot) {
                DeltaObservation::Delta(delta) => {
                    assert_eq!(delta, expected_delta);
                    emitted.push_str(&delta);
                }
                other => panic!("expected delta, got {other:?}"),
            }
        }
        // Unchanged text is stable (terminal detection still works).
        assert_eq!(tracker.observe("A\n\nB\n\nC"), DeltaObservation::Stable);
        emitted.push_str(&tracker.flush());
        assert_eq!(emitted, "A\n\nB\n\nC");
    }

    #[test]
    fn emits_unicode_growth_without_splitting_utf8() {
        let mut tracker = ResponseDeltaTracker::new(None);
        // Single-block growth is held (never sliced mid-char), then flushed whole.
        assert_eq!(
            tracker.observe("你好"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(
            tracker.observe("你好世界"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.observe("你好世界"), DeltaObservation::Stable);
        assert_eq!(tracker.flush(), "你好世界");
    }

    #[test]
    fn emits_full_text_when_provider_replaces_instead_of_appending() {
        let mut tracker = ResponseDeltaTracker::new(Some("old answer".to_string()));
        // No shared prefix: the whole snapshot is new, held until sealed.
        assert_eq!(
            tracker.observe("new answer"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.flush(), "new answer");
    }

    #[test]
    fn held_block_rewrite_is_absorbed_never_completed_early() {
        // Single-block rewrites land in the held block: absorbed, never
        // rejected, and never mistaken for a stable (complete) response.
        let mut tracker = ResponseDeltaTracker::new(None);
        assert_eq!(
            tracker.observe("alpha"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(
            tracker.observe("bravo"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.observe("bravo"), DeltaObservation::Stable);
        // The last snapshot wins; nothing stale was ever emitted.
        assert_eq!(tracker.flush(), "bravo");
    }

    #[test]
    fn longer_dom_rewrite_must_not_append_suffix_to_prior_output() {
        // Nothing is emitted until sealed, so a rewrite can never append a
        // suffix to already-streamed content; only the final snapshot flushes.
        let mut tracker = ResponseDeltaTracker::new(None);
        assert_eq!(
            tracker.observe("short"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(
            tracker.observe("rewritten answer"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(
            tracker.observe("short answer"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.flush(), "short answer");
    }

    #[test]
    fn ignores_empty_text_until_response_appears() {
        let mut tracker = ResponseDeltaTracker::new(None);
        assert_eq!(tracker.observe(""), DeltaObservation::NoText);
        assert_eq!(
            tracker.observe("answer"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.flush(), "answer");
    }
}

#[cfg(test)]
mod response_completion_tests {
    use super::{
        completion_grace_active, completion_idle_ticks, completion_ready, ticks_for_grace,
        DoneSignal, COMPLETION_IDLE_TICKS, EXPLICIT_DONE_IDLE_TICKS,
    };
    use std::time::Duration;

    const DEFAULT_POLL_TICK: Duration = Duration::from_millis(350);

    #[test]
    fn completion_grace_only_extends_an_answer_that_is_arriving() {
        use std::time::{Duration, Instant};
        let timeout = Duration::from_secs(150);
        let idle = Duration::from_secs(15);
        // No content yet: the cap stays absolute.
        assert!(!completion_grace_active(
            Duration::from_secs(151),
            timeout,
            idle,
            None
        ));
        // Fresh content (live #1937: first delta at 144 s): keep waiting.
        let fresh = Instant::now();
        assert!(completion_grace_active(
            Duration::from_secs(151),
            timeout,
            idle,
            Some(fresh)
        ));
        // Never beyond one completion window (+margin) past the cap.
        assert!(!completion_grace_active(
            Duration::from_secs(171),
            timeout,
            idle,
            Some(fresh)
        ));
        // Content that went quiet longer than the window: a stall, fail now.
        if let Some(stale) = Instant::now().checked_sub(Duration::from_secs(25)) {
            assert!(!completion_grace_active(
                Duration::from_secs(151),
                timeout,
                idle,
                Some(stale)
            ));
        }
    }

    #[test]
    fn shortened_response_is_never_mistaken_for_stable_completion() {
        use super::{DeltaObservation, ResponseDeltaTracker};
        let mut tracker = ResponseDeltaTracker::new(None);
        assert_eq!(
            tracker.observe("long partial response"),
            DeltaObservation::Delta(String::new())
        );
        // A shrink lands in the held block: absorbed, never stable, so it
        // can never trigger premature completion.
        assert_eq!(
            tracker.observe("short"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.observe(""), DeltaObservation::NoText);
        // Returning to the earlier text is a fresh change, not stability;
        // only consecutive identical snapshots are stable.
        assert_eq!(
            tracker.observe("long partial response"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(
            tracker.observe("long partial response"),
            DeltaObservation::Stable,
            "only consecutive identical snapshots may be considered stable"
        );
        assert_eq!(tracker.flush(), "long partial response");
    }

    #[test]
    fn stable_text_requires_conservative_idle_grace() {
        assert!(!completion_ready(
            28,
            false,
            DoneSignal::StableResponseText,
            true,
            false,
            DEFAULT_POLL_TICK,
            Duration::from_millis(15_000),
        ));
        assert!(!completion_ready(
            COMPLETION_IDLE_TICKS - 1,
            false,
            DoneSignal::StableResponseText,
            true,
            false,
            DEFAULT_POLL_TICK,
            Duration::from_millis(15_000),
        ));
        assert!(completion_ready(
            COMPLETION_IDLE_TICKS,
            false,
            DoneSignal::StableResponseText,
            true,
            false,
            DEFAULT_POLL_TICK,
            Duration::from_millis(15_000),
        ));
    }

    #[test]
    fn active_streaming_prevents_completion_even_after_idle_ticks() {
        assert!(!completion_ready(
            COMPLETION_IDLE_TICKS + 10,
            true,
            DoneSignal::StableResponseText,
            true,
            false,
            DEFAULT_POLL_TICK,
            Duration::from_millis(15_000),
        ));
    }

    #[test]
    fn post_answer_affordance_requires_two_consecutive_observations() {
        use super::confirm_consecutive_signal;

        assert!(!confirm_consecutive_signal(false, true, true));
        assert!(!confirm_consecutive_signal(true, false, true));
        assert!(!confirm_consecutive_signal(false, false, true));
        assert!(confirm_consecutive_signal(true, true, true));
        assert!(
            !confirm_consecutive_signal(true, true, false),
            "stale buttons already visible before a new send are not a fresh done signal"
        );
    }

    #[test]
    fn ten_second_pause_without_fresh_done_signal_does_not_complete_early() {
        // A long reasoning/tool pause may remove the streaming indicator.
        // Without a fresh two-tick post-answer signal, the full fallback
        // grace must still apply even after the stop button disappears.
        for tick in 0..=29 {
            assert!(!completion_ready(
                tick,
                false,
                DoneSignal::StopControlDisappeared,
                true,
                false,
                DEFAULT_POLL_TICK,
                Duration::from_millis(15_000),
            ));
        }
        assert!(completion_ready(
            COMPLETION_IDLE_TICKS,
            false,
            DoneSignal::StopControlDisappeared,
            true,
            false,
            DEFAULT_POLL_TICK,
            Duration::from_millis(15_000),
        ));
    }

    #[test]
    fn inherited_stop_never_unlocks_fast_done_without_fresh_generation_edge() {
        use super::FreshStopSignal;
        let done = DoneSignal::StopControlDisappeared;
        let full_grace = Duration::from_millis(15_000);

        let mut inherited = FreshStopSignal::new(true);
        inherited.observe(true);
        inherited.observe(false);
        assert!(
            !inherited.saw_fresh_generation(),
            "a Stop control present before Send cannot prove new generation"
        );
        assert_eq!(
            completion_idle_ticks(
                done,
                inherited.saw_fresh_generation(),
                true,
                DEFAULT_POLL_TICK,
                full_grace,
            ),
            COMPLETION_IDLE_TICKS,
        );
        assert!(!completion_ready(
            EXPLICIT_DONE_IDLE_TICKS,
            false,
            done,
            inherited.saw_fresh_generation(),
            true,
            DEFAULT_POLL_TICK,
            full_grace,
        ));
        assert!(completion_ready(
            COMPLETION_IDLE_TICKS,
            false,
            done,
            inherited.saw_fresh_generation(),
            true,
            DEFAULT_POLL_TICK,
            full_grace,
        ));

        let mut fresh_after_inherited = FreshStopSignal::new(true);
        fresh_after_inherited.observe(false);
        fresh_after_inherited.observe(true);
        fresh_after_inherited.observe(false);
        assert!(fresh_after_inherited.saw_fresh_generation());
        assert!(completion_ready(
            EXPLICIT_DONE_IDLE_TICKS,
            false,
            done,
            fresh_after_inherited.saw_fresh_generation(),
            true,
            DEFAULT_POLL_TICK,
            full_grace,
        ));

        let mut fresh_from_idle = FreshStopSignal::new(false);
        fresh_from_idle.observe(true);
        fresh_from_idle.observe(false);
        assert!(fresh_from_idle.saw_fresh_generation());
        assert!(completion_ready(
            EXPLICIT_DONE_IDLE_TICKS,
            false,
            done,
            fresh_from_idle.saw_fresh_generation(),
            true,
            DEFAULT_POLL_TICK,
            full_grace,
        ));
        assert!(!completion_ready(
            EXPLICIT_DONE_IDLE_TICKS,
            false,
            done,
            fresh_from_idle.saw_fresh_generation(),
            false,
            DEFAULT_POLL_TICK,
            full_grace,
        ));
        assert!(!completion_ready(
            EXPLICIT_DONE_IDLE_TICKS,
            false,
            DoneSignal::StableResponseText,
            fresh_from_idle.saw_fresh_generation(),
            true,
            DEFAULT_POLL_TICK,
            full_grace,
        ));
    }

    #[test]
    fn explicit_stop_disappearance_uses_short_grace_only_after_streaming_was_seen() {
        assert_eq!(
            completion_idle_ticks(
                DoneSignal::StopControlDisappeared,
                true,
                true,
                DEFAULT_POLL_TICK,
                Duration::from_millis(15_000),
            ),
            EXPLICIT_DONE_IDLE_TICKS,
        );
        assert_eq!(
            completion_idle_ticks(
                DoneSignal::StopControlDisappeared,
                false,
                true,
                DEFAULT_POLL_TICK,
                Duration::from_millis(15_000),
            ),
            COMPLETION_IDLE_TICKS,
        );
        assert_eq!(
            completion_idle_ticks(
                DoneSignal::StopControlDisappeared,
                true,
                false,
                DEFAULT_POLL_TICK,
                Duration::from_millis(15_000),
            ),
            COMPLETION_IDLE_TICKS,
            "missing post-answer affordance must use the conservative fallback",
        );
        assert!(!completion_ready(
            EXPLICIT_DONE_IDLE_TICKS - 1,
            false,
            DoneSignal::StopControlDisappeared,
            true,
            true,
            DEFAULT_POLL_TICK,
            Duration::from_millis(15_000),
        ));
        assert!(completion_ready(
            EXPLICIT_DONE_IDLE_TICKS,
            false,
            DoneSignal::StopControlDisappeared,
            true,
            true,
            DEFAULT_POLL_TICK,
            Duration::from_millis(15_000),
        ));
        assert!(!completion_ready(
            EXPLICIT_DONE_IDLE_TICKS,
            true,
            DoneSignal::StopControlDisappeared,
            true,
            true,
            DEFAULT_POLL_TICK,
            Duration::from_millis(15_000),
        ));
    }

    #[test]
    fn final_probe_rejects_late_tokens_new_nodes_and_resumed_streaming() {
        use super::final_probe_confirms_completion;
        use crate::providers::common::ResponseProbe;

        let initial = ResponseProbe {
            text: Some("first part".to_owned()),
            count: 3,
            populated_count: 2,
            streaming: false,
            post_answer_affordance: true,
            ..ResponseProbe::default()
        };
        let stable = initial.clone();
        assert!(final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &stable,
            DoneSignal::StopControlDisappeared,
            true,
            true,
        ));

        let mut late_token = stable.clone();
        late_token.text = Some("first part and more".to_owned());
        assert!(!final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &late_token,
            DoneSignal::StopControlDisappeared,
            true,
            true,
        ));

        let mut new_node = stable.clone();
        new_node.count += 1;
        assert!(!final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &new_node,
            DoneSignal::StableResponseText,
            false,
            false,
        ));

        // A root that becomes populated (or clears) while the total DOM
        // count and previous visible reply are unchanged invalidates final
        // completion; wait for new stable evidence instead.
        let mut newly_populated = stable.clone();
        newly_populated.populated_count += 1;
        assert!(!final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &newly_populated,
            DoneSignal::StableResponseText,
            false,
            false,
        ));

        let mut cleared_root = stable.clone();
        cleared_root.populated_count -= 1;
        assert!(!final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &cleared_root,
            DoneSignal::StableResponseText,
            false,
            false,
        ));

        let mut resumed = stable.clone();
        resumed.streaming = true;
        assert!(!final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &resumed,
            DoneSignal::StableResponseText,
            true,
            false,
        ));

        let mut gone = stable.clone();
        gone.text = None;
        assert!(!final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &gone,
            DoneSignal::StableResponseText,
            false,
            false,
        ));
    }

    #[test]
    fn explicit_done_final_probe_requires_persistent_post_answer_affordance() {
        use super::final_probe_confirms_completion;
        use crate::providers::common::ResponseProbe;

        let initial = ResponseProbe {
            text: Some("complete response".into()),
            count: 1,
            populated_count: 1,
            post_answer_affordance: true,
            ..ResponseProbe::default()
        };
        let mut final_probe = initial.clone();
        final_probe.post_answer_affordance = false;
        assert!(!final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &final_probe,
            DoneSignal::StopControlDisappeared,
            true,
            true,
        ));
        // Providers without a validated fast-done signal may still finish
        // after the full configured fallback grace.
        assert!(final_probe_confirms_completion(
            initial.text.as_deref().unwrap(),
            initial.count,
            initial.populated_count,
            &final_probe,
            DoneSignal::StableResponseText,
            true,
            false,
        ));
    }

    #[test]
    fn completion_grace_duration_is_independent_of_poll_interval() {
        assert_eq!(
            ticks_for_grace(Duration::from_secs(15), DEFAULT_POLL_TICK),
            43
        );
        assert_eq!(
            ticks_for_grace(Duration::from_secs(1), DEFAULT_POLL_TICK),
            3
        );
        assert_eq!(
            ticks_for_grace(Duration::from_secs(15), Duration::from_millis(200)),
            75
        );
        assert_eq!(
            ticks_for_grace(Duration::from_secs(1), Duration::from_millis(200)),
            5
        );
    }
}

#[cfg(test)]
mod thread_support_tests {
    use super::{supports_url_addressable_threads, Provider};

    #[test]
    fn url_reopen_capability_comes_from_adapter_catalog() {
        for provider in [Provider::ChatGPT, Provider::Claude] {
            assert!(supports_url_addressable_threads(provider), "{provider:?}");
        }
        for provider in [
            Provider::Gemini,
            Provider::Grok,
            Provider::Manus,
            Provider::Qwen,
            Provider::Mistral,
            Provider::Perplexity,
            Provider::MetaAI,
            Provider::Lumo,
        ] {
            assert!(
                !supports_url_addressable_threads(provider),
                "unverified thread navigation must use replay: {provider:?}"
            );
        }
    }
}

#[cfg(test)]
mod provider_catalog_contract_tests {
    use super::{DoneSignal, Provider, ADAPTERS};
    use std::collections::HashSet;

    #[test]
    fn provider_catalog_names_are_unique_and_round_trip_exactly() {
        let providers = Provider::all();
        assert_eq!(providers.len(), 10, "the public provider catalog changed");

        let mut names = HashSet::new();
        for provider in providers {
            let name = provider.name();
            assert!(names.insert(name), "duplicate provider name: {name}");
            assert_eq!(Provider::from_name(name), Some(provider));
            assert!(
                Provider::from_name(&name.to_ascii_uppercase()).is_none(),
                "provider lookup should remain exact and case-sensitive: {name}"
            );
            assert!(
                provider.login_url().starts_with("https://"),
                "provider login URL must be HTTPS: {name}"
            );
        }
    }

    #[test]
    fn adapter_table_is_the_single_unique_provider_catalog() {
        assert_eq!(ADAPTERS.len(), 10);
        let mut ids = HashSet::new();
        let mut urls = HashSet::new();
        for spec in ADAPTERS {
            assert!(ids.insert(spec.id), "duplicate provider id: {}", spec.id);
            assert!(
                urls.insert(spec.url),
                "duplicate provider URL: {}",
                spec.url
            );
            assert_eq!(spec.provider.name(), spec.id);
            assert_eq!(spec.provider.login_url(), spec.url);
            assert_eq!(spec.selectors.url, spec.url);
            assert_eq!(spec.model_pairs, spec.selectors.model_pairs);
            let keywords: Vec<_> = spec.selectors.model_keywords.split('|').collect();
            let unique: HashSet<_> = keywords.iter().copied().collect();
            assert_eq!(
                keywords.len(),
                unique.len(),
                "duplicate model keyword for {}",
                spec.id
            );
            assert!(spec.url.starts_with("https://"));
        }
    }

    #[test]
    fn only_validated_catalog_entries_use_explicit_done_signals() {
        for spec in ADAPTERS {
            let expected = match spec.id {
                // These adapters have the explicit stop-control disappearance
                // plus post-answer-affordance completion contract.
                "claude" | "chatgpt" => DoneSignal::StopControlDisappeared,
                // Keep unvalidated providers on the conservative idle fallback.
                _ => DoneSignal::StableResponseText,
            };
            assert_eq!(
                spec.done, expected,
                "unexpected completion strategy for provider {}",
                spec.id
            );
        }
    }
    #[test]
    fn unknown_provider_names_do_not_silently_select_a_provider() {
        for name in ["", "unknown", "openai", "claude ", " Qwen"] {
            assert_eq!(
                Provider::from_name(name),
                None,
                "unexpected match for {name:?}"
            );
        }
    }
}

#[cfg(test)]
mod completion_pause_regression_tests {
    use super::{
        completion_ready, DeltaObservation, DoneSignal, ResponseDeltaTracker, COMPLETION_IDLE_TICKS,
    };
    use std::time::Duration;

    const POLL: Duration = Duration::from_millis(350);

    #[test]
    fn ten_second_mid_stream_pause_does_not_complete_a_response() {
        // 10 seconds is 29 polling intervals at the production cadence;
        // the conservative fallback must remain incomplete until ~15 seconds.
        let mut tracker = ResponseDeltaTracker::new(None);
        // Single-block content is held (nothing sealed yet), then static.
        assert_eq!(
            tracker.observe("partial answer"),
            DeltaObservation::Delta(String::new())
        );
        assert_eq!(tracker.flush(), "partial answer");
        let stable_ticks_during_pause = 29;
        assert_eq!(tracker.observe("partial answer"), DeltaObservation::Stable);
        assert!(!completion_ready(
            stable_ticks_during_pause,
            false,
            DoneSignal::StableResponseText,
            true,
            false,
            POLL,
            Duration::from_millis(15_000),
        ));
        assert!(completion_ready(
            COMPLETION_IDLE_TICKS,
            false,
            DoneSignal::StableResponseText,
            true,
            false,
            POLL,
            Duration::from_millis(15_000),
        ));
    }

    #[test]
    fn identical_consecutive_answers_wait_for_a_new_turn_idle_grace() {
        let mut tracker = ResponseDeltaTracker::new(Some("same answer".into()));
        assert_eq!(
            tracker.observe("same answer"),
            DeltaObservation::WaitingForNewResponse
        );
        // The reused DOM node may retain identical text; only the full
        // conservative idle window may release the previous answer as fallback.
        assert!(!completion_ready(
            COMPLETION_IDLE_TICKS - 1,
            false,
            DoneSignal::StableResponseText,
            true,
            false,
            POLL,
            Duration::from_millis(15_000),
        ));
        assert!(completion_ready(
            COMPLETION_IDLE_TICKS,
            false,
            DoneSignal::StableResponseText,
            true,
            false,
            POLL,
            Duration::from_millis(15_000),
        ));
    }
}

/// Synthetic, credential-free DOM contracts. These encode the selectors
/// documented in our adapter catalog; they are not live provider recordings.
/// Keep #814 open until delegated merged-main provider acceptance is recorded.
#[cfg(test)]
mod nine_provider_selector_fixture_tests {
    use super::{common, ADAPTERS};

    #[tokio::test]
    async fn every_catalog_provider_discovers_input_send_and_response_in_its_fixture() {
        let fixtures: &[(&str, &str, &str, &str)] = &[
            ("qwen", "<textarea placeholder='Ask Qwen'></textarea>", "<button aria-label='Send message'>Send</button>", "<div class='markdown-body'>SYNTHETIC_RESPONSE</div>"),
            ("metaai", "<div contenteditable='true' role='textbox'></div>", "<button aria-label='Send'>Send</button>", "<div data-testid='bot-message'>SYNTHETIC_RESPONSE</div>"),
            ("claude", "<div contenteditable='true' data-placeholder='Ask Claude'></div>", "<button aria-label='Send Message'>Send</button>", "<div data-testid='assistant-message'>SYNTHETIC_RESPONSE</div>"),
            ("chatgpt", "<textarea id='prompt-textarea'></textarea>", "<button data-testid='send-button'>Send</button>", "<div data-message-author-role='assistant'><div class='markdown'>SYNTHETIC_RESPONSE</div></div>"),
            ("gemini", "<rich-textarea aria-label='Prompt'></rich-textarea>", "<button aria-label='Send message'>Send</button>", "<model-response>SYNTHETIC_RESPONSE</model-response>"),
            ("grok", "<textarea placeholder='Ask Grok'></textarea>", "<button aria-label='Send'>Send</button>", "<div data-testid='grok-response'>SYNTHETIC_RESPONSE</div>"),
            ("manus", "<textarea placeholder='Ask Manus'></textarea>", "<button aria-label='Send'>Send</button>", "<div data-message-role='assistant'>SYNTHETIC_RESPONSE</div>"),
            ("mistral", "<textarea placeholder='Ask Le Chat'></textarea>", "<button aria-label='Send'>Send</button>", "<div class='markdown'>SYNTHETIC_RESPONSE</div>"),
            ("perplexity", "<textarea placeholder='Ask question'></textarea>", "<button aria-label='Submit'>Submit</button>", "<div data-testid='answer'>SYNTHETIC_RESPONSE</div>"),
            ("lumo", "<textarea class='composer' placeholder='Ask anything'></textarea>", "<button class='composer-submit-button__action'>Send</button>", "<div class='assistant-msg-container'>SYNTHETIC_RESPONSE</div>"),
        ];
        assert_eq!(fixtures.len(), ADAPTERS.len());
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        for (name, input, send, response) in fixtures {
            let spec = ADAPTERS
                .iter()
                .find(|spec| spec.id == *name)
                .expect("fixture provider must exist in catalog");
            let html = format!("<html><body>{input}{send}{response}</body></html>");
            let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
            let mut page = browser.new_page().await.unwrap();
            page.goto(&format!("data:text/html,{encoded}"))
                .await
                .unwrap();

            let groups = [
                ("input", spec.selectors.input),
                ("send", spec.selectors.send),
                ("response", spec.selectors.response),
            ];
            let observed = common::probe_selector_groups(&page, &groups);
            for (role, matched) in observed {
                assert!(
                    matched.is_some(),
                    "{name}: {role} selectors did not match the fixture"
                );
            }
            assert_eq!(
                common::response_text(&page, spec.selectors.response).as_deref(),
                Some("SYNTHETIC_RESPONSE"),
                "{name}: response extraction did not match the fixture"
            );
        }
    }

    #[test]
    fn all_catalog_providers_have_nonempty_distinct_selector_roles() {
        for spec in ADAPTERS {
            for (role, selectors) in [
                ("input", spec.selectors.input),
                ("send", spec.selectors.send),
                ("response", spec.selectors.response),
            ] {
                assert!(
                    !selectors.is_empty(),
                    "{} missing {} selectors",
                    spec.id,
                    role
                );
                let unique: std::collections::HashSet<_> = selectors.iter().collect();
                assert_eq!(
                    unique.len(),
                    selectors.len(),
                    "{} has repeated {} selectors",
                    spec.id,
                    role
                );
                assert!(
                    selectors.iter().all(|selector| !selector.trim().is_empty()),
                    "{} has empty {} selector",
                    spec.id,
                    role
                );
            }
        }
    }
}

#[cfg(test)]
mod generation_cancel_visibility_tests {
    use super::*;

    #[tokio::test]
    async fn inline_cancellation_refuses_unmarked_foreign_dom_even_with_real_stop() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <button aria-label="Stop generating"
                onclick="window.stopHits=(window.stopHits||0)+1">Stop</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let adapter = qwen::QwenAdapter {
            cfg: serde_yaml::from_str("name: qwen").unwrap(),
        };
        adapter.cancel_generation(&page);
        assert_eq!(
            page.evaluate("window.stopHits || 0").as_f64(),
            Some(0.0),
            "foreign page cannot borrow the Stop label to receive a click"
        );
        page.evaluate("document.documentElement.setAttribute('data-chat-gateway-test-fixture','')");
        adapter.cancel_generation(&page);
        assert_eq!(
            page.evaluate("window.stopHits || 0").as_f64(),
            Some(1.0),
            "only the explicitly marked offline test fixture may bypass HTTPS"
        );
        page.evaluate("document.documentElement.removeAttribute('data-chat-gateway-test-fixture')");
        adapter.cancel_generation(&page);
        assert_eq!(
            page.evaluate("window.stopHits || 0").as_f64(),
            Some(1.0),
            "removing the test-only marker must immediately restore rejection"
        );
    }

    #[tokio::test]
    async fn cancellation_skips_hidden_disabled_and_unrelated_stop_buttons() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html data-chat-gateway-test-fixture><body><button aria-label="Stop generating" style="display:none" onclick="window.hiddenClicks=(window.hiddenClicks||0)+1">Hidden</button><button aria-label="Stop sharing" onclick="window.unrelatedClicks=(window.unrelatedClicks||0)+1">Stop sharing</button><button aria-label="Stop generating" disabled onclick="window.disabledClicks=(window.disabledClicks||0)+1">Disabled</button><fieldset disabled><button aria-label="Stop generating" onclick="window.fieldsetClicks=(window.fieldsetClicks||0)+1">Disabled fieldset</button></fieldset><button aria-label="Stop generating" onclick="window.activeClicks=(window.activeClicks||0)+1">Stop</button></body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        let adapter = qwen::QwenAdapter {
            cfg: serde_yaml::from_str("name: qwen").unwrap(),
        };
        adapter.cancel_generation(&page);
        assert_eq!(
            page.evaluate("window.activeClicks || 0").as_f64(),
            Some(1.0)
        );
        assert_eq!(
            page.evaluate("window.hiddenClicks || 0").as_f64(),
            Some(0.0)
        );
        assert_eq!(
            page.evaluate("window.disabledClicks || 0").as_f64(),
            Some(0.0)
        );
        assert_eq!(
            page.evaluate("window.unrelatedClicks || 0").as_f64(),
            Some(0.0)
        );
        assert_eq!(
            page.evaluate("window.fieldsetClicks || 0").as_f64(),
            Some(0.0)
        );
    }

    #[tokio::test]
    async fn cancellation_ignores_opacity_zero_and_pointer_inert_stop_clones() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html data-chat-gateway-test-fixture><head><style>
            .transparent { opacity: 0; }
        </style></head><body>
            <button id="ghost" aria-label="Stop generating" class="transparent"
                onclick="window.ghostCount=(window.ghostCount||0)+1">Stop</button>
            <section class="transparent"><button id="ghost-child" aria-label="Stop generation"
                onclick="window.ghostChildCount=(window.ghostChildCount||0)+1">Stop</button></section>
            <button id="inert" aria-label="Stop responding" style="pointer-events:none"
                onclick="window.inertCount=(window.inertCount||0)+1">Stop</button>
            <section style="pointer-events:none"><button id="inert-child"
                aria-label="Stop generating" style="pointer-events:auto"
                onclick="window.inertChildCount=(window.inertChildCount||0)+1">Stop</button></section>
            <button id="real" aria-label="Stop generating"
                onclick="window.realCount=(window.realCount||0)+1">Stop</button>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let adapter = qwen::QwenAdapter {
            cfg: serde_yaml::from_str("name: qwen").unwrap(),
        };
        adapter.cancel_generation(&page);
        for field in [
            "ghostCount",
            "ghostChildCount",
            "inertCount",
            "inertChildCount",
        ] {
            let count = page.evaluate(&format!("window.{field} || 0"));
            assert_eq!(
                count.as_f64(),
                Some(0.0),
                "nonactionable {field} Stop must not be clicked"
            );
        }
        assert_eq!(page.evaluate("window.realCount || 0").as_f64(), Some(1.0));

        page.evaluate("document.querySelector('#real').hidden = true");
        adapter.cancel_generation(&page);
        assert_eq!(
            page.evaluate("window.realCount || 0").as_f64(),
            Some(1.0),
            "no candidate is actionable after hiding the only real Stop"
        );
    }
}

#[cfg(test)]
mod timeout_terminal_regression_tests {
    use super::*;

    #[tokio::test]
    async fn first_content_timeout_emits_only_a_typed_error_and_phase_metric() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form><textarea placeholder="Ask anything"></textarea><button type="button" aria-label="Send" onclick="document.querySelector('#stop').hidden=false">Send</button><button type="button" id="stop" aria-label="Stop generation" hidden onclick="window.cancelCount=(window.cancelCount||0)+1">Stop</button></form></body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        // This is an explicitly labelled offline fixture, not a foreign
        // provider route: real browser pages never receive this test marker.
        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );

        let adapter = Arc::new(qwen::QwenAdapter {
            cfg: serde_yaml::from_str("name: qwen\nmodels: [qwen]").unwrap(),
        });
        let metrics = crate::metrics::MetricsRegistry::default();
        let (tx, mut rx) = mpsc::channel(8);
        tokio::time::timeout(
            Duration::from_secs(8),
            run_send(
                adapter,
                &mut page,
                "SYNTHETIC_TIMEOUT".into(),
                Duration::from_secs(3),
                Duration::from_millis(50),
                ProviderSendPolicy {
                    completion_idle: Duration::from_millis(100),
                    provider_guard: crate::provider_guard::ProviderGuard::default(),
                    metrics: metrics.clone(),
                    request_id: None,
                    pre_reset_thread_id: None,
                    reset_landing_url: None,
                },
                tx,
            ),
        )
        .await
        .unwrap();

        let failure = rx
            .recv()
            .await
            .expect("timeout error was not sent")
            .unwrap_err();
        assert!(failure
            .downcast_ref::<common::ProviderTimeoutError>()
            .is_some());
        assert!(failure
            .to_string()
            .contains("did not return new assistant content"));
        assert!(rx.recv().await.is_none(), "timeout must not emit done");
        assert_eq!(
            page.evaluate("window.cancelCount || 0").as_f64(),
            Some(1.0),
            "generation timeout should attempt to stop the in-flight provider response"
        );
        let output = metrics.render_with_provider_states(&[]);
        assert!(output.contains(
            "gateway_provider_timeout_total{provider=\"qwen\",phase=\"first_content\"} 1"
        ));
        assert!(!output
            .contains("gateway_provider_timeout_total{provider=\"qwen\",phase=\"generation\"} 1"));
        assert!(!output
            .contains("gateway_provider_timeout_total{provider=\"qwen\",phase=\"submission\"} 1"));
    }
    #[tokio::test]
    async fn partial_content_timeout_keeps_generation_phase_and_never_emits_done() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><form>
            <textarea placeholder="Ask anything"></textarea>
            <button type="button" aria-label="Send" onclick="window.beginReply()">Send</button>
            <button type="button" id="stop" aria-label="Stop generation" hidden
                    onclick="window.cancelCount=(window.cancelCount||0)+1">Stop</button>
            </form><script>
              window.beginReply = () => {
                document.querySelector('#stop').hidden = false;
                const answer = document.createElement('div');
                answer.className = 'markdown-body';
                answer.textContent = 'partial fixture\n\nanswer';
                document.body.appendChild(answer);
              };
            </script></body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        // This is an explicitly labelled offline fixture, not a foreign
        // provider route: real browser pages never receive this test marker.
        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );
        let adapter = Arc::new(qwen::QwenAdapter {
            cfg: serde_yaml::from_str("name: qwen\nmodels: [qwen]").unwrap(),
        });
        let metrics = crate::metrics::MetricsRegistry::default();
        let (tx, mut rx) = mpsc::channel(8);
        tokio::time::timeout(
            Duration::from_secs(8),
            run_send(
                adapter,
                &mut page,
                "SYNTHETIC_PARTIAL".into(),
                Duration::from_secs(3),
                Duration::from_millis(50),
                ProviderSendPolicy {
                    completion_idle: Duration::from_millis(100),
                    provider_guard: crate::provider_guard::ProviderGuard::default(),
                    metrics: metrics.clone(),
                    request_id: None,
                    pre_reset_thread_id: None,
                    reset_landing_url: None,
                },
                tx,
            ),
        )
        .await
        .unwrap();

        let first = rx
            .recv()
            .await
            .expect("partial output is retained")
            .unwrap();
        assert!(!first.done);
        // Only the sealed block streams; the trailing block stays held.
        assert_eq!(first.content, "partial fixture\n\n");
        let failure = rx
            .recv()
            .await
            .expect("timeout follows partial output")
            .unwrap_err();
        assert!(failure
            .downcast_ref::<common::ProviderTimeoutError>()
            .is_some());
        assert!(failure.to_string().contains("did not complete"));
        assert!(
            rx.recv().await.is_none(),
            "partial reply cannot complete after timeout"
        );
        assert_eq!(page.evaluate("window.cancelCount || 0").as_f64(), Some(1.0));
        let output = metrics.render_with_provider_states(&[]);
        assert!(output
            .contains("gateway_provider_timeout_total{provider=\"qwen\",phase=\"generation\"} 1"));
        assert!(!output.contains(
            "gateway_provider_timeout_total{provider=\"qwen\",phase=\"first_content\"} 1"
        ));
    }

    #[tokio::test]
    async fn challenge_during_typing_returns_typed_manual_blocker() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body><textarea placeholder="Ask anything" oninput="document.body.insertAdjacentHTML('beforeend','<p>Verify you are human</p>'); this.remove()"></textarea></body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        // This is an explicitly labelled offline fixture, not a foreign
        // provider route: real browser pages never receive this test marker.
        page.evaluate(
            "document.documentElement.setAttribute('data-chat-gateway-test-fixture', '')",
        );

        let adapter = Arc::new(qwen::QwenAdapter {
            cfg: serde_yaml::from_str("name: qwen\nmodels: [qwen]").unwrap(),
        });
        let guard = crate::provider_guard::ProviderGuard::default();
        let (tx, mut rx) = mpsc::channel(8);
        tokio::time::timeout(
            Duration::from_secs(5),
            run_send(
                adapter,
                &mut page,
                "synthetic prompt".into(),
                Duration::from_secs(3),
                Duration::from_millis(50),
                ProviderSendPolicy {
                    completion_idle: Duration::from_millis(100),
                    provider_guard: guard.clone(),
                    metrics: crate::metrics::MetricsRegistry::default(),
                    request_id: None,
                    pre_reset_thread_id: None,
                    reset_landing_url: None,
                },
                tx,
            ),
        )
        .await
        .unwrap();

        let error = rx
            .recv()
            .await
            .expect("expected a challenge error")
            .unwrap_err();
        assert!(
            error.downcast_ref::<ProviderChallengeError>().is_some(),
            "the challenge during typing must not look like a generic composer failure"
        );
        assert_eq!(
            guard.provider_disabled_reason("qwen"),
            Some("challenge page detected; manual review required")
        );
        assert!(rx.recv().await.is_none(), "challenge must not emit done");
    }
}

#[cfg(test)]
mod live_dom_send_tests {
    use super::*;
    async fn exercise_composer(adapter: Arc<dyn SiteAdapter>, markup: &str, input: &str) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let button = if input == "#mobile-composer-prompt" {
            r#"<button id="fixture-send" type="button" aria-label="Send message">Send</button>"#
        } else {
            r#"<button id="fixture-send" type="button" data-testid="send-button" aria-label="Send">Send</button>"#
        };
        let html = format!(
            r#"<html data-chat-gateway-test-fixture><body><script>globalThis.fixtureLoaded=true</script><form><button id="unrelated-send" type="button" aria-label="Send message">Other</button></form><form>{markup}{button}</form></body></html>"#
        );
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        let js = r#"(() => {
          globalThis.unrelatedClicked = false;
          // A data: fixture cannot reach the real first-party account service.
          // Exercise the *actual* ChatGPT readiness fetch with a deliberately
          // synthetic, verified session; never skip or bypass that guard.
          globalThis.fixtureAuthChecks = 0;
          globalThis.fetch = async (url, options) => {
            if (url !== '/api/auth/session' || options?.credentials !== 'include' ||
                options?.cache !== 'no-store' || !options?.signal) {
              throw new Error('Unexpected fixture session request');
            }
            globalThis.fixtureAuthChecks++;
            return new Response(JSON.stringify({
              user:{fixture:true}, accessToken:'not-a-real-token',
              expires:new Date(Date.now() + 60000).toISOString()
            }));
          };
          document.getElementById('unrelated-send').addEventListener('click', () => {globalThis.unrelatedClicked=true;});
          document.getElementById('fixture-send').addEventListener('click', () => {
            globalThis.fixtureClicked = true;
            setTimeout(() => {
              globalThis.fixtureTimerFired = true;
              const outer = document.createElement('div');
              outer.setAttribute('data-message-author-role', 'assistant');
              const text = document.createElement('div'); text.setAttribute('class', 'markdown');
              text.textContent = document.querySelector(__INPUT__).value;
              outer.appendChild(text); document.body.appendChild(outer);
            }, 30);
          });
          return true;
        })()"#
            .replace("__INPUT__", &serde_json::to_string(input).unwrap());
        assert_eq!(page.evaluate(&js), serde_json::json!(true));
        let chatgpt_fixture = adapter.name() == "chatgpt";
        let (tx, mut rx) = mpsc::channel(32);
        tokio::time::timeout(
            Duration::from_secs(5),
            run_send(
                adapter,
                &mut page,
                "SYNTHETIC_ASYNC_OK".into(),
                Duration::from_secs(4),
                Duration::from_millis(50),
                ProviderSendPolicy {
                    completion_idle: Duration::from_millis(100),
                    provider_guard: crate::provider_guard::ProviderGuard::default(),
                    metrics: crate::metrics::MetricsRegistry::default(),
                    request_id: None,
                    pre_reset_thread_id: None,
                    reset_landing_url: None,
                },
                tx,
            ),
        )
        .await
        .unwrap();
        let mut text = String::new();
        let mut done = false;
        while let Some(chunk) = rx.recv().await {
            let chunk = chunk.unwrap();
            text.push_str(&chunk.content);
            done |= chunk.done;
        }
        assert_eq!(text, "SYNTHETIC_ASYNC_OK");
        assert!(done);
        if chatgpt_fixture {
            assert_eq!(
                page.evaluate("globalThis.fixtureAuthChecks").as_f64(),
                Some(1.0),
                "the real first-party readiness guard must run before fixture Send"
            );
        }
        assert_eq!(
            page.evaluate("globalThis.unrelatedClicked"),
            serde_json::json!(false)
        );
        assert_eq!(page.evaluate("document.getElementById('autosizer') ? document.getElementById('autosizer').value : 'DO_NOT_TOUCH'"),serde_json::json!("DO_NOT_TOUCH"));
    }
    #[tokio::test]
    async fn real_adapter_observes_asynchronous_response_in_the_pinned_browser() {
        let adapter = Arc::new(chatgpt::ChatGPTAdapter {
            cfg: serde_yaml::from_str("name: chatgpt\nmodels: [gpt]").unwrap(),
        });
        exercise_composer(
            adapter,
            r#"<textarea id="prompt-textarea"></textarea>"#,
            "#prompt-textarea",
        )
        .await;
    }
    #[tokio::test]
    async fn current_chatgpt_mobile_composer_produces_a_real_adapter_response() {
        let adapter = Arc::new(chatgpt::ChatGPTAdapter {
            cfg: serde_yaml::from_str("name: chatgpt\nmodels: [gpt]").unwrap(),
        });
        exercise_composer(adapter,r#"<textarea id="mobile-composer-prompt" name="prompt" placeholder="Ask ChatGPT" aria-label="Chat with ChatGPT"></textarea>"#,"#mobile-composer-prompt").await;
    }
    #[tokio::test]
    async fn current_grok_labelled_composer_avoids_the_hidden_autosizer() {
        let adapter = Arc::new(grok::GrokAdapter {
            cfg: serde_yaml::from_str("name: grok\nmodels: [grok]").unwrap(),
        });
        exercise_composer(adapter,r#"<textarea id="autosizer" aria-hidden="true" style="visibility:hidden">DO_NOT_TOUCH</textarea><textarea aria-label="Ask Grok anything"></textarea>"#,r#"textarea[aria-label="Ask Grok anything"]"#).await;
    }
}

#[cfg(test)]
mod image_only_send_terminal_tests {
    use super::{run_send, AdapterSelectors, ProviderSendPolicy, SiteAdapter};
    use crate::providers::common::{self, EffectiveSelectorSet, SelectorSet};
    use anyhow::Result;
    use obscura_core::Page;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::mpsc;

    struct ImageOnlyAdapter {
        cfg: crate::config::ProviderConfig,
    }

    #[async_trait::async_trait(?Send)]
    impl SiteAdapter for ImageOnlyAdapter {
        fn name(&self) -> &str {
            "metaai"
        }

        fn aliases(&self) -> &[String] {
            &self.cfg.models
        }

        async fn discover_models(&self, _page: &mut Page) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        async fn send_prompt(&self, page: &mut Page, _prompt: &str) -> Result<()> {
            page.evaluate(
                r#"document.body.insertAdjacentHTML('beforeend',
                '<article><div class="answer"><img alt="synthetic private alt" src="data:image/gif;base64,R0lGODlhAQABAAD/ACwAAAAAAQABAAACADs=" style="width:128px;height:128px"></div></article>')"#,
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(())
        }

        fn response_text(&self, _page: &Page) -> Option<String> {
            None
        }

        fn response_probe(&self, page: &Page, challenge: bool) -> common::ResponseProbe {
            common::response_probe(page, &[".answer"], challenge)
        }

        fn selectors(&self) -> AdapterSelectors {
            self.effective_selectors().adapter_selectors()
        }

        fn selector_set(&self) -> &SelectorSet {
            &crate::providers::metaai::SELECTORS
        }

        fn effective_selectors(&self) -> EffectiveSelectorSet {
            crate::providers::metaai::SELECTORS.effective(&self.cfg.selectors)
        }
    }

    #[tokio::test]
    async fn new_image_only_turn_returns_typed_error_instead_of_generation_timeout() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html data-chat-gateway-test-fixture><body><article><div class='answer'>old synthetic answer</div></article></body></html>")
            .await
            .unwrap();
        let adapter: Arc<dyn SiteAdapter> = Arc::new(ImageOnlyAdapter {
            cfg: serde_yaml::from_str("name: metaai").unwrap(),
        });
        let (sender, mut receiver) = mpsc::channel(8);
        run_send(
            adapter,
            &mut page,
            "synthetic image-only request".to_owned(),
            Duration::from_secs(1),
            Duration::from_millis(10),
            ProviderSendPolicy {
                completion_idle: Duration::from_millis(30),
                provider_guard: crate::provider_guard::ProviderGuard::default(),
                metrics: crate::metrics::MetricsRegistry::default(),
                request_id: None,
                pre_reset_thread_id: None,
                reset_landing_url: None,
            },
            sender,
        )
        .await;
        let error = receiver
            .recv()
            .await
            .expect("image-only turn must produce a terminal result")
            .expect_err("image-only content must not be committed as an empty success");
        assert!(error
            .downcast_ref::<common::ProviderUnsupportedOutputError>()
            .is_some());
        assert!(!error.to_string().contains("synthetic private alt"));
        assert!(!error.to_string().contains("data:image"));
        assert!(receiver.try_recv().is_err());
    }
}

#[cfg(test)]
mod modality_catalog_tests {
    use super::ADAPTERS;
    use crate::chat_backend::multimodal::Modality;

    #[test]
    fn every_registered_adapter_declares_conservative_input_and_output_modalities() {
        let mut ids: Vec<_> = ADAPTERS.iter().map(|adapter| adapter.id).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            [
                "chatgpt",
                "claude",
                "gemini",
                "grok",
                "lumo",
                "manus",
                "metaai",
                "mistral",
                "perplexity",
                "qwen",
            ],
            "every registered provider must have exactly one explicit modality declaration"
        );

        for adapter in ADAPTERS {
            assert_eq!(
                adapter.input_modalities,
                &[Modality::Text],
                "{} input capability must remain explicit and conservative",
                adapter.id
            );
            assert_eq!(
                adapter.output_modalities,
                &[Modality::Text],
                "{} output capability must remain explicit and conservative",
                adapter.id
            );
        }
    }
}

#[cfg(test)]
mod support_matrix_tests {
    use super::ADAPTERS;
    use crate::chat_backend::multimodal::Modality;
    use std::collections::{BTreeMap, BTreeSet};

    const MATRIX: &str = include_str!("../../docs/MULTIMODAL_SUPPORT_MATRIX.md");

    fn modality_name(modality: &Modality) -> String {
        serde_json::to_value(modality)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .expect("modality serializes as a string")
    }

    fn set(cell: &str) -> BTreeSet<String> {
        cell.split(',')
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// The published support matrix is documentation users rely on to
    /// decide what to send. It must never claim more (or less) than the
    /// adapter contracts the router actually enforces.
    #[test]
    fn declared_modalities_match_adapter_contracts() {
        let (_, rest) = MATRIX
            .split_once("<!-- adapter-modalities:begin -->")
            .expect("matrix begin marker");
        let (table, _) = rest
            .split_once("<!-- adapter-modalities:end -->")
            .expect("matrix end marker");
        let mut documented = BTreeMap::new();
        for row in table.lines().filter(|line| line.starts_with('|')).skip(2) {
            let cells: Vec<&str> = row.trim_matches('|').split('|').map(str::trim).collect();
            assert_eq!(cells.len(), 3, "malformed matrix row: {row}");
            let previous = documented.insert(cells[0].to_owned(), (set(cells[1]), set(cells[2])));
            assert!(previous.is_none(), "duplicate matrix row: {}", cells[0]);
        }

        let declared: BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)> = ADAPTERS
            .iter()
            .map(|spec| {
                (
                    spec.id.to_owned(),
                    (
                        spec.input_modalities.iter().map(modality_name).collect(),
                        spec.output_modalities.iter().map(modality_name).collect(),
                    ),
                )
            })
            .collect();
        assert_eq!(
            documented, declared,
            "docs/MULTIMODAL_SUPPORT_MATRIX.md must list exactly the adapter modality contracts"
        );
    }
}

#[cfg(test)]
mod provider_refusal_send_terminal_tests {
    use super::{run_send, AdapterSelectors, ProviderSendPolicy, SiteAdapter};
    use crate::providers::common::{self, EffectiveSelectorSet, SelectorSet};
    use anyhow::Result;
    use obscura_core::Page;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc;

    /// After Send the provider stream refuses the turn (the bridge counts a
    /// refusal frame) and no reply ever renders, optionally with a blank
    /// placeholder, as on the live Meta AI page.
    struct RefusingAdapter {
        cfg: crate::config::ProviderConfig,
        placeholder: bool,
        /// Page counter the bridge raises after Send.
        counter: &'static str,
        answer_on_follow_up: bool,
        sends: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait::async_trait(?Send)]
    impl SiteAdapter for RefusingAdapter {
        fn name(&self) -> &str {
            "metaai"
        }
        fn aliases(&self) -> &[String] {
            &self.cfg.models
        }
        async fn discover_models(&self, _page: &mut Page) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        async fn send_prompt(&self, page: &mut Page, prompt: &str) -> Result<()> {
            self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.answer_on_follow_up && prompt == "continue" {
                page.evaluate(r#"document.body.insertAdjacentHTML('beforeend', '<article><div class="answer">synthetic continued answer</div></article>')"#);
                return Ok(());
            }
            if self.placeholder {
                page.evaluate(
                    r#"document.body.insertAdjacentHTML('beforeend', '<article><div class="answer"></div></article>')"#,
                );
            }
            let name = format!("globalThis.__chatGateway{}", self.counter);
            page.evaluate(&format!("{name} = (Number({name}) || 0) + 1"));
            Ok(())
        }
        fn response_text(&self, _page: &Page) -> Option<String> {
            None
        }
        fn response_probe(&self, page: &Page, challenge: bool) -> common::ResponseProbe {
            common::response_probe(page, &[".answer"], challenge)
        }
        fn selectors(&self) -> AdapterSelectors {
            self.effective_selectors().adapter_selectors()
        }
        fn selector_set(&self) -> &SelectorSet {
            &crate::providers::metaai::SELECTORS
        }
        fn effective_selectors(&self) -> EffectiveSelectorSet {
            crate::providers::metaai::SELECTORS.effective(&self.cfg.selectors)
        }
    }

    async fn run(placeholder: bool, prior_refusals: u32) -> (anyhow::Error, Duration) {
        let (result, elapsed, _) =
            run_with(placeholder, prior_refusals, "ProviderRefusals", false).await;
        (result.expect_err("refused turn must not succeed"), elapsed)
    }

    async fn run_with(
        placeholder: bool,
        prior_refusals: u32,
        counter: &'static str,
        answer_on_follow_up: bool,
    ) -> (Result<String, anyhow::Error>, Duration, u32) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html data-chat-gateway-test-fixture><body><article><div class='answer'>old synthetic answer</div></article></body></html>")
            .await
            .unwrap();
        // A refusal from an EARLIER turn on the same page must not end this one
        // by itself; only an increase after the pre-send baseline counts.
        page.evaluate(&format!(
            "globalThis.__chatGateway{counter} = {prior_refusals}"
        ));
        let sends = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let adapter: Arc<dyn SiteAdapter> = Arc::new(RefusingAdapter {
            cfg: serde_yaml::from_str("name: metaai").unwrap(),
            placeholder,
            counter,
            answer_on_follow_up,
            sends: sends.clone(),
        });
        let (sender, mut receiver) = mpsc::channel(8);
        let started = Instant::now();
        run_send(
            adapter,
            &mut page,
            "synthetic refused request".to_owned(),
            Duration::from_secs(20),
            Duration::from_millis(10),
            ProviderSendPolicy {
                completion_idle: Duration::from_millis(30),
                provider_guard: crate::provider_guard::ProviderGuard::default(),
                metrics: crate::metrics::MetricsRegistry::default(),
                request_id: None,
                pre_reset_thread_id: None,
                reset_landing_url: None,
            },
            sender,
        )
        .await;
        let mut text = String::new();
        let mut failure = None;
        while let Some(item) = receiver.recv().await {
            match item {
                Ok(chunk) => text.push_str(&format!("{chunk:?}")),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        (
            failure.map_or(Ok(text), Err),
            started.elapsed(),
            sends.load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    #[tokio::test]
    async fn a_turn_that_finished_without_an_answer_ends_at_once_and_is_no_refusal() {
        for (placeholder, prior) in [(false, 0), (true, 2)] {
            let (result, elapsed, sends) =
                run_with(placeholder, prior, "EmptyReplies", false).await;
            let error = result.expect_err("empty turn must not succeed");
            assert!(error.to_string().contains("without an answer"), "{error}");
            assert!(error
                .downcast_ref::<common::ProviderRefusedError>()
                .is_none());
            assert_eq!(sends, 2, "one same-thread follow-up");
            assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        }
    }

    #[tokio::test]
    async fn a_refused_turn_is_answered_after_one_same_thread_follow_up() {
        let (result, elapsed, sends) = run_with(false, 0, "ProviderRefusals", true).await;
        let text = result.expect("the follow-up answer is returned");
        assert!(text.contains("synthetic continued answer"), "{text}");
        assert_eq!(sends, 2);
        assert!(elapsed < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_turn_refused_again_after_the_follow_up_ends_with_the_typed_error() {
        let (result, _, sends) = run_with(false, 0, "ProviderRefusals", false).await;
        let error = result.expect_err("still refused");
        assert!(
            error
                .downcast_ref::<common::ProviderRefusedError>()
                .is_some(),
            "{error}"
        );
        assert_eq!(sends, 2);
    }

    #[tokio::test]
    async fn refused_turn_ends_immediately_with_typed_error() {
        for (placeholder, prior) in [(false, 0), (true, 0), (false, 3)] {
            let (error, elapsed) = run(placeholder, prior).await;
            assert!(
                error
                    .downcast_ref::<common::ProviderRefusedError>()
                    .is_some(),
                "placeholder={placeholder} prior={prior}: {error}"
            );
            assert!(
                elapsed < Duration::from_secs(5),
                "must not wait for the generation timeout: {elapsed:?}"
            );
        }
    }
}

#[cfg(test)]
mod chatgpt_reply_stream_loop_tests {
    use super::chatgpt::reply_stream::ReplyStream;
    use super::{run_send_loop, AdapterSelectors, ProviderSendPolicy, SiteAdapter};
    use crate::providers::common::{self, EffectiveSelectorSet, SelectorSet};
    use anyhow::Result;
    use obscura_core::Page;
    use std::{
        sync::{
            atomic::{AtomicU32, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };
    use tokio::sync::mpsc;

    const ANSWER: &str =
        "I will read it.\n\n```tool_call\n{\"name\":\"read\"}\n```\n\n- first\n- last";

    /// The page after ChatGPT's class rename (#2026): only single elements of
    /// the answer match, and generation has visibly ended before the reply
    /// stream arrives.
    struct RenamedPage {
        cfg: crate::config::ProviderConfig,
        source: Arc<Mutex<ReplyStream>>,
        probes: AtomicU32,
        /// The page draws the answer only after the stream delivered it.
        draws_late: bool,
    }

    const DRAW: &str = r#"document.body.insertAdjacentHTML('beforeend',
        '<div class="x1"><p class="a markdown-prose-text">I will read it.</p><ul><li class="b markdown-prose-text">first</li><li class="b markdown-prose-text">last</li></ul></div>')"#;

    #[async_trait::async_trait(?Send)]
    impl SiteAdapter for RenamedPage {
        fn name(&self) -> &str {
            "chatgpt"
        }
        fn aliases(&self) -> &[String] {
            &self.cfg.models
        }
        async fn discover_models(&self, _page: &mut Page) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        async fn send_prompt(&self, page: &mut Page, _prompt: &str) -> Result<()> {
            self.source.lock().unwrap().request_started();
            if !self.draws_late {
                page.evaluate(DRAW);
            }
            Ok(())
        }
        fn response_text(&self, _page: &Page) -> Option<String> {
            None
        }
        fn response_probe(&self, page: &Page, challenge: bool) -> common::ResponseProbe {
            let probe = self.probes.fetch_add(1, Ordering::Relaxed);
            if probe == 32 && self.draws_late {
                page.evaluate(DRAW);
            }
            if probe == 30 {
                let event = serde_json::json!({"v": {"message": {
                    "id": "m", "author": {"role": "assistant"}, "recipient": "all",
                    "channel": "final",
                    "content": {"content_type": "text", "parts": [ANSWER]}
                }}});
                self.source
                    .lock()
                    .unwrap()
                    .response_finished(format!("data: {event}\n\ndata: [DONE]\n\n").as_bytes());
            }
            common::response_probe(page, super::chatgpt::SELECTORS.response, challenge)
        }
        fn selectors(&self) -> AdapterSelectors {
            self.effective_selectors().adapter_selectors()
        }
        fn selector_set(&self) -> &SelectorSet {
            &super::chatgpt::SELECTORS
        }
        fn effective_selectors(&self) -> EffectiveSelectorSet {
            super::chatgpt::SELECTORS.effective(&self.cfg.selectors)
        }
    }

    #[tokio::test]
    async fn the_whole_streamed_answer_is_delivered_not_the_last_page_element() {
        assert_eq!(delivered(false).await, ANSWER);
    }

    #[tokio::test]
    async fn an_answer_the_page_draws_after_the_stream_is_delivered_once() {
        assert_eq!(delivered(true).await, ANSWER);
    }

    async fn delivered(draws_late: bool) -> String {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html data-chat-gateway-test-fixture><body></body></html>")
            .await
            .unwrap();
        let source = Arc::new(Mutex::new(ReplyStream::default()));
        let adapter: Arc<dyn SiteAdapter> = Arc::new(RenamedPage {
            cfg: serde_yaml::from_str("name: chatgpt").unwrap(),
            source: Arc::clone(&source),
            probes: AtomicU32::new(0),
            draws_late,
        });
        let (sender, mut receiver) = mpsc::channel(32);
        run_send_loop(
            adapter,
            &mut page,
            "synthetic request".to_owned(),
            Duration::from_secs(20),
            Duration::from_millis(10),
            ProviderSendPolicy {
                completion_idle: Duration::from_millis(30),
                provider_guard: crate::provider_guard::ProviderGuard::default(),
                metrics: crate::metrics::MetricsRegistry::default(),
                request_id: None,
                pre_reset_thread_id: None,
                reset_landing_url: None,
            },
            sender,
            &mut None,
            Some(source.as_ref()),
        )
        .await;
        let mut text = String::new();
        while let Some(chunk) = receiver.recv().await {
            text.push_str(&chunk.expect("the turn succeeds").content);
        }
        text
    }
}

#[cfg(test)]
mod provider_dom_tests {
    use super::{chatgpt, common, metaai, ADAPTERS};

    #[test]
    fn every_adapter_has_exactly_one_provider_dom_file() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("provider-dom");
        let mut files: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "yaml"))
            .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
            .collect();
        let mut ids: Vec<String> = ADAPTERS.iter().map(|spec| spec.id.to_owned()).collect();
        files.sort();
        ids.sort();
        assert_eq!(files, ids, "provider-dom/<id>.yaml per adapter, no strays");
    }

    #[test]
    fn page_scripts_receive_every_provider_dom_selector() {
        for source in [
            include_str!("metaai_composer_pointer.js"),
            include_str!("metaai_keyboard_send.js"),
            include_str!("metaai_paste.js"),
            include_str!("metaai_user_turn.js"),
        ] {
            let script = metaai::page_script(source);
            assert!(!script.contains("__METAAI_"), "unfilled Meta AI selector");
        }
        assert!(metaai::page_script(include_str!("metaai_user_turn.js"))
            .contains(&common::js_string(metaai::dom::LEXICAL_EDITOR)));
        let rendered = common::response_rendered_text_js();
        assert!(
            !rendered.contains("__CHATGPT_"),
            "unfilled ChatGPT selector"
        );
        assert!(rendered.contains(&common::js_string(chatgpt::dom::MARKDOWN_BLOCK)));
    }
}

#[cfg(test)]
mod client_tool_capability_tests {
    use super::*;

    #[test]
    fn only_providers_with_live_evidence_claim_client_tools() {
        for spec in ADAPTERS {
            let expected = if spec.id == "chatgpt" {
                CapabilitySupport::Supported
            } else {
                CapabilitySupport::Unknown
            };
            assert_eq!(spec.client_tools.support, expected, "{}", spec.id);
            assert!(!spec.client_tools.evidence.is_empty(), "{}", spec.id);
            let json = capabilities_json(spec.id).unwrap();
            assert_eq!(json["input"], serde_json::json!(["text"]), "{}", spec.id);
            assert_eq!(json["output"], serde_json::json!(["text"]), "{}", spec.id);
        }
        assert_eq!(
            capabilities_json("chatgpt").unwrap()["client_tools"],
            "supported"
        );
        assert_eq!(
            capabilities_json("metaai").unwrap()["client_tools"],
            "unknown"
        );
        assert!(capabilities_json("nonexistent").is_none());
    }
}
