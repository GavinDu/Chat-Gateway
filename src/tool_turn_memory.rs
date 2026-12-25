//! Providers that cannot keep a client's tool loop going (#2214).
//!
//! A tool request whose answer ends as text gets one corrective nudge
//! (#1984). A provider that answers the nudge with neither a tool call nor
//! DONE has ended the client's loop, and an agent client (OpenCode) then stops
//! its whole run. After [`FAILURES_TO_DEMOTE`] such turns in a row, the
//! provider is tried after the others for tool requests until the memory
//! expires; any turn of it that ends in a call clears the record. Only counts
//! and times are kept, per gateway instance.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Consecutive nudged tool turns without a call or DONE before a provider is
/// tried last for tool requests.
pub(crate) const FAILURES_TO_DEMOTE: u32 = 2;

#[derive(Debug, Default)]
struct Record {
    failures: u32,
    last_failure: Option<Instant>,
}

#[derive(Debug)]
pub(crate) struct ToolTurnMemory {
    ttl: Duration,
    records: std::sync::Mutex<HashMap<String, Record>>,
}

impl ToolTurnMemory {
    /// `ttl_seconds` 0 disables the memory.
    pub(crate) fn new(ttl_seconds: u64) -> Self {
        Self {
            ttl: Duration::from_secs(ttl_seconds),
            records: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Record>> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record one tool turn: `kept_loop` when it ended in a tool call or DONE,
    /// otherwise a nudged turn that still ended as text.
    pub(crate) fn record(&self, provider: &str, kept_loop: bool, now: Instant) {
        if self.ttl.is_zero() {
            return;
        }
        let mut records = self.lock();
        if kept_loop {
            records.remove(provider);
            return;
        }
        let record = records.entry(provider.to_owned()).or_default();
        record.failures = record.failures.saturating_add(1);
        record.last_failure = Some(now);
    }

    pub(crate) fn failing(&self, provider: &str, now: Instant) -> bool {
        self.lock().get(provider).is_some_and(|record| {
            record.failures >= FAILURES_TO_DEMOTE
                && record
                    .last_failure
                    .is_some_and(|at| now.saturating_duration_since(at) < self.ttl)
        })
    }

    /// Move failing providers behind the others, keeping each group's order.
    /// Returns the moved names. Changes nothing when every candidate fails.
    pub(crate) fn demote(&self, candidates: &mut Vec<String>, now: Instant) -> Vec<String> {
        if candidates.len() < 2 || self.ttl.is_zero() {
            return Vec::new();
        }
        let (failing, keep): (Vec<String>, Vec<String>) = candidates
            .iter()
            .cloned()
            .partition(|name| self.failing(name, now));
        if failing.is_empty() || keep.is_empty() {
            return Vec::new();
        }
        *candidates = keep.into_iter().chain(failing.iter().cloned()).collect();
        failing
    }
}

/// Whether a nudge's reply kept the client's loop: a tool call was merged,
/// or the provider said the task is DONE.
pub(crate) fn nudge_kept_loop(merged: bool, nudge_reply: &str) -> bool {
    merged
        || nudge_reply
            .trim_start()
            .to_ascii_uppercase()
            .starts_with("DONE")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn two_nudged_text_turns_demote_until_a_call_or_expiry() {
        let memory = ToolTurnMemory::new(60);
        let now = Instant::now();
        let mut candidates = names(&["lumo", "qwen", "gemini"]);
        memory.record("lumo", false, now);
        assert!(
            memory.demote(&mut candidates, now).is_empty(),
            "one miss is not a pattern"
        );
        memory.record("lumo", false, now);
        assert_eq!(memory.demote(&mut candidates, now), names(&["lumo"]));
        assert_eq!(candidates, names(&["qwen", "gemini", "lumo"]));
        // Expired: tried in order again.
        assert!(!memory.failing("lumo", now + Duration::from_secs(61)));
        // A turn that ends in a call clears the record.
        memory.record("lumo", true, now);
        assert!(!memory.failing("lumo", now));
    }

    #[test]
    fn nothing_changes_when_disabled_alone_or_all_failing() {
        let now = Instant::now();
        let disabled = ToolTurnMemory::new(0);
        disabled.record("lumo", false, now);
        disabled.record("lumo", false, now);
        assert!(!disabled.failing("lumo", now));
        let memory = ToolTurnMemory::new(60);
        for provider in ["lumo", "qwen"] {
            memory.record(provider, false, now);
            memory.record(provider, false, now);
        }
        let mut alone = names(&["lumo"]);
        assert!(memory.demote(&mut alone, now).is_empty());
        let mut all = names(&["lumo", "qwen"]);
        assert!(memory.demote(&mut all, now).is_empty());
        assert_eq!(all, names(&["lumo", "qwen"]));
    }

    #[test]
    fn done_and_merged_calls_keep_the_loop() {
        assert!(nudge_kept_loop(true, "anything"));
        assert!(nudge_kept_loop(false, "DONE\n\n`qwen-s1-r2`"));
        assert!(nudge_kept_loop(false, " done."));
        assert!(!nudge_kept_loop(
            false,
            "Let me check the rest of the file first."
        ));
    }
}
