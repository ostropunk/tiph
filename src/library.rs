//! Opens the library, one SQLite file. A newer version of the program brings the tables of an older file up
//! to date. An older version doesn't open a file from a newer one.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::backup;

/// The tables in a program's library, and how to make them. Its functions open the library and its backups.
pub struct Tables {
    /// The version of the tables that this program uses, 1 or higher. Each file says in SQLite's
    /// `user_version` which version it has.
    pub version: i64,
    /// Changes the tables from one version to a later one. Version 0 is a file without tables. The caller has
    /// begun the transaction, commits it, and writes the new version in the file.
    pub upgrade: fn(&Connection, from: i64, to: i64) -> rusqlite::Result<()>,
}

/// How the version of the tables in a library file compares with the one that this program uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaAge {
    /// The file has no tables yet.
    New,
    Old,
    Current,
    /// A newer version of the program has changed the tables. This one doesn't know all that is in them.
    FromNewer,
}

fn schema_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
}

impl Tables {
    pub fn schema_age(&self, conn: &Connection) -> rusqlite::Result<SchemaAge> {
        Ok(match schema_version(conn)? {
            ..1 => SchemaAge::New,
            file_version if file_version < self.version => SchemaAge::Old,
            file_version if file_version == self.version => SchemaAge::Current,
            _ => SchemaAge::FromNewer,
        })
    }

    /// Opens (and if needed creates) the library file.
    pub fn open(&self, path: &Path) -> rusqlite::Result<Connection> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // (If the file is gone but has backups, SQLite would make a new, empty library, and everything that
        // the user has done would seem to be lost.)
        if backup::is_gone(path) {
            return Err(backup::damage_error(t!("backup.gone")));
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(MAX_LOCK_WAIT)?;
        // A newer program may have added things to the file that this one would overlook or damage.
        if self.schema_age(&conn)? == SchemaAge::FromNewer {
            let error_code = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_SCHEMA);
            return Err(rusqlite::Error::SqliteFailure(error_code, Some(t!("library.newer"))));
        }
        let wait_start = Instant::now();
        // (Another connection may be using the file. SQLite doesn't wait for it by itself when the journal
        // mode is set, so try until it works.)
        while let Err(e) = conn.pragma_update(None, "journal_mode", "WAL") {
            let is_busy = e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy);
            if !is_busy || wait_start.elapsed() > MAX_LOCK_WAIT {
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // A backup is made before the tables are changed, in case that goes wrong.
        self.bring_up_to_date(&conn, || self.back_up_before_upgrade(path))?;
        Ok(conn)
    }

    /// Opens the library only for reading, as the window does. Reading doesn't wait for those who write. The
    /// window writes with a [`Writer`](crate::writer::Writer).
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

    /// Makes the tables in a new file, or brings those of an older file up to date. Either all of it is done,
    /// or nothing. For an older file `back_up` is called first, while no other connection can change the
    /// file. (Another program may be doing the same just now. So the version is read again once this one has
    /// the right to write.)
    pub(crate) fn bring_up_to_date(
        &self,
        conn: &Connection,
        back_up: impl FnOnce() -> rusqlite::Result<()>,
    ) -> rusqlite::Result<()> {
        if schema_version(conn)? >= self.version {
            return Ok(());
        }
        // (If another program is upgrading a large library, that takes a while. Wait for it.)
        conn.busy_timeout(Duration::from_secs(60))?;
        let transaction = begin_transaction(conn)?;
        let from_version = schema_version(&transaction)?.max(0);
        if from_version < self.version {
            if from_version > 0 {
                back_up()?;
            }
            self.upgrade_to(&transaction, from_version, self.version)?;
            transaction.commit()?;
        } else {
            drop(transaction);
        }
        conn.busy_timeout(MAX_LOCK_WAIT)
    }

    /// Brings the tables from one version to another, and writes the new version in the file. The caller has
    /// begun the transaction, and commits it. (Public so that tests can make an older library.)
    pub fn upgrade_to(
        &self,
        transaction: &Connection,
        from_version: i64,
        to_version: i64,
    ) -> rusqlite::Result<()> {
        (self.upgrade)(transaction, from_version, to_version)?;
        transaction.pragma_update(None, "user_version", to_version)
    }
}

/// The longest wait for another connection that is writing.
const MAX_LOCK_WAIT: Duration = Duration::from_secs(5);

/// Starts a change of several steps, all of which are made or none. If another connection is writing, this
/// waits for it. (An ordinary transaction asks for the right to write only at its first write. If it has read
/// something before that, and another connection is writing, it fails at once instead of waiting.)
pub fn begin_transaction(conn: &Connection) -> rusqlite::Result<Transaction<'_>> {
    Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
}

/// The time now, in seconds since 1970, as dates are written in the library.
pub fn now() -> i64 {
    unix_secs(SystemTime::now())
}

fn unix_secs(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since_epoch| since_epoch.as_secs() as i64)
}

/// When the file came to this computer, in seconds since 1970: when it was created on this disk (a copy or a
/// download is created when it arrives), or if the disk doesn't say, when it was last changed. Never later
/// than now.
///
/// On a Mac, a program that gives a file an older date of change moves the date of creation back too. So a copy
/// that kept its date seems to have come when it was last changed.
pub fn arrival_secs(meta: &std::fs::Metadata) -> i64 {
    let created = meta.created().ok().and_then(|created_time| created_time.duration_since(UNIX_EPOCH).ok());
    created.map_or_else(|| mtime_of(meta), |since_epoch| since_epoch.as_secs() as i64).min(now())
}

/// When the file was last changed, in seconds since 1970; 0 if the disk doesn't say.
pub fn mtime_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified().map_or(0, unix_secs)
}

/// The tables that this library's tests use: an album has a name, and since version 2 also a note.
#[cfg(test)]
pub(crate) const TEST_TABLES: Tables = Tables {
    version: 2,
    upgrade: |transaction, from_version, to_version| {
        let steps = [
            "CREATE TABLE albums (name TEXT NOT NULL UNIQUE)",
            "ALTER TABLE albums ADD COLUMN note TEXT NOT NULL DEFAULT 'none'",
        ];
        steps[from_version as usize..to_version as usize]
            .iter()
            .try_for_each(|upgrade_sql| transaction.execute_batch(upgrade_sql))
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

    fn note_of_trip(conn: &Connection) -> String {
        conn.query_row("SELECT note FROM albums WHERE name = 'Trip'", [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn an_older_library_is_kept_and_brought_up_to_date() {
        let temp_dir = TempDir::new("library-old");
        let db = temp_dir.path().join("library.db");
        old_library(&db);
        let conn = TEST_TABLES.open(&db).unwrap();
        assert_eq!(
            (note_of_trip(&conn).as_str(), TEST_TABLES.schema_age(&conn).unwrap()),
            ("none", SchemaAge::Current)
        );
        let backups = backup::list(&db);
        assert_eq!(
            backups.iter().map(|made_backup| made_backup.why).collect::<Vec<_>>(),
            [backup::Why::BeforeUpgrade]
        );
        let backup_conn = Connection::open(&backups[0].path).unwrap();
        assert_eq!(TEST_TABLES.schema_age(&backup_conn).unwrap(), SchemaAge::Old);
        drop(TEST_TABLES.open(&db).unwrap());
        assert_eq!(backup::list(&db).len(), 1, "once");
    }

    /// Nothing of an upgrade that fails is in the library, and the copy from before is there.
    #[test]
    fn an_upgrade_that_fails_changes_nothing() {
        let temp_dir = TempDir::new("library-fails");
        let db = temp_dir.path().join("library.db");
        old_library(&db);
        let broken = Tables {
            version: 2,
            upgrade: |transaction, _, _| {
                transaction.execute_batch("DELETE FROM albums; INSERT INTO nowhere VALUES (1)")
            },
        };
        assert!(broken.open(&db).is_err());
        assert_eq!(backup::list(&db).len(), 1);
        assert_eq!(note_of_trip(&TEST_TABLES.open(&db).unwrap()), "none");
    }

    /// Several start at once with an old library: one brings it up to date, and all can use it.
    #[test]
    fn several_open_an_older_library_at_once() {
        let temp_dir = TempDir::new("library-at-once");
        let db = temp_dir.path().join("library.db");
        old_library(&db);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| assert_eq!(note_of_trip(&TEST_TABLES.open(&db).unwrap()), "none"));
            }
        });
        assert_eq!(backup::list(&db).len(), 1);
    }

    #[test]
    fn a_library_from_a_newer_program_is_left_alone() {
        let temp_dir = TempDir::new("library-newer");
        let db = temp_dir.path().join("library.db");
        Connection::open(&db).unwrap().execute_batch("PRAGMA user_version = 3").unwrap();
        let before = std::fs::read(&db).unwrap();
        let error = TEST_TABLES.open(&db).unwrap_err().to_string();
        assert!(error.contains("a newer Tiph") && error.contains("Update Tiph"), "{error}");
        assert!(std::fs::read(&db).unwrap() == before);
    }

    #[test]
    fn one_to_read_cant_write() {
        let temp_dir = TempDir::new("library-read");
        let conn = TEST_TABLES.open_to_read(&temp_dir.path().join("new/library.db")).unwrap();
        assert!(conn.execute_batch("INSERT INTO albums (name) VALUES ('One')").is_err());
        TEST_TABLES
            .open_in_memory()
            .unwrap()
            .execute_batch("INSERT INTO albums (name) VALUES ('One')")
            .unwrap();
    }
}
