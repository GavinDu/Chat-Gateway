//! How long "auto" waits for a provider's first output before failing over
//! (product review 2026-12-27). Clients such as OpenCode give up at 300 s;
//! a fixed 240 s first-event wait left no time for a second provider, so
//! the client saw an interrupted turn. Each provider's wait is learned from
//! its own recent first-output times instead.
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// Recent first-output times kept per provider.
const SAMPLES: usize = 50;
/// Fewer samples than this keep the configured wait.
pub(crate) const MIN_SAMPLES: usize = 10;
/// The wait is this many times the provider's 95th percentile...
const P95_FACTOR: u64 = 3;
/// ...but never shorter than this, so a slow thinking turn still answers.
pub(crate) const FLOOR_SECONDS: u64 = 90;

#[derive(Default)]
pub(crate) struct FirstOutputLatency {
    samples: Mutex<HashMap<String, VecDeque<u64>>>,
}

impl FirstOutputLatency {
    /// One attempt's time from dispatch to its first output, in ms.
    pub(crate) fn record(&self, provider: &str, elapsed_ms: u64) {
        let mut samples = self
            .samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ring = samples.entry(provider.to_ascii_lowercase()).or_default();
        if ring.len() == SAMPLES {
            ring.pop_front();
        }
        ring.push_back(elapsed_ms);
    }

    /// Warm start from past first-output times `(provider, ms)`, oldest
    /// first, so a restart does not fall back to the long fixed wait.
    pub(crate) fn seed<'a>(&self, past: impl IntoIterator<Item = (&'a str, u64)>) -> usize {
        let mut loaded = 0;
        for (provider, elapsed_ms) in past {
            self.record(provider, elapsed_ms);
            loaded += 1;
        }
        loaded
    }

    /// Seconds "auto" waits for `provider`'s first output: three times its
    /// recent 95th percentile, between [`FLOOR_SECONDS`] and the configured
    /// `cap_seconds`; the configured wait until enough samples exist.
    pub(crate) fn wait_seconds(&self, provider: &str, cap_seconds: u64) -> u64 {
        let samples = self
            .samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(ring) = samples.get(&provider.to_ascii_lowercase()) else {
            return cap_seconds;
        };
        if ring.len() < MIN_SAMPLES {
            return cap_seconds;
        }
        let mut sorted: Vec<u64> = ring.iter().copied().collect();
        sorted.sort_unstable();
        let p95 = sorted[(sorted.len() * 95).div_ceil(100) - 1];
        (p95.saturating_mul(P95_FACTOR).div_ceil(1000))
            .max(FLOOR_SECONDS)
            .min(cap_seconds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_follows_the_providers_own_first_output_times() {
        let latency = FirstOutputLatency::default();
        assert_eq!(latency.wait_seconds("qwen", 240), 240, "no samples yet");
        for _ in 0..(MIN_SAMPLES - 1) {
            latency.record("qwen", 50_000);
        }
        assert_eq!(latency.wait_seconds("qwen", 240), 240, "too few samples");
        latency.record("qwen", 50_000);
        assert_eq!(latency.wait_seconds("QWEN", 240), 150);
        // Fast providers still get the floor; slow ones stop at the cap.
        latency.seed((0..20).map(|_| ("metaai", 10_000)));
        assert_eq!(latency.wait_seconds("metaai", 240), FLOOR_SECONDS);
        latency.seed((0..20).map(|_| ("gemini", 120_000)));
        assert_eq!(latency.wait_seconds("gemini", 240), 240);
        // Only the newest samples count.
        latency.seed((0..SAMPLES).map(|_| ("gemini", 40_000)));
        assert_eq!(latency.wait_seconds("gemini", 240), 120);
    }
}
