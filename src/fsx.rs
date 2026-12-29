//! Files, handled with care: a file's name as text, moving and copying
//! without ever writing over another file, and replacing a file in one step.
//!
//! The rule for the user's files: a file is removed only when all of its contents are proved to be on the
//! disk somewhere else, and a file that is only half written has a hidden name. If the program or the
//! computer stops in the middle, there may be a file too many (a hidden `.<command>-….part`, or the original
//! beside its copy), but never one too few. (On a disk that can neither rename safely nor make links, the
//! name is there before all of the file: see `copy_then_remove`.)

use std::collections::BTreeSet;
use std::ffi::CStr;
use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// What each system has a way of its own for:
/// - `rename_no_replace`: a [`NewName`].
/// - `UNSUPPORTED`: the errors that say that a file system can't do something at all.
/// - `sync`: all of a file onto the disk.
/// - `forget_in_memory`: has a file read from the disk again, not from the system's memory, if that can be asked for.
/// - `is_running`: whether there is a process with this number.
/// - `attribute_names` (each ends with a zero byte), `attribute`, `set_attribute`: the extended attributes of an open
///   file. `is_copied`: whether one goes with a copy.
#[cfg_attr(target_os = "linux", path = "fsx/linux.rs")]
#[cfg_attr(target_os = "macos", path = "fsx/mac.rs")]
mod system;

pub use system::sync;

/// The file's name, as text ("" for none).
pub fn name_of(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The first bytes of a file, at most `N`. None if it isn't an ordinary file: opening a pipe, for example,
/// could wait for ever for somebody to write to it.
pub fn first_bytes<const N: usize>(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    // (With O_NONBLOCK this doesn't wait even if the file has become a pipe since the check above.)
    let file = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
    let mut head = vec![];
    file.take(N as u64).read_to_end(&mut head).ok()?;
    Some(head)
}

fn already_exists_error(to: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, t!("files.there_already", name = name_of(to)))
}

/// Locks the mutex, also if another thread panicked while it had the lock.
pub fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the file's name ends with one of `endings` ("wav", without the dot), in small or capital letters.
/// Always false for a hidden file: `._Kick.wav`, for example, is a file that macOS puts beside `Kick.wav`.
pub fn has_ending(path: &Path, endings: &[&str]) -> bool {
    let is_hidden = path.file_name().is_none_or(|name| name.as_bytes().starts_with(b"."));
    !is_hidden
        && path
            .extension()
            .is_some_and(|file_ending| endings.iter().any(|ending| file_ending.eq_ignore_ascii_case(ending)))
}

/// The file's name without the ending: "Kick" for `Kick.wav`.
pub fn stem_of(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

/// Whether something has this name: a file, a folder, or a link, even one that leads nowhere.
pub fn name_taken(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

static FILE_CHANGES: Mutex<()> = Mutex::new(());

/// Waits until no other thread is changing the user's files, and keeps the others out until the guard is
/// dropped. Hold it while you change, move or remove one of the user's files, so that the program does one of
/// these at a time. Else a picture that is renamed while it is being turned would be there twice: also under
/// its old name.
pub fn lock_file_changes() -> MutexGuard<'static, ()> {
    lock_mutex(&FILE_CHANGES)
}

/// How a move ended.
#[derive(Debug)]
#[must_use]
pub enum Moved {
    /// The file is in its new place only.
    Whole,
    /// The file is in its new place, but the original is still there too. It couldn't be removed, for example
    /// from a write-protected card, or the two weren't proved to be the same.
    OriginalStays(io::Error),
}

/// Moves `from` to `to`. The file is renamed, or if `to` is on another disk: copied, compared, and then the
/// original is removed. If there is a file at `to` already, this gives an error. After any error everything
/// is as before.
///
/// This calls [`lock_file_changes`] itself: a caller that has that lock already would wait for ever.
pub fn move_file(from: &Path, to: &Path) -> io::Result<Moved> {
    let _changes_lock = lock_file_changes();
    if would_lead_elsewhere(from, to) {
        return Err(io::Error::other(t!("files.relative_link", name = name_of(from))));
    }
    for move_way in MOVE_WAYS {
        match move_way(from, to) {
            Ok(moved) => return Ok(moved),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(already_exists_error(to)),
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices || is_unsupported(&e) => {}
            Err(e) => return Err(e),
        }
    }
    copy_new(from, to)?;
    Ok(match remove_if_proved_same(from, to) {
        Ok(()) => Moved::Whole,
        Err(e) => Moved::OriginalStays(e),
    })
}

/// The ways to move a file without copying it, the best first. (`RENAME_WAYS` won't do for the user's files:
/// they don't tell if the old name couldn't be removed, and the last one removes the original without
/// comparing it with the copy.)
const MOVE_WAYS: [fn(&Path, &Path) -> io::Result<Moved>; 2] = [
    |from, to| system::rename_no_replace(from, to).map(|()| Moved::Whole),
    |from, to| {
        fs::hard_link(from, to)?;
        Ok(fs::remove_file(from).map_or_else(Moved::OriginalStays, |()| Moved::Whole))
    },
];

/// Removes `file`, but only after proving that another file, `kept_path`, has the same contents and is on the
/// disk. After an error `file` is still there. This calls [`lock_file_changes`] itself, as [`move_file`]
/// does.
pub fn remove_duplicate(file: &Path, kept_path: &Path) -> io::Result<()> {
    let _changes_lock = lock_file_changes();
    remove_if_proved_same(file, kept_path)
}

fn remove_if_proved_same(file: &Path, kept_path: &Path) -> io::Result<()> {
    let before = fs::metadata(file)?;
    let kept_file = File::open(kept_path)?;
    if is_same_file(&before, &kept_file.metadata()?) {
        return Err(io::Error::other(t!("files.same_file")));
    }
    sync(&kept_file)?;
    sync_folder_of(kept_path)?;
    // What is compared should come from the disk, and not from the system's memory.
    system::avoid_memory(&kept_file);
    if !have_same_contents(File::open(file)?, kept_file)? || !is_unchanged(&before, &fs::metadata(file)?) {
        return Err(io::Error::other(t!("files.not_the_same", name = name_of(file))));
    }
    fs::remove_file(file)
}

/// Whether both are one file on the disk (under two names, or through a link).
fn is_same_file(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Whether this is still the same file on the disk, with the same size and date, so that its contents haven't
/// changed.
fn is_unchanged(before: &Metadata, now: &Metadata) -> bool {
    is_same_file(before, now)
        && (before.len(), before.mtime(), before.mtime_nsec()) == (now.len(), now.mtime(), now.mtime_nsec())
}

/// Whether two files hold the same bytes, every one of them compared.
pub fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    have_same_contents(File::open(a)?, File::open(b)?)
}

fn have_same_contents(a: File, b: File) -> io::Result<bool> {
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    const CHUNK_BYTES: u64 = 1024 * 1024;
    let (mut a, mut b) = (BufReader::new(a), BufReader::new(b));
    let (mut x, mut y) = (vec![], vec![]);
    loop {
        x.clear();
        y.clear();
        a.by_ref().take(CHUNK_BYTES).read_to_end(&mut x)?;
        b.by_ref().take(CHUNK_BYTES).read_to_end(&mut y)?;
        if x != y {
            return Ok(false);
        }
        if x.is_empty() {
            return Ok(true);
        }
    }
}

/// Whether `from` is a link that would lead to another file, or nowhere, if it were moved to `to`. That can
/// happen when the link has a relative path, such as "../a.jpg".
fn would_lead_elsewhere(from: &Path, to: &Path) -> bool {
    let Ok(target) = fs::read_link(from) else { return false };
    let Ok(leads_to) = from.canonicalize() else { return false };
    let folder = to.parent().unwrap_or(Path::new(""));
    folder.join(target).canonicalize().map_or(true, |new_target| new_target != leads_to)
}

/// Copies `from` to `to`, with its date, permissions and extended attributes, and makes sure that the copy is
/// on the disk. If there is a file at `to` already, this gives an error. The copy gets its name when all of
/// it is written.
pub fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    if name_taken(to) {
        return Err(already_exists_error(to));
    }
    let meta = fs::metadata(from)?;
    if !meta.is_file() {
        return Err(io::Error::other(t!("error.not_a_file", name = from.display())));
    }
    let mut source = File::open(from)?;
    let mut part = Part::create_beside(to)?;
    io::copy(&mut source, &mut part.file)?;
    copy_attributes(&source, &part.file);
    // (Some disks, such as those with FAT, can't store permissions. They get the file all the same.)
    let _ = part.file.set_permissions(meta.permissions());
    if let Ok(modified) = meta.modified() {
        let _ = part.file.set_times(fs::FileTimes::new().set_modified(modified));
    }
    part.give_real_name(to)
}

/// Writes a new file, and makes sure that it is on the disk. If there is a file at `to` already, this gives
/// an error. The file gets its name when all of it is written.
pub fn write_new(to: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut part = Part::create_beside(to)?;
    part.file.write_all(bytes)?;
    part.give_real_name(to)
}

/// Replaces the contents of the file with `bytes` in one step: they are written to a new file beside it,
/// which is then renamed over it. So if this is interrupted, the old file is still whole. The new file gets
/// the permissions and extended attributes of the old one. If there was no file, one is made with the usual
/// permissions.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace_file(path, bytes, None, None)
}

/// Like [`write_atomic`], but the file gets the permissions `mode`.
pub fn write_atomic_with_mode(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    replace_file(path, bytes, Some(mode), None)
}

/// Like [`write_atomic`], for contents that were made from the old ones. `meta_when_read` is the file's
/// metadata from when it was read. If the file has been moved, or changed by another program, since then,
/// this gives an error and writes nothing.
pub fn write_if_unchanged(path: &Path, bytes: &[u8], meta_when_read: &Metadata) -> io::Result<()> {
    replace_file(path, bytes, None, Some(meta_when_read))
}

fn replace_file(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    meta_when_read: Option<&Metadata>,
) -> io::Result<()> {
    // If `path` is a link, the file that it leads to is replaced, and not the link.
    let path = &match fs::canonicalize(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && !path.is_symlink() => path.to_path_buf(),
        real => real?,
    };
    use std::os::unix::fs::PermissionsExt;
    let mut part = Part::create_beside(path)?;
    if let Ok(old) = File::open(path) {
        copy_attributes(&old, &part.file);
    }
    match mode {
        Some(mode) => part.file.set_permissions(fs::Permissions::from_mode(mode))?,
        None => {
            if let Ok(old) = fs::metadata(path) {
                part.file.set_permissions(old.permissions())?;
            }
        }
    }
    part.file.write_all(bytes)?;
    sync(&part.file)?;
    if let Some(read) = meta_when_read
        && !fs::metadata(path).is_ok_and(|current_meta| is_unchanged(read, &current_meta))
    {
        return Err(io::Error::other(t!("files.changed_meanwhile")));
    }
    fs::rename(&part.path, path)?;
    part.has_real_name = true;
    Ok(())
}

/// Makes the folder, and those above it that are missing, and makes sure that they are on the disk.
pub fn make_folder(dir: &Path) -> io::Result<()> {
    let missing: Vec<&Path> = dir.ancestors().take_while(|folder| !folder.exists()).collect();
    fs::create_dir_all(dir)?;
    missing.into_iter().rev().try_for_each(sync_folder_of)
}

/// How long an unfinished file or folder is left alone, even if the program that made it isn't running any
/// more.
const KEEP_PART_SECS: i64 = 24 * 3600;

/// How the hidden name of an unfinished file ends, and that of an unfinished folder.
const PART_ENDING: &str = ".part";
const UNFINISHED_ENDING: &str = ".unpacking";

/// A hidden name that this process hasn't used before.
fn hidden_name(ending: &str) -> String {
    static NAME_COUNT: AtomicUsize = AtomicUsize::new(0);
    let number = NAME_COUNT.fetch_add(1, Ordering::Relaxed);
    format!(".{}-{}-{number}{ending}", crate::app().command, std::process::id())
}

/// A hidden folder to put files in until all of them are there. Then rename it with [`rename_new`]. If it
/// still has its hidden name when this is dropped, it is removed.
pub struct Unfinished(PathBuf);

impl Unfinished {
    pub fn in_folder(dir: &Path) -> io::Result<Unfinished> {
        make_folder(dir)?;
        remove_left_overs_once(dir);
        let folder = Unfinished(dir.join(hidden_name(UNFINISHED_ENDING)));
        fs::create_dir(&folder.0)?;
        Ok(folder)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Removes what this program left behind if it was stopped in the middle: a hidden file with a name such as
/// [`Part`] gives, or a hidden folder with one such as [`Unfinished`] gives. It must be untouched for a day,
/// and the process that made it must have ended. Anything else is left alone. (No file of the user's is lost
/// by this: the original is removed only after the copy has got its real name.)
pub fn remove_if_left_over(path: &Path) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64);
    remove_if_left_over_at(path, now);
}

fn remove_if_left_over_at(path: &Path, now: i64) {
    let name = name_of(path);
    // (The name is checked before the disk is asked about the file, because this is called for every hidden
    // file in the user's folders.)
    let Some(process_id) = process_id_of(&name) else { return };
    let Ok(meta) = path.symlink_metadata() else { return };
    let is_expected_kind = if name.ends_with(PART_ENDING) { meta.is_file() } else { meta.is_dir() };
    // (`ctime` is when the system last touched the file. Its date won't do: a copy gets the date of the
    // original. If another program has got the same process number since, the file just stays a while
    // longer.)
    let is_old = meta.ctime() < now - KEEP_PART_SECS;
    let is_in_use = system::is_running(process_id);
    if is_expected_kind && is_old && !is_in_use {
        let _ = if meta.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    }
}

/// The number of the process that gave a file or folder this hidden name. None if the name isn't one that
/// this program gives, or gave under one of its old names.
fn process_id_of(name: &str) -> Option<u32> {
    let app = crate::app();
    let after_dot = name.strip_prefix('.')?;
    let numbers_and_ending = std::iter::once(&app.command)
        .chain(app.old_commands)
        .find_map(|command| after_dot.strip_prefix(command)?.strip_prefix('-'))?;
    let numbers = numbers_and_ending
        .strip_suffix(PART_ENDING)
        .or_else(|| numbers_and_ending.strip_suffix(UNFINISHED_ENDING))?;
    let (process_id, count) = numbers.split_once('-')?;
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    (is_number(process_id) && is_number(count)).then(|| process_id.parse().ok())?
}

/// Removes what was left over in `dir`, but only at the first call for each folder.
fn remove_left_overs_once(dir: &Path) {
    static TIDIED_FOLDERS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    if lock_mutex(&TIDIED_FOLDERS).insert(dir.to_path_buf()) {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.for_each(|entry| remove_if_left_over(&entry.path()));
    }
}

/// A file that is being written. Until it is finished it has a hidden name, in the folder where it is to be.
/// If it hasn't got its real name when this is dropped, it is removed.
struct Part {
    path: PathBuf,
    file: File,
    has_real_name: bool,
}

impl Part {
    fn create_beside(to: &Path) -> io::Result<Part> {
        remove_left_overs_once(
            to.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new(".")),
        );
        loop {
            let path = to.with_file_name(hidden_name(PART_ENDING));
            match File::options().read(true).write(true).create_new(true).open(&path) {
                Ok(file) => return Ok(Part { path, file, has_real_name: false }),
                // An earlier process that had the same number was stopped and left this. Try the next name.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Makes sure that the file is on the disk, and then gives it its real name, if nothing else has that.
    fn give_real_name(mut self, to: &Path) -> io::Result<()> {
        sync(&self.file)?;
        rename_new(&self.path, to)?;
        self.has_real_name = true;
        let _ = sync_folder_of(to); // (Before an original is removed, this is done again and checked.)
        Ok(())
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        if !self.has_real_name {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A way to rename `from` to `to`, unless something has that name. No file is ever replaced, not even one
/// that gets the name at that very moment.
type RenameWay = fn(from: &Path, to: &Path) -> io::Result<()>;

/// The ways to rename, the best first. The second is only for folders, and the last two only for files. Some
/// file systems, such as those on a network, can't do the first, and some can't make links either.
const RENAME_WAYS: [RenameWay; 4] =
    [system::rename_no_replace, rename_folder, link_then_remove, copy_then_remove];

/// Renames `from` to `to`, unless something has that name.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    rename_by_ways(&RENAME_WAYS, from, to)
}

fn rename_by_ways(rename_ways: &[RenameWay], from: &Path, to: &Path) -> io::Result<()> {
    let mut result = Err(io::ErrorKind::Unsupported.into());
    for rename_way in rename_ways {
        result = rename_way(from, to);
        match &result {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(already_exists_error(to)),
            Err(e) if is_unsupported(e) => {}
            _ => return result,
        }
    }
    result
}

/// Whether the error says that the file system can't do this at all. (EPERM is what `link` gives if it has no
/// links.)
fn is_unsupported(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|n| system::UNSUPPORTED.contains(&n))
}

/// Renames a folder. The ways for files don't work for it. (If something else gets the name just after the
/// check, nothing is lost: the system lets a folder replace only an empty folder.)
fn rename_folder(from: &Path, to: &Path) -> io::Result<()> {
    if name_taken(to) {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    if !from.symlink_metadata()?.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
    }
    fs::rename(from, to)
}

fn link_then_remove(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    // (If this fails, the file has its new name all the same, and the old one too.)
    let _ = fs::remove_file(from);
    Ok(())
}

/// Makes the file `to`, which fails if there is one, and copies the contents into it. (Making an empty file
/// first and then renaming over it wouldn't be safe: another program may have put its own file there in
/// between.) With this way, and no other, the new name is there before all of the file is.
fn copy_then_remove(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = File::open(from)?;
    let mut new_file = File::options().write(true).create_new(true).open(to)?;
    let result = (|| {
        io::copy(&mut source, &mut new_file)?;
        copy_attributes(&source, &new_file);
        let meta = source.metadata()?;
        let _ = new_file.set_permissions(meta.permissions());
        if let Ok(modified) = meta.modified() {
            let _ = new_file.set_times(fs::FileTimes::new().set_modified(modified));
        }
        sync(&new_file)
    })();
    match result {
        Ok(()) => {
            let _ = fs::remove_file(from);
        }
        Err(_) if is_file_at(&new_file, to) => {
            let _ = fs::remove_file(to);
        }
        Err(_) => {}
    }
    result
}

/// Whether `path` is still the name of the open `file`.
fn is_file_at(file: &File, path: &Path) -> bool {
    matches!((file.metadata(), path.symlink_metadata()), (Ok(a), Ok(b)) if is_same_file(&a, &b))
}

/// Makes sure that the folder that `path` is in is on the disk, with the names of what is in it.
fn sync_folder_of(path: &Path) -> io::Result<()> {
    let dir = path.parent().filter(|folder| !folder.as_os_str().is_empty()).unwrap_or(Path::new("."));
    match sync(&File::open(dir)?) {
        // Some file systems can't do this for folders.
        Err(e) if is_unsupported(&e) && e.raw_os_error() != Some(libc::EPERM) => Ok(()),
        result => result,
    }
}

/// Copies the extended attributes that the user and programs have put on a file, such as tags, or where a
/// download came from. If the other disk can't store them, they are left out without an error.
fn copy_attributes(from: &File, to: &File) {
    let Some(names) = system::attribute_names(from) else { return };
    for name in names
        .split_inclusive(|byte| *byte == 0)
        .filter_map(|name_bytes| CStr::from_bytes_with_nul(name_bytes).ok())
    {
        if let Some(value) = system::attribute(from, name).filter(|_| system::is_copied(name)) {
            system::set_attribute(to, name, &value);
        }
    }
}

/// Makes `call` twice: first to ask how large the answer is, and then to read it.
fn read_sized(call: impl Fn(*mut libc::c_void, usize) -> isize) -> Option<Vec<u8>> {
    let size = usize::try_from(call(std::ptr::null_mut(), 0)).ok()?;
    let mut data = vec![0u8; size];
    let read_size = usize::try_from(call(data.as_mut_ptr().cast(), size)).ok()?;
    data.truncate(read_size);
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn moves_and_copies_never_over_a_file() {
        let temp_dir = TempDir::new("fsx");
        let (a, b, c) = (temp_dir.path().join("a"), temp_dir.path().join("b"), temp_dir.path().join("c"));
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        assert_eq!(move_file(&a, &b).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(copy_new(&a, &b).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&b).unwrap(), "b");
        copy_new(&a, &c).unwrap();
        assert_eq!(fs::read_to_string(&c).unwrap(), "a");
        fs::remove_file(&c).unwrap();
        assert!(matches!(move_file(&a, &c), Ok(Moved::Whole)));
        assert!(!a.exists());
        assert_eq!(fs::read_to_string(&c).unwrap(), "a");
    }

    fn unsupported(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EINVAL))
    }

    /// Many threads want the same name at the same time, on each kind of file system. One gets it, with all
    /// of its file, and the others get an error.
    #[test]
    fn one_name_is_given_once() {
        let rename_ways: [&[RenameWay]; 5] = [
            &RENAME_WAYS,
            &[unsupported, link_then_remove, copy_then_remove],
            &[unsupported, |_, _| Err(io::Error::from_raw_os_error(libc::EPERM)), copy_then_remove],
            &[link_then_remove],
            &[copy_then_remove],
        ];
        for (way_number, rename_ways) in rename_ways.into_iter().enumerate() {
            let temp_dir = TempDir::new("fsx-one-name");
            for round in 0..40 {
                let to = temp_dir.path().join(format!("{round}.png"));
                let barrier = std::sync::Barrier::new(16);
                let write = |i: u8| {
                    let mut part = Part::create_beside(&to).unwrap();
                    part.file.write_all(&[i; 5000]).unwrap();
                    barrier.wait();
                    part.has_real_name = rename_by_ways(rename_ways, &part.path, &to)
                        .inspect_err(|e| assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{e}"))
                        .is_ok();
                    part.has_real_name.then_some(i)
                };
                let winners: Vec<u8> = std::thread::scope(|scope| {
                    let write = &write;
                    let threads: Vec<_> = (0..16).map(|i| scope.spawn(move || write(i))).collect();
                    threads.into_iter().filter_map(|thread| thread.join().unwrap()).collect()
                });
                assert_eq!(winners.len(), 1, "way {way_number}: {winners:?}");
                assert!(fs::read(&to).unwrap() == [winners[0]; 5000], "way {way_number}");
            }
            assert_eq!(
                fs::read_dir(temp_dir.path()).unwrap().count(),
                40,
                "way {way_number}: no part is left"
            );
        }
    }

    /// Where a folder can't be renamed the best way, it still gets a name that is free, and only that.
    #[test]
    fn a_folder_gets_a_free_name() {
        let temp_dir = TempDir::new("fsx-folder");
        let path_to = |name: &str| temp_dir.path().join(name);
        for name in ["a", "b"] {
            fs::create_dir(path_to(name)).unwrap();
            fs::write(path_to(name).join(name), name).unwrap();
        }
        let rename_ways: &[RenameWay] = &[unsupported, rename_folder, link_then_remove, copy_then_remove];
        let taken = rename_by_ways(rename_ways, &path_to("a"), &path_to("b")).unwrap_err();
        assert_eq!(taken.kind(), io::ErrorKind::AlreadyExists);
        rename_by_ways(rename_ways, &path_to("a"), &path_to("c")).unwrap();
        assert!(path_to("c/a").is_file() && path_to("b/b").is_file() && !path_to("a").exists());
    }

    /// No way of renaming replaces a link, and a copy that doesn't fit on the disk leaves nothing behind.
    #[test]
    fn a_copy_that_fails_leaves_the_name_free() {
        crate::testing::run_with_file_size_limit(
            20_000,
            "fsx::tests::a_copy_that_fails_leaves_the_name_free",
            || {
                let temp_dir = TempDir::new("fsx-fails");
                let (from, to, link) =
                    (temp_dir.path().join("a"), temp_dir.path().join("b"), temp_dir.path().join("c"));
                let sparse = File::create(&from).unwrap();
                sparse.set_len(20_000).unwrap();
                std::os::unix::fs::symlink(&to, &link).unwrap();
                for rename_way in RENAME_WAYS {
                    assert_eq!(rename_way(&from, &link).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
                }
                assert!(!to.exists());
                // From now on no file may be as long as that one.
                let limit = libc::rlimit { rlim_cur: 10_000, rlim_max: 20_000 };
                // SAFETY: a plain call.
                assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
                assert!(copy_then_remove(&from, &to).is_err());
                assert!(name_taken(&from));
                assert!(!name_taken(&to));
            },
        );
    }

    /// Where the system can't rename safely, the file gets its new name as a link, and then the old name is
    /// removed.
    #[test]
    fn a_file_is_moved_by_a_link() {
        let temp_dir = TempDir::new("fsx-by-link");
        let (a, b) = (temp_dir.path().join("a"), temp_dir.path().join("b"));
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        assert_eq!(MOVE_WAYS[1](&a, &b).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!((fs::read(&a).unwrap(), fs::read(&b).unwrap()), (b"a".to_vec(), b"b".to_vec()));
        fs::remove_file(&b).unwrap();
        assert!(matches!(MOVE_WAYS[1](&a, &b), Ok(Moved::Whole)));
        assert!(!a.exists() && fs::read(&b).unwrap() == b"a");
    }

    #[test]
    fn write_atomic_keeps_or_sets_permissions() {
        let temp_dir = TempDir::new("fsx-write");
        let path = temp_dir.path().join("x.txt");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
        write_atomic_with_mode(&path, b"newer", 0o600).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(temp_dir.path()).unwrap().count(), 1, "no temporary file left");
    }

    /// The files in a folder, hidden ones too.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            fs::read_dir(dir).unwrap().flatten().map(|entry| name_of(&entry.path())).collect();
        names.sort();
        names
    }

    /// To another disk: the whole file, with its date, permissions and extended attributes.
    #[test]
    fn a_move_to_another_disk_keeps_everything() {
        let temp_dir = TempDir::new("fsx-disk");
        let Some(other_disk) = TempDir::on_another_disk("fsx-disk") else { return };
        let (a, b) = (temp_dir.path().join("a.jpg"), other_disk.path().join("a.jpg"));
        let bytes: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&a, &bytes).unwrap();
        let date = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_436_000_000);
        File::options().write(true).open(&a).unwrap().set_modified(date).unwrap();
        // (This must come before the file is write-protected.)
        let has_tags =
            set_attribute(&a, c"user.xdg.tags", b"boat") && set_attribute(other_disk.path(), c"user.x", b"1");
        if !has_tags {
            eprintln!("no extended attributes here: not checked");
        }
        fs::set_permissions(&a, fs::Permissions::from_mode(0o440)).unwrap();
        assert!(matches!(move_file(&a, &b), Ok(Moved::Whole)));
        assert!(!a.exists());
        assert!(fs::read(&b).unwrap() == bytes);
        let meta = fs::metadata(&b).unwrap();
        assert_eq!(meta.modified().unwrap(), date);
        assert_eq!(meta.permissions().mode() & 0o777, 0o440);
        if has_tags {
            assert_eq!(attribute(&b, c"user.xdg.tags").as_deref(), Some(&b"boat"[..]));
        }
        assert_eq!(names_in(other_disk.path()), ["a.jpg"], "no part left");
    }

    /// The user's files are changed one at a time: a move waits until another change, such as turning a
    /// picture, is done.
    #[test]
    fn a_move_waits_its_turn() {
        let temp_dir = TempDir::new("fsx-turn");
        let (a, b) = (temp_dir.path().join("a"), temp_dir.path().join("b"));
        fs::write(&a, "a").unwrap();
        let turning = lock_file_changes();
        let (from, to) = (a.clone(), b.clone());
        let moving = std::thread::spawn(move || move_file(&from, &to));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(a.exists() && !b.exists(), "moved in the middle of another change");
        drop(turning);
        assert!(matches!(moving.join().unwrap(), Ok(Moved::Whole)));
        assert!(b.exists());
    }

    /// If the original can't be removed, as on a write-protected card, the copy is there, and the result says
    /// that the original stays.
    #[test]
    fn a_move_from_a_protected_folder_says_the_original_stays() {
        let temp_dir = TempDir::new("fsx-card");
        let Some(other_disk) = TempDir::on_another_disk("fsx-card") else { return };
        let card = other_disk.path().join("card");
        fs::create_dir(&card).unwrap();
        fs::write(card.join("a.jpg"), "a").unwrap();
        fs::set_permissions(&card, fs::Permissions::from_mode(0o555)).unwrap();
        if File::create(card.join("root-may-write")).is_ok() {
            return; // run by root: nothing is protected
        }
        let to = temp_dir.path().join("a.jpg");
        let moved = move_file(&card.join("a.jpg"), &to);
        fs::set_permissions(&card, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(moved, Ok(Moved::OriginalStays(_))), "{moved:?}");
        assert!(card.join("a.jpg").exists() && to.exists());
    }

    #[test]
    fn a_file_is_removed_only_when_another_holds_all_of_it() {
        let temp_dir = TempDir::new("fsx-duplicate");
        let (a, b, link) =
            (temp_dir.path().join("a"), temp_dir.path().join("b"), temp_dir.path().join("link"));
        // Alike at both ends and in size, not in the middle.
        let mut bytes = vec![7u8; 2_500_000];
        fs::write(&a, &bytes).unwrap();
        bytes[1_200_000] = 8;
        fs::write(&b, &bytes).unwrap();
        assert!(remove_duplicate(&a, &b).is_err());
        assert!(a.exists());
        // Itself, under its own name, through a link, and under a second name.
        std::os::unix::fs::symlink(&a, &link).unwrap();
        fs::hard_link(&a, temp_dir.path().join("second")).unwrap();
        for same in ["a", "link", "second"] {
            assert!(remove_duplicate(&a, &temp_dir.path().join(same)).is_err(), "{same}");
            assert!(a.exists(), "{same}");
        }
        assert!(remove_duplicate(&a, &temp_dir.path().join("nowhere")).is_err());
        fs::copy(&a, temp_dir.path().join("copy")).unwrap();
        remove_duplicate(&a, &temp_dir.path().join("copy")).unwrap();
        assert!(!a.exists());
    }

    /// A copy that fails halfway, as on a full disk, leaves nothing behind. (The limit on file sizes goes for
    /// a whole process, so the test starts itself again in new ones.)
    #[test]
    fn a_failed_copy_leaves_nothing() {
        let temp_dir = TempDir::new("fsx-fail");
        let (a, b) = (temp_dir.path().join("a"), temp_dir.path().join("b"));
        if let Some(limit) = std::env::var_os("TIPH_TEST_LIMIT") {
            fs::write(&a, vec![7; 900_000]).unwrap();
            let bytes: libc::rlim_t = limit.to_str().unwrap().parse().unwrap();
            let limit = libc::rlimit { rlim_cur: bytes, rlim_max: bytes };
            // SAFETY: two plain calls; writing too much is then an error, not a signal.
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
            }
            let has_room = bytes >= 900_000;
            assert_eq!(copy_new(&a, &b).is_ok(), has_room);
            assert_eq!(
                names_in(temp_dir.path()).len(),
                if has_room { 2 } else { 1 },
                "{:?}",
                names_in(temp_dir.path())
            );
            assert_eq!(write_new(&temp_dir.path().join("c"), &[7; 900_000]).is_ok(), has_room);
            assert_eq!(
                names_in(temp_dir.path()).len(),
                if has_room { 3 } else { 1 },
                "{:?}",
                names_in(temp_dir.path())
            );
            return;
        }
        for limit in [900_000, 899_999, 450_000, 1] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "fsx::tests::a_failed_copy_leaves_nothing"])
                .env("TIPH_TEST_LIMIT", limit.to_string())
                .output()
                .unwrap();
            assert!(output.status.success(), "{limit}: {}", String::from_utf8_lossy(&output.stdout));
        }
        // Reading a folder fails, once it is open.
        assert!(copy_new(temp_dir.path(), &temp_dir.path().join("x")).is_err());
        assert!(write_new(&temp_dir.path().join("no/folder"), b"x").is_err());
        assert!(names_in(temp_dir.path()).is_empty());
    }

    /// Only what a stopped program left is removed, and only after a day.
    #[test]
    fn what_is_left_over_is_removed() {
        let temp_dir = TempDir::new("fsx-left-over");
        // (No process has so high a number.)
        let left_files = [".tiph-4999999-3.part", ".old-tiph-4999999-3.part"];
        let left_folder = ".tiph-4999999-3.unpacking";
        let ours = format!(".tiph-{}-900000.part", std::process::id());
        let other_names = [
            ours.as_str(),
            ".tiph-4999999-3.part.jpg",
            ".tiph-4999999-.part",
            ".tiph-x-3.part",
            ".tiph-4999999.part",
            ".tiph-4999999-4.unpacking",
            ".other-4999999-3.part",
            "tiph-4999999-3.part",
            "a.jpg",
        ];
        let other_folder = ".tiph-4999999-4.part";
        for folder in [left_folder, other_folder] {
            fs::create_dir(temp_dir.path().join(folder)).unwrap();
            fs::write(temp_dir.path().join(folder).join("Kick.wav"), "x").unwrap();
        }
        for name in other_names.iter().chain(&left_files) {
            fs::write(temp_dir.path().join(name), "x").unwrap();
        }
        let now = fs::metadata(temp_dir.path().join(left_files[0])).unwrap().ctime();
        let remove_left_overs = |now| {
            for entry in fs::read_dir(temp_dir.path()).unwrap().flatten() {
                remove_if_left_over_at(&entry.path(), now);
            }
        };
        remove_left_overs(now + KEEP_PART_SECS - 60);
        assert_eq!(names_in(temp_dir.path()).len(), other_names.len() + 4);
        remove_left_overs(now + KEEP_PART_SECS + 60);
        let mut expected: Vec<&str> = other_names.into_iter().chain([other_folder]).collect();
        expected.sort();
        assert_eq!(names_in(temp_dir.path()), expected);
    }

    #[test]
    fn an_unfinished_folder_goes_unless_it_got_a_name() {
        let temp_dir = TempDir::new("fsx-unfinished");
        let dir = temp_dir.path().join("Packs");
        for is_done in [false, true] {
            let unfinished = Unfinished::in_folder(&dir).unwrap();
            fs::write(unfinished.path().join("Kick.wav"), "x").unwrap();
            if is_done {
                rename_new(unfinished.path(), &dir.join("Drums")).unwrap();
            }
            drop(unfinished);
            assert_eq!(names_in(&dir), if is_done { vec!["Drums"] } else { vec![] });
        }
        assert!(dir.join("Drums/Kick.wav").is_file());
    }

    #[test]
    fn endings() {
        let is_wav = |name: &str| has_ending(Path::new(name), &["wav"]);
        assert!(is_wav("a/Kick.wav") && is_wav("Kick.WAV"));
        assert!(!is_wav("._Kick.wav") && !is_wav(".wav") && !is_wav("wav") && !is_wav("Kick.wav.txt"));
        assert_eq!(stem_of(Path::new("a/Kick.1.wav")), "Kick.1");
    }

    /// A link with a relative path isn't moved to a place where it would lead nowhere. It is moved if it
    /// leads to the same file from there. A link with a full path can be moved anywhere.
    #[test]
    fn a_moved_link_leads_to_the_same_file() {
        use std::os::unix::fs::symlink;
        let temp_dir = TempDir::new("fsx-links");
        let path_to = |name: &str| temp_dir.path().join(name);
        for folder in ["here", "beside", "beside/below"] {
            fs::create_dir(path_to(folder)).unwrap();
        }
        fs::write(path_to("a.jpg"), "a").unwrap();
        symlink("../a.jpg", path_to("here/link.jpg")).unwrap();
        symlink(path_to("a.jpg"), path_to("here/full.jpg")).unwrap();
        let e = move_file(&path_to("here/link.jpg"), &path_to("beside/below/link.jpg")).unwrap_err();
        assert!(e.to_string().contains("link.jpg"), "{e}");
        assert_eq!((names_in(&path_to("here")).len(), names_in(&path_to("beside/below")).len()), (2, 0));
        for (from, to) in [
            ("here/link.jpg", "here/renamed.jpg"),
            ("here/renamed.jpg", "beside/link.jpg"),
            ("here/full.jpg", "beside/below/full.jpg"),
        ] {
            assert!(matches!(move_file(&path_to(from), &path_to(to)), Ok(Moved::Whole)), "{from}");
            assert!(path_to(to).is_symlink() && fs::read(path_to(to)).unwrap() == b"a", "{to}");
        }
    }

    /// A link that leads nowhere is still the user's: nothing is written over it.
    #[test]
    fn a_dangling_link_is_not_replaced() {
        let temp_dir = TempDir::new("fsx-dangling");
        let (a, link) = (temp_dir.path().join("a"), temp_dir.path().join("link"));
        fs::write(&a, "a").unwrap();
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        assert_eq!(move_file(&a, &link).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(copy_new(&a, &link).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(write_new(&link, b"x").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(a.exists());
        assert_eq!(names_in(temp_dir.path()), ["a", "link"]);
    }

    #[test]
    fn write_atomic_keeps_extended_attributes() {
        let temp_dir = TempDir::new("fsx-attributes");
        let path = temp_dir.path().join("x.txt");
        fs::write(&path, "old").unwrap();
        if !set_attribute(&path, c"user.xdg.tags", b"boat") {
            return;
        }
        write_atomic(&path, b"new").unwrap();
        let kept_tags = attribute(&path, c"user.xdg.tags");
        assert_eq!(kept_tags.as_deref(), Some(&b"boat"[..]));
    }

    /// If a file has been moved or changed since it was read, contents that were made from it aren't written.
    #[test]
    fn a_file_that_changed_meanwhile_is_left_alone() {
        let temp_dir = TempDir::new("fsx-meanwhile");
        let (a, b) = (temp_dir.path().join("a"), temp_dir.path().join("b"));
        fs::write(&a, "old").unwrap();
        let meta_when_read = fs::metadata(&a).unwrap();
        fs::rename(&a, &b).unwrap();
        assert!(write_if_unchanged(&a, b"new", &meta_when_read).is_err());
        assert_eq!(names_in(temp_dir.path()), ["b"]);
        fs::write(&b, "longer").unwrap();
        assert!(write_if_unchanged(&b, b"new", &meta_when_read).is_err());
        assert_eq!(fs::read_to_string(&b).unwrap(), "longer");
        write_if_unchanged(&b, b"new", &fs::metadata(&b).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "new");
    }

    /// False where the file system has no extended attributes.
    fn set_attribute(path: &Path, name: &CStr, value: &[u8]) -> bool {
        system::set_attribute(&File::open(path).unwrap(), name, value)
    }

    fn attribute(path: &Path, name: &CStr) -> Option<Vec<u8>> {
        system::attribute(&File::open(path).unwrap(), name)
    }

    #[test]
    fn a_process_is_running_or_not() {
        assert!(system::is_running(std::process::id()));
        // (More than any system gives out.)
        assert!(!system::is_running(i32::MAX as u32));
    }
}
