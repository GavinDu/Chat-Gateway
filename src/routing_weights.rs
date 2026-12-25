//! Dynamic routing weights per provider (#2163), phase 1: shadow.
//!
//! Each provider gets a weight from its own recent record: stability
//! (attempt success), performance (latency of successful attempts relative
//! to the pool's fastest) and availability (supplied by the caller: routable
//! and cap headroom). Counts decay with a half-life, so the weight follows
//! the provider's current behaviour. Nothing here holds content: only
//! counts and durations. Phase 1 reports weights; routing does not use them.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How quickly old outcomes stop counting.
pub(crate) const HALF_LIFE: Duration = Duration::from_secs(30 * 60);
/// Every routable provider keeps at least this weight, so none starves.
pub(crate) const WEIGHT_FLOOR: f64 = 0.02;
/// Exponent on stability: a provider failing half its attempts gets a
/// quarter of the share of a perfect one.
const STABILITY_EXPONENT: i32 = 2;
/// Exponent on relative speed: twice as slow gives ~0.71 of the share.
const PERFORMANCE_EXPONENT: f64 = 0.5;
/// Weight of each new latency sample in the moving average.
const LATENCY_SMOOTHING: f64 = 0.2;
/// Balance (owner, 2026-12-25): no provider should take most of the
/// traffic while others starve. Up to this multiple of its fair share a
/// provider is not penalised; above it the weight shrinks in proportion.
const CONCENTRATION_TOLERANCE: f64 = 1.5;
/// Below this fraction of its fair share an available provider is
/// starving and gets a boost, growing to `STARVATION_MAX_BOOST` at zero.
const STARVATION_THRESHOLD: f64 = 0.5;
const STARVATION_MAX_BOOST: f64 = 1.5;
/// Balance only applies once the pool has this much (decayed) traffic;
/// before that every share is noise.
const BALANCE_MIN_TRAFFIC: f64 = 4.0;

/// Traffic balance multiplier for one provider: its share of the pool's
/// recent attempts against its fair share (1 / available providers).
pub(crate) fn balance(share: f64, fair: f64) -> f64 {
    if fair <= 0.0 || !share.is_finite() {
        return 1.0;
    }
    let ratio = share / fair;
    if ratio > CONCENTRATION_TOLERANCE {
        CONCENTRATION_TOLERANCE / ratio
    } else if ratio < STARVATION_THRESHOLD {
        1.0 + (STARVATION_MAX_BOOST - 1.0) * (1.0 - ratio / STARVATION_THRESHOLD)
    } else {
        1.0
    }
}

#[derive(Debug, Clone, Copy)]
struct ProviderStat {
    successes: f64,
    failures: f64,
    latency_ms: Option<f64>,
    updated: Instant,
}

impl ProviderStat {
    fn decay_to(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.updated);
        if elapsed.is_zero() {
            return;
        }
        let factor = 0.5_f64.powf(elapsed.as_secs_f64() / HALF_LIFE.as_secs_f64());
        self.successes *= factor;
        self.failures *= factor;
        self.updated = now;
    }
}

/// One provider's weight and the parts it was computed from (for /health
/// and, from phase 2, the audit record of each routing decision).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct WeightBreakdown {
    pub weight: f64,
    /// Posterior mean success rate, Beta(successes + 1, failures + 1).
    pub stability: f64,
    /// Relative speed in (0, 1]; 1 when no latency is known yet.
    pub performance: f64,
    /// Traffic balance: below 1 when the provider has taken more than its
    /// fair share recently, above 1 when it is starving (#2163).
    pub balance: f64,
    /// Share of the available pool's recent attempts.
    pub traffic_share: f64,
    /// Supplied by the caller: 0 when not routable, else cap headroom.
    pub availability: f64,
    /// Decayed number of outcomes behind the estimate.
    pub samples: f64,
    pub latency_ms: Option<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct RoutingStats {
    providers: HashMap<String, ProviderStat>,
}

impl RoutingStats {
    /// Record one attempt. `latency` is the attempt's time to its first
    /// answer content; only successful attempts update it.
    pub(crate) fn record(
        &mut self,
        provider: &str,
        success: bool,
        latency: Option<Duration>,
        now: Instant,
    ) {
        let stat = self
            .providers
            .entry(provider.to_ascii_lowercase())
            .or_insert(ProviderStat {
                successes: 0.0,
                failures: 0.0,
                latency_ms: None,
                updated: now,
            });
        stat.decay_to(now);
        if success {
            stat.successes += 1.0;
            if let Some(latency) = latency {
                let sample = latency.as_secs_f64() * 1000.0;
                stat.latency_ms = Some(match stat.latency_ms {
                    Some(average) => average + LATENCY_SMOOTHING * (sample - average),
                    None => sample,
                });
            }
        } else {
            stat.failures += 1.0;
        }
    }

    /// Weights for the given providers, each with its availability in
    /// [0, 1]. Performance is relative to the fastest provider in the set.
    pub(crate) fn weights(
        &self,
        providers: &[(String, f64)],
        now: Instant,
    ) -> Vec<(String, WeightBreakdown)> {
        let current: Vec<Option<ProviderStat>> = providers
            .iter()
            .map(|(name, _)| {
                self.providers.get(&name.to_ascii_lowercase()).map(|stat| {
                    let mut stat = *stat;
                    stat.decay_to(now);
                    stat
                })
            })
            .collect();
        let available = providers.iter().filter(|(_, a)| *a > 0.0).count();
        let traffic: f64 = providers
            .iter()
            .zip(&current)
            .filter(|((_, a), _)| *a > 0.0)
            .filter_map(|(_, stat)| stat.map(|s| s.successes + s.failures))
            .sum();
        let fair = if available > 0 {
            1.0 / available as f64
        } else {
            0.0
        };
        let fastest = current
            .iter()
            .flatten()
            .filter_map(|stat| stat.latency_ms)
            .fold(f64::INFINITY, f64::min);
        providers
            .iter()
            .zip(current)
            .map(|((name, availability), stat)| {
                let availability = availability.clamp(0.0, 1.0);
                let (successes, failures, latency) = stat
                    .map(|s| (s.successes, s.failures, s.latency_ms))
                    .unwrap_or((0.0, 0.0, None));
                let stability = (successes + 1.0) / (successes + failures + 2.0);
                let performance = match latency {
                    Some(latency) if latency > 0.0 && fastest.is_finite() => (fastest / latency)
                        .powf(PERFORMANCE_EXPONENT)
                        .clamp(0.0, 1.0),
                    _ => 1.0,
                };
                let traffic_share = if traffic > 0.0 && availability > 0.0 {
                    (successes + failures) / traffic
                } else {
                    0.0
                };
                let balance = if traffic >= BALANCE_MIN_TRAFFIC && availability > 0.0 {
                    balance(traffic_share, fair)
                } else {
                    1.0
                };
                let weight = if availability > 0.0 {
                    WEIGHT_FLOOR
                        + availability * stability.powi(STABILITY_EXPONENT) * performance * balance
                } else {
                    0.0
                };
                (
                    name.clone(),
                    WeightBreakdown {
                        weight,
                        stability,
                        performance,
                        balance,
                        traffic_share,
                        availability,
                        samples: successes + failures,
                        latency_ms: latency.map(|ms| ms.round() as u64),
                    },
                )
            })
            .collect()
    }
}

/// Availability from what the gateway already knows: an unroutable
/// provider gets 0; otherwise the share of today's cap still unused.
pub(crate) fn availability(routable: bool, requests_today: u32, effective_cap: Option<u32>) -> f64 {
    if !routable {
        return 0.0;
    }
    match effective_cap {
        Some(0) => 0.0,
        Some(cap) => (1.0 - f64::from(requests_today) / f64::from(cap)).clamp(0.0, 1.0),
        None => 1.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(names: &[&str]) -> Vec<(String, f64)> {
        names.iter().map(|name| (name.to_string(), 1.0)).collect()
    }

    fn weight_of(weights: &[(String, WeightBreakdown)], name: &str) -> WeightBreakdown {
        weights.iter().find(|(n, _)| n == name).unwrap().1.clone()
    }

    #[test]
    fn unknown_providers_start_equal() {
        let stats = RoutingStats::default();
        let w = stats.weights(&pool(&["a", "b"]), Instant::now());
        assert_eq!(weight_of(&w, "a"), weight_of(&w, "b"));
        assert_eq!(weight_of(&w, "a").stability, 0.5);
        assert_eq!(weight_of(&w, "a").performance, 1.0);
    }

    #[test]
    fn failures_lower_and_successes_raise_the_weight() {
        let mut stats = RoutingStats::default();
        let now = Instant::now();
        for _ in 0..8 {
            stats.record("good", true, Some(Duration::from_secs(2)), now);
            stats.record("bad", false, None, now);
        }
        let w = stats.weights(&pool(&["good", "bad"]), now);
        assert!(weight_of(&w, "good").weight > 5.0 * weight_of(&w, "bad").weight);
        assert!(weight_of(&w, "bad").weight >= WEIGHT_FLOOR);
    }

    #[test]
    fn slower_providers_get_less_by_relative_speed() {
        let mut stats = RoutingStats::default();
        let now = Instant::now();
        for _ in 0..5 {
            stats.record("fast", true, Some(Duration::from_secs(2)), now);
            stats.record("slow", true, Some(Duration::from_secs(8)), now);
        }
        let w = stats.weights(&pool(&["fast", "slow"]), now);
        assert_eq!(weight_of(&w, "fast").performance, 1.0);
        assert!((weight_of(&w, "slow").performance - 0.5).abs() < 1e-9);
    }

    #[test]
    fn old_outcomes_fade_with_the_half_life() {
        let mut stats = RoutingStats::default();
        let start = Instant::now();
        for _ in 0..8 {
            stats.record("p", false, None, start);
        }
        let later = start + HALF_LIFE;
        let w = stats.weights(&pool(&["p"]), later);
        assert!((weight_of(&w, "p").samples - 4.0).abs() < 1e-9);
        let much_later = start + HALF_LIFE * 10;
        let w = stats.weights(&pool(&["p"]), much_later);
        assert!(weight_of(&w, "p").stability > 0.49);
    }

    #[test]
    fn an_unavailable_provider_gets_zero_weight() {
        let stats = RoutingStats::default();
        let w = stats.weights(&[("p".to_string(), 0.0)], Instant::now());
        assert_eq!(weight_of(&w, "p").weight, 0.0);
    }

    #[test]
    fn availability_follows_routability_and_cap_headroom() {
        assert_eq!(availability(false, 0, Some(100)), 0.0);
        assert_eq!(availability(true, 0, None), 1.0);
        assert_eq!(availability(true, 25, Some(100)), 0.75);
        assert_eq!(availability(true, 120, Some(100)), 0.0);
        assert_eq!(availability(true, 0, Some(0)), 0.0);
    }

    #[test]
    fn balance_penalises_concentration_and_boosts_starvation() {
        // Fair share 0.25 (four providers).
        assert_eq!(balance(0.25, 0.25), 1.0);
        assert_eq!(balance(0.375, 0.25), 1.0); // exactly 1.5x fair
        assert!((balance(0.75, 0.25) - 0.5).abs() < 1e-9); // 3x fair: half
        assert!((balance(0.0, 0.25) - STARVATION_MAX_BOOST).abs() < 1e-9);
        assert!((balance(0.0625, 0.25) - 1.25).abs() < 1e-9); // quarter of fair
        assert_eq!(balance(0.2, 0.0), 1.0);
    }

    #[test]
    fn a_provider_taking_most_traffic_loses_weight_and_a_starved_one_gains() {
        let mut stats = RoutingStats::default();
        let now = Instant::now();
        for _ in 0..18 {
            stats.record("busy", true, Some(Duration::from_secs(2)), now);
        }
        for _ in 0..2 {
            stats.record("quiet", true, Some(Duration::from_secs(2)), now);
        }
        let w = stats.weights(&pool(&["busy", "quiet", "idle"]), now);
        let busy = weight_of(&w, "busy");
        let quiet = weight_of(&w, "quiet");
        let idle = weight_of(&w, "idle");
        assert!((busy.traffic_share - 0.9).abs() < 1e-9);
        assert!(busy.balance < 0.6, "{busy:?}");
        assert!(idle.balance > 1.4, "{idle:?}");
        assert!(quiet.balance > 1.0, "{quiet:?}");
        // Same record quality, so the penalty decides the order.
        assert!(busy.weight < quiet.weight);
    }

    #[test]
    fn balance_waits_for_enough_traffic_and_skips_unavailable_providers() {
        let mut stats = RoutingStats::default();
        let now = Instant::now();
        stats.record("a", true, None, now);
        let w = stats.weights(&pool(&["a", "b"]), now);
        assert_eq!(weight_of(&w, "a").balance, 1.0);
        for _ in 0..10 {
            stats.record("a", true, None, now);
        }
        let w = stats.weights(&[("a".to_string(), 1.0), ("b".to_string(), 0.0)], now);
        assert_eq!(weight_of(&w, "b").weight, 0.0);
        assert_eq!(weight_of(&w, "b").balance, 1.0);
        // Alone in the available pool, "a" holds its fair share.
        assert_eq!(weight_of(&w, "a").balance, 1.0);
    }

    #[test]
    fn names_are_case_insensitive() {
        let mut stats = RoutingStats::default();
        let now = Instant::now();
        stats.record("ChatGPT", false, None, now);
        let w = stats.weights(&pool(&["chatgpt"]), now);
        assert_eq!(weight_of(&w, "chatgpt").samples, 1.0);
    }
}
