//! Translation variants per provider and their online selection (#2164, P2).
//!
//! The gateway's own wording around a request (the harness contract) is a
//! policy the gateway can learn: each provider has a champion variant and
//! may have challengers. A challenger is only ever tried inside an OpenCode
//! episode (a request carrying `x-chat-gateway-episode-id`): the episode
//! gets one variant per provider, drawn by Thompson sampling over each
//! variant's success posterior, so the episode's delayed rewards belong to
//! one variant. Requests outside an episode always get the champion.
//!
//! Every variant must tell the provider the truth about the setup. Variants
//! differ in layout and wording only; none may disguise a request or be
//! chosen to get past a refusal (#1873).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum HarnessVariant {
    /// Version 2: says in plain words who wrote the message and why (#2034).
    Explained,
    /// Version 1: the earlier list of rules about authority and tools.
    Rules,
}

impl HarnessVariant {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Explained => "harness-v2-explained",
            Self::Rules => "harness-v1-rules",
        }
    }

    pub(crate) fn from_id(id: &str) -> Option<Self> {
        [Self::Explained, Self::Rules]
            .into_iter()
            .find(|variant| variant.id() == id)
    }

    pub(crate) fn version(self) -> u32 {
        match self {
            Self::Explained => 2,
            Self::Rules => 1,
        }
    }
}

/// The champion first, then challengers. Meta AI's tool replies are the
/// gateway's weakest context, and the two harness versions have never been
/// compared on the same traffic (#2164 baseline).
pub(crate) fn candidates(provider: &str) -> &'static [HarnessVariant] {
    if provider.eq_ignore_ascii_case("metaai") {
        &[HarnessVariant::Explained, HarnessVariant::Rules]
    } else {
        &[HarnessVariant::Explained]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Assignment {
    pub variant: HarnessVariant,
    /// Probability this variant was drawn, for off-policy evaluation.
    pub propensity: f64,
}

impl Assignment {
    pub(crate) const CHAMPION: Self = Self {
        variant: HarnessVariant::Explained,
        propensity: 1.0,
    };
}

/// An episode keeps its variants this long after its last request.
const EPISODE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// A dispatched attempt with no outcome is forgotten after this.
const PENDING_TTL: Duration = Duration::from_secs(60 * 60);
const MAX_ENTRIES: usize = 4096;
/// Monte Carlo draws to estimate a Thompson choice's propensity.
const PROPENSITY_DRAWS: u32 = 256;
/// Audit span recording each credited outcome, read back at startup.
pub(crate) const OUTCOME_SPAN: &str = "translation_outcome";
/// Past outcomes older than this are not loaded at startup.
pub(crate) const WARM_START_WINDOW_MS: i64 = 30 * 86_400_000;
/// A past outcome counts half as much for every week of age, so a variant
/// can recover after a provider changes its behaviour.
const HALF_LIFE_MS: f64 = 7.0 * 86_400_000.0;

#[derive(Debug, Clone, Copy)]
struct Posterior {
    successes: f64,
    failures: f64,
}

impl Default for Posterior {
    fn default() -> Self {
        Self {
            successes: 1.0,
            failures: 1.0,
        }
    }
}

#[derive(Debug)]
struct Inner {
    posteriors: HashMap<(String, HarnessVariant), Posterior>,
    episodes: HashMap<(String, String), (Assignment, Instant)>,
    pending: HashMap<(String, String), (HarnessVariant, Instant)>,
    rng: u64,
}

#[derive(Debug)]
pub(crate) struct TranslationPolicy {
    inner: Mutex<Inner>,
}

impl Default for TranslationPolicy {
    fn default() -> Self {
        let seed = u64::from_le_bytes(uuid::Uuid::new_v4().as_bytes()[..8].try_into().unwrap());
        Self::with_seed(seed)
    }
}

fn key(provider: &str) -> String {
    provider.to_ascii_lowercase()
}

impl TranslationPolicy {
    pub(crate) fn with_seed(seed: u64) -> Self {
        Self {
            inner: Mutex::new(Inner {
                posteriors: HashMap::new(),
                episodes: HashMap::new(),
                pending: HashMap::new(),
                rng: seed | 1,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The variant for this provider in this episode; the champion outside
    /// an episode or when the provider has no challenger.
    pub(crate) fn assign(&self, episode: Option<&str>, provider: &str, now: Instant) -> Assignment {
        let variants = candidates(provider);
        let Some(episode) = episode.filter(|_| variants.len() > 1) else {
            return Assignment::CHAMPION;
        };
        let mut inner = self.lock();
        let slot = (episode.to_owned(), key(provider));
        if let Some((assignment, seen)) = inner.episodes.get_mut(&slot) {
            *seen = now;
            return *assignment;
        }
        let posteriors: Vec<Posterior> = variants
            .iter()
            .map(|v| {
                inner
                    .posteriors
                    .get(&(key(provider), *v))
                    .copied()
                    .unwrap_or_default()
            })
            .collect();
        let chosen = inner.thompson(&posteriors);
        let mut wins = 0u32;
        for _ in 0..PROPENSITY_DRAWS {
            wins += u32::from(inner.thompson(&posteriors) == chosen);
        }
        let assignment = Assignment {
            variant: variants[chosen],
            propensity: f64::from(wins.max(1)) / f64::from(PROPENSITY_DRAWS),
        };
        if inner.episodes.len() >= MAX_ENTRIES {
            inner
                .episodes
                .retain(|_, (_, seen)| now.saturating_duration_since(*seen) < EPISODE_TTL);
        }
        inner.episodes.insert(slot, (assignment, now));
        assignment
    }

    /// Remember which variant an attempt was sent, until its outcome.
    pub(crate) fn dispatched(
        &self,
        request_id: &str,
        provider: &str,
        variant: HarnessVariant,
        now: Instant,
    ) {
        if candidates(provider).len() < 2 {
            return;
        }
        let mut inner = self.lock();
        if inner.pending.len() >= MAX_ENTRIES {
            inner
                .pending
                .retain(|_, (_, at)| now.saturating_duration_since(*at) < PENDING_TTL);
        }
        inner
            .pending
            .insert((request_id.to_owned(), key(provider)), (variant, now));
    }

    /// Credit the attempt's variant: `Some(true)` usable answer,
    /// `Some(false)` a failure the prompt can cause, `None` neither.
    /// Returns what was credited, for the audit span that survives restarts.
    pub(crate) fn outcome(
        &self,
        request_id: &str,
        provider: &str,
        success: Option<bool>,
    ) -> Option<(HarnessVariant, bool)> {
        let mut inner = self.lock();
        let (variant, _) = inner
            .pending
            .remove(&(request_id.to_owned(), key(provider)))?;
        let success = success?;
        inner.credit(provider, variant, success, 1.0);
        Some((variant, success))
    }

    /// Warm start from past credited outcomes (provider, variant id,
    /// success, time), each weighted down by its age. Variants that are no
    /// longer candidates for the provider are skipped.
    pub(crate) fn seed<'a>(
        &self,
        past: impl IntoIterator<Item = (&'a str, &'a str, bool, i64)>,
        now_ms: i64,
    ) -> usize {
        let mut inner = self.lock();
        let mut loaded = 0;
        for (provider, id, success, at_ms) in past {
            let Some(variant) = HarnessVariant::from_id(id) else {
                continue;
            };
            if candidates(provider).len() < 2 || !candidates(provider).contains(&variant) {
                continue;
            }
            let age = (now_ms - at_ms).max(0) as f64;
            inner.credit(provider, variant, success, 0.5f64.powf(age / HALF_LIFE_MS));
            loaded += 1;
        }
        loaded
    }

    /// Posterior per variant for /health: (variant id, successes, failures).
    pub(crate) fn status(&self, provider: &str) -> Vec<(&'static str, f64, f64)> {
        let inner = self.lock();
        candidates(provider)
            .iter()
            .map(|v| {
                let p = inner
                    .posteriors
                    .get(&(key(provider), *v))
                    .copied()
                    .unwrap_or_default();
                (v.id(), p.successes - 1.0, p.failures - 1.0)
            })
            .collect()
    }
}

impl Inner {
    fn credit(&mut self, provider: &str, variant: HarnessVariant, success: bool, weight: f64) {
        let posterior = self.posteriors.entry((key(provider), variant)).or_default();
        if success {
            posterior.successes += weight;
        } else {
            posterior.failures += weight;
        }
    }

    fn uniform(&mut self) -> f64 {
        // xorshift64*: per-policy state, no process-global RNG.
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        let bits = self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11;
        (bits as f64 + 0.5) / (1u64 << 53) as f64
    }

    fn normal(&mut self) -> f64 {
        let (u1, u2) = (self.uniform(), self.uniform());
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }

    /// Marsaglia–Tsang gamma sampler for shape >= 1.
    fn gamma(&mut self, shape: f64) -> f64 {
        let d = shape.max(1.0) - 1.0 / 3.0;
        let c = 1.0 / (9.0 * d).sqrt();
        loop {
            let x = self.normal();
            let v = (1.0 + c * x).powi(3);
            if v <= 0.0 {
                continue;
            }
            let u = self.uniform();
            if u.ln() < 0.5 * x * x + d - d * v + d * v.ln() {
                return d * v;
            }
        }
    }

    fn beta(&mut self, a: f64, b: f64) -> f64 {
        let x = self.gamma(a);
        let y = self.gamma(b);
        x / (x + y)
    }

    fn thompson(&mut self, posteriors: &[Posterior]) -> usize {
        let mut best = (0, f64::MIN);
        for (index, p) in posteriors.iter().enumerate() {
            let draw = self.beta(p.successes, p.failures);
            if draw > best.1 {
                best = (index, draw);
            }
        }
        best.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_an_episode_or_without_challengers_the_champion_is_used() {
        let policy = TranslationPolicy::with_seed(7);
        let now = Instant::now();
        assert_eq!(policy.assign(None, "metaai", now), Assignment::CHAMPION);
        assert_eq!(
            policy.assign(Some("ep"), "chatgpt", now),
            Assignment::CHAMPION
        );
        assert_eq!(
            policy.assign(Some("ep"), "gemini", now),
            Assignment::CHAMPION
        );
    }

    #[test]
    fn an_episode_keeps_one_variant_per_provider() {
        let policy = TranslationPolicy::with_seed(11);
        let now = Instant::now();
        let first = policy.assign(Some("ep-1"), "metaai", now);
        for _ in 0..20 {
            assert_eq!(policy.assign(Some("ep-1"), "MetaAI", now), first);
        }
        assert!(first.propensity > 0.0 && first.propensity <= 1.0);
    }

    #[test]
    fn uninformed_draws_explore_both_variants() {
        let policy = TranslationPolicy::with_seed(3);
        let now = Instant::now();
        let rules = (0..400)
            .filter(|i| {
                policy
                    .assign(Some(&format!("ep-{i}")), "metaai", now)
                    .variant
                    == HarnessVariant::Rules
            })
            .count();
        assert!((120..280).contains(&rules), "{rules}");
    }

    #[test]
    fn outcomes_move_traffic_to_the_better_variant() {
        let policy = TranslationPolicy::with_seed(5);
        let now = Instant::now();
        for i in 0..40 {
            let id = format!("r{i}");
            policy.dispatched(&id, "metaai", HarnessVariant::Rules, now);
            policy.outcome(&id, "metaai", Some(false));
            let id = format!("s{i}");
            policy.dispatched(&id, "metaai", HarnessVariant::Explained, now);
            policy.outcome(&id, "metaai", Some(true));
        }
        let explained = (0..200)
            .filter(|i| {
                policy
                    .assign(Some(&format!("ep-{i}")), "metaai", now)
                    .variant
                    == HarnessVariant::Explained
            })
            .count();
        assert!(explained > 190, "{explained}");
        let a = policy.assign(Some("ep-0"), "metaai", now);
        assert!(a.propensity > 0.9);
        assert_eq!(
            policy.status("metaai"),
            vec![
                ("harness-v2-explained", 40.0, 0.0),
                ("harness-v1-rules", 0.0, 40.0)
            ]
        );
    }

    #[test]
    fn masked_and_unknown_outcomes_do_not_count() {
        let policy = TranslationPolicy::with_seed(9);
        let now = Instant::now();
        policy.dispatched("r1", "metaai", HarnessVariant::Rules, now);
        assert_eq!(policy.outcome("r1", "metaai", None), None);
        assert_eq!(policy.outcome("r1", "metaai", Some(true)), None); // already resolved
        assert_eq!(policy.outcome("r2", "metaai", Some(true)), None); // never dispatched
        policy.dispatched("r3", "chatgpt", HarnessVariant::Explained, now);
        assert_eq!(policy.outcome("r3", "chatgpt", Some(true)), None); // no challenger
        policy.dispatched("r4", "metaai", HarnessVariant::Rules, now);
        assert_eq!(
            policy.outcome("r4", "MetaAI", Some(false)),
            Some((HarnessVariant::Rules, false))
        );
        policy.dispatched("r1", "metaai", HarnessVariant::Rules, now);
        policy.outcome("r1", "metaai", Some(true));
        assert_eq!(
            policy.status("metaai"),
            vec![
                ("harness-v2-explained", 0.0, 0.0),
                ("harness-v1-rules", 1.0, 1.0)
            ]
        );
    }

    #[test]
    fn a_restart_reloads_past_outcomes_weighted_by_age() {
        let policy = TranslationPolicy::with_seed(17);
        let week = 7 * 86_400_000;
        let now = 100 * week;
        let past = [
            ("metaai", "harness-v1-rules", true, now),
            ("MetaAI", "harness-v1-rules", false, now - week),
            ("metaai", "harness-v2-explained", true, now - 2 * week),
            ("metaai", "harness-v0-retired", true, now),
            ("chatgpt", "harness-v2-explained", true, now),
            ("gemini", "harness-v1-rules", true, now),
        ];
        assert_eq!(policy.seed(past, now), 3);
        assert_eq!(
            policy.status("metaai"),
            vec![
                ("harness-v2-explained", 0.25, 0.0),
                ("harness-v1-rules", 1.0, 0.5)
            ]
        );
        assert_eq!(
            HarnessVariant::from_id("harness-v1-rules"),
            Some(HarnessVariant::Rules)
        );
    }

    #[test]
    fn beta_draws_have_the_right_mean() {
        let policy = TranslationPolicy::with_seed(13);
        let mut inner = policy.lock();
        let mean = (0..4000).map(|_| inner.beta(8.0, 2.0)).sum::<f64>() / 4000.0;
        assert!((mean - 0.8).abs() < 0.02, "{mean}");
    }
}
