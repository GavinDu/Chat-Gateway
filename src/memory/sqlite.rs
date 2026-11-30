use super::{message_fingerprint, ChatMessage, Conversation};
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::{collections::HashMap, fs, path::Path, time::Duration};

const VERSION: i64 = 13;
const APPLICATION_ID: i64 = 0x4347574d; // CGWM
const PROVIDER_THREADS_SCHEMA: &str = "
    CREATE TABLE provider_threads (
        conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
        provider TEXT NOT NULL,
        thread_url TEXT NOT NULL,
        synced_through_message_id TEXT,
        model TEXT,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY(conversation_id, provider)
    );
";
const ROLLING_SUMMARIES_SCHEMA: &str = "
    CREATE TABLE conversation_summaries (
        conversation_id TEXT PRIMARY KEY NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
        summary TEXT NOT NULL,
        covered_through_position INTEGER NOT NULL CHECK(covered_through_position >= 0),
        updated_at INTEGER NOT NULL
    );
";
const MEMORY_SCHEMA: &str = "
    CREATE TABLE memory_settings (
        owner_key_id TEXT PRIMARY KEY NOT NULL,
        enabled INTEGER NOT NULL CHECK(enabled IN (0, 1)),
        updated_at INTEGER NOT NULL
    );
    CREATE TABLE memory_items (
        id TEXT PRIMARY KEY NOT NULL,
        owner_key_id TEXT NOT NULL,
        memory_key TEXT NOT NULL,
        value TEXT NOT NULL,
        source_conversation_id TEXT,
        confidence REAL NOT NULL CHECK(confidence >= 0.0 AND confidence <= 1.0),
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        expires_at INTEGER,
        CHECK(length(trim(memory_key)) > 0),
        CHECK(length(trim(value)) > 0),
        UNIQUE(owner_key_id, memory_key)
    );
    CREATE INDEX memory_items_owner_updated_idx ON memory_items(owner_key_id, updated_at DESC);
    CREATE INDEX memory_items_owner_key_idx ON memory_items(owner_key_id, memory_key);
";
// Private monotonic counters. Trigger updates are part of the originating
// statement; overflow fails the integer CHECK rather than wrapping.
const MEMORY_REVISION_SCHEMA: &str = "
    ALTER TABLE memory_settings ADD COLUMN consent_epoch INTEGER NOT NULL DEFAULT 0
        CHECK(typeof(consent_epoch) = 'integer' AND consent_epoch >= 0);
    ALTER TABLE memory_items ADD COLUMN revision INTEGER NOT NULL DEFAULT 0
        CHECK(typeof(revision) = 'integer' AND revision >= 0);
    CREATE TRIGGER memory_consent_on_insert AFTER INSERT ON memory_settings
    WHEN NEW.enabled = 1
    BEGIN
        UPDATE memory_settings SET consent_epoch = 1 WHERE owner_key_id = NEW.owner_key_id;
    END;
    CREATE TRIGGER memory_consent_on_update AFTER UPDATE OF enabled ON memory_settings
    WHEN NEW.enabled != OLD.enabled
    BEGIN
        UPDATE memory_settings SET consent_epoch = OLD.consent_epoch + 1
        WHERE owner_key_id = NEW.owner_key_id;
    END;
    CREATE TRIGGER memory_revision_on_update AFTER UPDATE OF
        id, owner_key_id, memory_key, value, source_conversation_id, confidence,
        created_at, updated_at, expires_at ON memory_items
    BEGIN
        UPDATE memory_items SET revision = OLD.revision + 1 WHERE id = NEW.id;
    END;
";
// Private durable identity, never serialized as part of a conversation.
const IDENTITY_SCHEMA: &str = "
    CREATE TABLE conversation_identities (
        conversation_id TEXT PRIMARY KEY NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
        incarnation TEXT NOT NULL UNIQUE DEFAULT (lower(hex(randomblob(16))))
            CHECK(length(incarnation) = 32 AND incarnation NOT GLOB '*[^0-9a-f]*'),
        generation INTEGER NOT NULL DEFAULT 0
            CHECK(typeof(generation) = 'integer' AND generation >= 0)
    );
    CREATE TRIGGER conversation_identity_on_insert AFTER INSERT ON conversations
    BEGIN
        INSERT INTO conversation_identities(conversation_id) VALUES(NEW.id);
    END;
";
// Bounded, expiring leases for absent explicit IDs. Creation invalidates all
// leases for that exact ID, including a different owner's competing lease;
// deletion does not affect leases for unrelated IDs.
const ADMISSION_SCHEMA: &str = "
    CREATE TABLE conversation_admissions (
        owner_key_id TEXT NOT NULL,
        conversation_id TEXT NOT NULL,
        token TEXT NOT NULL UNIQUE DEFAULT (lower(hex(randomblob(16))))
            CHECK(length(token) = 32 AND token NOT GLOB '*[^0-9a-f]*'),
        expires_at INTEGER NOT NULL CHECK(typeof(expires_at) = 'integer'),
        PRIMARY KEY(owner_key_id, conversation_id)
    );
    CREATE INDEX conversation_admissions_id_idx ON conversation_admissions(conversation_id);
    CREATE INDEX conversation_admissions_expiry_idx ON conversation_admissions(expires_at);
    CREATE TRIGGER conversation_admission_on_insert AFTER INSERT ON conversations
    BEGIN
        DELETE FROM conversation_admissions WHERE conversation_id = NEW.id;
    END;
";
// Derived data only; old rows may have no fingerprint. Never use this table
// as authority for provider synchronization or exact transcript equality.
const FINGERPRINT_SCHEMA: &str = "
    CREATE TABLE message_fingerprints (
        conversation_id TEXT NOT NULL,
        position INTEGER NOT NULL,
        version INTEGER NOT NULL CHECK(typeof(version) = 'integer' AND version = 1),
        digest BLOB NOT NULL CHECK(typeof(digest) = 'blob' AND length(digest) = 32),
        PRIMARY KEY(conversation_id, position),
        FOREIGN KEY(conversation_id, position)
            REFERENCES messages(conversation_id, position) ON DELETE CASCADE
    );
    CREATE TRIGGER message_fingerprint_on_insert AFTER INSERT ON messages
    BEGIN
        DELETE FROM message_fingerprints
        WHERE conversation_id = NEW.conversation_id AND position = NEW.position;
    END;
    CREATE TRIGGER message_fingerprint_on_update BEFORE UPDATE ON messages
    BEGIN
        DELETE FROM message_fingerprints
        WHERE (conversation_id = OLD.conversation_id AND position = OLD.position)
           OR (conversation_id = NEW.conversation_id AND position = NEW.position);
    END;
    CREATE TRIGGER message_fingerprint_on_delete BEFORE DELETE ON messages
    BEGIN
        DELETE FROM message_fingerprints
        WHERE conversation_id = OLD.conversation_id AND position = OLD.position;
    END;
";
const SCHEMA: &str = "
    CREATE TABLE conversations (
        id TEXT PRIMARY KEY NOT NULL,
        provider TEXT,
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
    CREATE TABLE conversation_summaries (
        conversation_id TEXT PRIMARY KEY NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
        summary TEXT NOT NULL,
        covered_through_position INTEGER NOT NULL CHECK(covered_through_position >= 0),
        updated_at INTEGER NOT NULL
    );

    CREATE TABLE memory_settings (
        owner_key_id TEXT PRIMARY KEY NOT NULL,
        enabled INTEGER NOT NULL CHECK(enabled IN (0, 1)),
        updated_at INTEGER NOT NULL
    );
    CREATE TABLE memory_items (
        id TEXT PRIMARY KEY NOT NULL,
        owner_key_id TEXT NOT NULL,
        memory_key TEXT NOT NULL,
        value TEXT NOT NULL,
        source_conversation_id TEXT,
        confidence REAL NOT NULL CHECK(confidence >= 0.0 AND confidence <= 1.0),
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        expires_at INTEGER,
        CHECK(length(trim(memory_key)) > 0),
        CHECK(length(trim(value)) > 0),
        UNIQUE(owner_key_id, memory_key)
    );
    CREATE INDEX memory_items_owner_updated_idx ON memory_items(owner_key_id, updated_at DESC);
    CREATE INDEX memory_items_owner_key_idx ON memory_items(owner_key_id, memory_key);
";

pub(super) fn open(path: Option<&Path>, legacy: Option<&Path>) -> Result<Connection> {
    let file_backed = path.is_some();
    let mut connection = match path {
        Some(path) => {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            fs::create_dir_all(parent)?;
            let mut options = fs::OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
                // Reject symlinks rather than changing permissions on their targets.
                if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                    bail!(
                        "conversation database must not be a symlink: {}",
                        path.display()
                    );
                }
            }
            let file = options
                .open(path)
                .with_context(|| format!("opening conversation database {}", path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            drop(file);
            Connection::open(path)
                .with_context(|| format!("opening conversation database {}", path.display()))?
        }
        None => Connection::open_in_memory()?,
    };
    initialize(&mut connection, legacy).with_context(|| {
        format!(
            "conversation database {} failed validation/migration; preserve it and restore a backup",
            path.map(|path| path.display().to_string())
                .unwrap_or_else(|| ":memory:".into())
        )
    })?;
    // Validate existing database bytes before changing journal mode. In particular,
    // malformed files must fail closed with the migration context and stay intact.
    if file_backed {
        let journal_mode: String =
            connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            bail!("expected file-backed conversation database to use WAL mode, got {journal_mode}");
        }
    }
    Ok(connection)
}

fn initialize(connection: &mut Connection, legacy: Option<&Path>) -> Result<()> {
    connection.busy_timeout(Duration::from_secs(30))?;
    connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")?;
    // integrity_check can return multiple rows when it finds multiple
    // problems; inspecting only the first row could accidentally accept a
    // damaged database if the first result happened to be "ok".
    let integrity = connection
        .prepare("PRAGMA integrity_check")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if integrity.as_slice() != ["ok"] {
        bail!("SQLite integrity check failed: {}", integrity.join("; "));
    }
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let needs_synthetic_tab_cleanup = (1..=7).contains(&version);
    let app: i64 = tx.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if version == 0 {
        let tables: i64 = tx.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        if tables != 0 || app != 0 {
            bail!("unversioned/nonempty SQLite database; refusing to overwrite");
        }
        tx.execute_batch(SCHEMA)?;
        tx.execute_batch(IDENTITY_SCHEMA)?;
        tx.execute_batch(ADMISSION_SCHEMA)?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", VERSION)?;
    } else if version == 1 && app == APPLICATION_ID {
        // Migrate provider-thread mappings, retention timestamps, and tenant ownership.
        tx.execute_batch(PROVIDER_THREADS_SCHEMA)?;
        tx.execute_batch(
            "ALTER TABLE conversations ADD COLUMN last_activity_at INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE conversations ADD COLUMN owner_key_id TEXT NOT NULL DEFAULT 'local';
             UPDATE conversations SET last_activity_at = unixepoch() WHERE last_activity_at = 0;",
        )?;
        tx.execute_batch(ROLLING_SUMMARIES_SCHEMA)?;
        tx.execute_batch(MEMORY_SCHEMA)?;
        tx.pragma_update(None, "user_version", VERSION)?;
    } else if version == 2 && app == APPLICATION_ID {
        tx.execute_batch(
            "ALTER TABLE conversations ADD COLUMN last_activity_at INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE conversations ADD COLUMN owner_key_id TEXT NOT NULL DEFAULT 'local';
             UPDATE conversations SET last_activity_at = unixepoch() WHERE last_activity_at = 0;",
        )?;
        tx.execute_batch(ROLLING_SUMMARIES_SCHEMA)?;
        tx.execute_batch(MEMORY_SCHEMA)?;
        tx.pragma_update(None, "user_version", VERSION)?;
    } else if version == 3 && app == APPLICATION_ID {
        tx.execute_batch(
            "ALTER TABLE conversations ADD COLUMN owner_key_id TEXT NOT NULL DEFAULT 'local';",
        )?;
        tx.execute_batch(ROLLING_SUMMARIES_SCHEMA)?;
        tx.execute_batch(MEMORY_SCHEMA)?;
        tx.pragma_update(None, "user_version", VERSION)?;
    } else if version == 4 && app == APPLICATION_ID {
        tx.execute_batch(ROLLING_SUMMARIES_SCHEMA)?;
        tx.execute_batch(MEMORY_SCHEMA)?;
        tx.pragma_update(None, "user_version", VERSION)?;
    } else if version == 5 && app == APPLICATION_ID {
        tx.execute_batch(MEMORY_SCHEMA)?;
        tx.pragma_update(None, "user_version", VERSION)?;
    } else if version == 6 && app == APPLICATION_ID {
        tx.pragma_update(None, "user_version", VERSION)?;
    } else if version == 7 && app == APPLICATION_ID {
        // The v8 column removal is performed after legacy synthetic values are cleaned.
    } else if version == 8 && app == APPLICATION_ID {
        // Version 9 invalidates legacy markers without changing table definitions.
    } else if version == 9 && app == APPLICATION_ID {
        // Version 10 introduces durable conversation identities.
    } else if version == 10 && app == APPLICATION_ID {
        // Version 11 introduces bounded absent-ID admissions.
    } else if version == 11 && app == APPLICATION_ID {
        // Version 12 adds private memory consent and item revision counters.
    } else if version == 12 && app == APPLICATION_ID {
        // Version 13 adds optional derived message fingerprints.
    } else if version != VERSION || app != APPLICATION_ID {
        bail!("unsupported conversation schema version {version} (expected {VERSION}) or application id {app}");
    }
    // Remove historical synthetic tab IDs only when migrating an existing schema.
    // Running this on every startup would erase live conversation affinity written
    // after the migration had already completed.
    if needs_synthetic_tab_cleanup {
        tx.execute(
            "UPDATE conversations SET tab_id = NULL WHERE substr(tab_id, 1, 4) = 'tab-'",
            [],
        )?;
    }
    // Remove the obsolete affinity column only after legacy synthetic values
    // have been cleared. Versions 1–7 all contain this column; a new
    // database is created without it by SCHEMA.
    if needs_synthetic_tab_cleanup {
        tx.execute_batch("ALTER TABLE conversations DROP COLUMN tab_id;")?;
        // Version 7 does not run one of the earlier migration branches that
        // already advances user_version. Commit the schema and version together.
        tx.pragma_update(None, "user_version", VERSION)?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS conversations_owner_key_id_idx ON conversations(owner_key_id, id);",
    )?;
    if (1..10).contains(&version) {
        tx.execute_batch(IDENTITY_SCHEMA)?;
        tx.execute(
            "INSERT INTO conversation_identities(conversation_id)
             SELECT id FROM conversations",
            [],
        )?;
    }
    if (1..11).contains(&version) {
        tx.execute_batch(ADMISSION_SCHEMA)?;
    }
    if (0..12).contains(&version) {
        tx.execute_batch(MEMORY_REVISION_SCHEMA)?;
    }
    if (0..13).contains(&version) {
        tx.execute_batch(FINGERPRINT_SCHEMA)?;
    }
    validate_schema(&tx)?;
    tx.execute(
        "DELETE FROM conversation_admissions WHERE expires_at <= unixepoch()",
        [],
    )?;
    if (1..9).contains(&version) {
        // Older releases accepted client-supplied sync claims. There is no
        // reliable provenance for existing markers, so preserve the mappings
        // but require a fresh replay before any future Delta.
        tx.execute("UPDATE provider_threads SET synced_through_message_id = NULL WHERE synced_through_message_id IS NOT NULL", [])?;
    }
    if (1..VERSION).contains(&version) {
        tx.pragma_update(None, "user_version", VERSION)?;
    }
    let imported: Option<String> = tx
        .query_row(
            "SELECT value FROM metadata WHERE key='legacy_import_complete'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if imported.as_deref().is_some_and(|value| value != "1") {
        bail!("invalid legacy import completion marker");
    }
    if imported.is_none() {
        let count: i64 =
            tx.query_row("SELECT count(*) FROM conversations", [], |row| row.get(0))?;
        if count != 0 {
            bail!("missing import marker in populated conversation database");
        }
        if let Some(path) = legacy {
            match fs::read(path) {
                Ok(bytes) => {
                    let snapshot: HashMap<String, Conversation> = serde_json::from_slice(&bytes)
                        .with_context(|| format!("importing legacy snapshot {}", path.display()))?;
                    for (id, mut conversation) in snapshot {
                        if id != conversation.id {
                            bail!("legacy conversation key/id mismatch for '{id}'");
                        }
                        // Apply the same rule as the schema-v7 migration to JSON
                        // imports into a brand-new database. There is no prior
                        // schema version to trigger the migration cleanup here.
                        if conversation
                            .tab_id
                            .as_deref()
                            .is_some_and(|tab_id| tab_id.starts_with("tab-"))
                        {
                            conversation.tab_id = None;
                        }
                        append(&tx, &conversation, 0)?;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("reading legacy conversation snapshot"),
            }
        }
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES('legacy_import_complete','1')",
            [],
        )?;
    }
    let missing_identity = tx
        .prepare(
            "SELECT 1 FROM conversations c LEFT JOIN conversation_identities i
             ON i.conversation_id = c.id WHERE i.conversation_id IS NULL LIMIT 1",
        )?
        .exists([])?;
    if missing_identity {
        bail!("conversation database has missing durable identities");
    }
    let foreign_key_failure = tx.prepare("PRAGMA foreign_key_check")?.exists([])?;
    if foreign_key_failure {
        bail!("conversation database has invalid foreign keys");
    }
    validate_transcripts(&tx)?;
    tx.commit()?;
    Ok(())
}

// Startup needs validation, not a retained conversation or transcript.
// The outer cursor and each ordered message scan share the startup transaction.
fn validate_transcripts(connection: &Connection) -> Result<()> {
    let mut statement = connection.prepare("SELECT id, provider FROM conversations")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let _: Option<String> = row.get(1)?;
        visit_messages(connection, &id, |_| Ok(()))?;
    }
    Ok(())
}

fn validate_schema(connection: &Connection) -> Result<()> {
    // The current schema is owned by this application. Fail closed if its definitions
    // were changed, including constraints that SELECT alone cannot validate.
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(SCHEMA)?;
    expected.execute_batch(IDENTITY_SCHEMA)?;
    expected.execute_batch(ADMISSION_SCHEMA)?;
    expected.execute_batch(MEMORY_REVISION_SCHEMA)?;
    expected.execute_batch(FINGERPRINT_SCHEMA)?;
    for table in [
        "conversations",
        "messages",
        "metadata",
        "provider_threads",
        "conversation_summaries",
        "memory_settings",
        "memory_items",
        "conversation_identities",
        "conversation_admissions",
        "message_fingerprints",
    ] {
        let sql = |database: &Connection| -> Result<String> {
            Ok(database.query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get::<_, String>(0),
            )?)
        };
        let normalize = |sql: String| sql.split_whitespace().collect::<String>().to_lowercase();
        if normalize(sql(connection)?) != normalize(sql(&expected)?) {
            bail!("invalid schema definition for table '{table}'; expected version {VERSION}");
        }
    }
    for trigger in [
        "conversation_identity_on_insert",
        "conversation_admission_on_insert",
        "memory_consent_on_insert",
        "memory_consent_on_update",
        "memory_revision_on_update",
        "message_fingerprint_on_insert",
        "message_fingerprint_on_update",
        "message_fingerprint_on_delete",
    ] {
        let trigger_sql = |database: &Connection| -> Result<String> {
            Ok(database.query_row(
                "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1",
                [trigger],
                |row| row.get(0),
            )?)
        };
        let normalize = |sql: String| sql.split_whitespace().collect::<String>().to_lowercase();
        if normalize(trigger_sql(connection)?) != normalize(trigger_sql(&expected)?) {
            bail!("invalid schema trigger '{trigger}'");
        }
    }
    Ok(())
}

pub(super) fn load(connection: &Connection, id: &str) -> Result<Option<Conversation>> {
    let provider = connection
        .query_row(
            "SELECT provider FROM conversations WHERE id=?1",
            [id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?;
    let Some(provider) = provider else {
        return Ok(None);
    };
    let mut messages = Vec::new();
    visit_messages(connection, id, |message| {
        messages.push(message);
        Ok(())
    })?;
    Ok(Some(Conversation {
        id: id.to_owned(),
        messages,
        provider,
        // Compatibility field only; browser tab identifiers are no longer persisted.
        tab_id: None,
    }))
}

// Callers that combine this scan with metadata must hold a single read or
// write transaction. Only publish an accumulated result after the scan succeeds.
fn visit_messages(
    connection: &Connection,
    id: &str,
    mut visit: impl FnMut(ChatMessage) -> Result<()>,
) -> Result<i64> {
    let mut statement = connection.prepare(
        "SELECT position, role, content FROM messages WHERE conversation_id=?1 ORDER BY position",
    )?;
    let rows = statement.query_map([id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            ChatMessage {
                role: row.get(1)?,
                content: row.get(2)?,
            },
        ))
    })?;
    let mut count = 0i64;
    for row in rows {
        let (position, message) = row?;
        if position != count {
            bail!("invalid message ordering in conversation '{id}' at position {position}");
        }
        visit(message)?;
        count = count.checked_add(1).context("message count overflow")?;
    }
    Ok(count)
}

/// Verified only for this positional window and read snapshot. Not a
/// completeness certificate or remote synchronization proof.
#[derive(Debug, PartialEq, Eq)]
#[allow(dead_code)] // Internal read feature; exact matcher integration follows.
pub(crate) struct VerifiedFingerprintWindow {
    pub(crate) identity: super::ConversationIdentity,
    pub(crate) start: i64,
    pub(crate) keys: Vec<[u8; 32]>,
}

pub(super) fn verified_fingerprint_window(
    tx: &rusqlite::Transaction<'_>,
    owner: &str,
    id: &str,
    start: i64,
    count: usize,
) -> Result<Option<VerifiedFingerprintWindow>> {
    use rusqlite::types::ValueRef;

    const MAX_ROWS: usize = 128;
    anyhow::ensure!(
        start >= 0 && (1..=MAX_ROWS).contains(&count),
        "invalid fingerprint window"
    );
    let end = start
        .checked_add(count as i64)
        .context("fingerprint window position overflow")?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT owner_key_id FROM conversations WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    match existing {
        Some(existing) if existing == owner => {}
        Some(_) => bail!("conversation belongs to another API key"),
        None => return Ok(None),
    }
    let identity = super::read_identity(tx, id)?;
    let mut statement = tx.prepare(
        "SELECT m.position,m.role,m.content,f.version,f.digest
         FROM messages m LEFT JOIN message_fingerprints f
         ON f.conversation_id=m.conversation_id AND f.position=m.position
         WHERE m.conversation_id=?1 AND m.position>=?2 AND m.position<?3
         ORDER BY m.position",
    )?;
    let mut rows = statement.query(params![id, start, end])?;
    let mut keys = Vec::with_capacity(count);
    let mut valid = true;
    let mut position = start;
    while let Some(row) = rows.next()? {
        let actual: i64 = row.get(0)?;
        if actual != position {
            valid = false;
        }
        let message = ChatMessage {
            role: row.get(1)?,
            content: row.get(2)?,
        };
        let expected = message_fingerprint(&message);
        let matches = matches!(row.get_ref(3)?, ValueRef::Integer(1))
            && matches!(row.get_ref(4)?, ValueRef::Blob(bytes) if bytes == expected.as_slice());
        valid &= matches;
        keys.push(expected);
        position = actual.checked_add(1).context("message position overflow")?;
    }
    if !valid || keys.len() != count || position != end {
        return Ok(None);
    }
    Ok(Some(VerifiedFingerprintWindow {
        identity,
        start,
        keys,
    }))
}

// Validate the full canonical transcript but retain only exact comparison
// windows, not all message payloads. No fingerprint metadata is trusted.
pub(super) struct CommitEvidence {
    pub(super) count: usize,
    pub(super) overlap: usize,
    pub(super) replay: bool,
    pub(super) marker: Option<String>,
    pub(super) planned_marker: Option<String>,
}

// Fork the SHA state before closing the JSON array. Both digests use the
// same compact serde_json message encoding; only array separators are manual.
#[derive(Clone)]
struct TranscriptArrayDigest {
    writer: super::TranscriptDigestWriter,
    empty: bool,
}

impl TranscriptArrayDigest {
    fn new() -> Result<Self> {
        use std::io::Write;
        let mut writer = super::TranscriptDigestWriter::new();
        writer.write_all(b"[")?;
        Ok(Self {
            writer,
            empty: true,
        })
    }

    fn push(&mut self, message: &ChatMessage) -> Result<()> {
        use std::io::Write;
        if !self.empty {
            self.writer.write_all(b",")?;
        }
        serde_json::to_writer(&mut self.writer, message)?;
        self.empty = false;
        Ok(())
    }

    fn finish(mut self) -> Result<String> {
        use std::io::Write;
        self.writer.write_all(b"]")?;
        Ok(self.writer.finish())
    }
}

pub(super) fn scan_commit_evidence(
    connection: &Connection,
    id: &str,
    incoming: &[ChatMessage],
    assistant: Option<&ChatMessage>,
    compute_marker: bool,
) -> Result<CommitEvidence> {
    anyhow::ensure!(
        incoming.len() <= super::MAX_COMPACT_CHAT_MESSAGES,
        "compact commit input too large"
    );
    // An absent conversation is valid before the first commit, but orphaned
    // messages and invalid provider metadata must still fail closed.
    let provider: Option<Option<String>> = connection
        .query_row(
            "SELECT provider FROM conversations WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let mut overlap = StreamingAdmissionMatch::new(incoming);
    let mut completed = assistant
        .filter(|_| !incoming.is_empty())
        .map(|message| StreamingAdmissionMatch::with_tail(incoming, Some(message)));
    let mut digest = compute_marker
        .then(TranscriptArrayDigest::new)
        .transpose()?;
    let count = visit_messages(connection, id, |message| {
        if let Some(digest) = digest.as_mut() {
            digest.push(&message)?;
        }
        overlap.observe(&message)?;
        if let Some(completed) = completed.as_mut() {
            completed.observe(&message)?;
        }
        Ok(())
    })?;
    if provider.is_none() && count != 0 {
        bail!("orphaned messages in conversation '{id}'");
    }
    let overlap = overlap.overlap();
    let replay = completed.is_some_and(|matcher| matcher.full_prefix_or_suffix());
    let marker = digest
        .clone()
        .map(TranscriptArrayDigest::finish)
        .transpose()?;
    let planned_marker = match (digest, assistant) {
        (Some(mut digest), Some(assistant)) => {
            if !replay {
                for message in &incoming[overlap..] {
                    digest.push(message)?;
                }
                digest.push(assistant)?;
            }
            Some(digest.finish()?)
        }
        _ => None,
    };
    Ok(CommitEvidence {
        count: usize::try_from(count)?,
        overlap,
        replay,
        marker,
        planned_marker,
    })
}

/// Exact streaming overlap evidence. Only the incoming pattern, a table of
/// indices and scalar state survive a row visit; no historical payloads do.
struct StreamingAdmissionMatch<'a> {
    incoming: Vec<&'a ChatMessage>,
    prefix: Vec<usize>,
    count: usize,
    common: usize,
    matched: usize,
    last_is_assistant: bool,
}

impl<'a> StreamingAdmissionMatch<'a> {
    fn new(incoming: &'a [ChatMessage]) -> Self {
        Self::with_tail(incoming, None)
    }

    fn with_tail(incoming: &'a [ChatMessage], tail: Option<&'a ChatMessage>) -> Self {
        let incoming: Vec<_> = incoming.iter().chain(tail).collect();
        let mut prefix = vec![0; incoming.len()];
        for index in 1..incoming.len() {
            let mut matched = prefix[index - 1];
            while matched > 0 && incoming[index] != incoming[matched] {
                matched = prefix[matched - 1];
            }
            if incoming[index] == incoming[matched] {
                matched += 1;
            }
            prefix[index] = matched;
        }
        Self {
            incoming,
            prefix,
            count: 0,
            common: 0,
            matched: 0,
            last_is_assistant: false,
        }
    }

    fn observe(&mut self, message: &ChatMessage) -> Result<()> {
        if self.common == self.count && self.incoming.get(self.count).copied() == Some(message) {
            self.common += 1;
        }
        if !self.incoming.is_empty() {
            // A complete match at the previous row may have a proper border.
            // Fall back before indexing the pattern on the next row.
            if self.matched == self.incoming.len() {
                self.matched = self.prefix[self.matched - 1];
            }
            while self.matched > 0 && self.incoming[self.matched] != message {
                self.matched = self.prefix[self.matched - 1];
            }
            if self.incoming[self.matched] == message {
                self.matched += 1;
            }
        }
        self.last_is_assistant = message.role == "assistant";
        self.count = self
            .count
            .checked_add(1)
            .context("message count overflow")?;
        Ok(())
    }

    fn full_prefix_or_suffix(&self) -> bool {
        !self.incoming.is_empty()
            && (self.common == self.incoming.len() || self.matched == self.incoming.len())
    }

    fn overlap(&self) -> usize {
        if self.common == self.count || self.common >= 2 {
            self.common
        } else {
            self.matched
        }
    }
}

pub(super) struct AdmissionHistory {
    pub(super) count: usize,
    pub(super) common_prefix: usize,
    pub(super) overlap: usize,
    pub(super) last_is_assistant: bool,
    pub(super) marker: String,
}

/// The caller establishes owner and snapshot identity in the same transaction.
pub(super) fn scan_admission_history(
    connection: &Connection,
    id: &str,
    incoming: &[ChatMessage],
) -> Result<AdmissionHistory> {
    use serde::ser::SerializeSeq;
    use serde::Serializer;

    anyhow::ensure!(
        incoming.len() <= super::MAX_COMPACT_CHAT_MESSAGES,
        "compact admission input too large"
    );
    let _: Option<String> = connection.query_row(
        "SELECT provider FROM conversations WHERE id=?1",
        [id],
        |row| row.get(0),
    )?;
    let mut matcher = StreamingAdmissionMatch::new(incoming);
    let mut writer = super::TranscriptDigestWriter::new();
    let mut serializer = serde_json::Serializer::new(&mut writer);
    let mut sequence = (&mut serializer).serialize_seq(None)?;
    let count = visit_messages(connection, id, |message| {
        sequence.serialize_element(&message)?;
        matcher.observe(&message)
    })?;
    sequence.end()?;
    anyhow::ensure!(
        usize::try_from(count)? == matcher.count,
        "message count mismatch"
    );
    Ok(AdmissionHistory {
        count: matcher.count,
        common_prefix: matcher.common,
        overlap: matcher.overlap(),
        last_is_assistant: matcher.last_is_assistant,
        marker: writer.finish(),
    })
}

#[cfg(test)]
#[test]
fn streaming_admission_match_agrees_with_legacy_exact_overlap() {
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
            content: "中文 🦀".into(),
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
            let mut matcher = StreamingAdmissionMatch::new(incoming);
            for message in stored {
                matcher.observe(message).unwrap();
            }
            let unseen = crate::context::messages_after_overlap(stored, incoming);
            assert_eq!(matcher.overlap(), incoming.len() - unseen.len());
            assert_eq!(matcher.count, stored.len());
            assert_eq!(
                matcher.last_is_assistant,
                stored
                    .last()
                    .is_some_and(|message| message.role == "assistant")
            );
            for budget in [0, 32, 8000] {
                assert_eq!(
                    crate::context::safe_delta_from_evidence(
                        matcher.count,
                        matcher.common,
                        matcher.last_is_assistant,
                        incoming,
                        matcher.overlap(),
                        budget,
                    ),
                    crate::context::safe_delta(stored, incoming, budget)
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn forked_array_digest_matches_canonical_json_for_prefix_and_append() {
    let messages = [
        ChatMessage {
            role: "user".into(),
            content: "quote \" slash \\ newline \n null \0 中文 🦀".into(),
        },
        ChatMessage {
            role: "assistant".into(),
            content: String::new(),
        },
        ChatMessage {
            role: "user".into(),
            content: "repeat".repeat(4096),
        },
    ];
    for split in 0..=messages.len() {
        let mut digest = TranscriptArrayDigest::new().unwrap();
        for message in &messages[..split] {
            digest.push(message).unwrap();
        }
        assert_eq!(
            digest.clone().finish().unwrap(),
            super::transcript_marker(&messages[..split])
        );
        for message in &messages[split..] {
            digest.push(message).unwrap();
        }
        assert_eq!(
            digest.finish().unwrap(),
            super::transcript_marker(&messages)
        );
    }
}

#[cfg(test)]
#[test]
fn streaming_commit_replay_agrees_with_legacy_exact_completed_turn() {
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
            content: "中文 🦀".into(),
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
                let mut matcher = StreamingAdmissionMatch::with_tail(incoming, Some(assistant));
                for message in stored {
                    matcher.observe(message).unwrap();
                }
                assert_eq!(
                    !incoming.is_empty() && matcher.full_prefix_or_suffix(),
                    super::completed_turn_replayed(stored, incoming, assistant)
                );
            }
        }
    }
}

pub(super) fn rolling_summary(
    connection: &Connection,
    id: &str,
    covered: usize,
    max_chars: usize,
) -> Result<String> {
    let mut statement = connection.prepare(
        "SELECT role,content FROM messages WHERE conversation_id=?1 AND position<?2
         ORDER BY position DESC",
    )?;
    let mut rows = statement.query(params![id, i64::try_from(covered)?])?;
    let mut lines = Vec::new();
    let mut used = 0;
    while let Some(row) = rows.next()? {
        let message = ChatMessage {
            role: row.get(0)?,
            content: row.get(1)?,
        };
        if !super::push_summary_line(&mut lines, &mut used, &message, max_chars) {
            break;
        }
    }
    lines.reverse();
    Ok(lines.join("\n"))
}

// The positional primary key bounds message payload retrieval; COUNT still
// scans index entries. Unselected payloads are not validated by this API.
pub(super) fn indexed_exact_overlap(
    tx: &rusqlite::Transaction<'_>,
    owner: &str,
    id: &str,
    incoming: &[ChatMessage],
) -> Result<Option<usize>> {
    const MAX_INCOMING: usize = 128;
    let existing: Option<String> = tx
        .query_row(
            "SELECT owner_key_id FROM conversations WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    match existing {
        Some(existing) if existing == owner => {}
        Some(_) => bail!("conversation belongs to another API key"),
        None => return Ok(None),
    }
    if incoming.len() > MAX_INCOMING {
        return Ok(None);
    }
    let (count, minimum, maximum, invalid): (i64, Option<i64>, Option<i64>, bool) = tx.query_row(
        "SELECT count(*),min(position),max(position),
                    coalesce(max(typeof(position)!='integer'),0)
             FROM messages WHERE conversation_id=?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if invalid
        || (count == 0 && (minimum.is_some() || maximum.is_some()))
        || (count > 0 && (minimum != Some(0) || maximum != Some(count - 1)))
    {
        bail!("invalid message ordering in conversation '{id}'");
    }
    let limit = count.min(incoming.len() as i64);
    if limit == 0 {
        return Ok(Some(0));
    }

    let read = |start: i64| -> Result<Vec<ChatMessage>> {
        let mut statement = tx.prepare(
            "SELECT position,role,content FROM messages
             WHERE conversation_id=?1 AND position>=?2 AND position<?3
             ORDER BY position",
        )?;
        let mut rows = statement.query(params![id, start, start + limit])?;
        let mut messages = Vec::with_capacity(limit as usize);
        while let Some(row) = rows.next()? {
            let position: i64 = row.get(0)?;
            if position != start + messages.len() as i64 {
                bail!("invalid message ordering in conversation '{id}'");
            }
            messages.push(ChatMessage {
                role: row.get(1)?,
                content: row.get(2)?,
            });
        }
        if messages.len() != limit as usize {
            bail!("incomplete indexed message window in conversation '{id}'");
        }
        Ok(messages)
    };
    let prefix = read(0)?;
    let common = prefix
        .iter()
        .zip(incoming)
        .take_while(|(left, right)| left == right)
        .count();
    if common as i64 == count || common >= 2 {
        return Ok(Some(common));
    }
    // When the windows coincide reuse the decoded rows.
    let suffix = if count == limit {
        prefix
    } else {
        drop(prefix);
        read(count - limit)?
    };
    Ok(Some(crate::context::longest_suffix_prefix(
        &suffix, incoming,
    )))
}

// Validate all canonical rows before a bounded context-only result is
// returned. This is a streaming validation, not a bound on scanned rows.
pub(super) fn validate_message_rows(connection: &Connection, id: &str) -> Result<i64> {
    visit_messages(connection, id, |_| Ok(()))
}

// The caller has already validated every canonical row in this snapshot.
// Select a chronological suffix of history plus unseen incoming messages.
pub(super) fn select_context_suffix(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    unseen: &[ChatMessage],
    budget: usize,
) -> Result<Vec<ChatMessage>> {
    let mut messages = Vec::new();
    let mut tokens = 0usize;
    let mut push = |message: &ChatMessage| {
        let cost = crate::context::estimate_message_tokens(&message.content).saturating_add(8);
        let next = tokens.saturating_add(cost);
        if !messages.is_empty() && next > budget {
            return false;
        }
        messages.push(message.clone());
        tokens = next;
        true
    };
    let mut all_incoming_fit = true;
    for message in unseen.iter().rev() {
        if !push(message) {
            all_incoming_fit = false;
            break;
        }
    }
    if all_incoming_fit {
        let mut statement = tx.prepare(
            "SELECT role,content FROM messages WHERE conversation_id=?1 ORDER BY position DESC",
        )?;
        let mut rows = statement.query([id])?;
        while let Some(row) = rows.next()? {
            let message = ChatMessage {
                role: row.get(0)?,
                content: row.get(1)?,
            };
            if !push(&message) {
                break;
            }
        }
    }
    messages.reverse();
    Ok(messages)
}

pub(super) fn append(
    connection: &Connection,
    conversation: &Conversation,
    first: usize,
) -> Result<()> {
    append_owned(connection, conversation, first, "local")
}

pub(super) fn append_owned(
    connection: &Connection,
    conversation: &Conversation,
    first: usize,
    owner_key_id: &str,
) -> Result<()> {
    append_messages_owned(
        connection,
        &conversation.id,
        conversation.provider.as_deref(),
        first,
        conversation.messages.get(first..).unwrap_or(&[]),
        owner_key_id,
    )
}

pub(super) fn append_messages_owned(
    connection: &Connection,
    id: &str,
    provider: Option<&str>,
    first: usize,
    messages: &[ChatMessage],
    owner_key_id: &str,
) -> Result<()> {
    let existing_owner: Option<String> = connection
        .query_row(
            "SELECT owner_key_id FROM conversations WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    if existing_owner
        .as_deref()
        .is_some_and(|existing| existing != owner_key_id)
    {
        bail!("conversation belongs to another API key");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64;
    connection.execute(
        "INSERT INTO conversations(id,provider,last_activity_at,owner_key_id)
         VALUES(?1,?2,?3,?4)
         ON CONFLICT(id) DO UPDATE SET provider=excluded.provider,
             last_activity_at=excluded.last_activity_at",
        params![id, provider, now, owner_key_id],
    )?;
    let mut insert = connection.prepare(
        "INSERT INTO messages(conversation_id,position,role,content) VALUES(?1,?2,?3,?4)",
    )?;
    let mut fingerprint = connection.prepare(
        "INSERT INTO message_fingerprints(conversation_id,position,version,digest)
         VALUES(?1,?2,1,?3)",
    )?;
    for (offset, message) in messages.iter().enumerate() {
        let position = i64::try_from(
            first
                .checked_add(offset)
                .context("message position overflow")?,
        )?;
        insert.execute(params![id, position, message.role, message.content])?;
        let digest = message_fingerprint(message);
        fingerprint.execute(params![id, position, digest.as_slice()])?;
    }
    let updated = connection.execute(
        "UPDATE conversation_identities SET generation = generation + 1
         WHERE conversation_id = ?1",
        [id],
    )?;
    if updated != 1 {
        bail!("conversation durable identity missing during append");
    }
    Ok(())
}

#[cfg(test)]
#[allow(dead_code)] // This module is also compiled through the standalone SQLite benchmark.
mod concurrency_configuration_tests {
    #[test]
    fn verified_window_rejects_bad_keys_and_preserves_snapshot() -> super::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "chat-gateway-verified-window-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let mut writer = super::open(Some(&path), None)?;
        let mut reader = super::open(Some(&path), None)?;
        let conversation = super::Conversation {
            id: "window".into(),
            messages: vec![
                super::ChatMessage {
                    role: "user".into(),
                    content: "中文 🦀".into(),
                },
                super::ChatMessage {
                    role: "assistant".into(),
                    content: "answer".into(),
                },
            ],
            provider: None,
            tab_id: None,
        };
        let tx = writer.transaction()?;
        super::append_owned(&tx, &conversation, 0, "owner")?;
        tx.commit()?;
        let tx = reader.transaction()?;
        let read =
            |start, count| super::verified_fingerprint_window(&tx, "owner", "window", start, count);
        let verified = read(0, 2)?.unwrap();
        assert_eq!(verified.start, 0);
        assert_eq!(
            verified.keys,
            conversation
                .messages
                .iter()
                .map(super::message_fingerprint)
                .collect::<Vec<_>>()
        );
        assert!(read(0, 0).is_err());
        assert!(read(0, 129).is_err());
        assert!(read(-1, 1).is_err());
        assert!(read(i64::MAX, 1).is_err());
        assert!(read(1, 2)?.is_none());
        assert!(super::verified_fingerprint_window(&tx, "other", "window", 0, 1).is_err());
        assert!(super::verified_fingerprint_window(&tx, "owner", "missing", 0, 1)?.is_none());
        writer.execute(
            "UPDATE message_fingerprints SET digest=zeroblob(32)
             WHERE conversation_id='window' AND position=1",
            [],
        )?;
        assert_eq!(read(0, 2)?, Some(verified));
        tx.commit()?;
        let tx = reader.transaction()?;
        assert!(super::verified_fingerprint_window(&tx, "owner", "window", 0, 2)?.is_none());
        assert!(super::verified_fingerprint_window(&tx, "owner", "window", 0, 1)?.is_some());
        tx.commit()?;
        writer.execute(
            "DELETE FROM message_fingerprints WHERE conversation_id='window' AND position=0",
            [],
        )?;
        let tx = reader.transaction()?;
        assert!(super::verified_fingerprint_window(&tx, "owner", "window", 0, 1)?.is_none());
        tx.commit()?;
        writer.execute(
            "UPDATE messages SET content=x'80' WHERE conversation_id='window' AND position=1",
            [],
        )?;
        let tx = reader.transaction()?;
        assert!(super::verified_fingerprint_window(&tx, "owner", "window", 0, 2).is_err());
        tx.commit()?;
        writer.execute(
            "UPDATE messages SET content='answer',position=2
             WHERE conversation_id='window' AND position=1",
            [],
        )?;
        let tx = reader.transaction()?;
        assert!(super::verified_fingerprint_window(&tx, "owner", "window", 0, 3)?.is_none());
        tx.commit()?;
        writer.execute(
            "UPDATE messages SET position=1 WHERE conversation_id='window' AND position=2",
            [],
        )?;
        drop(reader);
        let mut reader = super::open(Some(&path), None)?;
        let tx = reader.transaction()?;
        assert!(super::verified_fingerprint_window(&tx, "owner", "window", 0, 2)?.is_none());
        tx.commit()?;
        drop(reader);
        drop(writer);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
        Ok(())
    }

    #[test]
    fn startup_streaming_validation_preserves_corruption_checks() -> super::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "chat-gateway-stream-validation-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let mut connection = super::open(Some(&path), None)?;
        let tx = connection.transaction()?;
        for index in 0..24 {
            let conversation = super::Conversation {
                id: format!("history-{index}"),
                messages: if index == 0 {
                    Vec::new()
                } else {
                    vec![
                        super::ChatMessage {
                            role: "user".into(),
                            content: "中文 🦀".repeat(4096),
                        },
                        super::ChatMessage {
                            role: "assistant".into(),
                            content: "answer".into(),
                        },
                    ]
                },
                provider: None,
                tab_id: None,
            };
            super::append(&tx, &conversation, 0)?;
        }
        tx.commit()?;
        drop(connection);
        let connection = super::open(Some(&path), None)?;
        assert_eq!(
            super::load(&connection, "history-23")?
                .unwrap()
                .messages
                .len(),
            2
        );
        connection.execute(
            "UPDATE conversations SET provider=x'80' WHERE id='history-0'",
            [],
        )?;
        assert!(super::open(Some(&path), None).is_err());
        connection.execute(
            "UPDATE conversations SET provider=NULL WHERE id='history-0'",
            [],
        )?;
        connection.execute(
            "UPDATE messages SET content=x'80' WHERE conversation_id='history-1' AND position=1",
            [],
        )?;
        assert!(super::open(Some(&path), None).is_err());
        connection.execute(
            "UPDATE messages SET content='answer' WHERE conversation_id='history-1' AND position=1",
            [],
        )?;
        connection.execute(
            "UPDATE messages SET position=2 WHERE conversation_id='history-1' AND position=1",
            [],
        )?;
        let error = super::open(Some(&path), None).unwrap_err();
        assert!(format!("{error:#}").contains("invalid message ordering"));
        connection.execute(
            "UPDATE messages SET position=1 WHERE conversation_id='history-1' AND position=2",
            [],
        )?;
        assert!(super::open(Some(&path), None).is_ok());
        drop(connection);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
        Ok(())
    }

    #[test]
    fn fingerprint_migration_append_rollback_and_invalidation() -> super::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "chat-gateway-fingerprint-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let mut writer = super::open(Some(&path), None)?;
        let mut conversation = super::Conversation {
            id: "fingerprint".into(),
            messages: vec![super::ChatMessage {
                role: "user".into(),
                content: "中文 🦀".into(),
            }],
            provider: None,
            tab_id: None,
        };
        let tx = writer.transaction()?;
        super::append(&tx, &conversation, 0)?;
        tx.commit()?;
        writer.execute_batch(
            "DROP TRIGGER message_fingerprint_on_insert;
             DROP TRIGGER message_fingerprint_on_update;
             DROP TRIGGER message_fingerprint_on_delete;
             DROP TABLE message_fingerprints;
             PRAGMA user_version=12;",
        )?;
        drop(writer);
        let mut writer = super::open(Some(&path), None)?;
        let reader = super::open(Some(&path), None)?;
        assert_eq!(
            super::load(&reader, &conversation.id)?,
            Some(conversation.clone())
        );
        let count = |db: &rusqlite::Connection| -> super::Result<i64> {
            Ok(
                db.query_row("SELECT count(*) FROM message_fingerprints", [], |r| {
                    r.get(0)
                })?,
            )
        };
        assert_eq!(count(&reader)?, 0);
        conversation.messages.push(super::ChatMessage {
            role: "assistant".into(),
            content: "answer".into(),
        });
        let tx = writer.transaction()?;
        super::append(&tx, &conversation, 1)?;
        assert_eq!(count(&tx)?, 1);
        assert_eq!(count(&reader)?, 0);
        tx.rollback()?;
        assert_eq!(count(&reader)?, 0);
        let tx = writer.transaction()?;
        super::append(&tx, &conversation, 1)?;
        tx.commit()?;
        assert_eq!(count(&reader)?, 1);
        let digest: Vec<u8> = reader.query_row(
            "SELECT digest FROM message_fingerprints WHERE position=1",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(
            digest,
            super::message_fingerprint(&conversation.messages[1])
        );
        writer.execute(
            "UPDATE messages SET content='changed' WHERE conversation_id=?1 AND position=1",
            [&conversation.id],
        )?;
        assert_eq!(count(&reader)?, 0);
        conversation.messages.push(super::ChatMessage {
            role: "user".into(),
            content: "again".into(),
        });
        let tx = writer.transaction()?;
        super::append(&tx, &conversation, 2)?;
        tx.commit()?;
        assert_eq!(count(&reader)?, 1);
        writer.execute(
            "INSERT OR REPLACE INTO messages(conversation_id,position,role,content)
             VALUES(?1,2,'user','replacement')",
            [&conversation.id],
        )?;
        assert_eq!(count(&reader)?, 0);
        conversation.messages.push(super::ChatMessage {
            role: "assistant".into(),
            content: "last".into(),
        });
        let tx = writer.transaction()?;
        super::append(&tx, &conversation, 3)?;
        tx.commit()?;
        assert_eq!(count(&reader)?, 1);
        let tx = writer.transaction()?;
        tx.execute(
            "UPDATE messages SET position=4 WHERE conversation_id=?1 AND position=3",
            [&conversation.id],
        )?;
        assert_eq!(count(&tx)?, 0);
        assert_eq!(count(&reader)?, 1);
        tx.rollback()?;
        assert_eq!(count(&reader)?, 1);
        writer.execute(
            "UPDATE messages SET position=4 WHERE conversation_id=?1 AND position=3",
            [&conversation.id],
        )?;
        assert_eq!(count(&reader)?, 0);
        writer.execute(
            "UPDATE messages SET position=3 WHERE conversation_id=?1 AND position=4",
            [&conversation.id],
        )?;
        conversation.messages.push(super::ChatMessage {
            role: "user".into(),
            content: "delete".into(),
        });
        let tx = writer.transaction()?;
        super::append(&tx, &conversation, 4)?;
        tx.commit()?;
        assert_eq!(count(&reader)?, 1);
        writer.execute(
            "DELETE FROM messages WHERE conversation_id=?1 AND position=4",
            [&conversation.id],
        )?;
        assert_eq!(count(&reader)?, 0);
        let tx = writer.transaction()?;
        super::append(&tx, &conversation, 4)?;
        tx.commit()?;
        assert_eq!(count(&reader)?, 1);
        writer.execute("DELETE FROM conversations WHERE id=?1", [&conversation.id])?;
        assert_eq!(count(&reader)?, 0);
        drop(reader);
        drop(writer);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
        Ok(())
    }

    // Prototype only: the descriptor is never cached or used for dispatch.
    // The legacy digest is calculated from the exact ordered JSON array
    // without a transcript-sized Vec or serialized buffer.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Descriptor {
        identity: super::super::ConversationIdentity,
        count: i64,
        marker: String,
    }

    fn scan_descriptor(
        tx: &rusqlite::Transaction<'_>,
        owner: &str,
        id: &str,
    ) -> super::Result<Option<Descriptor>> {
        use rusqlite::OptionalExtension;
        use serde::ser::SerializeSeq;
        use serde::Serializer;
        use sha2::{Digest, Sha256};

        struct DigestWriter(Sha256);
        impl std::io::Write for DigestWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let actual_owner: Option<String> = tx
            .query_row(
                "SELECT owner_key_id FROM conversations WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        match actual_owner.as_deref() {
            None => return Ok(None),
            Some(actual) if actual != owner => anyhow::bail!("wrong owner"),
            Some(_) => {}
        }
        let identity = super::super::read_identity(tx, id)?;
        let mut writer = DigestWriter(Sha256::new());
        let mut serializer = serde_json::Serializer::new(&mut writer);
        let mut sequence = serializer.serialize_seq(None)?;
        let count = super::visit_messages(tx, id, |message| {
            sequence.serialize_element(&message)?;
            Ok(())
        })?;
        sequence.end()?;
        Ok(Some(Descriptor {
            identity,
            count,
            marker: format!("{:x}", writer.0.finalize()),
        }))
    }

    #[test]
    fn streamed_descriptor_matches_legacy_digest_and_rejects_corruption() -> super::Result<()> {
        use sha2::{Digest, Sha256};

        let mut connection = super::open(None, None)?;
        let tx = connection.transaction()?;
        assert!(scan_descriptor(&tx, "local", "missing")?.is_none());
        let mut conversation = super::Conversation {
            id: "descriptor".into(),
            messages: Vec::new(),
            provider: None,
            tab_id: None,
        };
        super::append(&tx, &conversation, 0)?;
        assert!(scan_descriptor(&tx, "other", "descriptor").is_err());
        let empty = scan_descriptor(&tx, "local", "descriptor")?.unwrap();
        assert_eq!(empty.count, 0);
        assert_eq!(empty.marker, format!("{:x}", Sha256::digest(b"[]")));
        conversation.messages = vec![
            super::ChatMessage {
                role: "user".into(),
                content: "Unicode 中文 🦀 \" \\ \n \0".into(),
            },
            super::ChatMessage {
                role: "assistant".into(),
                content: "same".repeat(4096),
            },
            super::ChatMessage {
                role: "user".into(),
                content: String::new(),
            },
        ];
        conversation.messages.push(conversation.messages[0].clone());
        super::append(&tx, &conversation, 0)?;
        let descriptor = scan_descriptor(&tx, "local", "descriptor")?.unwrap();
        let legacy = serde_json::to_vec(&conversation.messages)?;
        assert_eq!(descriptor.count, 4);
        assert_eq!(descriptor.marker, format!("{:x}", Sha256::digest(legacy)));
        assert_ne!(descriptor.identity, empty.identity);
        assert_eq!(super::load(&tx, "descriptor")?, Some(conversation));

        tx.execute(
            "UPDATE messages SET content=x'80' WHERE conversation_id='descriptor' AND position=1",
            [],
        )?;
        assert!(scan_descriptor(&tx, "local", "descriptor").is_err());
        assert!(super::load(&tx, "descriptor").is_err());
        tx.execute(
            "DELETE FROM messages WHERE conversation_id='descriptor' AND position=1",
            [],
        )?;
        assert!(scan_descriptor(&tx, "local", "descriptor").is_err());
        assert!(super::load(&tx, "descriptor").is_err());
        Ok(())
    }

    #[test]
    fn streamed_descriptor_is_snapshot_consistent_across_wal_append_and_restart(
    ) -> super::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "chat-gateway-descriptor-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let mut writer = super::open(Some(&path), None)?;
        let mut reader = super::open(Some(&path), None)?;
        let mut conversation = super::Conversation {
            id: "wal-descriptor".into(),
            messages: vec![super::ChatMessage {
                role: "user".into(),
                content: "before".into(),
            }],
            provider: None,
            tab_id: None,
        };
        let tx = writer.transaction()?;
        super::append(&tx, &conversation, 0)?;
        tx.commit()?;
        let snapshot = reader.transaction()?;
        let before = scan_descriptor(&snapshot, "local", &conversation.id)?.unwrap();
        conversation.messages.push(super::ChatMessage {
            role: "assistant".into(),
            content: "after".into(),
        });
        let tx = writer.transaction()?;
        super::append(&tx, &conversation, 1)?;
        tx.commit()?;
        assert_eq!(
            scan_descriptor(&snapshot, "local", &conversation.id)?,
            Some(before.clone())
        );
        snapshot.commit()?;
        let tx = reader.transaction()?;
        let after = scan_descriptor(&tx, "local", &conversation.id)?.unwrap();
        assert_eq!(after.count, 2);
        assert_ne!(after.identity, before.identity);
        assert_ne!(after.marker, before.marker);
        tx.commit()?;
        drop(reader);
        drop(writer);

        let mut restarted = super::open(Some(&path), None)?;
        let tx = restarted.transaction()?;
        assert_eq!(
            scan_descriptor(&tx, "local", &conversation.id)?,
            Some(after)
        );
        tx.commit()?;
        drop(restarted);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
        Ok(())
    }

    #[test]
    fn file_backed_database_enforces_expected_concurrency_pragmas() -> super::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "chat-gateway-sqlite-pragmas-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let connection = super::open(Some(&path), None)?;

        let journal_mode: String =
            connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let busy_timeout_ms: i64 =
            connection.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        let foreign_keys: i64 =
            connection.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        let synchronous: i64 = connection.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
        let schema_version: i64 =
            connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let application_id: i64 =
            connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;

        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(busy_timeout_ms, 30_000);
        assert_eq!(foreign_keys, 1);
        assert_eq!(synchronous, 2, "durable writes require synchronous=FULL");
        assert_eq!(schema_version, super::VERSION);
        assert_eq!(application_id, super::APPLICATION_ID);

        drop(connection);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
        Ok(())
    }

    #[test]
    fn independent_connections_can_open_the_same_wal_database() -> super::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "chat-gateway-sqlite-concurrent-open-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let first = super::open(Some(&path), None)?;
        let second = super::open(Some(&path), None)?;

        let first_mode: String = first.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let second_mode: String = second.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        assert_eq!(first_mode.to_ascii_lowercase(), "wal");
        assert_eq!(second_mode.to_ascii_lowercase(), "wal");

        // SQLite connection-local settings must be applied to every connection,
        // not just the connection that performed the initial schema setup.
        for connection in [&first, &second] {
            let busy_timeout_ms: i64 =
                connection.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
            let foreign_keys: i64 =
                connection.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
            let synchronous: i64 =
                connection.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
            assert_eq!(busy_timeout_ms, 30_000);
            assert_eq!(foreign_keys, 1);
            assert_eq!(synchronous, 2, "each connection must use synchronous=FULL");
        }

        drop(second);
        drop(first);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
        Ok(())
    }

    #[test]
    fn concurrent_writers_serialize_with_busy_timeout_without_losing_rows() -> super::Result<()> {
        use std::sync::mpsc;
        use std::time::Duration;

        let path = std::env::temp_dir().join(format!(
            "chat-gateway-sqlite-concurrent-writers-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let mut first = super::open(Some(&path), None)?;
        let mut second = super::open(Some(&path), None)?;
        let first_tx = first.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        first_tx.execute(
            "INSERT INTO conversations(id,provider,last_activity_at,owner_key_id)
             VALUES ('writer-first', NULL, 0, 'local')",
            [],
        )?;

        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let writer_path = path.clone();
        let second_writer = std::thread::spawn(move || -> super::Result<()> {
            started_tx.send(()).expect("test receiver stays connected");
            let transaction =
                second.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            transaction.execute(
                "INSERT INTO conversations(id,provider,last_activity_at,owner_key_id)
                 VALUES ('writer-second', NULL, 0, 'local')",
                [],
            )?;
            transaction.commit()?;
            finished_tx.send(()).expect("test receiver stays connected");
            Ok(())
        });

        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second writer should start");
        // The first transaction intentionally holds SQLite's writer lock. A
        // correctly configured busy timeout keeps the second writer blocked
        // until the first transaction releases that lock.
        if finished_rx.recv_timeout(Duration::from_millis(100)).is_ok() {
            anyhow::bail!("second writer finished while the first writer held the lock");
        }
        first_tx.commit()?;
        second_writer
            .join()
            .expect("second writer thread must not panic")?;

        let verifier = super::open(Some(&writer_path), None)?;
        let rows: i64 = verifier.query_row(
            "SELECT COUNT(*) FROM conversations WHERE id IN ('writer-first', 'writer-second')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(rows, 2, "both concurrent writes must be durable");

        drop(verifier);
        drop(first);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
        Ok(())
    }

    #[test]
    fn wal_reader_does_not_observe_uncommitted_writer_data() -> super::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "chat-gateway-sqlite-isolation-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let mut writer = super::open(Some(&path), None)?;
        let reader = super::open(Some(&path), None)?;
        let transaction =
            writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO conversations(id,provider,last_activity_at,owner_key_id)
             VALUES (?1, NULL, 0, 'local')",
            ["isolation-check"],
        )?;

        let before_commit: i64 = reader.query_row(
            "SELECT COUNT(*) FROM conversations WHERE id=?1",
            ["isolation-check"],
            |row| row.get(0),
        )?;
        assert_eq!(before_commit, 0, "reader must not see uncommitted writes");

        transaction.commit()?;
        let after_commit: i64 = reader.query_row(
            "SELECT COUNT(*) FROM conversations WHERE id=?1",
            ["isolation-check"],
            |row| row.get(0),
        )?;
        assert_eq!(after_commit, 1, "committed writes must become visible");

        drop(reader);
        drop(writer);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
        Ok(())
    }
}
