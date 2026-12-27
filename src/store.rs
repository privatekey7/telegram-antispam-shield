//! Durable state in a small SQLite file (see ADR 0007).
//!
//! The bot works without it: with no data directory, state lives in memory
//! and resets on restart. With one, trusted members, learned samples,
//! warnings and spam reports survive restarts.
//!
//! [`Store`] is a cheap, cloneable handle; every component that persists
//! something keeps its own clone.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

/// File name inside the data directory.
pub const DB_FILE: &str = "antispam.db";

/// Schema migrations, applied in order; `PRAGMA user_version` counts them.
const MIGRATIONS: &[&str] = &[
    "CREATE TABLE members (
        chat_id        INTEGER NOT NULL,
        user_id        INTEGER NOT NULL,
        clean_messages INTEGER NOT NULL DEFAULT 0,
        trusted        INTEGER NOT NULL DEFAULT 0,
        updated_at     INTEGER NOT NULL DEFAULT (unixepoch()),
        PRIMARY KEY (chat_id, user_id)
    ) WITHOUT ROWID;",
    "CREATE TABLE samples (
        id         INTEGER PRIMARY KEY,
        kind       TEXT    NOT NULL CHECK (kind IN ('spam', 'ham')),
        text       TEXT    NOT NULL,
        added_at   INTEGER NOT NULL DEFAULT (unixepoch())
    );
    CREATE TABLE warnings (
        chat_id    INTEGER NOT NULL,
        user_id    INTEGER NOT NULL,
        count      INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (chat_id, user_id)
    ) WITHOUT ROWID;
    CREATE TABLE reports (
        id         INTEGER PRIMARY KEY,
        chat_id    INTEGER NOT NULL,
        sender_id  INTEGER NOT NULL,
        text       TEXT    NOT NULL,
        created_at INTEGER NOT NULL DEFAULT (unixepoch())
    );",
    // Samples per chat (ADR 0011). Older samples have no chat and may have
    // been planted from any chat, so they are set aside, never loaded.
    "ALTER TABLE samples RENAME TO samples_unscoped;
    CREATE TABLE samples (
        id         INTEGER PRIMARY KEY,
        chat_id    INTEGER NOT NULL,
        kind       TEXT    NOT NULL CHECK (kind IN ('spam', 'ham')),
        text       TEXT    NOT NULL,
        added_at   INTEGER NOT NULL DEFAULT (unixepoch()),
        UNIQUE (chat_id, kind, text)
    );",
    // A random token per report, carried by its buttons: report IDs repeat
    // after a database reset, tokens do not. Older reports keep token 0, which
    // only buttons from before this migration (`ham:<id>`) carry.
    "ALTER TABLE reports ADD COLUMN token INTEGER NOT NULL DEFAULT 0;",
    // Sites, channels and bots from the profiles of banned members (ADR 0013).
    // `banned = 0`: an admin cleared the destination, so it is not learned.
    "CREATE TABLE profile_links (
        id         INTEGER PRIMARY KEY,
        chat_id    INTEGER NOT NULL,
        user_id    INTEGER NOT NULL,
        link       TEXT    NOT NULL,
        banned     INTEGER NOT NULL,
        added_at   INTEGER NOT NULL DEFAULT (unixepoch()),
        UNIQUE (chat_id, link)
    );",
];

/// One member's standing in one chat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemberRecord {
    pub clean_messages: u32,
    pub trusted: bool,
    /// Unix seconds of the last clean message or approval (stored as
    /// `updated_at`).
    pub active_at: i64,
}

/// Kind of a learned sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleKind {
    Spam,
    Ham,
}

impl SampleKind {
    fn as_str(self) -> &'static str {
        match self {
            SampleKind::Spam => "spam",
            SampleKind::Ham => "ham",
        }
    }
}

/// A learned sample as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SampleRecord {
    pub id: i64,
    pub chat_id: i64,
    pub text: String,
}

/// Admin warnings for one member: how many, and when the last one was given
/// (Unix seconds).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WarningRecord {
    pub count: u32,
    pub updated_at: i64,
}

/// A destination from the profile of `user_id`: learned from their ban, or
/// (`banned: false`) cleared by an admin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkRecord {
    pub chat_id: i64,
    pub user_id: i64,
    pub link: String,
    pub banned: bool,
}

/// What a spam report remembers, so its buttons work after a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportRecord {
    pub chat_id: i64,
    pub sender_id: i64,
    pub text: String,
}

/// Handle to the SQLite database.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    /// Open (or create) the database in `dir`.
    pub fn open(dir: &Path) -> Result<Store> {
        let path = dir.join(DB_FILE);
        let conn =
            Connection::open(&path).with_context(|| format!("cannot open {}", path.display()))?;
        // WAL keeps reads cheap while a write is in progress.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // With WAL, NORMAL still cannot corrupt the file; a power cut may
        // lose the last few writes (a trust count), and every write stops
        // waiting for the disk.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Store::with_connection(conn)
    }

    /// A throwaway database for tests.
    pub fn in_memory() -> Result<Store> {
        Store::with_connection(Connection::open_in_memory()?)
    }

    fn with_connection(conn: Connection) -> Result<Store> {
        migrate(&conn)?;
        Ok(Store {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// The connection. A poisoned lock only means another thread panicked
    /// mid-call; SQLite itself is still consistent.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every stored member, keyed by `(chat_id, user_id)`.
    pub fn members(&self) -> Result<Vec<((i64, i64), MemberRecord)>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT chat_id, user_id, clean_messages, trusted, updated_at FROM members")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                (row.get(0)?, row.get(1)?),
                MemberRecord {
                    clean_messages: row.get(2)?,
                    trusted: row.get(3)?,
                    active_at: row.get(4)?,
                },
            ))
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Insert or replace one member's record.
    pub fn save_member(&self, chat_id: i64, user_id: i64, record: MemberRecord) -> Result<()> {
        self.conn().execute(
            "INSERT INTO members (chat_id, user_id, clean_messages, trusted, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (chat_id, user_id) DO UPDATE SET
                 clean_messages = excluded.clean_messages,
                 trusted = excluded.trusted,
                 updated_at = excluded.updated_at",
            params![
                chat_id,
                user_id,
                record.clean_messages,
                record.trusted,
                record.active_at
            ],
        )?;
        Ok(())
    }

    /// Delete untrusted members last active before `untrusted_before` and,
    /// if given, trusted ones last active before `trusted_before` (Unix
    /// seconds).
    pub fn prune_members(&self, untrusted_before: i64, trusted_before: Option<i64>) -> Result<()> {
        self.conn().execute(
            "DELETE FROM members
             WHERE (trusted = 0 AND updated_at < ?1)
                OR (trusted = 1 AND ?2 IS NOT NULL AND updated_at < ?2)",
            params![untrusted_before, trusted_before],
        )?;
        Ok(())
    }

    /// Learned samples of `kind` in all chats, oldest first.
    pub fn samples(&self, kind: SampleKind) -> Result<Vec<SampleRecord>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT id, chat_id, text FROM samples WHERE kind = ?1 ORDER BY id")?;
        let rows = stmt.query_map([kind.as_str()], |row| {
            Ok(SampleRecord {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                text: row.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Add a sample to `chat_id` and return its ID, or `None` if the chat
    /// already has this exact text. Limits are kept by the caller.
    pub fn add_sample(&self, chat_id: i64, kind: SampleKind, text: &str) -> Result<Option<i64>> {
        self.conn()
            .query_row(
                "INSERT INTO samples (chat_id, kind, text) VALUES (?1, ?2, ?3)
                 ON CONFLICT DO NOTHING RETURNING id",
                params![chat_id, kind.as_str(), text],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Delete the sample with `id`.
    pub fn remove_sample(&self, id: i64) -> Result<()> {
        self.conn()
            .execute("DELETE FROM samples WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Every stored warning record, keyed by `(chat_id, user_id)`.
    pub fn warnings(&self) -> Result<Vec<((i64, i64), WarningRecord)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT chat_id, user_id, count, updated_at FROM warnings")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                (row.get(0)?, row.get(1)?),
                WarningRecord {
                    count: row.get(2)?,
                    updated_at: row.get(3)?,
                },
            ))
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Insert or replace one member's warnings.
    pub fn save_warning(&self, chat_id: i64, user_id: i64, record: WarningRecord) -> Result<()> {
        self.conn().execute(
            "INSERT INTO warnings (chat_id, user_id, count, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (chat_id, user_id) DO UPDATE SET
                 count = excluded.count, updated_at = excluded.updated_at",
            params![chat_id, user_id, record.count, record.updated_at],
        )?;
        Ok(())
    }

    /// Delete warnings last given before `before` (Unix seconds): they no
    /// longer count.
    pub fn prune_warnings(&self, before: i64) -> Result<()> {
        self.conn()
            .execute("DELETE FROM warnings WHERE updated_at < ?1", [before])?;
        Ok(())
    }

    /// Destinations of all chats, oldest first.
    pub fn links(&self) -> Result<Vec<LinkRecord>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT chat_id, user_id, link, banned FROM profile_links ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok(LinkRecord {
                chat_id: row.get(0)?,
                user_id: row.get(1)?,
                link: row.get(2)?,
                banned: row.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Add a destination the chat does not have yet. Limits are kept by the
    /// caller.
    pub fn add_link(&self, record: &LinkRecord) -> Result<()> {
        self.conn().execute(
            "INSERT INTO profile_links (chat_id, user_id, link, banned) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT DO NOTHING",
            params![record.chat_id, record.user_id, record.link, record.banned],
        )?;
        Ok(())
    }

    /// Delete `link` from `chat_id`.
    pub fn remove_link(&self, chat_id: i64, link: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM profile_links WHERE chat_id = ?1 AND link = ?2",
            params![chat_id, link],
        )?;
        Ok(())
    }

    /// Save a report under `token` and return its ID; only the newest `keep`
    /// are kept.
    pub fn add_report(&self, report: &ReportRecord, token: u64, keep: usize) -> Result<i64> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO reports (chat_id, sender_id, text, token) VALUES (?1, ?2, ?3, ?4)",
            params![report.chat_id, report.sender_id, report.text, token as i64],
        )?;
        let id = conn.last_insert_rowid();
        conn.execute(
            "DELETE FROM reports WHERE id <= ?1",
            params![id - keep as i64],
        )?;
        Ok(id)
    }

    /// The report with `id` and `token`, if it is still kept.
    pub fn report(&self, id: i64, token: u64) -> Result<Option<ReportRecord>> {
        self.conn()
            .query_row(
                "SELECT chat_id, sender_id, text FROM reports WHERE id = ?1 AND token = ?2",
                params![id, token as i64],
                |row| {
                    Ok(ReportRecord {
                        chat_id: row.get(0)?,
                        sender_id: row.get(1)?,
                        text: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }
}

fn migrate(conn: &Connection) -> Result<()> {
    apply_migrations(conn, MIGRATIONS)
}

/// Each migration and its version bump commit together, so a crash midway
/// leaves the previous version intact instead of a half-built schema that
/// fails on every start.
fn apply_migrations(conn: &Connection, migrations: &[&str]) -> Result<()> {
    let applied: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    for (version, sql) in (1..).zip(migrations).skip(applied.max(0) as usize) {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(sql)
            .with_context(|| format!("migration {version} failed"))?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_round_trip() {
        let store = Store::in_memory().unwrap();
        let first = MemberRecord {
            clean_messages: 2,
            trusted: false,
            active_at: 1_800_000_000,
        };
        let second = MemberRecord {
            clean_messages: 3,
            trusted: true,
            active_at: 1_800_000_100,
        };

        store.save_member(-100, 42, first).unwrap();
        store.save_member(-100, 42, second).unwrap();

        assert_eq!(store.members().unwrap(), vec![((-100, 42), second)]);
    }

    #[test]
    fn samples_are_kept_per_chat_and_kind() {
        let store = Store::in_memory().unwrap();

        let first = store.add_sample(-1, SampleKind::Spam, "a b c").unwrap();
        let again = store.add_sample(-1, SampleKind::Spam, "a b c").unwrap();
        let other_chat = store.add_sample(-2, SampleKind::Spam, "a b c").unwrap();
        store.add_sample(-1, SampleKind::Ham, "a b c").unwrap();
        store.remove_sample(other_chat.unwrap()).unwrap();

        assert!(first.is_some());
        assert_eq!(again, None, "a chat keeps one copy of a text");
        let spam = store.samples(SampleKind::Spam).unwrap();
        assert_eq!(
            spam,
            vec![SampleRecord {
                id: first.unwrap(),
                chat_id: -1,
                text: "a b c".to_string()
            }]
        );
        assert_eq!(store.samples(SampleKind::Ham).unwrap().len(), 1);
    }

    #[test]
    fn a_failed_migration_leaves_the_previous_version() {
        // Arrange: the second migration breaks halfway through.
        let conn = Connection::open_in_memory().unwrap();
        let migrations = [
            "CREATE TABLE a (x);",
            "CREATE TABLE b (x); CREATE TABLE a (y);",
        ];

        // Act
        let result = apply_migrations(&conn, &migrations);

        // Assert
        assert!(result.is_err());
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        let b_exists: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'b'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, 1);
        assert_eq!(b_exists, 0, "the half-applied migration was rolled back");
    }

    #[test]
    fn migration_sets_unscoped_samples_aside() {
        let conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..2] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 2).unwrap();
        conn.execute(
            "INSERT INTO samples (kind, text) VALUES ('spam', 'old global sample')",
            [],
        )
        .unwrap();

        let store = Store::with_connection(conn).unwrap();

        let conn = store.conn();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        let unscoped: i64 = conn
            .query_row("SELECT count(*) FROM samples_unscoped", [], |row| {
                row.get(0)
            })
            .unwrap();
        drop(conn);
        assert_eq!(version, MIGRATIONS.len() as i64);
        assert_eq!(unscoped, 1);
        assert!(store.samples(SampleKind::Spam).unwrap().is_empty());
        assert!(store
            .add_sample(-1, SampleKind::Spam, "old global sample")
            .unwrap()
            .is_some());
    }

    #[test]
    fn pruning_keeps_recent_members_and_warnings() {
        // Arrange
        let store = Store::in_memory().unwrap();
        let member = |trusted, active_at| MemberRecord {
            clean_messages: 1,
            trusted,
            active_at,
        };
        store.save_member(-1, 1, member(false, 100)).unwrap();
        store.save_member(-1, 2, member(false, 900)).unwrap();
        store.save_member(-1, 3, member(true, 100)).unwrap();
        let warning = |updated_at| WarningRecord {
            count: 1,
            updated_at,
        };
        store.save_warning(-1, 1, warning(100)).unwrap();
        store.save_warning(-1, 2, warning(900)).unwrap();

        // Act
        store.prune_members(500, None).unwrap();
        let kept_without_ttl = store.members().unwrap().len();
        store.prune_members(500, Some(500)).unwrap();
        store.prune_warnings(500).unwrap();

        // Assert
        assert_eq!(kept_without_ttl, 2, "trust that never lapses is kept");
        let members: Vec<i64> = store
            .members()
            .unwrap()
            .iter()
            .map(|((_, user), _)| *user)
            .collect();
        assert_eq!(members, vec![2]);
        assert_eq!(store.warnings().unwrap(), vec![((-1, 2), warning(900))]);
    }

    #[test]
    fn warnings_round_trip() {
        let store = Store::in_memory().unwrap();
        let record = WarningRecord {
            count: 2,
            updated_at: 1_700_000_000,
        };
        store.save_warning(-1, 5, record).unwrap();
        assert_eq!(store.warnings().unwrap(), vec![((-1, 5), record)]);
    }

    #[test]
    fn old_reports_are_dropped() {
        let store = Store::in_memory().unwrap();
        let report = |text: &str| ReportRecord {
            chat_id: -1,
            sender_id: 7,
            text: text.to_string(),
        };
        let first = store.add_report(&report("one"), 1, 2).unwrap();
        let second = store.add_report(&report("two"), 2, 2).unwrap();
        let third = store.add_report(&report("three"), 3, 2).unwrap();

        assert_eq!(store.report(first, 1).unwrap(), None);
        assert_eq!(store.report(second, 2).unwrap(), Some(report("two")));
        assert_eq!(store.report(third, 3).unwrap(), Some(report("three")));
    }

    #[test]
    fn a_report_needs_its_token() {
        // Arrange
        let store = Store::in_memory().unwrap();
        let report = ReportRecord {
            chat_id: -1,
            sender_id: 7,
            text: "spam".to_string(),
        };
        let id = store.add_report(&report, 0xfeed, 10).unwrap();

        // Act
        let right = store.report(id, 0xfeed).unwrap();
        let wrong = store.report(id, 0xbeef).unwrap();
        let legacy = store.report(id, 0).unwrap();

        // Assert
        assert_eq!(right, Some(report));
        assert_eq!(wrong, None);
        assert_eq!(
            legacy, None,
            "only reports from before migration 4 have token 0"
        );
    }

    #[test]
    fn reopening_keeps_data_and_skips_applied_migrations() {
        let dir = std::env::temp_dir().join(format!("antispam-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let store = Store::open(&dir).unwrap();
            store.save_member(1, 2, MemberRecord::default()).unwrap();
        }
        let store = Store::open(&dir).unwrap();
        assert_eq!(store.members().unwrap().len(), 1);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
