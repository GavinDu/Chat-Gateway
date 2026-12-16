//! Refusal-aware routing (#1951): remember that a provider refused a
//! conversation or prompt shape so later turns try other providers first.
//!
//! Only salted SHA-256 hashes of the owner, conversation id and prompt
//! shape are kept, in memory, with a TTL. No prompt text is stored or
//! logged. A remembered provider is demoted, never removed: it is still
//! tried when every other candidate is unavailable.
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};

use crate::memory::ChatMessage;

/// Content-free identity of a conversation or prompt shape.
pub(crate) type RefusalKey = [u8; 32];

/// Upper bound on remembered (key, provider) pairs; expired pairs are
/// pruned first, then the oldest are evicted.
const MAX_ENTRIES: usize = 4096;

pub(crate) struct RefusalMemory {
    ttl: Duration,
    entries: Mutex<HashMap<(RefusalKey, String), Instant>>,
}

impl RefusalMemory {
    pub(crate) fn new(ttl_seconds: u64) -> Self {
        Self {
            ttl: Duration::from_secs(ttl_seconds),
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        !self.ttl.is_zero()
    }

    /// Keys of one request: its conversation id (when given), the shape of
    /// its system prompt, and the session (system prompt plus the first
    /// conversation message, stable across turns of a client session that
    /// replays its history, like OpenCode).
    pub(crate) fn keys(
        owner: &str,
        conversation_id: Option<&str>,
        messages: &[ChatMessage],
    ) -> Vec<RefusalKey> {
        let mut keys = Vec::with_capacity(3);
        if let Some(conversation_id) = conversation_id {
            keys.push(hash_parts(owner, "conversation", &[conversation_id]));
        }
        let system: Vec<&str> = messages
            .iter()
            .filter(|message| message.role.eq_ignore_ascii_case("system"))
            .map(|message| message.content.as_str())
            .collect();
        if !system.is_empty() {
            keys.push(hash_parts(owner, "system", &system));
        }
        if let Some(first) = messages
            .iter()
            .find(|message| !message.role.eq_ignore_ascii_case("system"))
        {
            let mut parts = system.clone();
            parts.push(first.role.as_str());
            parts.push(first.content.as_str());
            keys.push(hash_parts(owner, "session", &parts));
        }
        keys
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(RefusalKey, String), Instant>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn remember(&self, keys: &[RefusalKey], provider: &str) {
        if !self.enabled() || keys.is_empty() {
            return;
        }
        let now = Instant::now();
        let expires = now + self.ttl;
        let mut entries = self.lock();
        entries.retain(|_, expiry| *expiry > now);
        for key in keys {
            entries.insert((*key, provider.to_owned()), expires);
        }
        while entries.len() > MAX_ENTRIES {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, expiry)| **expiry)
                .map(|(entry, _)| entry.clone())
            else {
                break;
            };
            entries.remove(&oldest);
        }
    }

    /// The provider answered this conversation: drop what it was remembered for.
    pub(crate) fn forget(&self, keys: &[RefusalKey], provider: &str) {
        if !self.enabled() || keys.is_empty() {
            return;
        }
        let mut entries = self.lock();
        for key in keys {
            entries.remove(&(*key, provider.to_owned()));
        }
    }

    pub(crate) fn refused(&self, keys: &[RefusalKey], provider: &str) -> bool {
        if !self.enabled() || keys.is_empty() {
            return false;
        }
        let now = Instant::now();
        let entries = self.lock();
        keys.iter().any(|key| {
            entries
                .get(&(*key, provider.to_owned()))
                .is_some_and(|expiry| *expiry > now)
        })
    }

    /// Move remembered refusers behind every other candidate, keeping the
    /// relative order of both groups. Returns the demoted providers.
    pub(crate) fn demote(&self, keys: &[RefusalKey], candidates: &mut Vec<String>) -> Vec<String> {
        if candidates.len() < 2 {
            return Vec::new();
        }
        let (refused, others): (Vec<String>, Vec<String>) = candidates
            .drain(..)
            .partition(|provider| self.refused(keys, provider));
        if others.is_empty() {
            *candidates = refused;
            return Vec::new();
        }
        candidates.extend(others);
        candidates.extend(refused.iter().cloned());
        refused
    }
}

fn hash_parts(owner: &str, kind: &str, parts: &[&str]) -> RefusalKey {
    let mut hasher = Sha256::new();
    hasher.update(b"chat-gateway-refusal-v1\0");
    for field in [owner, kind] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_owned(),
            content: content.to_owned(),
        }
    }

    fn turn(extra: &str) -> Vec<ChatMessage> {
        vec![
            message("system", "agent instructions"),
            message("user", "first question"),
            message("assistant", "an answer"),
            message("user", extra),
        ]
    }

    #[test]
    fn later_turns_of_a_refused_session_demote_the_provider() {
        let memory = RefusalMemory::new(60);
        let first = RefusalMemory::keys("owner", None, &turn("one"));
        memory.remember(&first, "metaai");

        let later = RefusalMemory::keys("owner", None, &turn("two"));
        let mut candidates = vec!["metaai".to_owned(), "chatgpt".to_owned()];
        assert_eq!(memory.demote(&later, &mut candidates), vec!["metaai"]);
        assert_eq!(candidates, vec!["chatgpt", "metaai"]);

        memory.forget(&later, "metaai");
        let mut candidates = vec!["metaai".to_owned(), "chatgpt".to_owned()];
        assert!(memory.demote(&later, &mut candidates).is_empty());
        assert_eq!(candidates, vec!["metaai", "chatgpt"]);
    }

    #[test]
    fn keys_are_scoped_by_owner_and_conversation() {
        let memory = RefusalMemory::new(60);
        memory.remember(
            &RefusalMemory::keys("owner", Some("c1"), &[message("user", "x")]),
            "metaai",
        );
        assert!(memory.refused(
            &RefusalMemory::keys("owner", Some("c1"), &[message("user", "y")]),
            "metaai"
        ));
        assert!(!memory.refused(
            &RefusalMemory::keys("other", Some("c1"), &[message("user", "y")]),
            "metaai"
        ));
        assert!(!memory.refused(
            &RefusalMemory::keys("owner", Some("c2"), &[message("user", "y")]),
            "metaai"
        ));
        assert!(!memory.refused(
            &RefusalMemory::keys("owner", Some("c1"), &[message("user", "y")]),
            "chatgpt"
        ));
    }

    #[test]
    fn disabled_memory_and_single_candidates_change_nothing() {
        let disabled = RefusalMemory::new(0);
        let keys = RefusalMemory::keys("owner", None, &turn("one"));
        disabled.remember(&keys, "metaai");
        assert!(!disabled.refused(&keys, "metaai"));

        let memory = RefusalMemory::new(60);
        memory.remember(&keys, "metaai");
        let mut only = vec!["metaai".to_owned()];
        assert!(memory.demote(&keys, &mut only).is_empty());
        assert_eq!(only, vec!["metaai"]);
        let mut all = vec!["metaai".to_owned(), "chatgpt".to_owned()];
        memory.remember(&keys, "chatgpt");
        assert!(memory.demote(&keys, &mut all).is_empty());
        assert_eq!(all, vec!["metaai", "chatgpt"]);
    }

    #[test]
    fn entries_expire() {
        let memory = RefusalMemory {
            ttl: Duration::from_millis(1),
            entries: Mutex::new(HashMap::new()),
        };
        let keys = RefusalMemory::keys("owner", None, &turn("one"));
        memory.remember(&keys, "metaai");
        std::thread::sleep(Duration::from_millis(5));
        assert!(!memory.refused(&keys, "metaai"));
    }
}
