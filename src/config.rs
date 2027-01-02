use serde::Deserialize;
use std::{collections::HashSet, path::Path};

/// Minimal YAML config, same shape as v1's config.example.yaml:
/// server / memory / obscura / providers (name, enabled, priority,
/// timeout_seconds, session_pool_size, models). PORT env overrides
/// server.port.
#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub obscura: ObscuraConfig,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    #[serde(default)]
    pub auth: AuthConfig,
    /// Request-chain audit (#1935).
    #[serde(default)]
    pub audit: crate::audit::AuditConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub keys: Vec<ApiKeyConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiKeyConfig {
    pub name: String,
    /// Lowercase SHA-256 hex digest of the one-time-displayed secret.
    pub secret_hash: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub provider_allowlist: Option<Vec<String>>,
    /// Client tools this key may offer to a provider. Absent means every
    /// tool the client declares; an empty list means none.
    #[serde(default)]
    pub tool_allowlist: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_port")]
    pub port: u16,
    /// Browser response polling interval in milliseconds (50-5000).
    #[serde(default = "default_gateway_poll_tick_ms")]
    pub gateway_poll_tick_ms: u64,
    /// Longest wait in seconds for a streaming attempt's first event (10-3600).
    /// Kept below common client timeouts (300 s) so a stuck provider is
    /// recorded as a timeout and the pool fails over before the client
    /// leaves (#2080).
    #[serde(default = "default_first_event_timeout_seconds")]
    pub first_event_timeout_seconds: u64,
    /// Server-side wait budget in seconds for provider pool recovery (0-600).
    /// When no candidate provider is routable, chat requests wait up to this
    /// long for a cooldown to expire (higher-rank providers recover first by
    /// priority order) instead of failing fast. Zero restores fast-fail.
    #[serde(default = "default_availability_wait_seconds")]
    pub availability_wait_seconds: u64,
    /// Pool candidate order: "priority" tries providers by configured
    /// priority every request; "round_robin" rotates the starting provider
    /// across requests so sustained load spreads instead of hammering the
    /// rank head (useful when a provider rate-limits a hot account).
    /// Conversation affinity still pins follow-ups to their provider.
    #[serde(default = "default_pool_strategy")]
    pub pool_strategy: String,
    #[serde(default)]
    pub chrome_profile_dir: String,
    /// Append the response reference `<provider>-s<session>-r<request>` to
    /// every delivered answer for tracing and audit lookup.
    #[serde(default = "default_true")]
    pub response_reference: bool,
    /// Wait budget in seconds (0-600) once a provider has refused the
    /// request: the pool waits this long for another candidate's cooldown
    /// instead of `availability_wait_seconds`, so a refused turn is answered
    /// by the next provider rather than failing. Never shorter than the
    /// availability budget; ignored when `availability_wait_seconds` is 0.
    #[serde(default = "default_refusal_wait_seconds")]
    pub refusal_wait_seconds: u64,
    /// Wait budget in seconds (0-900) when every candidate is only busy
    /// with another in-flight request: the request queues for the slot
    /// instead of failing with 429 after `availability_wait_seconds`. An
    /// agent client sending a compaction during a long turn otherwise
    /// retries it every 30 s. Never shorter than the availability budget;
    /// ignored when `availability_wait_seconds` is 0.
    #[serde(default = "default_busy_wait_seconds")]
    pub busy_wait_seconds: u64,
    /// How long (seconds, 0-86400) the gateway remembers that a provider
    /// refused a conversation or prompt shape, and tries other providers
    /// first for later turns. Only content-free hashes are kept, in memory.
    /// Zero disables refusal-aware routing.
    #[serde(default = "default_refusal_memory_seconds")]
    pub refusal_memory_seconds: u64,
    /// Follow-up request sent when an answer stops partway.
    #[serde(default)]
    pub follow_up: FollowUpConfig,
    /// Isolated follow-up that asks a provider to explain its own error text.
    #[serde(default)]
    pub provider_diagnose: ProviderDiagnoseConfig,
}

/// After a provider returns a failure notice, optionally open a separate
/// conversation on that provider and ask it to explain the error. The client
/// request still fails over immediately; diagnose never delays that answer.
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderDiagnoseConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Diagnose chats per provider per UTC day (1-100).
    #[serde(default = "default_diagnose_daily_cap")]
    pub daily_cap: u32,
    /// Minimum seconds between diagnose chats on one provider (0-3600).
    #[serde(default = "default_diagnose_min_interval_seconds")]
    pub min_interval_seconds: u64,
    /// Follow-up text. `{error}` is replaced with the provider's error text.
    #[serde(default = "default_diagnose_prompt")]
    pub prompt: String,
}

impl Default for ProviderDiagnoseConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            daily_cap: default_diagnose_daily_cap(),
            min_interval_seconds: default_diagnose_min_interval_seconds(),
            prompt: default_diagnose_prompt(),
        }
    }
}

fn default_diagnose_daily_cap() -> u32 {
    20
}

fn default_diagnose_min_interval_seconds() -> u64 {
    30
}

fn default_diagnose_prompt() -> String {
    "explain the {error}".to_owned()
}

/// Follow-up for an answer that stopped after partial output (stall, idle
/// timeout, incomplete stream). The gateway sends the conversation context,
/// the partial answer and `prompt` to the same provider, appends the
/// continuation to the answer and commits the whole answer. A provider
/// refusal is never followed up.
#[derive(Debug, Clone, Deserialize)]
pub struct FollowUpConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Text of the follow-up user message (1-500 characters).
    #[serde(default = "default_follow_up_prompt")]
    pub prompt: String,
    /// Follow-ups per answer (1-3).
    #[serde(default = "default_follow_up_max_attempts")]
    pub max_attempts: u32,
    /// Providers that get follow-ups; empty means every provider.
    #[serde(default)]
    pub providers: Vec<String>,
}

impl Default for FollowUpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            prompt: default_follow_up_prompt(),
            max_attempts: default_follow_up_max_attempts(),
            providers: Vec::new(),
        }
    }
}

impl FollowUpConfig {
    /// Whether a follow-up may be sent to `provider`.
    pub fn applies_to(&self, provider: &str) -> bool {
        self.enabled
            && (self.providers.is_empty() || self.providers.iter().any(|name| name == provider))
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: default_port(),
            gateway_poll_tick_ms: default_gateway_poll_tick_ms(),
            first_event_timeout_seconds: default_first_event_timeout_seconds(),
            availability_wait_seconds: default_availability_wait_seconds(),
            pool_strategy: default_pool_strategy(),
            chrome_profile_dir: String::new(),
            response_reference: true,
            refusal_wait_seconds: default_refusal_wait_seconds(),
            busy_wait_seconds: default_busy_wait_seconds(),
            refusal_memory_seconds: default_refusal_memory_seconds(),
            follow_up: FollowUpConfig::default(),
            provider_diagnose: ProviderDiagnoseConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MemoryConfig {
    #[serde(default = "default_max_tokens")]
    pub max_tokens: usize,
    #[serde(default = "default_strategy")]
    pub strategy: String,
    /// Retain conversations for this many days; zero disables automatic purge.
    #[serde(default)]
    pub retention_days: u32,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            max_tokens: default_max_tokens(),
            strategy: default_strategy(),
            retention_days: 0,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ObscuraConfig {
    #[serde(default = "default_cached_provider_pages")]
    pub max_cached_provider_pages: usize,
    #[serde(default)]
    pub discover_models_on_startup: bool,
    #[serde(default = "default_true")]
    pub stealth: bool,
    /// Optional user-agent override for the embedded browser. Match a value
    /// only when it is known and permitted; this does not replay locale/timezone.
    #[serde(default)]
    pub user_agent: Option<String>,
    /// Persistent cookie/storage directory for the embedded browser
    /// (falls back to server.chrome_profile_dir when unset).
    #[serde(default)]
    pub storage_dir: Option<String>,
    /// Providers that get their own browser thread (#1912). A provider's
    /// synchronous page work (layout, scripts) then blocks only itself; all
    /// other enabled providers share one thread.
    #[serde(default = "default_dedicated_provider_threads")]
    pub dedicated_provider_threads: Vec<String>,
    /// Cached-page reuse limits, idle recycle, and optional in-page new chat.
    #[serde(default)]
    pub warm_pages: WarmPagesConfig,
}

/// Recycle a cached provider page after too many turns, too long a life, or
/// too long idle. `0` disables that particular limit.
#[derive(Debug, Clone, Deserialize)]
pub struct WarmPagesConfig {
    #[serde(default = "default_max_reuses_per_page")]
    pub max_reuses_per_page: u64,
    #[serde(default = "default_max_page_age_secs")]
    pub max_page_age_secs: u64,
    #[serde(default = "default_idle_ttl_secs")]
    pub idle_ttl_secs: u64,
    /// Global switch for in-page "New chat". Default off until a live canary
    /// confirms each opted-in provider and the fail-closed fallback.
    #[serde(default)]
    pub in_page_new_chat_enabled: bool,
    /// Providers allowed to try in-page new chat when the global switch is on.
    #[serde(default)]
    pub in_page_new_chat_providers: Vec<String>,
    #[serde(default = "default_new_chat_timeout_ms")]
    pub new_chat_timeout_ms: u64,
    /// Skip a warm ChatGPT account check when the last success is newer than
    /// this. `0` always re-checks. Cold pages always re-check.
    #[serde(default = "default_account_check_ttl_secs")]
    pub account_check_ttl_secs: u64,
    /// After an in-page reset, rewrite a ChatGPT send that still names the
    /// previous conversation so it starts a new one. Default on with the
    /// in-page reset; set false to block that send instead.
    #[serde(default = "default_true")]
    pub in_page_rewrite_new_conversation: bool,
    /// In-page New chat reuses allowed on one page before the next fresh chat
    /// uses a full navigation. `0` disables this cap. Separate from
    /// `max_reuses_per_page`, which recycles the page entirely.
    #[serde(default = "default_in_page_reuse_cap")]
    pub in_page_reuse_cap: u64,
    /// Recycle a warm page when this many transcript turns are still mounted.
    /// `0` disables the weight check.
    #[serde(default = "default_max_transcript_turns")]
    pub max_transcript_turns: u64,
}

impl Default for WarmPagesConfig {
    fn default() -> Self {
        Self {
            max_reuses_per_page: default_max_reuses_per_page(),
            max_page_age_secs: default_max_page_age_secs(),
            idle_ttl_secs: default_idle_ttl_secs(),
            in_page_new_chat_enabled: false,
            in_page_new_chat_providers: Vec::new(),
            new_chat_timeout_ms: default_new_chat_timeout_ms(),
            account_check_ttl_secs: default_account_check_ttl_secs(),
            in_page_rewrite_new_conversation: true,
            in_page_reuse_cap: default_in_page_reuse_cap(),
            max_transcript_turns: default_max_transcript_turns(),
        }
    }
}

impl WarmPagesConfig {
    pub(crate) fn in_page_new_chat_for(&self, provider: &str) -> bool {
        // Qwen stays deferred until its challenge/WAF issues are resolved.
        // Meta AI turn selectors are unverified: live replies leave user/asst
        // counts at 0, so leftover=0 cannot prove a clean page.
        if matches!(provider, "qwen" | "metaai") {
            return false;
        }
        self.in_page_new_chat_enabled
            && (self.in_page_new_chat_providers.is_empty()
                || self
                    .in_page_new_chat_providers
                    .iter()
                    .any(|name| name == provider))
    }
}

impl WarmPagesConfig {
    pub(crate) fn recycle_reason(
        &self,
        reuse_count: u64,
        age: std::time::Duration,
        idle: std::time::Duration,
    ) -> Option<&'static str> {
        if self.max_reuses_per_page > 0 && reuse_count >= self.max_reuses_per_page {
            return Some("max_reuses");
        }
        if self.max_page_age_secs > 0 && age.as_secs() >= self.max_page_age_secs {
            return Some("max_age");
        }
        if self.idle_ttl_secs > 0 && idle.as_secs() >= self.idle_ttl_secs {
            return Some("idle_ttl");
        }
        None
    }
}

fn default_cached_provider_pages() -> usize {
    6
}

fn default_dedicated_provider_threads() -> Vec<String> {
    vec![
        "chatgpt".to_owned(),
        "metaai".to_owned(),
        "gemini".to_owned(),
        "lumo".to_owned(),
    ]
}

fn default_max_reuses_per_page() -> u64 {
    50
}

fn default_in_page_reuse_cap() -> u64 {
    3
}

fn default_max_transcript_turns() -> u64 {
    12
}

fn default_max_page_age_secs() -> u64 {
    21_600
}

fn default_idle_ttl_secs() -> u64 {
    3_600
}

fn default_new_chat_timeout_ms() -> u64 {
    3_000
}

fn default_account_check_ttl_secs() -> u64 {
    300
}

impl Default for ObscuraConfig {
    fn default() -> Self {
        Self {
            max_cached_provider_pages: default_cached_provider_pages(),
            discover_models_on_startup: false,
            stealth: true,
            user_agent: None,
            storage_dir: None,
            dedicated_provider_threads: default_dedicated_provider_threads(),
            warm_pages: WarmPagesConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderTransport {
    #[default]
    Browser,
    ChatgptOauth,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderConfig {
    pub name: String,
    #[serde(default)]
    pub transport: ProviderTransport,
    /// Optional account-catalog model slug for the generic chatgpt alias.
    #[serde(default)]
    pub oauth_model: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_priority")]
    pub priority: u32,
    /// Owner preference under `pool_strategy: round_robin`: how many turns
    /// in each rotation cycle this provider leads, relative to the others
    /// (1..=100, default 1). `priority` still orders the fallbacks.
    #[serde(default = "default_routing_share")]
    pub routing_share: u32,
    /// Model "auto" only: when a send to this provider is not confirmed (no
    /// first output in time, or an unconfirmed submit), try the next
    /// provider instead of ending the request with 424. Enable only for a
    /// provider whose account cannot act on a prompt (no connectors): a
    /// re-sent prompt may then appear twice in the provider history.
    #[serde(default)]
    pub failover_after_unconfirmed: bool,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    /// Conservative fallback idle grace after response text stabilizes, in milliseconds.
    #[serde(default = "default_completion_idle_ms")]
    pub completion_idle_ms: u64,
    #[serde(default = "default_queue_timeout")]
    pub queue_timeout_seconds: u64,
    #[serde(default = "default_pool")]
    pub session_pool_size: usize,
    /// Minimum delay between provider sends, with bounded jitter.
    #[serde(default = "default_provider_interval_ms")]
    pub min_request_interval_ms: u64,
    /// Maximum provider sends per UTC day; zero is invalid.
    #[serde(default = "default_provider_daily_cap")]
    pub daily_request_cap: u32,
    /// Hard maximum for cap probing (#2060). When set above
    /// `daily_request_cap`, a provider that reaches its effective cap with no
    /// usage-limit signal today gets 50% more requests, up to this ceiling.
    /// Unset: the cap stays fixed at `daily_request_cap`.
    #[serde(default)]
    pub cap_probe_ceiling: Option<u32>,
    /// Observation mode (#2102): an unstable provider is offered to "auto"
    /// only through a rate-limited rotation of its own.
    #[serde(default)]
    pub observation: ProviderObservation,
    /// Largest prompt, in characters, the provider's composer accepts
    /// (#2108). Longer replays are fitted by omitting the oldest turns; when
    /// that cannot fit, the provider is skipped for the request. Unset uses
    /// the known limit for the provider (Gemini: 32,000, less a margin).
    #[serde(default)]
    pub max_prompt_chars: Option<usize>,
    #[serde(default)]
    pub models: Vec<String>,
    /// Optional full replacement selector lists for this provider. Omitted roles use defaults.
    #[serde(default)]
    pub selectors: ProviderSelectorOverrides,
}

/// Per-provider observation settings (#2102). An observed provider stays
/// enabled and reachable when pinned, but model "auto" offers it at most one
/// attempt per `min_interval_seconds` and `daily_cap` attempts in any 24
/// hours, ahead of the normal providers so a failure falls back within the
/// same request. Outside that budget "auto" skips it without waiting.
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderObservation {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_observation_interval_seconds")]
    pub min_interval_seconds: u64,
    #[serde(default = "default_observation_daily_cap")]
    pub daily_cap: u32,
}

/// Gemini's composer truncates input at 32,000 characters (#2108); keep a
/// margin for the composer's own accounting.
const GEMINI_PROMPT_CHAR_LIMIT: usize = 31_000;

impl ProviderConfig {
    /// Effective prompt size limit for this provider, if any (#2108).
    pub fn prompt_char_limit(&self) -> Option<usize> {
        self.max_prompt_chars.or_else(|| {
            self.name
                .eq_ignore_ascii_case("gemini")
                .then_some(GEMINI_PROMPT_CHAR_LIMIT)
        })
    }
}

impl Default for ProviderObservation {
    fn default() -> Self {
        Self {
            enabled: false,
            min_interval_seconds: default_observation_interval_seconds(),
            daily_cap: default_observation_daily_cap(),
        }
    }
}

/// Declarative selector overrides; an explicitly empty list is rejected.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProviderSelectorOverrides {
    #[serde(default)]
    pub picker: Option<Vec<String>>,
    #[serde(default)]
    pub input: Option<Vec<String>>,
    #[serde(default)]
    pub send: Option<Vec<String>>,
    #[serde(default)]
    pub response: Option<Vec<String>>,
    #[serde(default)]
    pub new_chat: Option<Vec<String>>,
}

impl ProviderConfig {
    pub fn uses_oauth(&self) -> bool {
        self.name == "chatgpt" && self.transport == ProviderTransport::ChatgptOauth
    }
}

impl AppConfig {
    pub fn load(p: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(p).map_err(|e| {
            anyhow::anyhow!(
                "cannot read config {}: {e} (copy config.example.yaml to config.yaml)",
                p.display()
            )
        })?;
        let mut cfg: Self = serde_yaml::from_str(&raw)?;
        if let Ok(port) = std::env::var("PORT") {
            cfg.server.port = parse_port_override(&port)?;
        }
        if std::env::var("CHAT_GATEWAY_OWNER_AUTH_FROM_ENV").as_deref() == Ok("1") {
            let key =
                zeroize::Zeroizing::new(std::env::var("CHAT_GATEWAY_API_KEY").map_err(|_| {
                    anyhow::anyhow!("CHAT_GATEWAY_API_KEY is required for owner auth")
                })?);
            cfg.install_environment_owner_key(&key)?;
        }
        cfg.validate()?;
        cfg.providers.sort_by_key(|x| x.priority);
        Ok(cfg)
    }

    /// Explicit local-owner opt-in; hash in the gateway process, never in a
    /// launcher, command line, config file, or diagnostic. Not remote enablement.
    fn install_environment_owner_key(&mut self, key: &str) -> anyhow::Result<()> {
        use sha2::Digest;
        if key.len() < 32 || !key.bytes().all(|b| b.is_ascii_graphic()) {
            anyhow::bail!("CHAT_GATEWAY_API_KEY must be at least 32 printable non-whitespace ASCII characters");
        }
        if !self.auth.keys.is_empty() {
            anyhow::bail!("environment owner auth requires an empty configured auth.keys list");
        }
        self.auth.keys.push(ApiKeyConfig {
            name: "runtime-owner".to_owned(),
            secret_hash: format!("{:x}", sha2::Sha256::digest(key.as_bytes())),
            scopes: vec!["admin".into(), "chat".into()],
            provider_allowlist: None,
            tool_allowlist: None,
        });
        Ok(())
    }

    /// Reject configuration that would otherwise be silently ignored or
    /// create zero-capacity pools / immediately-expiring provider requests.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.server.port == 0 {
            anyhow::bail!("server.port must be between 1 and 65535");
        }
        if !(50..=5_000).contains(&self.server.gateway_poll_tick_ms) {
            anyhow::bail!("server.gateway_poll_tick_ms must be between 50 and 5000 milliseconds");
        }
        if !(10..=3_600).contains(&self.server.first_event_timeout_seconds) {
            anyhow::bail!("server.first_event_timeout_seconds must be between 10 and 3600 seconds");
        }
        if self.server.availability_wait_seconds > 600 {
            anyhow::bail!("server.availability_wait_seconds must be between 0 and 600 seconds");
        }
        if self.server.refusal_wait_seconds > 600 {
            anyhow::bail!("server.refusal_wait_seconds must be between 0 and 600 seconds");
        }
        if self.server.busy_wait_seconds > 900 {
            anyhow::bail!("server.busy_wait_seconds must be between 0 and 900 seconds");
        }
        if self.server.refusal_memory_seconds > 86_400 {
            anyhow::bail!("server.refusal_memory_seconds must be between 0 and 86400 seconds");
        }
        let follow_up = &self.server.follow_up;
        if follow_up.prompt.trim().is_empty() || follow_up.prompt.chars().count() > 500 {
            anyhow::bail!("server.follow_up.prompt must be 1 to 500 characters");
        }
        if !(1..=3).contains(&follow_up.max_attempts) {
            anyhow::bail!("server.follow_up.max_attempts must be between 1 and 3");
        }
        let diagnose = &self.server.provider_diagnose;
        if !(1..=100).contains(&diagnose.daily_cap) {
            anyhow::bail!("server.provider_diagnose.daily_cap must be between 1 and 100");
        }
        if diagnose.min_interval_seconds > 3_600 {
            anyhow::bail!(
                "server.provider_diagnose.min_interval_seconds must be between 0 and 3600"
            );
        }
        if diagnose.prompt.trim().is_empty() || diagnose.prompt.chars().count() > 500 {
            anyhow::bail!("server.provider_diagnose.prompt must be 1 to 500 characters");
        }
        for provider in &self.providers {
            if !(1..=100).contains(&provider.routing_share) {
                anyhow::bail!(
                    "providers[{}].routing_share must be between 1 and 100",
                    provider.name
                );
            }
            let observation = &provider.observation;
            if observation.enabled
                && (observation.min_interval_seconds == 0 || observation.daily_cap == 0)
            {
                anyhow::bail!(
                    "providers[{}].observation.min_interval_seconds and daily_cap must be greater than zero",
                    provider.name
                );
            }
        }
        if !["priority", "round_robin"].contains(&self.server.pool_strategy.as_str()) {
            anyhow::bail!("server.pool_strategy must be \"priority\" or \"round_robin\"");
        }
        if self.memory.max_tokens == 0 {
            anyhow::bail!("memory.max_tokens must be greater than zero");
        }
        if self.memory.retention_days > 36_500 {
            anyhow::bail!("memory.retention_days must be 0 (disabled) or at most 36500 days");
        }
        self.audit.validate()?;
        if self.memory.strategy != "sliding_window" {
            anyhow::bail!(
                "unsupported memory.strategy '{}'; supported value: sliding_window",
                self.memory.strategy
            );
        }

        const PROVIDERS: &[&str] = &[
            "qwen",
            "metaai",
            "claude",
            "chatgpt",
            "gemini",
            "grok",
            "mistral",
            "perplexity",
            "manus",
            "lumo",
        ];
        if !(1..=9).contains(&self.obscura.max_cached_provider_pages) {
            anyhow::bail!("obscura.max_cached_provider_pages must be between 1 and 9");
        }
        if self.obscura.warm_pages.max_reuses_per_page > 10_000 {
            anyhow::bail!(
                "obscura.warm_pages.max_reuses_per_page must be 0 (disabled) or at most 10000"
            );
        }
        if self.obscura.warm_pages.max_page_age_secs > 604_800 {
            anyhow::bail!(
                "obscura.warm_pages.max_page_age_secs must be 0 (disabled) or at most 604800"
            );
        }
        if self.obscura.warm_pages.idle_ttl_secs > 604_800 {
            anyhow::bail!(
                "obscura.warm_pages.idle_ttl_secs must be 0 (disabled) or at most 604800"
            );
        }
        if self.obscura.warm_pages.in_page_reuse_cap > 10_000 {
            anyhow::bail!(
                "obscura.warm_pages.in_page_reuse_cap must be 0 (disabled) or at most 10000"
            );
        }
        if self.obscura.warm_pages.max_transcript_turns > 10_000 {
            anyhow::bail!(
                "obscura.warm_pages.max_transcript_turns must be 0 (disabled) or at most 10000"
            );
        }
        if !(100..=15_000).contains(&self.obscura.warm_pages.new_chat_timeout_ms) {
            anyhow::bail!("obscura.warm_pages.new_chat_timeout_ms must be between 100 and 15000");
        }
        if self.obscura.warm_pages.account_check_ttl_secs > 3_600 {
            anyhow::bail!(
                "obscura.warm_pages.account_check_ttl_secs must be 0 (always check) or at most 3600"
            );
        }
        for name in &self.obscura.warm_pages.in_page_new_chat_providers {
            if !PROVIDERS.contains(&name.as_str()) {
                anyhow::bail!(
                    "obscura.warm_pages.in_page_new_chat_providers contains unknown provider '{name}'"
                );
            }
        }
        let mut auth_key_names = HashSet::new();
        for key in &self.auth.keys {
            if !auth_key_names.insert(key.name.trim().to_ascii_lowercase()) {
                anyhow::bail!(
                    "auth key names must be unique (case-insensitive): '{}'",
                    key.name
                );
            }
            if key.name.trim().is_empty() {
                anyhow::bail!("auth key name must not be empty");
            }
            if key.secret_hash.len() != 64
                || !key.secret_hash.bytes().all(|b| b.is_ascii_hexdigit())
            {
                anyhow::bail!(
                    "auth key '{}' secret_hash must be a 64-character SHA-256 hex digest",
                    key.name
                );
            }
            if key.scopes.is_empty()
                || key
                    .scopes
                    .iter()
                    .any(|scope| !matches!(scope.as_str(), "chat" | "admin" | "audit"))
            {
                anyhow::bail!(
                    "auth key '{}' scopes must be chat, audit or admin",
                    key.name
                );
            }
            if let Some(tool) = key
                .tool_allowlist
                .iter()
                .flatten()
                .find(|tool| !crate::tool_calls::valid_tool_name(tool))
            {
                anyhow::bail!(
                    "auth key '{}' has an invalid tool name '{tool}' in tool_allowlist",
                    key.name
                );
            }
            if let Some(providers) = &key.provider_allowlist {
                if providers
                    .iter()
                    .any(|provider| !PROVIDERS.contains(&provider.as_str()))
                {
                    anyhow::bail!(
                        "auth key '{}' has an unknown provider in provider_allowlist",
                        key.name
                    );
                }
            }
        }

        let mut seen = std::collections::HashSet::new();
        for provider in &self.providers {
            if !PROVIDERS.contains(&provider.name.as_str()) {
                anyhow::bail!("unknown provider '{}'", provider.name);
            }
            if !seen.insert(provider.name.as_str()) {
                anyhow::bail!("duplicate provider '{}'", provider.name);
            }
            if provider.transport == ProviderTransport::ChatgptOauth && provider.name != "chatgpt" {
                anyhow::bail!("chatgpt_oauth transport is supported only for chatgpt");
            }
            if let Some(model) = &provider.oauth_model {
                if provider.transport != ProviderTransport::ChatgptOauth
                    || model.is_empty()
                    || model.len() > 128
                    || !model
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                {
                    anyhow::bail!("oauth_model requires chatgpt_oauth and a valid model slug");
                }
            }
            if provider.timeout_seconds == 0 {
                anyhow::bail!(
                    "provider '{}' timeout_seconds must be greater than zero",
                    provider.name
                );
            }
            if !(1_000..=60_000).contains(&provider.completion_idle_ms) {
                anyhow::bail!(
                    "provider '{}' completion_idle_ms must be between 1000 and 60000 milliseconds",
                    provider.name
                );
            }
            if provider.queue_timeout_seconds == 0 {
                anyhow::bail!(
                    "provider '{}' queue_timeout_seconds must be greater than zero",
                    provider.name
                );
            }
            if provider.session_pool_size == 0 {
                anyhow::bail!(
                    "provider '{}' session_pool_size must be greater than zero",
                    provider.name
                );
            }
            if provider.min_request_interval_ms == 0 {
                anyhow::bail!(
                    "provider '{}' min_request_interval_ms must be greater than zero",
                    provider.name
                );
            }
            if provider.daily_request_cap == 0 {
                anyhow::bail!(
                    "provider '{}' daily_request_cap must be greater than zero",
                    provider.name
                );
            }
            for (role, selectors) in [
                ("picker", &provider.selectors.picker),
                ("input", &provider.selectors.input),
                ("send", &provider.selectors.send),
                ("response", &provider.selectors.response),
                ("new_chat", &provider.selectors.new_chat),
            ] {
                if let Some(selectors) = selectors {
                    if selectors.is_empty() || selectors.len() > 16 {
                        anyhow::bail!(
                            "provider '{}' selectors.{} must contain 1-16 entries",
                            provider.name,
                            role
                        );
                    }
                    for selector in selectors {
                        if selector.trim().is_empty()
                            || selector.len() > 512
                            || selector.chars().any(|ch| ch.is_control())
                            || selector.contains(":has-text(")
                            || matches!(
                                selector.as_str(),
                                "button[type=\"submit\"]" | "button:has(svg)"
                            )
                        {
                            anyhow::bail!(
                                "provider '{}' selectors.{} contains an invalid selector",
                                provider.name,
                                role
                            );
                        }
                        if selector.starts_with("text:") && !matches!(role, "picker") {
                            anyhow::bail!(
                                "provider '{}' only supports text: selectors for the picker role",
                                provider.name
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn provider(&self, name: &str) -> Option<&ProviderConfig> {
        self.providers.iter().find(|p| p.name == name)
    }
}

fn parse_port_override(value: &str) -> anyhow::Result<u16> {
    value.parse::<u16>().map_err(|error| {
        anyhow::anyhow!(
            "invalid PORT value '{value}': expected an integer from 1 to 65535 ({error})"
        )
    })
}

fn default_true() -> bool {
    true
}
fn default_port() -> u16 {
    8080
}
fn default_gateway_poll_tick_ms() -> u64 {
    350
}
fn default_first_event_timeout_seconds() -> u64 {
    240
}
fn default_availability_wait_seconds() -> u64 {
    30
}
fn default_refusal_wait_seconds() -> u64 {
    120
}
fn default_busy_wait_seconds() -> u64 {
    300
}
fn default_refusal_memory_seconds() -> u64 {
    1800
}
fn default_follow_up_prompt() -> String {
    "continue".to_owned()
}
fn default_follow_up_max_attempts() -> u32 {
    1
}
fn default_observation_interval_seconds() -> u64 {
    900
}
fn default_observation_daily_cap() -> u32 {
    12
}
fn default_pool_strategy() -> String {
    "priority".to_owned()
}
fn default_priority() -> u32 {
    99
}
fn default_routing_share() -> u32 {
    1
}
fn default_timeout() -> u64 {
    120
}
fn default_completion_idle_ms() -> u64 {
    15_000
}
fn default_queue_timeout() -> u64 {
    30
}
fn default_pool() -> usize {
    2
}
fn default_provider_interval_ms() -> u64 {
    5_000
}
fn default_provider_daily_cap() -> u32 {
    100
}
fn default_max_tokens() -> usize {
    8000
}
fn default_strategy() -> String {
    "sliding_window".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_configuration_enables_manus_without_changing_other_providers() {
        let example: AppConfig = serde_yaml::from_str(include_str!("../config.example.yaml"))
            .expect("example YAML parses");
        example.validate().expect("example configuration validates");
        let manus = example.provider("manus").expect("Manus configured");
        assert!(manus.enabled);
        assert_eq!(manus.models, vec!["manus".to_owned()]);
        assert_eq!(manus.timeout_seconds, 300);
        assert_eq!(manus.queue_timeout_seconds, 30);
        assert_eq!(manus.session_pool_size, 1);
        assert_eq!(manus.min_request_interval_ms, 5_000);
        assert_eq!(manus.daily_request_cap, 100);
        assert!(example
            .providers
            .iter()
            .filter(|provider| provider.name != "manus")
            .all(|provider| !provider.enabled));
    }

    fn config(yaml: &str) -> AppConfig {
        serde_yaml::from_str(yaml).expect("test config parses")
    }

    #[test]
    fn first_event_timeout_defaults_below_client_timeouts_and_validates_bounds() {
        let defaults = config("providers: []\n");
        assert_eq!(defaults.server.first_event_timeout_seconds, 240);
        assert!(
            config("server:\n  first_event_timeout_seconds: 9\nproviders: []\n")
                .validate()
                .is_err()
        );
        assert!(
            config("server:\n  first_event_timeout_seconds: 3601\nproviders: []\n")
                .validate()
                .is_err()
        );
        assert!(
            config("server:\n  first_event_timeout_seconds: 120\nproviders: []\n")
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn observation_defaults_off_and_parses_overrides() {
        let cfg = config(
            "providers:\n  - name: gemini\n  - name: qwen\n    observation:\n      enabled: true\n      min_interval_seconds: 60\n",
        );
        let default = &cfg.providers[0].observation;
        assert!(!default.enabled);
        assert_eq!((default.min_interval_seconds, default.daily_cap), (900, 12));
        let observed = &cfg.providers[1].observation;
        assert!(observed.enabled);
        assert_eq!(
            (observed.min_interval_seconds, observed.daily_cap),
            (60, 12)
        );
    }

    #[test]
    fn prompt_char_limit_defaults_for_gemini_and_can_be_configured() {
        let cfg = config(
            "providers:\n  - name: gemini\n  - name: metaai\n  - name: qwen\n    max_prompt_chars: 9000\n",
        );
        assert_eq!(cfg.providers[0].prompt_char_limit(), Some(31_000));
        assert_eq!(cfg.providers[1].prompt_char_limit(), None);
        assert_eq!(cfg.providers[2].prompt_char_limit(), Some(9000));
    }

    #[test]
    fn observation_rejects_a_zero_budget() {
        let cfg = config(
            "providers:\n  - name: qwen\n    observation:\n      enabled: true\n      daily_cap: 0\n",
        );
        let error = cfg.validate().unwrap_err().to_string();
        assert!(error.contains("providers[qwen].observation"), "{error}");
    }

    #[test]
    fn cap_probe_ceiling_defaults_to_none_and_parses() {
        let cfg = config("providers:\n  - name: gemini\n");
        assert_eq!(cfg.providers[0].cap_probe_ceiling, None);
        let cfg = config("providers:\n  - name: gemini\n    cap_probe_ceiling: 1000\n");
        assert_eq!(cfg.providers[0].cap_probe_ceiling, Some(1000));
    }

    #[test]
    fn rejects_malformed_port_environment_override() {
        assert!(parse_port_override("not-a-port").is_err());
        assert!(parse_port_override("65536").is_err());
        assert_eq!(parse_port_override("8081").unwrap(), 8081);
    }

    #[test]
    fn gateway_poll_tick_has_safe_default_and_validates_bounds() {
        let defaults = config("providers: []\n");
        assert_eq!(defaults.server.gateway_poll_tick_ms, 350);
        assert!(defaults.validate().is_ok());

        let too_fast = config("server:\n  gateway_poll_tick_ms: 49\nproviders: []\n");
        assert!(too_fast.validate().is_err());
        let too_slow = config("server:\n  gateway_poll_tick_ms: 5001\nproviders: []\n");
        assert!(too_slow.validate().is_err());
        let configured = config("server:\n  gateway_poll_tick_ms: 200\nproviders: []\n");
        assert_eq!(configured.server.gateway_poll_tick_ms, 200);
        assert!(configured.validate().is_ok());
    }

    #[test]
    fn availability_wait_has_safe_default_and_validates_bounds() {
        let defaults = config("providers: []\n");
        assert_eq!(defaults.server.availability_wait_seconds, 30);
        assert_eq!(defaults.server.refusal_wait_seconds, 120);
        assert_eq!(defaults.server.refusal_memory_seconds, 1800);
        assert_eq!(defaults.server.busy_wait_seconds, 300);
        assert!(defaults.server.follow_up.applies_to("chatgpt"));
        assert_eq!(defaults.server.follow_up.prompt, "continue");
        assert_eq!(defaults.server.follow_up.max_attempts, 1);
        assert!(defaults.validate().is_ok());

        let legacy = config("server:\n  availability_wait_seconds: 0\nproviders: []\n");
        assert_eq!(legacy.server.availability_wait_seconds, 0);
        assert!(legacy.validate().is_ok());
        let configured = config("server:\n  availability_wait_seconds: 120\nproviders: []\n");
        assert_eq!(configured.server.availability_wait_seconds, 120);
        assert!(configured.validate().is_ok());
        let too_long = config("server:\n  availability_wait_seconds: 601\nproviders: []\n");
        assert!(too_long.validate().is_err());
    }

    #[test]
    fn follow_up_and_refusal_settings_validate_bounds() {
        let configured = config(
            "server:\n  refusal_wait_seconds: 300\n  refusal_memory_seconds: 0\n  follow_up:\n    prompt: go on\n    max_attempts: 2\n    providers: [metaai]\nproviders: []\n",
        );
        assert!(configured.validate().is_ok());
        assert_eq!(configured.server.follow_up.prompt, "go on");
        assert!(configured.server.follow_up.applies_to("metaai"));
        assert!(!configured.server.follow_up.applies_to("chatgpt"));
        let disabled = config("server:\n  follow_up:\n    enabled: false\nproviders: []\n");
        assert!(!disabled.server.follow_up.applies_to("metaai"));
        let diagnose = config(
            "server:\n  provider_diagnose:\n    enabled: true\n    daily_cap: 5\n    min_interval_seconds: 0\n    prompt: explain the {error}\nproviders: []\n",
        );
        assert!(diagnose.validate().is_ok());
        assert_eq!(diagnose.server.provider_diagnose.daily_cap, 5);
        assert!(
            config("server:\n  provider_diagnose:\n    daily_cap: 0\nproviders: []\n")
                .validate()
                .is_err()
        );
        for bad in [
            "server:\n  refusal_wait_seconds: 601\nproviders: []\n",
            "server:\n  refusal_memory_seconds: 86401\nproviders: []\n",
            "server:\n  busy_wait_seconds: 901\nproviders: []\n",
            "server:\n  follow_up:\n    prompt: '  '\nproviders: []\n",
            "server:\n  follow_up:\n    max_attempts: 0\nproviders: []\n",
            "server:\n  follow_up:\n    max_attempts: 4\nproviders: []\n",
        ] {
            assert!(config(bad).validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn pool_strategy_defaults_to_priority_and_validates_names() {
        let defaults = config("providers: []\n");
        assert_eq!(defaults.server.pool_strategy, "priority");
        assert!(defaults.validate().is_ok());
        let round_robin = config("server:\n  pool_strategy: round_robin\nproviders: []\n");
        assert_eq!(round_robin.server.pool_strategy, "round_robin");
        assert!(round_robin.validate().is_ok());
        let unknown = config("server:\n  pool_strategy: random\nproviders: []\n");
        assert!(unknown.validate().is_err());
    }

    #[test]
    fn rejects_port_zero() {
        let cfg = config("server:\n  port: 0\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn obscura_user_agent_is_optional_and_deserializes_when_configured() {
        let defaults = config("providers: []\n");
        assert_eq!(defaults.obscura.user_agent, None);

        let configured = config("obscura:\n  user_agent: 'Example Browser UA'\nproviders: []\n");
        assert_eq!(
            configured.obscura.user_agent.as_deref(),
            Some("Example Browser UA")
        );
    }

    #[test]
    fn accepts_supported_provider_configuration() {
        let cfg = config("memory:\n  max_tokens: 4000\nproviders:\n  - name: chatgpt\n    timeout_seconds: 30\n    session_pool_size: 1\n");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn configurable_selector_groups_parse_and_validate() {
        let cfg = config("providers:\n  - name: chatgpt\n    selectors:\n      input: ['textarea[name=prompt]']\n      send: ['form button[aria-label=Send]']\n");
        assert!(cfg.validate().is_ok());
        assert_eq!(
            cfg.providers[0].selectors.input.as_ref().unwrap()[0],
            "textarea[name=prompt]"
        );
        let empty = config("providers:\n  - name: grok\n    selectors:\n      send: []\n");
        assert!(empty.validate().is_err());
        let generic =
            config("providers:\n  - name: grok\n    selectors:\n      send: ['button:has(svg)']\n");
        assert!(generic.validate().is_err());
    }

    #[test]
    fn rejects_unknown_or_duplicate_providers() {
        let unknown = config("providers:\n  - name: custom-provider\n");
        assert!(unknown.validate().is_err());

        let duplicate = config("providers:\n  - name: chatgpt\n  - name: chatgpt\n");
        assert!(duplicate.validate().is_err());
    }

    #[test]
    fn rejects_duplicate_api_key_names_case_insensitively() {
        let cfg = config(
            "auth:\n  keys:\n    - name: alpha\n      secret_hash: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n      scopes: [chat]\n    - name: ALPHA\n      secret_hash: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n      scopes: [admin]\n",
        );
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn permits_a_safe_configuration_with_no_enabled_providers() {
        let none = config("providers:\n  - name: chatgpt\n    enabled: false\n");
        assert!(none.validate().is_ok());

        let empty = config("providers: []\n");
        assert!(empty.validate().is_ok());
    }

    #[test]
    fn provider_completion_idle_grace_defaults_and_validates_bounds() {
        let defaults = config("providers:\n  - name: chatgpt\n");
        assert_eq!(
            defaults.provider("chatgpt").unwrap().completion_idle_ms,
            15_000
        );
        assert!(defaults.validate().is_ok());

        let too_short = config("providers:\n  - name: chatgpt\n    completion_idle_ms: 999\n");
        assert!(too_short.validate().is_err());
        let too_long = config("providers:\n  - name: chatgpt\n    completion_idle_ms: 60001\n");
        assert!(too_long.validate().is_err());
        let configured = config("providers:\n  - name: chatgpt\n    completion_idle_ms: 12000\n");
        assert_eq!(
            configured.provider("chatgpt").unwrap().completion_idle_ms,
            12_000
        );
        assert!(configured.validate().is_ok());
    }

    #[test]
    fn rejects_zero_capacity_or_timeout() {
        let timeout = config("providers:\n  - name: chatgpt\n    timeout_seconds: 0\n");
        assert!(timeout.validate().is_err());

        let pool = config("providers:\n  - name: chatgpt\n    session_pool_size: 0\n");
        assert!(pool.validate().is_err());
    }

    #[test]
    fn rejects_zero_provider_pacing_budgets() {
        let interval = config("providers:\n  - name: chatgpt\n    min_request_interval_ms: 0\n");
        assert!(interval.validate().is_err());

        let cap = config("providers:\n  - name: chatgpt\n    daily_request_cap: 0\n");
        assert!(cap.validate().is_err());

        let defaults = config("providers:\n  - name: chatgpt\n");
        assert!(defaults.validate().is_ok());
        assert_eq!(defaults.providers[0].min_request_interval_ms, 5_000);
        assert_eq!(defaults.providers[0].daily_request_cap, 100);
    }

    #[test]
    fn rejects_zero_queue_timeout() {
        let cfg = config("providers:\n  - name: chatgpt\n    queue_timeout_seconds: 0\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn defaults_queue_timeout_to_thirty_seconds() {
        let cfg = config("providers:\n  - name: chatgpt\n");
        assert_eq!(cfg.provider("chatgpt").unwrap().queue_timeout_seconds, 30);
    }

    #[test]
    fn explicit_environment_owner_auth_is_hashed_and_rejects_unsafe_input() {
        let mut cfg = config("");
        for bad in [
            "short",
            "                                ",
            "long-enough-but-with-a-space-123456789 ",
            "non-ascii-登录-123456789012345678901234567890",
        ] {
            assert!(cfg.install_environment_owner_key(bad).is_err());
            assert!(cfg.auth.keys.is_empty());
        }
        let dummy = "offline-test-owner-key-not-a-real-credential";
        cfg.install_environment_owner_key(dummy).unwrap();
        assert_ne!(cfg.auth.keys[0].secret_hash, dummy);
        assert_eq!(cfg.auth.keys[0].secret_hash.len(), 64);
        assert!(cfg.auth.keys[0].scopes.iter().any(|s| s == "admin"));
        assert!(cfg.validate().is_ok());
        assert!(cfg.install_environment_owner_key(dummy).is_err());
    }

    #[test]
    fn conversation_retention_is_disabled_by_default_and_bounded_when_enabled() {
        let defaults = config("");
        assert_eq!(defaults.memory.retention_days, 0);

        let enabled = config("memory:\n  retention_days: 30\n");
        assert_eq!(enabled.memory.retention_days, 30);
        assert!(enabled.validate().is_ok());

        let excessive = config("memory:\n  retention_days: 36501\n");
        assert!(excessive.validate().is_err());
    }

    #[test]
    fn rejects_zero_memory_budget_and_unknown_strategy() {
        let budget = config("memory:\n  max_tokens: 0\n");
        assert!(budget.validate().is_err());

        let strategy = config("memory:\n  strategy: full_history\n");
        assert!(strategy.validate().is_err());
    }

    #[test]
    fn validates_hashed_api_key_scopes_and_provider_allowlists() {
        let valid = config("auth:\n  keys:\n    - name: local-client\n      secret_hash: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n      scopes: [chat]\n      provider_allowlist: [chatgpt]\n");
        assert!(valid.validate().is_ok());

        let bad_hash = config("auth:\n  keys:\n    - name: local-client\n      secret_hash: plaintext\n      scopes: [chat]\n");
        assert!(bad_hash.validate().is_err());

        let bad_scope = config("auth:\n  keys:\n    - name: local-client\n      secret_hash: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n      scopes: [root]\n");
        assert!(bad_scope.validate().is_err());

        let tools = |list: &str| {
            config(&format!("auth:\n  keys:\n    - name: local-client\n      secret_hash: {}\n      scopes: [chat]\n      tool_allowlist: {list}\n", "a".repeat(64)))
        };
        assert!(tools("[read, grep]").validate().is_ok());
        assert!(tools("[]").validate().is_ok());
        assert!(tools("['rm -rf']").validate().is_err());
        let bad_provider = config("auth:\n  keys:\n    - name: local-client\n      secret_hash: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n      scopes: [chat]\n      provider_allowlist: [unknown]\n");
        assert!(bad_provider.validate().is_err());
    }
}

#[cfg(test)]
mod browser_resource_limits_tests {
    use super::*;
    #[test]
    fn browser_defaults_bound_cached_pages_and_do_not_eagerly_discover_apps() {
        let cfg: AppConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(cfg.obscura.max_cached_provider_pages, 6);
        assert_eq!(
            cfg.obscura.dedicated_provider_threads,
            vec![
                "chatgpt".to_owned(),
                "metaai".to_owned(),
                "gemini".to_owned(),
                "lumo".to_owned()
            ]
        );
        assert_eq!(cfg.obscura.warm_pages.max_reuses_per_page, 50);
        assert_eq!(cfg.obscura.warm_pages.max_page_age_secs, 21_600);
        assert_eq!(cfg.obscura.warm_pages.idle_ttl_secs, 3_600);
        assert!(!cfg.obscura.warm_pages.in_page_new_chat_enabled);
        assert!(cfg.obscura.warm_pages.in_page_new_chat_providers.is_empty());
        assert_eq!(cfg.obscura.warm_pages.new_chat_timeout_ms, 3_000);
        assert_eq!(cfg.obscura.warm_pages.account_check_ttl_secs, 300);
        assert!(!cfg.obscura.discover_models_on_startup);
        for capacity in [0, 10] {
            let cfg: AppConfig = serde_yaml::from_str(&format!(
                "obscura:\n  max_cached_provider_pages: {capacity}\n"
            ))
            .unwrap();
            assert!(cfg.validate().is_err());
        }
    }

    #[test]
    fn warm_page_recycle_knobs_parse_and_reject_out_of_range_values() {
        let cfg: AppConfig = serde_yaml::from_str(
            "obscura:\n  warm_pages:\n    max_reuses_per_page: 0\n    max_page_age_secs: 0\n    idle_ttl_secs: 0\n",
        )
        .unwrap();
        cfg.validate().expect("zero disables each recycle limit");
        assert_eq!(cfg.obscura.warm_pages.max_reuses_per_page, 0);
        assert!(cfg
            .obscura
            .warm_pages
            .recycle_reason(
                50,
                std::time::Duration::from_secs(21_600),
                std::time::Duration::from_secs(3_600)
            )
            .is_none());

        let parsed: AppConfig = serde_yaml::from_str(
            "obscura:\n  warm_pages:\n    max_reuses_per_page: 12\n    max_page_age_secs: 90\n    idle_ttl_secs: 30\n",
        )
        .unwrap();
        parsed.validate().unwrap();
        assert_eq!(
            parsed.obscura.warm_pages.recycle_reason(
                12,
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(1)
            ),
            Some("max_reuses")
        );
        assert_eq!(
            parsed.obscura.warm_pages.recycle_reason(
                1,
                std::time::Duration::from_secs(90),
                std::time::Duration::from_secs(1)
            ),
            Some("max_age")
        );
        assert_eq!(
            parsed.obscura.warm_pages.recycle_reason(
                1,
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(30)
            ),
            Some("idle_ttl")
        );

        for yaml in [
            "obscura:\n  warm_pages:\n    max_reuses_per_page: 10001\n",
            "obscura:\n  warm_pages:\n    max_page_age_secs: 604801\n",
            "obscura:\n  warm_pages:\n    idle_ttl_secs: 604801\n",
            "obscura:\n  warm_pages:\n    new_chat_timeout_ms: 50\n",
            "obscura:\n  warm_pages:\n    account_check_ttl_secs: 3601\n",
            "obscura:\n  warm_pages:\n    in_page_new_chat_providers: [nope]\n",
        ] {
            let cfg: AppConfig = serde_yaml::from_str(yaml).unwrap();
            assert!(cfg.validate().is_err(), "{yaml}");
        }

        let enabled: AppConfig = serde_yaml::from_str(
            "obscura:\n  warm_pages:\n    in_page_new_chat_enabled: true\n    in_page_new_chat_providers: [chatgpt]\n",
        )
        .unwrap();
        enabled.validate().unwrap();
        assert!(enabled.obscura.warm_pages.in_page_new_chat_for("chatgpt"));
        assert!(!enabled.obscura.warm_pages.in_page_new_chat_for("gemini"));
        let all: AppConfig =
            serde_yaml::from_str("obscura:\n  warm_pages:\n    in_page_new_chat_enabled: true\n")
                .unwrap();
        assert!(all.obscura.warm_pages.in_page_new_chat_for("gemini"));
        assert!(all.obscura.warm_pages.in_page_new_chat_for("lumo"));
        assert!(!all.obscura.warm_pages.in_page_new_chat_for("qwen"));
        assert!(!all.obscura.warm_pages.in_page_new_chat_for("metaai"));
        let disabled: AppConfig = serde_yaml::from_str(
            "obscura:\n  warm_pages:\n    in_page_new_chat_enabled: false\n    in_page_new_chat_providers: [chatgpt]\n",
        )
        .unwrap();
        assert!(!disabled.obscura.warm_pages.in_page_new_chat_for("chatgpt"));
        let qwen: AppConfig = serde_yaml::from_str(
            "obscura:\n  warm_pages:\n    in_page_new_chat_enabled: true\n    in_page_new_chat_providers: [qwen]\n",
        )
        .unwrap();
        qwen.validate().unwrap();
        assert!(!qwen.obscura.warm_pages.in_page_new_chat_for("qwen"));
        let metaai: AppConfig = serde_yaml::from_str(
            "obscura:\n  warm_pages:\n    in_page_new_chat_enabled: true\n    in_page_new_chat_providers: [metaai]\n",
        )
        .unwrap();
        metaai.validate().unwrap();
        assert!(!metaai.obscura.warm_pages.in_page_new_chat_for("metaai"));
    }
}
