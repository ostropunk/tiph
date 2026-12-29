//! Makes backups of the library file, and goes back to one of them. They are in the folder `backups` beside
//! the library, and only the user can read them. SQLite itself makes the copy, for a plain copy of a file in
//! use may be half old and half new. Each backup is checked before it gets its name, so those that are there
//! are whole. When the user goes back to a backup, the library that was in use is kept as a backup too.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::backup::StepResult;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::library::{SchemaAge, Tables};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Db(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] io::Error),
    /// What SQLite's own check found.
    #[error("{}", t!("backup.damaged", error = .0))]
    Damaged(String),
    #[error("{}", t!("backup.newer", name = .0))]
    Newer(String),
    #[error("{}", t!("backup.no_such", name = .0))]
    NoSuch(String),
    #[error("{}", t!("backup.none_good"))]
    NoneGood,
}

impl Error {
    /// Whether the file itself is at fault: not a full disk, or another program that has it locked.
    pub fn is_damage(&self) -> bool {
        match self {
            Error::Db(e) => is_damage(e),
            Error::Damaged(_) => true,
            _ => false,
        }
    }
}

/// Whether this error says that the library file is damaged, or gone: see `is_gone`.
pub fn is_damage(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
}

/// An error, with this text, that says that the library is damaged.
pub(crate) fn damage_error(text: String) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT), Some(text))
}

/// Whether the library file is missing or empty though there has been one: there are backups of it. So this
/// isn't the first time that the program starts.
pub(crate) fn is_gone(library: &Path) -> bool {
    is_empty(library) && !list(library).is_empty()
}

fn is_empty(library: &Path) -> bool {
    match std::fs::metadata(library) {
        Ok(meta) => meta.len() == 0,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Why a backup was made. A few of each kind are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// It is the day's backup: something had changed since the last one.
    Daily,
    /// A newer version of the program was about to change the tables.
    BeforeUpgrade,
    /// The user was about to go back to another backup.
    BeforeRestore,
}

impl Why {
    const ALL: [Why; 3] = [Why::Daily, Why::BeforeUpgrade, Why::BeforeRestore];

    /// The end of the file's name.
    fn ending(self) -> &'static str {
        match self {
            Why::Daily => ".db",
            Why::BeforeUpgrade => "-before-upgrade.db",
            Why::BeforeRestore => "-before-restore.db",
        }
    }
}

/// How many of the latest daily backups are kept. Of those before them, the last one of each month is kept,
/// for `KEPT_MONTHS` months.
const KEPT_RECENT: usize = 7;
const KEPT_MONTHS: usize = 6;
/// How many are kept of each other kind of backup, and of the copies of damaged libraries.
const KEPT_OTHERS: usize = 3;
/// When the user goes back to a backup, the library that was in use is kept for at least this long, however
/// many such backups there are.
const MIN_KEPT_AFTER_RESTORE: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backup {
    pub path: PathBuf,
    pub why: Why,
    /// When it was made, in UTC: "2026-12-25-141530". Sorted as text, these are in order of time.
    timestamp: String,
}

fn backup_folder(library: &Path) -> PathBuf {
    library.with_file_name("backups")
}

const NAME_START: &str = "library-";
/// What a timestamp looks like: each 0 stands for any digit.
const TIMESTAMP_PATTERN: &str = "0000-00-00-000000";

impl Backup {
    fn from_path(path: PathBuf) -> Option<Backup> {
        let after_start = path.file_name()?.to_str()?.strip_prefix(NAME_START)?;
        let (timestamp, ending) = after_start.split_at_checked(TIMESTAMP_PATTERN.len())?;
        let has_timestamp =
            timestamp.chars().zip(TIMESTAMP_PATTERN.chars()).all(|(character, pattern_character)| {
                if pattern_character == '0' {
                    character.is_ascii_digit()
                } else {
                    character == pattern_character
                }
            });
        let why = Why::ALL.into_iter().find(|why| why.ending() == ending)?;
        has_timestamp.then(|| Backup { why, timestamp: timestamp.to_string(), path: path.clone() })
    }

    fn month(&self) -> &str {
        &self.timestamp[..7]
    }

    fn day(&self) -> &str {
        &self.timestamp[..10]
    }

    /// Whether this is the library as it was when the user went back to another backup, less than
    /// `MIN_KEPT_AFTER_RESTORE` ago. The file's date says when that last happened: see `make_backup`.
    fn is_from_before_a_recent_restore(&self) -> bool {
        let Ok(date) = std::fs::metadata(&self.path).and_then(|meta| meta.modified()) else { return false };
        let made_secs =
            time_of(&self.timestamp).and_then(|time| u64::try_from(time.to_unix()).ok()).unwrap_or(0);
        let minute_after = SystemTime::UNIX_EPOCH + Duration::from_secs(made_secs + 60);
        (self.why == Why::BeforeRestore || date > minute_after)
            && date.elapsed().map_or(true, |age| age < MIN_KEPT_AFTER_RESTORE)
    }

    /// The name that the user gives to go back to it: "2026-12-25-141530".
    pub fn name(&self) -> String {
        format!("{}{}", self.timestamp, self.why.ending().trim_end_matches(".db"))
    }

    /// When it was made, by the user's clock: "2026-12-25 15:15".
    pub fn time(&self) -> String {
        let local_time = || time_of(&self.timestamp)?.to_local().ok()?.format("%Y-%m-%d %H:%M").ok();
        local_time().map_or_else(|| self.timestamp.clone(), |time| time.to_string())
    }

    /// The line about this backup in the list that the command `backups` prints.
    fn list_line(&self) -> String {
        let why = match self.why {
            Why::Daily => t!("backup.daily"),
            Why::BeforeUpgrade => t!("backup.for_upgrade"),
            Why::BeforeRestore => t!("backup.for_restore"),
        };
        let size = std::fs::metadata(&self.path).map_or(0, |meta| meta.len());
        format!("{}  {}  {}  {why}", self.name(), self.time(), crate::lang::file_size(size))
    }
}

/// The backups of `library`, the latest first.
pub fn list(library: &Path) -> Vec<Backup> {
    let entries = std::fs::read_dir(backup_folder(library)).into_iter().flatten().flatten();
    let mut backups: Vec<Backup> = entries.filter_map(|entry| Backup::from_path(entry.path())).collect();
    backups.sort_by(|a, b| (&b.timestamp, &b.path).cmp(&(&a.timestamp, &a.path)));
    backups
}

/// The list that the command `backups` prints, or a text that says that there are none.
pub fn list_text(library: &Path) -> String {
    let backups = list(library);
    if backups.is_empty() {
        return t!("backup.none");
    }
    backups.iter().map(Backup::list_line).collect::<Vec<_>>().join("\n")
}

/// The backups that needn't be kept any longer at the time `now`. `backups` has the latest first. Backups
/// with a later time than `now` (the clock was ahead then, or is behind now) are kept, and aren't counted.
fn backups_to_remove(mut backups: Vec<Backup>, now: &str) -> Vec<Backup> {
    backups.retain(|backup| backup.timestamp.as_str() <= now);
    let (daily, not_daily): (Vec<_>, Vec<_>) =
        backups.into_iter().partition(|backup| backup.why == Why::Daily);
    let mut months_kept: Vec<String> = vec![];
    let mut to_remove = vec![];
    for backup in daily.into_iter().skip(KEPT_RECENT) {
        let month = backup.month().to_string();
        if months_kept.contains(&month) || months_kept.len() == KEPT_MONTHS {
            to_remove.push(backup);
        } else {
            months_kept.push(month);
        }
    }
    for why in Why::ALL {
        let same_kind: Vec<&Backup> = not_daily.iter().filter(|backup| backup.why == why).collect();
        let series_start = index_of_series_start(&same_kind);
        let old = same_kind.into_iter().enumerate().skip(KEPT_OTHERS).filter(|(i, _)| *i != series_start);
        to_remove.extend(old.map(|(_, backup)| backup.clone()));
    }
    to_remove
}

/// The place in the list of the oldest backup in the latest series. A series is backups that were each made
/// less than a day after the one before. `backups` has the latest first. The oldest is worth keeping: it is
/// the library from before the user tried several backups, or before an upgrade failed several times.
fn index_of_series_start(backups: &[&Backup]) -> usize {
    let is_within_a_day = |(later, earlier): (&&Backup, &&Backup)| {
        let unix_time = |backup: &Backup| time_of(&backup.timestamp).map(|time| time.to_unix());
        unix_time(later)
            .zip(unix_time(earlier))
            .is_some_and(|(later_secs, earlier_secs)| later_secs - earlier_secs < 24 * 3600)
    };
    backups.iter().zip(backups.iter().skip(1)).take_while(|pair| is_within_a_day(*pair)).count()
}

/// How the name of a backup ends until it is finished.
const PART_ENDING: &str = ".part";

/// The time now, as it is written in a backup's name.
fn timestamp_now() -> String {
    glib::DateTime::now_utc()
        .ok()
        .and_then(|time| timestamp_of(&time))
        .unwrap_or(TIMESTAMP_PATTERN.to_string())
}

fn timestamp_of(time: &glib::DateTime) -> Option<String> {
    Some(time.format("%Y-%m-%d-%H%M%S").ok()?.into())
}

/// The time that a timestamp stands for. None if it isn't a time.
fn time_of(timestamp: &str) -> Option<glib::DateTime> {
    let number_at = |range: std::ops::Range<usize>| timestamp.get(range)?.parse().ok();
    let (year, month, day) = (number_at(0..4)?, number_at(5..7)?, number_at(8..10)?);
    let (hour, minute, second) = (number_at(11..13)?, number_at(13..15)?, number_at(15..17)?);
    glib::DateTime::from_utc(year, month, day, hour, minute, f64::from(second)).ok()
}

fn next_second(timestamp: &str) -> Option<String> {
    timestamp_of(&time_of(timestamp)?.add_seconds(1.0).ok()?)
}

/// Gives the path for a new, unfinished backup. Makes the folder for backups if it is missing, and removes
/// old unfinished ones from it.
fn new_part(library: &Path, timestamp: &str) -> Result<PathBuf, Error> {
    let dir = backup_folder(library);
    DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    remove_old_parts(&dir);
    // The number is there because two may be written at the same time: when the user goes back to a backup, a
    // copy of it is being written while the library in use is backed up.
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let (process_id, number) = (std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
    Ok(dir.join(format!("{NAME_START}{timestamp}-{process_id}-{number}{PART_ENDING}")))
}

fn has_same_contents(backup: &Backup, part: &Path) -> io::Result<bool> {
    let size = |path: &Path| std::fs::metadata(path).map(|meta| meta.len());
    Ok(size(&backup.path)? == size(part)? && std::fs::read(&backup.path)? == std::fs::read(part)?)
}

/// Removes an unfinished backup, and the files that SQLite may have left beside it when it had to stop, as on
/// a full disk.
fn remove_part(part: &Path) {
    for ending in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(path_with_suffix(part, ending));
    }
}

fn has_changed_since(library: &Path, backup: &Backup) -> bool {
    let modified_of = |path: &Path| std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
    let Some(backup_date) = modified_of(&backup.path).filter(|then| *then <= SystemTime::now()) else {
        return true;
    };
    // (SQLite writes changes to the "-wal" file first, and moves them into the library file later.)
    [library.to_path_buf(), path_with_suffix(library, "-wal")]
        .iter()
        .any(|path| modified_of(path).is_some_and(|date| date >= backup_date))
}

/// The path with `suffix` after the file's name. SQLite names its extra files so: the library's name and
/// "-wal", "-shm" or "-journal".
fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Removes unfinished backups that a program left when it was stopped in the middle. Newer ones are left
/// alone, for another program may be writing them just now.
fn remove_old_parts(dir: &Path) {
    const MIN_LEFT_OVER_AGE: Duration = Duration::from_secs(3600);
    // (`PART_ENDING`, and the files that SQLite had beside the backup.)
    const PART_ENDINGS: [&str; 4] = [".part", ".part-journal", ".part-wal", ".part-shm"];
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let is_part = name.to_str().is_some_and(|text| {
            text.starts_with(NAME_START) && PART_ENDINGS.iter().any(|ending| text.ends_with(ending))
        });
        let age = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok());
        if is_part && age.is_some_and(|age| age > MIN_LEFT_OVER_AGE) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Copies the library that `conn` has open to the new file `to`. If there is no error, the copy is checked
/// and on the disk. If there is one, nothing is left of the copy.
fn copy_to_new_file(conn: &Connection, to: &Path) -> Result<(), Error> {
    // The file is made here and not by SQLite, so that other users can't read it at any moment.
    create_private_file(to)?;
    let result = open_existing(to).map_err(Error::from).and_then(|mut copy| {
        replace_contents(conn, &mut copy)?;
        finish_copy(copy, to)
    });
    if result.is_err() {
        remove_part(to);
    }
    result
}

/// Copies the library `from`, which may be in use, to the new file `to`. If it is damaged, its files are
/// copied as they are, with SQLite's "-wal" file, which has the newest changes.
pub fn copy_library(from: &Path, to: &Path) -> Result<(), Error> {
    let copy = || copy_to_new_file(&Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_ONLY)?, to);
    match copy() {
        Err(e) if e.is_damage() => {
            // (The newest changes first: if the computer stops in between, there is no copy that looks whole but
            // lacks them.)
            let (newest_changes, changes_copy) =
                (path_with_suffix(from, "-wal"), path_with_suffix(to, "-wal"));
            let has_changes = newest_changes.exists();
            if has_changes {
                crate::fsx::copy_new(&newest_changes, &changes_copy)?;
            }
            let result = crate::fsx::copy_new(from, to);
            if has_changes && result.is_err() {
                let _ = std::fs::remove_file(changes_copy);
            }
            Ok(result?)
        }
        result => result,
    }
}

fn create_private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// Opens a library that exists. If there is none, this gives an error and makes no file.
fn open_existing(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    Ok(conn)
}

/// Replaces everything in `to` with what is in `from`. Others who have `to` open see the change all at once.
fn replace_contents(from: &Connection, to: &mut Connection) -> Result<(), Error> {
    const MAX_LOCK_WAIT: Duration = Duration::from_secs(10);
    let start = Instant::now();
    let copying = rusqlite::backup::Backup::new(from, to)?;
    loop {
        match copying.step(-1)? {
            StepResult::Done => return Ok(()),
            StepResult::More => {}
            // Somebody else is using one of the two. Wait, but not for ever.
            _ if start.elapsed() > MAX_LOCK_WAIT => {
                let busy = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY);
                return Err(rusqlite::Error::SqliteFailure(busy, None).into());
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Finishes a copy: makes it a single file, without SQLite's files beside it, checks it, and makes sure that
/// it is on the disk.
fn finish_copy(copy: Connection, path: &Path) -> Result<(), Error> {
    copy.pragma_update(None, "journal_mode", "DELETE")?;
    check(&copy)?;
    drop(copy);
    Ok(crate::fsx::sync(&File::open(path)?)?)
}

/// Lets SQLite check the whole file. Gives [`Error::Damaged`] if it finds a fault.
pub fn check(conn: &Connection) -> Result<(), Error> {
    let check_result: String = conn.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
    if check_result == "ok" { Ok(()) } else { Err(Error::Damaged(check_result)) }
}

/// What the user can write instead of a name, for the newest backup that is whole.
pub const LATEST_GOOD: &str = "latest";

/// What happened when the library was replaced by a backup or by an empty library.
#[derive(Debug)]
pub struct Replaced {
    /// The backup that is the library now. None if it is an empty library.
    pub by: Option<Backup>,
    /// Where the library from before is kept. None if there was none.
    pub previous_library: Option<PathBuf>,
    /// Whether the library is a new file now. Then those who have the old one open must open it again to see
    /// the change.
    pub is_new_file: bool,
}

impl Replaced {
    /// What to tell the user.
    pub fn text(&self) -> String {
        let result = match &self.by {
            Some(backup) => t!("backup.restored", time = backup.time()),
            None => t!("backup.emptied"),
        };
        match &self.previous_library {
            Some(previous_library) => {
                t!("backup.restored_and_kept", done = result, path = previous_library.display())
            }
            None => result,
        }
    }
}

const DAMAGED_START: &str = "damaged-";

/// Copies the damaged library, and its "-wal" file if there is one, to the folder for backups. Removes the
/// oldest such copies if there are more than `KEPT_OTHERS`.
fn copy_damaged(library: &Path) -> Result<PathBuf, Error> {
    let dir = backup_folder(library);
    let mut timestamp = timestamp_now();
    let mut to = dir.join(format!("{DAMAGED_START}{timestamp}.db"));
    while to.exists() {
        timestamp = next_second(&timestamp).ok_or(io::ErrorKind::AlreadyExists).map_err(io::Error::from)?;
        to = dir.join(format!("{DAMAGED_START}{timestamp}.db"));
    }
    for ending in ["-wal", ""] {
        let (from, to) = (path_with_suffix(library, ending), path_with_suffix(&to, ending));
        match File::open(&from) {
            Ok(mut from) => {
                let mut copy = create_private_file(&to)?;
                io::copy(&mut from, &mut copy)?;
                crate::fsx::sync(&copy)?;
            }
            Err(e) if ending == "-wal" && e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let names =
        std::fs::read_dir(&dir)?.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned());
    let mut damaged_names: Vec<String> =
        names.filter(|name| name.starts_with(DAMAGED_START) && name.ends_with(".db")).collect();
    damaged_names.sort();
    for old_name in damaged_names.iter().rev().skip(KEPT_OTHERS) {
        let _ = std::fs::remove_file(dir.join(old_name));
        let _ = std::fs::remove_file(path_with_suffix(&dir.join(old_name), "-wal"));
    }
    Ok(to)
}

impl Tables {
    /// Makes a backup of the library file at `library`, which `conn` has open. Others can go on using the
    /// library.
    ///
    /// If an earlier backup of the same kind has the same contents, no new one is made: that one is given
    /// back. For [`Why::BeforeRestore`] it may be of any kind. Its file gets today's date, so that it is kept
    /// as long as a new one would be.
    pub fn make_backup(&self, conn: &Connection, library: &Path, why: Why) -> Result<Backup, Error> {
        let (timestamp, start) = (timestamp_now(), SystemTime::now());
        let part = new_part(library, &timestamp)?;
        let result = copy_to_new_file(conn, &part).and_then(|()| {
            let mut other_backups =
                list(library).into_iter().filter(|backup| backup.why == why || why == Why::BeforeRestore);
            // (An earlier backup that can't be read is skipped. It must not stop a new one from being made.)
            match other_backups.find(|backup| has_same_contents(backup, &part).unwrap_or(false)) {
                Some(same_backup) => {
                    File::open(&same_backup.path)?.set_modified(start)?;
                    Ok(same_backup)
                }
                None => self.finish_backup(library, &part, &timestamp, why),
            }
        });
        remove_part(&part);
        result
    }

    /// Makes a backup of the library before its tables are changed. This opens a connection of its own,
    /// because the caller's is in the middle of a write transaction, and SQLite can't copy from such a
    /// connection.
    pub(crate) fn back_up_before_upgrade(&self, library: &Path) -> rusqlite::Result<()> {
        let present_conn = open_existing(library)
            .map_err(Error::from)
            .and_then(|conn| self.make_backup(&conn, library, Why::BeforeUpgrade));
        present_conn.map(drop).map_err(|e| {
            if e.is_damage() {
                return damage_error(e.to_string());
            }
            let cant_open = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN);
            rusqlite::Error::SqliteFailure(cant_open, Some(t!("backup.before_upgrade", error = e)))
        })
    }

    /// Makes the day's backup, if there is none yet and the library has changed since the last one.
    pub fn make_daily_backup(&self, conn: &Connection, library: &Path) -> Result<Option<Backup>, Error> {
        self.make_daily_on(conn, library, timestamp_now())
    }

    fn make_daily_on(
        &self,
        conn: &Connection,
        library: &Path,
        timestamp: String,
    ) -> Result<Option<Backup>, Error> {
        // (Backups from when the clock was ahead don't count. Else no backup would be made until that day.)
        let last = list(library)
            .into_iter()
            .find(|backup| backup.why == Why::Daily && backup.timestamp <= timestamp);
        if last
            .as_ref()
            .is_some_and(|backup| backup.day() == &timestamp[..10] || !has_changed_since(library, backup))
        {
            return Ok(None);
        }
        let start = SystemTime::now();
        let part = new_part(library, &timestamp)?;
        let result = copy_to_new_file(conn, &part).and_then(|()| {
            if let Some(last) = &last {
                // The library was written to, but its contents are the same: the last backup will do.
                if has_same_contents(last, &part)? {
                    File::open(&last.path)?.set_modified(start)?;
                    return Ok(None);
                }
            }
            // (The file gets the time from before the copy was made. Changes after that count as new next
            // time.)
            File::open(&part)?.set_modified(start)?;
            self.finish_backup(library, &part, &timestamp, Why::Daily).map(Some)
        });
        remove_part(&part);
        result
    }

    /// Gives the finished copy `part` its name as a backup, and then removes the backups that needn't be kept
    /// any longer.
    fn finish_backup(&self, library: &Path, part: &Path, timestamp: &str, why: Why) -> Result<Backup, Error> {
        let mut timestamp = timestamp.to_string();
        // If several are made in the same second, each gets the time of the one before and a second more. So
        // their names stay in the order they were made.
        let minute_after = time_of(&timestamp)
            .and_then(|time| timestamp_of(&time.add_seconds(60.0).ok()?))
            .unwrap_or(timestamp.clone());
        let recent = list(library)
            .into_iter()
            .find(|backup| backup.why == why && (&timestamp..=&minute_after).contains(&&backup.timestamp));
        if let Some(next_timestamp) = recent.and_then(|backup| next_second(&backup.timestamp)) {
            timestamp = next_timestamp;
        }
        let to = loop {
            let to = backup_folder(library).join(format!("{NAME_START}{timestamp}{}", why.ending()));
            match crate::fsx::rename_new(part, &to) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    timestamp = next_second(&timestamp).ok_or(e)?
                }
                result => break result.map(|()| to)?,
            }
        };
        crate::fsx::sync(&File::open(backup_folder(library))?)?;
        let mut old = backups_to_remove(list(library), &timestamp);
        old.retain(|backup| backup.path != to && !backup.is_from_before_a_recent_restore());
        if !old.is_empty() {
            // (The newest backup that is still whole is never removed. Later ones may have been damaged since
            // they were made.)
            let newest_good = self.latest_good_backup(library);
            old.retain(|backup| Some(backup) != newest_good.as_ref());
        }
        for backup in old {
            let _ = std::fs::remove_file(&backup.path);
        }
        Ok(Backup { path: to, why, timestamp })
    }

    /// Opens a backup for reading. Gives an error if it is damaged, isn't a library, or was made by a newer
    /// program.
    fn open_backup(&self, backup: &Backup) -> Result<Connection, Error> {
        let conn = Connection::open_with_flags(&backup.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        check(&conn)?;
        match self.schema_age(&conn)? {
            SchemaAge::New => Err(Error::Damaged(t!("backup.not_a_library"))),
            SchemaAge::FromNewer => Err(Error::Newer(backup.name())),
            SchemaAge::Old | SchemaAge::Current => Ok(conn),
        }
    }

    /// The newest backup that is whole. Those made just before the user went back to another backup don't
    /// count: the user wanted to get away from that library. One from when the clock was ahead counts only if
    /// there is no other.
    pub fn latest_good_backup(&self, library: &Path) -> Option<Backup> {
        let now = timestamp_now();
        let mut backups = list(library);
        backups.retain(|backup| backup.why != Why::BeforeRestore);
        backups.sort_by_key(|backup| backup.timestamp > now);
        backups.into_iter().find(|backup| self.open_backup(backup).is_ok())
    }

    /// Goes back to a backup: `name` is its name, or [`LATEST_GOOD`]. The library in use is backed up first.
    /// If that fails, or the backup isn't good, nothing is changed.
    pub fn restore_backup(&self, library: &Path, name: &str) -> Result<Replaced, Error> {
        let backup = if name == LATEST_GOOD {
            self.latest_good_backup(library).ok_or(Error::NoneGood)?
        } else {
            let named = list(library).into_iter().find(|backup| backup.name() == name);
            named.ok_or_else(|| Error::NoSuch(name.to_string()))?
        };
        let backup_conn = self.open_backup(&backup)?;
        self.replace_library(library, Some(backup), |new| replace_contents(&backup_conn, new))
    }

    /// Replaces a library that is damaged or gone with an empty one, when the user has asked for that.
    pub fn start_empty(&self, library: &Path) -> Result<Replaced, Error> {
        self.replace_library(library, None, |_| Ok(()))
    }

    /// Replaces the library with a new one. `fill` writes the contents, and then the tables are brought up to
    /// date.
    fn replace_library(
        &self,
        library: &Path,
        by: Option<Backup>,
        fill: impl FnOnce(&mut Connection) -> Result<(), Error>,
    ) -> Result<Replaced, Error> {
        let part = new_part(library, &timestamp_now())?;
        let result = (|| {
            create_private_file(&part)?;
            let mut new_conn = open_existing(&part)?;
            fill(&mut new_conn)?;
            self.bring_up_to_date(&new_conn, || Ok(()))?;
            finish_copy(new_conn, &part)?;
            let (previous_library, present_conn) = self.keep_present_library(library)?;
            // If SQLite can open the library, its contents are replaced and the file stays. So those who have
            // it open see the new contents.
            if let Some(mut present_conn) = present_conn {
                match replace_contents(&open_existing(&part)?, &mut present_conn) {
                    Ok(()) => {
                        check(&present_conn)?;
                        return Ok(Replaced { by, previous_library, is_new_file: false });
                    }
                    Err(e) if e.is_damage() => {}
                    Err(e) => return Err(e),
                }
            }
            // The library is missing, or too damaged for SQLite to write to: a new file takes its place.
            // SQLite's files beside the old one are removed first, or SQLite would take them for the new
            // one's. (If the program is stopped just here, it finds the library gone or damaged at the next
            // start.)
            for ending in ["-wal", "-shm"] {
                match std::fs::remove_file(path_with_suffix(library, ending)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
            std::fs::rename(&part, library)?;
            if let Some(dir) = library.parent() {
                crate::fsx::sync(&File::open(dir)?)?;
            }
            Ok(Replaced { by, previous_library, is_new_file: true })
        })();
        remove_part(&part);
        result
    }

    /// Backs up the library that is in use, before it is replaced. Gives the path of that backup, and a
    /// connection to the library if SQLite can open it. Both are None if there is no library.
    fn keep_present_library(&self, library: &Path) -> Result<(Option<PathBuf>, Option<Connection>), Error> {
        if is_empty(library) {
            return Ok((None, None));
        }
        let opened = open_existing(library).map_err(Error::from);
        let backup_and_conn =
            opened.and_then(|conn| Ok((self.make_backup(&conn, library, Why::BeforeRestore)?, conn)));
        match backup_and_conn {
            Ok((backup, conn)) => Ok((Some(backup.path), Some(conn))),
            // SQLite can't copy a damaged library. So the files are copied as they are: somebody may be able
            // to rescue something from them.
            Err(e) if e.is_damage() => Ok((Some(copy_damaged(library)?), open_existing(library).ok())),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::TEST_TABLES;
    use crate::testing::TempDir;
    use std::os::unix::fs::PermissionsExt;

    fn backup_made_at(timestamp: &str, why: Why) -> Backup {
        Backup {
            path: format!("{NAME_START}{timestamp}{}", why.ending()).into(),
            why,
            timestamp: timestamp.into(),
        }
    }

    /// The latest few daily backups are kept, then one for each month. Those made before an upgrade are
    /// counted apart.
    #[test]
    fn a_few_recent_and_a_few_older_ones_are_kept() {
        let daily_backup =
            |month: u32, day: u32| backup_made_at(&format!("2026-{month:02}-{day:02}-120000"), Why::Daily);
        let mut backups: Vec<Backup> =
            (1..=12).rev().flat_map(|month| [daily_backup(month, 20), daily_backup(month, 10)]).collect();
        backups.insert(3, backup_made_at("2026-11-15-120000", Why::BeforeUpgrade));
        let to_remove = backups_to_remove(backups.clone(), "2027");
        backups.retain(|backup| !to_remove.contains(backup));
        let kept_days: Vec<&str> = backups.iter().map(|backup| &backup.timestamp[5..10]).collect();
        // Seven, and the last of each of the six months that the others are from.
        let recent = ["12-20", "12-10", "11-20", "11-15", "11-10", "10-20", "10-10", "09-20"];
        assert_eq!(kept_days[..8], recent);
        assert_eq!(kept_days[8..], ["09-10", "08-20", "07-20", "06-20", "05-20", "04-20"]);
        let upgrades: Vec<Backup> = (1..6)
            .rev()
            .map(|day| backup_made_at(&format!("2026-01-0{day}-120000"), Why::BeforeUpgrade))
            .collect();
        assert_eq!(backups_to_remove(upgrades.clone(), "2027"), upgrades[KEPT_OTHERS..]);
        // Going back often doesn't cost one made before an upgrade.
        let mut both = vec![backup_made_at("2026-01-09-120000", Why::BeforeRestore); KEPT_OTHERS];
        both.push(upgrades[0].clone());
        assert_eq!(backups_to_remove(both, "2027"), []);
    }

    struct TestLibrary {
        temp_dir: TempDir,
        db: PathBuf,
        conn: Connection,
    }

    /// A library with the album "One", and a backup of it; then "Two" is made too.
    fn library_with_backup(name: &str) -> (TestLibrary, Backup) {
        let temp_dir = TempDir::new(name);
        let db = temp_dir.path().join("app/library.db");
        let conn = TEST_TABLES.open(&db).unwrap();
        let library = TestLibrary { temp_dir, db, conn };
        library.make_album("One");
        let backup = TEST_TABLES
            .make_daily_on(&library.conn, &library.db, "2026-01-01-120000".into())
            .unwrap()
            .unwrap();
        library.make_album("Two");
        (library, backup)
    }

    fn make_album(conn: &Connection, name: &str) {
        conn.execute("INSERT OR IGNORE INTO albums (name) VALUES (?1)", [name]).unwrap();
    }

    fn albums(conn: &Connection) -> Vec<String> {
        let mut statement = conn.prepare("SELECT name FROM albums ORDER BY name").unwrap();
        statement.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
    }

    impl TestLibrary {
        fn make_album(&self, name: &str) {
            make_album(&self.conn, name);
        }

        fn albums_in_file(&self) -> Vec<String> {
            albums(&TEST_TABLES.open(&self.db).unwrap())
        }

        /// Everything in the folder of the library and its backups, byte for byte.
        fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
            let dirs = [self.db.parent().unwrap().to_path_buf(), backup_folder(&self.db)];
            let entries = dirs.iter().flat_map(|dir| std::fs::read_dir(dir).unwrap().flatten());
            let mut files: Vec<_> = entries.map(|entry| entry.path()).filter(|path| path.is_file()).collect();
            files.sort();
            files.into_iter().map(|path| (path.clone(), std::fs::read(path).unwrap())).collect()
        }
    }

    /// Damages the file: writes nonsense over 40,000 bytes from `start` on, which covers the tables.
    fn spoil(file: &Path, start: usize) {
        let mut bytes = std::fs::read(file).unwrap();
        let end = bytes.len().min(start + 40_000);
        bytes[start..end].fill(0xa5);
        std::fs::write(file, bytes).unwrap();
    }

    /// A daily backup is made only once a day, and only if the contents of the library have changed.
    #[test]
    fn one_a_day_when_something_has_changed() {
        let (library, first) = library_with_backup("backup-daily");
        let make_daily = |timestamp: &str| {
            TEST_TABLES
                .make_daily_on(&library.conn, &library.db, timestamp.to_string())
                .unwrap()
                .map(|backup| backup.name())
        };
        assert_eq!(make_daily("2026-01-01-190000"), None, "the same day");
        assert_eq!(make_daily("2026-01-02-080000").as_deref(), Some("2026-01-02-080000"));
        // Nothing was written since.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(make_daily("2026-01-03-080000"), None);
        // Something was, but the library holds what it held: also after SQLite moved it.
        library.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        File::open(&library.db).unwrap().set_modified(SystemTime::now()).unwrap();
        assert!(has_changed_since(&library.db, &list(&library.db)[0]));
        assert_eq!(make_daily("2026-01-03-080000"), None);
        assert!(!has_changed_since(&library.db, &list(&library.db)[0]), "not looked at again each hour");
        std::thread::sleep(Duration::from_millis(20));
        library.make_album("Three");
        assert_eq!(make_daily("2026-01-03-090000").as_deref(), Some("2026-01-03-090000"));
        let names: Vec<String> = list(&library.db).iter().map(Backup::name).collect();
        assert_eq!(names, ["2026-01-03-090000", "2026-01-02-080000", &first.name()]);
        assert_eq!(albums(&TEST_TABLES.open_backup(&list(&library.db)[0]).unwrap()), ["One", "Three", "Two"]);
    }

    /// Backups that were made while the clock was ahead don't stop new ones from being made, and don't count
    /// as the latest.
    #[test]
    fn a_clock_that_was_ahead_stops_nothing() {
        let (library, _) = library_with_backup("backup-clock");
        for day in 1..=9 {
            library.make_album(&format!("Ahead {day}"));
            let ahead_backup = TEST_TABLES
                .make_daily_on(&library.conn, &library.db, format!("2090-01-0{day}-120000"))
                .unwrap()
                .unwrap();
            // (Its date too is of that day.)
            File::open(&ahead_backup.path)
                .unwrap()
                .set_modified(SystemTime::now() + Duration::from_secs(1 << 30))
                .unwrap();
        }
        let before = list(&library.db).len();
        library.make_album("Later");
        let new_backup = TEST_TABLES
            .make_daily_on(&library.conn, &library.db, "2026-01-02-120000".into())
            .unwrap()
            .expect("a backup");
        assert_eq!(TEST_TABLES.latest_good_backup(&library.db), Some(new_backup));
        library.make_album("Later that day");
        assert_eq!(
            TEST_TABLES.make_daily_on(&library.conn, &library.db, "2026-01-02-180000".into()).unwrap(),
            None
        );
        // The same clock, behind for once: what there is isn't thrown away for the first of 1970.
        TEST_TABLES.make_daily_on(&library.conn, &library.db, "1970-01-01-000000".into()).unwrap().unwrap();
        assert_eq!(list(&library.db).len(), before + 2);
    }

    /// Whether a backup holds the album.
    fn is_in_a_backup(library: &Path, album: &str) -> bool {
        let holds =
            |backup: &Backup| albums(&TEST_TABLES.open_backup(backup).unwrap()).contains(&album.to_string());
        list(library).iter().any(holds)
    }

    fn set_date_back(backup: &Backup, days_ago: u64) {
        let date = SystemTime::now() - Duration::from_secs(days_ago * 24 * 3600);
        File::open(&backup.path).unwrap().set_modified(date).unwrap();
    }

    /// The user goes back and forth between backups, does some work, and goes back and forth again. The work
    /// is in a backup. A new backup is made only when no other has the same contents.
    #[test]
    fn work_done_between_going_back_is_kept() {
        let (library, backup) = library_with_backup("backup-work");
        let two = TEST_TABLES
            .make_daily_on(&library.conn, &library.db, "2026-01-02-120000".into())
            .unwrap()
            .unwrap();
        library.make_album("Three");
        TEST_TABLES.restore_backup(&library.db, &backup.name()).unwrap();
        let three = list(&library.db).remove(0);
        assert_eq!(three.why, Why::BeforeRestore);
        TEST_TABLES.restore_backup(&library.db, &three.name()).unwrap();
        assert_eq!(list(&library.db).len(), 3, "the library there was is the first backup");
        library.make_album("The day's work");
        for _ in 0..2 {
            TEST_TABLES.restore_backup(&library.db, &backup.name()).unwrap();
            TEST_TABLES.restore_backup(&library.db, &two.name()).unwrap();
        }
        assert!(is_in_a_backup(&library.db, "The day's work"));
        assert_eq!(list(&library.db).len(), 4);
        // However much is tried after it, and a week later.
        for number in 0..6 {
            library.make_album(&format!("Tried {number}"));
            TEST_TABLES.restore_backup(&library.db, &backup.name()).unwrap();
        }
        assert_eq!(list(&library.db).len(), 10);
        list(&library.db).iter().for_each(|backup| set_date_back(backup, 7));
        library.make_album("A week later");
        TEST_TABLES.restore_backup(&library.db, &backup.name()).unwrap();
        assert_eq!(list(&library.db).len(), 11);
        // After a month a few are enough.
        list(&library.db).iter().for_each(|backup| set_date_back(backup, 31));
        library.make_album("A month later");
        TEST_TABLES.restore_backup(&library.db, &backup.name()).unwrap();
        assert!(list(&library.db).len() < 8 && is_in_a_backup(&library.db, "A month later"));
    }

    /// If a daily backup has the same contents as the library that the user went back from, no other is made.
    /// So it is kept as long as one made for that reason. And the newest good backup is kept if later ones
    /// have been damaged.
    #[test]
    fn a_backup_that_is_needed_stays() {
        let (library, needed) = library_with_backup("backup-needed");
        TEST_TABLES.restore_backup(&library.db, &needed.name()).unwrap();
        let make_on_day = |day: u32| {
            library.make_album(&format!("Day {day}"));
            TEST_TABLES
                .make_daily_on(&library.conn, &library.db, format!("2026-01-{day:02}-120000"))
                .unwrap()
                .unwrap()
        };
        let other = make_on_day(2);
        set_date_back(&needed, 300);
        set_date_back(&other, 300);
        TEST_TABLES.restore_backup(&library.db, &needed.name()).unwrap();
        // (From the library as the first one holds it, to another.)
        TEST_TABLES.restore_backup(&library.db, &other.name()).unwrap();
        // They are of one month, of which the last is kept.
        for day in 3..=12 {
            // (A day's backup has its day's date.)
            set_date_back(&make_on_day(day), 300);
        }
        let is_there = |backup: &Backup| list(&library.db).contains(backup);
        assert!(is_there(&needed) && is_there(&other));
        set_date_back(&needed, 31);
        make_on_day(13);
        assert!(!is_there(&needed) && is_there(&other));

        // Those after the other one are damaged: it is the newest good one now, however old.
        list(&library.db)
            .iter()
            .filter(|backup| **backup != other)
            .for_each(|backup| spoil(&backup.path, 4096));
        set_date_back(&other, 31);
        library.make_album("Now");
        TEST_TABLES.make_backup(&library.conn, &library.db, Why::BeforeRestore).unwrap();
        assert!(is_there(&other));
        assert_eq!(TEST_TABLES.latest_good_backup(&library.db), Some(other));
    }

    /// The user tries several backups quickly, to find the right one. The library from before the first try
    /// is still there after the last.
    #[test]
    fn trying_several_keeps_the_library_there_was() {
        let (library, _) = library_with_backup("backup-try");
        for day in 2..=6 {
            library.make_album(&format!("Day {day}"));
            TEST_TABLES
                .make_daily_on(&library.conn, &library.db, format!("2026-01-0{day}-120000"))
                .unwrap()
                .unwrap();
        }
        library.make_album("Not in any");
        for day in 1..=6 {
            TEST_TABLES.restore_backup(&library.db, &format!("2026-01-0{day}-120000")).unwrap();
            library.make_album("In between");
        }
        let present_backups = list(&library.db).into_iter().filter(|backup| backup.why == Why::BeforeRestore);
        let holds = |backup: &Backup| {
            albums(&TEST_TABLES.open_backup(backup).unwrap()).contains(&"Not in any".to_string())
        };
        let are_from_present: Vec<bool> = present_backups.map(|backup| holds(&backup)).collect();
        assert_eq!(are_from_present, [false, false, false, false, false, true]);
    }

    /// Those who have the library open, such as the window, see the backup that the user went back to.
    #[test]
    fn back_to_a_backup_and_forth() {
        let (library, backup) = library_with_backup("backup-restore");
        let reading = TEST_TABLES.open_to_read(&library.db).unwrap();
        assert_eq!(albums(&reading), ["One", "Two"]);
        let replaced = TEST_TABLES.restore_backup(&library.db, &backup.name()).unwrap();
        assert!(!replaced.is_new_file && replaced.by.as_ref() == Some(&backup));
        assert_eq!(
            (albums(&reading), albums(&library.conn)),
            (vec!["One".to_string()], vec!["One".to_string()])
        );
        // The library there was is kept, and is no "latest".
        let backup_of_previous =
            list(&library.db).into_iter().find(|backup| backup.why == Why::BeforeRestore).unwrap();
        assert_eq!(
            (replaced.previous_library.as_ref(), TEST_TABLES.latest_good_backup(&library.db)),
            (Some(&backup_of_previous.path), Some(backup))
        );
        // It can be written to as before, and gone forth to.
        library.make_album("Other");
        TEST_TABLES.restore_backup(&library.db, &backup_of_previous.name()).unwrap();
        assert_eq!(
            (albums(&reading), library.albums_in_file()),
            (albums(&library.conn), vec!["One".into(), "Two".into()])
        );
    }

    /// If it isn't possible to go back to a backup, nothing is changed.
    #[test]
    fn a_backup_that_isnt_good_changes_nothing() {
        let (library, backup) = library_with_backup("backup-bad");
        let add_backup = |name: &str, edit: &dyn Fn(&Connection)| {
            let path = backup_folder(&library.db).join(format!("{NAME_START}{name}.db"));
            std::fs::copy(&backup.path, &path).unwrap();
            edit(&Connection::open(&path).unwrap());
            path
        };
        add_backup("2026-02-02-000000", &|conn| conn.execute_batch("PRAGMA user_version = 99").unwrap());
        let spoilt = add_backup("2026-02-03-000000", &|_| ());
        spoil(&spoilt, 4096);
        std::fs::write(backup_folder(&library.db).join("library-2026-02-04-000000.db"), "").unwrap();
        std::fs::write(backup_folder(&library.db).join("library-2026-02-05-000000.db"), "not a library")
            .unwrap();
        let before = library.files();
        let restore_error = |name: &str| TEST_TABLES.restore_backup(&library.db, name).unwrap_err();
        assert!(matches!(restore_error("2026-02-02-000000"), Error::Newer(_)));
        for name in ["2026-02-03-000000", "2026-02-04-000000", "2026-02-05-000000"] {
            assert!(restore_error(name).is_damage(), "{name}");
        }
        for name in ["", "../library", "2026-02-06-000000", "library-2026-02-02-000000.db"] {
            assert!(matches!(restore_error(name), Error::NoSuch(_)), "{name}");
        }
        assert!(library.files() == before);
        // The newest good one is the one before those.
        assert_eq!(TEST_TABLES.restore_backup(&library.db, LATEST_GOOD).unwrap().by, Some(backup.clone()));
        std::fs::remove_file(&backup.path).unwrap();
        assert!(matches!(restore_error(LATEST_GOOD), Error::NoneGood));
    }

    /// Damage in the middle of the library and at its start is noticed, and no backup is made of it. The user
    /// can go back to a backup, and the damaged file is kept as it was.
    #[test]
    fn a_damaged_library_gives_way_to_a_backup() {
        for (name, damage_start, is_new_file) in [("inside", 4096, false), ("header", 0, true)] {
            let (library, backup) = library_with_backup(&format!("backup-damaged-{name}"));
            library.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            let TestLibrary { temp_dir: _d, db, conn } = library;
            drop(conn);
            spoil(&db, damage_start);
            let spoilt = std::fs::read(&db).unwrap();
            let is_seen = match TEST_TABLES.open(&db) {
                Ok(conn) => check(&conn).unwrap_err().is_damage(),
                Err(e) => is_damage(&e),
            };
            assert!(is_seen, "{name}");
            assert!(
                Connection::open(&db)
                    .is_ok_and(|conn| TEST_TABLES.make_backup(&conn, &db, Why::Daily).is_err())
            );
            assert_eq!(list(&db), [backup], "{name}: no backup of what is damaged");
            let replaced = TEST_TABLES.restore_backup(&db, LATEST_GOOD).unwrap();
            assert_eq!(replaced.is_new_file, is_new_file, "{name}");
            assert!(std::fs::read(replaced.previous_library.unwrap()).unwrap() == spoilt, "{name}");
            assert_eq!(albums(&TEST_TABLES.open(&db).unwrap()), ["One"], "{name}");
        }
    }

    /// SQLite's "-wal" file from the damaged library isn't taken for the new one's.
    #[test]
    fn a_new_file_has_nothing_of_the_old_one() {
        let (library, _) = library_with_backup("backup-wal");
        library.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        library.make_album("Three"); // only beside it
        let wal = std::fs::read(path_with_suffix(&library.db, "-wal")).unwrap();
        assert!(!wal.is_empty());
        let TestLibrary { temp_dir: _d, db, conn } = library;
        drop(conn);
        spoil(&db, 0);
        std::fs::write(path_with_suffix(&db, "-wal"), &wal).unwrap();
        let replaced = TEST_TABLES.restore_backup(&db, LATEST_GOOD).unwrap();
        assert!(replaced.is_new_file && replaced.previous_library.is_some());
        assert_eq!(albums(&TEST_TABLES.open(&db).unwrap()), ["One"]);
    }

    #[test]
    fn a_library_that_is_gone_is_not_a_new_one() {
        let (library, _) = library_with_backup("backup-gone");
        let TestLibrary { temp_dir: _d, db, conn } = library;
        drop(conn);
        for empty in [false, true] {
            std::fs::remove_file(&db).unwrap();
            if empty {
                std::fs::write(&db, "").unwrap();
            }
            assert!(is_damage(&TEST_TABLES.open(&db).unwrap_err()));
            assert_eq!(db.exists(), empty, "none was made");
            let replaced = TEST_TABLES.restore_backup(&db, LATEST_GOOD).unwrap();
            assert!(replaced.previous_library.is_none() && replaced.is_new_file);
            assert_eq!(albums(&TEST_TABLES.open(&db).unwrap()), ["One"]);
        }
        // An empty one, because the user wants it.
        spoil(&db, 0);
        let replaced = TEST_TABLES.start_empty(&db).unwrap();
        assert!(replaced.by.is_none() && replaced.previous_library.unwrap().exists());
        assert!(albums(&TEST_TABLES.open(&db).unwrap()).is_empty());
        assert_eq!(list(&db).len(), 1, "the backup is still there");
    }

    /// When the user goes back to a backup with older tables, the library is brought up to date. The backup
    /// itself isn't changed.
    #[test]
    fn back_to_an_older_library() {
        let (library, _) = library_with_backup("backup-old");
        let path = backup_folder(&library.db).join("library-2026-03-01-000000-before-upgrade.db");
        let old = Connection::open(&path).unwrap();
        TEST_TABLES.upgrade_to(&old, 0, 1).unwrap();
        make_album(&old, "Trip");
        drop(old);
        let bytes = std::fs::read(&path).unwrap();
        TEST_TABLES.restore_backup(&library.db, "2026-03-01-000000-before-upgrade").unwrap();
        assert_eq!(albums(&library.conn), ["Trip"]);
        assert_eq!(TEST_TABLES.schema_age(&library.conn).unwrap(), SchemaAge::Current);
        assert!(std::fs::read(&path).unwrap() == bytes);
    }

    #[test]
    fn only_files_with_its_names_are_backups() {
        let why_of = |name: &str| Backup::from_path(PathBuf::from(name)).map(|backup| backup.why);
        assert_eq!(why_of("/x/library-2026-12-25-141530.db"), Some(Why::Daily));
        assert_eq!(why_of("/x/library-2026-12-25-141530-before-upgrade.db"), Some(Why::BeforeUpgrade));
        for other in [
            "library.db",
            "library-2026-12-25-141530-12.part",
            "library-mine.db",
            "library-2026-1å-25-141530.db",
        ] {
            assert_eq!(why_of(other), None, "{other}");
        }
    }

    /// A backup can be made while others have the library open. It is whole, and only the user can read it.
    #[test]
    fn a_backup_of_a_library_in_use() {
        let temp_dir = TempDir::new("backup-in-use");
        let db = temp_dir.path().join("app/library.db");
        let conn = TEST_TABLES.open(&db).unwrap();
        make_album(&conn, "Trip");
        let other = TEST_TABLES.open(&db).unwrap();
        let reading = other.unchecked_transaction().unwrap();
        let _: i64 = reading.query_row("SELECT COUNT(*) FROM albums", [], |row| row.get(0)).unwrap();
        let path = TEST_TABLES.make_backup(&conn, &db, Why::Daily).unwrap().path;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "nothing beside it");
        let copy = Connection::open(&path).unwrap();
        let name: String = copy.query_row("SELECT name FROM albums", [], |row| row.get(0)).unwrap();
        assert_eq!(name, "Trip");
        assert_eq!(list(&db).len(), 1);
    }

    /// Old unfinished backups are removed, with SQLite's files beside them, but not one that may still be
    /// being written.
    #[test]
    fn left_over_parts_are_removed() {
        let (library, _) = library_with_backup("backup-parts");
        let long_ago = SystemTime::now() - Duration::from_secs(7200);
        let add_file = |name: &str, is_old: bool| {
            let path = backup_folder(&library.db).join(name);
            std::fs::write(&path, "x").unwrap();
            if is_old {
                File::open(&path).unwrap().set_modified(long_ago).unwrap();
            }
            path
        };
        let part = "library-2026-01-01-120000-1-0.part";
        let old = ["", "-journal", "-wal", "-shm"].map(|ending| add_file(&format!("{part}{ending}"), true));
        let stay = [
            add_file("library-2026-01-01-120000-2-0.part-journal", false),
            add_file("mine.part-journal", true),
        ];
        TEST_TABLES.make_backup(&library.conn, &library.db, Why::Daily).unwrap();
        assert!(old.iter().all(|path| !path.exists()) && stay.iter().all(|path| path.exists()));
        // Its own unfinished backup is removed at once if it can't be finished.
        let own = ["", "-journal"].map(|ending| add_file(&format!("own.part{ending}"), false));
        remove_part(&own[0]);
        assert!(own.iter().all(|path| !path.exists()));
    }

    /// If the disk is full, there is an error, and nothing is left in the folder for backups.
    #[test]
    fn a_backup_that_doesnt_fit_leaves_nothing() {
        crate::testing::run_with_file_size_limit(
            300_000,
            "backup::tests::a_backup_that_doesnt_fit_leaves_nothing",
            || {
                let temp_dir = TempDir::new("backup-full");
                let db = temp_dir.path().join("library.db");
                let conn = TEST_TABLES.open(&db).unwrap();
                // (Each file is small enough: the library's own, and what is beside it.)
                conn.execute_batch("PRAGMA temp_store = MEMORY").unwrap();
                let memory = Connection::open_in_memory().unwrap();
                memory
                    .execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (randomblob(2000000))")
                    .unwrap();
                assert!(TEST_TABLES.make_backup(&memory, &db, Why::Daily).is_err());
                let copy = temp_dir.path().join("copy.db");
                assert!(copy_to_new_file(&memory, &copy).is_err());
                assert!(!copy.exists());
                std::fs::write(&copy, "the user's").unwrap();
                assert!(copy_to_new_file(&memory, &copy).is_err());
                assert_eq!(std::fs::read(&copy).unwrap(), b"the user's");
                assert_eq!(
                    std::fs::read_dir(backup_folder(&db)).unwrap().count(),
                    0,
                    "nor what SQLite had beside it"
                );
                TEST_TABLES.make_backup(&conn, &db, Why::Daily).unwrap();
            },
        );
    }
}
