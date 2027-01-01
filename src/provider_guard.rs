//! Provider request pacing and fail-closed challenge-page circuit breaker.
use obscura_core::Page;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// A limit signal after fewer requests than this today says nothing about
/// a daily total (rolling windows, temporary limits), so no cap is learned
/// from it (#2133). Probing still stops for the rest of the day.
const MIN_REQUESTS_TO_LEARN_CAP: u32 = 10;
/// After a usage-limit signal, one request is let through this long after
/// it, in turn, before the UTC day ends (owner, 2026-12-27: Lumo's limit
/// looked weekly but reset within a day). Lumo checks its own limits before
/// typing, so a probe that is still limited never sends the prompt.
const LIMIT_PROBE_AFTER: [Duration; 3] = [
    Duration::from_secs(5 * 3600),
    Duration::from_secs(10 * 3600),
    Duration::from_secs(24 * 3600),
];

/// The configured daily_request_cap was reached; the provider was not contacted.
#[derive(Debug)]
pub struct DailyCapReachedError {
    pub provider: String,
}

impl std::fmt::Display for DailyCapReachedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "provider '{}' reached its daily request cap",
            self.provider
        )
    }
}

impl std::error::Error for DailyCapReachedError {}

#[derive(Debug)]
struct ProviderBudget {
    next_start: Instant,
    utc_day: u64,
    daily_requests: u32,
    disabled_reason: Option<&'static str>,
    effective_cap: Option<u32>,
    limit_signal_day: Option<u64>,
    learned_cap: Option<u32>,
    /// When the current usage-limit episode began, and how many re-probes
    /// of [`LIMIT_PROBE_AFTER`] it has used.
    limit_signal_at: Option<Instant>,
    limit_probes: usize,
}

impl ProviderBudget {
    fn unused() -> Self {
        Self {
            next_start: Instant::now(),
            utc_day: current_utc_day(),
            daily_requests: 0,
            disabled_reason: None,
            effective_cap: None,
            limit_signal_day: None,
            limit_signal_at: None,
            limit_probes: 0,
            learned_cap: None,
        }
    }
}

/// [`ProviderBudget`] in wall-clock terms, so another process can go on
/// counting. Numbers only: no prompt, account or credential data.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProviderLimits {
    pub(crate) utc_day: u64,
    pub(crate) daily_requests: u32,
    pub(crate) next_start_ms: i64,
    pub(crate) effective_cap: Option<u32>,
    pub(crate) learned_cap: Option<u32>,
    pub(crate) limit_signal_day: Option<u64>,
    pub(crate) limit_signal_at_ms: Option<i64>,
    pub(crate) limit_probes: usize,
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().min(i64::MAX as u128) as i64
        })
}

fn read_pauses(path: &std::path::Path) -> HashMap<String, u64> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// A quota reservation is not an admitted request until its paced wait ends.
/// Dropping a canceled async future releases only its matching UTC-day slot.
/// The conservative next_start timestamp is retained to preserve spacing.
struct PendingRequestReservation {
    budgets: Arc<Mutex<HashMap<String, ProviderBudget>>>,
    provider: String,
    utc_day: u64,
    committed: bool,
}

impl Drop for PendingRequestReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Ok(mut budgets) = self.budgets.lock() {
            if let Some(budget) = budgets.get_mut(&self.provider) {
                if budget.utc_day == self.utc_day {
                    budget.daily_requests = budget.daily_requests.saturating_sub(1);
                }
            }
        }
    }
}

/// Provider-scoped runtime guard. Clones share state within one gateway
/// instance; separate gateway instances no longer share process-global budgets.
#[derive(Clone, Debug, Default)]
pub struct ProviderGuard {
    budgets: Arc<Mutex<HashMap<String, ProviderBudget>>>,
    /// Where challenge pauses are kept across restarts (#2223). Unset in
    /// tests and when no data directory exists; clones share it.
    pause_file: Arc<std::sync::OnceLock<std::path::PathBuf>>,
}

/// The reason shown for a challenge pause restored after a restart.
const RESTORED_CHALLENGE_REASON: &str =
    "challenge page detected before restart; manual review required";

impl ProviderGuard {
    /// Reserve a paced request slot. Enforces a UTC-day cap before sending.
    #[cfg(test)]
    #[cfg(test)]
    pub async fn wait_for_request_slot(
        &self,
        provider: &str,
        min_interval_ms: u64,
        daily_cap: u32,
    ) -> anyhow::Result<()> {
        self.wait_for_request_slot_probing(provider, min_interval_ms, daily_cap, daily_cap)
            .await
    }

    pub async fn wait_for_request_slot_probing(
        &self,
        provider: &str,
        min_interval_ms: u64,
        daily_cap: u32,
        ceiling: u32,
    ) -> anyhow::Result<()> {
        if min_interval_ms == 0 || daily_cap == 0 {
            anyhow::bail!("provider pacing interval and daily cap must be greater than zero");
        }
        let now = Instant::now();
        let utc_day = current_utc_day();
        let (wait, jitter_ms) = {
            let mut map = self
                .budgets
                .lock()
                .map_err(|_| anyhow::anyhow!("provider pacing state is unavailable"))?;
            let entry = map
                .entry(provider.to_owned())
                .or_insert_with(ProviderBudget::unused);
            if let Some(reason) = entry.disabled_reason {
                anyhow::bail!("provider '{provider}' is disabled: {reason}");
            }
            if entry.utc_day != utc_day {
                entry.utc_day = utc_day;
                entry.daily_requests = 0;
                entry.effective_cap = entry.learned_cap;
            }
            let cap = entry.effective_cap.unwrap_or(daily_cap);
            if entry.daily_requests >= cap {
                let signalled_today = entry.limit_signal_day == Some(utc_day);
                let probe_due = entry.limit_signal_at.is_some_and(|at| {
                    LIMIT_PROBE_AFTER
                        .get(entry.limit_probes)
                        .is_some_and(|after| now.saturating_duration_since(at) >= *after)
                });
                if probe_due {
                    entry.limit_probes += 1;
                    tracing::info!(
                        provider,
                        probe = entry.limit_probes,
                        "provider usage limit: re-probing"
                    );
                } else if !signalled_today && cap < ceiling {
                    let raised = cap.saturating_add((cap / 2).max(1)).min(ceiling);
                    entry.effective_cap = Some(raised);
                    tracing::info!(
                        provider,
                        from = cap,
                        to = raised,
                        "provider daily cap probed upward (#2060)"
                    );
                } else {
                    return Err(anyhow::Error::new(DailyCapReachedError {
                        provider: provider.to_owned(),
                    }));
                }
            }
            entry.daily_requests += 1;
            let scheduled = entry.next_start.max(now);
            // Reserve the full jitter window so the actual start-to-start gap
            // can never be shorter than the configured minimum interval.
            entry.next_start =
                scheduled + Duration::from_millis(min_interval_ms.saturating_add(250));
            let wait = scheduled.saturating_duration_since(now);
            let jitter_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_millis()
                % 251;
            (wait, jitter_ms)
        };
        // Scope the permit across await: an abort/timeout must not silently
        // spend a provider's daily request quota without admitting work.
        let mut pending = PendingRequestReservation {
            budgets: Arc::clone(&self.budgets),
            provider: provider.to_owned(),
            utc_day,
            committed: false,
        };
        tokio::time::sleep(wait + Duration::from_millis(jitter_ms.into())).await;
        {
            // A challenge detected while queued must still deny the request.
            // Recheck after sleep without holding the mutex across await.
            let mut budgets = self
                .budgets
                .lock()
                .map_err(|_| anyhow::anyhow!("provider pacing state is unavailable"))?;
            let entry = budgets
                .get_mut(provider)
                .ok_or_else(|| anyhow::anyhow!("provider pacing state is unavailable"))?;
            if let Some(reason) = entry.disabled_reason {
                anyhow::bail!("provider '{provider}' is disabled: {reason}");
            }
            // A long queued wait crossing UTC midnight must consume today's
            // cap, not an expired reservation on yesterday's budget.
            let today = current_utc_day();
            if entry.utc_day != today {
                entry.utc_day = today;
                entry.daily_requests = 0;
                entry.effective_cap = entry.learned_cap;
            }
            if pending.utc_day != today {
                let effective_cap = entry.effective_cap.unwrap_or(daily_cap);
                if entry.daily_requests >= effective_cap {
                    anyhow::bail!("provider '{provider}' reached its daily request cap");
                }
                entry.daily_requests += 1;
                pending.utc_day = today;
            }
        }
        pending.committed = true;
        Ok(())
    }

    /// A usage-limit signal from the provider (#2060): learn 90% of today's
    /// request count as its cap and stop probing for the rest of the day. A
    /// later day starts at the learned cap and may probe above it again (#2133).
    pub fn record_limit_signal(&self, provider: &str) {
        if let Ok(mut map) = self.budgets.lock() {
            let Some(entry) = map.get_mut(provider) else {
                return;
            };
            entry.limit_signal_day = Some(current_utc_day());
            // A new episode, or one whose re-probes are all used: probe
            // again on the schedule from now.
            if entry.limit_signal_at.is_none() || entry.limit_probes >= LIMIT_PROBE_AFTER.len() {
                entry.limit_signal_at = Some(Instant::now());
                entry.limit_probes = 0;
            }
            if entry.daily_requests < MIN_REQUESTS_TO_LEARN_CAP {
                // Too few requests to learn a cap for later days, but the
                // provider said it is at its limit: stop for the rest of
                // today (a restart resets the count, #2217).
                entry.effective_cap = Some(entry.daily_requests);
                tracing::warn!(
                    provider,
                    requests_today = entry.daily_requests,
                    "provider limit signal: too few requests today to learn a cap (#2133)"
                );
                return;
            }
            let learned = (entry.daily_requests.saturating_mul(9) / 10).max(1);
            entry.learned_cap = Some(learned);
            entry.effective_cap = Some(learned);
            tracing::warn!(
                provider,
                learned,
                "provider limit signal: learned daily cap (#2060)"
            );
        }
    }

    /// A provider answered: a usage-limit episode is over, so its cap is the
    /// learned one again (or the configured one) and probing may resume.
    pub fn record_success(&self, provider: &str) {
        if let Ok(mut map) = self.budgets.lock() {
            let Some(entry) = map.get_mut(provider) else {
                return;
            };
            if entry.limit_signal_at.take().is_some() {
                entry.limit_probes = 0;
                entry.limit_signal_day = None;
                entry.effective_cap = entry.learned_cap;
                tracing::info!(provider, "provider usage limit lifted");
            }
        }
    }

    /// (requests_today, effective_cap, learned_cap) for /health; None when unknown.
    pub fn cap_status(
        &self,
        provider: &str,
        configured_cap: u32,
    ) -> Option<(u32, u32, Option<u32>)> {
        let map = self.budgets.lock().ok()?;
        let entry = map.get(provider)?;
        let today = current_utc_day();
        let requests_today = if entry.utc_day == today {
            entry.daily_requests
        } else {
            0
        };
        Some((
            requests_today,
            entry.effective_cap.unwrap_or(configured_cap),
            entry.learned_cap,
        ))
    }

    /// Keep challenge pauses in `path` and restore the ones already there, so
    /// a restart or deploy cannot silently re-enable a provider that is
    /// waiting for the owner to clear a bot check (#2223). Only provider
    /// names and pause times are stored.
    pub fn attach_pause_file(&self, path: std::path::PathBuf) {
        let restored = read_pauses(&path);
        if self.pause_file.set(path).is_err() {
            return;
        }
        if let Ok(mut map) = self.budgets.lock() {
            for provider in restored.keys() {
                let entry = map
                    .entry(provider.clone())
                    .or_insert_with(ProviderBudget::unused);
                entry
                    .disabled_reason
                    .get_or_insert(RESTORED_CHALLENGE_REASON);
            }
        }
        for provider in restored.keys() {
            tracing::warn!(
                provider = provider.as_str(),
                "provider challenge pause restored; manual review required"
            );
        }
    }

    /// Record or clear one provider's challenge pause; keeps earlier pause
    /// times and every other provider's entry, because another gateway version
    /// may be using those providers at the same moment (#2319).
    fn save_pause(&self, provider: &str) {
        let Some(path) = self.pause_file.get() else {
            return;
        };
        let paused = self.provider_disabled_reason(provider).is_some();
        let written = (|| -> std::io::Result<()> {
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path.with_extension("json.lock"))?;
            fs2::FileExt::lock_exclusive(&lock)?;
            let mut pauses = read_pauses(path);
            if paused {
                pauses
                    .entry(provider.to_owned())
                    .or_insert_with(|| unix_ms().max(0) as u64);
            } else {
                pauses.remove(provider);
            }
            let bytes = serde_json::to_vec(&pauses)?;
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, path)
        })();
        if written.is_err() {
            tracing::warn!("provider challenge pauses could not be saved");
        }
    }

    /// The limits the provider's account is under, for the gateway version
    /// that uses it next (#2320). `None` until the provider was used.
    pub(crate) fn export_limits(&self, provider: &str) -> Option<ProviderLimits> {
        let map = self.budgets.lock().ok()?;
        let entry = map.get(provider)?;
        let (now, now_ms) = (Instant::now(), unix_ms());
        Some(ProviderLimits {
            utc_day: entry.utc_day,
            daily_requests: entry.daily_requests,
            // 0 once it has passed, so an idle provider's limits stay the same.
            next_start_ms: match entry.next_start.saturating_duration_since(now).as_millis() {
                0 => 0,
                wait => now_ms + wait.min(i64::MAX as u128) as i64,
            },
            effective_cap: entry.effective_cap,
            learned_cap: entry.learned_cap,
            limit_signal_day: entry.limit_signal_day,
            limit_signal_at_ms: entry
                .limit_signal_at
                // Whole seconds: two clocks read a moment apart differ by less.
                .map(|at| {
                    (now_ms / 1000 - now.saturating_duration_since(at).as_secs() as i64) * 1000
                }),
            limit_probes: entry.limit_probes,
        })
    }

    /// Continue from the limits another gateway process left behind. They
    /// replace this process's own view: only the process that uses a provider
    /// counts for it. A challenge pause comes from the pause file.
    pub(crate) fn import_limits(&self, provider: &str, limits: &ProviderLimits) {
        let (now, now_ms) = (Instant::now(), unix_ms());
        // A stepped clock must not park the provider: the longest real wait
        // is the pacing interval, far below this bound.
        let wait_ms = limits
            .next_start_ms
            .saturating_sub(now_ms)
            .clamp(0, 600_000);
        if let Ok(mut map) = self.budgets.lock() {
            let entry = map
                .entry(provider.to_owned())
                .or_insert_with(ProviderBudget::unused);
            entry.utc_day = limits.utc_day;
            entry.daily_requests = limits.daily_requests;
            entry.next_start = now + Duration::from_millis(wait_ms as u64);
            entry.effective_cap = limits.effective_cap;
            entry.learned_cap = limits.learned_cap;
            entry.limit_signal_day = limits.limit_signal_day;
            entry.limit_signal_at = limits.limit_signal_at_ms.map(|at_ms| {
                let ago = Duration::from_millis(now_ms.saturating_sub(at_ms).max(0) as u64);
                // `Instant` cannot go before boot; then the episode counts
                // from now, which only waits longer.
                now.checked_sub(ago).unwrap_or(now)
            });
            entry.limit_probes = limits.limit_probes;
        }
    }

    /// Re-read one provider's challenge pause: the process that used it last
    /// may have detected a challenge, or its owner may have cleared one.
    pub(crate) fn reload_pause(&self, provider: &str) {
        let Some(path) = self.pause_file.get() else {
            return;
        };
        let paused = read_pauses(path).contains_key(provider);
        if let Ok(mut map) = self.budgets.lock() {
            if paused {
                map.entry(provider.to_owned())
                    .or_insert_with(ProviderBudget::unused)
                    .disabled_reason
                    .get_or_insert(RESTORED_CHALLENGE_REASON);
            } else if let Some(entry) = map.get_mut(provider) {
                entry.disabled_reason = None;
            }
        }
    }

    pub fn disable_provider(&self, provider: &str, reason: &'static str) {
        if let Ok(mut map) = self.budgets.lock() {
            let entry = map
                .entry(provider.to_owned())
                .or_insert_with(ProviderBudget::unused);
            entry.disabled_reason = Some(reason);
        }
        self.save_pause(provider);
    }

    /// Explicit owner reset of the challenge circuit breaker. The pacing and
    /// daily-request budgets are deliberately retained so a reset cannot
    /// bypass provider rate limits.
    pub fn reset_challenge(&self, provider: &str) -> anyhow::Result<()> {
        let mut budgets = self
            .budgets
            .lock()
            .map_err(|_| anyhow::anyhow!("provider guard unavailable"))?;
        if let Some(budget) = budgets.get_mut(provider) {
            budget.disabled_reason = None;
        }
        drop(budgets);
        self.save_pause(provider);
        Ok(())
    }

    pub fn provider_disabled_reason(&self, provider: &str) -> Option<&'static str> {
        self.budgets
            .lock()
            .ok()?
            .get(provider)
            .and_then(|entry| entry.disabled_reason)
    }
}

fn current_utc_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400
}

/// Only a challenge host or URL path is evidence of a challenge route.
/// Query parameters (including user prompts, redirect targets or conversation
/// IDs) must never trip the sticky provider-wide challenge circuit breaker.
pub(crate) fn is_challenge_url(url: &str) -> bool {
    let Ok(uri) = url.parse::<axum::http::Uri>() else {
        return false;
    };
    if !matches!(uri.scheme_str(), Some("https" | "http")) {
        return false;
    }
    let host = uri.host().unwrap_or_default().to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    if matches!(
        host,
        "challenges.cloudflare.com" | "challenge.cloudflare.com"
    ) {
        return true;
    }
    // Only a security *route* is challenge evidence. Conversation IDs like
    // /c/challenge or /chat/captcha must never trip a sticky provider breaker.
    // A CDN challenge is mounted under /cdn-cgi/challenge-platform; preserve
    // the known Google sign-in challenge route without scanning arbitrary paths.
    let mut segments = uri.path().trim_start_matches('/').split('/');
    let root = segments.next().unwrap_or_default().to_ascii_lowercase();
    let second = segments.next().unwrap_or_default().to_ascii_lowercase();
    matches!(
        root.as_str(),
        "captcha"
            | "challenge"
            | "checkpoint"
            | "verify-human"
            | "verify_you_are_human"
            | "challenge-platform"
    ) || (root == "cdn-cgi" && second == "challenge-platform")
        || (host == "accounts.google.com"
            && root == "v3"
            && second == "signin"
            && segments
                .next()
                .is_some_and(|segment| segment.eq_ignore_ascii_case("challenge")))
}

/// Only well-known, strictly authenticated *external* challenge endpoints
/// may disable an adapter while the browser is off the provider's own origin.
/// A foreign page with a generic /captcha path is not provider evidence.
pub(crate) fn is_known_external_challenge_url(url: &str) -> bool {
    let Ok(uri) = url.parse::<axum::http::Uri>() else {
        return false;
    };
    if uri.scheme_str() != Some("https") {
        return false;
    }
    let (Some(host), Some(authority)) = (uri.host(), uri.authority()) else {
        return false;
    };
    if host.is_empty() || host.ends_with("..") {
        return false;
    }
    if !authority.as_str().eq_ignore_ascii_case(host)
        && !authority
            .as_str()
            .eq_ignore_ascii_case(&format!("{host}:443"))
    {
        return false;
    }
    let normalized_host = host.trim_end_matches('.').to_ascii_lowercase();
    match normalized_host.as_str() {
        "challenges.cloudflare.com" | "challenge.cloudflare.com" => true,
        "accounts.google.com" => {
            let path = uri.path();
            path.eq_ignore_ascii_case("/v3/signin/challenge")
                || path
                    .to_ascii_lowercase()
                    .starts_with("/v3/signin/challenge/")
        }
        _ => false,
    }
}

/// Visible security text outside known chat-turn containers. A user or
/// assistant quoting challenge wording must never trip the sticky provider
/// circuit breaker. True verification overlays remain in the scan, and
/// explicit challenge URLs are always checked independently.
pub(crate) const NON_MESSAGE_CHALLENGE_TEXT_JS: &str = r#"(() => {
    if (!document.body) return '';
    // A chat draft or prior assistant reply quoting CAPTCHA wording is not a
    // security overlay. Use explicit message-role roots already recognized
    // by the provider adapters; do not exclude generic dialogs or page text.
    const messages = "[data-message-author-role], [data-message-role='assistant'], [data-message-role='user'], [data-role='assistant'], [data-role='user'], [data-testid='assistant-message'], [data-testid='user-message'], [data-testid*='assistant-response'], [data-testid*='conversation-turn']";
    const editors = "[contenteditable='true'], [contenteditable='plaintext-only'], [contenteditable=''], [role='textbox'], textarea, input";
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    let text = '';
    let visited = 0;
    while (walker.nextNode() && visited++ < 16000 && text.length < 12000) {
        const node = walker.currentNode;
        const parent = node.parentElement;
        if (!parent || parent.closest(messages) || parent.closest(editors) ||
            parent.closest('[hidden], [inert], [aria-hidden="true"]') ||
            !parent.getClientRects().length ||
            window.getComputedStyle(parent).visibility === 'hidden') continue;
        const part = node.textContent || '';
        text += part.slice(0, 12000 - text.length) + ' ';
    }
    return text;
})()"#;

fn has_challenge_marker(url: &str, body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    is_challenge_url(url)
        || [
            "verify you are human",
            "confirm you are not a robot",
            "unusual traffic",
            "complete the captcha",
            "security challenge",
            "checking your browser",
            // Alibaba Cloud WAF captcha served by chat.qwen.ai (#2095).
            "slide to complete the verification",
        ]
        .iter()
        .any(|needle| body.contains(needle))
}

/// This signal is only meaningful on a registered provider's own HTTPS host
/// (its adapter URL host, with or without `www.`). A foreign document with a
/// similar title/script must not trip a provider's challenge breaker. It was
/// ChatGPT-only (#1421); Le Chat serves the same Cloudflare shell (#810).
fn is_first_party_provider_https_page(url: &str) -> bool {
    let Ok(uri) = url.parse::<axum::http::Uri>() else {
        return false;
    };
    if uri.scheme_str() != Some("https") {
        return false;
    }
    let Some(authority) = uri.authority() else {
        return false;
    };
    if authority.as_str().contains('@') || !matches!(authority.port_u16(), None | Some(443)) {
        return false;
    }
    let host = authority.host().to_ascii_lowercase();
    let bare = host.strip_prefix("www.").unwrap_or(&host);
    crate::providers::Provider::all()
        .into_iter()
        .any(|provider| {
            provider
                .login_url()
                .parse::<axum::http::Uri>()
                .ok()
                .and_then(|login| login.host().map(str::to_ascii_lowercase))
                .is_some_and(|login| login.strip_prefix("www.").unwrap_or(&login) == bare)
        })
}

/// An empty-body managed challenge is otherwise invisible to the text scan.
/// Require both a recognized title and a first-party challenge-platform script;
/// never inspect cookies, solve a challenge or use arbitrary page text.
const CHATGPT_MANAGED_CHALLENGE_SHELL_JS: &str = r#"(() => {
    const title = (document.title || '').trim().toLowerCase();
    if (!['just a moment...', 'just a moment', 'attention required! | cloudflare'].includes(title)) return false;
    return Array.from(document.scripts).some(script => {
        try {
            if (!script.src) return false;
            const source = new URL(script.src, location.href);
            return source.origin === location.origin &&
                source.pathname.startsWith('/cdn-cgi/challenge-platform/');
        } catch (_) { return false; }
    });
})()"#;

/// Detect challenge pages without attempting to solve or bypass them.
/// Alibaba Cloud WAF captcha shell (#2095): it loads the AliyunCaptcha
/// script from the captcha CDN instead of the app. Script presence is
/// structural, so quoted wording in a chat cannot trip it.
pub(crate) const ALIYUN_CAPTCHA_SHELL_JS: &str = r#"(() => Array.from(document.scripts || []).some(s => /\/captcha-frontend\/aliyunCaptcha\//i.test(s.src || '')))()"#;

pub fn is_challenge_page(page: &Page) -> bool {
    let url = page.url();
    let evaluation = page.evaluate(NON_MESSAGE_CHALLENGE_TEXT_JS);
    let body = evaluation.as_str().unwrap_or("");
    has_challenge_marker(&url, body)
        || page.evaluate(ALIYUN_CAPTCHA_SHELL_JS).as_bool() == Some(true)
        || (is_first_party_provider_https_page(&url)
            && page.evaluate(CHATGPT_MANAGED_CHALLENGE_SHELL_JS).as_bool() == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alibaba_slider_wording_is_a_challenge_marker() {
        assert!(has_challenge_marker(
            "https://chat.qwen.ai/",
            "Access Verification For better experience, please slide to complete the verification process before accessing the web page."
        ));
    }

    #[tokio::test]
    async fn aliyun_captcha_script_marks_a_challenge_shell() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<p>app</p>").await.unwrap();
        assert!(!is_challenge_page(&page));
        page.evaluate("(() => { const s = document.createElement('script'); s.setAttribute('src', 'data:text/javascript,0;//captcha-frontend/aliyunCaptcha/AliyunCaptcha.js'); document.head.appendChild(s); })()");
        assert_eq!(page.evaluate(ALIYUN_CAPTCHA_SHELL_JS).as_bool(), Some(true));
        assert!(is_challenge_page(&page));
    }

    #[tokio::test]
    async fn rejects_zero_budget_values() {
        let guard = ProviderGuard::default();
        assert!(guard
            .wait_for_request_slot("test-zero-interval", 0, 1)
            .await
            .is_err());
        assert!(guard
            .wait_for_request_slot("test-zero-cap", 1, 0)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn enforces_daily_cap_per_guard_instance() {
        let guard = ProviderGuard::default();
        let provider = "test-daily-cap";
        guard.wait_for_request_slot(provider, 1, 1).await.unwrap();
        let error = guard
            .wait_for_request_slot(provider, 1, 1)
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<DailyCapReachedError>().is_some());
    }

    #[tokio::test]
    async fn cloned_guard_shares_budget_but_separate_guard_does_not() {
        let first = ProviderGuard::default();
        let clone = first.clone();
        let second = ProviderGuard::default();
        first
            .wait_for_request_slot("shared-budget", 1, 1)
            .await
            .unwrap();
        assert!(clone
            .wait_for_request_slot("shared-budget", 1, 1)
            .await
            .is_err());
        assert!(second
            .wait_for_request_slot("shared-budget", 1, 1)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn timed_out_pacing_wait_refunds_only_the_unstarted_reservation() {
        let guard = ProviderGuard::default();
        guard
            .wait_for_request_slot("cancelled-pace", 250, 2)
            .await
            .unwrap();
        // The second call must queue behind the first's bounded interval.
        let outcome = tokio::time::timeout(
            Duration::from_millis(10),
            guard.wait_for_request_slot("cancelled-pace", 250, 2),
        )
        .await;
        assert!(outcome.is_err(), "second request should still be queued");
        let count = guard
            .budgets
            .lock()
            .unwrap()
            .get("cancelled-pace")
            .unwrap()
            .daily_requests;
        assert_eq!(count, 1, "only the admitted request consumes quota");
        // Reusing the refunded cap cannot bypass the provider's configured
        // limit; this third request must still pass the reserved paced start.
        guard
            .wait_for_request_slot("cancelled-pace", 250, 2)
            .await
            .unwrap();
        assert!(guard
            .wait_for_request_slot("cancelled-pace", 250, 2)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn challenge_during_queued_wait_rejects_and_refunds() {
        let guard = ProviderGuard::default();
        guard
            .wait_for_request_slot("late-challenge", 250, 3)
            .await
            .unwrap();
        let worker = guard.clone();
        let pending =
            tokio::spawn(
                async move { worker.wait_for_request_slot("late-challenge", 250, 3).await },
            );
        let mut reserved = false;
        for _ in 0..100 {
            reserved = guard
                .budgets
                .lock()
                .unwrap()
                .get("late-challenge")
                .is_some_and(|entry| entry.daily_requests == 2);
            if reserved {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(reserved, "pending request must reserve before challenge");
        guard.disable_provider("late-challenge", "challenge page detected");
        let result = tokio::time::timeout(Duration::from_secs(3), pending)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_err());
        assert_eq!(
            guard
                .budgets
                .lock()
                .unwrap()
                .get("late-challenge")
                .unwrap()
                .daily_requests,
            1,
            "blocked queued work cannot consume admission quota"
        );
    }

    #[test]
    fn cancelled_old_day_does_not_refund_new_day_usage() {
        let guard = ProviderGuard::default();
        let current_day = current_utc_day();
        let old_day = current_day.saturating_sub(1);
        guard.budgets.lock().unwrap().insert(
            "day-boundary".to_owned(),
            ProviderBudget {
                next_start: Instant::now(),
                utc_day: old_day,
                daily_requests: 1,
                effective_cap: None,
                learned_cap: None,
                limit_signal_day: None,
                limit_signal_at: None,
                limit_probes: 0,
                disabled_reason: None,
            },
        );
        let old = PendingRequestReservation {
            budgets: Arc::clone(&guard.budgets),
            provider: "day-boundary".to_owned(),
            utc_day: old_day,
            committed: false,
        };
        {
            let mut budgets = guard.budgets.lock().unwrap();
            let entry = budgets.get_mut("day-boundary").unwrap();
            entry.utc_day = current_day;
            entry.daily_requests = 2;
        }
        drop(old);
        assert_eq!(
            guard
                .budgets
                .lock()
                .unwrap()
                .get("day-boundary")
                .unwrap()
                .daily_requests,
            2
        );
    }

    #[test]
    fn challenge_detector_matches_security_prompts_but_not_normal_chat_pages() {
        assert!(has_challenge_marker("https://example.test/captcha", ""));
        assert!(has_challenge_marker(
            "https://example.test/",
            "Please verify you are human to continue"
        ));
        assert!(has_challenge_marker(
            "https://example.test/",
            "Unusual traffic detected"
        ));
        assert!(!has_challenge_marker(
            "https://example.test/chat",
            "Welcome back. How can I help?"
        ));
    }

    #[tokio::test]
    async fn quoted_security_phrase_in_chat_does_not_block_but_visible_overlay_does() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <main>
              <div data-message-author-role="user">Explain the phrase verify you are human</div>
              <div data-message-author-role="assistant">A security challenge is a verification step</div>
              <div data-testid="conversation-turn-42">Checking your browser is a quoted instruction</div>
              <textarea id="composer"></textarea>
            </main>
        </body></html>"#;
        let encoded: String = html.bytes().map(|b| format!("%{b:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(
            !super::is_challenge_page(&page),
            "chat-turn text is not a challenge"
        );
        page.evaluate("document.body.insertAdjacentHTML('beforeend', '<div role=dialog>Verify you are human to continue</div>')");
        assert!(
            super::is_challenge_page(&page),
            "visible verification dialog blocks"
        );
        page.evaluate("document.querySelector('[role=dialog]').hidden = true");
        assert!(
            !super::is_challenge_page(&page),
            "hidden challenge text is not a blocker"
        );
    }

    #[tokio::test]
    async fn editable_drafts_and_manus_meta_role_replies_are_not_challenge_overlays() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        let html = r#"<html><body>
            <div id="composer" contenteditable="true" role="textbox">
                <span>Verify you are human to continue</span>
            </div>
            <div id="rich-draft" contenteditable="plaintext-only">
                Complete the captcha
            </div>
            <div id="role-draft" role="textbox">Unusual traffic</div>
            <textarea id="native-draft">Security challenge</textarea>
            <div data-message-role="assistant" class="answer">
                A prior reply explains checking your browser
            </div>
            <div data-role="assistant">A security challenge is a verification step</div>
            <div data-role="user">Please verify you are human</div>
            <div data-testid="assistant-response-27">
                Confirm you are not a robot is a quotation
            </div>
            <div id="manual-dialog" role="dialog" hidden>
                Verify you are human
            </div>
        </body></html>"#;
        let encoded: String = html.bytes().map(|byte| format!("%{byte:02X}")).collect();
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();

        assert!(
            page.evaluate(NON_MESSAGE_CHALLENGE_TEXT_JS)
                .as_str()
                .is_some(),
            "the static body scanner must evaluate successfully in pinned Obscura"
        );
        assert!(
            !is_challenge_page(&page),
            "visible user-authored draft and completed answer text are not security UI"
        );
        let before = crate::providers::common::response_probe(
            &page,
            &["[data-message-role='assistant']"],
            true,
        );
        assert!(!before.challenge, "polling must agree with the entry guard");

        page.evaluate(
            "document.querySelector('#composer span').textContent = 'Checking your browser now'",
        );
        assert!(
            !is_challenge_page(&page),
            "a changing rich-text draft must not persistently disable the provider"
        );
        assert!(
            !crate::providers::common::response_probe(
                &page,
                &["[data-message-role='assistant']"],
                true,
            )
            .challenge
        );

        // Pinned Obscura does not reliably reflow a previously hidden node
        // after a synthetic DOM attribute mutation. Use a freshly navigated,
        // initially visible security dialog to test the actual scanner.
        let challenge_html = html.replace(
            "id=\"manual-dialog\" role=\"dialog\" hidden",
            "id=\"manual-dialog\" role=\"dialog\" data-message-role=\"system\"",
        );
        assert_ne!(challenge_html, html, "challenge fixture must differ");
        let challenge_encoded: String = challenge_html
            .bytes()
            .map(|byte| format!("%{byte:02X}"))
            .collect();
        page.goto(&format!("data:text/html,{challenge_encoded}"))
            .await
            .unwrap();
        let security_text = page.evaluate(NON_MESSAGE_CHALLENGE_TEXT_JS);
        assert!(
            security_text
                .as_str()
                .is_some_and(|value| value.contains("Verify you are human")),
            "visible system manual verification must remain in the scanned body text"
        );
        assert!(
            is_challenge_page(&page),
            "visible verification dialog outside the draft/message still requires manual handling"
        );
        assert!(
            crate::providers::common::response_probe(
                &page,
                &["[data-message-role='assistant']"],
                true,
            )
            .challenge
        );
        page.goto(&format!("data:text/html,{encoded}"))
            .await
            .unwrap();
        assert!(!is_challenge_page(&page), "hidden dialogs are excluded");
    }

    #[test]
    fn foreign_challenge_authority_must_be_exact_https_identity() {
        for url in [
            "https://challenges.cloudflare.com/",
            "https://challenge.cloudflare.com/captcha",
            "https://challenges.cloudflare.com:443/",
            "https://accounts.google.com/v3/signin/challenge",
            "https://accounts.google.com/v3/signin/challenge/continue",
        ] {
            assert!(
                is_known_external_challenge_url(url),
                "known external challenge must retain sticky protection: {url}"
            );
        }
        for url in [
            "https://attacker.invalid/captcha",
            "https://attacker.invalid/challenge",
            "https://other-provider.invalid/verify-human",
            "http://challenges.cloudflare.com/",
            "https://challenges.cloudflare.com:444/",
            "https://challenges.cloudflare.com:65536/",
            "https://x@challenges.cloudflare.com/",
            "https://challenges.cloudflare.com.attacker.invalid/",
            "https://challenges.cloudflare.com../",
            "https://accounts.google.com/v3/signin",
            "https://accounts.google.com/captcha",
            "https://accounts.google.com:444/v3/signin/challenge",
            "https://accounts.google.com.attacker.invalid/v3/signin/challenge",
            "data:text/html,<div>captcha</div>",
        ] {
            assert!(
                !is_known_external_challenge_url(url),
                "unverified challenge URL must not disable a provider: {url}"
            );
        }
    }

    #[test]
    fn challenge_url_detection_ignores_non_route_keywords() {
        for url in [
            "https://chatgpt.com/c/challenge",
            "https://grok.com/chat/captcha",
            "https://manus.im/app/checkpoint",
            "https://gemini.google.com/app/verify-human",
            "https://claude.ai/new/challenge",
            "https://chat.qwen.ai/chat/verify_you_are_human",
            "https://www.meta.ai/chat/challenge-platform",
            "https://www.perplexity.ai/search/checkpoint",
            "https://example.test/blog/cdn-cgi/challenge-platform",
            "https://challenges.cloudflare.com.attacker.invalid/chat/checkpoint",
            "https://chatgpt.com/c/challenge-essay",
            "https://gemini.google.com/app?q=security%20challenge",
            "https://grok.com/chat?next=https%3A%2F%2Fexample.test%2Fcaptcha",
            "https://challenges.cloudflare.com.attacker.invalid/",
            "data:text/html,<div>challenge</div>",
        ] {
            assert!(!is_challenge_url(url), "false challenge redirect: {url}");
            assert!(
                !has_challenge_marker(url, ""),
                "false challenge page: {url}"
            );
        }
        for url in [
            "https://accounts.google.com/v3/signin/challenge",
            "https://example.test/verify_you_are_human",
            "https://example.test/challenge-platform/start",
            "https://example.test/cdn-cgi/challenge-platform/h/g/",
            "https://example.test/verify-human",
            "https://example.test/checkpoint?next=/chat",
            "https://challenges.cloudflare.com/",
        ] {
            assert!(is_challenge_url(url), "missed challenge route: {url}");
        }
    }

    #[tokio::test]
    async fn admin_challenge_reset_keeps_daily_request_quota() {
        let guard = ProviderGuard::default();
        guard.disable_provider("provider", "challenge page detected");
        assert!(guard.provider_disabled_reason("provider").is_some());
        guard.reset_challenge("provider").unwrap();
        assert_eq!(guard.provider_disabled_reason("provider"), None);
        guard.wait_for_request_slot("provider", 1, 1).await.unwrap();
        assert!(guard.wait_for_request_slot("provider", 1, 1).await.is_err());
        guard.reset_challenge("provider").unwrap();
        assert!(guard.wait_for_request_slot("provider", 1, 1).await.is_err());
    }

    #[test]
    fn a_challenge_pause_survives_a_restart_until_the_owner_resets_it() {
        let dir = std::env::temp_dir().join(format!("cg-pause-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("provider-challenge-pauses.json");
        let before = ProviderGuard::default();
        before.attach_pause_file(path.clone());
        before.disable_provider("qwen", "challenge page detected");
        let after = ProviderGuard::default();
        after.attach_pause_file(path.clone());
        assert_eq!(
            after.provider_disabled_reason("qwen"),
            Some(RESTORED_CHALLENGE_REASON)
        );
        assert_eq!(after.provider_disabled_reason("gemini"), None);
        after.reset_challenge("qwen").unwrap();
        let again = ProviderGuard::default();
        again.attach_pause_file(path.clone());
        assert_eq!(again.provider_disabled_reason("qwen"), None);
        let stored = std::fs::read_to_string(&path).unwrap();
        assert_eq!(stored, "{}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn challenge_kill_switch_is_sticky_and_instance_scoped() {
        let first = ProviderGuard::default();
        let second = ProviderGuard::default();
        assert_eq!(first.provider_disabled_reason("provider-a"), None);
        first.disable_provider("provider-a", "challenge page detected");
        assert_eq!(
            first.provider_disabled_reason("provider-a"),
            Some("challenge page detected")
        );
        assert_eq!(second.provider_disabled_reason("provider-a"), None);
    }

    #[tokio::test]
    async fn cap_probes_upward_without_a_limit_signal() {
        let guard = ProviderGuard::default();
        for _ in 0..4 {
            guard
                .wait_for_request_slot_probing("probe-up", 1, 2, 10)
                .await
                .unwrap();
        }
        assert_eq!(guard.cap_status("probe-up", 2), Some((4, 4, None)));
    }

    #[tokio::test]
    async fn cap_does_not_probe_without_a_ceiling() {
        let guard = ProviderGuard::default();
        for _ in 0..2 {
            guard
                .wait_for_request_slot_probing("no-ceiling", 1, 2, 2)
                .await
                .unwrap();
        }
        let err = guard
            .wait_for_request_slot_probing("no-ceiling", 1, 2, 2)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<DailyCapReachedError>().is_some());
    }

    #[tokio::test]
    async fn a_usage_limit_is_re_probed_after_5_10_and_24_hours_until_it_lifts() {
        let guard = ProviderGuard::default();
        guard
            .wait_for_request_slot_probing("lumo", 1, 100, 100)
            .await
            .unwrap();
        guard.record_limit_signal("lumo");
        let limited = |guard: &ProviderGuard| {
            let guard = guard.clone();
            async move {
                guard
                    .wait_for_request_slot_probing("lumo", 1, 100, 100)
                    .await
                    .is_err()
            }
        };
        assert!(limited(&guard).await, "stopped right after the signal");
        let age = |guard: &ProviderGuard, hours: u64| {
            let mut map = guard.budgets.lock().unwrap();
            let entry = map.get_mut("lumo").unwrap();
            entry.limit_signal_at = Instant::now().checked_sub(Duration::from_secs(hours * 3600));
            entry.limit_signal_at.is_some()
        };
        if !age(&guard, 4) {
            return; // the monotonic clock is younger than the test needs
        }
        assert!(limited(&guard).await, "4 h: no probe yet");
        age(&guard, 5);
        assert!(!limited(&guard).await, "5 h: one probe");
        assert!(limited(&guard).await, "only one");
        guard.record_limit_signal("lumo");
        age(&guard, 10);
        assert!(!limited(&guard).await, "10 h: second probe");
        assert!(limited(&guard).await);
        age(&guard, 24);
        assert!(!limited(&guard).await, "24 h: third probe");
        guard.record_success("lumo");
        assert!(!limited(&guard).await, "lifted: requests flow again");
        assert!(!limited(&guard).await);
    }

    #[tokio::test]
    async fn limit_signal_learns_ninety_percent_and_stops_probing() {
        let guard = ProviderGuard::default();
        for _ in 0..10 {
            guard
                .wait_for_request_slot_probing("learn", 1, 10, 100)
                .await
                .unwrap();
        }
        guard.record_limit_signal("learn");
        let err = guard
            .wait_for_request_slot_probing("learn", 1, 10, 100)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<DailyCapReachedError>().is_some());
        assert_eq!(guard.cap_status("learn", 10), Some((10, 9, Some(9))));
    }

    #[tokio::test]
    async fn a_limit_signal_after_few_requests_learns_no_cap() {
        let guard = ProviderGuard::default();
        for _ in 0..3 {
            guard
                .wait_for_request_slot_probing("few", 1, 3, 100)
                .await
                .unwrap();
        }
        guard.record_limit_signal("few");
        let err = guard
            .wait_for_request_slot_probing("few", 1, 3, 100)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<DailyCapReachedError>().is_some());
        assert_eq!(guard.cap_status("few", 3), Some((3, 3, None)));
    }

    #[tokio::test]
    async fn a_limit_signal_after_a_restart_still_stops_the_provider_today() {
        let guard = ProviderGuard::default();
        guard
            .wait_for_request_slot_probing("restarted", 1, 72, 1000)
            .await
            .unwrap();
        guard.record_limit_signal("restarted");
        let err = guard
            .wait_for_request_slot_probing("restarted", 1, 72, 1000)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<DailyCapReachedError>().is_some());
        // Nothing is learned for later days.
        assert_eq!(guard.cap_status("restarted", 72), Some((1, 1, None)));
        guard
            .budgets
            .lock()
            .unwrap()
            .get_mut("restarted")
            .unwrap()
            .utc_day -= 1;
        guard
            .wait_for_request_slot_probing("restarted", 1, 72, 1000)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_learned_cap_probes_upward_again_on_a_later_day() {
        let guard = ProviderGuard::default();
        let yesterday = current_utc_day() - 1;
        guard.budgets.lock().unwrap().insert(
            "later".to_owned(),
            ProviderBudget {
                next_start: Instant::now(),
                utc_day: yesterday,
                daily_requests: 9,
                effective_cap: Some(9),
                learned_cap: Some(9),
                limit_signal_day: Some(yesterday),
                disabled_reason: None,
                limit_signal_at: None,
                limit_probes: 0,
            },
        );
        for _ in 0..10 {
            guard
                .wait_for_request_slot_probing("later", 1, 100, 1000)
                .await
                .unwrap();
        }
        assert_eq!(guard.cap_status("later", 100), Some((10, 13, Some(9))));
    }
}

#[cfg(test)]
mod chatgpt_managed_challenge_regressions {
    use super::*;

    #[test]
    fn managed_challenge_requires_exact_first_party_https_authority() {
        for url in [
            "https://chatgpt.com/",
            "https://chatgpt.com/c/synthetic",
            "https://www.chatgpt.com/",
            "https://chatgpt.com:443/",
            "https://www.chatgpt.com:443/",
        ] {
            assert!(is_first_party_provider_https_page(url), "{url}");
        }
        for url in [
            "http://chatgpt.com/",
            "https://chatgpt.com:444/",
            "https://user@chatgpt.com/",
            "https://chatgpt.com.attacker.test/",
            "https://www.chatgpt.com.evil.invalid/",
            "data:text/html,challenge",
            "https://example.test/",
            "https://chat.mistral.ai.attacker.test/",
            "https://mistral.ai.evil.invalid/",
            "http://chat.mistral.ai/",
        ] {
            assert!(!is_first_party_provider_https_page(url), "{url}");
        }
        // Le Chat serves the same Cloudflare managed challenge shell (#810).
        for url in [
            "https://chat.mistral.ai/",
            "https://chat.mistral.ai/chat",
            "https://lumo.proton.me/u/1/",
            "https://www.meta.ai/",
        ] {
            assert!(is_first_party_provider_https_page(url), "{url}");
        }
    }

    #[tokio::test]
    async fn empty_body_shell_requires_exact_title_and_same_origin_script() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,%3Chtml%3E%3Chead%3E%3Ctitle%3EJust%20a%20moment...%3C/title%3E%3C/head%3E%3Cbody%3E%3C/body%3E%3C/html%3E")
            .await
            .unwrap();
        // This data:-origin fixture tests the detection predicate in isolation;
        // production still requires is_first_party_provider_https_page on the real Page URL.
        let js =
            CHATGPT_MANAGED_CHALLENGE_SHELL_JS.replace("location.origin", "'https://chatgpt.com'");
        assert_eq!(page.evaluate(&js).as_bool(), Some(false), "title alone");
        page.evaluate(
            "document.head.insertAdjacentHTML('beforeend', '<script src=\"https://chatgpt.com/cdn-cgi/challenge-platform/fixture\"></script>')",
        );
        assert_eq!(page.evaluate(&js).as_bool(), Some(true), "empty-body shell");
        page.evaluate("document.title='Ordinary ChatGPT conversation'");
        assert_eq!(page.evaluate(&js).as_bool(), Some(false), "script alone");
        page.evaluate("document.title='Just a moment...'");
        page.evaluate(
            "document.querySelector('script').src='https://chatgpt.com.attacker.invalid/cdn-cgi/challenge-platform/x'",
        );
        assert_eq!(page.evaluate(&js).as_bool(), Some(false), "lookalike");
        page.evaluate(
            "document.querySelector('script').src='https://meta.ai/cdn-cgi/challenge-platform/x'",
        );
        assert_eq!(page.evaluate(&js).as_bool(), Some(false), "other provider");
        assert!(
            !is_challenge_page(&page),
            "foreign fixture cannot trip the provider guard"
        );
    }
}
