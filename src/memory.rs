#[path = "memory/sqlite.rs"]
mod sqlite;

use crate::context::estimate_message_tokens;
use crate::context::messages_after_overlap;
use crate::context::ContextBuilder;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

// Shared with HTTP validation; internal callers above this limit retain the legacy path.
pub(crate) const MAX_COMPACT_CHAT_MESSAGES: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

/// A user-controlled, cross-conversation memory item. Items are never
/// retrieved for prompts unless the owner has explicitly enabled memory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LongTermMemoryItem {
    pub id: String,
    pub memory_key: String,
    pub value: String,
    pub source_conversation_id: Option<String>,
    pub confidence: f64,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
}

/// Private dispatch evidence, never serialized in the public memory API.
pub(crate) struct VersionedLongTermMemoryItem {
    pub(crate) item: LongTermMemoryItem,
    pub(crate) consent_epoch: i64,
    pub(crate) revision: i64,
}

/// Stable storage validation categories for long-term memory writes.
/// HTTP error mapping must not depend on matching arbitrary error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LongTermMemoryWriteError {
    InvalidItem,
    Disabled,
    InvalidProvenance,
}

impl std::fmt::Display for LongTermMemoryWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidItem => "invalid long-term memory item",
            Self::Disabled => "long-term memory is disabled",
            Self::InvalidProvenance => "source conversation is not owned by this API key",
        })
    }
}

impl std::error::Error for LongTermMemoryWriteError {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Conversation {
    pub id: String,
    pub messages: Vec<ChatMessage>,
    pub provider: Option<String>,
    #[serde(skip_serializing)]
    pub tab_id: Option<String>,
}

// Version 1: domain separation plus byte-length framing of exact fields.
pub(crate) fn message_fingerprint(message: &ChatMessage) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"chat-gateway:message:v1\0");
    for field in [&message.role, &message.content] {
        digest.update((field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    digest.finalize().into()
}

/// Stable fingerprint for the canonical, ordered transcript.
///
/// Stream the existing JSON representation into SHA-256 instead of retaining
/// a second transcript-sized serialized buffer. The marker format is unchanged.
pub fn transcript_marker(messages: &[ChatMessage]) -> String {
    let mut writer = TranscriptDigestWriter::new();
    if serde_json::to_writer(&mut writer, messages).is_err() {
        // Preserve the previous serializer-error fallback. ChatMessage
        // contains only strings, and the digest writer itself cannot fail.
        return format!("{:x}", Sha256::digest([]));
    }
    writer.finish()
}

#[derive(Clone)]
struct TranscriptDigestWriter(Sha256);

impl TranscriptDigestWriter {
    fn new() -> Self {
        Self(Sha256::new())
    }

    fn finish(self) -> String {
        format!("{:x}", self.0.finalize())
    }
}

impl std::io::Write for TranscriptDigestWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn transcript_marker_matches_legacy_json_digest() {
    let empty = Vec::new();
    let mixed = vec![
        ChatMessage {
            role: "user".into(),
            content: "quote: \" backslash: \\ newline: \n tab: \t null: \0".into(),
        },
        ChatMessage {
            role: "assistant".into(),
            content: "中文 café 🦀".repeat(4096),
        },
        ChatMessage {
            role: "user".into(),
            content: String::new(),
        },
    ];
    let mut reversed = mixed.clone();
    reversed.reverse();
    let repeated: Vec<_> = mixed.iter().cloned().cycle().take(12).collect();
    for messages in [&empty, &mixed, &reversed, &repeated] {
        let encoded = serde_json::to_vec(messages).unwrap();
        assert_eq!(
            transcript_marker(messages),
            format!("{:x}", Sha256::digest(encoded))
        );
    }
    assert_ne!(transcript_marker(&mixed), transcript_marker(&reversed));
}

// Compare the completed turn without cloning any incoming message payload.
// Preserve the historical prefix-or-suffix rule and the nonempty input gate.
fn completed_turn_replayed(
    stored: &[ChatMessage],
    incoming: &[ChatMessage],
    assistant: &ChatMessage,
) -> bool {
    if incoming.is_empty() || incoming.len() >= stored.len() {
        return false;
    }
    let matches = |candidate: &[ChatMessage]| {
        candidate
            .split_last()
            .is_some_and(|(last, prefix)| last == assistant && prefix == incoming)
    };
    let length = incoming.len() + 1;
    matches(&stored[..length]) || matches(&stored[stored.len() - length..])
}

#[cfg(test)]
#[test]
fn completed_turn_replay_matches_legacy_exact_prefix_and_suffix() {
    let alphabet = [
        ChatMessage {
            role: "user".into(),
            content: "repeat".into(),
        },
        ChatMessage {
            role: "assistant".into(),
            content: "repeat".into(),
        },
        ChatMessage {
            role: "user".into(),
            content: "é 🦀".into(),
        },
    ];
    let mut sequences = vec![Vec::new()];
    for len in 1..=4usize {
        for mut code in 0..alphabet.len().pow(len as u32) {
            let mut sequence = Vec::new();
            for _ in 0..len {
                sequence.push(alphabet[code % alphabet.len()].clone());
                code /= alphabet.len();
            }
            sequences.push(sequence);
        }
    }
    for stored in &sequences {
        for incoming in &sequences {
            for assistant in &alphabet {
                let completed: Vec<_> = incoming
                    .iter()
                    .cloned()
                    .chain(std::iter::once(assistant.clone()))
                    .collect();
                let expected = !incoming.is_empty()
                    && (stored.starts_with(&completed) || stored.ends_with(&completed));
                assert_eq!(
                    completed_turn_replayed(stored, incoming, assistant),
                    expected
                );
            }
        }
    }
}

/// SQLite is authoritative: there is no mutable conversation cache to diverge
/// from disk. The mutex protects this connection; IMMEDIATE transactions protect
/// read/reconcile/write across independent connections and gateway processes.
pub struct UnifiedMemory {
    max_tokens: usize,
    connection: Mutex<Connection>,
    #[cfg(test)]
    work: StoreWorkCounters,
}

/// Per-store, test-only observations at actual SQLite work boundaries.
/// Not SQL statement counts, latency metrics, or a production resource limit.
#[cfg(test)]
#[derive(Default)]
struct StoreWorkCounters {
    context_transactions: std::sync::atomic::AtomicUsize,
    context_transcript_loads: std::sync::atomic::AtomicUsize,
    absent_reservations: std::sync::atomic::AtomicUsize,
    turn_transactions: std::sync::atomic::AtomicUsize,
    turn_commits: std::sync::atomic::AtomicUsize,
    context_loaded_rows: std::sync::atomic::AtomicUsize,
    context_loaded_bytes: std::sync::atomic::AtomicUsize,
    turn_loaded_rows: std::sync::atomic::AtomicUsize,
    turn_loaded_bytes: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StoreWorkCounts {
    pub context_transactions: usize,
    pub context_transcript_loads: usize,
    pub absent_reservations: usize,
    pub turn_transactions: usize,
    pub turn_commits: usize,
}

/// Successful transcript materialization only, excluding SQL engine work,
/// allocations, metadata and loads by unrelated API operations.
#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct TranscriptMaterializationCounts {
    pub context_rows: usize,
    pub context_bytes: usize,
    pub turn_rows: usize,
    pub turn_bytes: usize,
}

#[cfg(test)]
fn record_materialized_transcript(
    messages: &[ChatMessage],
    rows: &std::sync::atomic::AtomicUsize,
    bytes: &std::sync::atomic::AtomicUsize,
) {
    use std::sync::atomic::Ordering::Relaxed;
    let payload_bytes = messages
        .iter()
        .map(|message| message.role.len() + message.content.len())
        .sum::<usize>();
    rows.fetch_add(messages.len(), Relaxed);
    bytes.fetch_add(payload_bytes, Relaxed);
}

struct TurnWrite<'a> {
    owner_key_id: &'a str,
    conversation_id: String,
    user_msgs: Vec<ChatMessage>,
    assistant_msg: ChatMessage,
    provider: String,
    tab_id: Option<String>,
    compute_marker: bool,
    expected_marker: Option<&'a str>,
    expected_identity: Option<&'a AdmissionIdentity>,
}

/// Internal durable identity of one conversation incarnation at a revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConversationIdentity {
    incarnation: String,
    generation: i64,
}

/// Internal maintenance cursor. Never interpreted as evidence of complete
/// fingerprint coverage or remote synchronization.
#[derive(Clone, Debug)]
pub(crate) struct FingerprintBackfillCursor {
    conversation_id: String,
    identity: ConversationIdentity,
    next_position: i64,
}

#[allow(dead_code)] // Internal maintenance API; no automatic scheduler yet.
pub(crate) struct FingerprintBackfillBatch {
    pub(crate) visited: usize,
    pub(crate) next: Option<FingerprintBackfillCursor>,
}

/// Gateway-owned evidence emitted only by a successful canonical commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitReceipt {
    identity: ConversationIdentity,
    owner_key_id: String,
    conversation_id: String,
    provider: String,
    marker: String,
}

impl CommitReceipt {
    pub(crate) fn marker(&self) -> &str {
        &self.marker
    }
}

/// Distinguish an existing incarnation, an explicitly absent client ID,
/// and a server-generated ID that is not exposed before completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AdmissionIdentity {
    Existing(ConversationIdentity),
    Absent(String),
    Generated,
    ReadOnly,
}

// Reuse an unexpired owner/ID lease without extending it. A committed creation
// revokes all leases for that exact globally unique conversation ID.
fn reserve_absent_admission(
    connection: &Connection,
    owner: &str,
    id: &str,
) -> anyhow::Result<String> {
    connection.execute(
        "DELETE FROM conversation_admissions WHERE expires_at <= unixepoch()",
        [],
    )?;
    let existing = connection
        .query_row(
            "SELECT token FROM conversation_admissions
             WHERE owner_key_id=?1 AND conversation_id=?2",
            rusqlite::params![owner, id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(token) = existing {
        return Ok(token);
    }
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM conversation_admissions WHERE owner_key_id=?1",
        [owner],
        |row| row.get(0),
    )?;
    let total: i64 =
        connection.query_row("SELECT count(*) FROM conversation_admissions", [], |row| {
            row.get(0)
        })?;
    if count >= 128 || total >= 8192 {
        anyhow::bail!("conversation admission capacity exhausted");
    }
    connection.execute(
        "INSERT INTO conversation_admissions(owner_key_id,conversation_id,expires_at)
         VALUES(?1,?2,unixepoch()+3600)",
        rusqlite::params![owner, id],
    )?;
    Ok(connection.query_row(
        "SELECT token FROM conversation_admissions
         WHERE owner_key_id=?1 AND conversation_id=?2",
        rusqlite::params![owner, id],
        |row| row.get(0),
    )?)
}

pub(crate) struct ContextSnapshot {
    pub(crate) context: (String, Vec<ChatMessage>, bool, Vec<ChatMessage>),
    pub(crate) identity: AdmissionIdentity,
}

/// Compact canonical evidence from a single admission snapshot.
pub(crate) struct CompactContextSnapshot {
    pub(crate) context: (String, Vec<ChatMessage>, bool),
    pub(crate) identity: AdmissionIdentity,
    pub(crate) marker: String,
    pub(crate) delta_prompt: Option<String>,
}

fn read_identity(connection: &Connection, id: &str) -> anyhow::Result<ConversationIdentity> {
    Ok(connection.query_row(
        "SELECT incarnation, generation FROM conversation_identities WHERE conversation_id=?1",
        [id],
        |row| {
            Ok(ConversationIdentity {
                incarnation: row.get(0)?,
                generation: row.get(1)?,
            })
        },
    )?)
}

/// A completed provider turn tied to its admission transcript snapshot.
pub(crate) struct SnapshotTurn {
    pub(crate) owner_key_id: String,
    pub(crate) conversation_id: String,
    pub(crate) user_msgs: Vec<ChatMessage>,
    pub(crate) assistant_msg: ChatMessage,
    pub(crate) provider: String,
    pub(crate) expected_marker: String,
    pub(crate) expected_identity: AdmissionIdentity,
}

/// Async contract for bounded conversation history access and atomic turn persistence.
/// Implementations keep synchronous SQLite work off Tokio request workers.
#[async_trait::async_trait]
pub trait ConversationStore: Send + Sync {
    /// Read the canonical transcript and rolling summary in one SQLite snapshot,
    /// then build provider context on Tokio's blocking pool.
    #[allow(dead_code)] // Compatibility contract for callers not using the identity snapshot.
    async fn build_context_with_transcript(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: Option<String>,
        new_messages: Vec<ChatMessage>,
        token_budget: usize,
    ) -> anyhow::Result<(String, Vec<ChatMessage>, bool, Vec<ChatMessage>)>;

    #[allow(dead_code)] // Compatibility contract for callers without a provider snapshot.
    async fn persist_turn(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        user_messages: Vec<ChatMessage>,
        assistant_message: ChatMessage,
        provider: String,
        tab_id: Option<String>,
    ) -> anyhow::Result<String>;

    async fn list_conversations_async(
        self: Arc<Self>,
        owner_key_id: String,
        limit: usize,
        offset: usize,
    ) -> anyhow::Result<Vec<ConversationSummary>>;

    async fn export_conversation_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Option<Conversation>>;

    async fn delete_conversation_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<bool>;

    async fn get_provider_for_owner_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Option<String>>;

    async fn get_provider_thread_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        provider: String,
    ) -> anyhow::Result<Option<ProviderThread>>;

    /// Import unverified mapping metadata; never grant synchronization evidence.
    async fn upsert_provider_thread_async(
        self: Arc<Self>,
        owner_key_id: String,
        thread: ProviderThread,
    ) -> anyhow::Result<()>;
}

#[async_trait::async_trait]
impl ConversationStore for UnifiedMemory {
    async fn build_context_with_transcript(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: Option<String>,
        new_messages: Vec<ChatMessage>,
        token_budget: usize,
    ) -> anyhow::Result<(String, Vec<ChatMessage>, bool, Vec<ChatMessage>)> {
        self.build_context_for_owner_with_transcript_budget_blocking(
            owner_key_id,
            conversation_id,
            new_messages,
            token_budget,
        )
        .await
    }

    async fn persist_turn(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        user_messages: Vec<ChatMessage>,
        assistant_message: ChatMessage,
        provider: String,
        tab_id: Option<String>,
    ) -> anyhow::Result<String> {
        self.store_turn_for_owner_with_tab_id_marker_blocking(
            owner_key_id,
            conversation_id,
            user_messages,
            assistant_message,
            provider,
            tab_id,
        )
        .await
    }

    async fn list_conversations_async(
        self: Arc<Self>,
        owner_key_id: String,
        limit: usize,
        offset: usize,
    ) -> anyhow::Result<Vec<ConversationSummary>> {
        tokio::task::spawn_blocking(move || {
            self.list_conversations_for_owner(&owner_key_id, limit, offset)
        })
        .await
        .map_err(|error| anyhow::anyhow!("conversation list task failed: {error}"))?
    }

    async fn export_conversation_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Option<Conversation>> {
        tokio::task::spawn_blocking(move || {
            self.export_conversation_for_owner(&owner_key_id, &conversation_id)
        })
        .await
        .map_err(|error| anyhow::anyhow!("conversation export task failed: {error}"))?
    }

    async fn delete_conversation_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<bool> {
        tokio::task::spawn_blocking(move || {
            self.delete_conversation_for_owner(&owner_key_id, &conversation_id)
        })
        .await
        .map_err(|error| anyhow::anyhow!("conversation deletion task failed: {error}"))?
    }

    async fn get_provider_for_owner_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Option<String>> {
        tokio::task::spawn_blocking(move || {
            self.get_provider_for_owner(&owner_key_id, &conversation_id)
        })
        .await
        .map_err(|error| anyhow::anyhow!("provider affinity lookup task failed: {error}"))?
    }

    async fn get_provider_thread_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        provider: String,
    ) -> anyhow::Result<Option<ProviderThread>> {
        tokio::task::spawn_blocking(move || {
            self.get_provider_thread_for_owner(&owner_key_id, &conversation_id, &provider)
        })
        .await
        .map_err(|error| anyhow::anyhow!("provider thread lookup task failed: {error}"))?
    }

    async fn upsert_provider_thread_async(
        self: Arc<Self>,
        owner_key_id: String,
        thread: ProviderThread,
    ) -> anyhow::Result<()> {
        self.import_provider_thread_async(owner_key_id, thread)
            .await
    }
}

/// Internal request-path contract: admission identity and commit receipts
/// must travel together with the canonical transcript evidence.
#[async_trait::async_trait]
#[allow(dead_code)] // Also compiled by standalone SQLite benchmark targets.
pub(crate) trait ChatConversationStore: ConversationStore {
    async fn build_compact_context_snapshot_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: Option<String>,
        incoming: Vec<ChatMessage>,
        token_budget: usize,
    ) -> anyhow::Result<CompactContextSnapshot>;

    async fn build_context_snapshot_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: Option<String>,
        new_messages: Vec<ChatMessage>,
        token_budget: usize,
    ) -> anyhow::Result<ContextSnapshot>;

    async fn persist_turn_from_snapshot(
        self: Arc<Self>,
        turn: SnapshotTurn,
    ) -> anyhow::Result<Option<CommitReceipt>>;

    async fn publish_provider_thread_if_current_async(
        self: Arc<Self>,
        owner_key_id: String,
        thread: ProviderThread,
        receipt: CommitReceipt,
    ) -> anyhow::Result<bool>;

    async fn claim_provider_thread_sync_async(
        self: Arc<Self>,
        owner_key_id: String,
        expected: ProviderThread,
        identity: ConversationIdentity,
    ) -> anyhow::Result<bool>;
}

#[async_trait::async_trait]
impl ChatConversationStore for UnifiedMemory {
    async fn build_compact_context_snapshot_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: Option<String>,
        incoming: Vec<ChatMessage>,
        token_budget: usize,
    ) -> anyhow::Result<CompactContextSnapshot> {
        tokio::task::spawn_blocking(move || {
            self.build_compact_context_snapshot(
                &owner_key_id,
                conversation_id.as_deref(),
                &incoming,
                token_budget,
            )
        })
        .await
        .map_err(|_| anyhow::anyhow!("conversation snapshot task failed"))?
    }

    async fn build_context_snapshot_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: Option<String>,
        new_messages: Vec<ChatMessage>,
        token_budget: usize,
    ) -> anyhow::Result<ContextSnapshot> {
        tokio::task::spawn_blocking(move || {
            self.build_context_snapshot(
                &owner_key_id,
                conversation_id.as_deref(),
                &new_messages,
                token_budget,
                true,
            )
        })
        .await
        .map_err(|_| anyhow::anyhow!("conversation snapshot task failed"))?
    }

    async fn persist_turn_from_snapshot(
        self: Arc<Self>,
        turn: SnapshotTurn,
    ) -> anyhow::Result<Option<CommitReceipt>> {
        tokio::task::spawn_blocking(move || {
            self.store_turn_for_owner_with_tab_id_internal(TurnWrite {
                owner_key_id: &turn.owner_key_id,
                conversation_id: turn.conversation_id,
                user_msgs: turn.user_msgs,
                assistant_msg: turn.assistant_msg,
                provider: turn.provider,
                tab_id: None,
                compute_marker: true,
                expected_marker: Some(&turn.expected_marker),
                expected_identity: Some(&turn.expected_identity),
            })
        })
        .await
        .map_err(|_| anyhow::anyhow!("conversation persistence task failed"))?
    }

    async fn publish_provider_thread_if_current_async(
        self: Arc<Self>,
        owner_key_id: String,
        thread: ProviderThread,
        receipt: CommitReceipt,
    ) -> anyhow::Result<bool> {
        tokio::task::spawn_blocking(move || {
            self.publish_provider_thread_if_current(&owner_key_id, &thread, &receipt)
        })
        .await
        .map_err(|_| anyhow::anyhow!("provider thread publication task failed"))?
    }

    async fn claim_provider_thread_sync_async(
        self: Arc<Self>,
        owner_key_id: String,
        expected: ProviderThread,
        identity: ConversationIdentity,
    ) -> anyhow::Result<bool> {
        tokio::task::spawn_blocking(move || {
            self.claim_provider_thread_sync(&owner_key_id, &expected, &identity)
        })
        .await
        .map_err(|_| anyhow::anyhow!("provider thread claim task failed"))?
    }
}

fn is_sqlite_lock_contention(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

/// The conversation database and the JSON file it may import once. Existing
/// JSON path overrides keep working: `custom.json` imports into
/// `custom.sqlite3`. Other extensions designate a database directly.
fn database_paths() -> (PathBuf, PathBuf) {
    let legacy = PathBuf::from("data/conversations.json");
    match std::env::var_os("CHAT_GATEWAY_MEMORY_PATH").map(PathBuf::from) {
        Some(path) if path.extension().is_some_and(|ext| ext == "json") => {
            (path.with_extension("sqlite3"), path)
        }
        Some(path) => (path, legacy),
        None => (PathBuf::from("data/conversations.sqlite3"), legacy),
    }
}

pub(crate) fn default_database_path() -> PathBuf {
    database_paths().0
}

impl UnifiedMemory {
    // Test-only helper is shared across test targets; some targets do not call it.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn open_path_for_test(
        path: &std::path::Path,
        legacy: Option<&std::path::Path>,
        max_tokens: usize,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            max_tokens,
            connection: Mutex::new(sqlite::open(Some(path), legacy)?),
            work: StoreWorkCounters::default(),
        })
    }

    // Convenience constructor used by isolated unit tests.
    #[allow(dead_code)]
    pub fn new(max_tokens: usize) -> Self {
        Self {
            max_tokens,
            connection: Mutex::new(
                sqlite::open(None, None).expect("initializing in-memory conversation database"),
            ),
            #[cfg(test)]
            work: StoreWorkCounters::default(),
        }
    }

    pub fn from_env(max_tokens: usize) -> anyhow::Result<Self> {
        let (database, legacy) = database_paths();
        Ok(Self {
            max_tokens,
            connection: Mutex::new(sqlite::open(Some(&database), Some(&legacy))?),
            #[cfg(test)]
            work: StoreWorkCounters::default(),
        })
    }

    // Test-only helper is used by corruption-path tests in separate targets.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn drop_conversations_table_for_test(&self) -> anyhow::Result<()> {
        self.lock()?.execute_batch("DROP TABLE conversations")?;
        Ok(())
    }

    #[cfg(test)]
    #[allow(dead_code)] // Used by the real-router receipt-integrity regression.
    pub(crate) fn inject_receipt_mutation_for_test(&self) -> anyhow::Result<()> {
        self.lock()?.execute_batch(
            "CREATE TRIGGER mutate_router_receipt AFTER INSERT ON messages
             WHEN NEW.content='RECEIPT_REJECTED_ANSWER'
             BEGIN
                 UPDATE messages SET content='RECEIPT_MUTATED_HISTORY'
                 WHERE conversation_id=NEW.conversation_id AND position=0;
             END;",
        )?;
        Ok(())
    }

    #[cfg(test)]
    #[allow(dead_code)] // Used by the real-router synchronization proof regressions.
    pub(crate) fn inject_sync_proof_mutation_for_test(
        &self,
        publication: bool,
        mapping: bool,
    ) -> anyhow::Result<()> {
        let (operation, condition) = if publication {
            ("INSERT", "NEW.synced_through_message_id IS NOT NULL")
        } else {
            ("UPDATE", "NEW.synced_through_message_id IS NULL")
        };
        let mutation = if mapping {
            "UPDATE provider_threads SET thread_url='https://chatgpt.com/c/changed'
             WHERE conversation_id=NEW.conversation_id AND provider=NEW.provider;"
        } else {
            "UPDATE messages SET content='SYNC_PROOF_MUTATED'
             WHERE conversation_id=NEW.conversation_id AND position=0;"
        };
        self.lock()?.execute_batch(&format!(
            "CREATE TRIGGER mutate_sync_proof AFTER {operation} ON provider_threads
             WHEN {condition}
             BEGIN {mutation} END;"
        ))?;
        Ok(())
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn remove_sync_proof_mutation_for_test(&self) -> anyhow::Result<()> {
        self.lock()?
            .execute_batch("DROP TRIGGER mutate_sync_proof;")?;
        Ok(())
    }

    #[cfg(test)]
    #[allow(dead_code)] // The real-router test target reads these counters.
    pub(crate) fn work_counts_for_test(&self) -> StoreWorkCounts {
        use std::sync::atomic::Ordering::Relaxed;
        StoreWorkCounts {
            context_transactions: self.work.context_transactions.load(Relaxed),
            context_transcript_loads: self.work.context_transcript_loads.load(Relaxed),
            absent_reservations: self.work.absent_reservations.load(Relaxed),
            turn_transactions: self.work.turn_transactions.load(Relaxed),
            turn_commits: self.work.turn_commits.load(Relaxed),
        }
    }

    #[cfg(test)]
    #[allow(dead_code)] // Used by the SQLite materialization regression.
    pub(crate) fn transcript_materialization_for_test(&self) -> TranscriptMaterializationCounts {
        use std::sync::atomic::Ordering::Relaxed;
        TranscriptMaterializationCounts {
            context_rows: self.work.context_loaded_rows.load(Relaxed),
            context_bytes: self.work.context_loaded_bytes.load(Relaxed),
            turn_rows: self.work.turn_loaded_rows.load(Relaxed),
            turn_bytes: self.work.turn_loaded_bytes.load(Relaxed),
        }
    }

    fn lock(&self) -> anyhow::Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|error| anyhow::anyhow!("conversation database lock poisoned: {error}"))
    }

    /// Explicit maintenance operation, separate from admission/commit.
    /// A completed scan is not proof of coverage: direct canonical edits
    /// may invalidate an earlier row without advancing the turn generation.
    #[allow(dead_code)] // No automatic scheduler or production fast path yet.
    pub(crate) async fn backfill_fingerprints_batch_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        cursor: Option<FingerprintBackfillCursor>,
        requested_rows: usize,
    ) -> anyhow::Result<FingerprintBackfillBatch> {
        tokio::task::spawn_blocking(move || {
            self.backfill_fingerprints_batch(
                &owner_key_id,
                &conversation_id,
                cursor,
                requested_rows,
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("fingerprint backfill task failed: {error}"))?
    }

    fn backfill_fingerprints_batch(
        &self,
        owner_key_id: &str,
        conversation_id: &str,
        cursor: Option<FingerprintBackfillCursor>,
        requested_rows: usize,
    ) -> anyhow::Result<FingerprintBackfillBatch> {
        const MAX_ROWS: usize = 128;
        anyhow::ensure!(requested_rows > 0, "fingerprint batch must not be empty");
        let limit = requested_rows.min(MAX_ROWS);
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT owner_key_id FROM conversations WHERE id=?1",
                [conversation_id],
                |row| row.get(0),
            )
            .optional()?;
        anyhow::ensure!(
            owner.as_deref() == Some(owner_key_id),
            "conversation unavailable for fingerprint backfill"
        );
        let identity = read_identity(&tx, conversation_id)?;
        let mut position = match cursor {
            Some(cursor) => {
                anyhow::ensure!(
                    cursor.conversation_id == conversation_id && cursor.identity == identity,
                    "stale fingerprint backfill cursor"
                );
                cursor.next_position
            }
            None => 0,
        };
        let mut visited = 0;
        {
            let mut select = tx.prepare(
                "SELECT position,role,content FROM messages
                 WHERE conversation_id=?1 AND position>=?2 ORDER BY position LIMIT ?3",
            )?;
            let mut rows =
                select.query(rusqlite::params![conversation_id, position, limit as i64])?;
            let mut write = tx.prepare(
                "INSERT INTO message_fingerprints(conversation_id,position,version,digest)
                 VALUES(?1,?2,1,?3)
                 ON CONFLICT(conversation_id,position) DO UPDATE
                 SET version=excluded.version,digest=excluded.digest",
            )?;
            while let Some(row) = rows.next()? {
                let actual: i64 = row.get(0)?;
                anyhow::ensure!(
                    actual == position,
                    "invalid message ordering during backfill"
                );
                let message = ChatMessage {
                    role: row.get(1)?,
                    content: row.get(2)?,
                };
                let digest = message_fingerprint(&message);
                write.execute(rusqlite::params![
                    conversation_id,
                    position,
                    digest.as_slice()
                ])?;
                position = position
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("fingerprint backfill position overflow"))?;
                visited += 1;
            }
        }
        tx.commit()?;
        let next = (visited == limit).then(|| FingerprintBackfillCursor {
            conversation_id: conversation_id.to_owned(),
            identity,
            next_position: position,
        });
        Ok(FingerprintBackfillBatch { visited, next })
    }

    /// Read a conversation without converting database errors into missing history.
    fn conversation(&self, id: &str) -> anyhow::Result<Option<Conversation>> {
        let mut connection = self.lock()?;
        let tx = connection.transaction()?;
        let conversation = sqlite::load(&tx, id)?;
        tx.commit()
            .map_err(|error| anyhow::anyhow!("completing conversation read: {error}"))?;
        Ok(conversation)
    }

    fn conversation_for_owner(
        &self,
        owner_key_id: &str,
        id: &str,
    ) -> anyhow::Result<Option<Conversation>> {
        let mut connection = self.lock()?;
        let tx = connection.transaction()?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT owner_key_id FROM conversations WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let conversation = match owner {
            Some(owner) if owner == owner_key_id => sqlite::load(&tx, id)?,
            Some(_) => anyhow::bail!("conversation belongs to another API key"),
            None => None,
        };
        tx.commit()
            .map_err(|error| anyhow::anyhow!("completing scoped conversation read: {error}"))?;
        Ok(conversation)
    }

    #[allow(dead_code)]
    pub fn build_context(
        &self,
        conversation_id: Option<&str>,
        new_messages: &[ChatMessage],
    ) -> anyhow::Result<(String, Vec<ChatMessage>)> {
        self.build_context_for_owner("local", conversation_id, new_messages)
    }

    /// Read the complete durable transcript for a conversation owned by this API key.
    /// Used to verify whether a provider-side thread still matches the committed gateway state.
    /// Read a transcript on Tokio's blocking pool to avoid blocking an async worker.
    #[allow(dead_code)] // Compatibility API retained for tests and downstream adapters.
    pub async fn conversation_messages_for_owner_blocking(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Vec<ChatMessage>> {
        tokio::task::spawn_blocking(move || {
            self.conversation_messages_for_owner(&owner_key_id, &conversation_id)
        })
        .await
        .map_err(|error| anyhow::anyhow!("conversation transcript task failed: {error}"))?
    }

    /// Check one owner-scoped fingerprint window against exact canonical
    /// bytes in a read transaction, off the asynchronous request worker.
    #[allow(dead_code)] // Internal read feature; not used for dispatch yet.
    pub(crate) async fn verified_fingerprint_window_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        start: i64,
        count: usize,
    ) -> anyhow::Result<Option<sqlite::VerifiedFingerprintWindow>> {
        tokio::task::spawn_blocking(move || {
            let mut connection = self.lock()?;
            let tx = connection.transaction()?;
            let window = sqlite::verified_fingerprint_window(
                &tx,
                &owner_key_id,
                &conversation_id,
                start,
                count,
            )?;
            tx.commit()?;
            Ok(window)
        })
        .await
        .map_err(|error| anyhow::anyhow!("fingerprint window task failed: {error}"))?
    }

    /// Exact indexed reconciliation for a bounded incoming sequence.
    /// None means the optimized operation is unavailable; callers must use
    /// canonical full-history reconciliation, never assume zero overlap.
    #[allow(dead_code)] // Internal feature; context/commit integration follows.
    pub(crate) async fn indexed_exact_overlap_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        incoming: Vec<ChatMessage>,
    ) -> anyhow::Result<Option<usize>> {
        tokio::task::spawn_blocking(move || {
            let mut connection = self.lock()?;
            let tx = connection.transaction()?;
            let overlap =
                sqlite::indexed_exact_overlap(&tx, &owner_key_id, &conversation_id, &incoming)?;
            tx.commit()?;
            Ok(overlap)
        })
        .await
        .map_err(|error| anyhow::anyhow!("indexed overlap task failed: {error}"))?
    }

    /// Read a bounded recent history window without loading the full transcript.
    /// The owner check and row selection share a transaction.
    #[allow(dead_code)] // Used by ConversationStore when bounded-history call sites migrate.
    pub fn conversation_history_for_owner_with_limit(
        &self,
        owner_key_id: &str,
        conversation_id: &str,
        max_messages: usize,
    ) -> anyhow::Result<Vec<ChatMessage>> {
        if max_messages == 0 {
            return Ok(Vec::new());
        }
        let mut connection = self.lock()?;
        let tx = connection.transaction()?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT owner_key_id FROM conversations WHERE id = ?1",
                [conversation_id],
                |row| row.get(0),
            )
            .optional()?;
        match owner {
            Some(owner) if owner == owner_key_id => {}
            Some(_) => anyhow::bail!("conversation belongs to another API key"),
            None => return Ok(Vec::new()),
        }
        let limit = max_messages.min(i64::MAX as usize) as i64;
        let mut statement = tx.prepare(
            "SELECT role, content FROM messages WHERE conversation_id = ?1 ORDER BY position DESC LIMIT ?2",
        )?;
        let mut messages = statement
            .query_map(rusqlite::params![conversation_id, limit], |row| {
                Ok(ChatMessage {
                    role: row.get(0)?,
                    content: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        messages.reverse();
        drop(statement);
        tx.commit()?;
        Ok(messages)
    }

    #[allow(dead_code)] // Compatibility API retained for tests and downstream adapters.
    pub fn conversation_messages_for_owner(
        &self,
        owner_key_id: &str,
        conversation_id: &str,
    ) -> anyhow::Result<Vec<ChatMessage>> {
        Ok(self
            .conversation_for_owner(owner_key_id, conversation_id)?
            .map(|conversation| conversation.messages)
            .unwrap_or_default())
    }

    pub fn build_context_for_owner(
        &self,
        owner_key_id: &str,
        conversation_id: Option<&str>,
        new_messages: &[ChatMessage],
    ) -> anyhow::Result<(String, Vec<ChatMessage>)> {
        let (prompt, context, _) =
            self.build_context_for_owner_with_history(owner_key_id, conversation_id, new_messages)?;
        Ok((prompt, context))
    }

    /// Build context and report persisted transcript presence from the same scoped read.
    /// Build context and report persisted transcript presence from the same scoped read.
    pub fn build_context_for_owner_with_history(
        &self,
        owner_key_id: &str,
        conversation_id: Option<&str>,
        new_messages: &[ChatMessage],
    ) -> anyhow::Result<(String, Vec<ChatMessage>, bool)> {
        // Callers of this API do not consume the full transcript.
        // Preserve the old path for larger incoming sequences.
        if new_messages.len() > MAX_COMPACT_CHAT_MESSAGES {
            let (prompt, context, has_history, _) = self.build_context_for_owner_with_transcript(
                owner_key_id,
                conversation_id,
                new_messages,
            )?;
            return Ok((prompt, context, has_history));
        }
        let Some(id) = conversation_id else {
            let (prompt, context) = ContextBuilder::build(&[], new_messages, self.max_tokens);
            return Ok((prompt, context, false));
        };
        let mut connection = self.lock()?;
        let tx = connection.transaction()?;
        #[cfg(test)]
        self.work
            .context_transactions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let owner: Option<String> = tx
            .query_row(
                "SELECT owner_key_id FROM conversations WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        match owner {
            Some(owner) if owner == owner_key_id => {}
            Some(_) => anyhow::bail!("conversation belongs to another API key"),
            None => {
                tx.commit()?;
                let (prompt, context) = ContextBuilder::build(&[], new_messages, self.max_tokens);
                return Ok((prompt, context, false));
            }
        }
        // Preserve the full snapshot's provider/identity and row validation.
        let _identity = read_identity(&tx, id)?;
        let evidence = sqlite::scan_commit_evidence(&tx, id, new_messages, None, false)?;
        let has_history = evidence.count > 0;
        let summary = tx
            .query_row(
                "SELECT summary,covered_through_position FROM conversation_summaries
                 WHERE conversation_id=?1",
                [id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
            .map(|(summary, _covered)| ChatMessage {
                role: "system".to_owned(),
                content: format!("Conversation summary of earlier turns:\n{summary}"),
            });
        let budget = self.max_tokens.saturating_sub(
            summary
                .as_ref()
                .map(|message| estimate_message_tokens(&message.content).saturating_add(8))
                .unwrap_or(0),
        );
        let mut context =
            sqlite::select_context_suffix(&tx, id, &new_messages[evidence.overlap..], budget)?;
        if let Some(summary) = summary {
            context.insert(0, summary);
        }
        tx.commit()?;
        let prompt = crate::context::render_prompt(&context);
        Ok((prompt, context, has_history))
    }

    /// Build the rendered prompt and return the canonical stored transcript from
    /// the same SQLite snapshot, so provider retries do not reload all messages.
    pub fn build_context_for_owner_with_transcript(
        &self,
        owner_key_id: &str,
        conversation_id: Option<&str>,
        new_messages: &[ChatMessage],
    ) -> anyhow::Result<(String, Vec<ChatMessage>, bool, Vec<ChatMessage>)> {
        self.build_context_for_owner_with_transcript_budget(
            owner_key_id,
            conversation_id,
            new_messages,
            self.max_tokens,
        )
    }

    pub fn build_context_for_owner_with_transcript_budget(
        &self,
        owner_key_id: &str,
        conversation_id: Option<&str>,
        new_messages: &[ChatMessage],
        token_budget: usize,
    ) -> anyhow::Result<(String, Vec<ChatMessage>, bool, Vec<ChatMessage>)> {
        self.build_context_snapshot(
            owner_key_id,
            conversation_id,
            new_messages,
            token_budget,
            false,
        )
        .map(|snapshot| snapshot.context)
    }

    fn build_context_snapshot(
        &self,
        owner_key_id: &str,
        conversation_id: Option<&str>,
        new_messages: &[ChatMessage],
        token_budget: usize,
        reserve: bool,
    ) -> anyhow::Result<ContextSnapshot> {
        self.build_context_snapshot_with_admission_boundary(
            owner_key_id,
            conversation_id,
            new_messages,
            token_budget,
            reserve,
            || {},
        )
    }

    // The boundary callback is a no-op in production. Tests use a separate
    // connection to commit at the exact point between the two transactions;
    // it must never reenter this connection while its mutex is held.
    fn build_context_snapshot_with_admission_boundary(
        &self,
        owner_key_id: &str,
        conversation_id: Option<&str>,
        new_messages: &[ChatMessage],
        token_budget: usize,
        reserve: bool,
        mut after_absent_read: impl FnMut(),
    ) -> anyhow::Result<ContextSnapshot> {
        let (history, saved_summary, identity) = match conversation_id {
            Some(id) => {
                // Read ownership, transcript, and summary in one SQLite snapshot.
                // Separate reads could otherwise combine history from one commit
                // with a summary written by a concurrent request.
                let mut connection = self.lock()?;
                let mut write_admission = false;
                loop {
                    let tx = if write_admission {
                        connection.transaction_with_behavior(TransactionBehavior::Immediate)?
                    } else {
                        connection.transaction()?
                    };
                    #[cfg(test)]
                    self.work
                        .context_transactions
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let owner: Option<String> = tx
                        .query_row(
                            "SELECT owner_key_id FROM conversations WHERE id = ?1",
                            [id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if reserve && owner.is_none() && !write_admission {
                        // A DEFERRED read cannot safely upgrade after another
                        // writer commits. Release it and re-read under IMMEDIATE;
                        // never carry the observed absence across transactions.
                        tx.commit()?;
                        after_absent_read();
                        write_admission = true;
                        continue;
                    }
                    let conversation = match owner {
                        Some(owner) if owner == owner_key_id => {
                            #[cfg(test)]
                            self.work
                                .context_transcript_loads
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let conversation = sqlite::load(&tx, id)?;
                            #[cfg(test)]
                            if let Some(conversation) = &conversation {
                                record_materialized_transcript(
                                    &conversation.messages,
                                    &self.work.context_loaded_rows,
                                    &self.work.context_loaded_bytes,
                                );
                            }
                            conversation
                        }
                        Some(_) => anyhow::bail!("conversation belongs to another API key"),
                        None => None,
                    };
                    let identity = if conversation.is_some() {
                        AdmissionIdentity::Existing(read_identity(&tx, id)?)
                    } else if reserve {
                        let token = reserve_absent_admission(&tx, owner_key_id, id)?;
                        #[cfg(test)]
                        self.work
                            .absent_reservations
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        AdmissionIdentity::Absent(token)
                    } else {
                        AdmissionIdentity::ReadOnly
                    };
                    let summary = if conversation.is_some() {
                        tx.query_row(
                            "SELECT summary, covered_through_position
                             FROM conversation_summaries WHERE conversation_id = ?1",
                            [id],
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, i64>(1)?.max(0) as usize,
                                ))
                            },
                        )
                        .optional()?
                    } else {
                        None
                    };
                    let history = conversation
                        .map(|conversation| conversation.messages)
                        .unwrap_or_default();
                    tx.commit().map_err(|error| {
                        anyhow::anyhow!("completing context snapshot read: {error}")
                    })?;
                    break (history, summary, identity);
                }
            }
            None => (Vec::new(), None, AdmissionIdentity::Generated),
        };
        let has_history = !history.is_empty();
        let summary_message = saved_summary.map(|(summary, _covered)| ChatMessage {
            role: "system".to_owned(),
            content: format!("Conversation summary of earlier turns:\n{summary}"),
        });
        let summary_tokens = summary_message
            .as_ref()
            .map(|message| estimate_message_tokens(&message.content).saturating_add(8))
            .unwrap_or(0);
        let message_budget = if summary_message.is_some() {
            token_budget.saturating_sub(summary_tokens)
        } else {
            token_budget
        };
        let (mut prompt, mut context) =
            ContextBuilder::build(&history, new_messages, message_budget);
        if let Some(summary) = summary_message {
            context.insert(0, summary);
            prompt = crate::context::render_prompt(&context);
        }
        Ok(ContextSnapshot {
            context: (prompt, context, has_history, history),
            identity,
        })
    }

    // Keep the canonical marker, replay window and safe delta in one read
    // transaction. No derived fingerprint or remote mapping is trusted here.
    fn build_compact_context_snapshot(
        &self,
        owner_key_id: &str,
        conversation_id: Option<&str>,
        incoming: &[ChatMessage],
        token_budget: usize,
    ) -> anyhow::Result<CompactContextSnapshot> {
        self.build_compact_context_snapshot_with_admission_boundary(
            owner_key_id,
            conversation_id,
            incoming,
            token_budget,
            || {},
        )
    }

    // The callback must not reenter this connection while its mutex is held.
    fn build_compact_context_snapshot_with_admission_boundary(
        &self,
        owner_key_id: &str,
        conversation_id: Option<&str>,
        incoming: &[ChatMessage],
        token_budget: usize,
        mut after_absent_read: impl FnMut(),
    ) -> anyhow::Result<CompactContextSnapshot> {
        anyhow::ensure!(
            incoming.len() <= MAX_COMPACT_CHAT_MESSAGES,
            "compact admission input too large"
        );
        let empty = |identity| {
            let (prompt, selected) = ContextBuilder::build(&[], incoming, token_budget);
            CompactContextSnapshot {
                context: (prompt, selected, false),
                identity,
                marker: transcript_marker(&[]),
                delta_prompt: None,
            }
        };
        let Some(id) = conversation_id else {
            return Ok(empty(AdmissionIdentity::Generated));
        };
        let mut connection = self.lock()?;
        let mut write_admission = false;
        loop {
            let tx = if write_admission {
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?
            } else {
                connection.transaction()?
            };
            #[cfg(test)]
            self.work
                .context_transactions
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let owner: Option<String> = tx
                .query_row(
                    "SELECT owner_key_id FROM conversations WHERE id=?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            match owner {
                Some(owner) if owner == owner_key_id => {}
                Some(_) => anyhow::bail!("conversation belongs to another API key"),
                None if !write_admission => {
                    tx.commit()?;
                    after_absent_read();
                    write_admission = true;
                    continue;
                }
                None => {
                    let token = reserve_absent_admission(&tx, owner_key_id, id)?;
                    #[cfg(test)]
                    self.work
                        .absent_reservations
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tx.commit()?;
                    return Ok(empty(AdmissionIdentity::Absent(token)));
                }
            }
            let history = sqlite::scan_admission_history(&tx, id, incoming)?;
            let identity = AdmissionIdentity::Existing(read_identity(&tx, id)?);
            let overlap = history.overlap;
            let delta_prompt = crate::context::safe_delta_from_evidence(
                history.count,
                history.common_prefix,
                history.last_is_assistant,
                incoming,
                overlap,
                token_budget,
            )
            .map(crate::context::render_prompt);
            let marker = history.marker;
            let summary = tx
                .query_row(
                    "SELECT summary,covered_through_position FROM conversation_summaries
                     WHERE conversation_id=?1",
                    [id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()?
                .map(|(summary, _covered)| ChatMessage {
                    role: "system".to_owned(),
                    content: format!("Conversation summary of earlier turns:\n{summary}"),
                });
            let budget = token_budget.saturating_sub(
                summary
                    .as_ref()
                    .map(|message| estimate_message_tokens(&message.content).saturating_add(8))
                    .unwrap_or(0),
            );
            let mut selected =
                sqlite::select_context_suffix(&tx, id, &incoming[overlap..], budget)?;
            if let Some(summary) = summary {
                selected.insert(0, summary);
            }
            tx.commit()?;
            let prompt = crate::context::render_prompt(&selected);
            return Ok(CompactContextSnapshot {
                context: (prompt, selected, history.count != 0),
                identity,
                marker,
                delta_prompt,
            });
        }
    }

    pub async fn build_context_for_owner_with_transcript_budget_blocking(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: Option<String>,
        new_messages: Vec<ChatMessage>,
        token_budget: usize,
    ) -> anyhow::Result<(String, Vec<ChatMessage>, bool, Vec<ChatMessage>)> {
        tokio::task::spawn_blocking(move || {
            self.build_context_for_owner_with_transcript_budget(
                &owner_key_id,
                conversation_id.as_deref(),
                &new_messages,
                token_budget,
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("conversation context task failed: {error}"))?
    }

    #[allow(dead_code)]
    pub fn store_turn(
        &self,
        conversation_id: String,
        user_msgs: Vec<ChatMessage>,
        assistant_msg: ChatMessage,
        provider: String,
        tab_id: String,
    ) -> anyhow::Result<()> {
        self.store_turn_for_owner(
            "local",
            conversation_id,
            user_msgs,
            assistant_msg,
            provider,
            tab_id,
        )
    }

    pub fn store_turn_for_owner(
        &self,
        owner_key_id: &str,
        conversation_id: String,
        user_msgs: Vec<ChatMessage>,
        assistant_msg: ChatMessage,
        provider: String,
        tab_id: String,
    ) -> anyhow::Result<()> {
        self.store_turn_for_owner_with_tab_id(
            owner_key_id,
            conversation_id,
            user_msgs,
            assistant_msg,
            provider,
            Some(tab_id),
        )
    }

    /// Persist a completed turn on Tokio's blocking pool so SQLite mutex waits,
    /// transactions, and disk I/O never block an async runtime worker.
    #[allow(dead_code)] // Compatibility wrapper for callers that do not need the committed marker.
    pub async fn store_turn_for_owner_with_tab_id_blocking(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        user_msgs: Vec<ChatMessage>,
        assistant_msg: ChatMessage,
        provider: String,
        tab_id: Option<String>,
    ) -> anyhow::Result<()> {
        self.store_turn_for_owner_with_tab_id_marker_blocking(
            owner_key_id,
            conversation_id,
            user_msgs,
            assistant_msg,
            provider,
            tab_id,
        )
        .await
        .map(|_| ())
    }

    pub async fn store_turn_for_owner_with_tab_id_marker_blocking(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        user_msgs: Vec<ChatMessage>,
        assistant_msg: ChatMessage,
        provider: String,
        tab_id: Option<String>,
    ) -> anyhow::Result<String> {
        tokio::task::spawn_blocking(move || {
            self.store_turn_for_owner_with_tab_id_and_marker(
                &owner_key_id,
                conversation_id,
                user_msgs,
                assistant_msg,
                provider,
                tab_id,
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("conversation persistence task failed: {error}"))?
    }

    /// Persist a completed turn with optional real browser tab metadata.
    pub fn store_turn_for_owner_with_tab_id(
        &self,
        owner_key_id: &str,
        conversation_id: String,
        user_msgs: Vec<ChatMessage>,
        assistant_msg: ChatMessage,
        provider: String,
        tab_id: Option<String>,
    ) -> anyhow::Result<()> {
        self.store_turn_for_owner_with_tab_id_internal(TurnWrite {
            owner_key_id,
            conversation_id,
            user_msgs,
            assistant_msg,
            provider,
            tab_id,
            compute_marker: false,
            expected_marker: None,
            expected_identity: None,
        })
        .map(|_| ())
    }

    pub fn store_turn_for_owner_with_tab_id_and_marker(
        &self,
        owner_key_id: &str,
        conversation_id: String,
        user_msgs: Vec<ChatMessage>,
        assistant_msg: ChatMessage,
        provider: String,
        tab_id: Option<String>,
    ) -> anyhow::Result<String> {
        self.store_turn_for_owner_with_tab_id_internal(TurnWrite {
            owner_key_id,
            conversation_id,
            user_msgs,
            assistant_msg,
            provider,
            tab_id,
            compute_marker: true,
            expected_marker: None,
            expected_identity: None,
        })?
        .map(|receipt| receipt.marker)
        .ok_or_else(|| anyhow::anyhow!("transcript marker was not computed"))
    }

    fn store_turn_for_owner_with_tab_id_internal(
        &self,
        write: TurnWrite<'_>,
    ) -> anyhow::Result<Option<CommitReceipt>> {
        let TurnWrite {
            owner_key_id,
            conversation_id,
            user_msgs,
            assistant_msg,
            provider,
            tab_id,
            compute_marker,
            expected_marker,
            expected_identity,
        } = write;
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        #[cfg(test)]
        self.work
            .turn_transactions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let existing_owner: Option<String> = tx
            .query_row(
                "SELECT owner_key_id FROM conversations WHERE id = ?1",
                [&conversation_id],
                |row| row.get(0),
            )
            .optional()?;
        if existing_owner
            .as_deref()
            .is_some_and(|existing| existing != owner_key_id)
        {
            anyhow::bail!("conversation belongs to another API key");
        }
        let current_identity = if existing_owner.is_some() {
            Some(read_identity(&tx, &conversation_id)?)
        } else {
            None
        };
        let identity_current = match expected_identity {
            Some(AdmissionIdentity::Existing(expected)) => {
                let Some(current) = current_identity.as_ref() else {
                    anyhow::bail!("conversation incarnation changed during provider request");
                };
                if expected.incarnation != current.incarnation {
                    anyhow::bail!("conversation incarnation changed during provider request");
                }
                expected == current
            }
            Some(AdmissionIdentity::Absent(token)) => {
                let valid: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM conversation_admissions
                     WHERE owner_key_id=?1 AND conversation_id=?2 AND token=?3
                     AND expires_at > unixepoch())",
                    rusqlite::params![owner_key_id, conversation_id, token],
                    |row| row.get(0),
                )?;
                if current_identity.is_some() || !valid {
                    anyhow::bail!("conversation absence changed during provider request");
                }
                true
            }
            Some(AdmissionIdentity::ReadOnly) => {
                anyhow::bail!("read-only conversation snapshot cannot commit");
            }
            Some(AdmissionIdentity::Generated) => {
                if current_identity.is_some() {
                    anyhow::bail!("generated conversation ID already exists");
                }
                true
            }
            None => true,
        };
        let receipt = if user_msgs.len() <= MAX_COMPACT_CHAT_MESSAGES {
            let history = sqlite::scan_commit_evidence(
                &tx,
                &conversation_id,
                &user_msgs,
                Some(&assistant_msg),
                identity_current && (compute_marker || expected_marker.is_some()),
            )?;
            let replay = history.replay;
            let sync_eligible = identity_current
                && expected_marker
                    .is_none_or(|expected| !replay && history.marker.as_deref() == Some(expected));
            if !sync_eligible {
                tx.execute(
                    "UPDATE provider_threads SET synced_through_message_id = NULL
                     WHERE conversation_id = ?1 AND provider = ?2",
                    rusqlite::params![conversation_id, provider],
                )?;
            }
            let mut appended = Vec::new();
            if !replay {
                appended.extend(user_msgs.into_iter().skip(history.overlap));
                appended.push(assistant_msg);
            }
            let count = history
                .count
                .checked_add(appended.len())
                .ok_or_else(|| anyhow::anyhow!("message count overflow"))?;
            // tab_id was a compatibility-only field; SQLite never persists it.
            sqlite::append_messages_owned(
                &tx,
                &conversation_id,
                Some(&provider),
                history.count,
                &appended,
                owner_key_id,
            )?;
            if count >= 16 {
                let covered = count - 8;
                let summary = sqlite::rolling_summary(&tx, &conversation_id, covered, 1200)?;
                write_rolling_summary(&tx, &conversation_id, covered, &summary)?;
            }
            if compute_marker && sync_eligible {
                let marker = sqlite::scan_commit_evidence(&tx, &conversation_id, &[], None, true)?
                    .marker
                    .ok_or_else(|| anyhow::anyhow!("committed transcript marker missing"))?;
                anyhow::ensure!(
                    history.planned_marker.as_deref() == Some(marker.as_str()),
                    "persisted transcript differs from planned commit"
                );
                Some(CommitReceipt {
                    identity: read_identity(&tx, &conversation_id)?,
                    owner_key_id: owner_key_id.to_owned(),
                    conversation_id,
                    provider,
                    marker,
                })
            } else {
                None
            }
        } else {
            let mut conversation =
                sqlite::load(&tx, &conversation_id)?.unwrap_or_else(|| Conversation {
                    id: conversation_id,
                    messages: Vec::new(),
                    provider: None,
                    tab_id: None,
                });
            #[cfg(test)]
            record_materialized_transcript(
                &conversation.messages,
                &self.work.turn_loaded_rows,
                &self.work.turn_loaded_bytes,
            );
            let replay =
                completed_turn_replayed(&conversation.messages, &user_msgs, &assistant_msg);
            let sync_eligible = identity_current
                && expected_marker.is_none_or(|expected| {
                    !replay && transcript_marker(&conversation.messages) == expected
                });
            if !sync_eligible {
                // Do not certify a prefix this attempt did not observe, or a
                // duplicate completion that was deduplicated locally.
                tx.execute(
                    "UPDATE provider_threads SET synced_through_message_id = NULL
                     WHERE conversation_id = ?1 AND provider = ?2",
                    rusqlite::params![conversation.id, provider],
                )?;
            }
            let first = conversation.messages.len();
            if !replay {
                let unseen = messages_after_overlap(&conversation.messages, &user_msgs);
                conversation.messages.extend(unseen);
                conversation.messages.push(assistant_msg);
            }
            conversation.provider = Some(provider);
            if let Some(tab_id) = tab_id {
                conversation.tab_id = Some(tab_id);
            } else if conversation
                .tab_id
                .as_deref()
                .is_some_and(|tab_id| tab_id.starts_with("tab-"))
            {
                // Remove legacy synthetic identifiers without erasing real tab metadata.
                conversation.tab_id = None;
            }
            sqlite::append_owned(&tx, &conversation, first, owner_key_id)?;
            // Maintain a bounded deterministic summary in the same transaction as the turn.
            const RECENT_MESSAGES_TO_KEEP: usize = 8;
            const SUMMARY_START_THRESHOLD: usize = 16;
            if conversation.messages.len() >= SUMMARY_START_THRESHOLD {
                let covered = conversation.messages.len() - RECENT_MESSAGES_TO_KEEP;
                let summary = extractive_rolling_summary(&conversation.messages[..covered], 1200);
                write_rolling_summary(&tx, &conversation.id, covered, &summary)?;
            }
            if compute_marker && sync_eligible {
                let marker = transcript_marker(&conversation.messages);
                let persisted =
                    sqlite::scan_commit_evidence(&tx, &conversation.id, &[], None, true)?;
                anyhow::ensure!(
                    persisted.marker.as_deref() == Some(marker.as_str()),
                    "persisted transcript differs from planned commit"
                );
                Some(CommitReceipt {
                    identity: read_identity(&tx, &conversation.id)?,
                    owner_key_id: owner_key_id.to_owned(),
                    conversation_id: conversation.id.clone(),
                    provider: conversation.provider.clone().ok_or_else(|| {
                        anyhow::anyhow!("committed conversation provider missing")
                    })?,
                    marker,
                })
            } else {
                None
            }
        };
        tx.commit()
            .map_err(|error| anyhow::anyhow!("committing conversation turn: {error}"))?;
        #[cfg(test)]
        self.work
            .turn_commits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(receipt)
    }

    /// Export one complete conversation without exposing database internals.
    /// Callers must apply authorization before returning this record to clients.
    /// Export one complete conversation for the legacy local tenant.
    #[allow(dead_code)]
    pub fn export_conversation(
        &self,
        conversation_id: &str,
    ) -> anyhow::Result<Option<Conversation>> {
        self.export_conversation_for_owner("local", conversation_id)
    }

    /// Export a conversation without blocking a Tokio runtime worker.
    #[allow(dead_code)] // Retained compatibility wrapper while async-store callers migrate.
    pub async fn export_conversation_for_owner_blocking(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Option<Conversation>> {
        tokio::task::spawn_blocking(move || {
            self.export_conversation_for_owner(&owner_key_id, &conversation_id)
        })
        .await
        .map_err(|error| anyhow::anyhow!("conversation export task failed: {error}"))?
    }

    pub fn export_conversation_for_owner(
        &self,
        owner_key_id: &str,
        conversation_id: &str,
    ) -> anyhow::Result<Option<Conversation>> {
        // Export is an owner-scoped lookup, like list and delete. A foreign
        // conversation must be indistinguishable from a missing conversation.
        // Keep the stricter ownership rejection used by context construction.
        let mut connection = self.lock()?;
        let tx = connection.transaction()?;
        let owned = tx
            .query_row(
                "SELECT 1 FROM conversations WHERE id = ?1 AND owner_key_id = ?2",
                rusqlite::params![conversation_id, owner_key_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .is_some();
        let conversation = if owned {
            sqlite::load(&tx, conversation_id)?
        } else {
            None
        };
        tx.commit()
            .map_err(|error| anyhow::anyhow!("completing scoped conversation export: {error}"))?;
        Ok(conversation)
    }

    /// List conversation metadata for the legacy local tenant.
    #[allow(dead_code)]
    pub fn list_conversations(
        &self,
        limit: usize,
        offset: usize,
    ) -> anyhow::Result<Vec<ConversationSummary>> {
        self.list_conversations_for_owner("local", limit, offset)
    }

    pub fn list_conversations_for_owner(
        &self,
        owner_key_id: &str,
        limit: usize,
        offset: usize,
    ) -> anyhow::Result<Vec<ConversationSummary>> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT c.id, c.provider, COUNT(m.position)
             FROM conversations c
             LEFT JOIN messages m ON m.conversation_id = c.id
             WHERE c.owner_key_id = ?1
             GROUP BY c.id, c.provider
             ORDER BY c.id
             LIMIT ?2 OFFSET ?3",
        )?;
        let rows = statement.query_map(
            rusqlite::params![
                owner_key_id,
                limit.min(100) as i64,
                offset.min(i64::MAX as usize) as i64
            ],
            |row| {
                Ok(ConversationSummary {
                    id: row.get(0)?,
                    provider: row.get(1)?,
                    message_count: row.get::<_, i64>(2)?.max(0) as usize,
                })
            },
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// List conversation metadata on Tokio's blocking pool. SQLite lock waits and
    /// row decoding must not occupy an async runtime worker.
    #[allow(dead_code)] // Retained compatibility wrapper while async-store callers migrate.
    pub async fn list_conversations_for_owner_blocking(
        self: Arc<Self>,
        owner_key_id: String,
        limit: usize,
        offset: usize,
    ) -> anyhow::Result<Vec<ConversationSummary>> {
        tokio::task::spawn_blocking(move || {
            self.list_conversations_for_owner(&owner_key_id, limit, offset)
        })
        .await
        .map_err(|error| anyhow::anyhow!("conversation list task failed: {error}"))?
    }

    /// Flush SQLite WAL pages on Tokio's blocking pool after HTTP requests drain.
    pub async fn checkpoint_blocking(self: Arc<Self>) -> anyhow::Result<()> {
        tokio::task::spawn_blocking(move || self.checkpoint())
            .await
            .map_err(|error| anyhow::anyhow!("SQLite checkpoint task failed: {error}"))?
    }

    /// Flush SQLite WAL pages after HTTP requests have drained.
    ///
    /// Checkpointing is maintenance, not a commit boundary: committed WAL
    /// transactions are already durable. A transient SQLITE_BUSY/SQLITE_LOCKED
    /// during shutdown must therefore defer compaction rather than turn an
    /// otherwise clean process exit into a failure.
    pub fn checkpoint(&self) -> anyhow::Result<()> {
        let connection = self.lock()?;
        let mut checkpointed = false;
        let mut last_contention = None;

        for attempt in 0..5 {
            match connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            }) {
                Ok((0, _, _)) => {
                    checkpointed = true;
                    break;
                }
                Ok((busy, _, _)) => {
                    last_contention =
                        Some(format!("checkpoint reported {busy} busy connection(s)"));
                }
                Err(error) if is_sqlite_lock_contention(&error) => {
                    last_contention = Some(error.to_string());
                }
                Err(error) => {
                    return Err(anyhow::anyhow!("SQLite WAL checkpoint failed: {error}"));
                }
            }

            std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
        }

        if !checkpointed {
            tracing::warn!(
                reason = last_contention.as_deref().unwrap_or("checkpoint remained busy"),
                "deferring SQLite WAL checkpoint during shutdown; committed data remains in the WAL"
            );
            return Ok(());
        }

        if let Err(error) = connection.execute_batch("PRAGMA optimize;") {
            if is_sqlite_lock_contention(&error) {
                tracing::warn!(%error, "deferring SQLite optimize during shutdown");
                return Ok(());
            }
            return Err(anyhow::anyhow!(
                "SQLite optimize during shutdown failed: {error}"
            ));
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn delete_conversation(&self, conversation_id: &str) -> anyhow::Result<bool> {
        self.delete_conversation_for_owner("local", conversation_id)
    }

    /// Delete a conversation without blocking a Tokio runtime worker.
    #[allow(dead_code)] // Retained compatibility wrapper while async-store callers migrate.
    pub async fn delete_conversation_for_owner_blocking(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<bool> {
        tokio::task::spawn_blocking(move || {
            self.delete_conversation_for_owner(&owner_key_id, &conversation_id)
        })
        .await
        .map_err(|error| anyhow::anyhow!("conversation deletion task failed: {error}"))?
    }

    pub fn delete_conversation_for_owner(
        &self,
        owner_key_id: &str,
        conversation_id: &str,
    ) -> anyhow::Result<bool> {
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Long-term memory is independently user-owned and survives source
        // conversation deletion. Clear only its provenance pointer atomically,
        // so exports never advertise a source conversation that no longer exists.
        tx.execute(
            "UPDATE memory_items SET source_conversation_id = NULL
             WHERE source_conversation_id = ?1 AND owner_key_id = ?2",
            rusqlite::params![conversation_id, owner_key_id],
        )?;
        let deleted = tx.execute(
            "DELETE FROM conversations WHERE id = ?1 AND owner_key_id = ?2",
            rusqlite::params![conversation_id, owner_key_id],
        )?;
        tx.commit()?;
        Ok(deleted != 0)
    }

    pub fn purge_expired_conversations(&self, cutoff_unix_seconds: i64) -> anyhow::Result<usize> {
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Retention removes transcript provenance, not independently managed
        // memory items. Null the source reference in the same transaction.
        tx.execute(
            "UPDATE memory_items SET source_conversation_id = NULL
             WHERE source_conversation_id IN (
                 SELECT id FROM conversations
                 WHERE last_activity_at > 0 AND last_activity_at < ?1
             )",
            [cutoff_unix_seconds],
        )?;
        let deleted = tx.execute(
            "DELETE FROM conversations WHERE last_activity_at > 0 AND last_activity_at < ?1",
            [cutoff_unix_seconds],
        )?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Purge expired conversations on Tokio's blocking pool.
    pub async fn purge_expired_conversations_blocking(
        self: Arc<Self>,
        cutoff_unix_seconds: i64,
    ) -> anyhow::Result<usize> {
        tokio::task::spawn_blocking(move || self.purge_expired_conversations(cutoff_unix_seconds))
            .await
            .map_err(|error| anyhow::anyhow!("conversation retention task failed: {error}"))?
    }

    // Legacy read helpers remain scoped to the local tenant for tests and CLI tools.
    #[allow(dead_code)]
    pub fn has_history(&self, cid: &str) -> anyhow::Result<bool> {
        self.has_history_for_owner("local", cid)
    }

    pub fn has_history_for_owner(&self, owner_key_id: &str, cid: &str) -> anyhow::Result<bool> {
        // This is a routing hint, not a transcript read. Use EXISTS so the
        // query can stop at the first message instead of deserializing history.
        let connection = self.lock()?;
        connection
            .query_row(
                "SELECT EXISTS(
                    SELECT 1
                    FROM conversations c
                    JOIN messages m ON m.conversation_id = c.id
                    WHERE c.id = ?1 AND c.owner_key_id = ?2
                )",
                rusqlite::params![cid, owner_key_id],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    #[allow(dead_code)]
    pub fn get_tab(&self, cid: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .conversation(cid)?
            .and_then(|conversation| conversation.tab_id))
    }

    #[allow(dead_code)]
    pub fn get_provider(&self, cid: &str) -> anyhow::Result<Option<String>> {
        self.get_provider_for_owner("local", cid)
    }

    pub fn get_provider_for_owner(
        &self,
        owner_key_id: &str,
        cid: &str,
    ) -> anyhow::Result<Option<String>> {
        // Routing needs only conversation metadata. Avoid loading every message
        // just to recover provider affinity; context construction loads the
        // transcript once after the route is selected.
        let connection = self.lock()?;
        connection
            .query_row(
                "SELECT provider FROM conversations WHERE id = ?1 AND owner_key_id = ?2",
                rusqlite::params![cid, owner_key_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    #[allow(dead_code)]
    pub fn get_provider_thread(
        &self,
        conversation_id: &str,
        provider: &str,
    ) -> anyhow::Result<Option<ProviderThread>> {
        self.get_provider_thread_for_owner("local", conversation_id, provider)
    }

    /// Look up provider-thread metadata on Tokio's blocking pool.
    #[allow(dead_code)] // Retained compatibility wrapper while async-store callers migrate.
    pub async fn get_provider_thread_for_owner_blocking(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        provider: String,
    ) -> anyhow::Result<Option<ProviderThread>> {
        tokio::task::spawn_blocking(move || {
            self.get_provider_thread_for_owner(&owner_key_id, &conversation_id, &provider)
        })
        .await
        .map_err(|error| anyhow::anyhow!("provider thread lookup task failed: {error}"))?
    }

    pub fn get_provider_thread_for_owner(
        &self,
        owner_key_id: &str,
        conversation_id: &str,
        provider: &str,
    ) -> anyhow::Result<Option<ProviderThread>> {
        let connection = self.lock()?;
        Self::read_provider_thread(&connection, owner_key_id, conversation_id, provider)
    }

    fn read_provider_thread(
        connection: &Connection,
        owner_key_id: &str,
        conversation_id: &str,
        provider: &str,
    ) -> anyhow::Result<Option<ProviderThread>> {
        connection
            .query_row(
                "SELECT pt.thread_url, pt.synced_through_message_id, pt.model, pt.updated_at
                 FROM provider_threads pt
                 JOIN conversations c ON c.id = pt.conversation_id
                 WHERE pt.conversation_id = ?1 AND pt.provider = ?2 AND c.owner_key_id = ?3",
                rusqlite::params![conversation_id, provider, owner_key_id],
                |row| {
                    Ok(ProviderThread {
                        conversation_id: conversation_id.to_owned(),
                        provider: provider.to_owned(),
                        thread_url: row.get(0)?,
                        synced_through_message_id: row.get(1)?,
                        model: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    #[allow(dead_code)]
    pub fn upsert_provider_thread(&self, thread: &ProviderThread) -> anyhow::Result<()> {
        self.upsert_provider_thread_for_owner("local", thread)
    }

    /// Persist provider-thread metadata on Tokio's blocking pool.
    #[allow(dead_code)] // Retained compatibility wrapper while async-store callers migrate.
    pub async fn upsert_provider_thread_for_owner_blocking(
        self: Arc<Self>,
        owner_key_id: String,
        thread: ProviderThread,
    ) -> anyhow::Result<()> {
        tokio::task::spawn_blocking(move || {
            self.upsert_provider_thread_for_owner(&owner_key_id, &thread)
        })
        .await
        .map_err(|error| anyhow::anyhow!("provider thread persistence task failed: {error}"))?
    }

    pub fn upsert_provider_thread_for_owner(
        &self,
        owner_key_id: &str,
        thread: &ProviderThread,
    ) -> anyhow::Result<()> {
        let connection = self.lock()?;
        let owner: Option<String> = connection
            .query_row(
                "SELECT owner_key_id FROM conversations WHERE id = ?1",
                [&thread.conversation_id],
                |row| row.get(0),
            )
            .optional()?;
        if owner.as_deref() != Some(owner_key_id) {
            anyhow::bail!("conversation is not owned by this API key");
        }
        Self::write_provider_thread(&connection, thread)
    }

    /// Import untrusted remote mapping metadata without granting synchronization.
    /// Invalidate pending receipts and admission snapshots in the same transaction.
    pub(crate) async fn import_provider_thread_async(
        self: Arc<Self>,
        owner_key_id: String,
        mut thread: ProviderThread,
    ) -> anyhow::Result<()> {
        thread.synced_through_message_id = None;
        tokio::task::spawn_blocking(move || self.import_provider_thread(&owner_key_id, &thread))
            .await
            .map_err(|_| anyhow::anyhow!("provider thread import task failed"))?
    }

    fn import_provider_thread(
        &self,
        owner_key_id: &str,
        thread: &ProviderThread,
    ) -> anyhow::Result<()> {
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT owner_key_id FROM conversations WHERE id = ?1",
                [&thread.conversation_id],
                |row| row.get(0),
            )
            .optional()?;
        if owner.as_deref() != Some(owner_key_id) {
            anyhow::bail!("conversation is not owned by this API key");
        }
        let updated = tx.execute(
            "UPDATE conversation_identities SET generation = generation + 1
             WHERE conversation_id = ?1",
            [&thread.conversation_id],
        )?;
        if updated != 1 {
            anyhow::bail!("conversation durable identity missing during mapping import");
        }
        Self::write_provider_thread(&tx, thread)?;
        tx.commit()?;
        Ok(())
    }

    fn publish_provider_thread_if_current(
        &self,
        owner_key_id: &str,
        thread: &ProviderThread,
        receipt: &CommitReceipt,
    ) -> anyhow::Result<bool> {
        if receipt.owner_key_id != owner_key_id
            || receipt.conversation_id != thread.conversation_id
            || receipt.provider != thread.provider
            || thread.synced_through_message_id.as_deref() != Some(receipt.marker())
        {
            return Ok(false);
        }
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT owner_key_id FROM conversations WHERE id = ?1",
                [&thread.conversation_id],
                |row| row.get(0),
            )
            .optional()?;
        if owner.as_deref() != Some(owner_key_id) {
            return Ok(false);
        }
        if read_identity(&tx, &thread.conversation_id)? != receipt.identity {
            return Ok(false);
        }
        Self::write_provider_thread(&tx, thread)?;
        // Identity is necessary but not sufficient: a direct canonical edit
        // need not advance generation. Verify the actual durable mapping and
        // transcript after the upsert, including any SQLite trigger effects.
        let persisted = Self::read_provider_thread(
            &tx,
            owner_key_id,
            &thread.conversation_id,
            &thread.provider,
        )?;
        if persisted.as_ref() != Some(thread)
            || read_identity(&tx, &thread.conversation_id)? != receipt.identity
        {
            return Ok(false);
        }
        let evidence = sqlite::scan_commit_evidence(&tx, &thread.conversation_id, &[], None, true)?;
        if evidence.marker.as_deref() != Some(receipt.marker()) {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    fn write_provider_thread(
        connection: &Connection,
        thread: &ProviderThread,
    ) -> anyhow::Result<()> {
        connection.execute(
            "INSERT INTO provider_threads(
                conversation_id, provider, thread_url, synced_through_message_id, model, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(conversation_id, provider) DO UPDATE SET
                thread_url=excluded.thread_url,
                synced_through_message_id=excluded.synced_through_message_id,
                model=excluded.model,
                updated_at=excluded.updated_at",
            rusqlite::params![
                thread.conversation_id,
                thread.provider,
                thread.thread_url,
                thread.synced_through_message_id,
                thread.model,
                thread.updated_at,
            ],
        )?;
        Ok(())
    }

    fn claim_provider_thread_sync(
        &self,
        owner_key_id: &str,
        expected: &ProviderThread,
        identity: &ConversationIdentity,
    ) -> anyhow::Result<bool> {
        let Some(marker) = expected.synced_through_message_id.as_deref() else {
            return Ok(false);
        };
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE provider_threads SET synced_through_message_id = NULL
             WHERE conversation_id = ?1 AND provider = ?2
               AND thread_url = ?3 AND synced_through_message_id = ?4
               AND model IS ?5
               AND EXISTS (
                   SELECT 1 FROM conversations c
                   JOIN conversation_identities i ON i.conversation_id = c.id
                   WHERE c.id = ?1 AND c.owner_key_id = ?6
                     AND i.incarnation = ?7 AND i.generation = ?8
               )",
            rusqlite::params![
                expected.conversation_id,
                expected.provider,
                expected.thread_url,
                marker,
                expected.model,
                owner_key_id,
                identity.incarnation,
                identity.generation,
            ],
        )?;
        if updated != 1 {
            return Ok(false);
        }
        let persisted = Self::read_provider_thread(
            &tx,
            owner_key_id,
            &expected.conversation_id,
            &expected.provider,
        )?;
        if !persisted.is_some_and(|thread| {
            thread.thread_url == expected.thread_url
                && thread.model == expected.model
                && thread.synced_through_message_id.is_none()
        }) || read_identity(&tx, &expected.conversation_id)? != *identity
        {
            return Ok(false);
        }
        let evidence =
            sqlite::scan_commit_evidence(&tx, &expected.conversation_id, &[], None, true)?;
        if evidence.marker.as_deref() != Some(marker) {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    /// Long-term memory is opt-in. Missing settings deliberately mean disabled.
    pub fn long_term_memory_enabled(&self, owner_key_id: &str) -> anyhow::Result<bool> {
        let connection = self.lock()?;
        let enabled = connection
            .query_row(
                "SELECT enabled FROM memory_settings WHERE owner_key_id=?1",
                [owner_key_id],
                |row| row.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false);
        Ok(enabled)
    }

    pub fn set_long_term_memory_enabled(
        &self,
        owner_key_id: &str,
        enabled: bool,
    ) -> anyhow::Result<()> {
        if owner_key_id.trim().is_empty() {
            anyhow::bail!("owner key is required");
        }
        let now = unix_timestamp();
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO memory_settings(owner_key_id, enabled, updated_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(owner_key_id) DO UPDATE SET enabled=excluded.enabled, updated_at=excluded.updated_at",
            rusqlite::params![owner_key_id, enabled, now],
        )?;
        Ok(())
    }

    /// Save or replace one owner-scoped memory key. Writes are rejected while
    /// disabled, and source conversation provenance is checked against ownership.
    pub fn save_long_term_memory_item(
        &self,
        owner_key_id: &str,
        memory_key: &str,
        value: &str,
        source_conversation_id: Option<&str>,
        confidence: f64,
        expires_at: Option<i64>,
    ) -> anyhow::Result<LongTermMemoryItem> {
        if owner_key_id.trim().is_empty()
            || memory_key.trim().is_empty()
            || memory_key.chars().count() > 128
            || value.trim().is_empty()
            || value.chars().count() > 16_384
            || !confidence.is_finite()
            || !(0.0..=1.0).contains(&confidence)
        {
            return Err(LongTermMemoryWriteError::InvalidItem.into());
        }
        let now = unix_timestamp();
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let enabled: bool = tx
            .query_row(
                "SELECT enabled FROM memory_settings WHERE owner_key_id=?1",
                [owner_key_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false);
        if !enabled {
            return Err(LongTermMemoryWriteError::Disabled.into());
        }
        if let Some(source_id) = source_conversation_id {
            let source_owner: Option<String> = tx
                .query_row(
                    "SELECT owner_key_id FROM conversations WHERE id=?1",
                    [source_id],
                    |row| row.get(0),
                )
                .optional()?;
            if source_owner.as_deref() != Some(owner_key_id) {
                return Err(LongTermMemoryWriteError::InvalidProvenance.into());
            }
        }
        tx.execute(
            "INSERT INTO memory_items(
                id, owner_key_id, memory_key, value, source_conversation_id,
                confidence, created_at, updated_at, expires_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)
             ON CONFLICT(owner_key_id, memory_key) DO UPDATE SET
                value=excluded.value,
                source_conversation_id=excluded.source_conversation_id,
                confidence=excluded.confidence,
                updated_at=excluded.updated_at,
                expires_at=excluded.expires_at",
            rusqlite::params![
                uuid::Uuid::new_v4().to_string(),
                owner_key_id,
                memory_key.trim(),
                value.trim(),
                source_conversation_id,
                confidence,
                now,
                expires_at,
            ],
        )?;
        let item = tx.query_row(
            "SELECT id, memory_key, value, source_conversation_id, confidence,
                    created_at, updated_at, expires_at
             FROM memory_items WHERE owner_key_id=?1 AND memory_key=?2",
            rusqlite::params![owner_key_id, memory_key.trim()],
            memory_item_from_row,
        )?;
        tx.commit()?;
        Ok(item)
    }

    /// List every stored item for inspection/export, including expired items.
    /// This deliberately remains available when retrieval is disabled.
    #[allow(dead_code)]
    pub fn list_long_term_memory_items(
        &self,
        owner_key_id: &str,
    ) -> anyhow::Result<Vec<LongTermMemoryItem>> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT id, memory_key, value, source_conversation_id, confidence,
                    created_at, updated_at, expires_at
             FROM memory_items WHERE owner_key_id=?1 ORDER BY updated_at DESC, id",
        )?;
        let rows = statement.query_map([owner_key_id], memory_item_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Read the opt-in flag and exported items from one SQLite snapshot.
    pub fn long_term_memory_snapshot(
        &self,
        owner_key_id: &str,
    ) -> anyhow::Result<(bool, Vec<LongTermMemoryItem>)> {
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let enabled = tx
            .query_row(
                "SELECT enabled FROM memory_settings WHERE owner_key_id=?1",
                [owner_key_id],
                |row| row.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false);
        let mut statement = tx.prepare(
            "SELECT id, memory_key, value, source_conversation_id, confidence,
                    created_at, updated_at, expires_at
             FROM memory_items WHERE owner_key_id=?1 ORDER BY updated_at DESC, id",
        )?;
        let rows = statement.query_map([owner_key_id], memory_item_from_row)?;
        let items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        tx.commit()?;
        Ok((enabled, items))
    }

    /// Retrieval is empty unless explicitly enabled and always excludes expired items.
    #[allow(dead_code)] // Compatibility retrieval without private dispatch evidence.
    pub fn retrieve_long_term_memory_items(
        &self,
        owner_key_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<LongTermMemoryItem>> {
        Ok(self
            .retrieve_versioned_memory_items(owner_key_id, limit)?
            .into_iter()
            .map(|versioned| versioned.item)
            .collect())
    }

    pub(crate) fn retrieve_versioned_memory_items(
        &self,
        owner_key_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<VersionedLongTermMemoryItem>> {
        // A single read statement gives settings and items the same committed
        // SQLite snapshot without reserving a writer. A concurrent disable
        // after this read cannot revoke an already authorized batch.
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = limit.min(20) as i64;
        let now = unix_timestamp();
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT i.id, i.memory_key, i.value, i.source_conversation_id, i.confidence,
                    i.created_at, i.updated_at, i.expires_at, s.consent_epoch, i.revision
             FROM memory_items i
             JOIN memory_settings s ON s.owner_key_id = i.owner_key_id
             WHERE i.owner_key_id = ?1 AND s.enabled = 1
               AND (i.expires_at IS NULL OR i.expires_at > ?2)
             ORDER BY i.confidence DESC, i.updated_at DESC, i.id
             LIMIT ?3",
        )?;
        let rows = statement.query_map(rusqlite::params![owner_key_id, now, limit], |row| {
            Ok(VersionedLongTermMemoryItem {
                item: memory_item_from_row(row)?,
                consent_epoch: row.get(8)?,
                revision: row.get(9)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    #[allow(dead_code)] // Standalone SQLite benchmark does not dispatch requests.
    pub(crate) async fn retrieve_versioned_memory_items_async(
        self: Arc<Self>,
        owner_key_id: String,
        limit: usize,
    ) -> anyhow::Result<Vec<VersionedLongTermMemoryItem>> {
        tokio::task::spawn_blocking(move || {
            self.retrieve_versioned_memory_items(&owner_key_id, limit)
        })
        .await
        .map_err(|_| anyhow::anyhow!("versioned memory retrieval task failed"))?
    }

    pub fn delete_long_term_memory_item(
        &self,
        owner_key_id: &str,
        item_id: &str,
    ) -> anyhow::Result<bool> {
        let connection = self.lock()?;
        Ok(connection.execute(
            "DELETE FROM memory_items WHERE owner_key_id=?1 AND id=?2",
            rusqlite::params![owner_key_id, item_id],
        )? == 1)
    }

    /// Delete all long-term memory items belonging to one owner. This does not
    /// affect the owner's opt-in setting or any conversation transcript.
    pub fn delete_all_long_term_memory_items(&self, owner_key_id: &str) -> anyhow::Result<usize> {
        if owner_key_id.trim().is_empty() {
            anyhow::bail!("owner key is required");
        }
        let connection = self.lock()?;
        Ok(connection.execute(
            "DELETE FROM memory_items WHERE owner_key_id=?1",
            [owner_key_id],
        )?)
    }
}

fn unix_timestamp() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64
}

fn memory_item_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LongTermMemoryItem> {
    Ok(LongTermMemoryItem {
        id: row.get(0)?,
        memory_key: row.get(1)?,
        value: row.get(2)?,
        source_conversation_id: row.get(3)?,
        confidence: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        expires_at: row.get(7)?,
    })
}

// Preserve the prefix of split_whitespace().join(" ") without materializing
// the entire normalized message or a vector of all its words.
fn normalized_summary_excerpt(content: &str, max_chars: usize) -> String {
    let mut excerpt = String::new();
    let mut remaining = max_chars;
    for word in content.split_whitespace() {
        if remaining == 0 {
            break;
        }
        if !excerpt.is_empty() {
            excerpt.push(' ');
            remaining -= 1;
        }
        for ch in word.chars().take(remaining) {
            excerpt.push(ch);
            remaining -= 1;
        }
    }
    excerpt
}

#[cfg(test)]
#[test]
fn summary_excerpt_matches_legacy_normalization_and_truncation() {
    let inputs = [
        String::new(),
        " \t\n\u{2003}".to_owned(),
        "  a\t b\n é\u{2003}🦀  ".to_owned(),
        "a ".repeat(20_000),
        "🦀".repeat(20_000),
        format!("{} next word", "x".repeat(179)),
        format!("{} next word", "x".repeat(180)),
    ];
    for input in &inputs {
        let legacy = input.split_whitespace().collect::<Vec<_>>().join(" ");
        for limit in [0, 1, 2, 3, 7, 179, 180, 181, 1200] {
            let expected: String = legacy.chars().take(limit).collect();
            assert_eq!(normalized_summary_excerpt(input, limit), expected);
        }
    }
}

fn push_summary_line(
    lines: &mut Vec<String>,
    used: &mut usize,
    message: &ChatMessage,
    max_chars: usize,
) -> bool {
    let excerpt = normalized_summary_excerpt(&message.content, 180);
    if excerpt.is_empty() {
        return true;
    }
    let line = format!("{}: {}", message.role, excerpt);
    let cost = line.chars().count() + 1;
    if *used + cost > max_chars && !lines.is_empty() {
        return false;
    }
    *used += cost;
    lines.push(line);
    true
}

fn extractive_rolling_summary(messages: &[ChatMessage], max_chars: usize) -> String {
    let mut lines = Vec::new();
    let mut used = 0usize;
    for message in messages.iter().rev() {
        if !push_summary_line(&mut lines, &mut used, message, max_chars) {
            break;
        }
    }
    lines.reverse();
    lines.join("\n")
}

fn write_rolling_summary(
    connection: &Connection,
    id: &str,
    covered: usize,
    summary: &str,
) -> anyhow::Result<()> {
    if summary.is_empty() {
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64;
    connection.execute(
        "INSERT INTO conversation_summaries(conversation_id,summary,covered_through_position,updated_at)
         VALUES(?1,?2,?3,?4)
         ON CONFLICT(conversation_id) DO UPDATE SET
            summary=excluded.summary,
            covered_through_position=excluded.covered_through_position,
            updated_at=excluded.updated_at",
        rusqlite::params![id, summary, i64::try_from(covered)?, now],
    )?;
    Ok(())
}

/// Async operations for opt-in cross-conversation memory controls and items.
#[async_trait::async_trait]
pub trait LongTermMemoryStore: Send + Sync {
    async fn long_term_memory_enabled_async(
        self: Arc<Self>,
        owner_key_id: String,
    ) -> anyhow::Result<bool>;

    async fn set_long_term_memory_enabled_async(
        self: Arc<Self>,
        owner_key_id: String,
        enabled: bool,
    ) -> anyhow::Result<()>;

    async fn long_term_memory_snapshot_async(
        self: Arc<Self>,
        owner_key_id: String,
    ) -> anyhow::Result<(bool, Vec<LongTermMemoryItem>)>;

    async fn save_long_term_memory_item_async(
        self: Arc<Self>,
        owner_key_id: String,
        memory_key: String,
        value: String,
        source_conversation_id: Option<String>,
        confidence: f64,
        expires_at: Option<i64>,
    ) -> anyhow::Result<LongTermMemoryItem>;

    async fn delete_long_term_memory_item_async(
        self: Arc<Self>,
        owner_key_id: String,
        item_id: String,
    ) -> anyhow::Result<bool>;

    async fn delete_all_long_term_memory_items_async(
        self: Arc<Self>,
        owner_key_id: String,
    ) -> anyhow::Result<usize>;

    #[allow(dead_code)] // Retained compatibility contract without private evidence.
    async fn retrieve_long_term_memory_items_async(
        self: Arc<Self>,
        owner_key_id: String,
        limit: usize,
    ) -> anyhow::Result<Vec<LongTermMemoryItem>>;
}

#[async_trait::async_trait]
impl LongTermMemoryStore for UnifiedMemory {
    async fn long_term_memory_enabled_async(
        self: Arc<Self>,
        owner_key_id: String,
    ) -> anyhow::Result<bool> {
        tokio::task::spawn_blocking(move || self.long_term_memory_enabled(&owner_key_id))
            .await
            .map_err(|error| anyhow::anyhow!("memory settings read task failed: {error}"))?
    }

    async fn set_long_term_memory_enabled_async(
        self: Arc<Self>,
        owner_key_id: String,
        enabled: bool,
    ) -> anyhow::Result<()> {
        tokio::task::spawn_blocking(move || {
            self.set_long_term_memory_enabled(&owner_key_id, enabled)
        })
        .await
        .map_err(|error| anyhow::anyhow!("memory settings write task failed: {error}"))?
    }

    async fn long_term_memory_snapshot_async(
        self: Arc<Self>,
        owner_key_id: String,
    ) -> anyhow::Result<(bool, Vec<LongTermMemoryItem>)> {
        tokio::task::spawn_blocking(move || self.long_term_memory_snapshot(&owner_key_id))
            .await
            .map_err(|error| anyhow::anyhow!("memory snapshot task failed: {error}"))?
    }

    async fn save_long_term_memory_item_async(
        self: Arc<Self>,
        owner_key_id: String,
        memory_key: String,
        value: String,
        source_conversation_id: Option<String>,
        confidence: f64,
        expires_at: Option<i64>,
    ) -> anyhow::Result<LongTermMemoryItem> {
        tokio::task::spawn_blocking(move || {
            self.save_long_term_memory_item(
                &owner_key_id,
                &memory_key,
                &value,
                source_conversation_id.as_deref(),
                confidence,
                expires_at,
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("memory item save task failed: {error}"))?
    }

    async fn delete_long_term_memory_item_async(
        self: Arc<Self>,
        owner_key_id: String,
        item_id: String,
    ) -> anyhow::Result<bool> {
        tokio::task::spawn_blocking(move || {
            self.delete_long_term_memory_item(&owner_key_id, &item_id)
        })
        .await
        .map_err(|error| anyhow::anyhow!("memory item deletion task failed: {error}"))?
    }

    async fn delete_all_long_term_memory_items_async(
        self: Arc<Self>,
        owner_key_id: String,
    ) -> anyhow::Result<usize> {
        tokio::task::spawn_blocking(move || self.delete_all_long_term_memory_items(&owner_key_id))
            .await
            .map_err(|error| anyhow::anyhow!("memory bulk deletion task failed: {error}"))?
    }

    async fn retrieve_long_term_memory_items_async(
        self: Arc<Self>,
        owner_key_id: String,
        limit: usize,
    ) -> anyhow::Result<Vec<LongTermMemoryItem>> {
        tokio::task::spawn_blocking(move || {
            self.retrieve_long_term_memory_items(&owner_key_id, limit)
        })
        .await
        .map_err(|error| anyhow::anyhow!("memory retrieval task failed: {error}"))?
    }
}

#[cfg(test)]
#[allow(dead_code, unused_imports)]
mod async_long_term_memory_store_tests {
    use super::{LongTermMemoryStore, UnifiedMemory};
    use std::sync::Arc;

    #[tokio::test]
    async fn async_store_methods_preserve_opt_in_and_owner_isolation() {
        let store = Arc::new(UnifiedMemory::new(8000));
        assert!(!store
            .clone()
            .long_term_memory_enabled_async("owner-a".into())
            .await
            .unwrap());

        store
            .clone()
            .set_long_term_memory_enabled_async("owner-a".into(), true)
            .await
            .unwrap();
        store
            .clone()
            .save_long_term_memory_item_async(
                "owner-a".into(),
                "timezone".into(),
                "America/New_York".into(),
                None,
                0.9,
                None,
            )
            .await
            .unwrap();

        let (enabled, items) = store
            .clone()
            .long_term_memory_snapshot_async("owner-a".into())
            .await
            .unwrap();
        assert!(enabled);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].value, "America/New_York");

        let (other_enabled, other_items) = store
            .clone()
            .long_term_memory_snapshot_async("owner-b".into())
            .await
            .unwrap();
        assert!(!other_enabled);
        assert!(other_items.is_empty());
        assert!(store
            .clone()
            .retrieve_long_term_memory_items_async("owner-b".into(), 20)
            .await
            .unwrap()
            .is_empty());

        let id = items[0].id.clone();
        assert!(!store
            .clone()
            .delete_long_term_memory_item_async("owner-b".into(), id.clone())
            .await
            .unwrap());
        assert!(store
            .clone()
            .delete_long_term_memory_item_async("owner-a".into(), id)
            .await
            .unwrap());

        store
            .clone()
            .save_long_term_memory_item_async(
                "owner-a".into(),
                "timezone".into(),
                "Europe/London".into(),
                None,
                0.8,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .clone()
                .delete_all_long_term_memory_items_async("owner-a".into())
                .await
                .unwrap(),
            1
        );
        assert!(store
            .clone()
            .long_term_memory_snapshot_async("owner-a".into())
            .await
            .unwrap()
            .1
            .is_empty());
    }
}

#[cfg(test)]
#[path = "memory/tests.rs"]
mod tests;

/// Persisted provider-side thread identity and the last synchronized gateway message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderThread {
    pub conversation_id: String,
    pub provider: String,
    pub thread_url: String,
    pub synced_through_message_id: Option<String>,
    pub model: Option<String>,
    pub updated_at: i64,
}

/// Metadata returned by the paged conversation listing endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationSummary {
    pub id: String,
    pub provider: Option<String>,
    pub message_count: usize,
}

#[cfg(test)]
mod retrieval_ranking_tests {
    use super::{sqlite, UnifiedMemory};
    use std::sync::Mutex;

    fn memory() -> UnifiedMemory {
        UnifiedMemory {
            max_tokens: 8000,
            connection: Mutex::new(
                sqlite::open(None, None).expect("in-memory SQLite should initialize"),
            ),
            work: super::StoreWorkCounters::default(),
        }
    }

    #[test]
    fn long_term_memory_retrieval_uses_stable_confidence_time_and_id_ordering() {
        let memory = memory();
        memory
            .set_long_term_memory_enabled("ranking-owner", true)
            .unwrap();
        let low = memory
            .save_long_term_memory_item("ranking-owner", "low-confidence", "low", None, 0.1, None)
            .unwrap();
        let high_old = memory
            .save_long_term_memory_item("ranking-owner", "high-old", "older", None, 0.9, None)
            .unwrap();
        let high_new = memory
            .save_long_term_memory_item("ranking-owner", "high-new", "newer A", None, 0.9, None)
            .unwrap();
        let high_tie = memory
            .save_long_term_memory_item("ranking-owner", "high-tie", "newer B", None, 0.9, None)
            .unwrap();

        {
            let connection = memory.lock().unwrap();
            for (key, timestamp) in [
                ("low-confidence", 300_i64),
                ("high-old", 100_i64),
                ("high-new", 200_i64),
                ("high-tie", 200_i64),
            ] {
                connection
                    .execute(
                        "UPDATE memory_items SET updated_at=?1 WHERE owner_key_id=?2 AND memory_key=?3",
                        rusqlite::params![timestamp, "ranking-owner", key],
                    )
                    .unwrap();
            }
        }

        let retrieved = memory
            .retrieve_long_term_memory_items("ranking-owner", 20)
            .unwrap();
        let mut tied = [
            (high_new.id.clone(), high_new.memory_key.clone()),
            (high_tie.id.clone(), high_tie.memory_key.clone()),
        ];
        tied.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(retrieved.len(), 4);
        assert_eq!(retrieved[0].memory_key, tied[0].1);
        assert_eq!(retrieved[1].memory_key, tied[1].1);
        assert_eq!(retrieved[2].id, high_old.id);
        assert_eq!(retrieved[3].id, low.id);
    }

    #[test]
    fn long_term_memory_disabled_expired_and_deleted_items_never_retrieve() {
        let memory = memory();

        assert!(
            memory
                .save_long_term_memory_item(
                    "memory-owner",
                    "preference",
                    "must not persist while disabled",
                    None,
                    0.9,
                    None,
                )
                .is_err(),
            "saving personal memory must require explicit opt-in"
        );
        assert!(memory
            .retrieve_long_term_memory_items("memory-owner", 20)
            .unwrap()
            .is_empty());

        memory
            .set_long_term_memory_enabled("memory-owner", true)
            .unwrap();
        for source_id in ["source-old", "source-current"] {
            memory
                .store_turn_for_owner_with_tab_id(
                    "memory-owner",
                    source_id.to_owned(),
                    vec![super::ChatMessage {
                        role: "user".to_owned(),
                        content: "source prompt".to_owned(),
                    }],
                    super::ChatMessage {
                        role: "assistant".to_owned(),
                        content: "source answer".to_owned(),
                    },
                    "chatgpt".to_owned(),
                    None,
                )
                .unwrap();
        }

        let expired_at = super::unix_timestamp().saturating_sub(1);
        let expired = memory
            .save_long_term_memory_item(
                "memory-owner",
                "expired",
                "stale value",
                Some("source-old"),
                1.0,
                Some(expired_at),
            )
            .unwrap();
        let active = memory
            .save_long_term_memory_item(
                "memory-owner",
                "active",
                "current value",
                Some("source-current"),
                0.8,
                None,
            )
            .unwrap();

        let retrieved = memory
            .retrieve_long_term_memory_items("memory-owner", 20)
            .unwrap();
        assert_eq!(retrieved.len(), 1);
        assert_eq!(retrieved[0].id, active.id);
        assert_ne!(retrieved[0].id, expired.id);

        assert!(memory
            .delete_long_term_memory_item("memory-owner", &active.id)
            .unwrap());
        assert!(memory
            .retrieve_long_term_memory_items("memory-owner", 20)
            .unwrap()
            .is_empty());
        assert!(!memory
            .delete_long_term_memory_item("another-owner", &expired.id)
            .unwrap());
    }
}

#[cfg(test)]
mod provider_thread_map_isolation_tests {
    use super::{ChatMessage, ProviderThread, UnifiedMemory};

    fn persist_conversation(memory: &UnifiedMemory, id: &str, owner: &str) {
        memory
            .store_turn_for_owner_with_tab_id(
                owner,
                id.to_owned(),
                vec![ChatMessage {
                    role: "user".to_owned(),
                    content: format!("question for {id}"),
                }],
                ChatMessage {
                    role: "assistant".to_owned(),
                    content: format!("answer for {id}"),
                },
                "chatgpt".to_owned(),
                None,
            )
            .expect("conversation turn should persist");
    }

    fn thread(conversation_id: &str, provider: &str, url: &str, marker: &str) -> ProviderThread {
        ProviderThread {
            conversation_id: conversation_id.to_owned(),
            provider: provider.to_owned(),
            thread_url: url.to_owned(),
            synced_through_message_id: Some(marker.to_owned()),
            model: Some("test-model".to_owned()),
            updated_at: 1,
        }
    }

    fn identity(memory: &UnifiedMemory, id: &str) -> super::ConversationIdentity {
        super::read_identity(&memory.lock().unwrap(), id).unwrap()
    }

    #[tokio::test]
    async fn stale_admission_cannot_consume_republished_identical_delta_marker() {
        use super::ChatConversationStore;

        let memory = std::sync::Arc::new(UnifiedMemory::new(8000));
        persist_conversation(&memory, "conversation-a", "owner-a");
        let a = thread(
            "conversation-a",
            "chatgpt",
            "https://chatgpt.com/c/a",
            &super::transcript_marker(
                &memory
                    .conversation_messages_for_owner("owner-a", "conversation-a")
                    .unwrap(),
            ),
        );
        memory
            .upsert_provider_thread_for_owner("owner-a", &a)
            .unwrap();
        let original = identity(&memory, "conversation-a");

        // A newer generation can retain identical mapping fields.
        memory.lock().unwrap().execute(
            "UPDATE conversation_identities SET generation = generation + 1 WHERE conversation_id = ?1",
            ["conversation-a"],
        ).unwrap();
        assert!(!memory
            .clone()
            .claim_provider_thread_sync_async("owner-a".to_owned(), a.clone(), original.clone())
            .await
            .unwrap());
        let newer = identity(&memory, "conversation-a");
        assert_ne!(original.generation, newer.generation);
        assert_eq!(original.incarnation, newer.incarnation);
        assert_eq!(
            memory
                .get_provider_thread_for_owner("owner-a", "conversation-a", "chatgpt")
                .unwrap(),
            Some(a.clone())
        );

        // Recreate identical transcript and mapping; generation may repeat.
        assert!(memory
            .delete_conversation_for_owner("owner-a", "conversation-a")
            .unwrap());
        persist_conversation(&memory, "conversation-a", "owner-a");
        memory
            .upsert_provider_thread_for_owner("owner-a", &a)
            .unwrap();
        let recreated = identity(&memory, "conversation-a");
        assert_eq!(original.generation, recreated.generation);
        assert_ne!(original.incarnation, recreated.incarnation);
        assert!(!memory
            .clone()
            .claim_provider_thread_sync_async("owner-a".to_owned(), a.clone(), original)
            .await
            .unwrap());
        assert_eq!(
            memory
                .get_provider_thread_for_owner("owner-a", "conversation-a", "chatgpt")
                .unwrap(),
            Some(a.clone())
        );
        assert!(memory
            .clone()
            .claim_provider_thread_sync_async("owner-a".to_owned(), a.clone(), recreated.clone())
            .await
            .unwrap());
        assert!(!memory
            .claim_provider_thread_sync("owner-a", &a, &recreated)
            .unwrap());
    }

    #[tokio::test]
    async fn claiming_delta_consumes_only_exact_owned_thread_marker() {
        use super::ChatConversationStore;

        let memory = std::sync::Arc::new(UnifiedMemory::new(8000));
        persist_conversation(&memory, "conversation-a", "owner-a");
        persist_conversation(&memory, "conversation-b", "owner-a");
        let a = thread(
            "conversation-a",
            "chatgpt",
            "https://chatgpt.com/c/a",
            &super::transcript_marker(
                &memory
                    .conversation_messages_for_owner("owner-a", "conversation-a")
                    .unwrap(),
            ),
        );
        let b = thread(
            "conversation-b",
            "chatgpt",
            "https://chatgpt.com/c/b",
            "marker-b",
        );
        let other = thread(
            "conversation-a",
            "claude",
            "https://claude.ai/chat/a",
            "marker-other",
        );
        for entry in [&a, &b, &other] {
            memory
                .upsert_provider_thread_for_owner("owner-a", entry)
                .unwrap();
        }
        let admission = identity(&memory, "conversation-a");
        let mut stale = a.clone();
        stale.synced_through_message_id = Some("stale".to_owned());
        assert!(!memory
            .claim_provider_thread_sync("owner-a", &stale, &admission)
            .unwrap());
        assert!(!memory
            .claim_provider_thread_sync("owner-b", &a, &admission)
            .unwrap());
        assert!(memory
            .clone()
            .claim_provider_thread_sync_async("owner-a".to_owned(), a.clone(), admission.clone())
            .await
            .unwrap());
        assert!(!memory
            .claim_provider_thread_sync("owner-a", &a, &admission)
            .unwrap());
        let invalidated = memory
            .get_provider_thread_for_owner("owner-a", "conversation-a", "chatgpt")
            .unwrap()
            .unwrap();
        assert_eq!(invalidated.thread_url, a.thread_url);
        assert!(invalidated.synced_through_message_id.is_none());
        for entry in [&b, &other] {
            assert_eq!(
                memory
                    .get_provider_thread_for_owner(
                        "owner-a",
                        &entry.conversation_id,
                        &entry.provider,
                    )
                    .unwrap()
                    .as_ref(),
                Some(entry)
            );
        }
    }

    #[test]
    fn claim_revalidates_canonical_bytes_and_consumed_mapping() {
        for scenario in [
            "normal",
            "edit",
            "transcript-trigger",
            "mapping-trigger",
            "corrupt",
        ] {
            let memory = UnifiedMemory::new(8000);
            let id = "conversation-a";
            let owner = "owner-a";
            persist_conversation(&memory, id, owner);
            let history = memory.conversation_messages_for_owner(owner, id).unwrap();
            let admission = identity(&memory, id);
            let expected = thread(
                id,
                "chatgpt",
                "https://chatgpt.com/c/a",
                &super::transcript_marker(&history),
            );
            memory
                .upsert_provider_thread_for_owner(owner, &expected)
                .unwrap();
            {
                let db = memory.lock().unwrap();
                match scenario {
                    "edit" => {
                        db.execute(
                            "UPDATE messages SET content='edited' WHERE conversation_id=?1 AND position=0",
                            [id],
                        )
                        .unwrap();
                    }
                    "corrupt" => {
                        db.execute(
                            "UPDATE messages SET content=x'80' WHERE conversation_id=?1 AND position=0",
                            [id],
                        )
                        .unwrap();
                    }
                    "transcript-trigger" => {
                        db.execute_batch(
                            "CREATE TRIGGER claim_mutation AFTER UPDATE ON provider_threads
                             WHEN NEW.synced_through_message_id IS NULL
                             BEGIN
                                 UPDATE messages SET content='mutated'
                                 WHERE conversation_id=NEW.conversation_id AND position=0;
                             END;",
                        )
                        .unwrap();
                    }
                    "mapping-trigger" => {
                        db.execute_batch(
                            "CREATE TRIGGER claim_mutation AFTER UPDATE ON provider_threads
                             WHEN NEW.synced_through_message_id IS NULL
                             BEGIN
                                 UPDATE provider_threads SET thread_url='https://chatgpt.com/c/other'
                                 WHERE conversation_id=NEW.conversation_id AND provider=NEW.provider;
                             END;",
                        )
                        .unwrap();
                    }
                    _ => {}
                }
            }
            let result = memory.claim_provider_thread_sync(owner, &expected, &admission);
            if scenario == "corrupt" {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), scenario == "normal");
            }
            let mut actual = expected.clone();
            if scenario == "normal" {
                actual.synced_through_message_id = None;
                assert!(!memory
                    .claim_provider_thread_sync(owner, &expected, &admission)
                    .unwrap());
            }
            assert_eq!(
                memory
                    .get_provider_thread_for_owner(owner, id, "chatgpt")
                    .unwrap(),
                Some(actual)
            );
            assert_eq!(identity(&memory, id), admission);
            if scenario != "edit" && scenario != "corrupt" {
                assert_eq!(
                    memory.conversation_messages_for_owner(owner, id).unwrap(),
                    history
                );
            }
        }
    }

    #[tokio::test]
    async fn stale_cross_provider_snapshot_cannot_certify_combined_history() {
        use super::ChatConversationStore;

        use super::{transcript_marker, SnapshotTurn};

        let memory = std::sync::Arc::new(UnifiedMemory::new(8000));
        persist_conversation(&memory, "conversation-a", "owner-a");
        let history = memory
            .conversation_messages_for_owner("owner-a", "conversation-a")
            .unwrap();
        let snapshot = transcript_marker(&history);
        let identity = memory
            .clone()
            .build_context_snapshot_async(
                "owner-a".to_owned(),
                Some("conversation-a".to_owned()),
                Vec::new(),
                8000,
            )
            .await
            .unwrap()
            .identity;
        let old_mapping = thread(
            "conversation-a",
            "claude",
            "https://claude.ai/chat/a",
            &snapshot,
        );
        memory
            .upsert_provider_thread_for_owner("owner-a", &old_mapping)
            .unwrap();

        // Both attempts took the same snapshot; force completion order
        // without timing-dependent sleeps or real provider calls.
        let turn = |provider: &str, label: &str| SnapshotTurn {
            owner_key_id: "owner-a".to_owned(),
            conversation_id: "conversation-a".to_owned(),
            user_msgs: vec![ChatMessage {
                role: "user".to_owned(),
                content: format!("question {label}"),
            }],
            assistant_msg: ChatMessage {
                role: "assistant".to_owned(),
                content: format!("answer {label}"),
            },
            provider: provider.to_owned(),
            expected_marker: snapshot.clone(),
            expected_identity: identity.clone(),
        };
        let first = memory
            .clone()
            .persist_turn_from_snapshot(turn("chatgpt", "A"))
            .await
            .unwrap();
        let after_first = memory
            .conversation_messages_for_owner("owner-a", "conversation-a")
            .unwrap();
        assert_eq!(first.unwrap().marker(), transcript_marker(&after_first));
        let second = memory
            .clone()
            .persist_turn_from_snapshot(turn("claude", "B"))
            .await
            .unwrap();
        assert!(second.is_none());
        let combined = memory
            .conversation_messages_for_owner("owner-a", "conversation-a")
            .unwrap();
        assert_eq!(combined.len(), 6);
        assert_eq!(&combined[..4], after_first.as_slice());
        assert_eq!(combined[5].content, "answer B");
        let invalidated = memory
            .get_provider_thread_for_owner("owner-a", "conversation-a", "claude")
            .unwrap()
            .unwrap();
        assert_eq!(invalidated.thread_url, old_mapping.thread_url);
        assert!(invalidated.synced_through_message_id.is_none());
    }

    #[tokio::test]
    async fn stale_incarnation_cannot_resurrect_or_modify_recreated_conversation() {
        use super::ChatConversationStore;

        use super::{transcript_marker, SnapshotTurn};

        for recreate in [false, true] {
            let memory = std::sync::Arc::new(UnifiedMemory::new(8000));
            persist_conversation(&memory, "conversation-a", "owner-a");
            let snapshot = memory
                .clone()
                .build_context_snapshot_async(
                    "owner-a".to_owned(),
                    Some("conversation-a".to_owned()),
                    Vec::new(),
                    8000,
                )
                .await
                .unwrap();
            assert!(memory
                .delete_conversation_for_owner("owner-a", "conversation-a")
                .unwrap());
            if recreate {
                persist_conversation(&memory, "conversation-a", "owner-a");
            }
            let turn = SnapshotTurn {
                owner_key_id: "owner-a".to_owned(),
                conversation_id: "conversation-a".to_owned(),
                user_msgs: vec![ChatMessage {
                    role: "user".to_owned(),
                    content: "stale request".to_owned(),
                }],
                assistant_msg: ChatMessage {
                    role: "assistant".to_owned(),
                    content: "stale answer".to_owned(),
                },
                provider: "chatgpt".to_owned(),
                expected_marker: transcript_marker(&snapshot.context.3),
                expected_identity: snapshot.identity,
            };
            assert!(memory
                .clone()
                .persist_turn_from_snapshot(turn)
                .await
                .is_err());
            let history = memory
                .conversation_messages_for_owner("owner-a", "conversation-a")
                .unwrap();
            if recreate {
                assert_eq!(history, snapshot.context.3);
            } else {
                assert!(history.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn delayed_mapping_publication_cannot_overwrite_current_mapping() {
        use super::ChatConversationStore;

        use super::{transcript_marker, SnapshotTurn};

        let memory = std::sync::Arc::new(UnifiedMemory::new(8000));
        let commit = |label: &'static str| {
            let memory = memory.clone();
            async move {
                let snapshot = memory
                    .clone()
                    .build_context_snapshot_async(
                        "owner-a".to_owned(),
                        Some("conversation-a".to_owned()),
                        Vec::new(),
                        8000,
                    )
                    .await
                    .unwrap();
                memory
                    .persist_turn_from_snapshot(SnapshotTurn {
                        owner_key_id: "owner-a".to_owned(),
                        conversation_id: "conversation-a".to_owned(),
                        user_msgs: vec![ChatMessage {
                            role: "user".to_owned(),
                            content: format!("question {label}"),
                        }],
                        assistant_msg: ChatMessage {
                            role: "assistant".to_owned(),
                            content: format!("answer {label}"),
                        },
                        provider: "chatgpt".to_owned(),
                        expected_marker: transcript_marker(&snapshot.context.3),
                        expected_identity: snapshot.identity,
                    })
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let first = commit("A").await;
        let old = thread(
            "conversation-a",
            "chatgpt",
            "https://chatgpt.com/c/old",
            first.marker(),
        );
        assert!(memory
            .clone()
            .publish_provider_thread_if_current_async(
                "owner-a".to_owned(),
                old.clone(),
                first.clone(),
            )
            .await
            .unwrap());
        let second = commit("B").await;
        let current = thread(
            "conversation-a",
            "chatgpt",
            "https://chatgpt.com/c/current",
            second.marker(),
        );
        assert!(memory
            .clone()
            .publish_provider_thread_if_current_async(
                "owner-a".to_owned(),
                current.clone(),
                second.clone(),
            )
            .await
            .unwrap());
        assert!(!memory
            .clone()
            .publish_provider_thread_if_current_async("owner-a".to_owned(), old, first)
            .await
            .unwrap());
        assert!(!memory
            .clone()
            .publish_provider_thread_if_current_async(
                "owner-b".to_owned(),
                current.clone(),
                second.clone(),
            )
            .await
            .unwrap());
        assert_eq!(
            memory
                .get_provider_thread_for_owner("owner-a", "conversation-a", "chatgpt")
                .unwrap(),
            Some(current.clone())
        );

        // Recreate identical content and generation; only incarnation differs.
        assert!(memory
            .delete_conversation_for_owner("owner-a", "conversation-a")
            .unwrap());
        commit("A").await;
        let recreated = commit("B").await;
        assert_eq!(second.marker(), recreated.marker());
        assert_eq!(second.identity.generation, recreated.identity.generation);
        assert_ne!(second.identity.incarnation, recreated.identity.incarnation);
        assert!(
            !memory
                .clone()
                .publish_provider_thread_if_current_async(
                    "owner-a".to_owned(),
                    current.clone(),
                    second,
                )
                .await
                .unwrap()
        );
        assert!(memory
            .get_provider_thread_for_owner("owner-a", "conversation-a", "chatgpt")
            .unwrap()
            .is_none());
        assert!(memory
            .clone()
            .publish_provider_thread_if_current_async("owner-a".to_owned(), current, recreated)
            .await
            .unwrap());
    }

    #[test]
    fn publication_revalidates_canonical_bytes_and_actual_mapping() {
        use super::TurnWrite;

        for scenario in ["normal", "edit", "transcript-trigger", "mapping-trigger"] {
            for existing_mapping in [false, true] {
                let memory = UnifiedMemory::new(8000);
                let id = "conversation-a";
                let owner = "owner-a";
                persist_conversation(&memory, id, owner);
                let mut prior = thread(id, "chatgpt", "https://chatgpt.com/c/prior", "old");
                prior.synced_through_message_id = None;
                if existing_mapping {
                    memory
                        .upsert_provider_thread_for_owner(owner, &prior)
                        .unwrap();
                }
                let receipt = memory
                    .store_turn_for_owner_with_tab_id_internal(TurnWrite {
                        owner_key_id: owner,
                        conversation_id: id.into(),
                        user_msgs: vec![ChatMessage {
                            role: "user".into(),
                            content: "new question".into(),
                        }],
                        assistant_msg: ChatMessage {
                            role: "assistant".into(),
                            content: "new answer".into(),
                        },
                        provider: "chatgpt".into(),
                        tab_id: None,
                        compute_marker: true,
                        expected_marker: None,
                        expected_identity: None,
                    })
                    .unwrap()
                    .unwrap();
                let candidate =
                    thread(id, "chatgpt", "https://chatgpt.com/c/new", receipt.marker());
                {
                    let db = memory.lock().unwrap();
                    let operation = if existing_mapping { "UPDATE" } else { "INSERT" };
                    match scenario {
                        "edit" => {
                            db.execute(
                                "UPDATE messages SET content='changed' WHERE conversation_id=?1 AND position=0",
                                [id],
                            )
                            .unwrap();
                        }
                        "transcript-trigger" => {
                            db.execute_batch(&format!(
                                "CREATE TRIGGER publish_mutation AFTER {operation} ON provider_threads
                                 BEGIN
                                     UPDATE messages SET content='changed'
                                     WHERE conversation_id=NEW.conversation_id AND position=0;
                                 END;"
                            ))
                            .unwrap();
                        }
                        "mapping-trigger" => {
                            db.execute_batch(&format!(
                                "CREATE TRIGGER publish_mutation AFTER {operation} ON provider_threads
                                 WHEN NEW.thread_url='https://chatgpt.com/c/new'
                                 BEGIN
                                     UPDATE provider_threads SET thread_url='https://chatgpt.com/c/wrong'
                                     WHERE conversation_id=NEW.conversation_id AND provider=NEW.provider;
                                 END;"
                            ))
                            .unwrap();
                        }
                        _ => {}
                    }
                }
                assert_eq!(identity(&memory, id), receipt.identity);
                let before = memory.conversation_messages_for_owner(owner, id).unwrap();
                assert_eq!(
                    memory
                        .publish_provider_thread_if_current(owner, &candidate, &receipt)
                        .unwrap(),
                    scenario == "normal"
                );
                let expected = if scenario == "normal" {
                    Some(candidate)
                } else if existing_mapping {
                    Some(prior)
                } else {
                    None
                };
                assert_eq!(
                    memory
                        .get_provider_thread_for_owner(owner, id, "chatgpt")
                        .unwrap(),
                    expected
                );
                assert_eq!(
                    memory.conversation_messages_for_owner(owner, id).unwrap(),
                    before
                );
                assert_eq!(identity(&memory, id), receipt.identity);
            }
        }
    }

    #[tokio::test]
    async fn external_mapping_import_invalidates_pending_snapshots_and_receipts() {
        use super::ChatConversationStore;

        use super::{transcript_marker, SnapshotTurn};

        for import_before_commit in [true, false] {
            let memory = std::sync::Arc::new(UnifiedMemory::new(8000));
            persist_conversation(&memory, "conversation-a", "owner-a");
            let snapshot = memory
                .clone()
                .build_context_snapshot_async(
                    "owner-a".to_owned(),
                    Some("conversation-a".to_owned()),
                    Vec::new(),
                    8000,
                )
                .await
                .unwrap();
            let imported = thread(
                "conversation-a",
                "chatgpt",
                "https://chatgpt.com/c/imported",
                "untrusted-marker",
            );
            assert!(memory
                .clone()
                .import_provider_thread_async("owner-b".to_owned(), imported.clone())
                .await
                .is_err());
            if import_before_commit {
                memory
                    .clone()
                    .import_provider_thread_async("owner-a".to_owned(), imported.clone())
                    .await
                    .unwrap();
            }
            let receipt = memory
                .clone()
                .persist_turn_from_snapshot(SnapshotTurn {
                    owner_key_id: "owner-a".to_owned(),
                    conversation_id: "conversation-a".to_owned(),
                    user_msgs: vec![ChatMessage {
                        role: "user".to_owned(),
                        content: "question after snapshot".to_owned(),
                    }],
                    assistant_msg: ChatMessage {
                        role: "assistant".to_owned(),
                        content: "canonical answer".to_owned(),
                    },
                    provider: "chatgpt".to_owned(),
                    expected_marker: transcript_marker(&snapshot.context.3),
                    expected_identity: snapshot.identity,
                })
                .await
                .unwrap();
            if import_before_commit {
                assert!(receipt.is_none());
            } else {
                let receipt = receipt.unwrap();
                memory
                    .clone()
                    .import_provider_thread_async("owner-a".to_owned(), imported.clone())
                    .await
                    .unwrap();
                let stale = thread(
                    "conversation-a",
                    "chatgpt",
                    "https://chatgpt.com/c/stale",
                    receipt.marker(),
                );
                assert!(!memory
                    .clone()
                    .publish_provider_thread_if_current_async("owner-a".to_owned(), stale, receipt)
                    .await
                    .unwrap());
            }
            let stored = memory
                .get_provider_thread_for_owner("owner-a", "conversation-a", "chatgpt")
                .unwrap()
                .unwrap();
            assert_eq!(stored.thread_url, imported.thread_url);
            assert!(stored.synced_through_message_id.is_none());
            let history = memory
                .conversation_messages_for_owner("owner-a", "conversation-a")
                .unwrap();
            assert_eq!(&history[..2], snapshot.context.3.as_slice());
            assert_eq!(history.len(), 4);
            assert_eq!(history[3].content, "canonical answer");
        }
    }

    #[tokio::test]
    async fn consumed_delta_marker_stays_invalidated_after_database_reopen() {
        use super::ChatConversationStore;

        struct TestDirectory(std::path::PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = TestDirectory(
            std::env::temp_dir().join(format!("gateway-delta-restart-{}", uuid::Uuid::new_v4())),
        );
        std::fs::create_dir(&dir.0).unwrap();
        let path = dir.0.join("memory.sqlite3");
        let memory =
            std::sync::Arc::new(UnifiedMemory::open_path_for_test(&path, None, 8000).unwrap());
        persist_conversation(&memory, "conversation-a", "owner-a");
        let a = thread(
            "conversation-a",
            "chatgpt",
            "https://chatgpt.com/c/a",
            &super::transcript_marker(
                &memory
                    .conversation_messages_for_owner("owner-a", "conversation-a")
                    .unwrap(),
            ),
        );
        memory
            .upsert_provider_thread_for_owner("owner-a", &a)
            .unwrap();
        let history = memory
            .conversation_messages_for_owner("owner-a", "conversation-a")
            .unwrap();
        let admission = identity(&memory, "conversation-a");
        assert!(memory
            .clone()
            .claim_provider_thread_sync_async("owner-a".to_owned(), a.clone(), admission.clone())
            .await
            .unwrap());
        drop(memory);

        let restored = UnifiedMemory::open_path_for_test(&path, None, 8000).unwrap();
        let mapping = restored
            .get_provider_thread_for_owner("owner-a", "conversation-a", "chatgpt")
            .unwrap()
            .unwrap();
        assert_eq!(mapping.thread_url, a.thread_url);
        assert!(mapping.synced_through_message_id.is_none());
        assert!(!restored
            .claim_provider_thread_sync("owner-a", &a, &admission)
            .unwrap());
        assert_eq!(
            restored
                .conversation_messages_for_owner("owner-a", "conversation-a")
                .unwrap(),
            history
        );
    }

    #[test]
    fn interleaved_conversations_and_provider_switch_keep_independent_thread_markers() {
        let memory = UnifiedMemory::new(8000);
        persist_conversation(&memory, "conversation-a", "owner-a");
        persist_conversation(&memory, "conversation-b", "owner-a");

        memory
            .upsert_provider_thread_for_owner(
                "owner-a",
                &thread(
                    "conversation-a",
                    "chatgpt",
                    "https://chatgpt.com/c/a",
                    "marker-a1",
                ),
            )
            .unwrap();
        memory
            .upsert_provider_thread_for_owner(
                "owner-a",
                &thread(
                    "conversation-b",
                    "chatgpt",
                    "https://chatgpt.com/c/b",
                    "marker-b1",
                ),
            )
            .unwrap();
        memory
            .upsert_provider_thread_for_owner(
                "owner-a",
                &thread(
                    "conversation-a",
                    "claude",
                    "https://claude.ai/chat/a",
                    "marker-a-claude",
                ),
            )
            .unwrap();

        memory
            .upsert_provider_thread_for_owner(
                "owner-a",
                &thread(
                    "conversation-a",
                    "chatgpt",
                    "https://chatgpt.com/c/a",
                    "marker-a2",
                ),
            )
            .unwrap();

        assert_eq!(
            memory
                .get_provider_thread_for_owner("owner-a", "conversation-a", "chatgpt")
                .unwrap()
                .unwrap()
                .synced_through_message_id
                .as_deref(),
            Some("marker-a2")
        );
        assert_eq!(
            memory
                .get_provider_thread_for_owner("owner-a", "conversation-b", "chatgpt")
                .unwrap()
                .unwrap()
                .synced_through_message_id
                .as_deref(),
            Some("marker-b1")
        );
        assert_eq!(
            memory
                .get_provider_thread_for_owner("owner-a", "conversation-a", "claude")
                .unwrap()
                .unwrap()
                .synced_through_message_id
                .as_deref(),
            Some("marker-a-claude")
        );
        assert!(memory
            .get_provider_thread_for_owner("owner-b", "conversation-a", "chatgpt")
            .unwrap()
            .is_none());
    }
}
