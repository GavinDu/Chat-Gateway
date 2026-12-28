use crate::chat_backend::multimodal::Modality;
use crate::config::AppConfig;
use crate::memory::{ConversationStore, UnifiedMemory};
use std::collections::{HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

/// Provider priority + failover routing. Explicit model names must resolve;
/// only "auto" opts into routing across all enabled providers.
#[derive(Clone)]
pub struct ProviderRouter {
    cfg: Arc<AppConfig>,
    /// Round-robin offset shared by all clones: each resolution advances the
    /// starting provider so sustained load spreads across the pool instead
    /// of hammering the rank head. Only used when
    /// `server.pool_strategy == "round_robin"`.
    rotation: Arc<AtomicUsize>,
    /// AutoObservationRoutingStrategy state (#2102), per router instance:
    /// when "auto" offered each observed provider an attempt.
    observed_offers: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
    /// Adaptive observation state per observed provider (#2135).
    observed_adapt: Arc<Mutex<HashMap<String, ObservationAdapt>>>,
    /// Rotation offset among observed providers.
    observed_rotation: Arc<AtomicUsize>,
    /// Decayed attempt outcomes per provider for dynamic weights (#2163).
    routing_stats: Arc<Mutex<crate::routing_weights::RoutingStats>>,
    /// Translation variants chosen per OpenCode episode (#2164).
    translation: Arc<crate::translation_policy::TranslationPolicy>,
    /// Which client tools models call (#2129).
    tool_usage: Arc<crate::tool_calls::ToolUsage>,
    /// Recent first-output times, for the "auto" first-output wait.
    first_output: Arc<crate::first_output::FirstOutputLatency>,
}

const OBSERVATION_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// Adaptive observation (#2135): successes in a row that earn the next level.
const ADAPT_STEP_SUCCESSES: u32 = 3;
/// Failures in a row that pause an observed provider.
const ADAPT_PAUSE_FAILURES: u32 = 3;
const ADAPT_MAX_LEVEL: u32 = 6;
const ADAPT_PAUSE: Duration = Duration::from_secs(6 * 60 * 60);

/// Adaptive state of one observed provider (#2135). Each level halves the
/// offer interval and adds one more `daily_cap` of offers.
#[derive(Debug, Default, Clone, Copy)]
struct ObservationAdapt {
    level: u32,
    ok_streak: u32,
    fail_streak: u32,
    paused_until: Option<Instant>,
}

/// Reasons of provider-health failures that slow an observed provider down
/// (#2135); the `attempt_failed` reasons the live path counts.
pub(crate) const OBSERVATION_HEALTH_FAILURES: &[&str] = &[
    "session_expired",
    "challenge",
    "timeout",
    "provider_failure",
    "provider_blocked",
    "usage_limited",
    "access_denied",
    "backend_unavailable",
];

/// Apply one outcome to an observed provider's adaptive state (#2135).
/// Returns true when this failure starts a pause; the caller sets
/// `paused_until`.
fn adapt_step(adapt: &mut ObservationAdapt, success: bool) -> bool {
    if success {
        adapt.fail_streak = 0;
        adapt.paused_until = None;
        adapt.ok_streak += 1;
        if adapt.ok_streak >= ADAPT_STEP_SUCCESSES {
            adapt.ok_streak = 0;
            adapt.level = (adapt.level + 1).min(ADAPT_MAX_LEVEL);
        }
        false
    } else {
        adapt.ok_streak = 0;
        adapt.level = adapt.level.saturating_sub(1);
        adapt.fail_streak += 1;
        if adapt.fail_streak >= ADAPT_PAUSE_FAILURES {
            // One more failure after the pause pauses it again.
            adapt.fail_streak = ADAPT_PAUSE_FAILURES - 1;
            true
        } else {
            false
        }
    }
}

/// Observation budget of one observed provider (#2102), for /health.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ObservationStatus {
    pub min_interval_seconds: u64,
    pub daily_cap: u32,
    pub level: u32,
    pub paused_for_seconds: u64,
    /// Attempts "auto" offered in the last 24 hours.
    pub offers_last_24h: usize,
    /// Seconds until "auto" may offer the next attempt; 0 when it may now.
    pub next_offer_in_seconds: u64,
}

/// Retain candidates only when their declared adapter contract covers the
/// complete request. A missing/unknown adapter is intentionally rejected.
fn filter_compatible_candidates<F>(
    candidates: &mut Vec<String>,
    required_input: &[Modality],
    required_output: &[Modality],
    mut capabilities_for: F,
) where
    F: FnMut(&str) -> Option<(&'static [Modality], &'static [Modality])>,
{
    candidates.retain(|candidate| {
        let Some((input, output)) = capabilities_for(candidate) else {
            return false;
        };
        required_input
            .iter()
            .all(|modality| input.contains(modality))
            && required_output
                .iter()
                .all(|modality| output.contains(modality))
    });
}

impl ProviderRouter {
    pub fn new(cfg: Arc<AppConfig>) -> Self {
        Self {
            cfg,
            rotation: Arc::new(AtomicUsize::new(0)),
            observed_offers: Arc::new(Mutex::new(HashMap::new())),
            observed_rotation: Arc::new(AtomicUsize::new(0)),
            observed_adapt: Arc::new(Mutex::new(HashMap::new())),
            routing_stats: Arc::new(Mutex::new(Default::default())),
            translation: Arc::new(Default::default()),
            tool_usage: Arc::new(Default::default()),
            first_output: Arc::new(Default::default()),
        }
    }

    /// Recent first-output times per provider.
    pub(crate) fn first_output(&self) -> &crate::first_output::FirstOutputLatency {
        &self.first_output
    }

    /// Client tool call counts (#2129).
    pub(crate) fn tool_usage(&self) -> &crate::tool_calls::ToolUsage {
        &self.tool_usage
    }

    /// The translation policy (#2164).
    pub(crate) fn translation(&self) -> &crate::translation_policy::TranslationPolicy {
        &self.translation
    }

    /// Record one attempt's outcome for the dynamic weights (#2163).
    /// Unlike the observation budget, refusals and empty replies count:
    /// they make a provider a worse first choice.
    pub(crate) fn record_routing_outcome(
        &self,
        name: &str,
        success: bool,
        latency: Option<Duration>,
        now: Instant,
    ) {
        self.routing_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record(name, success, latency, now);
    }

    /// Current weights for the given providers and their availability.
    pub(crate) fn routing_weights(
        &self,
        providers: &[(String, f64)],
        now: Instant,
    ) -> Vec<(String, crate::routing_weights::WeightBreakdown)> {
        self.routing_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .weights(providers, now)
    }

    fn observation_for(&self, name: &str) -> Option<&crate::config::ProviderObservation> {
        self.cfg
            .providers
            .iter()
            .find(|provider| provider.name.eq_ignore_ascii_case(name))
            .map(|provider| &provider.observation)
            .filter(|observation| observation.enabled)
    }

    /// True when `name` is under observation (#2102).
    pub(crate) fn is_observed(&self, name: &str) -> bool {
        self.observation_for(name).is_some()
    }

    /// Give back the newest observation offer of `name` (#2134): "auto"
    /// offered it, but the request never dispatched to it.
    pub(crate) fn refund_observation(&self, name: &str) {
        let mut offers = self
            .observed_offers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(history) = offers.get_mut(&name.to_ascii_lowercase()) {
            history.pop_back();
        }
    }

    /// An observed provider "auto" may try LAST when no normal provider
    /// takes the request (#2140): enabled, not in `candidates`, not paused
    /// and under its adapted rolling daily cap. Its interval is not checked;
    /// the provider's own request pacing still applies at admission.
    pub(crate) fn last_resort_observed(
        &self,
        candidates: &[String],
        now: Instant,
    ) -> Option<String> {
        let offers = self
            .observed_offers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for provider in self
            .cfg
            .providers
            .iter()
            .filter(|provider| provider.enabled)
        {
            let Some(observation) = self.observation_for(&provider.name) else {
                continue;
            };
            if candidates
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&provider.name))
            {
                continue;
            }
            let (_, cap, paused_until) = self.adapted_budget(&provider.name, observation);
            if paused_until.is_some_and(|until| now < until) {
                continue;
            }
            let recent = offers
                .get(&provider.name.to_ascii_lowercase())
                .map_or(0, |history| {
                    history
                        .iter()
                        .filter(|at| now.saturating_duration_since(**at) < OBSERVATION_WINDOW)
                        .count()
                });
            if recent < cap as usize {
                return Some(provider.name.clone());
            }
        }
        None
    }

    /// Count a last-resort attempt against the observed provider's rolling
    /// daily cap (#2140).
    pub(crate) fn record_observation_offer(&self, name: &str, now: Instant) {
        self.observed_offers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push_back(now);
    }

    /// Effective (interval, daily cap, paused_until) of an observed provider.
    fn adapted_budget(
        &self,
        name: &str,
        observation: &crate::config::ProviderObservation,
    ) -> (Duration, u32, Option<Instant>) {
        let adapt = self
            .observed_adapt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&name.to_ascii_lowercase())
            .copied()
            .unwrap_or_default();
        let provider = self
            .cfg
            .providers
            .iter()
            .find(|provider| provider.name.eq_ignore_ascii_case(name));
        let floor_seconds = provider
            .map(|provider| provider.min_request_interval_ms.div_ceil(1000))
            .unwrap_or(1)
            .max(1);
        let interval = (observation.min_interval_seconds >> adapt.level).max(floor_seconds);
        let ceiling = provider
            .map(|provider| provider.daily_request_cap)
            .unwrap_or(observation.daily_cap)
            .max(observation.daily_cap);
        let cap = observation
            .daily_cap
            .saturating_mul(adapt.level + 1)
            .min(ceiling);
        (Duration::from_secs(interval), cap, adapt.paused_until)
    }

    /// Outcome of one dispatched attempt (#2135). Only observed providers
    /// adapt; `success == false` is for provider-health failures only.
    pub(crate) fn record_observation_outcome(&self, name: &str, success: bool, now: Instant) {
        if !self.is_observed(name) {
            return;
        }
        let mut states = self
            .observed_adapt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let adapt = states.entry(name.to_ascii_lowercase()).or_default();
        if adapt_step(adapt, success) {
            adapt.paused_until = Some(now + ADAPT_PAUSE);
        }
    }

    /// Warm start of the observed providers' adaptive state (#2202) from
    /// past attempt outcomes `(provider, success, at_ms)` in time order, so
    /// a restart does not forget a pause and offer a failing provider to
    /// "auto" again (live: frequent deploys kept re-offering a provider that
    /// had failed every attempt, and each post-admission timeout ended a
    /// client request). Returns the number of outcomes applied.
    pub(crate) fn seed_observation_outcomes<'a>(
        &self,
        past: impl IntoIterator<Item = (&'a str, bool, i64)>,
        now_ms: i64,
        now: Instant,
    ) -> usize {
        let mut states = self
            .observed_adapt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut paused_until_ms: HashMap<String, i64> = HashMap::new();
        let mut loaded = 0;
        for (provider, success, at_ms) in past {
            if !self.is_observed(provider) {
                continue;
            }
            let key = provider.to_ascii_lowercase();
            let adapt = states.entry(key.clone()).or_default();
            if adapt_step(adapt, success) {
                let pause_ms = ADAPT_PAUSE.as_millis().min(i64::MAX as u128) as i64;
                paused_until_ms.insert(key, at_ms.saturating_add(pause_ms));
            } else if success {
                paused_until_ms.remove(&key);
            }
            loaded += 1;
        }
        for (key, until_ms) in paused_until_ms {
            if until_ms > now_ms {
                if let Some(adapt) = states.get_mut(&key) {
                    adapt.paused_until =
                        Some(now + Duration::from_millis((until_ms - now_ms) as u64));
                }
            }
        }
        loaded
    }

    /// Read-only budget view for an observed provider; `None` when the
    /// provider is not observed. Never records an offer.
    pub(crate) fn observation_status(&self, name: &str, now: Instant) -> Option<ObservationStatus> {
        let observation = self.observation_for(name)?;
        let (interval, cap, paused_until) = self.adapted_budget(name, observation);
        let level = self
            .observed_adapt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&name.to_ascii_lowercase())
            .map_or(0, |adapt| adapt.level);
        let offers = self
            .observed_offers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = name.to_ascii_lowercase();
        let recent: Vec<&Instant> = offers
            .get(&key)
            .map(|history| {
                history
                    .iter()
                    .filter(|at| now.saturating_duration_since(**at) < OBSERVATION_WINDOW)
                    .collect()
            })
            .unwrap_or_default();
        let offers_last_24h = recent.len();
        let ceil_secs = |d: Duration| d.as_secs() + u64::from(d.subsec_nanos() > 0);
        let paused_for_seconds = paused_until
            .and_then(|until| until.checked_duration_since(now))
            .map_or(0, ceil_secs);
        let next_offer_in_seconds = match (recent.first(), recent.last()) {
            (Some(oldest), Some(last)) => {
                let elapsed_since_last = now.saturating_duration_since(**last);
                let interval_wait = interval
                    .checked_sub(elapsed_since_last)
                    .map_or(0, ceil_secs);
                let cap_wait = if offers_last_24h >= cap as usize {
                    let elapsed_since_oldest = now.saturating_duration_since(**oldest);
                    OBSERVATION_WINDOW
                        .checked_sub(elapsed_since_oldest)
                        .map_or(0, ceil_secs)
                } else {
                    0
                };
                interval_wait.max(cap_wait)
            }
            _ => 0,
        };
        Some(ObservationStatus {
            min_interval_seconds: interval.as_secs(),
            daily_cap: cap,
            level,
            paused_for_seconds,
            offers_last_24h,
            next_offer_in_seconds,
        })
    }

    /// AutoObservationRoutingStrategy (#2102). Normal providers keep the
    /// order the pool strategy gave them. Observed providers rotate among
    /// themselves, and at most one is offered per resolution, only while its
    /// budget allows (minimum interval since its last offer, at most
    /// `daily_cap` offers in 24 hours). It goes first so a failure falls back
    /// to the normal providers within the same request; outside the budget
    /// it is skipped without waiting.
    fn apply_observation(&self, candidates: Vec<String>, now: Instant) -> Vec<String> {
        let (mut observed, normal): (Vec<String>, Vec<String>) = candidates
            .into_iter()
            .partition(|name| self.observation_for(name).is_some());
        if observed.is_empty() {
            return normal;
        }
        let shift = self.observed_rotation.fetch_add(1, Ordering::Relaxed) % observed.len();
        observed.rotate_left(shift);
        let mut offers = self
            .observed_offers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for name in observed {
            let Some(observation) = self.observation_for(&name) else {
                continue;
            };
            let (interval, cap, paused_until) = self.adapted_budget(&name, observation);
            if paused_until.is_some_and(|until| now < until) {
                continue;
            }
            let history = offers.entry(name.to_ascii_lowercase()).or_default();
            while history
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) >= OBSERVATION_WINDOW)
            {
                history.pop_front();
            }
            let rested = history
                .back()
                .is_none_or(|last| now.saturating_duration_since(*last) >= interval);
            if rested && history.len() < cap as usize {
                history.push_back(now);
                let mut ordered = Vec::with_capacity(normal.len() + 1);
                ordered.push(name);
                ordered.extend(normal);
                return ordered;
            }
        }
        normal
    }

    /// Resolve an explicit model to providers that advertise that exact model.
    /// A provider can be pinned with "provider/model". Unknown model names
    /// return an empty list instead of silently routing to an unrelated model.
    #[allow(dead_code)]
    pub fn resolve(
        &self,
        model: &str,
        conversation_id: Option<&str>,
        memory: &UnifiedMemory,
    ) -> anyhow::Result<Vec<String>> {
        self.resolve_for_owner("local", model, conversation_id, memory)
    }

    pub fn resolve_for_owner(
        &self,
        owner_key_id: &str,
        model: &str,
        conversation_id: Option<&str>,
        memory: &UnifiedMemory,
    ) -> anyhow::Result<Vec<String>> {
        self.resolve_for_owner_with_modalities(
            owner_key_id,
            model,
            conversation_id,
            memory,
            &[Modality::Text],
            &[Modality::Text],
        )
    }

    /// Resolve only adapters that preserve every required input and output
    /// modality. Capability filtering happens before round-robin and affinity,
    /// so an incompatible sticky provider can never be promoted.
    pub fn resolve_for_owner_with_modalities(
        &self,
        owner_key_id: &str,
        model: &str,
        conversation_id: Option<&str>,
        memory: &UnifiedMemory,
        required_input: &[Modality],
        required_output: &[Modality],
    ) -> anyhow::Result<Vec<String>> {
        let candidates = self.resolve_without_affinity(model, required_input, required_output);
        self.with_affinity(owner_key_id, candidates, conversation_id, memory)
    }

    fn with_affinity(
        &self,
        owner_key_id: &str,
        mut candidates: Vec<String>,
        conversation_id: Option<&str>,
        memory: &UnifiedMemory,
    ) -> anyhow::Result<Vec<String>> {
        if let Some(conversation_id) = conversation_id {
            if let Some(previous_provider) =
                memory.get_provider_for_owner(owner_key_id, conversation_id)?
            {
                if let Some(position) = candidates
                    .iter()
                    .position(|candidate| candidate == &previous_provider)
                {
                    let first = candidates.remove(position);
                    // An observed provider "auto" just offered keeps first
                    // place; affinity goes right behind it (#2134).
                    let slot = usize::from(
                        candidates
                            .first()
                            .is_some_and(|head| self.observation_for(head).is_some()),
                    );
                    candidates.insert(slot, first);
                }
            }
        }
        Ok(candidates)
    }

    /// Resolve providers using the async conversation-store contract so
    /// affinity metadata reads never block a Tokio request worker.
    pub async fn resolve_for_owner_async<T>(
        &self,
        owner_key_id: &str,
        model: &str,
        conversation_id: Option<&str>,
        memory: std::sync::Arc<T>,
    ) -> anyhow::Result<Vec<String>>
    where
        T: ConversationStore + ?Sized + 'static,
    {
        self.resolve_for_owner_with_modalities_async(
            owner_key_id,
            model,
            conversation_id,
            memory,
            &[Modality::Text],
            &[Modality::Text],
        )
        .await
    }

    /// Async counterpart to the modality-aware resolver; it preserves the
    /// non-blocking conversation-affinity read contract.
    pub async fn resolve_for_owner_with_modalities_async<T>(
        &self,
        owner_key_id: &str,
        model: &str,
        conversation_id: Option<&str>,
        memory: std::sync::Arc<T>,
        required_input: &[Modality],
        required_output: &[Modality],
    ) -> anyhow::Result<Vec<String>>
    where
        T: ConversationStore + ?Sized + 'static,
    {
        let candidates = self.resolve_without_affinity(model, required_input, required_output);
        self.with_affinity_async(owner_key_id, candidates, conversation_id, memory)
            .await
    }

    fn resolve_without_affinity(
        &self,
        model: &str,
        required_input: &[Modality],
        required_output: &[Modality],
    ) -> Vec<String> {
        let model_lc = model.trim().to_lowercase();
        let mut candidates: Vec<String> = if model_lc == "auto" {
            self.enabled_in_priority_order()
        } else {
            let (pinned_provider, requested_model) = match model_lc.split_once('/') {
                Some((provider, requested)) if !provider.is_empty() && !requested.is_empty() => {
                    (Some(provider), requested)
                }
                _ => (None, model_lc.as_str()),
            };
            self.cfg
                .providers
                .iter()
                .filter(|provider| provider.enabled)
                .filter(|provider| {
                    pinned_provider
                        .map(|name| provider.name.eq_ignore_ascii_case(name))
                        .unwrap_or(true)
                })
                .filter(|provider| {
                    provider
                        .models
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(requested_model))
                })
                .map(|provider| provider.name.clone())
                .collect()
        };
        // Unknown adapters fail closed. All required modalities must be
        // explicitly advertised in the adapter contract; model names are
        // never used as a capability heuristic.
        filter_compatible_candidates(&mut candidates, required_input, required_output, |name| {
            crate::providers::ADAPTERS
                .iter()
                .find(|spec| spec.id.eq_ignore_ascii_case(name))
                .map(|spec| (spec.input_modalities, spec.output_modalities))
        });
        // Round-robin rotates the starting provider across resolutions so
        // sustained load spreads over the pool instead of hammering the rank
        // head on every request. Affinity still moves a pinned conversation
        // to the front afterwards; admission still skips unroutable entries.
        if self.cfg.server.pool_strategy == "round_robin" && candidates.len() > 1 {
            let shares: Vec<u32> = candidates
                .iter()
                .map(|name| self.routing_share(name))
                .collect();
            let turn = self.rotation.fetch_add(1, Ordering::Relaxed);
            candidates.rotate_left(weighted_leader(&shares, turn));
        }
        // Observed providers reach "auto" only through their own budget;
        // pinned and model-name requests still reach them for diagnosis.
        if model_lc == "auto" {
            candidates = self.apply_observation(candidates, Instant::now());
        }
        candidates
    }

    async fn with_affinity_async<T>(
        &self,
        owner_key_id: &str,
        mut candidates: Vec<String>,
        conversation_id: Option<&str>,
        memory: std::sync::Arc<T>,
    ) -> anyhow::Result<Vec<String>>
    where
        T: ConversationStore + ?Sized + 'static,
    {
        if let Some(conversation_id) = conversation_id {
            if let Some(previous_provider) = memory
                .get_provider_for_owner_async(owner_key_id.to_owned(), conversation_id.to_owned())
                .await?
            {
                if let Some(position) = candidates
                    .iter()
                    .position(|candidate| candidate == &previous_provider)
                {
                    let first = candidates.remove(position);
                    // An observed provider "auto" just offered keeps first
                    // place; affinity goes right behind it (#2134).
                    let slot = usize::from(
                        candidates
                            .first()
                            .is_some_and(|head| self.observation_for(head).is_some()),
                    );
                    candidates.insert(slot, first);
                }
            }
        }
        Ok(candidates)
    }

    /// Configured `routing_share` of a provider; 1 when unknown.
    fn routing_share(&self, name: &str) -> u32 {
        self.cfg
            .providers
            .iter()
            .find(|provider| provider.name.eq_ignore_ascii_case(name))
            .map_or(1, |provider| provider.routing_share.max(1))
    }

    fn enabled_in_priority_order(&self) -> Vec<String> {
        self.cfg
            .providers
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.name.clone())
            .collect()
    }
}

/// Index of the provider that leads on rotation `turn`, by smooth weighted
/// round robin over `shares`: in every cycle of `sum(shares)` turns each
/// provider leads `share` times, interleaved rather than in runs. Stateless
/// apart from the shared turn counter, so concurrent resolutions stay
/// consistent; equal shares reduce to plain rotation.
fn weighted_leader(shares: &[u32], turn: usize) -> usize {
    let total: i64 = shares.iter().map(|&share| i64::from(share.max(1))).sum();
    if shares.len() < 2 || total <= 0 {
        return 0;
    }
    let step = turn % usize::try_from(total).unwrap_or(1);
    let mut current = vec![0_i64; shares.len()];
    let mut leader = 0;
    for _ in 0..=step {
        for (slot, &share) in current.iter_mut().zip(shares) {
            *slot += i64::from(share.max(1));
        }
        leader = current
            .iter()
            .enumerate()
            .max_by(|(ia, a), (ib, b)| a.cmp(b).then(ib.cmp(ia)))
            .map_or(0, |(index, _)| index);
        current[leader] -= total;
    }
    leader
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        AppConfig, AuthConfig, MemoryConfig, ObscuraConfig, ProviderConfig, ServerConfig,
    };

    fn router() -> ProviderRouter {
        router_with_strategy("priority")
    }

    fn router_with_strategy(strategy: &str) -> ProviderRouter {
        let server = ServerConfig {
            pool_strategy: strategy.to_owned(),
            ..ServerConfig::default()
        };
        let cfg = AppConfig {
            server,
            memory: MemoryConfig::default(),
            obscura: ObscuraConfig::default(),
            auth: AuthConfig::default(),
            audit: Default::default(),
            providers: vec![
                ProviderConfig {
                    transport: crate::config::ProviderTransport::Browser,
                    oauth_model: None,
                    name: "claude".into(),
                    enabled: true,
                    priority: 1,
                    timeout_seconds: 30,
                    queue_timeout_seconds: 30,
                    session_pool_size: 1,
                    min_request_interval_ms: 5_000,
                    daily_request_cap: 100,
                    cap_probe_ceiling: None,
                    routing_share: 1,
                    failover_after_unconfirmed: false,
                    observation: Default::default(),
                    max_prompt_chars: None,
                    models: vec!["sonnet".into()],
                    completion_idle_ms: 15_000,
                    selectors: crate::config::ProviderSelectorOverrides::default(),
                },
                ProviderConfig {
                    transport: crate::config::ProviderTransport::Browser,
                    oauth_model: None,
                    name: "chatgpt".into(),
                    enabled: true,
                    priority: 2,
                    timeout_seconds: 30,
                    queue_timeout_seconds: 30,
                    session_pool_size: 1,
                    min_request_interval_ms: 5_000,
                    daily_request_cap: 100,
                    cap_probe_ceiling: None,
                    routing_share: 1,
                    failover_after_unconfirmed: false,
                    observation: Default::default(),
                    max_prompt_chars: None,
                    models: vec!["gpt-4o".into()],
                    completion_idle_ms: 15_000,
                    selectors: crate::config::ProviderSelectorOverrides::default(),
                },
            ],
        };
        ProviderRouter::new(Arc::new(cfg))
    }

    #[test]
    fn adapter_contracts_fail_closed_for_unsupported_and_unknown_modalities() {
        use crate::providers::ADAPTERS;
        for adapter in ADAPTERS {
            assert_eq!(
                adapter.input_modalities,
                &[Modality::Text],
                "{}",
                adapter.id
            );
            assert_eq!(
                adapter.output_modalities,
                &[Modality::Text],
                "{}",
                adapter.id
            );
        }
        let mut candidates = vec!["chatgpt".to_owned(), "not-registered".to_owned()];
        filter_compatible_candidates(
            &mut candidates,
            &[Modality::Image],
            &[Modality::Text],
            |name| {
                ADAPTERS
                    .iter()
                    .find(|adapter| adapter.id.eq_ignore_ascii_case(name))
                    .map(|adapter| (adapter.input_modalities, adapter.output_modalities))
            },
        );
        assert!(candidates.is_empty());
    }

    #[test]
    fn modality_filter_requires_all_inputs_and_outputs() {
        const TEXT: &[Modality] = &[Modality::Text];
        const TEXT_IMAGE: &[Modality] = &[Modality::Text, Modality::Image];
        const TEXT_IMAGE_OUTPUT: &[Modality] = &[Modality::Text, Modality::Image];
        let mut candidates = vec![
            "text-only".to_owned(),
            "image-capable".to_owned(),
            "missing-contract".to_owned(),
        ];
        filter_compatible_candidates(
            &mut candidates,
            &[Modality::Text, Modality::Image],
            &[Modality::Text, Modality::Image],
            |name| match name {
                "text-only" => Some((TEXT, TEXT)),
                "image-capable" => Some((TEXT_IMAGE, TEXT_IMAGE_OUTPUT)),
                _ => None,
            },
        );
        assert_eq!(candidates, vec!["image-capable"]);
    }

    #[test]
    fn incompatible_candidates_are_removed_before_affinity_and_rotation() {
        const TEXT: &[Modality] = &[Modality::Text];
        const IMAGE_TEXT: &[Modality] = &[Modality::Image, Modality::Text];
        let mut candidates = vec![
            "text-a".to_owned(),
            "image-b".to_owned(),
            "text-c".to_owned(),
        ];
        filter_compatible_candidates(
            &mut candidates,
            &[Modality::Image],
            &[Modality::Text],
            |name| match name {
                "text-a" | "text-c" => Some((TEXT, TEXT)),
                "image-b" => Some((IMAGE_TEXT, TEXT)),
                _ => None,
            },
        );
        assert_eq!(candidates, vec!["image-b"]);
        candidates.rotate_left(1);
        assert_eq!(candidates, vec!["image-b"]);
    }

    #[test]
    fn image_requirement_excludes_text_only_pinned_provider() {
        let r = router();
        let memory = UnifiedMemory::new(1000);
        assert!(r
            .resolve_for_owner_with_modalities(
                "local",
                "chatgpt/gpt-4o",
                None,
                &memory,
                &[Modality::Image],
                &[Modality::Text],
            )
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn incompatible_stored_affinity_is_not_promoted() {
        use crate::memory::ChatMessage;

        let router = router();
        let memory = Arc::new(UnifiedMemory::new(1000));
        memory
            .clone()
            .persist_turn(
                "owner-a".into(),
                "conversation-image-history".into(),
                vec![ChatMessage {
                    role: "user".into(),
                    content: "prior image request".into(),
                }],
                ChatMessage {
                    role: "assistant".into(),
                    content: "text response".into(),
                },
                "chatgpt".into(),
                None,
            )
            .await
            .unwrap();

        let candidates = router
            .resolve_for_owner_with_modalities_async(
                "owner-a",
                "auto",
                Some("conversation-image-history"),
                memory,
                &[Modality::Image],
                &[Modality::Text],
            )
            .await
            .unwrap();

        assert!(
            candidates.is_empty(),
            "stored text-only affinity must not reintroduce an incompatible provider"
        );
    }

    #[tokio::test]
    async fn async_modality_resolution_fails_closed_for_text_only_adapters() {
        let router = router();
        let memory = Arc::new(UnifiedMemory::new(1000));

        let candidates = router
            .resolve_for_owner_with_modalities_async(
                "owner-a",
                "auto",
                None,
                memory,
                &[Modality::Text, Modality::Image],
                &[Modality::Text],
            )
            .await
            .unwrap();

        assert!(candidates.is_empty());
    }

    #[test]
    fn unknown_model_does_not_fall_back_to_unrelated_provider() {
        let r = router();
        let memory = UnifiedMemory::new(1000);
        assert!(r
            .resolve("made-up-model", None, &memory)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn provider_can_be_pinned() {
        let r = router();
        let memory = UnifiedMemory::new(1000);
        assert_eq!(
            r.resolve("chatgpt/gpt-4o", None, &memory).unwrap(),
            vec!["chatgpt"]
        );
        assert!(r
            .resolve("claude/gpt-4o", None, &memory)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn async_resolution_uses_conversation_affinity_without_blocking_api() {
        use crate::memory::ChatMessage;
        let router = router();
        let memory = Arc::new(UnifiedMemory::new(1000));
        memory
            .clone()
            .persist_turn(
                "owner-a".into(),
                "conversation-123".into(),
                vec![ChatMessage {
                    role: "user".into(),
                    content: "hello".into(),
                }],
                ChatMessage {
                    role: "assistant".into(),
                    content: "world".into(),
                },
                "chatgpt".into(),
                None,
            )
            .await
            .unwrap();

        let candidates = router
            .resolve_for_owner_async("owner-a", "auto", Some("conversation-123"), memory)
            .await
            .unwrap();
        assert_eq!(candidates, vec!["chatgpt", "claude"]);
    }

    #[tokio::test]
    async fn async_resolution_keeps_owner_affinity_isolated() {
        let router = router();
        let memory = Arc::new(UnifiedMemory::new(1000));
        memory
            .clone()
            .persist_turn(
                "owner-a".into(),
                "conversation-123".into(),
                vec![crate::memory::ChatMessage {
                    role: "user".into(),
                    content: "hello".into(),
                }],
                crate::memory::ChatMessage {
                    role: "assistant".into(),
                    content: "world".into(),
                },
                "chatgpt".into(),
                None,
            )
            .await
            .unwrap();

        let owner_b_candidates = router
            .resolve_for_owner_async("owner-b", "auto", Some("conversation-123"), memory)
            .await
            .unwrap();
        assert_eq!(owner_b_candidates, vec!["claude", "chatgpt"]);
    }

    #[test]
    fn auto_uses_enabled_priority_order() {
        let r = router();
        let memory = UnifiedMemory::new(1000);
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["claude", "chatgpt"]
        );
        // The default strategy never rotates: repeated resolutions keep the
        // rank head first.
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["claude", "chatgpt"]
        );
    }

    fn observed_router(observed: &[(usize, u64, u32)]) -> ProviderRouter {
        let mut cfg = (*router().cfg).clone();
        for &(index, min_interval_seconds, daily_cap) in observed {
            // Keep the provider-level floor out of tests for observation budgets.
            cfg.providers[index].min_request_interval_ms = 0;
            cfg.providers[index].observation = crate::config::ProviderObservation {
                enabled: true,
                min_interval_seconds,
                daily_cap,
            };
        }
        ProviderRouter::new(Arc::new(cfg))
    }

    fn both() -> Vec<String> {
        vec!["claude".to_owned(), "chatgpt".to_owned()]
    }

    #[test]
    fn observed_provider_is_offered_once_per_interval_ahead_of_normal_ones() {
        let r = observed_router(&[(0, 900, 12)]);
        let t0 = Instant::now();
        assert_eq!(r.apply_observation(both(), t0), vec!["claude", "chatgpt"]);
        assert_eq!(
            r.apply_observation(both(), t0 + Duration::from_secs(60)),
            vec!["chatgpt"]
        );
        assert_eq!(
            r.apply_observation(both(), t0 + Duration::from_secs(901)),
            vec!["claude", "chatgpt"]
        );
    }

    #[test]
    fn observed_daily_cap_bounds_offers_in_a_rolling_day() {
        let r = observed_router(&[(0, 1, 2)]);
        let t0 = Instant::now();
        let offered = |at: Instant| {
            r.apply_observation(both(), at)
                .contains(&"claude".to_owned())
        };
        assert!(offered(t0));
        assert!(offered(t0 + Duration::from_secs(2)));
        assert!(!offered(t0 + Duration::from_secs(4)));
        assert!(offered(t0 + OBSERVATION_WINDOW + Duration::from_secs(5)));
    }

    #[test]
    fn observation_status_is_none_for_a_normal_provider() {
        let r = observed_router(&[(0, 900, 12)]);
        assert_eq!(r.observation_status("chatgpt", Instant::now()), None);
    }

    #[test]
    fn observation_status_reports_offers_and_next_offer() {
        let r = observed_router(&[(0, 900, 2)]);
        let t0 = Instant::now();
        assert_eq!(
            r.observation_status("claude", t0),
            Some(ObservationStatus {
                min_interval_seconds: 900,
                daily_cap: 2,
                level: 0,
                paused_for_seconds: 0,
                offers_last_24h: 0,
                next_offer_in_seconds: 0,
            })
        );

        r.apply_observation(both(), t0);
        let s1 = r
            .observation_status("claude", t0 + Duration::from_secs(100))
            .unwrap();
        assert_eq!(s1.offers_last_24h, 1);
        assert_eq!(s1.next_offer_in_seconds, 800);

        r.apply_observation(both(), t0 + Duration::from_secs(900));
        let s2 = r
            .observation_status("claude", t0 + Duration::from_secs(1000))
            .unwrap();
        assert_eq!(s2.offers_last_24h, 2);
        assert_eq!(s2.next_offer_in_seconds, 24 * 3600 - 1000);
    }

    #[test]
    fn a_refunded_offer_can_be_offered_again_at_once() {
        let r = observed_router(&[(0, 900, 12)]);
        let t0 = Instant::now();
        assert_eq!(
            r.apply_observation(both(), t0).first().map(String::as_str),
            Some("claude")
        );
        assert_eq!(
            r.apply_observation(both(), t0 + Duration::from_secs(1)),
            vec!["chatgpt"]
        );
        r.refund_observation("claude");
        assert_eq!(
            r.apply_observation(both(), t0 + Duration::from_secs(2))
                .first()
                .map(String::as_str),
            Some("claude")
        );
        assert!(r.is_observed("claude"));
        assert!(!r.is_observed("chatgpt"));
    }

    #[test]
    fn successes_raise_the_observation_level() {
        let r = observed_router(&[(0, 900, 12)]);
        let t0 = Instant::now();
        for _ in 0..3 {
            r.record_observation_outcome("claude", true, t0);
        }
        let status = r.observation_status("claude", t0).unwrap();
        assert_eq!(status.min_interval_seconds, 450);
        assert_eq!(status.daily_cap, 24);
        assert_eq!(status.level, 1);
    }

    #[test]
    fn failures_lower_the_level_and_pause() {
        let r = observed_router(&[(0, 900, 12)]);
        let t0 = Instant::now();
        for _ in 0..3 {
            r.record_observation_outcome("claude", true, t0);
        }
        r.record_observation_outcome("claude", false, t0);
        let after_one_fail = r.observation_status("claude", t0).unwrap();
        assert_eq!(after_one_fail.level, 0);
        assert_eq!(after_one_fail.min_interval_seconds, 900);

        for _ in 0..2 {
            r.record_observation_outcome("claude", false, t0);
        }
        let paused = r.observation_status("claude", t0).unwrap();
        assert!(paused.paused_for_seconds > 0);
        assert!(!r
            .apply_observation(both(), t0 + Duration::from_secs(1))
            .contains(&"claude".to_string()));
        assert!(r
            .apply_observation(both(), t0 + Duration::from_secs(6 * 3600 + 1))
            .contains(&"claude".to_string()));
    }

    #[test]
    fn seeded_failures_keep_a_pause_across_a_restart() {
        let r = observed_router(&[(0, 900, 12)]);
        let t0 = Instant::now();
        let now_ms = 10 * 3600 * 1000;
        let hour = 3600 * 1000;
        // Three failures, the last one 2 h ago: paused for about 4 h more.
        let past = [
            ("claude", false, now_ms - 3 * hour),
            ("chatgpt", false, now_ms - 3 * hour),
            ("claude", false, now_ms - 3 * hour + 1),
            ("claude", false, now_ms - 2 * hour),
        ];
        assert_eq!(r.seed_observation_outcomes(past, now_ms, t0), 3);
        let status = r.observation_status("claude", t0).unwrap();
        assert!((4 * 3600 - 1..=4 * 3600).contains(&status.paused_for_seconds));
        assert!(!r
            .apply_observation(both(), t0 + Duration::from_secs(1))
            .contains(&"claude".to_string()));
        assert!(r
            .apply_observation(both(), t0 + Duration::from_secs(4 * 3600 + 1))
            .contains(&"claude".to_string()));
        assert_eq!(r.observation_status("chatgpt", t0), None);
    }

    #[test]
    fn seeded_success_or_expired_pause_leaves_the_provider_offered() {
        let r = observed_router(&[(0, 900, 12)]);
        let t0 = Instant::now();
        let now_ms = 20 * 3600 * 1000;
        let hour = 3600 * 1000;
        let expired = [
            ("claude", false, now_ms - 9 * hour),
            ("claude", false, now_ms - 8 * hour),
            ("claude", false, now_ms - 7 * hour),
        ];
        r.seed_observation_outcomes(expired, now_ms, t0);
        assert_eq!(
            r.observation_status("claude", t0)
                .unwrap()
                .paused_for_seconds,
            0
        );

        let r = observed_router(&[(0, 900, 12)]);
        let recovered = [
            ("claude", false, now_ms - 3 * hour),
            ("claude", false, now_ms - 3 * hour + 1),
            ("claude", false, now_ms - 3 * hour + 2),
            ("claude", true, now_ms - hour),
        ];
        r.seed_observation_outcomes(recovered, now_ms, t0);
        assert_eq!(
            r.observation_status("claude", t0)
                .unwrap()
                .paused_for_seconds,
            0
        );
        assert!(r
            .apply_observation(both(), t0)
            .contains(&"claude".to_string()));
    }

    #[test]
    fn normal_providers_do_not_adapt() {
        let r = observed_router(&[(0, 900, 12)]);
        let t0 = Instant::now();
        for _ in 0..3 {
            r.record_observation_outcome("chatgpt", true, t0);
        }
        assert_eq!(r.observation_status("chatgpt", t0), None);
    }

    #[test]
    fn last_resort_offers_an_observed_provider_outside_its_interval() {
        let r = observed_router(&[(0, 900, 2)]);
        let t0 = Instant::now();
        r.apply_observation(vec!["claude".into(), "chatgpt".into()], t0);
        assert_eq!(
            r.last_resort_observed(&["chatgpt".to_owned()], t0 + Duration::from_secs(1)),
            Some("claude".to_owned())
        );
        r.record_observation_offer("claude", t0 + Duration::from_secs(1));
        assert_eq!(
            r.last_resort_observed(&["chatgpt".to_owned()], t0 + Duration::from_secs(2)),
            None
        );
    }

    #[test]
    fn last_resort_skips_listed_and_paused_providers() {
        let r = observed_router(&[(0, 900, 12)]);
        let t0 = Instant::now();
        assert_eq!(r.last_resort_observed(&["claude".to_owned()], t0), None);
        for _ in 0..3 {
            r.record_observation_outcome("claude", false, t0);
        }
        assert_eq!(r.last_resort_observed(&[], t0), None);
    }

    #[test]
    fn observed_providers_rotate_among_themselves() {
        let r = observed_router(&[(0, 900, 12), (1, 900, 12)]);
        let t0 = Instant::now();
        let first = r.apply_observation(both(), t0);
        let second = r.apply_observation(both(), t0);
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_ne!(first, second);
        assert!(r.apply_observation(both(), t0).is_empty());
    }

    #[test]
    fn auto_routes_observed_providers_but_pinned_requests_ignore_the_budget() {
        let r = observed_router(&[(0, 900, 12)]);
        let memory = UnifiedMemory::new(1000);
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["claude", "chatgpt"]
        );
        assert_eq!(r.resolve("auto", None, &memory).unwrap(), vec!["chatgpt"]);
        assert_eq!(
            r.resolve("claude/sonnet", None, &memory).unwrap(),
            vec!["claude"]
        );
        assert_eq!(
            r.resolve("claude/sonnet", None, &memory).unwrap(),
            vec!["claude"]
        );
    }

    #[test]
    fn round_robin_rotates_the_starting_provider() {
        let r = router_with_strategy("round_robin");
        let memory = UnifiedMemory::new(1000);
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["claude", "chatgpt"]
        );
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["chatgpt", "claude"]
        );
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["claude", "chatgpt"]
        );
    }

    #[test]
    fn weighted_leader_gives_each_provider_its_share_interleaved() {
        let shares = [3, 1, 3, 1];
        let picks: Vec<usize> = (0..8).map(|turn| weighted_leader(&shares, turn)).collect();
        for (index, &share) in shares.iter().enumerate() {
            let count = picks.iter().filter(|&&pick| pick == index).count();
            assert_eq!(count, share as usize, "{picks:?}");
        }
        assert!(
            picks.windows(2).all(|pair| pair[0] != pair[1]),
            "no provider leads twice in a row here: {picks:?}"
        );
        // The cycle repeats.
        assert_eq!(weighted_leader(&shares, 8), picks[0]);
        // Equal shares are plain rotation.
        let plain: Vec<usize> = (0..3)
            .map(|turn| weighted_leader(&[1, 1, 1], turn))
            .collect();
        assert_eq!(plain, vec![0, 1, 2]);
    }

    #[test]
    fn round_robin_follows_the_configured_routing_share() {
        let base = router_with_strategy("round_robin");
        let mut cfg = (*base.cfg).clone();
        cfg.providers[1].routing_share = 3;
        let r = ProviderRouter::new(Arc::new(cfg));
        let memory = UnifiedMemory::new(1000);
        let leaders: Vec<String> = (0..8)
            .map(|_| r.resolve("auto", None, &memory).unwrap()[0].clone())
            .collect();
        assert_eq!(leaders.iter().filter(|name| *name == "chatgpt").count(), 6);
        assert_eq!(leaders.iter().filter(|name| *name == "claude").count(), 2);
        // Every resolution still lists the whole pool for failover.
        assert_eq!(r.resolve("auto", None, &memory).unwrap().len(), 2);
    }

    #[test]
    fn round_robin_leaves_pinned_singletons_alone() {
        let r = router_with_strategy("round_robin");
        let memory = UnifiedMemory::new(1000);
        // One candidate cannot rotate; pinned requests are unaffected.
        assert_eq!(
            r.resolve("chatgpt/gpt-4o", None, &memory).unwrap(),
            vec!["chatgpt"]
        );
        assert_eq!(
            r.resolve("chatgpt/gpt-4o", None, &memory).unwrap(),
            vec!["chatgpt"]
        );
    }
}
