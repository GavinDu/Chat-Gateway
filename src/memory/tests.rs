// Helpers are shared by several test targets; not every target exercises each fixture helper.
#![allow(dead_code)]

use super::*;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Barrier},
    thread,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("gateway-sqlite-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn db(&self) -> PathBuf {
        self.0.join("conversations.sqlite3")
    }

    fn json(&self) -> PathBuf {
        self.0.join("conversations.json")
    }

    fn open(&self) -> UnifiedMemory {
        open(&self.db(), Some(&self.json())).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open(path: &Path, legacy: Option<&Path>) -> anyhow::Result<UnifiedMemory> {
    UnifiedMemory::open_path_for_test(path, legacy, 8000)
}

// Test-only compatibility helpers keep older fixture assertions readable while
// the production ConversationStore contract exposes one canonical snapshot API.
#[async_trait::async_trait]
trait LegacyConversationReadTestExt {
    async fn read_transcript(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Vec<ChatMessage>>;

    async fn read_history(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        max_messages: usize,
    ) -> anyhow::Result<Vec<ChatMessage>>;
}

#[async_trait::async_trait]
impl<T: ConversationStore + ?Sized> LegacyConversationReadTestExt for T {
    async fn read_transcript(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Vec<ChatMessage>> {
        let (_, _, _, transcript) = self
            .build_context_with_transcript(
                owner_key_id,
                Some(conversation_id),
                Vec::new(),
                usize::MAX,
            )
            .await?;
        Ok(transcript)
    }

    async fn read_history(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        max_messages: usize,
    ) -> anyhow::Result<Vec<ChatMessage>> {
        let mut transcript = self.read_transcript(owner_key_id, conversation_id).await?;
        if transcript.len() > max_messages {
            transcript.drain(..transcript.len() - max_messages);
        }
        Ok(transcript)
    }
}

fn m(role: &str, content: &str) -> ChatMessage {
    ChatMessage {
        role: role.into(),
        content: content.into(),
    }
}

fn store(memory: &UnifiedMemory, id: &str, text: &str) {
    memory
        .store_turn(
            id.into(),
            vec![m("user", text)],
            m("assistant", &format!("answer {text}")),
            "chatgpt".into(),
            format!("tab-{text}"),
        )
        .unwrap();
}

#[test]
fn fingerprint_backfill_batches_fence_identity_and_repair_invalidated_rows() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    let id = "backfill";
    let mut conversation = Conversation {
        id: id.into(),
        messages: (0..260)
            .map(|i| m("user", &format!("中文 🦀 {i}")))
            .collect(),
        provider: None,
        tab_id: None,
    };
    {
        let mut db = memory.lock().unwrap();
        let tx = db.transaction().unwrap();
        sqlite::append(&tx, &conversation, 0).unwrap();
        tx.execute("DELETE FROM message_fingerprints", []).unwrap();
        tx.commit().unwrap();
    }
    let count = |memory: &UnifiedMemory| -> i64 {
        memory
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM message_fingerprints", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert!(memory
        .backfill_fingerprints_batch("other", id, None, 1)
        .is_err());
    assert!(memory
        .backfill_fingerprints_batch("local", id, None, 0)
        .is_err());
    let first = memory
        .backfill_fingerprints_batch("local", id, None, usize::MAX)
        .unwrap();
    assert_eq!(first.visited, 128);
    assert_eq!(count(&memory), 128);
    let cursor = first.next.unwrap();
    drop(memory);
    let memory = fixture.open();
    let other = fixture.open();
    // Direct edits invalidate earlier derived rows without turn generation.
    other
        .lock()
        .unwrap()
        .execute(
            "UPDATE messages SET content='changed' WHERE conversation_id=?1 AND position=0",
            [id],
        )
        .unwrap();
    let second = memory
        .backfill_fingerprints_batch("local", id, Some(cursor.clone()), 128)
        .unwrap();
    assert_eq!(second.visited, 128);
    let end = memory
        .backfill_fingerprints_batch("local", id, second.next, 128)
        .unwrap();
    assert_eq!(end.visited, 4);
    assert!(end.next.is_none());
    assert_eq!(count(&memory), 259, "end of scan is not coverage");
    memory
        .backfill_fingerprints_batch("local", id, None, 1)
        .unwrap();
    assert_eq!(count(&memory), 260);
    let digest: Vec<u8> = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT digest FROM message_fingerprints WHERE conversation_id=?1 AND position=0",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(digest, message_fingerprint(&m("user", "changed")));
    conversation.messages.push(m("assistant", "append"));
    {
        let mut db = other.lock().unwrap();
        let tx = db.transaction().unwrap();
        sqlite::append(&tx, &conversation, 260).unwrap();
        tx.commit().unwrap();
    }
    assert!(memory
        .backfill_fingerprints_batch("local", id, Some(cursor), 128)
        .is_err());
    let fresh = memory
        .backfill_fingerprints_batch("local", id, None, 1)
        .unwrap()
        .next
        .unwrap();
    {
        let mut db = other.lock().unwrap();
        let tx = db.transaction().unwrap();
        tx.execute("DELETE FROM conversations WHERE id=?1", [id])
            .unwrap();
        sqlite::append(&tx, &conversation, 0).unwrap();
        tx.commit().unwrap();
    }
    assert!(memory
        .backfill_fingerprints_batch("local", id, Some(fresh), 128)
        .is_err());
}

#[tokio::test]
async fn fingerprint_backfill_async_repairs_digest_and_rejects_wrong_cursor() {
    let memory = Arc::new(UnifiedMemory::new(8_000));
    store(&memory, "async-a", "seed");
    store(&memory, "async-b", "other");
    {
        let db = memory.lock().unwrap();
        db.execute(
            "UPDATE message_fingerprints SET digest=zeroblob(32)
             WHERE conversation_id='async-a' AND position=0",
            [],
        )
        .unwrap();
    }
    let first = memory
        .clone()
        .backfill_fingerprints_batch_async("local".into(), "async-a".into(), None, 1)
        .await
        .unwrap();
    assert_eq!(first.visited, 1);
    let cursor = first.next.unwrap();
    assert!(memory
        .clone()
        .backfill_fingerprints_batch_async(
            "local".into(),
            "async-b".into(),
            Some(cursor.clone()),
            1,
        )
        .await
        .is_err());
    let second = memory
        .clone()
        .backfill_fingerprints_batch_async("local".into(), "async-a".into(), Some(cursor), 1)
        .await
        .unwrap();
    assert_eq!(second.visited, 1);
    let end = memory
        .clone()
        .backfill_fingerprints_batch_async("local".into(), "async-a".into(), second.next, 1)
        .await
        .unwrap();
    assert_eq!(end.visited, 0);
    assert!(end.next.is_none());
    let digest: Vec<u8> = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT digest FROM message_fingerprints
             WHERE conversation_id='async-a' AND position=0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(digest, message_fingerprint(&m("user", "seed")));
}

#[test]
fn fingerprint_backfill_rolls_back_on_corrupt_row_or_gap() {
    let memory = UnifiedMemory::new(8_000);
    store(&memory, "backfill-corrupt", "seed");
    {
        let db = memory.lock().unwrap();
        db.execute("DELETE FROM message_fingerprints", []).unwrap();
        db.execute(
            "UPDATE messages SET content=x'80' WHERE conversation_id='backfill-corrupt' AND position=1",
            [],
        )
        .unwrap();
    }
    let count = || -> i64 {
        memory
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM message_fingerprints", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert!(memory
        .backfill_fingerprints_batch("local", "backfill-corrupt", None, 128)
        .is_err());
    assert_eq!(count(), 0);
    memory
        .lock()
        .unwrap()
        .execute(
            "UPDATE messages SET content='restored', position=2
             WHERE conversation_id='backfill-corrupt' AND position=1",
            [],
        )
        .unwrap();
    assert!(memory
        .backfill_fingerprints_batch("local", "backfill-corrupt", None, 128)
        .is_err());
    assert_eq!(count(), 0);
}

#[tokio::test]
async fn verified_fingerprint_window_async_checks_owner_and_exact_bytes() {
    let memory = Arc::new(UnifiedMemory::new(8_000));
    store(&memory, "verified-async", "中文 🦀");
    let window = memory
        .clone()
        .verified_fingerprint_window_async("local".into(), "verified-async".into(), 0, 1)
        .await
        .unwrap()
        .unwrap();
    let mut encoded = b"chat-gateway:message:v1\0".to_vec();
    encoded.extend_from_slice(&4u64.to_be_bytes());
    encoded.extend_from_slice(b"user");
    encoded.extend_from_slice(&11u64.to_be_bytes());
    encoded.extend_from_slice("中文 🦀".as_bytes());
    let expected: [u8; 32] = Sha256::digest(encoded).into();
    assert_eq!(window.keys, vec![expected]);
    assert!(memory
        .clone()
        .verified_fingerprint_window_async("other".into(), "verified-async".into(), 0, 1)
        .await
        .is_err());
    memory
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM message_fingerprints WHERE conversation_id='verified-async'",
            [],
        )
        .unwrap();
    assert!(memory
        .verified_fingerprint_window_async("local".into(), "verified-async".into(), 0, 1)
        .await
        .unwrap()
        .is_none());
}

#[test]
fn streaming_turn_commit_matches_legacy_transcript_marker_and_summary() {
    let memory = UnifiedMemory::new(8_000);
    let seed: Vec<_> = (0..40)
        .map(|i| {
            if i % 5 == 0 {
                m("user", " \t\n")
            } else {
                m("assistant", &format!("中文 🦀 {i} {}", "word ".repeat(60)))
            }
        })
        .collect();
    let mut cases = vec![
        (Vec::new(), Vec::new(), m("assistant", "empty")),
        (
            vec![m("user", "repeat")],
            vec![m("user", "repeat")],
            m("assistant", "answer"),
        ),
        (seed.clone(), seed[..3].to_vec(), seed[3].clone()),
        (seed.clone(), seed[37..39].to_vec(), seed[39].clone()),
        (seed.clone(), seed[38..].to_vec(), m("assistant", "suffix")),
        (seed.clone(), seed[..2].to_vec(), m("assistant", "prefix")),
        (
            seed.clone(),
            vec![seed[0].clone()],
            m("assistant", "repeat"),
        ),
    ];
    for size in [128, 129, 255, 256, 257] {
        cases.push((
            seed.clone(),
            (0..size).map(|i| m("user", &format!("new {i}"))).collect(),
            m("assistant", "boundary"),
        ));
    }
    for (index, (stored, incoming, assistant)) in cases.into_iter().enumerate() {
        let id = format!("streaming-commit-{index}");
        {
            let mut db = memory.lock().unwrap();
            let tx = db.transaction().unwrap();
            sqlite::append(
                &tx,
                &Conversation {
                    id: id.clone(),
                    messages: stored.clone(),
                    provider: None,
                    tab_id: None,
                },
                0,
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let identity_before = read_identity(&memory.lock().unwrap(), &id).unwrap();
        let mut completed = incoming.clone();
        completed.push(assistant.clone());
        let replay = !incoming.is_empty()
            && (stored.starts_with(&completed) || stored.ends_with(&completed));
        let mut expected = stored.clone();
        if !replay {
            expected.extend(messages_after_overlap(&stored, &incoming));
            expected.push(assistant.clone());
        }
        let before = memory.transcript_materialization_for_test();
        let incoming_count = incoming.len();
        let marker = memory
            .store_turn_for_owner_with_tab_id_and_marker(
                "local",
                id.clone(),
                incoming,
                assistant,
                "chatgpt".into(),
                None,
            )
            .unwrap();
        assert_eq!(
            marker,
            format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&expected).unwrap())
            )
        );
        assert_eq!(
            memory
                .conversation_messages_for_owner("local", &id)
                .unwrap(),
            expected
        );
        let after = memory.transcript_materialization_for_test();
        assert_eq!(
            after.turn_rows - before.turn_rows,
            if incoming_count > MAX_COMPACT_CHAT_MESSAGES {
                stored.len()
            } else {
                0
            }
        );
        let db = memory.lock().unwrap();
        let identity_after = read_identity(&db, &id).unwrap();
        assert_eq!(identity_after.incarnation, identity_before.incarnation);
        assert_eq!(identity_after.generation, identity_before.generation + 1);
        let summary: Option<(String, i64)> = db
            .query_row(
                "SELECT summary,covered_through_position FROM conversation_summaries
                 WHERE conversation_id=?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .unwrap();
        let expected_summary = if expected.len() >= 16 {
            let covered = expected.len() - 8;
            let text = extractive_rolling_summary(&expected[..covered], 1200);
            (!text.is_empty()).then_some((text, covered as i64))
        } else {
            None
        };
        assert_eq!(summary, expected_summary);
    }
}

#[test]
fn commit_receipt_rejects_valid_write_side_transcript_mutation() {
    for size in [1usize, 256, 257] {
        for position in ["0", "NEW.position"] {
            let memory = UnifiedMemory::new(8_000);
            let id = "receipt-byte-proof";
            store(&memory, id, "original");
            let original = memory.conversation(id).unwrap().unwrap();
            let identity = {
                let db = memory.lock().unwrap();
                db.execute_batch(&format!(
                    "CREATE TRIGGER mutate_receipt AFTER INSERT ON messages
                     WHEN NEW.content='candidate answer'
                     BEGIN
                         UPDATE messages SET content='different valid text'
                         WHERE conversation_id=NEW.conversation_id AND position={position};
                     END;"
                ))
                .unwrap();
                read_identity(&db, id).unwrap()
            };
            let incoming: Vec<_> = (0..size)
                .map(|index| m("user", &format!("next {index}")))
                .collect();
            let result = memory.store_turn_for_owner_with_tab_id_and_marker(
                "local",
                id.into(),
                incoming.clone(),
                m("assistant", "candidate answer"),
                "chatgpt".into(),
                None,
            );
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("persisted transcript differs from planned commit"));
            assert_eq!(memory.conversation(id).unwrap().unwrap(), original);
            {
                let db = memory.lock().unwrap();
                assert_eq!(read_identity(&db, id).unwrap(), identity);
                db.execute_batch("DROP TRIGGER mutate_receipt;").unwrap();
            }
            let marker = memory
                .store_turn_for_owner_with_tab_id_and_marker(
                    "local",
                    id.into(),
                    incoming,
                    m("assistant", "candidate answer"),
                    "chatgpt".into(),
                    None,
                )
                .unwrap();
            let persisted = memory.conversation(id).unwrap().unwrap();
            assert_eq!(marker, transcript_marker(&persisted.messages));
        }
    }
}

#[test]
fn streaming_turn_commit_rejects_corruption_outside_comparison_windows() {
    let memory = UnifiedMemory::new(8_000);
    let id = "streaming-corrupt";
    for i in 0..20 {
        store(&memory, id, &format!("seed {i}"));
    }
    let identity = {
        let db = memory.lock().unwrap();
        db.execute(
            "UPDATE messages SET content=x'80' WHERE conversation_id=?1 AND position=15",
            [id],
        )
        .unwrap();
        read_identity(&db, id).unwrap()
    };
    assert!(memory
        .store_turn_for_owner_with_tab_id_and_marker(
            "local",
            id.into(),
            vec![m("user", "next")],
            m("assistant", "answer"),
            "chatgpt".into(),
            None,
        )
        .is_err());
    let db = memory.lock().unwrap();
    assert_eq!(read_identity(&db, id).unwrap(), identity);
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM messages WHERE conversation_id=?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 40);
}

#[tokio::test]
async fn indexed_exact_overlap_matches_legacy_and_ignores_derived_keys() {
    let memory = Arc::new(UnifiedMemory::new(8_000));
    let alphabet = [
        m("user", "repeat"),
        m("assistant", "repeat"),
        m("user", "中文 🦀"),
    ];
    let mut sequences = vec![Vec::new()];
    for len in 1..=3usize {
        for mut code in 0..alphabet.len().pow(len as u32) {
            let mut sequence = Vec::new();
            for _ in 0..len {
                sequence.push(alphabet[code % alphabet.len()].clone());
                code /= alphabet.len();
            }
            sequences.push(sequence);
        }
    }
    for (index, stored) in sequences.iter().enumerate() {
        let id = format!("indexed-{index}");
        {
            let mut db = memory.lock().unwrap();
            let tx = db.transaction().unwrap();
            sqlite::append(
                &tx,
                &Conversation {
                    id: id.clone(),
                    messages: stored.clone(),
                    provider: None,
                    tab_id: None,
                },
                0,
            )
            .unwrap();
            tx.execute(
                "UPDATE message_fingerprints SET digest=zeroblob(32) WHERE conversation_id=?1",
                [&id],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        for incoming in &sequences {
            let expected = incoming.len() - messages_after_overlap(stored, incoming).len();
            assert_eq!(
                memory
                    .clone()
                    .indexed_exact_overlap_async("local".into(), id.clone(), incoming.clone())
                    .await
                    .unwrap(),
                Some(expected)
            );
        }
    }
}

#[test]
fn indexed_exact_overlap_uses_one_wal_snapshot() {
    let fixture = Fixture::new();
    let reader = fixture.open();
    let writer = fixture.open();
    store(&writer, "snapshot-overlap", "seed");
    let incoming = vec![m("assistant", "answer seed"), m("user", "next")];
    let mut db = reader.lock().unwrap();
    let tx = db.transaction().unwrap();
    assert_eq!(
        sqlite::indexed_exact_overlap(&tx, "local", "snapshot-overlap", &incoming).unwrap(),
        Some(1)
    );
    store(&writer, "snapshot-overlap", "other");
    assert_eq!(
        sqlite::indexed_exact_overlap(&tx, "local", "snapshot-overlap", &incoming).unwrap(),
        Some(1)
    );
    tx.commit().unwrap();
    let tx = db.transaction().unwrap();
    assert_eq!(
        sqlite::indexed_exact_overlap(&tx, "local", "snapshot-overlap", &incoming).unwrap(),
        Some(0)
    );
    tx.commit().unwrap();
}

#[tokio::test]
async fn indexed_exact_overlap_checks_scope_limits_and_corruption() {
    let memory = Arc::new(UnifiedMemory::new(8_000));
    let id = "indexed-large";
    let mut stored: Vec<_> = (0..512).map(|i| m("user", &format!("row {i}"))).collect();
    stored.extend([m("user", "repeat"), m("assistant", "answer")]);
    {
        let mut db = memory.lock().unwrap();
        let tx = db.transaction().unwrap();
        sqlite::append(
            &tx,
            &Conversation {
                id: id.into(),
                messages: stored.clone(),
                provider: None,
                tab_id: None,
            },
            0,
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let incoming = vec![
        m("user", "repeat"),
        m("assistant", "answer"),
        m("user", "next"),
    ];
    assert_eq!(
        memory
            .clone()
            .indexed_exact_overlap_async("local".into(), id.into(), incoming.clone())
            .await
            .unwrap(),
        Some(2)
    );
    assert!(memory
        .clone()
        .indexed_exact_overlap_async("other".into(), id.into(), incoming.clone())
        .await
        .is_err());
    assert!(memory
        .clone()
        .indexed_exact_overlap_async("local".into(), id.into(), vec![m("user", "x"); 129])
        .await
        .unwrap()
        .is_none());
    assert!(memory
        .clone()
        .indexed_exact_overlap_async("local".into(), "missing".into(), incoming.clone())
        .await
        .unwrap()
        .is_none());
    memory
        .lock()
        .unwrap()
        .execute(
            "UPDATE messages SET content=x'80' WHERE conversation_id=?1 AND position=513",
            [id],
        )
        .unwrap();
    assert!(memory
        .clone()
        .indexed_exact_overlap_async("local".into(), id.into(), incoming.clone())
        .await
        .is_err());
    memory
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM messages WHERE conversation_id=?1 AND position=200",
            [id],
        )
        .unwrap();
    assert!(memory
        .indexed_exact_overlap_async("local".into(), id.into(), incoming)
        .await
        .is_err());
}

#[test]
fn compact_admission_matches_full_snapshot_and_exact_delta() {
    let memory = UnifiedMemory::new(8000);
    for size in [0usize, 2, 40, 300] {
        let id = format!("compact-admission-{size}");
        let history: Vec<_> = (0..size)
            .map(|i| {
                if i % 2 == 0 {
                    m("user", "repeat <tag> 中文")
                } else {
                    m("assistant", "answer 🦀")
                }
            })
            .collect();
        {
            let mut db = memory.lock().unwrap();
            let tx = db.transaction().unwrap();
            sqlite::append(
                &tx,
                &Conversation {
                    id: id.clone(),
                    messages: history.clone(),
                    provider: Some("chatgpt".into()),
                    tab_id: None,
                },
                0,
            )
            .unwrap();
            tx.execute(
                "INSERT INTO conversation_summaries
                 (conversation_id,summary,covered_through_position,updated_at)
                 VALUES(?1,'Earlier <data> 中文',0,1)",
                [&id],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let mut extension = history.clone();
        extension.push(m("user", "next & <new>"));
        let cases = [
            Vec::new(),
            vec![m("user", "next")],
            vec![m("assistant", "next")],
            vec![m("user", "repeat <tag> 中文")],
            history.iter().take(256).cloned().collect(),
            extension.into_iter().take(256).collect(),
            history.iter().take(3).cloned().collect(),
            history
                .iter()
                .skip(size.saturating_sub(3))
                .cloned()
                .collect(),
            vec![m("user", "🦀".repeat(100).as_str())],
            vec![m("user", "new"); 128],
            vec![m("user", "new"); 129],
            vec![m("user", "new"); 256],
        ];
        for budget in [0, 8, 32, 128, 8000] {
            for incoming in &cases {
                let legacy = memory
                    .build_context_snapshot("local", Some(&id), incoming, budget, true)
                    .unwrap();
                let before = memory.work_counts_for_test();
                let compact = memory
                    .build_compact_context_snapshot("local", Some(&id), incoming, budget)
                    .unwrap();
                let after = memory.work_counts_for_test();
                let (prompt, selected, present, stored) = legacy.context;
                assert_eq!(compact.context, (prompt, selected, present));
                assert_eq!(compact.identity, legacy.identity);
                assert_eq!(compact.marker, transcript_marker(&stored));
                assert_eq!(
                    compact.delta_prompt,
                    crate::context::safe_delta(&stored, incoming, budget)
                        .map(crate::context::render_prompt)
                );
                assert_eq!(
                    after.context_transcript_loads,
                    before.context_transcript_loads
                );
                assert_eq!(after.context_transactions - before.context_transactions, 1);
            }
        }
        assert!(memory
            .build_compact_context_snapshot("other", Some(&id), &[], 8000)
            .is_err());
        if size == 40 {
            memory
                .lock()
                .unwrap()
                .execute(
                    "UPDATE messages SET content=x'80' WHERE conversation_id=?1 AND position=15",
                    [&id],
                )
                .unwrap();
            assert!(memory
                .build_compact_context_snapshot("local", Some(&id), &[m("user", "next")], 8)
                .is_err());
        }
    }
    for id in [None, Some("compact-absent")] {
        let incoming = [m("user", "next")];
        let compact = memory
            .build_compact_context_snapshot("local", id, &incoming, 8000)
            .unwrap();
        let legacy = memory
            .build_context_snapshot("local", id, &incoming, 8000, true)
            .unwrap();
        let (prompt, selected, present, stored) = legacy.context;
        assert_eq!(compact.context, (prompt, selected, present));
        assert_eq!(compact.identity, legacy.identity);
        assert_eq!(compact.marker, transcript_marker(&stored));
        assert!(compact.delta_prompt.is_none());
    }
    assert!(memory
        .build_compact_context_snapshot("local", None, &vec![m("user", "new"); 257], 8000)
        .is_err());
}

#[test]
fn streaming_admission_scan_preserves_exact_marker_and_long_repeated_suffix() {
    let memory = UnifiedMemory::new(8000);
    let id = "streaming-admission-long";
    let pattern = [m("user", "same"), m("assistant", "中文 🦀")];
    let mut stored = vec![m("system", "different prefix")];
    stored.extend(pattern.iter().cloned().cycle().take(300));
    let incoming: Vec<_> = pattern.iter().cloned().cycle().take(256).collect();
    {
        let mut db = memory.lock().unwrap();
        let tx = db.transaction().unwrap();
        sqlite::append(
            &tx,
            &Conversation {
                id: id.into(),
                messages: stored.clone(),
                provider: None,
                tab_id: None,
            },
            0,
        )
        .unwrap();
        let evidence = sqlite::scan_admission_history(&tx, id, &incoming).unwrap();
        assert_eq!(evidence.count, stored.len());
        assert_eq!(evidence.common_prefix, 0);
        assert_eq!(evidence.overlap, 256);
        assert!(evidence.last_is_assistant);
        assert_eq!(evidence.marker, transcript_marker(&stored));
        tx.commit().unwrap();
    }
    let legacy = memory
        .build_context_snapshot("local", Some(id), &incoming, 32, true)
        .unwrap();
    let compact = memory
        .build_compact_context_snapshot("local", Some(id), &incoming, 32)
        .unwrap();
    let (prompt, selected, present, _) = legacy.context;
    assert_eq!(compact.context, (prompt, selected, present));
    assert_eq!(compact.identity, legacy.identity);
    assert!(compact.delta_prompt.is_none());
}

#[test]
fn bounded_context_only_matches_full_snapshot_and_avoids_full_load() {
    for budget in [0, 8, 32, 128, 8_000] {
        let memory = UnifiedMemory::new(budget);
        let id = "bounded-context";
        let stored: Vec<_> = (0..300)
            .map(|i| {
                if i % 2 == 0 {
                    m("user", &format!("repeat <tag> 中文 {i}"))
                } else {
                    m("assistant", &format!("answer 🦀 {i}"))
                }
            })
            .collect();
        {
            let mut db = memory.lock().unwrap();
            let tx = db.transaction().unwrap();
            sqlite::append(
                &tx,
                &Conversation {
                    id: id.into(),
                    messages: stored.clone(),
                    provider: Some("chatgpt".into()),
                    tab_id: None,
                },
                0,
            )
            .unwrap();
            tx.execute(
                "INSERT INTO conversation_summaries
                 (conversation_id,summary,covered_through_position,updated_at)
                 VALUES(?1,'Earlier <data> 中文',12,1)",
                [id],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        memory
            .lock()
            .unwrap()
            .execute(
                "UPDATE message_fingerprints SET digest=zeroblob(32) WHERE conversation_id=?1",
                [id],
            )
            .unwrap();
        let cases = [
            Vec::new(),
            vec![m("user", "next & <new>")],
            vec![stored[0].clone()],
            stored[..3].to_vec(),
            stored[298..].to_vec(),
            stored[44..].to_vec(),
            stored[45..].to_vec(),
            stored.clone(),
            vec![m("user", "🦀".repeat(100).as_str())],
            vec![m("user", "new"); 128],
            vec![m("user", "new"); 129],
            vec![m("user", "new"); 255],
            vec![m("user", "new"); 256],
            vec![m("user", "new"); 257],
        ];
        for incoming in cases {
            let (prompt, selected, present, _) = memory
                .build_context_for_owner_with_transcript("local", Some(id), &incoming)
                .unwrap();
            let before = memory.work_counts_for_test();
            let retained_before = memory.transcript_materialization_for_test();
            let actual = memory
                .build_context_for_owner_with_history("local", Some(id), &incoming)
                .unwrap();
            assert_eq!(actual, (prompt, selected, present));
            let after = memory.work_counts_for_test();
            assert_eq!(
                after.context_transcript_loads - before.context_transcript_loads,
                usize::from(incoming.len() > MAX_COMPACT_CHAT_MESSAGES)
            );
            assert_eq!(after.context_transactions - before.context_transactions, 1);
            assert_eq!(after.absent_reservations, before.absent_reservations);
            let retained_after = memory.transcript_materialization_for_test();
            assert_eq!(
                retained_after.context_rows - retained_before.context_rows,
                if incoming.len() > MAX_COMPACT_CHAT_MESSAGES {
                    stored.len()
                } else {
                    0
                }
            );
        }
        for missing in [None, Some("missing")] {
            let incoming = [m("user", "next")];
            let (prompt, selected, present, _) = memory
                .build_context_for_owner_with_transcript("local", missing, &incoming)
                .unwrap();
            assert_eq!(
                memory
                    .build_context_for_owner_with_history("local", missing, &incoming)
                    .unwrap(),
                (prompt, selected, present)
            );
        }
        assert!(memory
            .build_context_for_owner_with_history("other", Some(id), &[])
            .is_err());
        memory
            .lock()
            .unwrap()
            .execute(
                "UPDATE messages SET content=x'80' WHERE conversation_id=?1 AND position=15",
                [id],
            )
            .unwrap();
        assert!(memory
            .build_context_for_owner_with_history("local", Some(id), &[m("user", "next")])
            .is_err());
    }
}

#[test]
fn readonly_streaming_context_preserves_repeated_suffix_without_reservation() {
    let memory = UnifiedMemory::new(8_000);
    let id = "readonly-repeated-suffix";
    let pattern = [m("user", "repeat 中文"), m("assistant", "repeat 🦀")];
    let mut stored = vec![m("system", "different prefix")];
    stored.extend(pattern.iter().cloned().cycle().take(300));
    {
        let mut db = memory.lock().unwrap();
        let tx = db.transaction().unwrap();
        sqlite::append(
            &tx,
            &Conversation {
                id: id.into(),
                messages: stored.clone(),
                provider: Some("chatgpt".into()),
                tab_id: None,
            },
            0,
        )
        .unwrap();
        tx.commit().unwrap();
    }
    for length in [128usize, 129, 255, 256, 257] {
        let incoming = stored[stored.len() - length..].to_vec();
        let (prompt, selected, present, _) = memory
            .build_context_for_owner_with_transcript("local", Some(id), &incoming)
            .unwrap();
        assert_eq!(selected, stored);
        assert!(present);
        let before = memory.work_counts_for_test();
        let actual = memory
            .build_context_for_owner_with_history("local", Some(id), &incoming)
            .unwrap();
        assert_eq!(actual, (prompt, selected, present));
        let after = memory.work_counts_for_test();
        assert_eq!(
            after.context_transcript_loads - before.context_transcript_loads,
            usize::from(length > MAX_COMPACT_CHAT_MESSAGES)
        );
        assert_eq!(after.absent_reservations, before.absent_reservations);
    }
    let before = memory.work_counts_for_test();
    let incoming = vec![m("user", "new"); 256];
    assert!(
        !memory
            .build_context_for_owner_with_history("local", Some("absent-readonly"), &incoming)
            .unwrap()
            .2
    );
    assert_eq!(
        memory.work_counts_for_test().absent_reservations,
        before.absent_reservations
    );
    assert!(memory.conversation("absent-readonly").unwrap().is_none());
}

#[test]
fn transcript_materialization_baseline_distinguishes_context_and_commit() {
    for turns in [1usize, 40] {
        let memory = UnifiedMemory::new(8_000);
        let id = "materialization-baseline";
        for i in 0..turns {
            store(&memory, id, &format!("seed {i} {}", "é".repeat(32)));
        }
        let before = memory.transcript_materialization_for_test();
        let canonical = memory.conversation_messages_for_owner("local", id).unwrap();
        let expected_bytes: usize = canonical
            .iter()
            .map(|message| message.role.len() + message.content.len())
            .sum();
        assert_eq!(canonical.len(), turns * 2);

        // The prompt window is intentionally small, but the current exact
        // overlap and synchronization contract still needs the transcript.
        let (_, window, _, transcript) = memory
            .build_context_for_owner_with_transcript_budget(
                "local",
                Some(id),
                &[m("user", "new request")],
                64,
            )
            .unwrap();
        assert!(window
            .iter()
            .any(|message| message.content == "new request"));
        assert_eq!(transcript, canonical);
        let after_context = memory.transcript_materialization_for_test();
        assert_eq!(after_context.context_rows - before.context_rows, turns * 2);
        assert_eq!(
            after_context.context_bytes - before.context_bytes,
            expected_bytes
        );
        assert_eq!(after_context.turn_rows, before.turn_rows);
        assert_eq!(after_context.turn_bytes, before.turn_bytes);

        // An exact replay of the last completed turn must remain idempotent.
        store(
            &memory,
            id,
            &format!("seed {} {}", turns - 1, "é".repeat(32)),
        );
        let after_replay = memory.transcript_materialization_for_test();
        // The streaming commit retains no historical comparison payloads.
        // Canonical rows are still decoded and validated during the scan.
        assert_eq!(after_replay.turn_rows, after_context.turn_rows);
        assert_eq!(after_replay.turn_bytes, after_context.turn_bytes);
        assert_eq!(after_replay.context_rows, after_context.context_rows);
        assert_eq!(after_replay.context_bytes, after_context.context_bytes);
        assert_eq!(
            memory.conversation_messages_for_owner("local", id).unwrap(),
            canonical
        );
    }
}

#[test]
fn streaming_commit_scan_preserves_marker_and_repeated_replay() {
    let memory = UnifiedMemory::new(8000);
    let id = "streaming-commit-repeated";
    let incoming = vec![m("user", "repeat"), m("assistant", "中文 🦀")];
    let assistant = m("assistant", "final");
    let mut stored = vec![m("system", "different prefix")];
    stored.extend(incoming.iter().cloned().cycle().take(300));
    stored.push(assistant.clone());
    let mut db = memory.lock().unwrap();
    let tx = db.transaction().unwrap();
    sqlite::append(
        &tx,
        &Conversation {
            id: id.into(),
            messages: stored.clone(),
            provider: None,
            tab_id: None,
        },
        0,
    )
    .unwrap();
    let replay = sqlite::scan_commit_evidence(&tx, id, &incoming, Some(&assistant), true).unwrap();
    assert!(replay.replay);
    assert_eq!(replay.count, stored.len());
    assert_eq!(replay.marker, Some(transcript_marker(&stored)));
    let different = m("assistant", "different");
    let nonreplay =
        sqlite::scan_commit_evidence(&tx, id, &incoming, Some(&different), false).unwrap();
    assert!(!nonreplay.replay);
    assert!(nonreplay.marker.is_none());
    assert_eq!(
        nonreplay.overlap,
        incoming.len() - messages_after_overlap(&stored, &incoming).len()
    );
    let empty = sqlite::scan_commit_evidence(&tx, id, &[], Some(&assistant), true).unwrap();
    assert!(!empty.replay);
    assert_eq!(empty.marker, Some(transcript_marker(&stored)));
    tx.commit().unwrap();
}

fn snapshot(fixture: &Fixture) -> Vec<u8> {
    let conversation = Conversation {
        id: "legacy".into(),
        messages: vec![m("user", "hello"), m("assistant", "hi")],
        provider: Some("qwen".into()),
        tab_id: Some("legacy-tab".into()),
    };
    let bytes = serde_json::to_vec(&HashMap::from([("legacy", conversation)])).unwrap();
    fs::write(fixture.json(), &bytes).unwrap();
    bytes
}

#[test]
fn json_import_restores_order_and_affinity_and_preserves_source() {
    let fixture = Fixture::new();
    let bytes = snapshot(&fixture);
    {
        let memory = fixture.open();
        assert_eq!(
            memory.get_provider("legacy").unwrap().as_deref(),
            Some("qwen")
        );
        assert_eq!(memory.get_tab("legacy").unwrap().as_deref(), None);
        assert_eq!(
            memory.conversation("legacy").unwrap().unwrap().messages,
            vec![m("user", "hello"), m("assistant", "hi")]
        );
    }
    assert_eq!(fs::read(fixture.json()).unwrap(), bytes);
    assert!(fixture.open().has_history("legacy").unwrap());
}

#[test]
fn json_import_clears_synthetic_tab_ids_but_preserves_real_thread_urls() {
    let fixture = Fixture::new();
    let conversations = HashMap::from([
        (
            "synthetic".to_owned(),
            Conversation {
                id: "synthetic".into(),
                messages: vec![m("user", "preserve synthetic conversation history")],
                provider: Some("chatgpt".into()),
                tab_id: Some("tab-old-generated".into()),
            },
        ),
        (
            "real-thread".to_owned(),
            Conversation {
                id: "real-thread".into(),
                messages: vec![m("user", "preserve real conversation history")],
                provider: Some("chatgpt".into()),
                tab_id: Some("https://chatgpt.com/c/real-thread".into()),
            },
        ),
    ]);
    fs::write(fixture.json(), serde_json::to_vec(&conversations).unwrap()).unwrap();

    let memory = fixture.open();
    assert_eq!(memory.get_tab("synthetic").unwrap(), None);
    assert_eq!(memory.get_tab("real-thread").unwrap().as_deref(), None);
    assert_eq!(
        memory.conversation("synthetic").unwrap().unwrap().messages,
        vec![m("user", "preserve synthetic conversation history")]
    );
    assert_eq!(
        memory
            .conversation("real-thread")
            .unwrap()
            .unwrap()
            .messages,
        vec![m("user", "preserve real conversation history")]
    );
    let version: i64 = memory
        .lock()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
}

#[test]
fn failed_import_rolls_back_schema_and_can_be_retried_without_source_loss() {
    let fixture = Fixture::new();
    let invalid = serde_json::json!({
        "valid": {"id":"valid","messages":[],"provider":null,"tab_id":null},
        "wrong": {"id":"different","messages":[],"provider":null,"tab_id":null}
    });
    let bytes = serde_json::to_vec(&invalid).unwrap();
    fs::write(fixture.json(), &bytes).unwrap();
    assert!(open(&fixture.db(), Some(&fixture.json())).is_err());
    assert_eq!(fs::read(fixture.json()).unwrap(), bytes);
    let connection = Connection::open(fixture.db()).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let tables: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((version, tables), (0, 0));
    drop(connection);
    snapshot(&fixture);
    assert!(fixture.open().has_history("legacy").unwrap());
}

#[test]
fn corrupt_json_fails_closed_and_is_not_replaced() {
    let fixture = Fixture::new();
    fs::write(fixture.json(), b"{ broken").unwrap();
    let error = open(&fixture.db(), Some(&fixture.json())).err().unwrap();
    assert!(format!("{error:#}").contains("legacy snapshot"));
    assert_eq!(fs::read(fixture.json()).unwrap(), b"{ broken");
}

#[test]
fn completed_import_never_replays_json_or_resurrects_deleted_conversations() {
    let fixture = Fixture::new();
    snapshot(&fixture);
    {
        let memory = fixture.open();
        assert!(memory.delete_conversation("legacy").unwrap());
    }
    // Even a subsequently corrupt legacy file must not block a migrated store.
    fs::write(fixture.json(), b"corrupted old backup").unwrap();
    assert!(!fixture.open().has_history("legacy").unwrap());
}

#[test]
fn restart_recovers_messages_provider_and_tab() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        store(&memory, "one", "first");
        store(&memory, "one", "second");
    }
    let memory = fixture.open();
    assert_eq!(
        memory.get_provider("one").unwrap().as_deref(),
        Some("chatgpt")
    );
    assert_eq!(memory.get_tab("one").unwrap().as_deref(), None);
    assert_eq!(
        memory.conversation("one").unwrap().unwrap().messages,
        vec![
            m("user", "first"),
            m("assistant", "answer first"),
            m("user", "second"),
            m("assistant", "answer second"),
        ]
    );
}

#[test]
fn deletion_cascades_and_survives_restart() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        store(&memory, "delete", "secret");
        store(&memory, "keep", "other");
        assert!(memory.delete_conversation("delete").unwrap());
        assert!(!memory.delete_conversation("delete").unwrap());
        assert_eq!(memory.get_tab("delete").unwrap(), None);
    }
    let memory = fixture.open();
    assert!(!memory.has_history("delete").unwrap());
    assert!(memory.has_history("keep").unwrap());
    let count: i64 = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM messages WHERE conversation_id='delete'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn injected_insert_failure_rolls_back_partial_messages_and_affinity() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "existing", "original");
    let previous = memory.conversation("existing").unwrap().unwrap();
    memory
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_answer BEFORE INSERT ON messages
         WHEN NEW.content='fail' BEGIN SELECT RAISE(ABORT,'injected write failure'); END;",
        )
        .unwrap();
    for id in ["existing", "new"] {
        assert!(memory
            .store_turn(
                id.into(),
                vec![m("user", "partial")],
                m("assistant", "fail"),
                "qwen".into(),
                "changed-tab".into(),
            )
            .is_err());
    }
    assert_eq!(memory.conversation("existing").unwrap().unwrap(), previous);
    assert!(!memory.has_history("new").unwrap());
    drop(memory);
    let restored = fixture.open();
    assert_eq!(
        restored.conversation("existing").unwrap().unwrap(),
        previous
    );
    assert!(!restored.has_history("new").unwrap());
}

#[test]
fn injected_delete_failure_preserves_conversation() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "keep", "original");
    memory
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_delete BEFORE DELETE ON messages
         BEGIN SELECT RAISE(ABORT,'injected delete failure'); END;",
        )
        .unwrap();
    assert!(memory.delete_conversation("keep").is_err());
    assert!(memory.has_history("keep").unwrap());
    drop(memory);
    assert!(fixture.open().has_history("keep").unwrap());
}

#[test]
fn separate_connections_observe_commits_instead_of_stale_caches() {
    let fixture = Fixture::new();
    let first = fixture.open();
    let second = fixture.open();
    store(&first, "one", "hello");
    assert!(second.has_history("one").unwrap());
    assert!(second.delete_conversation("one").unwrap());
    assert!(!first.has_history("one").unwrap());
}

fn concurrent_writes(same_conversation: bool) {
    let fixture = Fixture::new();
    // Separate connections are essential: a shared Rust mutex alone would hide
    // stale read/overwrite bugs across store instances.
    let stores: Vec<_> = (0..8).map(|_| fixture.open()).collect();
    let barrier = Arc::new(Barrier::new(stores.len()));
    thread::scope(|scope| {
        for (i, memory) in stores.into_iter().enumerate() {
            let barrier = barrier.clone();
            scope.spawn(move || {
                barrier.wait();
                let id = if same_conversation {
                    "shared".into()
                } else {
                    format!("conv-{i}")
                };
                store(&memory, &id, &format!("turn-{i}"));
            });
        }
    });
    let memory = fixture.open();
    if same_conversation {
        let messages = memory.conversation("shared").unwrap().unwrap().messages;
        assert_eq!(messages.len(), 16);
        let mut users = std::collections::HashSet::new();
        let (pairs, remainder) = messages.as_chunks::<2>();
        assert!(remainder.is_empty());
        for pair in pairs {
            assert_eq!(pair[0].role, "user");
            assert_eq!(
                pair[1],
                m("assistant", &format!("answer {}", pair[0].content))
            );
            assert!(users.insert(pair[0].content.clone()));
        }
    } else {
        for i in 0..8 {
            assert_eq!(
                memory
                    .conversation(&format!("conv-{i}"))
                    .unwrap()
                    .unwrap()
                    .messages
                    .len(),
                2
            );
        }
    }
}

#[test]
fn concurrent_different_conversations_do_not_overwrite() {
    concurrent_writes(false);
}

#[test]
fn concurrent_same_conversation_preserves_ordered_atomic_turns() {
    concurrent_writes(true);
}

#[test]
fn concurrent_identical_transcript_replays_are_idempotent() {
    let fixture = Fixture::new();
    let stores: Vec<_> = (0..8).map(|_| fixture.open()).collect();
    let barrier = Arc::new(Barrier::new(8));
    thread::scope(|scope| {
        for memory in stores {
            let barrier = barrier.clone();
            scope.spawn(move || {
                barrier.wait();
                store(&memory, "shared", "same");
            });
        }
    });
    assert_eq!(
        fixture
            .open()
            .conversation("shared")
            .unwrap()
            .unwrap()
            .messages
            .len(),
        2
    );
}

#[test]
fn concurrent_branched_full_transcripts_do_not_duplicate_shared_history() {
    let fixture = Fixture::new();
    store(&fixture.open(), "shared", "base");
    let stores: Vec<_> = (0..8).map(|_| fixture.open()).collect();
    let barrier = Arc::new(Barrier::new(8));
    thread::scope(|scope| {
        for (i, memory) in stores.into_iter().enumerate() {
            let barrier = barrier.clone();
            scope.spawn(move || {
                barrier.wait();
                memory
                    .store_turn(
                        "shared".into(),
                        vec![
                            m("user", "base"),
                            m("assistant", "answer base"),
                            m("user", &format!("branch-{i}")),
                        ],
                        m("assistant", &format!("answer branch-{i}")),
                        "qwen".into(),
                        format!("tab-{i}"),
                    )
                    .unwrap();
            });
        }
    });
    let messages = fixture
        .open()
        .conversation("shared")
        .unwrap()
        .unwrap()
        .messages;
    assert_eq!(messages.len(), 18);
    assert_eq!(messages.iter().filter(|m| m.content == "base").count(), 1);
}

#[test]
fn repeated_prompt_with_a_different_answer_is_a_new_turn() {
    let memory = UnifiedMemory::new(8000);
    store(&memory, "one", "repeat");
    memory
        .store_turn(
            "one".into(),
            vec![m("user", "repeat")],
            m("assistant", "different"),
            "qwen".into(),
            "new-tab".into(),
        )
        .unwrap();
    assert_eq!(
        memory.conversation("one").unwrap().unwrap().messages.len(),
        4
    );
    assert_eq!(memory.get_tab("one").unwrap().as_deref(), None);
}

#[test]
fn schema_v5_migrates_to_v6_with_long_term_memory_disabled_by_default() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        memory
            .lock()
            .unwrap()
            .execute_batch(
                "DROP TRIGGER message_fingerprint_on_insert;
                  DROP TRIGGER message_fingerprint_on_update;
                  DROP TRIGGER message_fingerprint_on_delete;
                  DROP TABLE message_fingerprints;
                  DROP TRIGGER conversation_admission_on_insert;
                  DROP TABLE conversation_admissions;
                  DROP TRIGGER conversation_identity_on_insert;
                 DROP TABLE conversation_identities;
                 ALTER TABLE conversations ADD COLUMN tab_id TEXT;
                 DROP INDEX memory_items_owner_updated_idx;
                 DROP INDEX memory_items_owner_key_idx;
                 DROP TABLE memory_items;
                 DROP TABLE memory_settings;
                 PRAGMA user_version=5;",
            )
            .unwrap();
    }
    let memory = fixture.open();
    let version: i64 = memory
        .lock()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
    assert!(!memory.long_term_memory_enabled("owner-a").unwrap());
    let item_count: i64 = memory
        .lock()
        .unwrap()
        .query_row("SELECT count(*) FROM memory_items", [], |row| row.get(0))
        .unwrap();
    assert_eq!(item_count, 0);
}

#[test]
fn request_specific_context_budget_still_preserves_latest_user_message() {
    let memory = UnifiedMemory::new(8000);
    let (_, context, _, _) = memory
        .build_context_for_owner_with_transcript_budget(
            "owner-a",
            None,
            &[m("user", "latest request must remain")],
            0,
        )
        .unwrap();
    assert_eq!(context, vec![m("user", "latest request must remain")]);
}

#[test]
fn long_term_memory_is_opt_in_owner_scoped_and_deletable() {
    let memory = UnifiedMemory::new(8000);
    assert!(!memory.long_term_memory_enabled("owner-a").unwrap());
    assert!(memory
        .save_long_term_memory_item("owner-a", "preference", "concise answers", None, 0.9, None)
        .is_err());
    assert!(memory
        .retrieve_long_term_memory_items("owner-a", 5)
        .unwrap()
        .is_empty());

    memory
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    let item = memory
        .save_long_term_memory_item("owner-a", "preference", "concise answers", None, 0.9, None)
        .unwrap();
    assert_eq!(item.memory_key, "preference");
    assert_eq!(
        memory
            .retrieve_long_term_memory_items("owner-b", 5)
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        memory
            .retrieve_long_term_memory_items("owner-a", 5)
            .unwrap(),
        vec![item.clone()]
    );

    assert!(!memory
        .delete_long_term_memory_item("owner-b", &item.id)
        .unwrap());
    assert!(memory
        .delete_long_term_memory_item("owner-a", &item.id)
        .unwrap());
    assert!(memory
        .list_long_term_memory_items("owner-a")
        .unwrap()
        .is_empty());
}

#[test]
fn bulk_memory_delete_is_scoped_to_owner_and_preserves_opt_in_setting() {
    let memory = UnifiedMemory::new(8000);
    memory
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    memory
        .set_long_term_memory_enabled("owner-b", true)
        .unwrap();
    memory
        .save_long_term_memory_item("owner-a", "timezone", "America/New_York", None, 1.0, None)
        .unwrap();
    memory
        .save_long_term_memory_item("owner-b", "timezone", "Europe/London", None, 1.0, None)
        .unwrap();

    assert_eq!(
        memory.delete_all_long_term_memory_items("owner-a").unwrap(),
        1
    );
    assert!(memory
        .list_long_term_memory_items("owner-a")
        .unwrap()
        .is_empty());
    assert_eq!(
        memory.list_long_term_memory_items("owner-b").unwrap().len(),
        1
    );
    assert!(memory.long_term_memory_enabled("owner-a").unwrap());
    assert!(memory.long_term_memory_enabled("owner-b").unwrap());
}

#[test]
fn long_term_memory_upsert_preserves_item_identity_and_replaces_value() {
    let memory = UnifiedMemory::new(8000);
    memory
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    let original = memory
        .save_long_term_memory_item("owner-a", "timezone", "America/New_York", None, 0.8, None)
        .unwrap();
    let updated = memory
        .save_long_term_memory_item("owner-a", "timezone", "Europe/London", None, 1.0, None)
        .unwrap();

    assert_eq!(updated.id, original.id);
    assert_eq!(updated.value, "Europe/London");
    assert_eq!(updated.confidence, 1.0);
    let items = memory.list_long_term_memory_items("owner-a").unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, original.id);
}

#[test]
fn long_term_memory_provenance_cannot_reference_another_owners_conversation() {
    let memory = UnifiedMemory::new(8000);
    memory
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    memory
        .set_long_term_memory_enabled("owner-b", true)
        .unwrap();
    memory
        .store_turn_for_owner(
            "owner-a",
            "source-conversation".into(),
            vec![m("user", "private source")],
            m("assistant", "private response"),
            "chatgpt".into(),
            "tab".into(),
        )
        .unwrap();

    assert!(memory
        .save_long_term_memory_item(
            "owner-b",
            "stolen-provenance",
            "not allowed",
            Some("source-conversation"),
            0.9,
            None,
        )
        .is_err());
    assert!(memory
        .list_long_term_memory_items("owner-b")
        .unwrap()
        .is_empty());
}

#[test]
fn deleting_source_conversation_preserves_memory_and_clears_provenance() {
    let memory = UnifiedMemory::new(8000);
    memory
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    memory
        .store_turn_for_owner(
            "owner-a",
            "memory-source-delete".into(),
            vec![m("user", "my timezone is New York")],
            m("assistant", "noted"),
            "chatgpt".into(),
            "tab".into(),
        )
        .unwrap();
    let saved = memory
        .save_long_term_memory_item(
            "owner-a",
            "timezone",
            "America/New_York",
            Some("memory-source-delete"),
            0.95,
            None,
        )
        .unwrap();

    assert!(memory
        .delete_conversation_for_owner("owner-a", "memory-source-delete")
        .unwrap());

    let items = memory.list_long_term_memory_items("owner-a").unwrap();
    assert_eq!(
        items.len(),
        1,
        "manual memory is independent of its source transcript"
    );
    assert_eq!(items[0].id, saved.id);
    assert_eq!(items[0].source_conversation_id, None);
    assert_eq!(items[0].value, "America/New_York");
    assert_eq!(
        memory
            .retrieve_long_term_memory_items("owner-a", 5)
            .unwrap()[0]
            .id,
        saved.id
    );
}

#[test]
fn retention_purge_clears_memory_provenance_without_deleting_memory() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    memory
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    memory
        .store_turn_for_owner(
            "owner-a",
            "memory-source-retention".into(),
            vec![m("user", "keep independent preference")],
            m("assistant", "noted"),
            "chatgpt".into(),
            "tab".into(),
        )
        .unwrap();
    let saved = memory
        .save_long_term_memory_item(
            "owner-a",
            "preference",
            "concise answers",
            Some("memory-source-retention"),
            0.9,
            None,
        )
        .unwrap();
    {
        let connection = memory.lock().unwrap();
        connection
            .execute(
                "UPDATE conversations SET last_activity_at=100 WHERE id=?1",
                ["memory-source-retention"],
            )
            .unwrap();
    }

    assert_eq!(memory.purge_expired_conversations(101).unwrap(), 1);
    let items = memory.list_long_term_memory_items("owner-a").unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, saved.id);
    assert_eq!(items[0].source_conversation_id, None);
    assert_eq!(items[0].value, "concise answers");
}

#[test]
fn long_term_memory_disable_stops_retrieval_without_erasing_inspectable_items() {
    let memory = UnifiedMemory::new(8000);
    memory
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    memory
        .save_long_term_memory_item("owner-a", "timezone", "America/New_York", None, 1.0, None)
        .unwrap();

    memory
        .set_long_term_memory_enabled("owner-a", false)
        .unwrap();
    assert!(memory
        .retrieve_long_term_memory_items("owner-a", 5)
        .unwrap()
        .is_empty());
    assert_eq!(
        memory.list_long_term_memory_items("owner-a").unwrap().len(),
        1
    );
}

#[test]
fn personal_memory_read_uses_committed_wal_snapshot_without_writer_reservation() {
    let fixture = Fixture::new();
    let reader = fixture.open();
    let writer = fixture.open();
    for owner in ["owner-a", "owner-b"] {
        reader.set_long_term_memory_enabled(owner, true).unwrap();
        reader
            .save_long_term_memory_item(owner, "key", owner, None, 0.9, None)
            .unwrap();
        reader
            .save_long_term_memory_item(owner, "expired", "hidden", None, 1.0, Some(0))
            .unwrap();
    }
    reader
        .lock()
        .unwrap()
        .busy_timeout(std::time::Duration::ZERO)
        .unwrap();
    let before = reader
        .retrieve_long_term_memory_items("owner-a", 20)
        .unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].value, "owner-a");

    let mut connection = writer.lock().unwrap();
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "UPDATE memory_settings SET enabled=0 WHERE owner_key_id='owner-a'",
        [],
    )
    .unwrap();
    tx.execute(
        "UPDATE memory_items SET value='uncommitted' WHERE owner_key_id='owner-b'",
        [],
    )
    .unwrap();
    // A read-only authorization snapshot must not fail with SQLITE_BUSY.
    // Neither the pending disable nor the pending item update is visible.
    let a = reader
        .retrieve_long_term_memory_items("owner-a", 100)
        .unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].id, before[0].id);
    assert_eq!(a[0].value, "owner-a");
    let b = reader
        .retrieve_long_term_memory_items("owner-b", 20)
        .unwrap();
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].value, "owner-b");
    assert!(reader
        .retrieve_long_term_memory_items("unknown-owner", 20)
        .unwrap()
        .is_empty());
    assert!(reader
        .retrieve_long_term_memory_items("owner-a", 0)
        .unwrap()
        .is_empty());
    tx.commit().unwrap();

    assert!(reader
        .retrieve_long_term_memory_items("owner-a", 20)
        .unwrap()
        .is_empty());
    let b = reader
        .retrieve_long_term_memory_items("owner-b", 20)
        .unwrap();
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].value, "uncommitted");
    assert_eq!(
        reader.list_long_term_memory_items("owner-a").unwrap().len(),
        2
    );
}

#[test]
fn long_term_memory_retrieval_has_deterministic_ties_and_hard_limit() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    memory
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    for index in 0..22 {
        memory
            .save_long_term_memory_item(
                "owner-a",
                &format!("key-{index:02}"),
                &format!("value-{index:02}"),
                None,
                0.75,
                None,
            )
            .unwrap();
    }
    {
        let connection = memory.lock().unwrap();
        connection
            .execute(
                "UPDATE memory_items SET updated_at=100 WHERE owner_key_id='owner-a'",
                [],
            )
            .unwrap();
    }

    assert!(memory
        .retrieve_long_term_memory_items("owner-a", 0)
        .unwrap()
        .is_empty());
    let all = memory.list_long_term_memory_items("owner-a").unwrap();
    let retrieved = memory
        .retrieve_long_term_memory_items("owner-a", 100)
        .unwrap();
    assert_eq!(
        retrieved.len(),
        20,
        "retrieval must cap caller-supplied limits"
    );
    assert_eq!(
        retrieved.iter().map(|item| &item.id).collect::<Vec<_>>(),
        all.iter().take(20).map(|item| &item.id).collect::<Vec<_>>(),
        "equal-confidence, equal-timestamp items must use a stable ID tie-break"
    );
}

#[test]
fn long_term_memory_rejects_invalid_confidence_and_expired_items() {
    let memory = UnifiedMemory::new(8000);
    memory
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    assert!(memory
        .save_long_term_memory_item("owner-a", "invalid", "value", None, f64::NAN, None)
        .is_err());
    memory
        .save_long_term_memory_item("owner-a", "expired", "stale fact", None, 1.0, Some(1))
        .unwrap();
    assert!(memory
        .retrieve_long_term_memory_items("owner-a", 5)
        .unwrap()
        .is_empty());
    assert_eq!(
        memory.list_long_term_memory_items("owner-a").unwrap().len(),
        1
    );
}

#[test]
fn full_and_sliding_transcripts_append_only_new_suffix() {
    let memory = UnifiedMemory::new(8000);
    store(&memory, "one", "first");
    memory
        .store_turn(
            "one".into(),
            vec![
                m("user", "first"),
                m("assistant", "answer first"),
                m("user", "second"),
            ],
            m("assistant", "answer second"),
            "chatgpt".into(),
            "tab".into(),
        )
        .unwrap();
    memory
        .store_turn(
            "one".into(),
            vec![m("assistant", "answer second"), m("user", "third")],
            m("assistant", "answer third"),
            "chatgpt".into(),
            "tab".into(),
        )
        .unwrap();
    assert_eq!(
        memory.conversation("one").unwrap().unwrap().messages.len(),
        6
    );
    let (prompt, messages) = memory
        .build_context(Some("one"), &[m("user", "fourth")])
        .unwrap();
    assert_eq!(messages.len(), 7);
    assert!(prompt.ends_with("fourth\n</conversation_message>\n</current_user_request>"));
}

#[test]
fn context_token_window_and_unrelated_turn_are_preserved() {
    let mut memory = UnifiedMemory::new(8000);
    store(&memory, "one", "old");
    let (_, messages) = memory
        .build_context(Some("one"), &[m("user", "unrelated")])
        .unwrap();
    assert_eq!(messages.len(), 3);
    memory.max_tokens = 1;
    let (_, messages) = memory
        .build_context(Some("one"), &[m("user", "last")])
        .unwrap();
    assert_eq!(messages, vec![m("user", "last")]);
}

#[test]
fn corrupt_database_fails_closed_without_replacing_bytes() {
    let fixture = Fixture::new();
    let bytes = b"not a SQLite database";
    fs::write(fixture.db(), bytes).unwrap();
    let error = open(&fixture.db(), None).err().unwrap();
    assert!(format!("{error:#}").contains("failed validation/migration"));
    assert_eq!(fs::read(fixture.db()).unwrap(), bytes);
}

#[test]
fn unsupported_schema_fails_closed_without_importing_json() {
    let fixture = Fixture::new();
    snapshot(&fixture);
    {
        let memory = fixture.open();
        memory
            .lock()
            .unwrap()
            .execute_batch("PRAGMA user_version=999;")
            .unwrap();
    }
    let bytes = fs::read(fixture.db()).unwrap();
    let error = open(&fixture.db(), Some(&fixture.json())).err().unwrap();
    assert!(format!("{error:#}").contains("unsupported conversation schema"));
    assert_eq!(fs::read(fixture.db()).unwrap(), bytes);
}

#[test]
fn unversioned_nonempty_database_is_not_overwritten() {
    let fixture = Fixture::new();
    Connection::open(fixture.db())
        .unwrap()
        .execute_batch("CREATE TABLE unrelated(secret TEXT);")
        .unwrap();
    let error = open(&fixture.db(), None).err().unwrap();
    assert!(format!("{error:#}").contains("unversioned/nonempty"));
}

#[test]
fn context_read_errors_are_returned_instead_of_panicking_or_dropping_history() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "read-failure", "durable turn");

    // Simulate a post-startup schema/storage failure through a second connection.
    // The request path must return an error rather than panic or send empty history.
    Connection::open(fixture.db())
        .unwrap()
        .execute_batch("DROP TABLE messages;")
        .unwrap();

    let result = memory.build_context(Some("read-failure"), &[m("user", "next turn")]);
    assert!(result.is_err());
    // Provider affinity is metadata-only and should remain readable even when
    // the transcript table is unavailable; history/context reads must fail closed.
    assert!(memory.get_provider("read-failure").is_ok());
    assert!(memory.has_history("read-failure").is_err());
}

#[test]
fn supported_version_with_missing_schema_fails_closed() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        memory
            .lock()
            .unwrap()
            .execute_batch("DROP TABLE messages;")
            .unwrap();
    }
    assert!(open(&fixture.db(), None).is_err());
}

#[test]
fn supported_version_without_required_constraints_fails_closed() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        memory.lock().unwrap().execute_batch(
            "DROP TABLE messages;
             CREATE TABLE messages(conversation_id TEXT, position INTEGER, role TEXT, content TEXT);"
        ).unwrap();
    }
    let error = open(&fixture.db(), None).err().unwrap();
    assert!(format!("{error:#}").contains("invalid schema definition"));
}

#[test]
fn orphan_messages_fail_startup() {
    let fixture = Fixture::new();
    drop(fixture.open());
    let connection = Connection::open(fixture.db()).unwrap();
    connection
        .execute_batch(
            "PRAGMA foreign_keys=OFF;
         INSERT INTO messages VALUES('missing',0,'user','orphan');",
        )
        .unwrap();
    drop(connection);
    let error = open(&fixture.db(), None).err().unwrap();
    assert!(format!("{error:#}").contains("invalid foreign keys"));
}

#[test]
fn invalid_message_order_fails_startup() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        store(&memory, "one", "hello");
        memory
            .lock()
            .unwrap()
            .execute("UPDATE messages SET position=8 WHERE position=1", [])
            .unwrap();
    }
    let error = open(&fixture.db(), None).err().unwrap();
    assert!(format!("{error:#}").contains("invalid message ordering"));
}

#[cfg(unix)]
#[test]
fn database_and_transaction_journal_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let memory = fixture.open();
    assert_eq!(
        fs::metadata(fixture.db()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut connection = memory.lock().unwrap();
    let tx = connection.transaction().unwrap();
    tx.execute("INSERT INTO conversations(id) VALUES('private')", [])
        .unwrap();
    let wal = PathBuf::from(format!("{}-wal", fixture.db().display()));
    assert_eq!(
        fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
        0o600
    );
    tx.rollback().unwrap();
}

#[cfg(unix)]
#[test]
fn existing_database_permissions_are_tightened_and_symlinks_rejected() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let fixture = Fixture::new();
    drop(fixture.open());
    fs::set_permissions(fixture.db(), fs::Permissions::from_mode(0o644)).unwrap();
    drop(fixture.open());
    assert_eq!(
        fs::metadata(fixture.db()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let link = fixture.0.join("linked.sqlite3");
    symlink(fixture.db(), &link).unwrap();
    assert!(open(&link, None).is_err());
}

#[test]
fn conversation_export_returns_complete_durable_record_and_missing_is_none() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "export-me", "export payload");

    let exported = memory.export_conversation("export-me").unwrap().unwrap();
    assert_eq!(exported.id, "export-me");
    assert_eq!(exported.provider.as_deref(), Some("chatgpt"));
    assert_eq!(exported.tab_id, None);
    assert_eq!(
        exported.messages,
        vec![
            m("user", "export payload"),
            m("assistant", "answer export payload"),
        ]
    );
    assert_eq!(memory.export_conversation("missing-export").unwrap(), None);
}

#[test]
fn scoped_export_preserves_storage_errors_without_loading_foreign_messages() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "export-read-failure", "private answer");

    Connection::open(fixture.db())
        .unwrap()
        .execute_batch("DROP TABLE messages;")
        .unwrap();

    assert!(memory
        .export_conversation_for_owner("local", "export-read-failure")
        .is_err());
    assert!(memory
        .export_conversation_for_owner("foreign-owner", "export-read-failure")
        .unwrap()
        .is_none());
    assert!(memory
        .export_conversation_for_owner("local", "missing-export")
        .unwrap()
        .is_none());
}

#[test]
fn provider_thread_schema_supports_multiple_providers_and_cascades_on_delete() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "thread-map", "hello");

    {
        let connection = memory.lock().unwrap();
        let upsert = "INSERT INTO provider_threads(
                conversation_id, provider, thread_url, synced_through_message_id, model, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(conversation_id, provider) DO UPDATE SET
                thread_url=excluded.thread_url,
                synced_through_message_id=excluded.synced_through_message_id,
                model=excluded.model,
                updated_at=excluded.updated_at";
        connection
            .execute(
                upsert,
                rusqlite::params![
                    "thread-map",
                    "chatgpt",
                    "https://chatgpt.com/c/thread-one",
                    "message-1",
                    "gpt-4o",
                    100,
                ],
            )
            .unwrap();
        connection
            .execute(
                upsert,
                rusqlite::params![
                    "thread-map",
                    "chatgpt",
                    "https://chatgpt.com/c/thread-two",
                    "message-2",
                    "gpt-4o",
                    200,
                ],
            )
            .unwrap();
        connection
            .execute(
                upsert,
                rusqlite::params![
                    "thread-map",
                    "claude",
                    "https://claude.ai/chat/thread-claude",
                    "message-3",
                    "claude-sonnet",
                    150,
                ],
            )
            .unwrap();

        let chatgpt_url: String = connection
            .query_row(
                "SELECT thread_url FROM provider_threads WHERE conversation_id=?1 AND provider=?2",
                ["thread-map", "chatgpt"],
                |row| row.get(0),
            )
            .unwrap();
        let claude_url: String = connection
            .query_row(
                "SELECT thread_url FROM provider_threads WHERE conversation_id=?1 AND provider=?2",
                ["thread-map", "claude"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(chatgpt_url, "https://chatgpt.com/c/thread-two");
        assert_eq!(claude_url, "https://claude.ai/chat/thread-claude");
    }

    assert!(memory.delete_conversation("thread-map").unwrap());
    let connection = memory.lock().unwrap();
    let remaining: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM provider_threads WHERE conversation_id=?1",
            ["thread-map"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn schema_v1_database_migrates_provider_thread_map_without_losing_conversations() {
    let fixture = Fixture::new();
    {
        let connection = Connection::open(fixture.db()).unwrap();
        connection
            .execute_batch(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE conversations (
                    id TEXT PRIMARY KEY NOT NULL,
                    provider TEXT,
                    tab_id TEXT
                 );
                 CREATE TABLE messages (
                    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                    position INTEGER NOT NULL CHECK(position >= 0),
                    role TEXT NOT NULL,
                    content TEXT NOT NULL,
                    PRIMARY KEY(conversation_id, position)
                 );
                 CREATE TABLE metadata (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL);
                 INSERT INTO conversations(id,provider,tab_id) VALUES('existing','chatgpt','tab-existing');
                 INSERT INTO messages(conversation_id,position,role,content) VALUES('existing',0,'user','keep me');
                 INSERT INTO metadata(key,value) VALUES('legacy_import_complete','1');
                 PRAGMA application_id=1128748877;
                 PRAGMA user_version=1;",
            )
            .unwrap();
    }

    let memory = open(&fixture.db(), None).unwrap();
    assert_eq!(
        memory.conversation("existing").unwrap().unwrap().messages,
        vec![m("user", "keep me")]
    );
    let connection = memory.lock().unwrap();
    let mapped_threads: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM provider_threads WHERE conversation_id=?1",
            ["existing"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mapped_threads, 0);
    drop(connection);
    let version: i64 = memory
        .lock()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
    let memory_tables: i64 = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('memory_settings','memory_items')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(memory_tables, 2, "v1 migration must create memory tables");
    let activity: i64 = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT last_activity_at FROM conversations WHERE id=?1",
            ["existing"],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        activity > 0,
        "migration should start retention from migration time"
    );
    let owner: String = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT owner_key_id FROM conversations WHERE id='existing'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        owner, "local",
        "legacy rows must remain in the local tenant"
    );
    assert_eq!(memory.purge_expired_conversations(1).unwrap(), 0);
}

#[test]
fn conversation_listing_is_paged_and_reports_message_counts() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "list-alpha", "alpha");
    store(&memory, "list-bravo", "bravo");
    store(&memory, "list-charlie", "charlie");

    let first = memory.list_conversations(2, 0).unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].id, "list-alpha");
    assert_eq!(first[0].provider.as_deref(), Some("chatgpt"));
    assert_eq!(first[0].message_count, 2);

    let second = memory.list_conversations(2, 2).unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].id, "list-charlie");
    assert!(memory.list_conversations(0, 0).unwrap().is_empty());
}

#[test]
fn sqlite_checkpoint_is_safe_after_durable_turns_and_can_repeat() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    memory
        .store_turn(
            "shutdown-checkpoint".into(),
            vec![m("user", "persist before shutdown")],
            m("assistant", "persisted"),
            "chatgpt".into(),
            "tab".into(),
        )
        .unwrap();

    memory.checkpoint().unwrap();
    memory.checkpoint().unwrap();

    let conversation = memory
        .export_conversation("shutdown-checkpoint")
        .unwrap()
        .unwrap();
    assert_eq!(
        conversation.messages,
        vec![
            m("user", "persist before shutdown"),
            m("assistant", "persisted")
        ],
    );
}

#[test]
fn provider_thread_mapping_is_provider_scoped_and_survives_restart() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        store(&memory, "thread-api", "seed");
        memory
            .upsert_provider_thread(&ProviderThread {
                conversation_id: "thread-api".into(),
                provider: "chatgpt".into(),
                thread_url: "https://chatgpt.com/c/thread-a".into(),
                synced_through_message_id: Some("message-3".into()),
                model: Some("gpt-4o".into()),
                updated_at: 100,
            })
            .unwrap();
        memory
            .upsert_provider_thread(&ProviderThread {
                conversation_id: "thread-api".into(),
                provider: "claude".into(),
                thread_url: "https://claude.ai/chat/thread-b".into(),
                synced_through_message_id: None,
                model: Some("claude-sonnet".into()),
                updated_at: 101,
            })
            .unwrap();
        let updated = ProviderThread {
            conversation_id: "thread-api".into(),
            provider: "chatgpt".into(),
            thread_url: "https://chatgpt.com/c/thread-a".into(),
            synced_through_message_id: Some("message-4".into()),
            model: Some("gpt-4o".into()),
            updated_at: 102,
        };
        memory.upsert_provider_thread(&updated).unwrap();
        assert_eq!(
            memory.get_provider_thread("thread-api", "chatgpt").unwrap(),
            Some(updated)
        );
        assert!(memory
            .get_provider_thread("thread-api", "gemini")
            .unwrap()
            .is_none());
    }

    let reopened = fixture.open();
    assert_eq!(
        reopened
            .get_provider_thread("thread-api", "claude")
            .unwrap()
            .unwrap()
            .thread_url,
        "https://claude.ai/chat/thread-b"
    );
}

#[test]
fn interleaved_conversations_keep_distinct_provider_threads_across_restart() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        store(&memory, "interleaved-a", "conversation A");
        store(&memory, "interleaved-b", "conversation B");

        for (conversation_id, thread_url, marker) in [
            (
                "interleaved-a",
                "https://chatgpt.com/c/thread-a",
                "fingerprint-a",
            ),
            (
                "interleaved-b",
                "https://chatgpt.com/c/thread-b",
                "fingerprint-b",
            ),
        ] {
            memory
                .upsert_provider_thread(&ProviderThread {
                    conversation_id: conversation_id.into(),
                    provider: "chatgpt".into(),
                    thread_url: thread_url.into(),
                    synced_through_message_id: Some(marker.into()),
                    model: Some("gpt-4o".into()),
                    updated_at: 200,
                })
                .unwrap();
        }

        // Interleave updates as requests from A and B would: neither
        // conversation may overwrite the other one's provider-side thread.
        memory
            .upsert_provider_thread(&ProviderThread {
                conversation_id: "interleaved-b".into(),
                provider: "chatgpt".into(),
                thread_url: "https://chatgpt.com/c/thread-b".into(),
                synced_through_message_id: Some("fingerprint-b2".into()),
                model: Some("gpt-4o".into()),
                updated_at: 202,
            })
            .unwrap();

        assert_eq!(
            memory
                .get_provider_thread("interleaved-a", "chatgpt")
                .unwrap()
                .unwrap()
                .thread_url,
            "https://chatgpt.com/c/thread-a"
        );
        assert_eq!(
            memory
                .get_provider_thread("interleaved-b", "chatgpt")
                .unwrap()
                .unwrap()
                .synced_through_message_id
                .as_deref(),
            Some("fingerprint-b2")
        );
    }

    let reopened = fixture.open();
    assert_eq!(
        reopened
            .get_provider_thread("interleaved-a", "chatgpt")
            .unwrap()
            .unwrap()
            .thread_url,
        "https://chatgpt.com/c/thread-a"
    );
    assert_eq!(
        reopened
            .get_provider_thread("interleaved-b", "chatgpt")
            .unwrap()
            .unwrap()
            .thread_url,
        "https://chatgpt.com/c/thread-b"
    );
}

#[test]
fn retention_purge_removes_expired_conversations_and_cascades_threads() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "expired-conversation", "expired");

    {
        let connection = memory.lock().unwrap();
        connection
            .execute(
                "INSERT INTO provider_threads(conversation_id,provider,thread_url,updated_at)
                 VALUES(?1,?2,?3,?4)",
                rusqlite::params![
                    "expired-conversation",
                    "chatgpt",
                    "https://example.test/thread",
                    1_i64
                ],
            )
            .unwrap();
    }

    assert_eq!(memory.purge_expired_conversations(i64::MAX).unwrap(), 1);
    assert!(memory
        .export_conversation("expired-conversation")
        .unwrap()
        .is_none());
    let connection = memory.lock().unwrap();
    let thread_count: i64 = connection
        .query_row("SELECT COUNT(*) FROM provider_threads", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(thread_count, 0);
}

#[test]
fn conversations_and_provider_threads_are_isolated_by_api_key_owner() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    memory
        .store_turn_for_owner(
            "alpha",
            "tenant-chat-1".into(),
            vec![m("user", "private prompt")],
            m("assistant", "private answer"),
            "chatgpt".into(),
            "tab-tenant".into(),
        )
        .unwrap();
    memory
        .upsert_provider_thread_for_owner(
            "alpha",
            &ProviderThread {
                conversation_id: "tenant-chat-1".into(),
                provider: "chatgpt".into(),
                thread_url: "https://chatgpt.com/c/private-thread".into(),
                synced_through_message_id: Some("message-1".into()),
                model: Some("gpt-4o".into()),
                updated_at: 100,
            },
        )
        .unwrap();

    assert!(memory
        .build_context_for_owner("bravo", Some("tenant-chat-1"), &[])
        .is_err());
    assert!(memory
        .has_history_for_owner("alpha", "tenant-chat-1")
        .unwrap());
    assert!(!memory
        .has_history_for_owner("bravo", "tenant-chat-1")
        .unwrap());
    for id in ["tenant-chat-1", "missing-chat-1"] {
        assert!(memory
            .export_conversation_for_owner("bravo", id)
            .unwrap()
            .is_none());
    }
    assert!(memory
        .list_conversations_for_owner("bravo", 100, 0)
        .unwrap()
        .is_empty());
    assert_eq!(
        memory
            .get_provider_for_owner("alpha", "tenant-chat-1")
            .unwrap()
            .as_deref(),
        Some("chatgpt")
    );
    assert!(memory
        .get_provider_for_owner("bravo", "tenant-chat-1")
        .unwrap()
        .is_none());
    assert!(!memory
        .delete_conversation_for_owner("bravo", "tenant-chat-1")
        .unwrap());
    assert!(memory
        .get_provider_thread_for_owner("bravo", "tenant-chat-1", "chatgpt")
        .unwrap()
        .is_none());
    assert!(memory
        .store_turn_for_owner(
            "bravo",
            "tenant-chat-1".into(),
            vec![m("user", "attempted takeover")],
            m("assistant", "must not persist"),
            "claude".into(),
            "tab-other".into(),
        )
        .is_err());
    assert_eq!(
        memory
            .export_conversation_for_owner("alpha", "tenant-chat-1")
            .unwrap()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .content,
        "private answer"
    );
    assert!(memory
        .delete_conversation_for_owner("alpha", "tenant-chat-1")
        .unwrap());
}

#[test]
fn schema_v3_migration_assigns_existing_conversations_to_local_owner() {
    let fixture = Fixture::new();
    {
        let connection = rusqlite::Connection::open(fixture.db()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE conversations (
                    id TEXT PRIMARY KEY NOT NULL,
                    provider TEXT,
                    tab_id TEXT,
                    last_activity_at INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE messages (
                    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                    position INTEGER NOT NULL CHECK(position >= 0),
                    role TEXT NOT NULL,
                    content TEXT NOT NULL,
                    PRIMARY KEY(conversation_id, position)
                 );
                 CREATE TABLE metadata (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL);
                 CREATE TABLE provider_threads (
                    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                    provider TEXT NOT NULL,
                    thread_url TEXT NOT NULL,
                    synced_through_message_id TEXT,
                    model TEXT,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY(conversation_id, provider)
                 );
                 INSERT INTO conversations(id,provider,tab_id,last_activity_at)
                    VALUES('legacy-v3','chatgpt','tab-v3',123);
                 INSERT INTO messages(conversation_id,position,role,content)
                    VALUES('legacy-v3',0,'user','preserve this turn');
                 INSERT INTO metadata(key,value) VALUES('legacy_import_complete','1');
                 PRAGMA application_id=1128748877;
                 PRAGMA user_version=3;",
            )
            .unwrap();
    }

    let memory = open(&fixture.db(), None).unwrap();
    let owner: String = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT owner_key_id FROM conversations WHERE id='legacy-v3'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, "local");
    assert_eq!(
        memory
            .export_conversation_for_owner("local", "legacy-v3")
            .unwrap()
            .unwrap()
            .messages[0]
            .content,
        "preserve this turn"
    );
    let version: i64 = memory
        .lock()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
    let memory_tables: i64 = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('memory_settings','memory_items')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(memory_tables, 2, "v3 migration must create memory tables");
}

#[test]
fn context_budget_estimate_handles_multibyte_text_conservatively() {
    let ascii = "hello world";
    let cjk = "你好世界你好世界";
    let emoji = "🙂🙂🙂🙂";
    assert!(
        crate::context::estimate_message_tokens(cjk)
            >= crate::context::estimate_message_tokens(ascii)
    );
    assert!(crate::context::estimate_message_tokens(emoji) > 0);

    let fixture = Fixture::new();
    let mut memory = fixture.open();
    memory.max_tokens = 12;
    memory
        .store_turn(
            "unicode-budget".into(),
            vec![m("user", "你好世界你好世界你好世界你好世界")],
            m("assistant", "🙂🙂🙂🙂🙂🙂🙂🙂"),
            "chatgpt".into(),
            "tab".into(),
        )
        .unwrap();
    let (_, context) = memory.build_context(Some("unicode-budget"), &[]).unwrap();
    assert!(!context.is_empty());
    assert!(
        context
            .iter()
            .map(|msg| crate::context::estimate_message_tokens(&msg.content) + 8)
            .sum::<usize>()
            <= 12
            || context.len() == 1
    );
}

#[test]
fn rolling_summary_persists_and_context_keeps_recent_messages() {
    let fixture = Fixture::new();
    let memory = fixture.open();

    for index in 0..12 {
        memory
            .store_turn(
                "rolling-summary".into(),
                vec![m(
                    "user",
                    &format!("user turn {index}: details that should remain in durable history"),
                )],
                m(
                    "assistant",
                    &format!("assistant response {index}: durable response details"),
                ),
                "chatgpt".into(),
                "tab".into(),
            )
            .unwrap();
    }

    let (prompt, context) = memory.build_context(Some("rolling-summary"), &[]).unwrap();
    assert!(
        prompt.contains("Conversation summary of earlier turns:"),
        "long conversations should include the persisted rolling summary"
    );
    assert!(
        context
            .iter()
            .any(|message| message.content.contains("user turn 11")),
        "the latest user turn must remain verbatim"
    );
    assert!(
        context
            .iter()
            .any(|message| message.content.contains("assistant response 11")),
        "the latest assistant response must remain verbatim"
    );

    drop(memory);
    let reopened = fixture.open();
    let (reopened_prompt, _) = reopened
        .build_context(Some("rolling-summary"), &[])
        .unwrap();
    assert!(
        reopened_prompt.contains("Conversation summary of earlier turns:"),
        "summary metadata should survive database restart"
    );
}

#[test]
fn schema_v4_migration_adds_summary_table_without_losing_tenant_data() {
    let fixture = Fixture::new();
    let connection = Connection::open(fixture.db()).unwrap();
    connection
        .execute_batch(
            "PRAGMA application_id=0x4347574d;
             PRAGMA user_version=4;
             CREATE TABLE conversations (
                 id TEXT PRIMARY KEY NOT NULL,
                 provider TEXT,
                 tab_id TEXT,
                 last_activity_at INTEGER NOT NULL DEFAULT 0,
                 owner_key_id TEXT NOT NULL DEFAULT 'local'
             );
             CREATE TABLE messages (
                 conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                 position INTEGER NOT NULL CHECK(position >= 0),
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 PRIMARY KEY(conversation_id, position)
             );
             CREATE TABLE metadata (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL);
             CREATE TABLE provider_threads (
                 conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                 provider TEXT NOT NULL,
                 thread_url TEXT NOT NULL,
                 synced_through_message_id TEXT,
                 model TEXT,
                 updated_at INTEGER NOT NULL,
                 PRIMARY KEY(conversation_id, provider)
             );
             CREATE INDEX conversations_owner_key_id_idx ON conversations(owner_key_id, id);
             INSERT INTO metadata(key,value) VALUES('legacy_import_complete','1');
             INSERT INTO conversations(id,provider,tab_id,last_activity_at,owner_key_id)
                 VALUES('v4-tenant','chatgpt','tab-v4',123,'tenant-a');
             INSERT INTO messages(conversation_id,position,role,content)
                 VALUES('v4-tenant',0,'user','preserve this v4 message');",
        )
        .unwrap();
    drop(connection);

    let memory = open(&fixture.db(), None).unwrap();
    let version: i64 = memory
        .lock()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
    let memory_tables: i64 = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('memory_settings','memory_items')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(memory_tables, 2, "v4 migration must create memory tables");
    let owner: String = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT owner_key_id FROM conversations WHERE id='v4-tenant'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, "tenant-a");
    let summary_table: i64 = memory
        .lock()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='conversation_summaries'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(summary_table, 1);
    assert_eq!(
        memory
            .export_conversation_for_owner("tenant-a", "v4-tenant")
            .unwrap()
            .unwrap()
            .messages[0]
            .content,
        "preserve this v4 message"
    );
}

#[test]
fn context_snapshot_returns_stored_transcript_for_provider_retry_reuse() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    let stored = vec![
        m("user", "previous question"),
        m("assistant", "previous answer"),
    ];
    memory
        .store_turn_for_owner_with_tab_id(
            "key:transcript",
            "transcript-conversation".to_owned(),
            vec![stored[0].clone()],
            stored[1].clone(),
            "chatgpt".to_owned(),
            None,
        )
        .unwrap();

    let (prompt, _windowed, has_history, transcript) = memory
        .build_context_for_owner_with_transcript(
            "key:transcript",
            Some("transcript-conversation"),
            &[m("user", "next question")],
        )
        .unwrap();

    assert!(has_history);
    assert!(prompt.contains("previous question"));
    assert_eq!(transcript, stored);
}

#[tokio::test]
async fn async_turn_persistence_runs_and_commits_transactionally() {
    let fixture = Fixture::new();
    let memory = Arc::new(fixture.open());
    memory
        .clone()
        .store_turn_for_owner_with_tab_id_blocking(
            "key:async".to_owned(),
            "async-persisted-conversation".to_owned(),
            vec![m("user", "hello from async persistence")],
            m("assistant", "persisted response"),
            "chatgpt".to_owned(),
            None,
        )
        .await
        .unwrap();

    let conversation = memory
        .conversation_for_owner("key:async", "async-persisted-conversation")
        .unwrap()
        .unwrap();
    assert_eq!(
        conversation.messages,
        vec![
            m("user", "hello from async persistence"),
            m("assistant", "persisted response")
        ]
    );
    assert_eq!(conversation.tab_id, None);
}

#[tokio::test]
async fn async_listing_and_retention_use_blocking_pool_and_preserve_owner_scope() {
    let fixture = Fixture::new();
    let memory = Arc::new(fixture.open());
    store(&memory, "async-list-owner-a", "owner A");
    memory
        .store_turn_for_owner_with_tab_id(
            "key:owner-b",
            "async-list-owner-b".into(),
            vec![m("user", "private to owner B")],
            m("assistant", "response"),
            "chatgpt".into(),
            None,
        )
        .unwrap();

    let listed = memory
        .clone()
        .list_conversations_for_owner_blocking("local".to_owned(), 10, 0)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "async-list-owner-a");

    let deleted = memory
        .clone()
        .purge_expired_conversations_blocking(i64::MAX)
        .await
        .unwrap();
    assert_eq!(deleted, 2);

    let remaining = memory
        .clone()
        .list_conversations_for_owner_blocking("local".to_owned(), 10, 0)
        .await
        .unwrap();
    assert!(remaining.is_empty());
    let other_owner = memory
        .clone()
        .list_conversations_for_owner_blocking("key:owner-b".to_owned(), 10, 0)
        .await
        .unwrap();
    assert!(other_owner.is_empty());
}

#[test]
fn completed_turn_without_real_tab_does_not_persist_synthetic_tab_id() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    memory
        .store_turn_for_owner_with_tab_id(
            "key:test",
            "conversation-without-tab".into(),
            vec![m("user", "hello")],
            m("assistant", "hi"),
            "chatgpt".into(),
            None,
        )
        .unwrap();

    let conversation = memory
        .conversation_for_owner("key:test", "conversation-without-tab")
        .unwrap()
        .unwrap();
    assert_eq!(conversation.tab_id, None);
}

#[test]
fn file_backed_database_uses_wal_and_configured_busy_timeout() {
    use super::sqlite::open;
    use std::time::{SystemTime, UNIX_EPOCH};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock should be after UNIX epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "chat-gateway-sqlite-settings-{}-{nonce}.db",
        std::process::id()
    ));
    let connection = open(Some(&path), None).expect("database should initialize");

    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode should be readable");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let busy_timeout_ms: i64 = connection
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .expect("busy timeout should be readable");
    assert_eq!(busy_timeout_ms, 30_000);

    // These are connection-scoped SQLite guarantees, so check them on the
    // actual connection returned to callers rather than only in migration SQL.
    let foreign_keys: i64 = connection
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("foreign-key enforcement should be readable");
    assert_eq!(foreign_keys, 1);

    let synchronous: i64 = connection
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .expect("synchronous mode should be readable");
    assert_eq!(
        synchronous, 2,
        "FULL synchronous durability must be enabled"
    );

    drop(connection);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn schema_v6_migration_clears_synthetic_tabs_and_preserves_real_metadata_and_history() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        store(&memory, "synthetic-migration", "keep synthetic history");
        store(&memory, "real-tab-migration", "keep real-tab history");
        let connection = memory.lock().unwrap();
        connection
            .execute_batch(
                "DROP TRIGGER message_fingerprint_on_insert;
                  DROP TRIGGER message_fingerprint_on_update;
                  DROP TRIGGER message_fingerprint_on_delete;
                  DROP TABLE message_fingerprints;
                  DROP TRIGGER memory_consent_on_insert;
                  DROP TRIGGER memory_consent_on_update;
                  DROP TRIGGER memory_revision_on_update;
                  ALTER TABLE memory_settings DROP COLUMN consent_epoch;
                  ALTER TABLE memory_items DROP COLUMN revision;
                  DROP TRIGGER conversation_admission_on_insert;
                  DROP TABLE conversation_admissions;
                  DROP TRIGGER conversation_identity_on_insert;
                 DROP TABLE conversation_identities;
                 ALTER TABLE conversations ADD COLUMN tab_id TEXT;",
            )
            .unwrap();
        connection
            .execute(
                "UPDATE conversations SET tab_id=?1 WHERE id=?2",
                rusqlite::params!["https://chatgpt.com/c/real-thread", "real-tab-migration"],
            )
            .unwrap();
        connection.pragma_update(None, "user_version", 6).unwrap();
    }

    let migrated = fixture.open();
    assert_eq!(migrated.get_tab("synthetic-migration").unwrap(), None);
    assert_eq!(
        migrated.get_tab("real-tab-migration").unwrap().as_deref(),
        None
    );
    assert_eq!(
        migrated
            .conversation("synthetic-migration")
            .unwrap()
            .unwrap()
            .messages,
        vec![
            m("user", "keep synthetic history"),
            m("assistant", "answer keep synthetic history")
        ]
    );
    assert_eq!(
        migrated
            .conversation("real-tab-migration")
            .unwrap()
            .unwrap()
            .messages,
        vec![
            m("user", "keep real-tab history"),
            m("assistant", "answer keep real-tab history")
        ]
    );
    let version: i64 = migrated
        .lock()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
}

#[test]
fn legacy_synthetic_tab_id_is_cleared_on_next_persisted_turn() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "legacy-tab", "first");
    assert_eq!(memory.get_tab("legacy-tab").unwrap().as_deref(), None);

    memory
        .store_turn_for_owner_with_tab_id(
            "local",
            "legacy-tab".into(),
            vec![m("user", "second")],
            m("assistant", "answer second"),
            "chatgpt".into(),
            None,
        )
        .unwrap();

    assert_eq!(memory.get_tab("legacy-tab").unwrap(), None);
    assert_eq!(
        memory
            .conversation("legacy-tab")
            .unwrap()
            .unwrap()
            .messages
            .len(),
        4
    );
}

#[test]
fn concurrent_independent_connections_preserve_all_turns() {
    let fixture = Fixture::new();
    // Initialize the schema before releasing concurrent openers.
    drop(fixture.open());
    let workers = 6;
    let barrier = Arc::new(Barrier::new(workers));
    let mut joins = Vec::new();

    for index in 0..workers {
        let db = fixture.db();
        let json = fixture.json();
        let barrier = Arc::clone(&barrier);
        joins.push(thread::spawn(move || {
            let memory = open(&db, Some(&json)).expect("concurrent connection should open");
            barrier.wait();
            let id = format!("concurrent-{index}");
            memory
                .store_turn(
                    id.clone(),
                    vec![m("user", &format!("question-{index}"))],
                    m("assistant", &format!("answer-{index}")),
                    "chatgpt".into(),
                    format!("real-tab-{index}"),
                )
                .expect("concurrent turn should commit");
            id
        }));
    }

    let ids = joins
        .into_iter()
        .map(|join| join.join().expect("worker should not panic"))
        .collect::<Vec<_>>();
    let memory = fixture.open();
    for (index, id) in ids.iter().enumerate() {
        let conversation = memory
            .conversation(id)
            .expect("conversation read should succeed")
            .expect("committed conversation should exist");
        assert_eq!(
            conversation.messages,
            vec![
                m("user", &format!("question-{index}")),
                m("assistant", &format!("answer-{index}"))
            ]
        );
    }
}

#[test]
fn provider_thread_mapping_survives_gateway_restart() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        store(&memory, "thread-restart", "first");
        memory
            .upsert_provider_thread(&ProviderThread {
                conversation_id: "thread-restart".into(),
                provider: "chatgpt".into(),
                thread_url: "https://chatgpt.com/c/persisted-thread".into(),
                synced_through_message_id: Some("transcript-fingerprint".into()),
                model: Some("gpt-test".into()),
                updated_at: 1_798_000_000,
            })
            .unwrap();
    }

    let reopened = fixture.open();
    assert_eq!(
        reopened
            .get_provider_thread("thread-restart", "chatgpt")
            .unwrap(),
        Some(ProviderThread {
            conversation_id: "thread-restart".into(),
            provider: "chatgpt".into(),
            thread_url: "https://chatgpt.com/c/persisted-thread".into(),
            synced_through_message_id: Some("transcript-fingerprint".into()),
            model: Some("gpt-test".into()),
            updated_at: 1_798_000_000,
        })
    );
    assert_eq!(
        reopened
            .get_provider_thread("thread-restart", "claude")
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn async_conversation_store_bounds_history_and_enforces_owner_scope() {
    let fixture = Fixture::new();
    let store = Arc::new(fixture.open());
    store
        .clone()
        .persist_turn(
            "owner-bounded".to_string(),
            "conversation-bounded".to_string(),
            vec![m("user", "first"), m("user", "second")],
            m("assistant", "latest"),
            "chatgpt".to_string(),
            None,
        )
        .await
        .unwrap();

    let tail = store
        .clone()
        .read_history(
            "owner-bounded".to_string(),
            "conversation-bounded".to_string(),
            2,
        )
        .await
        .unwrap();
    assert_eq!(tail, vec![m("user", "second"), m("assistant", "latest")]);
    assert!(store
        .read_history(
            "different-owner".to_string(),
            "conversation-bounded".to_string(),
            2,
        )
        .await
        .is_err());
}

#[tokio::test]
async fn async_conversation_store_reads_and_persists_on_blocking_pool() {
    let fixture = Fixture::new();
    let store = Arc::new(fixture.open());
    store
        .clone()
        .persist_turn(
            "owner-async".to_string(),
            "conversation-async".to_string(),
            vec![m("user", "hello")],
            m("assistant", "hi"),
            "chatgpt".to_string(),
            None,
        )
        .await
        .unwrap();
    let transcript = store
        .read_transcript("owner-async".to_string(), "conversation-async".to_string())
        .await
        .unwrap();
    assert_eq!(transcript, vec![m("user", "hello"), m("assistant", "hi")]);
}

#[test]
fn version_seven_migration_clears_synthetic_tab_id_and_preserves_history() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        store(&memory, "migration-tab", "preserve-this-history");
        store(&memory, "migration-real-tab", "preserve-real-tab-history");
        store(
            &memory,
            "migration-uppercase-tab",
            "preserve-uppercase-tab-history",
        );
    }

    // Simulate a pre-v8 database with legacy tab identifiers.
    {
        let connection = rusqlite::Connection::open(fixture.db()).unwrap();
        connection
            .execute_batch(
                "DROP TRIGGER message_fingerprint_on_insert;
                  DROP TRIGGER message_fingerprint_on_update;
                  DROP TRIGGER message_fingerprint_on_delete;
                  DROP TABLE message_fingerprints;
                  DROP TRIGGER memory_consent_on_insert;
                  DROP TRIGGER memory_consent_on_update;
                  DROP TRIGGER memory_revision_on_update;
                  ALTER TABLE memory_settings DROP COLUMN consent_epoch;
                  ALTER TABLE memory_items DROP COLUMN revision;
                  DROP TRIGGER conversation_admission_on_insert;
                  DROP TABLE conversation_admissions;
                  DROP TRIGGER conversation_identity_on_insert;
                 DROP TABLE conversation_identities;
                 ALTER TABLE conversations ADD COLUMN tab_id TEXT;",
            )
            .unwrap();
        connection
            .execute(
                "UPDATE conversations SET tab_id = ?1 WHERE id = ?2",
                rusqlite::params!["tab-synthetic", "migration-tab"],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE conversations SET tab_id = ?1 WHERE id = ?2",
                rusqlite::params!["real-browser-tab", "migration-real-tab"],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE conversations SET tab_id = ?1 WHERE id = ?2",
                rusqlite::params!["TAB-real-browser-tab", "migration-uppercase-tab"],
            )
            .unwrap();
        connection.execute(
            "INSERT INTO provider_threads(conversation_id,provider,thread_url,synced_through_message_id,model,updated_at)
             VALUES('migration-tab','chatgpt','https://chatgpt.com/c/migration','message-1','gpt-test',123)",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO conversation_summaries(conversation_id,summary,covered_through_position,updated_at)
             VALUES('migration-tab','preserve this summary',1,123)",
            [],
        ).unwrap();
        connection.pragma_update(None, "user_version", 7).unwrap();
    }

    let migrated = fixture.open();
    let version: i64 = migrated
        .lock()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
    let columns: Vec<String> = migrated
        .lock()
        .unwrap()
        .prepare("PRAGMA table_info(conversations)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        !columns.iter().any(|column| column == "tab_id"),
        "schema v8 must remove the tab_id column"
    );
    let connection = migrated.lock().unwrap();
    let thread_count: i64 = connection
        .query_row(
            "SELECT count(*) FROM provider_threads WHERE conversation_id=?1",
            ["migration-tab"],
            |row| row.get(0),
        )
        .unwrap();
    let summary: String = connection
        .query_row(
            "SELECT summary FROM conversation_summaries WHERE conversation_id=?1",
            ["migration-tab"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        thread_count, 1,
        "migration must preserve provider-thread rows and foreign keys"
    );
    assert_eq!(
        summary, "preserve this summary",
        "migration must preserve rolling summaries"
    );
    drop(connection);
    assert_eq!(migrated.get_tab("migration-tab").unwrap(), None);
    assert_eq!(
        migrated.get_tab("migration-real-tab").unwrap().as_deref(),
        None
    );
    assert_eq!(
        migrated.get_tab("migration-uppercase-tab").unwrap(),
        None,
        "schema v8 must remove all persisted tab metadata, including real tab IDs"
    );
    assert_eq!(
        migrated
            .conversation("migration-tab")
            .unwrap()
            .unwrap()
            .messages,
        vec![
            m("user", "preserve-this-history"),
            m("assistant", "answer preserve-this-history")
        ]
    );
}

#[tokio::test]
async fn async_conversation_store_contract_persists_bounded_owner_scoped_history() {
    let store: Arc<dyn ConversationStore> = Arc::new(UnifiedMemory::new(8000));
    store
        .clone()
        .persist_turn(
            "owner-a".to_owned(),
            "conversation-a".to_owned(),
            vec![
                ChatMessage {
                    role: "user".to_owned(),
                    content: "first".to_owned(),
                },
                ChatMessage {
                    role: "user".to_owned(),
                    content: "second".to_owned(),
                },
            ],
            ChatMessage {
                role: "assistant".to_owned(),
                content: "answer".to_owned(),
            },
            "provider-a".to_owned(),
            None,
        )
        .await
        .expect("turn should persist through the async contract");

    let transcript = store
        .clone()
        .read_transcript("owner-a".to_owned(), "conversation-a".to_owned())
        .await
        .expect("full transcript should be readable");
    assert_eq!(
        transcript,
        vec![
            m("user", "first"),
            m("user", "second"),
            m("assistant", "answer"),
        ],
        "the full transcript must preserve message order and not inherit a prior bounded-read limit"
    );

    let bounded = store
        .clone()
        .read_history("owner-a".to_owned(), "conversation-a".to_owned(), 2)
        .await
        .expect("bounded history should be readable");
    assert_eq!(
        bounded,
        vec![
            ChatMessage {
                role: "user".to_owned(),
                content: "second".to_owned(),
            },
            ChatMessage {
                role: "assistant".to_owned(),
                content: "answer".to_owned(),
            },
        ]
    );

    let other_owner = store
        .clone()
        .read_history("owner-b".to_owned(), "conversation-a".to_owned(), 10)
        .await;
    assert!(other_owner.is_err(), "cross-owner reads must fail closed");
}

#[tokio::test]
async fn async_conversation_store_concurrent_turns_are_transactionally_preserved() {
    let store: Arc<dyn ConversationStore> = Arc::new(UnifiedMemory::new(8000));

    let (first, second) = tokio::join!(
        store.clone().persist_turn(
            "owner-a".to_owned(),
            "conversation-a".to_owned(),
            vec![m("user", "first request")],
            m("assistant", "first answer"),
            "provider-a".to_owned(),
            None,
        ),
        store.clone().persist_turn(
            "owner-a".to_owned(),
            "conversation-a".to_owned(),
            vec![m("user", "second request")],
            m("assistant", "second answer"),
            "provider-a".to_owned(),
            None,
        ),
    );
    first.expect("first concurrent turn should commit");
    second.expect("second concurrent turn should commit");

    let history = store
        .clone()
        .read_transcript("owner-a".to_owned(), "conversation-a".to_owned())
        .await
        .expect("committed transcript should be readable");

    for expected in [
        m("user", "first request"),
        m("assistant", "first answer"),
        m("user", "second request"),
        m("assistant", "second answer"),
    ] {
        assert!(
            history.contains(&expected),
            "concurrent persistence lost message: {expected:?}; history={history:?}"
        );
    }
    assert_eq!(history.len(), 4, "each turn must be committed exactly once");
    let first_pair = [m("user", "first request"), m("assistant", "first answer")];
    let second_pair = [m("user", "second request"), m("assistant", "second answer")];
    assert!(
        history.windows(2).any(|window| window == first_pair)
            && history.windows(2).any(|window| window == second_pair),
        "concurrent turn writes must keep each user/assistant pair contiguous: {history:?}"
    );
}

#[test]
fn v9_upgrade_allocates_durable_identity_and_recreation_changes_it() {
    let fixture = Fixture::new();
    let identity = |memory: &UnifiedMemory| -> (String, i64) {
        memory
            .lock()
            .unwrap()
            .query_row(
                "SELECT incarnation, generation FROM conversation_identities
                 WHERE conversation_id='identity-test'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    {
        let memory = fixture.open();
        store(&memory, "identity-test", "same content");
        memory
            .lock()
            .unwrap()
            .execute_batch(
                "DROP TRIGGER message_fingerprint_on_insert;
                  DROP TRIGGER message_fingerprint_on_update;
                  DROP TRIGGER message_fingerprint_on_delete;
                  DROP TABLE message_fingerprints;
                  DROP TRIGGER memory_consent_on_insert;
                  DROP TRIGGER memory_consent_on_update;
                  DROP TRIGGER memory_revision_on_update;
                  ALTER TABLE memory_settings DROP COLUMN consent_epoch;
                  ALTER TABLE memory_items DROP COLUMN revision;
                  DROP TRIGGER conversation_admission_on_insert;
                  DROP TABLE conversation_admissions;
                  DROP TRIGGER conversation_identity_on_insert;
                 DROP TABLE conversation_identities;
                 PRAGMA user_version=9;",
            )
            .unwrap();
    }
    let original = {
        let memory = fixture.open();
        assert_eq!(
            memory
                .conversation("identity-test")
                .unwrap()
                .unwrap()
                .messages,
            vec![
                m("user", "same content"),
                m("assistant", "answer same content")
            ]
        );
        let original = identity(&memory);
        assert_eq!(original.0.len(), 32);
        assert_eq!(original.1, 0);
        original
    };
    let first = fixture.open();
    let second = fixture.open();
    assert_eq!(identity(&first), original);
    store(&second, "identity-test", "next content");
    assert_eq!(identity(&first), (original.0.clone(), 1));
    assert!(!first
        .delete_conversation_for_owner("other-owner", "identity-test")
        .unwrap());
    assert_eq!(identity(&second), (original.0.clone(), 1));
    let before_delete = first.conversation("identity-test").unwrap().unwrap();
    assert!(first
        .delete_conversation_for_owner("local", "identity-test")
        .unwrap());
    let remaining: i64 = second
        .lock()
        .unwrap()
        .query_row("SELECT count(*) FROM conversation_identities", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(remaining, 0);
    store(&second, "identity-test", "same content");
    store(&second, "identity-test", "next content");
    let recreated = identity(&first);
    assert_ne!(recreated.0, original.0);
    assert_eq!(recreated.1, 2);
    assert_eq!(
        first.conversation("identity-test").unwrap(),
        Some(before_delete)
    );
}

#[tokio::test]
async fn v10_upgrade_preserves_identities_and_admissions_expire() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    store(&memory, "migration-a", "preserve");
    let identity = read_identity(&memory.lock().unwrap(), "migration-a").unwrap();
    let history = memory.conversation("migration-a").unwrap();
    memory
        .lock()
        .unwrap()
        .execute_batch(
            "DROP TRIGGER message_fingerprint_on_insert;
                  DROP TRIGGER message_fingerprint_on_update;
                  DROP TRIGGER message_fingerprint_on_delete;
                  DROP TABLE message_fingerprints;
                  DROP TRIGGER memory_consent_on_insert;
                  DROP TRIGGER memory_consent_on_update;
                  DROP TRIGGER memory_revision_on_update;
                  ALTER TABLE memory_settings DROP COLUMN consent_epoch;
                  ALTER TABLE memory_items DROP COLUMN revision;
                  DROP TRIGGER conversation_admission_on_insert;
             DROP TABLE conversation_admissions;
             PRAGMA user_version=10;",
        )
        .unwrap();
    drop(memory);
    let memory = Arc::new(fixture.open());
    assert_eq!(
        read_identity(&memory.lock().unwrap(), "migration-a").unwrap(),
        identity
    );
    assert_eq!(memory.conversation("migration-a").unwrap(), history);
    let snapshot = |memory: Arc<UnifiedMemory>| async move {
        memory
            .build_context_snapshot_async(
                "local".to_owned(),
                Some("pending-a".to_owned()),
                Vec::new(),
                8000,
            )
            .await
            .unwrap()
    };
    let first = snapshot(memory.clone()).await;
    drop(memory);
    let reopened = Arc::new(fixture.open());
    assert_eq!(snapshot(reopened.clone()).await.identity, first.identity);
    reopened
        .lock()
        .unwrap()
        .execute("UPDATE conversation_admissions SET expires_at=0", [])
        .unwrap();
    let next = snapshot(reopened.clone()).await;
    assert_ne!(next.identity, first.identity);
    assert!(reopened
        .clone()
        .persist_turn_from_snapshot(SnapshotTurn {
            owner_key_id: "local".to_owned(),
            conversation_id: "pending-a".to_owned(),
            user_msgs: vec![m("user", "stale")],
            assistant_msg: m("assistant", "stale answer"),
            provider: "chatgpt".to_owned(),
            expected_marker: transcript_marker(&first.context.3),
            expected_identity: first.identity,
        })
        .await
        .is_err());
    assert!(reopened.conversation("pending-a").unwrap().is_none());
}

#[test]
fn existing_snapshot_reads_committed_wal_view_without_writer_reservation() {
    let fixture = Fixture::new();
    let reader = fixture.open();
    let writer = fixture.open();
    store(&reader, "existing-a", "committed");
    let before = reader.conversation("existing-a").unwrap().unwrap();
    let expected_identity = read_identity(&reader.lock().unwrap(), "existing-a").unwrap();
    reader
        .lock()
        .unwrap()
        .busy_timeout(std::time::Duration::ZERO)
        .unwrap();

    let mut connection = writer.lock().unwrap();
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "UPDATE messages SET content='uncommitted' WHERE conversation_id='existing-a'",
        [],
    )
    .unwrap();

    // The independent writer is still holding its transaction. An IMMEDIATE
    // snapshot would fail SQLITE_BUSY with the reader's zero busy timeout.
    let snapshot = reader
        .build_context_snapshot("local", Some("existing-a"), &[], 8000, true)
        .unwrap();
    assert_eq!(snapshot.context.3, before.messages);
    assert_eq!(
        snapshot.identity,
        AdmissionIdentity::Existing(expected_identity)
    );
    assert!(reader
        .build_context_snapshot("foreign", Some("existing-a"), &[], 8000, true)
        .is_err());
    assert!(reader
        .build_context_snapshot("local", Some("absent-a"), &[], 8000, true)
        .is_err());
    let read_only = reader
        .build_context_snapshot("local", Some("absent-a"), &[], 8000, false)
        .unwrap();
    assert_eq!(read_only.identity, AdmissionIdentity::ReadOnly);
    tx.rollback().unwrap();
    let absent = reader
        .build_context_snapshot("local", Some("absent-a"), &[], 8000, true)
        .unwrap();
    assert!(matches!(absent.identity, AdmissionIdentity::Absent(_)));
}

#[test]
fn admission_escalation_rechecks_competing_creator_and_owner() {
    for creator in [Some("local"), Some("foreign"), None] {
        let fixture = Fixture::new();
        let reader = fixture.open();
        let writer = fixture.open();
        let id = "competing-creator";
        let mut boundary_calls = 0;
        let result = reader.build_context_snapshot_with_admission_boundary(
            "local",
            Some(id),
            &[],
            8000,
            true,
            || {
                boundary_calls += 1;
                if let Some(owner) = creator {
                    writer
                        .store_turn_for_owner(
                            owner,
                            id.to_owned(),
                            vec![m("user", "committed competing prompt")],
                            m("assistant", "committed competing answer"),
                            "chatgpt".to_owned(),
                            "tab".to_owned(),
                        )
                        .unwrap();
                }
            },
        );
        assert_eq!(boundary_calls, 1);
        match creator {
            Some("local") => {
                let snapshot = result.unwrap();
                let current = writer.conversation(id).unwrap().unwrap();
                assert_eq!(snapshot.context.3, current.messages);
                assert_eq!(
                    snapshot.identity,
                    AdmissionIdentity::Existing(
                        read_identity(&writer.lock().unwrap(), id).unwrap()
                    )
                );
            }
            Some("foreign") => {
                let error = result.err().expect("foreign creator must be denied");
                assert!(error.to_string().contains("another API key"));
            }
            None => {
                let snapshot = result.unwrap();
                assert!(snapshot.context.3.is_empty());
                assert!(matches!(snapshot.identity, AdmissionIdentity::Absent(_)));
            }
            Some(_) => unreachable!(),
        }
        let leases: i64 = reader
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM conversation_admissions WHERE conversation_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leases, if creator.is_none() { 1 } else { 0 });
    }
}

#[test]
fn compact_admission_rechecks_competing_creator_and_owner() {
    for creator in [Some("local"), Some("foreign"), None] {
        let fixture = Fixture::new();
        let reader = fixture.open();
        let writer = fixture.open();
        let id = "compact-competing-creator";
        let incoming = [m("user", "new prompt")];
        let mut boundary_calls = 0;
        let result = reader.build_compact_context_snapshot_with_admission_boundary(
            "local",
            Some(id),
            &incoming,
            8000,
            || {
                boundary_calls += 1;
                if let Some(owner) = creator {
                    writer
                        .store_turn_for_owner(
                            owner,
                            id.to_owned(),
                            vec![m("user", "committed competing prompt")],
                            m("assistant", "committed competing answer"),
                            "chatgpt".to_owned(),
                            "tab".to_owned(),
                        )
                        .unwrap();
                }
            },
        );
        assert_eq!(boundary_calls, 1);
        match creator {
            Some("local") => {
                let snapshot = result.unwrap();
                let current = writer.conversation(id).unwrap().unwrap();
                let (prompt, selected) = ContextBuilder::build(&current.messages, &incoming, 8000);
                assert_eq!(snapshot.context, (prompt, selected, true));
                assert_eq!(snapshot.marker, transcript_marker(&current.messages));
                assert_eq!(
                    snapshot.delta_prompt,
                    Some(crate::context::render_prompt(&incoming))
                );
                assert_eq!(
                    snapshot.identity,
                    AdmissionIdentity::Existing(
                        read_identity(&writer.lock().unwrap(), id).unwrap()
                    )
                );
            }
            Some("foreign") => {
                let error = result.err().expect("foreign creator must be denied");
                assert!(error.to_string().contains("another API key"));
            }
            None => {
                let snapshot = result.unwrap();
                assert!(!snapshot.context.2);
                assert_eq!(snapshot.marker, transcript_marker(&[]));
                assert!(snapshot.delta_prompt.is_none());
                assert!(matches!(snapshot.identity, AdmissionIdentity::Absent(_)));
            }
            Some(_) => unreachable!(),
        }
        let leases: i64 = reader
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM conversation_admissions WHERE conversation_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leases, if creator.is_none() { 1 } else { 0 });
        assert_eq!(reader.work_counts_for_test().context_transcript_loads, 0);
    }
}

#[test]
fn absent_admission_capacity_is_owner_scoped_and_read_only_context_does_not_reserve() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    let read_only = memory
        .build_context_for_owner_with_transcript_budget("local", Some("read-only-id"), &[], 8000)
        .unwrap();
    assert!(read_only.3.is_empty());
    let connection = memory.lock().unwrap();
    let count = || {
        connection
            .query_row("SELECT count(*) FROM conversation_admissions", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(count(), 0);
    for index in 0..128 {
        reserve_absent_admission(&connection, "local", &format!("reserved-{index}")).unwrap();
    }
    assert_eq!(count(), 128);
    assert!(reserve_absent_admission(&connection, "local", "overflow-id").is_err());
    assert!(reserve_absent_admission(&connection, "other", "overflow-id").is_ok());
    assert_eq!(count(), 129);
    connection
        .execute(
            "UPDATE conversation_admissions SET expires_at=0 WHERE owner_key_id='local'",
            [],
        )
        .unwrap();
    assert!(reserve_absent_admission(&connection, "local", "overflow-id").is_ok());
    assert_eq!(count(), 2);
}

#[tokio::test]
async fn absent_admission_cannot_resurrect_after_create_delete_or_purge() {
    for purge in [false, true] {
        let fixture = Fixture::new();
        let first = Arc::new(fixture.open());
        let snapshot = first
            .clone()
            .build_context_snapshot_async(
                "local".to_owned(),
                Some("absent-target-a".to_owned()),
                Vec::new(),
                8000,
            )
            .await
            .unwrap();
        assert!(matches!(snapshot.identity, AdmissionIdentity::Absent(_)));
        let second = fixture.open();
        store(&second, "absent-target-a", "intervening");
        if purge {
            assert_eq!(second.purge_expired_conversations(i64::MAX).unwrap(), 1);
        } else {
            assert!(second
                .delete_conversation_for_owner("local", "absent-target-a")
                .unwrap());
        }
        drop(second);
        let reopened = Arc::new(fixture.open());
        let turn = SnapshotTurn {
            owner_key_id: "local".to_owned(),
            conversation_id: "absent-target-a".to_owned(),
            user_msgs: vec![m("user", "stale")],
            assistant_msg: m("assistant", "stale answer"),
            provider: "chatgpt".to_owned(),
            expected_marker: transcript_marker(&snapshot.context.3),
            expected_identity: snapshot.identity,
        };
        assert!(reopened
            .clone()
            .persist_turn_from_snapshot(turn)
            .await
            .is_err());
        assert!(reopened.conversation("absent-target-a").unwrap().is_none());
    }
}

#[tokio::test]
async fn absent_admission_first_write_and_unrelated_owner_deletion_are_isolated() {
    let fixture = Fixture::new();
    let memory = Arc::new(fixture.open());
    let other = Arc::new(fixture.open());
    let snapshot = |id: &'static str| {
        let memory = memory.clone();
        async move {
            memory
                .build_context_snapshot_async(
                    "local".to_owned(),
                    Some(id.to_owned()),
                    Vec::new(),
                    8000,
                )
                .await
                .unwrap()
        }
    };
    let turn = |id: &str, admission: ContextSnapshot, answer: &str| SnapshotTurn {
        owner_key_id: "local".to_owned(),
        conversation_id: id.to_owned(),
        user_msgs: vec![m("user", "question")],
        assistant_msg: m("assistant", answer),
        provider: "chatgpt".to_owned(),
        expected_marker: transcript_marker(&admission.context.3),
        expected_identity: admission.identity,
    };
    let first = snapshot("first-a").await;
    let second = snapshot("first-a").await;
    let winner = other
        .clone()
        .persist_turn_from_snapshot(turn("first-a", first, "winner"))
        .await
        .unwrap();
    assert!(winner.is_some());
    assert!(memory
        .clone()
        .persist_turn_from_snapshot(turn("first-a", second, "loser"))
        .await
        .is_err());
    assert_eq!(
        memory.conversation("first-a").unwrap().unwrap().messages,
        vec![m("user", "question"), m("assistant", "winner")]
    );

    let same_suffix = snapshot("pending-a").await;
    let different_suffix = snapshot("pending-b").await;
    other
        .store_turn_for_owner_with_tab_id(
            "other-owner",
            "foreign-a".to_owned(),
            vec![m("user", "foreign question")],
            m("assistant", "foreign answer"),
            "chatgpt".to_owned(),
            None,
        )
        .unwrap();
    assert!(!other
        .delete_conversation_for_owner("local", "foreign-a")
        .unwrap());
    assert_eq!(snapshot("pending-a").await.identity, same_suffix.identity);
    assert!(other
        .delete_conversation_for_owner("other-owner", "foreign-a")
        .unwrap());
    assert!(memory
        .clone()
        .persist_turn_from_snapshot(turn("pending-a", same_suffix, "valid"))
        .await
        .unwrap()
        .is_some());
    assert!(memory
        .clone()
        .persist_turn_from_snapshot(turn("pending-b", different_suffix, "valid"))
        .await
        .unwrap()
        .is_some());
    let exact = snapshot("exact-a").await;
    other
        .store_turn_for_owner_with_tab_id(
            "other-owner",
            "exact-a".to_owned(),
            vec![m("user", "foreign")],
            m("assistant", "foreign answer"),
            "chatgpt".to_owned(),
            None,
        )
        .unwrap();
    assert!(other
        .delete_conversation_for_owner("other-owner", "exact-a")
        .unwrap());
    assert!(memory
        .clone()
        .persist_turn_from_snapshot(turn("exact-a", exact, "stale"))
        .await
        .is_err());
    assert!(memory.conversation("exact-a").unwrap().is_none());
}

#[test]
fn missing_or_exhausted_generation_rolls_back_turn() {
    for missing in [false, true] {
        let fixture = Fixture::new();
        let memory = fixture.open();
        store(&memory, "identity-test", "initial");
        let before = memory.conversation("identity-test").unwrap();
        {
            let connection = memory.lock().unwrap();
            if missing {
                connection
                    .execute("DELETE FROM conversation_identities", [])
                    .unwrap();
            } else {
                connection
                    .execute(
                        "UPDATE conversation_identities SET generation=?1",
                        [i64::MAX],
                    )
                    .unwrap();
            }
        }
        let result = memory.store_turn_for_owner_with_tab_id(
            "local",
            "identity-test".to_owned(),
            vec![m("user", "must not commit")],
            m("assistant", "must not commit"),
            "chatgpt".to_owned(),
            None,
        );
        assert!(result.is_err());
        assert_eq!(memory.conversation("identity-test").unwrap(), before);
        drop(memory);
        if missing {
            assert!(open(&fixture.db(), None).is_err());
        }
    }
}

#[test]
fn v8_upgrade_invalidates_legacy_sync_once_and_preserves_history() {
    let fixture = Fixture::new();
    let mut mapping = ProviderThread {
        conversation_id: "migration-sync".into(),
        provider: "chatgpt".into(),
        thread_url: "https://chatgpt.com/c/migration-sync".into(),
        synced_through_message_id: Some("legacy-unverified".into()),
        model: Some("chatgpt/test".into()),
        updated_at: 123,
    };
    let history = {
        let memory = fixture.open();
        store(&memory, "migration-sync", "preserve history");
        memory.upsert_provider_thread(&mapping).unwrap();
        memory
            .lock()
            .unwrap()
            .execute_batch(
                "DROP TRIGGER message_fingerprint_on_insert;
                  DROP TRIGGER message_fingerprint_on_update;
                  DROP TRIGGER message_fingerprint_on_delete;
                  DROP TABLE message_fingerprints;
                  DROP TRIGGER memory_consent_on_insert;
                  DROP TRIGGER memory_consent_on_update;
                  DROP TRIGGER memory_revision_on_update;
                  ALTER TABLE memory_settings DROP COLUMN consent_epoch;
                  ALTER TABLE memory_items DROP COLUMN revision;
                  DROP TRIGGER conversation_admission_on_insert;
                  DROP TABLE conversation_admissions;
                  DROP TRIGGER conversation_identity_on_insert;
                 DROP TABLE conversation_identities;
                 PRAGMA user_version=8;",
            )
            .unwrap();
        memory
            .conversation("migration-sync")
            .unwrap()
            .unwrap()
            .messages
    };
    {
        let memory = fixture.open();
        let mut expected = mapping.clone();
        expected.synced_through_message_id = None;
        assert_eq!(
            memory
                .get_provider_thread("migration-sync", "chatgpt")
                .unwrap(),
            Some(expected)
        );
        assert_eq!(
            memory
                .conversation("migration-sync")
                .unwrap()
                .unwrap()
                .messages,
            history
        );
        mapping.synced_through_message_id = Some("new-gateway-marker".into());
        memory.upsert_provider_thread(&mapping).unwrap();
    }
    let restored = fixture.open();
    assert_eq!(
        restored
            .get_provider_thread("migration-sync", "chatgpt")
            .unwrap(),
        Some(mapping)
    );
}

#[test]
fn failed_v8_migration_rolls_back_schema_and_history() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        store(&memory, "rollback-migration", "preserve rollback history");
    }
    {
        let connection = Connection::open(fixture.db()).unwrap();
        connection
            .execute_batch(
                "DROP TRIGGER message_fingerprint_on_insert;
                  DROP TRIGGER message_fingerprint_on_update;
                  DROP TRIGGER message_fingerprint_on_delete;
                  DROP TABLE message_fingerprints;
                  DROP TRIGGER memory_consent_on_insert;
                  DROP TRIGGER memory_consent_on_update;
                  DROP TRIGGER memory_revision_on_update;
                  ALTER TABLE memory_settings DROP COLUMN consent_epoch;
                  ALTER TABLE memory_items DROP COLUMN revision;
                  DROP TRIGGER conversation_admission_on_insert;
                  DROP TABLE conversation_admissions;
                  DROP TRIGGER conversation_identity_on_insert;
                 DROP TABLE conversation_identities;
                 ALTER TABLE conversations ADD COLUMN tab_id TEXT;
                 CREATE INDEX conversations_tab_id_idx ON conversations(tab_id);
                 UPDATE conversations SET tab_id='tab-legacy' WHERE id='rollback-migration';
                 PRAGMA user_version=7;",
            )
            .unwrap();
    }

    assert!(
        open(&fixture.db(), None).is_err(),
        "an index depending on tab_id must make the migration fail rather than silently discard dependent schema"
    );

    let connection = Connection::open(fixture.db()).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 7, "failed migration must not advance user_version");
    let tab_id: Option<String> = connection
        .query_row(
            "SELECT tab_id FROM conversations WHERE id='rollback-migration'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tab_id.as_deref(), Some("tab-legacy"));
    let history: i64 = connection
        .query_row(
            "SELECT count(*) FROM messages WHERE conversation_id='rollback-migration'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        history, 2,
        "failed migration must preserve conversation history"
    );
}

#[tokio::test]
async fn provider_thread_map_survives_restart_and_cascades_on_conversation_delete() {
    let fixture = Fixture::new();
    let expected = ProviderThread {
        conversation_id: "restart-conversation".to_owned(),
        provider: "chatgpt".to_owned(),
        thread_url: "https://chatgpt.com/c/restart-thread".to_owned(),
        synced_through_message_id: Some("transcript-sha256:abc123".to_owned()),
        model: Some("gpt-test".to_owned()),
        updated_at: 123,
    };

    {
        let memory = fixture.open();
        memory
            .store_turn_for_owner_with_tab_id(
                "owner-a",
                expected.conversation_id.clone(),
                vec![m("user", "persist me")],
                m("assistant", "persisted"),
                "chatgpt".to_owned(),
                None,
            )
            .unwrap();
        memory
            .upsert_provider_thread_for_owner("owner-a", &expected)
            .unwrap();
    }

    let reopened = Arc::new(fixture.open());
    assert_eq!(
        reopened
            .get_provider_thread_for_owner(
                "owner-a",
                &expected.conversation_id,
                &expected.provider,
            )
            .unwrap(),
        Some(expected.clone())
    );
    assert_eq!(
        reopened
            .clone()
            .read_transcript("owner-a".to_owned(), expected.conversation_id.clone())
            .await
            .unwrap(),
        vec![m("user", "persist me"), m("assistant", "persisted")],
        "transcript must survive reopening the SQLite database"
    );
    assert_eq!(
        reopened
            .get_provider_thread_for_owner(
                "owner-b",
                &expected.conversation_id,
                &expected.provider,
            )
            .unwrap(),
        None
    );
    assert!(reopened
        .delete_conversation_for_owner("owner-a", &expected.conversation_id)
        .unwrap());
    assert_eq!(
        reopened
            .get_provider_thread_for_owner(
                "owner-a",
                &expected.conversation_id,
                &expected.provider,
            )
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn conversation_store_bounded_history_is_ordered_and_owner_scoped() {
    let memory = Arc::new(UnifiedMemory::new(8000));
    memory
        .store_turn_for_owner_with_tab_id(
            "owner-a",
            "bounded-history".into(),
            vec![m("user", "first question")],
            m("assistant", "first answer"),
            "chatgpt".into(),
            None,
        )
        .unwrap();
    memory
        .store_turn_for_owner_with_tab_id(
            "owner-a",
            "bounded-history".into(),
            vec![m("user", "second question")],
            m("assistant", "second answer"),
            "chatgpt".into(),
            None,
        )
        .unwrap();

    let history = memory
        .clone()
        .read_history("owner-a".into(), "bounded-history".into(), 2)
        .await
        .unwrap();
    assert_eq!(
        history,
        vec![
            m("user", "second question"),
            m("assistant", "second answer")
        ]
    );

    let empty = memory
        .clone()
        .read_history("owner-a".into(), "bounded-history".into(), 0)
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert!(memory
        .read_history("owner-b".into(), "bounded-history".into(), 2)
        .await
        .is_err());
}

#[test]
fn schema_v8_does_not_persist_tab_id_column() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    let columns = {
        let connection = memory.lock().unwrap();
        let mut statement = connection
            .prepare("PRAGMA table_info(conversations)")
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };

    assert!(
        !columns.iter().any(|column| column == "tab_id"),
        "schema v8 must not persist browser tab identifiers: {columns:?}"
    );
}

#[tokio::test]
async fn persist_turn_returns_marker_for_the_committed_canonical_transcript() {
    let memory = Arc::new(UnifiedMemory::new(8000));
    let expected = vec![
        m("user", "marker question"),
        m("assistant", "marker answer"),
    ];
    let marker = memory
        .clone()
        .persist_turn(
            "owner-marker".to_owned(),
            "marker-conversation".to_owned(),
            vec![expected[0].clone()],
            expected[1].clone(),
            "chatgpt".to_owned(),
            None,
        )
        .await
        .unwrap();

    assert_eq!(marker, transcript_marker(&expected));
    assert_eq!(
        memory
            .clone()
            .read_transcript("owner-marker".to_owned(), "marker-conversation".to_owned())
            .await
            .unwrap(),
        expected,
        "the returned fingerprint must describe the durable canonical transcript"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_async_turn_persistence_commits_atomically() {
    let memory = Arc::new(UnifiedMemory::new(8000));
    let lock = memory.lock().unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let task_memory = memory.clone();
    let task = tokio::spawn(async move {
        let _ = started_tx.send(());
        task_memory
            .clone()
            .persist_turn(
                "owner-cancel".to_owned(),
                "cancelled-turn".to_owned(),
                vec![m("user", "atomic user message")],
                m("assistant", "atomic assistant message"),
                "chatgpt".to_owned(),
                None,
            )
            .await
    });

    started_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("persistence task should start");
    // The multithreaded runtime can enqueue the blocking closure while this
    // test thread waits briefly without holding an async task across the lock.
    // The closure must wait on the lock held by this test.
    std::thread::sleep(std::time::Duration::from_millis(20));
    task.abort();
    drop(lock);

    let expected = vec![
        m("user", "atomic user message"),
        m("assistant", "atomic assistant message"),
    ];
    let transcript = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let messages = memory
                .clone()
                .read_transcript("owner-cancel".to_owned(), "cancelled-turn".to_owned())
                .await
                .unwrap();
            if !messages.is_empty() {
                break messages;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("submitted blocking persistence should finish after lock release");

    assert_eq!(
        transcript, expected,
        "cancellation must leave either no turn or a complete atomic turn, never a partial pair"
    );
}

#[test]
fn provider_thread_mapping_survives_database_reopen_with_owner_and_provider_scope() {
    let fixture = Fixture::new();
    let thread = ProviderThread {
        conversation_id: "restart-conversation".to_owned(),
        provider: "chatgpt".to_owned(),
        thread_url: "https://chatgpt.com/c/restart-thread".to_owned(),
        synced_through_message_id: Some("transcript-marker-v1".to_owned()),
        model: Some("test-model".to_owned()),
        updated_at: 123,
    };

    {
        let memory = fixture.open();
        memory
            .store_turn_for_owner_with_tab_id(
                "restart-owner",
                "restart-conversation".to_owned(),
                vec![ChatMessage {
                    role: "user".to_owned(),
                    content: "persist before restart".to_owned(),
                }],
                ChatMessage {
                    role: "assistant".to_owned(),
                    content: "persisted".to_owned(),
                },
                "chatgpt".to_owned(),
                None,
            )
            .expect("conversation should be persisted before the provider mapping");
        memory
            .upsert_provider_thread_for_owner("restart-owner", &thread)
            .expect("provider thread mapping should persist");
    }

    let restarted = fixture.open();
    let restored = restarted
        .get_provider_thread_for_owner("restart-owner", "restart-conversation", "chatgpt")
        .expect("provider thread lookup should succeed")
        .expect("provider thread mapping should survive reopening SQLite");

    assert_eq!(restored.thread_url, thread.thread_url);
    assert_eq!(
        restored.synced_through_message_id.as_deref(),
        Some("transcript-marker-v1")
    );
    assert_eq!(restored.model.as_deref(), Some("test-model"));
    assert!(restarted
        .get_provider_thread_for_owner("different-owner", "restart-conversation", "chatgpt")
        .expect("owner-scoped lookup should succeed")
        .is_none());
    assert!(restarted
        .get_provider_thread_for_owner("restart-owner", "restart-conversation", "claude")
        .expect("provider-scoped lookup should succeed")
        .is_none());
}

#[tokio::test]
async fn async_store_contract_covers_conversation_and_provider_thread_operations() {
    let store: Arc<dyn ConversationStore> = Arc::new(UnifiedMemory::new(8000));
    let owner = "async-store-owner".to_owned();
    let conversation_id = "async-store-conversation".to_owned();

    store
        .clone()
        .persist_turn(
            owner.clone(),
            conversation_id.clone(),
            vec![ChatMessage {
                role: "user".to_owned(),
                content: "hello".to_owned(),
            }],
            ChatMessage {
                role: "assistant".to_owned(),
                content: "hi".to_owned(),
            },
            "chatgpt".to_owned(),
            None,
        )
        .await
        .expect("conversation turn should persist through the store contract");

    let listed = store
        .clone()
        .list_conversations_async(owner.clone(), 10, 0)
        .await
        .expect("conversation list should use the store contract");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, conversation_id);

    let exported = store
        .clone()
        .export_conversation_async(owner.clone(), conversation_id.clone())
        .await
        .expect("conversation export should use the store contract")
        .expect("persisted conversation should be exportable");
    assert_eq!(exported.messages.len(), 2);

    let thread = ProviderThread {
        conversation_id: conversation_id.clone(),
        provider: "chatgpt".to_owned(),
        thread_url: "https://chatgpt.com/c/async-store-thread".to_owned(),
        synced_through_message_id: Some("async-store-marker".to_owned()),
        model: Some("test-model".to_owned()),
        updated_at: 400,
    };
    store
        .clone()
        .upsert_provider_thread_async(owner.clone(), thread.clone())
        .await
        .expect("provider thread should persist through the store contract");
    let restored = store
        .clone()
        .get_provider_thread_async(owner.clone(), conversation_id.clone(), "chatgpt".to_owned())
        .await
        .expect("provider thread lookup should use the store contract")
        .expect("provider thread should be present");
    assert_eq!(
        restored,
        ProviderThread {
            synced_through_message_id: None,
            ..thread
        }
    );

    assert!(store
        .clone()
        .delete_conversation_async(owner.clone(), conversation_id.clone())
        .await
        .expect("conversation delete should use the store contract"));
    assert!(store
        .clone()
        .export_conversation_async(owner, conversation_id)
        .await
        .expect("missing conversation export should succeed")
        .is_none());
}

struct CountingStore {
    inner: Arc<UnifiedMemory>,
    context_build_calls: std::sync::atomic::AtomicUsize,
    persist_turn_calls: std::sync::atomic::AtomicUsize,
}

impl CountingStore {
    fn new(inner: Arc<UnifiedMemory>) -> Self {
        Self {
            inner,
            context_build_calls: std::sync::atomic::AtomicUsize::new(0),
            persist_turn_calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn counts(&self) -> (usize, usize) {
        (
            self.context_build_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            self.persist_turn_calls
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}

#[async_trait::async_trait]
impl ConversationStore for CountingStore {
    async fn build_context_with_transcript(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: Option<String>,
        new_messages: Vec<ChatMessage>,
        token_budget: usize,
    ) -> anyhow::Result<(String, Vec<ChatMessage>, bool, Vec<ChatMessage>)> {
        self.context_build_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner
            .clone()
            .build_context_with_transcript(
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
        self.persist_turn_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner
            .clone()
            .persist_turn(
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
        self.inner
            .clone()
            .list_conversations_async(owner_key_id, limit, offset)
            .await
    }

    async fn export_conversation_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Option<Conversation>> {
        self.inner
            .clone()
            .export_conversation_async(owner_key_id, conversation_id)
            .await
    }

    async fn delete_conversation_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<bool> {
        self.inner
            .clone()
            .delete_conversation_async(owner_key_id, conversation_id)
            .await
    }

    async fn get_provider_for_owner_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
    ) -> anyhow::Result<Option<String>> {
        self.inner
            .clone()
            .get_provider_for_owner_async(owner_key_id, conversation_id)
            .await
    }

    async fn get_provider_thread_async(
        self: Arc<Self>,
        owner_key_id: String,
        conversation_id: String,
        provider: String,
    ) -> anyhow::Result<Option<ProviderThread>> {
        self.inner
            .clone()
            .get_provider_thread_async(owner_key_id, conversation_id, provider)
            .await
    }

    async fn upsert_provider_thread_async(
        self: Arc<Self>,
        owner_key_id: String,
        thread: ProviderThread,
    ) -> anyhow::Result<()> {
        self.inner
            .clone()
            .upsert_provider_thread_async(owner_key_id, thread)
            .await
    }
}

#[tokio::test]
async fn fenced_store_trait_preserves_admission_receipt_and_single_use_claim() {
    let memory = Arc::new(UnifiedMemory::new(8_000));
    let store: Arc<dyn ChatConversationStore> = memory.clone();
    let owner = "trait-owner";
    let id = "trait-conversation";
    let incoming = vec![m("user", "trait question")];
    let admission = store
        .clone()
        .build_compact_context_snapshot_async(
            owner.into(),
            Some(id.into()),
            incoming.clone(),
            8_000,
        )
        .await
        .unwrap();
    assert!(matches!(admission.identity, AdmissionIdentity::Absent(_)));
    assert_eq!(admission.marker, transcript_marker(&[]));
    let assistant = m("assistant", "trait answer");
    let receipt = store
        .clone()
        .persist_turn_from_snapshot(SnapshotTurn {
            owner_key_id: owner.into(),
            conversation_id: id.into(),
            user_msgs: incoming.clone(),
            assistant_msg: assistant.clone(),
            provider: "chatgpt".into(),
            expected_marker: admission.marker,
            expected_identity: admission.identity,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        receipt.marker(),
        transcript_marker(&[incoming[0].clone(), assistant])
    );
    assert!(store
        .clone()
        .build_compact_context_snapshot_async(
            "other-owner".into(),
            Some(id.into()),
            incoming.clone(),
            8_000,
        )
        .await
        .is_err());
    let full = store
        .clone()
        .build_context_snapshot_async(owner.into(), Some(id.into()), incoming, 8_000)
        .await
        .unwrap();
    let AdmissionIdentity::Existing(identity) = full.identity else {
        panic!("committed conversation must have an identity");
    };
    assert_eq!(receipt.marker(), transcript_marker(&full.context.3));
    let mapping = ProviderThread {
        conversation_id: id.into(),
        provider: "chatgpt".into(),
        thread_url: "https://chatgpt.com/c/trait".into(),
        synced_through_message_id: Some(receipt.marker().into()),
        model: Some("fake-model".into()),
        updated_at: 1,
    };
    assert!(store
        .clone()
        .publish_provider_thread_if_current_async(owner.into(), mapping.clone(), receipt)
        .await
        .unwrap());
    assert!(store
        .clone()
        .claim_provider_thread_sync_async(owner.into(), mapping.clone(), identity.clone())
        .await
        .unwrap());
    assert!(!store
        .clone()
        .claim_provider_thread_sync_async(owner.into(), mapping, identity)
        .await
        .unwrap());
    assert!(store
        .get_provider_thread_async(owner.into(), id.into(), "chatgpt".into())
        .await
        .unwrap()
        .unwrap()
        .synced_through_message_id
        .is_none());
    assert_eq!(memory.work_counts_for_test().turn_commits, 1);
}

// Polling once submits the actual spawn_blocking closure. The independent
// lock holder prevents it from finishing before the caller drops the future.
// A bounded watchdog releases the lock even if a regression blocks the runtime.
async fn cancel_submitted_store_operation<F: std::future::Future>(
    memory: Arc<UnifiedMemory>,
    future: F,
) {
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let lock = memory.lock().unwrap();
        ready_tx.send(()).unwrap();
        let released = release_rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(lock);
        released
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), ready_rx)
        .await
        .expect("lock holder must start")
        .unwrap();
    let mut future = Box::pin(future);
    let pending = {
        let mut cx = std::task::Context::from_waker(futures_util::task::noop_waker_ref());
        future.as_mut().poll(&mut cx).is_pending()
    };
    // The test uses the current-thread runtime. A competing task must run
    // before the lock is released; no database lock is held by a Tokio task.
    let sentinel = tokio::spawn(async { 42 });
    let progress = tokio::time::timeout(std::time::Duration::from_secs(2), sentinel).await;
    drop(future);
    let released = release_tx.send(());
    let holder_result = tokio::task::spawn_blocking(move || holder.join().unwrap())
        .await
        .unwrap();
    assert!(pending, "store operation must yield while SQLite is locked");
    assert_eq!(progress.unwrap().unwrap(), 42);
    assert!(released.is_ok() && holder_result.is_ok());
}

#[tokio::test]
async fn fenced_store_cancelled_commit_and_claim_are_durable() {
    let fixture = Fixture::new();
    let memory = Arc::new(fixture.open());
    let store: Arc<dyn ChatConversationStore> = memory.clone();
    let owner = "cancel-fenced-owner";
    let id = "cancel-fenced-conversation";
    let first = vec![m("user", "seed question")];
    let admission = store
        .clone()
        .build_compact_context_snapshot_async(owner.into(), Some(id.into()), first.clone(), 8_000)
        .await
        .unwrap();
    let receipt = store
        .clone()
        .persist_turn_from_snapshot(SnapshotTurn {
            owner_key_id: owner.into(),
            conversation_id: id.into(),
            user_msgs: first,
            assistant_msg: m("assistant", "seed answer"),
            provider: "chatgpt".into(),
            expected_marker: admission.marker,
            expected_identity: admission.identity,
        })
        .await
        .unwrap()
        .unwrap();
    let mapping = ProviderThread {
        conversation_id: id.into(),
        provider: "chatgpt".into(),
        thread_url: "https://chatgpt.com/c/cancel-fenced".into(),
        synced_through_message_id: Some(receipt.marker().into()),
        model: Some("fake-model".into()),
        updated_at: 1,
    };
    assert!(store
        .clone()
        .publish_provider_thread_if_current_async(owner.into(), mapping.clone(), receipt)
        .await
        .unwrap());
    let incoming = vec![m("user", "cancelled question")];
    let admission = store
        .clone()
        .build_compact_context_snapshot_async(
            owner.into(),
            Some(id.into()),
            incoming.clone(),
            8_000,
        )
        .await
        .unwrap();
    let AdmissionIdentity::Existing(identity) = admission.identity.clone() else {
        panic!("seed must exist");
    };
    cancel_submitted_store_operation(
        memory.clone(),
        store.clone().claim_provider_thread_sync_async(
            owner.into(),
            mapping.clone(),
            identity.clone(),
        ),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let current = store
                .clone()
                .get_provider_thread_async(owner.into(), id.into(), "chatgpt".into())
                .await
                .unwrap()
                .unwrap();
            if current.synced_through_message_id.is_none() {
                assert_eq!(current.thread_url, mapping.thread_url);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("submitted claim must finish");
    assert!(!store
        .clone()
        .claim_provider_thread_sync_async(owner.into(), mapping, identity)
        .await
        .unwrap());

    cancel_submitted_store_operation(
        memory.clone(),
        store.clone().persist_turn_from_snapshot(SnapshotTurn {
            owner_key_id: owner.into(),
            conversation_id: id.into(),
            user_msgs: incoming,
            assistant_msg: m("assistant", "cancelled answer"),
            provider: "chatgpt".into(),
            expected_marker: admission.marker,
            expected_identity: admission.identity,
        }),
    )
    .await;
    let expected = vec![
        m("user", "seed question"),
        m("assistant", "seed answer"),
        m("user", "cancelled question"),
        m("assistant", "cancelled answer"),
    ];
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let conversation = store
                .clone()
                .export_conversation_async(owner.into(), id.into())
                .await
                .unwrap()
                .unwrap();
            if conversation.messages.len() != 2 {
                assert_eq!(conversation.messages, expected);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("submitted commit must finish");
    assert_eq!(memory.work_counts_for_test().turn_commits, 2);
    drop(store);
    drop(memory);

    let reopened = fixture.open();
    assert_eq!(
        reopened.conversation_messages_for_owner(owner, id).unwrap(),
        expected
    );
    assert!(reopened
        .get_provider_thread_for_owner(owner, id, "chatgpt")
        .unwrap()
        .unwrap()
        .synced_through_message_id
        .is_none());
}

#[tokio::test]
async fn conversation_store_counts_one_context_build_and_one_persist_call() {
    let memory = Arc::new(UnifiedMemory::new(8000));
    let counting = Arc::new(CountingStore::new(memory));
    let store: Arc<dyn ConversationStore> = counting.clone();

    let _context = store
        .clone()
        .build_context_with_transcript(
            "count-owner".to_owned(),
            Some("count-conversation".to_owned()),
            vec![m("user", "counted prompt")],
            8000,
        )
        .await
        .expect("context snapshot should succeed for a new conversation");

    let marker = store
        .persist_turn(
            "count-owner".to_owned(),
            "count-conversation".to_owned(),
            vec![m("user", "counted prompt")],
            m("assistant", "counted response"),
            "chatgpt".to_owned(),
            None,
        )
        .await
        .expect("turn persistence should succeed");
    assert!(!marker.is_empty());
    assert_eq!(
        counting.counts(),
        (1, 1),
        "one request-scoped store use should build one context snapshot and persist one turn"
    );
}

#[test]
fn concurrent_conversations_keep_provider_thread_mappings_isolated() {
    let fixture = Fixture::new();
    let memory = fixture.open();
    let barrier = Arc::new(Barrier::new(3));

    thread::scope(|scope| {
        for (conversation_id, thread_url, marker) in [
            (
                "parallel-a",
                "https://chatgpt.com/c/parallel-thread-a",
                "parallel-marker-a",
            ),
            (
                "parallel-b",
                "https://chatgpt.com/c/parallel-thread-b",
                "parallel-marker-b",
            ),
        ] {
            let barrier = barrier.clone();
            let memory = &memory;
            scope.spawn(move || {
                barrier.wait();
                memory
                    .store_turn_for_owner(
                        "parallel-owner",
                        conversation_id.to_owned(),
                        vec![m("user", conversation_id)],
                        m("assistant", "stored"),
                        "chatgpt".to_owned(),
                        "shared-tab".to_owned(),
                    )
                    .expect("conversation turn should persist");
                memory
                    .upsert_provider_thread_for_owner(
                        "parallel-owner",
                        &ProviderThread {
                            conversation_id: conversation_id.to_owned(),
                            provider: "chatgpt".to_owned(),
                            thread_url: thread_url.to_owned(),
                            synced_through_message_id: Some(marker.to_owned()),
                            model: Some("gpt-4o".to_owned()),
                            updated_at: 300,
                        },
                    )
                    .expect("provider thread mapping should persist");
            });
        }
        barrier.wait();
    });

    for (conversation_id, expected_url, expected_marker) in [
        (
            "parallel-a",
            "https://chatgpt.com/c/parallel-thread-a",
            "parallel-marker-a",
        ),
        (
            "parallel-b",
            "https://chatgpt.com/c/parallel-thread-b",
            "parallel-marker-b",
        ),
    ] {
        let restored = memory
            .get_provider_thread_for_owner("parallel-owner", conversation_id, "chatgpt")
            .expect("provider thread lookup should succeed")
            .expect("each concurrent conversation should retain its mapping");
        assert_eq!(restored.thread_url, expected_url);
        assert_eq!(
            restored.synced_through_message_id.as_deref(),
            Some(expected_marker)
        );
    }

    assert!(memory
        .get_provider_thread_for_owner("different-owner", "parallel-a", "chatgpt")
        .expect("owner-scoped lookup should succeed")
        .is_none());
    // Reopening after concurrent writes must preserve each conversation's
    // own mapping and transcript, including the tenant boundary.
    drop(memory);
    let reopened = fixture.open();
    for (conversation_id, suffix) in [("parallel-a", "a"), ("parallel-b", "b")] {
        let restored = reopened
            .get_provider_thread_for_owner("parallel-owner", conversation_id, "chatgpt")
            .unwrap()
            .unwrap();
        assert_eq!(
            restored.thread_url,
            format!("https://chatgpt.com/c/parallel-thread-{suffix}")
        );
        assert_eq!(
            restored.synced_through_message_id,
            Some(format!("parallel-marker-{suffix}"))
        );
        assert_eq!(restored.model.as_deref(), Some("gpt-4o"));
        assert_eq!(
            reopened
                .conversation_for_owner("parallel-owner", conversation_id)
                .unwrap()
                .unwrap()
                .messages,
            vec![m("user", conversation_id), m("assistant", "stored")]
        );
        assert!(reopened
            .get_provider_thread_for_owner("different-owner", conversation_id, "chatgpt")
            .unwrap()
            .is_none());
    }
}

#[test]
fn provider_thread_mappings_survive_memory_store_reopen() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        memory
            .store_turn_for_owner(
                "restart-owner",
                "restart-conversation".to_owned(),
                vec![m("user", "question before restart")],
                m("assistant", "answer before restart"),
                "chatgpt".to_owned(),
                "legacy-tab".to_owned(),
            )
            .expect("conversation should persist before restart");
        memory
            .upsert_provider_thread_for_owner(
                "restart-owner",
                &ProviderThread {
                    conversation_id: "restart-conversation".to_owned(),
                    provider: "chatgpt".to_owned(),
                    thread_url: "https://chatgpt.com/c/restart-thread".to_owned(),
                    synced_through_message_id: Some("restart-marker".to_owned()),
                    model: Some("gpt-4o".to_owned()),
                    updated_at: 301,
                },
            )
            .expect("provider thread mapping should persist before restart");
    }

    // Reopening the file-backed SQLite store simulates a gateway process restart.
    let reopened = fixture.open();
    let restored = reopened
        .get_provider_thread_for_owner("restart-owner", "restart-conversation", "chatgpt")
        .expect("provider thread lookup should succeed after restart")
        .expect("provider thread mapping should survive restart");
    assert_eq!(restored.thread_url, "https://chatgpt.com/c/restart-thread");
    assert_eq!(
        restored.synced_through_message_id.as_deref(),
        Some("restart-marker")
    );
    assert_eq!(restored.model.as_deref(), Some("gpt-4o"));
    assert_eq!(
        reopened
            .conversation_for_owner("restart-owner", "restart-conversation")
            .expect("conversation lookup should succeed")
            .expect("conversation should survive restart")
            .messages,
        vec![
            m("user", "question before restart"),
            m("assistant", "answer before restart")
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_store_keeps_interleaved_conversation_thread_maps_isolated() {
    let fixture = Fixture::new();
    let store = Arc::new(fixture.open());

    let store_a = store.clone();
    let task_a = tokio::spawn(async move {
        store_a
            .clone()
            .persist_turn(
                "owner-a".to_owned(),
                "conversation-a".to_owned(),
                vec![m("user", "question A")],
                m("assistant", "answer A"),
                "chatgpt".to_owned(),
                None,
            )
            .await
            .expect("conversation A turn should persist");
        store_a
            .upsert_provider_thread_async(
                "owner-a".to_owned(),
                ProviderThread {
                    conversation_id: "conversation-a".to_owned(),
                    provider: "chatgpt".to_owned(),
                    thread_url: "https://chatgpt.com/c/thread-a".to_owned(),
                    synced_through_message_id: Some("marker-a".to_owned()),
                    model: Some("gpt-4o".to_owned()),
                    updated_at: 400,
                },
            )
            .await
            .expect("conversation A thread should persist");
    });

    let store_b = store.clone();
    let task_b = tokio::spawn(async move {
        store_b
            .clone()
            .persist_turn(
                "owner-a".to_owned(),
                "conversation-b".to_owned(),
                vec![m("user", "question B")],
                m("assistant", "answer B"),
                "chatgpt".to_owned(),
                None,
            )
            .await
            .expect("conversation B turn should persist");
        store_b
            .upsert_provider_thread_async(
                "owner-a".to_owned(),
                ProviderThread {
                    conversation_id: "conversation-b".to_owned(),
                    provider: "chatgpt".to_owned(),
                    thread_url: "https://chatgpt.com/c/thread-b".to_owned(),
                    synced_through_message_id: Some("marker-b".to_owned()),
                    model: Some("gpt-4o".to_owned()),
                    updated_at: 401,
                },
            )
            .await
            .expect("conversation B thread should persist");
    });

    task_a.await.expect("conversation A task should not panic");
    task_b.await.expect("conversation B task should not panic");

    let thread_a = store
        .clone()
        .get_provider_thread_async(
            "owner-a".to_owned(),
            "conversation-a".to_owned(),
            "chatgpt".to_owned(),
        )
        .await
        .expect("conversation A thread lookup should succeed")
        .expect("conversation A thread should exist");
    let thread_b = store
        .clone()
        .get_provider_thread_async(
            "owner-a".to_owned(),
            "conversation-b".to_owned(),
            "chatgpt".to_owned(),
        )
        .await
        .expect("conversation B thread lookup should succeed")
        .expect("conversation B thread should exist");

    assert_eq!(thread_a.thread_url, "https://chatgpt.com/c/thread-a");
    assert!(thread_a.synced_through_message_id.is_none());
    assert_eq!(thread_b.thread_url, "https://chatgpt.com/c/thread-b");
    assert!(thread_b.synced_through_message_id.is_none());

    let (_, _, _, transcript_a) = store
        .clone()
        .build_context_with_transcript(
            "owner-a".to_owned(),
            Some("conversation-a".to_owned()),
            vec![m("user", "follow-up A")],
            8000,
        )
        .await
        .expect("conversation A context should load");
    let (_, _, _, transcript_b) = store
        .clone()
        .build_context_with_transcript(
            "owner-a".to_owned(),
            Some("conversation-b".to_owned()),
            vec![m("user", "follow-up B")],
            8000,
        )
        .await
        .expect("conversation B context should load");

    assert_eq!(
        transcript_a,
        vec![m("user", "question A"), m("assistant", "answer A")]
    );
    assert_eq!(
        transcript_b,
        vec![m("user", "question B"), m("assistant", "answer B")]
    );
}

#[test]
fn v12_memory_revisions_migrate_and_survive_reopen() {
    let fixture = Fixture::new();
    let original = {
        let memory = fixture.open();
        memory
            .set_long_term_memory_enabled("owner-a", true)
            .unwrap();
        memory
            .set_long_term_memory_enabled("owner-b", true)
            .unwrap();
        let item = memory
            .save_long_term_memory_item("owner-a", "key", "value", None, 1.0, None)
            .unwrap();
        memory
            .save_long_term_memory_item("owner-b", "key", "other", None, 1.0, None)
            .unwrap();
        memory
            .lock()
            .unwrap()
            .execute_batch(
                "DROP TRIGGER message_fingerprint_on_insert;
                  DROP TRIGGER message_fingerprint_on_update;
                  DROP TRIGGER message_fingerprint_on_delete;
                  DROP TABLE message_fingerprints;
                  DROP TRIGGER memory_consent_on_insert;
                 DROP TRIGGER memory_consent_on_update;
                 DROP TRIGGER memory_revision_on_update;
                 ALTER TABLE memory_settings DROP COLUMN consent_epoch;
                 ALTER TABLE memory_items DROP COLUMN revision;
                 PRAGMA user_version=11;",
            )
            .unwrap();
        item
    };
    let counters = |memory: &UnifiedMemory, owner: &str| -> (i64, i64) {
        memory
            .lock()
            .unwrap()
            .query_row(
                "SELECT s.consent_epoch, i.revision FROM memory_settings s
                 JOIN memory_items i ON s.owner_key_id=i.owner_key_id
                 WHERE s.owner_key_id=?1 AND i.memory_key='key'",
                [owner],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    {
        let memory = fixture.open();
        assert_eq!(
            memory.list_long_term_memory_items("owner-a").unwrap(),
            vec![original.clone()]
        );
        assert!(!memory.long_term_memory_enabled("missing").unwrap());
        assert_eq!(counters(&memory, "owner-a"), (0, 0));
        memory
            .set_long_term_memory_enabled("owner-a", true)
            .unwrap();
        assert_eq!(counters(&memory, "owner-a"), (0, 0));
        memory
            .set_long_term_memory_enabled("owner-a", false)
            .unwrap();
        memory
            .set_long_term_memory_enabled("owner-a", true)
            .unwrap();
        let item = memory
            .save_long_term_memory_item("owner-a", "key", "value", None, 1.0, None)
            .unwrap();
        assert_eq!(item.id, original.id);
        memory
            .store_turn_for_owner(
                "owner-a",
                "revision-source".into(),
                vec![m("user", "source")],
                m("assistant", "reply"),
                "chatgpt".into(),
                "tab".into(),
            )
            .unwrap();
        memory
            .save_long_term_memory_item(
                "owner-a",
                "key",
                "value",
                Some("revision-source"),
                1.0,
                None,
            )
            .unwrap();
        assert_eq!(counters(&memory, "owner-a"), (2, 2));
        assert!(memory
            .delete_conversation_for_owner("owner-a", "revision-source")
            .unwrap());
        assert_eq!(counters(&memory, "owner-a"), (2, 3));
        assert_eq!(
            memory.list_long_term_memory_items("owner-a").unwrap()[0].source_conversation_id,
            None
        );
        assert_eq!(counters(&memory, "owner-b"), (0, 0));
        let wire = serde_json::to_value(item).unwrap();
        assert!(wire.get("revision").is_none());
        assert!(wire.get("consent_epoch").is_none());
    }
    let reopened = fixture.open();
    assert_eq!(counters(&reopened, "owner-a"), (2, 3));
    assert_eq!(counters(&reopened, "owner-b"), (0, 0));
}

#[test]
fn v12_memory_revision_overflow_rolls_back_and_missing_trigger_fails_closed() {
    let fixture = Fixture::new();
    {
        let memory = fixture.open();
        memory
            .set_long_term_memory_enabled("owner-a", true)
            .unwrap();
        memory
            .save_long_term_memory_item("owner-a", "key", "original", None, 1.0, None)
            .unwrap();
        let connection = memory.lock().unwrap();
        connection
            .execute(
                "UPDATE memory_items SET revision=?1 WHERE owner_key_id='owner-a'",
                [i64::MAX],
            )
            .unwrap();
        assert!(connection
            .execute(
                "UPDATE memory_items SET value='changed' WHERE owner_key_id='owner-a'",
                [],
            )
            .is_err());
        let item: (String, i64) = connection
            .query_row(
                "SELECT value, revision FROM memory_items WHERE owner_key_id='owner-a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(item, ("original".into(), i64::MAX));
        connection
            .execute(
                "UPDATE memory_settings SET consent_epoch=?1 WHERE owner_key_id='owner-a'",
                [i64::MAX],
            )
            .unwrap();
        assert!(connection
            .execute(
                "UPDATE memory_settings SET enabled=0 WHERE owner_key_id='owner-a'",
                [],
            )
            .is_err());
        let settings: (bool, i64) = connection
            .query_row(
                "SELECT enabled, consent_epoch FROM memory_settings WHERE owner_key_id='owner-a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(settings, (true, i64::MAX));
        connection
            .execute_batch("DROP TRIGGER memory_revision_on_update;")
            .unwrap();
    }
    assert!(open(&fixture.db(), None).is_err());
}

#[test]
fn versioned_memory_snapshot_observes_committed_private_versions() {
    let fixture = Fixture::new();
    let reader = fixture.open();
    reader
        .set_long_term_memory_enabled("owner-a", true)
        .unwrap();
    let saved = reader
        .save_long_term_memory_item("owner-a", "key", "value", None, 1.0, None)
        .unwrap();
    let before = reader
        .retrieve_versioned_memory_items("owner-a", 20)
        .unwrap();
    assert_eq!(before.len(), 1);
    let mut writer = Connection::open(fixture.db()).unwrap();
    let tx = writer.transaction().unwrap();
    tx.execute(
        "UPDATE memory_items SET value=value, updated_at=updated_at WHERE id=?1",
        [&saved.id],
    )
    .unwrap();
    tx.execute(
        "UPDATE memory_settings SET enabled=0 WHERE owner_key_id='owner-a'",
        [],
    )
    .unwrap();
    tx.execute(
        "UPDATE memory_settings SET enabled=1 WHERE owner_key_id='owner-a'",
        [],
    )
    .unwrap();
    let pending = reader
        .retrieve_versioned_memory_items("owner-a", 20)
        .unwrap();
    assert_eq!(pending[0].revision, before[0].revision);
    assert_eq!(pending[0].consent_epoch, before[0].consent_epoch);
    tx.commit().unwrap();
    let committed = reader
        .retrieve_versioned_memory_items("owner-a", 20)
        .unwrap();
    assert_eq!(committed[0].item, before[0].item);
    assert_eq!(committed[0].revision, before[0].revision + 1);
    assert_eq!(committed[0].consent_epoch, before[0].consent_epoch + 2);
    assert!(reader
        .retrieve_versioned_memory_items("owner-b", 20)
        .unwrap()
        .is_empty());
}
