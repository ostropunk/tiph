//! Copies of the library file, made by SQLite itself (a plain copy of a file in use may be half old,
//! half new), readable by the user only, in the folder `backups` next to it. Each is checked before it
//! gets its name, so what is there is whole. And the way back to one: the library there was is kept.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::backup::StepResult;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::library::{Age, Tables};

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

/// Whether the library file is damaged (or gone: see `gone`), as far as this error tells.
pub fn is_damage(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
}

/// The error for a library as damaged as `e` says.
pub(crate) fn as_damage(text: String) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT), Some(text))
}

/// Whether there is no library file any more, but there was one: it isn't the first start.
pub(crate) fn is_gone(library: &Path) -> bool {
    is_empty(library) && !list(library).is_empty()
}

fn is_empty(library: &Path) -> bool {
    match std::fs::metadata(library) {
        Ok(m) => m.len() == 0,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Why a backup was made. A few of each are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Something had changed since the last one.
    Daily,
    /// A newer version of the program was about to change the tables.
    BeforeUpgrade,
    /// The user went back to another.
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

/// So many of the latest are kept, and of those before them the last of each of so many months.
const LATEST: usize = 7;
const MONTHS: usize = 6;
/// Of each other kind, and of damaged libraries.
const OTHERS: usize = 3;
/// The library the user went back from is kept for at least so long, however many there are.
const KEPT_AFTER_RESTORE: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backup {
    pub path: PathBuf,
    pub why: Why,
    /// "2026-12-25-141530" (UTC): in the order they were made.
    made: String,
}

fn folder(library: &Path) -> PathBuf {
    library.with_file_name("backups")
}

const START: &str = "library-";
/// How `made` looks, a digit for each 0.
const MADE: &str = "0000-00-00-000000";

impl Backup {
    fn at(path: PathBuf) -> Option<Backup> {
        let rest = path.file_name()?.to_str()?.strip_prefix(START)?;
        let (made, ending) = rest.split_at_checked(MADE.len())?;
        let looks_so =
            made.chars().zip(MADE.chars()).all(|(c, m)| if m == '0' { c.is_ascii_digit() } else { c == m });
        let why = Why::ALL.into_iter().find(|w| w.ending() == ending)?;
        looks_so.then(|| Backup { why, made: made.to_string(), path: path.clone() })
    }

    fn month(&self) -> &str {
        &self.made[..7]
    }

    fn day(&self) -> &str {
        &self.made[..10]
    }

    /// Whether it holds a library that the user went back from lately. The file's date is of the last
    /// time (see `make_backup`).
    fn is_from_before_a_late_restore(&self) -> bool {
        let Ok(date) = std::fs::metadata(&self.path).and_then(|m| m.modified()) else { return false };
        let made = time_of(&self.made).and_then(|t| u64::try_from(t.to_unix()).ok()).unwrap_or(0);
        let soon_after = SystemTime::UNIX_EPOCH + Duration::from_secs(made + 60);
        (self.why == Why::BeforeRestore || date > soon_after)
            && date.elapsed().map_or(true, |age| age < KEPT_AFTER_RESTORE)
    }

    /// What the user calls it by.
    pub fn name(&self) -> String {
        format!("{}{}", self.made, self.why.ending().trim_end_matches(".db"))
    }

    /// When it was made, by the user's clock: "2026-12-25 15:15".
    pub fn time(&self) -> String {
        let local = || time_of(&self.made)?.to_local().ok()?.format("%Y-%m-%d %H:%M").ok();
        local().map_or_else(|| self.made.clone(), |t| t.to_string())
    }

    /// A line for the command `backups`.
    fn line(&self) -> String {
        let why = match self.why {
            Why::Daily => t!("backup.daily"),
            Why::BeforeUpgrade => t!("backup.for_upgrade"),
            Why::BeforeRestore => t!("backup.for_restore"),
        };
        let size = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        format!("{}  {}  {}  {why}", self.name(), self.time(), crate::lang::file_size(size))
    }
}

/// The backups of `library`, the latest first.
pub fn list(library: &Path) -> Vec<Backup> {
    let entries = std::fs::read_dir(folder(library)).into_iter().flatten().flatten();
    let mut all: Vec<Backup> = entries.filter_map(|e| Backup::at(e.path())).collect();
    all.sort_by(|a, b| (&b.made, &b.path).cmp(&(&a.made, &a.path)));
    all
}

/// What the command `backups` says.
pub fn list_text(library: &Path) -> String {
    let all = list(library);
    if all.is_empty() {
        return t!("backup.none");
    }
    all.iter().map(Backup::line).collect::<Vec<_>>().join("\n")
}

/// Those of `all` (the latest first) that needn't be kept at the time `now`. Those from a time to come
/// (the clock was ahead, or is behind) aren't counted, and stay: they are no reason for others to go.
fn superfluous(mut all: Vec<Backup>, now: &str) -> Vec<Backup> {
    all.retain(|b| b.made.as_str() <= now);
    let (daily, others): (Vec<_>, Vec<_>) = all.into_iter().partition(|b| b.why == Why::Daily);
    let mut months: Vec<String> = vec![];
    let mut gone = vec![];
    for b in daily.into_iter().skip(LATEST) {
        let month = b.month().to_string();
        if months.contains(&month) || months.len() == MONTHS {
            gone.push(b);
        } else {
            months.push(month);
        }
    }
    for why in Why::ALL {
        let of_its_kind: Vec<&Backup> = others.iter().filter(|b| b.why == why).collect();
        let first = first_of_series(&of_its_kind);
        let old = of_its_kind.into_iter().enumerate().skip(OTHERS).filter(|(i, _)| *i != first);
        gone.extend(old.map(|(_, b)| b.clone()));
    }
    gone
}

/// Where the first is of those (the latest first) that were made less than a day after each other: the
/// library from before the user tried several backups, or before an upgrade failed several times.
fn first_of_series(backups: &[&Backup]) -> usize {
    let is_soon_after = |(later, earlier): (&&Backup, &&Backup)| {
        let time = |b: &Backup| time_of(&b.made).map(|t| t.to_unix());
        time(later).zip(time(earlier)).is_some_and(|(l, e)| l - e < 24 * 3600)
    };
    backups.iter().zip(backups.iter().skip(1)).take_while(|pair| is_soon_after(*pair)).count()
}

/// How a file's name ends until it is whole.
const PART: &str = ".part";

/// Now, as in a backup's name.
fn made_now() -> String {
    glib::DateTime::now_utc().ok().and_then(|t| made_at(&t)).unwrap_or(MADE.to_string())
}

fn made_at(time: &glib::DateTime) -> Option<String> {
    Some(time.format("%Y-%m-%d-%H%M%S").ok()?.into())
}

/// The time in a backup's name.
fn time_of(made: &str) -> Option<glib::DateTime> {
    let part = |at: std::ops::Range<usize>| made.get(at)?.parse().ok();
    let (y, m, d) = (part(0..4)?, part(5..7)?, part(8..10)?);
    let (h, min, s) = (part(11..13)?, part(13..15)?, part(15..17)?);
    glib::DateTime::from_utc(y, m, d, h, min, f64::from(s)).ok()
}

fn second_after(made: &str) -> Option<String> {
    made_at(&time_of(made)?.add_seconds(1.0).ok()?)
}

/// Makes the folder if needed, and gives the path for a file to be written in it.
fn new_part(library: &Path, made: &str) -> Result<PathBuf, Error> {
    let dir = folder(library);
    DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    remove_old_parts(&dir);
    // Several may be written at once: the one gone back to, while the library there is is kept.
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let (process, n) = (std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
    Ok(dir.join(format!("{START}{made}-{process}-{n}{PART}")))
}

fn holds_the_same(backup: &Backup, part: &Path) -> io::Result<bool> {
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len());
    Ok(size(&backup.path)? == size(part)? && std::fs::read(&backup.path)? == std::fs::read(part)?)
}

/// Also what SQLite had beside it, if it was stopped in the middle (a full disk).
fn remove_part(part: &Path) {
    for ending in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(beside(part, ending));
    }
}

fn has_changed_since(library: &Path, backup: &Backup) -> bool {
    let date = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let Some(then) = date(&backup.path).filter(|then| *then <= SystemTime::now()) else { return true };
    // (What was written last is in the second file until SQLite moves it into the first.)
    [library.to_path_buf(), beside(library, "-wal")].iter().any(|p| date(p).is_some_and(|d| d >= then))
}

/// SQLite's file next to the library's: "-wal", "-shm".
fn beside(library: &Path, ending: &str) -> PathBuf {
    let mut name = library.as_os_str().to_owned();
    name.push(ending);
    name.into()
}

/// Those of a program that was stopped in the middle, a while ago (another may be writing one now).
fn remove_old_parts(dir: &Path) {
    const LONG_AGO: Duration = Duration::from_secs(3600);
    // (`PART`, and what SQLite had beside it.)
    const ENDINGS: [&str; 4] = [".part", ".part-journal", ".part-wal", ".part-shm"];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let is_part =
            name.to_str().is_some_and(|n| n.starts_with(START) && ENDINGS.iter().any(|end| n.ends_with(end)));
        let age = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if is_part && age.is_some_and(|a| a > LONG_AGO) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Copies what `conn` has open into the new file `to`, whole and on the disk; else an error.
fn copy_whole(conn: &Connection, to: &Path) -> Result<(), Error> {
    // Made first, so that nobody else can read it at any time.
    new_private_file(to)?;
    let mut copy = open_there(to)?;
    copy_all(conn, &mut copy)?;
    finish(copy, to)
}

/// Copies another library, which may be in use, into the new file `to`. A damaged one is copied as
/// it is, with the newest changes that SQLite keeps in a file beside it.
pub fn copy_library(from: &Path, to: &Path) -> Result<(), Error> {
    let copy = || copy_whole(&Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_ONLY)?, to);
    match copy() {
        Err(e) if e.is_damage() => {
            remove_part(to);
            let newest = beside(from, "-wal");
            if newest.exists() {
                crate::fsx::copy_new(&newest, &beside(to, "-wal"))?;
            }
            Ok(crate::fsx::copy_new(from, to)?)
        }
        result => result,
    }
}

fn new_private_file(at: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(at)
}

/// One that is there: nothing is made.
fn open_there(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    Ok(conn)
}

/// Everything `from` holds takes the place of what `to` holds, at once.
fn copy_all(from: &Connection, to: &mut Connection) -> Result<(), Error> {
    const LONG_ENOUGH: Duration = Duration::from_secs(10);
    let start = Instant::now();
    let copying = rusqlite::backup::Backup::new(from, to)?;
    loop {
        match copying.step(-1)? {
            StepResult::Done => return Ok(()),
            StepResult::More => {}
            // Someone else is writing.
            _ if start.elapsed() > LONG_ENOUGH => {
                let busy = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY);
                return Err(rusqlite::Error::SqliteFailure(busy, None).into());
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Makes the copy one file, with nothing beside it, and sees that it is whole and on the disk.
fn finish(copy: Connection, at: &Path) -> Result<(), Error> {
    copy.pragma_update(None, "journal_mode", "DELETE")?;
    check(&copy)?;
    drop(copy);
    Ok(crate::fsx::sync(&File::open(at)?)?)
}

/// SQLite's own check of the whole file.
pub fn check(conn: &Connection) -> Result<(), Error> {
    let found: String = conn.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    if found == "ok" { Ok(()) } else { Err(Error::Damaged(found)) }
}

/// The word for the newest good backup, in place of a name.
pub const LATEST_GOOD: &str = "latest";

/// What became of the library when another took its place.
#[derive(Debug)]
pub struct Replaced {
    /// The backup it is now; None: an empty one.
    pub by: Option<Backup>,
    /// Where the library there was is kept. None: there was none.
    pub kept: Option<PathBuf>,
    /// The file is another one: who has the library open doesn't see it.
    pub is_new_file: bool,
}

impl Replaced {
    /// What to tell the user.
    pub fn text(&self) -> String {
        let done = match &self.by {
            Some(b) => t!("backup.restored", time = b.time()),
            None => t!("backup.emptied"),
        };
        match &self.kept {
            Some(kept) => t!("backup.restored_and_kept", done = done, path = kept.display()),
            None => done,
        }
    }
}

const DAMAGED: &str = "damaged-";

/// Copies the damaged library, and what is beside it, into the folder of the backups.
fn set_aside(library: &Path) -> Result<PathBuf, Error> {
    let dir = folder(library);
    let mut made = made_now();
    let mut to = dir.join(format!("{DAMAGED}{made}.db"));
    while to.exists() {
        made = second_after(&made).ok_or(io::ErrorKind::AlreadyExists).map_err(io::Error::from)?;
        to = dir.join(format!("{DAMAGED}{made}.db"));
    }
    for ending in ["-wal", ""] {
        let (from, to) = (beside(library, ending), beside(&to, ending));
        match File::open(&from) {
            Ok(mut from) => {
                let mut copy = new_private_file(&to)?;
                io::copy(&mut from, &mut copy)?;
                crate::fsx::sync(&copy)?;
            }
            Err(e) if ending == "-wal" && e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let names = std::fs::read_dir(&dir)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned());
    let mut all: Vec<String> = names.filter(|n| n.starts_with(DAMAGED) && n.ends_with(".db")).collect();
    all.sort();
    for old in all.iter().rev().skip(OTHERS) {
        let _ = std::fs::remove_file(dir.join(old));
        let _ = std::fs::remove_file(beside(&dir.join(old), "-wal"));
    }
    Ok(to)
}

impl Tables {
    /// Makes a backup of the library file at `library`, open as `conn`. Others can go on using it. If there
    /// is one that holds the same, that is the backup: before going back to another, one of any kind; its
    /// file gets the date of now, and by that it is kept as long as a new one.
    pub fn make_backup(&self, conn: &Connection, library: &Path, why: Why) -> Result<Backup, Error> {
        let (made, start) = (made_now(), SystemTime::now());
        let part = new_part(library, &made)?;
        let done = copy_whole(conn, &part).and_then(|()| {
            let mut others = list(library).into_iter().filter(|b| b.why == why || why == Why::BeforeRestore);
            // (One that can't be read is no reason to have none.)
            match others.find(|b| holds_the_same(b, &part).unwrap_or(false)) {
                Some(same) => {
                    File::open(&same.path)?.set_modified(start)?;
                    Ok(same)
                }
                None => self.name_it(library, &part, &made, why),
            }
        });
        remove_part(&part);
        done
    }

    /// Keeps the library as it is before its tables are changed. It is read as others see it, by a
    /// connection of its own: who calls this has the lock to write, and SQLite copies nothing from there.
    pub(crate) fn keep_before_upgrade(&self, library: &Path) -> rusqlite::Result<()> {
        let kept = open_there(library)
            .map_err(Error::from)
            .and_then(|c| self.make_backup(&c, library, Why::BeforeUpgrade));
        kept.map(drop).map_err(|e| {
            if e.is_damage() {
                return as_damage(e.to_string());
            }
            let cant_open = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN);
            rusqlite::Error::SqliteFailure(cant_open, Some(t!("backup.before_upgrade", error = e)))
        })
    }

    /// Makes the day's backup, if there is none yet and the library has changed since the last one.
    pub fn make_daily_backup(&self, conn: &Connection, library: &Path) -> Result<Option<Backup>, Error> {
        self.make_daily_on(conn, library, made_now())
    }

    fn make_daily_on(
        &self,
        conn: &Connection,
        library: &Path,
        made: String,
    ) -> Result<Option<Backup>, Error> {
        // (Not one from a time when the clock was ahead: none would be made until that day.)
        let last = list(library).into_iter().find(|b| b.why == Why::Daily && b.made <= made);
        if last.as_ref().is_some_and(|b| b.day() == &made[..10] || !has_changed_since(library, b)) {
            return Ok(None);
        }
        let start = SystemTime::now();
        let part = new_part(library, &made)?;
        let done = copy_whole(conn, &part).and_then(|()| {
            if let Some(last) = &last {
                // The file was written, but holds the same: the last one is as good as new.
                if holds_the_same(last, &part)? {
                    File::open(&last.path)?.set_modified(start)?;
                    return Ok(None);
                }
            }
            // (Its date says up to when it holds what was changed.)
            File::open(&part)?.set_modified(start)?;
            self.name_it(library, &part, &made, Why::Daily).map(Some)
        });
        remove_part(&part);
        done
    }

    /// Gives the whole copy `part` its name, and removes the backups that needn't be kept any more.
    fn name_it(&self, library: &Path, part: &Path, made: &str, why: Why) -> Result<Backup, Error> {
        let mut made = made.to_string();
        // Several in a second: each is of the second after the one before, so that they stay in order.
        let soon = time_of(&made).and_then(|t| made_at(&t.add_seconds(60.0).ok()?)).unwrap_or(made.clone());
        let same = list(library).into_iter().find(|b| b.why == why && (&made..=&soon).contains(&&b.made));
        if let Some(after) = same.and_then(|b| second_after(&b.made)) {
            made = after;
        }
        let to = loop {
            let to = folder(library).join(format!("{START}{made}{}", why.ending()));
            match crate::fsx::rename_new(part, &to) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => made = second_after(&made).ok_or(e)?,
                done => break done.map(|()| to)?,
            }
        };
        crate::fsx::sync(&File::open(folder(library))?)?;
        let mut old = superfluous(list(library), &made);
        old.retain(|b| b.path != to && !b.is_from_before_a_late_restore());
        if !old.is_empty() {
            // (Those after it may have been damaged since.)
            let newest_good = self.latest_good_backup(library);
            old.retain(|b| Some(b) != newest_good.as_ref());
        }
        for b in old {
            let _ = std::fs::remove_file(&b.path);
        }
        Ok(Backup { path: to, why, made })
    }

    /// Opens a backup to read it, if it is whole and a library that this program knows.
    fn open_backup(&self, backup: &Backup) -> Result<Connection, Error> {
        let conn = Connection::open_with_flags(&backup.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        check(&conn)?;
        match self.age(&conn)? {
            Age::New => Err(Error::Damaged(t!("backup.not_a_library"))),
            Age::FromNewer => Err(Error::Newer(backup.name())),
            Age::Old | Age::Current => Ok(conn),
        }
    }

    /// The newest backup that is whole. One made before going back to another isn't meant: the user wanted
    /// to be rid of that library. One from a time to come (the clock was ahead) only if there is no other.
    pub fn latest_good_backup(&self, library: &Path) -> Option<Backup> {
        let now = made_now();
        let mut all = list(library);
        all.retain(|b| b.why != Why::BeforeRestore);
        all.sort_by_key(|b| b.made > now);
        all.into_iter().find(|b| self.open_backup(b).is_ok())
    }

    /// Goes back to a backup, by its name or `LATEST_GOOD`. The library there is now is kept; if that, or
    /// anything before it, can't be done, nothing changes.
    pub fn restore_backup(&self, library: &Path, name: &str) -> Result<Replaced, Error> {
        let backup = if name == LATEST_GOOD {
            self.latest_good_backup(library).ok_or(Error::NoneGood)?
        } else {
            let named = list(library).into_iter().find(|b| b.name() == name);
            named.ok_or_else(|| Error::NoSuch(name.to_string()))?
        };
        let from = self.open_backup(&backup)?;
        self.replace(library, Some(backup), |new| copy_all(&from, new))
    }

    /// An empty library in place of one that is damaged or gone, if the user wants that.
    pub fn start_empty(&self, library: &Path) -> Result<Replaced, Error> {
        self.replace(library, None, |_| Ok(()))
    }

    /// Puts what `fill` writes, brought up to date, in the library's place.
    fn replace(
        &self,
        library: &Path,
        by: Option<Backup>,
        fill: impl FnOnce(&mut Connection) -> Result<(), Error>,
    ) -> Result<Replaced, Error> {
        let part = new_part(library, &made_now())?;
        let done = (|| {
            new_private_file(&part)?;
            let mut new = open_there(&part)?;
            fill(&mut new)?;
            self.bring_up_to_date(&new, || Ok(()))?;
            finish(new, &part)?;
            let (kept, present) = self.keep_present(library)?;
            // With the library in use, its contents change; who has it open sees the new ones.
            if let Some(mut present) = present {
                match copy_all(&open_there(&part)?, &mut present) {
                    Ok(()) => {
                        check(&present)?;
                        return Ok(Replaced { by, kept, is_new_file: false });
                    }
                    Err(e) if e.is_damage() => {}
                    Err(e) => return Err(e),
                }
            }
            // Too damaged for SQLite to write to, or not there. What is beside it goes first: it would be
            // taken for the new one's. (Stopped here, the program finds the library gone or damaged, and asks.)
            for ending in ["-wal", "-shm"] {
                match std::fs::remove_file(beside(library, ending)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
            std::fs::rename(&part, library)?;
            if let Some(dir) = library.parent() {
                crate::fsx::sync(&File::open(dir)?)?;
            }
            Ok(Replaced { by, kept, is_new_file: true })
        })();
        remove_part(&part);
        done
    }

    /// Keeps the library there is, and gives it open, if SQLite can open it.
    fn keep_present(&self, library: &Path) -> Result<(Option<PathBuf>, Option<Connection>), Error> {
        if is_empty(library) {
            return Ok((None, None));
        }
        let opened = open_there(library).map_err(Error::from);
        let kept = opened.and_then(|conn| Ok((self.make_backup(&conn, library, Why::BeforeRestore)?, conn)));
        match kept {
            Ok((backup, conn)) => Ok((Some(backup.path), Some(conn))),
            // SQLite can't copy what is damaged: the files as they are, for someone who can read them.
            Err(e) if e.is_damage() => Ok((Some(set_aside(library)?), open_there(library).ok())),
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

    fn backup(made: &str, why: Why) -> Backup {
        Backup { path: format!("{START}{made}{}", why.ending()).into(), why, made: made.into() }
    }

    /// The latest few, then one a month; those made before an upgrade don't count among them.
    #[test]
    fn a_few_recent_and_a_few_older_ones_are_kept() {
        let day = |month: u32, day: u32| backup(&format!("2026-{month:02}-{day:02}-120000"), Why::Daily);
        let mut all: Vec<Backup> = (1..=12).rev().flat_map(|m| [day(m, 20), day(m, 10)]).collect();
        all.insert(3, backup("2026-11-15-120000", Why::BeforeUpgrade));
        let gone = superfluous(all.clone(), "2027");
        all.retain(|b| !gone.contains(b));
        let kept: Vec<&str> = all.iter().map(|b| &b.made[5..10]).collect();
        // Seven, and the last of each of the six months that the others are from.
        let want = ["12-20", "12-10", "11-20", "11-15", "11-10", "10-20", "10-10", "09-20"];
        assert_eq!(kept[..8], want);
        assert_eq!(kept[8..], ["09-10", "08-20", "07-20", "06-20", "05-20", "04-20"]);
        let upgrades: Vec<Backup> =
            (1..6).rev().map(|d| backup(&format!("2026-01-0{d}-120000"), Why::BeforeUpgrade)).collect();
        assert_eq!(superfluous(upgrades.clone(), "2027"), upgrades[OTHERS..]);
        // Going back often doesn't cost one made before an upgrade.
        let mut both = vec![backup("2026-01-09-120000", Why::BeforeRestore); OTHERS];
        both.push(upgrades[0].clone());
        assert_eq!(superfluous(both, "2027"), []);
    }

    struct Setup {
        d: TempDir,
        db: PathBuf,
        conn: Connection,
    }

    /// A library with the album "One", and a backup of it; then "Two" is made too.
    fn setup(name: &str) -> (Setup, Backup) {
        let d = TempDir::new(name);
        let db = d.path().join("app/library.db");
        let conn = TEST_TABLES.open(&db).unwrap();
        let s = Setup { d, db, conn };
        s.make_album("One");
        let backup = TEST_TABLES.make_daily_on(&s.conn, &s.db, "2026-01-01-120000".into()).unwrap().unwrap();
        s.make_album("Two");
        (s, backup)
    }

    fn make_album(conn: &Connection, name: &str) {
        conn.execute("INSERT OR IGNORE INTO albums (name) VALUES (?1)", [name]).unwrap();
    }

    fn albums(conn: &Connection) -> Vec<String> {
        let mut names = conn.prepare("SELECT name FROM albums ORDER BY name").unwrap();
        names.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    impl Setup {
        fn make_album(&self, name: &str) {
            make_album(&self.conn, name);
        }

        fn albums_in_file(&self) -> Vec<String> {
            albums(&TEST_TABLES.open(&self.db).unwrap())
        }

        /// Everything in the folder of the library and its backups, byte for byte.
        fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
            let dirs = [self.db.parent().unwrap().to_path_buf(), folder(&self.db)];
            let all = dirs.iter().flat_map(|d| std::fs::read_dir(d).unwrap().flatten());
            let mut all: Vec<_> = all.map(|e| e.path()).filter(|p| p.is_file()).collect();
            all.sort();
            all.into_iter().map(|p| (p.clone(), std::fs::read(p).unwrap())).collect()
        }
    }

    /// Spoils the file from `at` on, by as much as the pages of its tables take.
    fn spoil(file: &Path, at: usize) {
        let mut bytes = std::fs::read(file).unwrap();
        let end = bytes.len().min(at + 40_000);
        bytes[at..end].fill(0xa5);
        std::fs::write(file, bytes).unwrap();
    }

    /// A day's backup only if there is something new to keep.
    #[test]
    fn one_a_day_when_something_has_changed() {
        let (s, first) = setup("backup-daily");
        let on = |made: &str| {
            TEST_TABLES.make_daily_on(&s.conn, &s.db, made.to_string()).unwrap().map(|b| b.name())
        };
        assert_eq!(on("2026-01-01-190000"), None, "the same day");
        assert_eq!(on("2026-01-02-080000").as_deref(), Some("2026-01-02-080000"));
        // Nothing was written since.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(on("2026-01-03-080000"), None);
        // Something was, but the library holds what it held: also after SQLite moved it.
        s.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        File::open(&s.db).unwrap().set_modified(SystemTime::now()).unwrap();
        assert!(has_changed_since(&s.db, &list(&s.db)[0]));
        assert_eq!(on("2026-01-03-080000"), None);
        assert!(!has_changed_since(&s.db, &list(&s.db)[0]), "not looked at again each hour");
        std::thread::sleep(Duration::from_millis(20));
        s.make_album("Three");
        assert_eq!(on("2026-01-03-090000").as_deref(), Some("2026-01-03-090000"));
        let names: Vec<String> = list(&s.db).iter().map(Backup::name).collect();
        assert_eq!(names, ["2026-01-03-090000", "2026-01-02-080000", &first.name()]);
        assert_eq!(albums(&TEST_TABLES.open_backup(&list(&s.db)[0]).unwrap()), ["One", "Three", "Two"]);
    }

    /// The clock was ahead once: the days go on, and what was made then is neither the latest nor in the way.
    #[test]
    fn a_clock_that_was_ahead_stops_nothing() {
        let (s, _) = setup("backup-clock");
        for day in 1..=9 {
            s.make_album(&format!("Ahead {day}"));
            let made =
                TEST_TABLES.make_daily_on(&s.conn, &s.db, format!("2090-01-0{day}-120000")).unwrap().unwrap();
            // (Its date too is of that day.)
            File::open(&made.path)
                .unwrap()
                .set_modified(SystemTime::now() + Duration::from_secs(1 << 30))
                .unwrap();
        }
        let before = list(&s.db).len();
        s.make_album("Later");
        let made =
            TEST_TABLES.make_daily_on(&s.conn, &s.db, "2026-01-02-120000".into()).unwrap().expect("a backup");
        assert_eq!(TEST_TABLES.latest_good_backup(&s.db), Some(made));
        s.make_album("Later that day");
        assert_eq!(TEST_TABLES.make_daily_on(&s.conn, &s.db, "2026-01-02-180000".into()).unwrap(), None);
        // The same clock, behind for once: what there is isn't thrown away for the first of 1970.
        TEST_TABLES.make_daily_on(&s.conn, &s.db, "1970-01-01-000000".into()).unwrap().unwrap();
        assert_eq!(list(&s.db).len(), before + 2);
    }

    /// Whether a backup holds the album.
    fn is_in_a_backup(library: &Path, album: &str) -> bool {
        let holds = |b: &Backup| albums(&TEST_TABLES.open_backup(b).unwrap()).contains(&album.to_string());
        list(library).iter().any(holds)
    }

    fn put_date(backup: &Backup, days_ago: u64) {
        let date = SystemTime::now() - Duration::from_secs(days_ago * 24 * 3600);
        File::open(&backup.path).unwrap().set_modified(date).unwrap();
    }

    /// Back and forth, some work, and back and forth again: the work is in a backup, and only what is in
    /// none yet makes a new one.
    #[test]
    fn work_done_between_going_back_is_kept() {
        let (s, one) = setup("backup-work");
        let two = TEST_TABLES.make_daily_on(&s.conn, &s.db, "2026-01-02-120000".into()).unwrap().unwrap();
        s.make_album("Three");
        TEST_TABLES.restore_backup(&s.db, &one.name()).unwrap();
        let three = list(&s.db).remove(0);
        assert_eq!(three.why, Why::BeforeRestore);
        TEST_TABLES.restore_backup(&s.db, &three.name()).unwrap();
        assert_eq!(list(&s.db).len(), 3, "the library there was is the first backup");
        s.make_album("The day's work");
        for _ in 0..2 {
            TEST_TABLES.restore_backup(&s.db, &one.name()).unwrap();
            TEST_TABLES.restore_backup(&s.db, &two.name()).unwrap();
        }
        assert!(is_in_a_backup(&s.db, "The day's work"));
        assert_eq!(list(&s.db).len(), 4);
        // However much is tried after it, and a week later.
        for n in 0..6 {
            s.make_album(&format!("Tried {n}"));
            TEST_TABLES.restore_backup(&s.db, &one.name()).unwrap();
        }
        assert_eq!(list(&s.db).len(), 10);
        list(&s.db).iter().for_each(|b| put_date(b, 7));
        s.make_album("A week later");
        TEST_TABLES.restore_backup(&s.db, &one.name()).unwrap();
        assert_eq!(list(&s.db).len(), 11);
        // After a month a few are enough.
        list(&s.db).iter().for_each(|b| put_date(b, 31));
        s.make_album("A month later");
        TEST_TABLES.restore_backup(&s.db, &one.name()).unwrap();
        assert!(list(&s.db).len() < 8 && is_in_a_backup(&s.db, "A month later"));
    }

    /// The day's backup that is all there is of what the user went back from stays as long as one made for
    /// that; and the newest good one stays when those after it have been damaged.
    #[test]
    fn a_backup_that_is_needed_stays() {
        let (s, needed) = setup("backup-needed");
        TEST_TABLES.restore_backup(&s.db, &needed.name()).unwrap();
        let of_day = |d: u32| {
            s.make_album(&format!("Day {d}"));
            TEST_TABLES.make_daily_on(&s.conn, &s.db, format!("2026-01-{d:02}-120000")).unwrap().unwrap()
        };
        let other = of_day(2);
        put_date(&needed, 300);
        put_date(&other, 300);
        TEST_TABLES.restore_backup(&s.db, &needed.name()).unwrap();
        // (From the library as the first one holds it, to another.)
        TEST_TABLES.restore_backup(&s.db, &other.name()).unwrap();
        // They are of one month, of which the last is kept.
        for d in 3..=12 {
            // (A day's backup has its day's date.)
            put_date(&of_day(d), 300);
        }
        let has = |b: &Backup| list(&s.db).contains(b);
        assert!(has(&needed) && has(&other));
        put_date(&needed, 31);
        of_day(13);
        assert!(!has(&needed) && has(&other));

        // Those after the other one are damaged: it is the newest good one now, however old.
        list(&s.db).iter().filter(|b| **b != other).for_each(|b| spoil(&b.path, 4096));
        put_date(&other, 31);
        s.make_album("Now");
        TEST_TABLES.make_backup(&s.conn, &s.db, Why::BeforeRestore).unwrap();
        assert!(has(&other));
        assert_eq!(TEST_TABLES.latest_good_backup(&s.db), Some(other));
    }

    /// The user looks for the right one: each library there was is still there after the last, however
    /// quickly it goes.
    #[test]
    fn trying_several_keeps_the_library_there_was() {
        let (s, _) = setup("backup-try");
        for day in 2..=6 {
            s.make_album(&format!("Day {day}"));
            TEST_TABLES.make_daily_on(&s.conn, &s.db, format!("2026-01-0{day}-120000")).unwrap().unwrap();
        }
        s.make_album("Not in any");
        for day in 1..=6 {
            TEST_TABLES.restore_backup(&s.db, &format!("2026-01-0{day}-120000")).unwrap();
            s.make_album("In between");
        }
        let kept = list(&s.db).into_iter().filter(|b| b.why == Why::BeforeRestore);
        let holds =
            |b: &Backup| albums(&TEST_TABLES.open_backup(b).unwrap()).contains(&"Not in any".to_string());
        let kept: Vec<bool> = kept.map(|b| holds(&b)).collect();
        assert_eq!(kept, [false, false, false, false, false, true]);
    }

    /// Those who have the library open (the window, the scanner) see the one gone back to.
    #[test]
    fn back_to_a_backup_and_forth() {
        let (s, backup) = setup("backup-restore");
        let reading = TEST_TABLES.open_to_read(&s.db).unwrap();
        assert_eq!(albums(&reading), ["One", "Two"]);
        let done = TEST_TABLES.restore_backup(&s.db, &backup.name()).unwrap();
        assert!(!done.is_new_file && done.by.as_ref() == Some(&backup));
        assert_eq!((albums(&reading), albums(&s.conn)), (vec!["One".to_string()], vec!["One".to_string()]));
        // The library there was is kept, and is no "latest".
        let kept = list(&s.db).into_iter().find(|b| b.why == Why::BeforeRestore).unwrap();
        assert_eq!(
            (done.kept.as_ref(), TEST_TABLES.latest_good_backup(&s.db)),
            (Some(&kept.path), Some(backup))
        );
        // It can be written to as before, and gone forth to.
        s.make_album("Other");
        TEST_TABLES.restore_backup(&s.db, &kept.name()).unwrap();
        assert_eq!(
            (albums(&reading), s.albums_in_file()),
            (albums(&s.conn), vec!["One".into(), "Two".into()])
        );
    }

    /// Whatever can't be gone back to leaves everything as it is.
    #[test]
    fn a_backup_that_isnt_good_changes_nothing() {
        let (s, backup) = setup("backup-bad");
        let put = |name: &str, from: &dyn Fn(&Connection)| {
            let path = folder(&s.db).join(format!("{START}{name}.db"));
            std::fs::copy(&backup.path, &path).unwrap();
            from(&Connection::open(&path).unwrap());
            path
        };
        put("2026-02-02-000000", &|c| c.execute_batch("PRAGMA user_version = 99").unwrap());
        let spoilt = put("2026-02-03-000000", &|_| ());
        spoil(&spoilt, 4096);
        std::fs::write(folder(&s.db).join("library-2026-02-04-000000.db"), "").unwrap();
        std::fs::write(folder(&s.db).join("library-2026-02-05-000000.db"), "not a library").unwrap();
        let before = s.files();
        let error = |name: &str| TEST_TABLES.restore_backup(&s.db, name).unwrap_err();
        assert!(matches!(error("2026-02-02-000000"), Error::Newer(_)));
        for name in ["2026-02-03-000000", "2026-02-04-000000", "2026-02-05-000000"] {
            assert!(error(name).is_damage(), "{name}");
        }
        for name in ["", "../library", "2026-02-06-000000", "library-2026-02-02-000000.db"] {
            assert!(matches!(error(name), Error::NoSuch(_)), "{name}");
        }
        assert!(s.files() == before);
        // The newest good one is the one before those.
        assert_eq!(TEST_TABLES.restore_backup(&s.db, LATEST_GOOD).unwrap().by, Some(backup.clone()));
        std::fs::remove_file(&backup.path).unwrap();
        assert!(matches!(error(LATEST_GOOD), Error::NoneGood));
    }

    /// Damaged inside, damaged from the start, and gone: said, never an empty library instead; and the
    /// backup takes its place, with the damaged file kept as it was.
    #[test]
    fn a_damaged_library_gives_way_to_a_backup() {
        for (name, at, is_new_file) in [("inside", 4096, false), ("header", 0, true)] {
            let (s, backup) = setup(&format!("backup-damaged-{name}"));
            s.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            let Setup { d: _d, db, conn } = s;
            drop(conn);
            spoil(&db, at);
            let spoilt = std::fs::read(&db).unwrap();
            let is_seen = match TEST_TABLES.open(&db) {
                Ok(c) => check(&c).unwrap_err().is_damage(),
                Err(e) => is_damage(&e),
            };
            assert!(is_seen, "{name}");
            assert!(
                Connection::open(&db).is_ok_and(|c| TEST_TABLES.make_backup(&c, &db, Why::Daily).is_err())
            );
            assert_eq!(list(&db), [backup], "{name}: no backup of what is damaged");
            let done = TEST_TABLES.restore_backup(&db, LATEST_GOOD).unwrap();
            assert_eq!(done.is_new_file, is_new_file, "{name}");
            assert!(std::fs::read(done.kept.unwrap()).unwrap() == spoilt, "{name}");
            assert_eq!(albums(&TEST_TABLES.open(&db).unwrap()), ["One"], "{name}");
        }
    }

    /// What was beside the damaged file isn't taken for the new one's.
    #[test]
    fn a_new_file_has_nothing_of_the_old_one() {
        let (s, _) = setup("backup-wal");
        s.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        s.make_album("Three"); // only beside it
        let wal = std::fs::read(beside(&s.db, "-wal")).unwrap();
        assert!(!wal.is_empty());
        let Setup { d: _d, db, conn } = s;
        drop(conn);
        spoil(&db, 0);
        std::fs::write(beside(&db, "-wal"), &wal).unwrap();
        let done = TEST_TABLES.restore_backup(&db, LATEST_GOOD).unwrap();
        assert!(done.is_new_file && done.kept.is_some());
        assert_eq!(albums(&TEST_TABLES.open(&db).unwrap()), ["One"]);
    }

    #[test]
    fn a_library_that_is_gone_is_not_a_new_one() {
        let (s, _) = setup("backup-gone");
        let Setup { d: _d, db, conn } = s;
        drop(conn);
        for empty in [false, true] {
            std::fs::remove_file(&db).unwrap();
            if empty {
                std::fs::write(&db, "").unwrap();
            }
            assert!(is_damage(&TEST_TABLES.open(&db).unwrap_err()));
            assert_eq!(db.exists(), empty, "none was made");
            let done = TEST_TABLES.restore_backup(&db, LATEST_GOOD).unwrap();
            assert!(done.kept.is_none() && done.is_new_file);
            assert_eq!(albums(&TEST_TABLES.open(&db).unwrap()), ["One"]);
        }
        // An empty one, because the user wants it.
        spoil(&db, 0);
        let done = TEST_TABLES.start_empty(&db).unwrap();
        assert!(done.by.is_none() && done.kept.unwrap().exists());
        assert!(albums(&TEST_TABLES.open(&db).unwrap()).is_empty());
        assert_eq!(list(&db).len(), 1, "the backup is still there");
    }

    /// One from before an upgrade is brought up to date again; the backup itself stays as it was.
    #[test]
    fn back_to_an_older_library() {
        let (s, _) = setup("backup-old");
        let path = folder(&s.db).join("library-2026-03-01-000000-before-upgrade.db");
        let old = Connection::open(&path).unwrap();
        TEST_TABLES.upgrade_to(&old, 0, 1).unwrap();
        make_album(&old, "Trip");
        drop(old);
        let bytes = std::fs::read(&path).unwrap();
        TEST_TABLES.restore_backup(&s.db, "2026-03-01-000000-before-upgrade").unwrap();
        assert_eq!(albums(&s.conn), ["Trip"]);
        assert_eq!(TEST_TABLES.age(&s.conn).unwrap(), Age::Current);
        assert!(std::fs::read(&path).unwrap() == bytes);
    }

    #[test]
    fn only_files_with_its_names_are_backups() {
        let is = |name: &str| Backup::at(PathBuf::from(name)).map(|b| b.why);
        assert_eq!(is("/x/library-2026-12-25-141530.db"), Some(Why::Daily));
        assert_eq!(is("/x/library-2026-12-25-141530-before-upgrade.db"), Some(Why::BeforeUpgrade));
        for other in [
            "library.db",
            "library-2026-12-25-141530-12.part",
            "library-mine.db",
            "library-2026-1å-25-141530.db",
        ] {
            assert_eq!(is(other), None, "{other}");
        }
    }

    /// Made while others read and write the library: whole, private, and what was in it then.
    #[test]
    fn a_backup_of_a_library_in_use() {
        let d = TempDir::new("backup-in-use");
        let db = d.path().join("app/library.db");
        let conn = TEST_TABLES.open(&db).unwrap();
        make_album(&conn, "Trip");
        let other = TEST_TABLES.open(&db).unwrap();
        let reading = other.unchecked_transaction().unwrap();
        let _: i64 = reading.query_row("SELECT COUNT(*) FROM albums", [], |r| r.get(0)).unwrap();
        let path = TEST_TABLES.make_backup(&conn, &db, Why::Daily).unwrap().path;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "nothing beside it");
        let copy = Connection::open(&path).unwrap();
        let name: String = copy.query_row("SELECT name FROM albums", [], |r| r.get(0)).unwrap();
        assert_eq!(name, "Trip");
        assert_eq!(list(&db).len(), 1);
    }

    /// Those of a program that was stopped, with what SQLite had beside them; not what another writes now.
    #[test]
    fn parts_left_over_go() {
        let (s, _) = setup("backup-parts");
        let long_ago = SystemTime::now() - Duration::from_secs(7200);
        let put = |name: &str, is_old: bool| {
            let path = folder(&s.db).join(name);
            std::fs::write(&path, "x").unwrap();
            if is_old {
                File::open(&path).unwrap().set_modified(long_ago).unwrap();
            }
            path
        };
        let part = "library-2026-01-01-120000-1-0.part";
        let old = ["", "-journal", "-wal", "-shm"].map(|end| put(&format!("{part}{end}"), true));
        let stay = [put("library-2026-01-01-120000-2-0.part-journal", false), put("mine.part-journal", true)];
        TEST_TABLES.make_backup(&s.conn, &s.db, Why::Daily).unwrap();
        assert!(old.iter().all(|p| !p.exists()) && stay.iter().all(|p| p.exists()));
        // Its own, when it can't go on.
        let own = ["", "-journal"].map(|end| put(&format!("own.part{end}"), false));
        remove_part(&own[0]);
        assert!(own.iter().all(|p| !p.exists()));
    }

    /// A full disk: an error, and nothing left that could be taken for a backup.
    #[test]
    fn a_backup_that_doesnt_fit_leaves_nothing() {
        crate::testing::with_room_for(
            300_000,
            "backup::tests::a_backup_that_doesnt_fit_leaves_nothing",
            || {
                let d = TempDir::new("backup-full");
                let db = d.path().join("library.db");
                let conn = TEST_TABLES.open(&db).unwrap();
                // (Each file is small enough: the library's own, and what is beside it.)
                conn.execute_batch("PRAGMA temp_store = MEMORY").unwrap();
                let memory = Connection::open_in_memory().unwrap();
                memory
                    .execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (randomblob(2000000))")
                    .unwrap();
                assert!(TEST_TABLES.make_backup(&memory, &db, Why::Daily).is_err());
                assert_eq!(
                    std::fs::read_dir(folder(&db)).unwrap().count(),
                    0,
                    "nor what SQLite had beside it"
                );
                TEST_TABLES.make_backup(&conn, &db, Why::Daily).unwrap();
            },
        );
    }
}
