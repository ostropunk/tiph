//! The library: one SQLite file, whose tables a newer program changes and an older one leaves alone.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::backup;

/// A program's tables.
pub struct Tables {
    /// Their version, from 1 on. SQLite's `user_version` says which one a file has.
    pub version: i64,
    /// Takes them from one version (0: none yet) to a later one, in a transaction that is open already. The number
    /// in the file isn't its business.
    pub upgrade: fn(&Connection, from: i64, to: i64) -> rusqlite::Result<()>,
}

/// Which program a library file is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Age {
    /// It has no tables yet.
    New,
    Old,
    Current,
    /// This one doesn't know what is in it.
    FromNewer,
}

fn version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
}

impl Tables {
    pub fn age(&self, conn: &Connection) -> rusqlite::Result<Age> {
        Ok(match version(conn)? {
            ..1 => Age::New,
            v if v < self.version => Age::Old,
            v if v == self.version => Age::Current,
            _ => Age::FromNewer,
        })
    }

    /// Opens (and if needed creates) the library file.
    pub fn open(&self, path: &Path) -> rusqlite::Result<Connection> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // (SQLite would make a new one, and all marks would seem to be gone.)
        if backup::is_gone(path) {
            return Err(backup::as_damage(t!("backup.gone")));
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(WAIT_FOR_LOCK)?;
        // What this program doesn't know it would leave out, or spoil.
        if self.age(&conn)? == Age::FromNewer {
            let code = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_SCHEMA);
            return Err(rusqlite::Error::SqliteFailure(code, Some(t!("library.newer"))));
        }
        let start = Instant::now();
        // (A file that is new, or just gone back to: SQLite doesn't wait by itself for others here.)
        while let Err(e) = conn.pragma_update(None, "journal_mode", "WAL") {
            let is_busy = e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy);
            if !is_busy || start.elapsed() > WAIT_FOR_LOCK {
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // Whatever goes wrong with the change of its tables, there is the library as it was.
        self.bring_up_to_date(&conn, || self.keep_before_upgrade(path))?;
        Ok(conn)
    }

    /// The library for the window: only for reading, which never waits (see [`crate::writer::Writer`]).
    pub fn open_to_read(&self, path: &Path) -> rusqlite::Result<Connection> {
        let conn = self.open(path)?;
        conn.pragma_update(None, "query_only", "ON")?;
        Ok(conn)
    }

    /// An empty library kept in memory, for when the file can't be opened.
    pub fn open_in_memory(&self) -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        self.bring_up_to_date(&conn, || Ok(()))?;
        Ok(conn)
    }

    /// Makes the tables a new file needs, and brings an older one up to date: all of it, or nothing. First
    /// `keep` is called for an older one, while nobody else can change it. (Another program may do the same at
    /// the same time: the version counts that is there once it's this one's turn.)
    pub(crate) fn bring_up_to_date(
        &self,
        conn: &Connection,
        keep: impl FnOnce() -> rusqlite::Result<()>,
    ) -> rusqlite::Result<()> {
        if version(conn)? >= self.version {
            return Ok(());
        }
        // The other one may take its time, with a large library; it isn't a reason to fail.
        conn.busy_timeout(Duration::from_secs(60))?;
        let tx = begin(conn)?;
        let from = version(&tx)?.max(0);
        if from < self.version {
            if from > 0 {
                keep()?;
            }
            self.upgrade_to(&tx, from, self.version)?;
            tx.commit()?;
        } else {
            drop(tx);
        }
        conn.busy_timeout(WAIT_FOR_LOCK)
    }

    /// The steps from one version to another, in a transaction of the caller's. (For tests: an older library.)
    pub fn upgrade_to(&self, tx: &Connection, from: i64, to: i64) -> rusqlite::Result<()> {
        (self.upgrade)(tx, from, to)?;
        tx.pragma_update(None, "user_version", to)
    }
}

/// How long to wait for another connection that is writing.
const WAIT_FOR_LOCK: Duration = Duration::from_secs(5);

/// Starts a change of several steps. It waits its turn if another connection is writing: a
/// transaction that only asks for the lock at its first write, after reading, fails at once then.
pub fn begin(conn: &Connection) -> rusqlite::Result<Transaction<'_>> {
    Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
}

/// Now, in seconds as the library's dates are.
pub fn now() -> i64 {
    seconds(SystemTime::now())
}

fn seconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// When the file came to this computer: its creation time on disk (a copy or a download is new
/// then), else its date; never later than now.
pub fn arrived_of(meta: &std::fs::Metadata) -> i64 {
    let created = meta.created().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    created.map_or_else(|| mtime_of(meta), |d| d.as_secs() as i64).min(now())
}

/// The file's date.
pub fn mtime_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified().map_or(0, seconds)
}

/// The tables of the tests here: an album has a name, and since version 2 a note.
#[cfg(test)]
pub(crate) const TEST_TABLES: Tables = Tables {
    version: 2,
    upgrade: |tx, from, to| {
        let steps = [
            "CREATE TABLE albums (name TEXT NOT NULL UNIQUE)",
            "ALTER TABLE albums ADD COLUMN note TEXT NOT NULL DEFAULT 'none'",
        ];
        steps[from as usize..to as usize].iter().try_for_each(|step| tx.execute_batch(step))
    },
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn old_library(path: &Path) {
        let conn = Connection::open(path).unwrap();
        TEST_TABLES.upgrade_to(&conn, 0, 1).unwrap();
        conn.execute_batch("INSERT INTO albums VALUES ('Trip')").unwrap();
    }

    fn note(conn: &Connection) -> String {
        conn.query_row("SELECT note FROM albums WHERE name = 'Trip'", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn an_older_library_is_kept_and_brought_up_to_date() {
        let d = TempDir::new("library-old");
        let db = d.path().join("library.db");
        old_library(&db);
        let conn = TEST_TABLES.open(&db).unwrap();
        assert_eq!((note(&conn).as_str(), TEST_TABLES.age(&conn).unwrap()), ("none", Age::Current));
        let kept = backup::list(&db);
        assert_eq!(kept.iter().map(|b| b.why).collect::<Vec<_>>(), [backup::Why::BeforeUpgrade]);
        let kept = Connection::open(&kept[0].path).unwrap();
        assert_eq!(TEST_TABLES.age(&kept).unwrap(), Age::Old);
        drop(TEST_TABLES.open(&db).unwrap());
        assert_eq!(backup::list(&db).len(), 1, "once");
    }

    /// Nothing of an upgrade that fails is in the library, and the copy from before is there.
    #[test]
    fn an_upgrade_that_fails_changes_nothing() {
        let d = TempDir::new("library-fails");
        let db = d.path().join("library.db");
        old_library(&db);
        let broken = Tables {
            version: 2,
            upgrade: |tx, _, _| tx.execute_batch("DELETE FROM albums; INSERT INTO nowhere VALUES (1)"),
        };
        assert!(broken.open(&db).is_err());
        assert_eq!(backup::list(&db).len(), 1);
        assert_eq!(note(&TEST_TABLES.open(&db).unwrap()), "none");
    }

    /// Several start at once with an old library: one brings it up to date, and all can use it.
    #[test]
    fn several_open_an_older_library_at_once() {
        let d = TempDir::new("library-at-once");
        let db = d.path().join("library.db");
        old_library(&db);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| assert_eq!(note(&TEST_TABLES.open(&db).unwrap()), "none"));
            }
        });
        assert_eq!(backup::list(&db).len(), 1);
    }

    #[test]
    fn a_library_from_a_newer_program_is_left_alone() {
        let d = TempDir::new("library-newer");
        let db = d.path().join("library.db");
        Connection::open(&db).unwrap().execute_batch("PRAGMA user_version = 3").unwrap();
        let before = std::fs::read(&db).unwrap();
        let error = TEST_TABLES.open(&db).unwrap_err().to_string();
        assert!(error.contains("a newer Tiph") && error.contains("Update Tiph"), "{error}");
        assert!(std::fs::read(&db).unwrap() == before);
    }

    #[test]
    fn one_to_read_cant_write() {
        let d = TempDir::new("library-read");
        let conn = TEST_TABLES.open_to_read(&d.path().join("new/library.db")).unwrap();
        assert!(conn.execute_batch("INSERT INTO albums (name) VALUES ('One')").is_err());
        TEST_TABLES
            .open_in_memory()
            .unwrap()
            .execute_batch("INSERT INTO albums (name) VALUES ('One')")
            .unwrap();
    }
}
