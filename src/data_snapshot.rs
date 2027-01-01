//! `--snapshot-data`: a consistent copy of the live data for checking a new
//! version against it (#2319). It only reads the live files, so the serving
//! version is not blocked. Conversations are copied whole, because a
//! migration must handle every row; of the audit only the tables are copied.

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

pub(crate) fn write(conversations: &Path, audit: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)?;
    if conversations.is_file() {
        let copy = target.join("conversations.sqlite3");
        create_private(&copy)?;
        let source = open_read_only(conversations)?;
        source
            .execute("VACUUM INTO ?1", [copy.to_string_lossy().as_ref()])
            .context("copying the conversation database")?;
    }
    if audit.is_file() {
        let copy = target.join("audit.sqlite3");
        create_private(&copy)?;
        copy_schema(&open_read_only(audit)?, &Connection::open(&copy)?)
            .context("copying the audit tables")?;
    }
    Ok(())
}

fn copy_schema(source: &Connection, copy: &Connection) -> rusqlite::Result<()> {
    let mut statements = source.prepare(
        "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' \
         ORDER BY CASE type WHEN 'table' THEN 0 ELSE 1 END, rowid",
    )?;
    for statement in statements.query_map([], |row| row.get::<_, String>(0))? {
        copy.execute_batch(&statement?)?;
    }
    for pragma in ["user_version", "application_id"] {
        let value: i64 = source.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))?;
        copy.pragma_update(None, pragma, value)?;
    }
    Ok(())
}

fn open_read_only(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(std::time::Duration::from_secs(30))?;
    Ok(connection)
}

/// SQLite fills an existing empty file, so its mode is right from the start.
fn create_private(path: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_conversations_and_only_the_tables_of_the_audit() {
        let dir = std::env::temp_dir().join(format!("cg-snapshot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (live, audit) = (dir.join("live.sqlite3"), dir.join("audit.sqlite3"));
        // Kept open and in WAL mode, like a serving gateway.
        let serving = Connection::open(&live).unwrap();
        serving
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA user_version=13; PRAGMA application_id=77;
                 CREATE TABLE t(v TEXT); INSERT INTO t VALUES('kept');",
            )
            .unwrap();
        let auditing = Connection::open(&audit).unwrap();
        auditing
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA user_version=2;
                 CREATE TABLE requests(body TEXT); CREATE INDEX i ON requests(body);
                 INSERT INTO requests VALUES('private');",
            )
            .unwrap();

        let out = dir.join("copy");
        write(&live, &audit, &out).unwrap();

        let copy = Connection::open(out.join("conversations.sqlite3")).unwrap();
        let read =
            |c: &Connection, sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(read(&copy, "SELECT count(*) FROM t"), 1);
        assert_eq!(read(&copy, "PRAGMA user_version"), 13);
        assert_eq!(read(&copy, "PRAGMA application_id"), 77);
        let copy = Connection::open(out.join("audit.sqlite3")).unwrap();
        assert_eq!(read(&copy, "SELECT count(*) FROM requests"), 0);
        assert_eq!(read(&copy, "PRAGMA user_version"), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |name: &str| {
                std::fs::metadata(out.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
            };
            assert_eq!(mode("conversations.sqlite3") & 0o777, 0o600);
            assert_eq!(mode("audit.sqlite3") & 0o777, 0o600);
        }
        // Never overwrites: the target must be new.
        assert!(write(&live, &audit, &out).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
