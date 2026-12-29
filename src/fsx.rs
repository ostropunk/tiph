//! Files, handled with care: a file's name as text, moving and copying
//! without ever writing over another file, and replacing a file in one step.
//!
//! The rule for the user's files: one is removed only when its whole contents are proved to be on
//! the disk somewhere else, and nothing half written ever has a file's name. When the program or the
//! computer stops in the middle, there may be a file too many (a hidden `.<command>-….part`, or the
//! original beside its copy), never one too few.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// The file's name, as text ("" for none).
pub fn name_of(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The first bytes of a file (at most `N`). None for what isn't an ordinary file: opening a pipe
/// would wait for somebody to write to it, for ever.
pub fn first_bytes<const N: usize>(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    // (Not even if it became one just now.)
    let file = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
    let mut head = vec![];
    file.take(N as u64).read_to_end(&mut head).ok()?;
    Some(head)
}

fn there_already(to: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, t!("files.there_already", name = name_of(to)))
}

/// What a lock holds, also after a thread that had it stopped by a fault.
pub fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the file's name ends with one of `endings`, in small letters. Not a hidden one: `._Kick.wav` is
/// what macOS puts beside a file.
pub fn has_ending(path: &Path, endings: &[&str]) -> bool {
    let is_hidden = path.file_name().is_none_or(|n| n.as_bytes().starts_with(b"."));
    !is_hidden && path.extension().is_some_and(|e| endings.iter().any(|w| e.eq_ignore_ascii_case(w)))
}

/// Its name without the ending.
pub fn stem_of(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

/// Whether something has this name: a file, a folder, or a link, even one that leads nowhere.
pub fn name_taken(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Held while one of the user's files is being changed, moved or removed: the program does one of these
/// at a time. A picture renamed while it was being turned would be there twice after, turned under
/// its old name.
static CHANGING: Mutex<()> = Mutex::new(());

pub fn change_files() -> MutexGuard<'static, ()> {
    lock(&CHANGING)
}

/// How a move ended.
#[derive(Debug)]
#[must_use]
pub enum Moved {
    /// The file is in its new place only.
    Whole,
    /// The file is in its new place, but the original is still there too: it couldn't be removed
    /// (a write-protected card), or not be proved the same.
    OriginalStays(io::Error),
}

/// Moves `from` to `to`, holding [`change_files`] itself (who has that already waits for ever): renamed, or (to another disk) copied, compared and then removed. Never
/// over a file that is there. An error means that nothing changed.
pub fn move_file(from: &Path, to: &Path) -> io::Result<Moved> {
    let _alone = change_files();
    if would_lead_elsewhere(from, to) {
        return Err(io::Error::other(t!("files.relative_link", name = name_of(from))));
    }
    for way in RENAME {
        match way(from, to) {
            Ok(moved) => return Ok(moved),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(there_already(to)),
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices || is_unsupported(&e) => {}
            Err(e) => return Err(e),
        }
    }
    copy_new(from, to)?;
    Ok(match remove_proved(from, to) {
        Ok(()) => Moved::Whole,
        Err(e) => Moved::OriginalStays(e),
    })
}

/// The ways to move a file without copying it. (Not `NEW_NAME`: those say nothing of a first name that
/// couldn't be removed, and the last removes the file without comparing its copy.)
const RENAME: [fn(&Path, &Path) -> io::Result<Moved>; 2] = [
    |from, to| rename_no_replace(from, to).map(|()| Moved::Whole),
    |from, to| {
        fs::hard_link(from, to)?;
        Ok(fs::remove_file(from).map_or_else(Moved::OriginalStays, |()| Moved::Whole))
    },
];

/// Removes `file`, once its whole contents are proved to be on the disk in `kept`, another file.
/// An error means that `file` is still there. Holds [`change_files`] itself, as [`move_file`] does.
pub fn remove_duplicate(file: &Path, kept: &Path) -> io::Result<()> {
    let _alone = change_files();
    remove_proved(file, kept)
}

fn remove_proved(file: &Path, kept: &Path) -> io::Result<()> {
    let before = fs::metadata(file)?;
    let copy = File::open(kept)?;
    if same_file(&before, &copy.metadata()?) {
        return Err(io::Error::other(t!("files.same_file")));
    }
    copy.sync_all()?;
    sync_folder_of(kept)?;
    // What is compared is read from the disk again, not from memory.
    // SAFETY: only advice about a file that is open.
    unsafe { libc::posix_fadvise(copy.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if !same_contents(file, kept)? || !unchanged(&before, &fs::metadata(file)?) {
        return Err(io::Error::other(t!("files.not_the_same", name = name_of(file))));
    }
    fs::remove_file(file)
}

/// Whether both are one file on the disk (under two names, or through a link).
fn same_file(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Whether a file is still the one it was, with the contents it had.
fn unchanged(before: &Metadata, now: &Metadata) -> bool {
    same_file(before, now)
        && (before.len(), before.mtime(), before.mtime_nsec()) == (now.len(), now.mtime(), now.mtime_nsec())
}

/// Whether two files hold the same bytes, every one of them compared.
pub fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    let (a, b) = (File::open(a)?, File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    const PART: u64 = 1024 * 1024;
    let (mut a, mut b) = (BufReader::new(a), BufReader::new(b));
    let (mut x, mut y) = (vec![], vec![]);
    loop {
        x.clear();
        y.clear();
        a.by_ref().take(PART).read_to_end(&mut x)?;
        b.by_ref().take(PART).read_to_end(&mut y)?;
        if x != y {
            return Ok(false);
        }
        if x.is_empty() {
            return Ok(true);
        }
    }
}

/// Whether `from` is a link that leads to a file by the way from its own folder ("../a.jpg"), and
/// would lead to another, or nowhere, as `to`.
fn would_lead_elsewhere(from: &Path, to: &Path) -> bool {
    let Ok(target) = fs::read_link(from) else { return false };
    let Ok(leads_to) = from.canonicalize() else { return false };
    let folder = to.parent().unwrap_or(Path::new(""));
    folder.join(target).canonicalize().map_or(true, |then| then != leads_to)
}

/// Copies `from` to `to`, with its date, permissions and extended attributes, and onto the disk.
/// Never over a file that is there; the copy has its name only once it is whole.
pub fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    if name_taken(to) {
        return Err(there_already(to));
    }
    let meta = fs::metadata(from)?;
    if !meta.is_file() {
        return Err(io::Error::other(t!("error.not_a_file", name = from.display())));
    }
    let mut source = File::open(from)?;
    let mut part = Part::beside(to)?;
    io::copy(&mut source, &mut part.file)?;
    copy_attributes(&source, &part.file);
    // A disk without room for these (FAT) still gets the file.
    let _ = part.file.set_permissions(meta.permissions());
    if let Ok(modified) = meta.modified() {
        let _ = part.file.set_times(fs::FileTimes::new().set_modified(modified));
    }
    part.becomes_new(to)
}

/// Writes a new file, onto the disk. Never over a file that is there; it has its name only once
/// it is whole.
pub fn write_new(to: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut part = Part::beside(to)?;
    part.file.write_all(bytes)?;
    part.becomes_new(to)
}

/// Replaces `path` with `bytes` in one step: a new file next to it, renamed over it, so an
/// interruption leaves the old file whole. The new file gets the old file's permissions (a new one the
/// usual) and extended attributes.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(path, bytes, None, None)
}

/// Like [`write_atomic`], but the file gets the permissions `mode`.
pub fn write_atomic_as(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    replace(path, bytes, Some(mode), None)
}

/// Like [`write_atomic`], for new contents made from the old ones: only if the file is still the
/// one that was `read`, and not moved, or changed by another program, meanwhile.
pub fn write_changed(path: &Path, bytes: &[u8], read: &Metadata) -> io::Result<()> {
    replace(path, bytes, None, Some(read))
}

fn replace(path: &Path, bytes: &[u8], mode: Option<u32>, read: Option<&Metadata>) -> io::Result<()> {
    // Through a link: the file it leads to is replaced, not the link.
    let path = &match fs::canonicalize(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && !path.is_symlink() => path.to_path_buf(),
        real => real?,
    };
    use std::os::unix::fs::PermissionsExt;
    let mut part = Part::beside(path)?;
    if let Ok(old) = File::open(path) {
        copy_attributes(&old, &part.file);
    }
    match mode {
        Some(m) => part.file.set_permissions(fs::Permissions::from_mode(m))?,
        None => {
            if let Ok(old) = fs::metadata(path) {
                part.file.set_permissions(old.permissions())?;
            }
        }
    }
    part.file.write_all(bytes)?;
    part.file.sync_all()?;
    if let Some(read) = read
        && !fs::metadata(path).is_ok_and(|now| unchanged(read, &now))
    {
        return Err(io::Error::other(t!("files.changed_meanwhile")));
    }
    fs::rename(&part.path, path)?;
    part.placed = true;
    Ok(())
}

/// Makes the folder, and those above it that aren't there, on the disk.
pub fn make_folder(dir: &Path) -> io::Result<()> {
    let new: Vec<&Path> = dir.ancestors().take_while(|d| !d.exists()).collect();
    fs::create_dir_all(dir)?;
    new.into_iter().rev().try_for_each(sync_folder_of)
}

/// How long an unfinished file or folder is left alone, whoever wrote it.
const KEEP_PART_SECS: i64 = 24 * 3600;

/// How the hidden names end: a file's, and a folder's.
const PART: &str = ".part";
const UNFINISHED: &str = ".unpacking";

/// A hidden name that nothing in this process has had.
fn hidden_name(ending: &str) -> String {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    format!(".{}-{}-{n}{ending}", crate::app().command, std::process::id())
}

/// A hidden folder for what isn't finished. Removed again, unless it got another name.
pub struct Unfinished(PathBuf);

impl Unfinished {
    pub fn in_folder(dir: &Path) -> io::Result<Unfinished> {
        make_folder(dir)?;
        tidy_once(dir);
        let folder = Unfinished(dir.join(hidden_name(UNFINISHED)));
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

/// Removes what a program that was stopped in the middle left behind: a hidden file with a [`Part`]'s name, or
/// a folder with an [`Unfinished`]'s, untouched for a day, of a process that isn't running. (What it was to
/// be a copy of is where it was: a part never had a file's name.)
pub fn remove_if_left_over(path: &Path) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64);
    remove_if_left_over_at(path, now);
}

fn remove_if_left_over_at(path: &Path, now: i64) {
    let name = name_of(path);
    // (Before the file is looked at: this is asked of every hidden file in the user's folders.)
    let Some(process) = process_of(&name) else { return };
    let Ok(meta) = path.symlink_metadata() else { return };
    let is_ours = if name.ends_with(PART) { meta.is_file() } else { meta.is_dir() };
    // (Not its date: a copy is given that of the original. And another process with that number only
    // puts it off.)
    let is_old = meta.ctime() < now - KEEP_PART_SECS;
    let is_in_use = Path::new("/proc").join(process.to_string()).exists();
    if is_ours && is_old && !is_in_use {
        let _ = if meta.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    }
}

/// The number of the process that made something with this name, if it is a [`Part`]'s or an
/// [`Unfinished`]'s, also from when the program was called something else.
fn process_of(name: &str) -> Option<u32> {
    let app = crate::app();
    let rest = name.strip_prefix('.')?;
    let rest = std::iter::once(&app.command)
        .chain(app.old_commands)
        .find_map(|command| rest.strip_prefix(command)?.strip_prefix('-'))?;
    let numbers = rest.strip_suffix(PART).or_else(|| rest.strip_suffix(UNFINISHED))?;
    let (process, count) = numbers.split_once('-')?;
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    (is_number(process) && is_number(count)).then(|| process.parse().ok())?
}

/// Removes what was left over in `dir`, the first time that the program writes there.
fn tidy_once(dir: &Path) {
    static TIDIED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    if lock(&TIDIED).insert(dir.to_path_buf()) {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.for_each(|entry| remove_if_left_over(&entry.path()));
    }
}

/// A file being written, under a hidden name in the folder it is for. Removed again unless it
/// got its real name.
struct Part {
    path: PathBuf,
    file: File,
    placed: bool,
}

impl Part {
    fn beside(to: &Path) -> io::Result<Part> {
        tidy_once(to.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new(".")));
        loop {
            let path = to.with_file_name(hidden_name(PART));
            match File::options().read(true).write(true).create_new(true).open(&path) {
                Ok(file) => return Ok(Part { path, file, placed: false }),
                // Left by a process with the same number, that was stopped.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Onto the disk, then its real name, if nothing has that.
    fn becomes_new(mut self, to: &Path) -> io::Result<()> {
        self.file.sync_all()?;
        rename_new(&self.path, to)?;
        self.placed = true;
        let _ = sync_folder_of(to); // (whoever removes the original does this again, and checks)
        Ok(())
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        if !self.placed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A way to give the file `from` the name `to`, unless something has that. None replaces anything,
/// not even what gets the name at that very moment.
type NewName = fn(from: &Path, to: &Path) -> io::Result<()>;

/// The best first. Some file systems (network and FUSE ones) can't do the first, or neither of the
/// first two.
const NEW_NAME: [NewName; 4] = [rename_no_replace, rename_folder, link_then_remove, copy_then_remove];

/// Renames `from` to `to`, unless something has that name.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    first_that_works(&NEW_NAME, from, to)
}

fn first_that_works(ways: &[NewName], from: &Path, to: &Path) -> io::Result<()> {
    let mut result = Err(io::ErrorKind::Unsupported.into());
    for way in ways {
        result = way(from, to);
        match &result {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(there_already(to)),
            Err(e) if is_unsupported(e) => {}
            _ => return result,
        }
    }
    result
}

/// Whether the file system can't do that at all. (EPERM: what `link` says where there are no links.)
fn is_unsupported(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP | libc::EPERM | libc::EMLINK)
    )
}

fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other);
    let (cf, ct) = (c(from)?, c(to)?);
    // SAFETY: two strings that end with a zero byte and live through the call.
    let done = unsafe {
        libc::renameat2(libc::AT_FDCWD, cf.as_ptr(), libc::AT_FDCWD, ct.as_ptr(), libc::RENAME_NOREPLACE)
    };
    if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// For a folder, which can't be linked or copied over. (A folder only ever takes the place of an empty one.)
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
    // (If this fails, the file is there all the same, with a hidden name too.)
    let _ = fs::remove_file(from);
    Ok(())
}

/// Written into a file that only this call can have made. Not renamed over it: another program may
/// have put its own there meanwhile. The one way in which the name is there before all of the file.
fn copy_then_remove(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = File::open(from)?;
    let mut new = File::options().write(true).create_new(true).open(to)?;
    let written = (|| {
        io::copy(&mut source, &mut new)?;
        copy_attributes(&source, &new);
        let meta = source.metadata()?;
        let _ = new.set_permissions(meta.permissions());
        if let Ok(modified) = meta.modified() {
            let _ = new.set_times(fs::FileTimes::new().set_modified(modified));
        }
        new.sync_all()
    })();
    match written {
        Ok(()) => {
            let _ = fs::remove_file(from);
        }
        Err(_) if is_at(&new, to) => {
            let _ = fs::remove_file(to);
        }
        Err(_) => {}
    }
    written
}

/// Whether the open `file` is what has this name now.
fn is_at(file: &File, path: &Path) -> bool {
    matches!((file.metadata(), path.symlink_metadata()), (Ok(a), Ok(b)) if same_file(&a, &b))
}

/// The names in the folder of `path`, onto the disk.
fn sync_folder_of(path: &Path) -> io::Result<()> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    match File::open(dir)?.sync_all() {
        // A file system without this for folders.
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP | libc::ENOSYS)) => Ok(()),
        r => r,
    }
}

/// Copies the extended attributes the user and programs put on a file (`user.*`: tags, where a
/// download came from), as far as the other disk has room for them.
fn copy_attributes(from: &File, to: &File) {
    /// Asks for a size, then reads that much: what both calls below want.
    fn read(call: impl Fn(*mut libc::c_void, usize) -> isize) -> Option<Vec<u8>> {
        let size = usize::try_from(call(std::ptr::null_mut(), 0)).ok()?;
        let mut data = vec![0u8; size];
        let got = usize::try_from(call(data.as_mut_ptr().cast(), size)).ok()?;
        data.truncate(got);
        Some(data)
    }
    let (from, to) = (from.as_raw_fd(), to.as_raw_fd());
    // SAFETY: the files are open, and `read` gives a buffer of the size it says.
    let Some(names) = read(|p, n| unsafe { libc::flistxattr(from, p.cast(), n) }) else { return };
    for name in names.split_inclusive(|b| *b == 0).filter_map(|n| CStr::from_bytes_with_nul(n).ok()) {
        if !name.to_bytes().starts_with(b"user.") {
            continue;
        }
        // SAFETY: as above; the name ends with a zero byte, and the value is as long as it says.
        unsafe {
            if let Some(v) = read(|p, n| libc::fgetxattr(from, name.as_ptr(), p, n)) {
                libc::fsetxattr(to, name.as_ptr(), v.as_ptr().cast(), v.len(), 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn moves_and_copies_never_over_a_file() {
        let d = TempDir::new("fsx");
        let (a, b, c) = (d.path().join("a"), d.path().join("b"), d.path().join("c"));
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

    /// Many at once want the same name, on each kind of file system: one gets it, with all of its
    /// file, and the others are told.
    #[test]
    fn one_name_is_given_once() {
        let ways: [&[NewName]; 5] = [
            &NEW_NAME,
            &[unsupported, link_then_remove, copy_then_remove],
            &[unsupported, |_, _| Err(io::Error::from_raw_os_error(libc::EPERM)), copy_then_remove],
            &[link_then_remove],
            &[copy_then_remove],
        ];
        for (nr, ways) in ways.into_iter().enumerate() {
            let d = TempDir::new("fsx-one-name");
            for round in 0..40 {
                let to = d.path().join(format!("{round}.png"));
                let start = std::sync::Barrier::new(16);
                let write = |i: u8| {
                    let mut part = Part::beside(&to).unwrap();
                    part.file.write_all(&[i; 5000]).unwrap();
                    start.wait();
                    part.placed = first_that_works(ways, &part.path, &to)
                        .inspect_err(|e| assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{e}"))
                        .is_ok();
                    part.placed.then_some(i)
                };
                let winners: Vec<u8> = std::thread::scope(|s| {
                    let write = &write;
                    let all: Vec<_> = (0..16).map(|i| s.spawn(move || write(i))).collect();
                    all.into_iter().filter_map(|t| t.join().unwrap()).collect()
                });
                assert_eq!(winners.len(), 1, "way {nr}: {winners:?}");
                assert!(fs::read(&to).unwrap() == [winners[0]; 5000], "way {nr}");
            }
            assert_eq!(fs::read_dir(d.path()).unwrap().count(), 40, "way {nr}: no part is left");
        }
    }

    /// Where a folder can't be renamed the best way, it still gets a name that is free, and only that.
    #[test]
    fn a_folder_gets_a_free_name() {
        let d = TempDir::new("fsx-folder");
        let at = |name: &str| d.path().join(name);
        for name in ["a", "b"] {
            fs::create_dir(at(name)).unwrap();
            fs::write(at(name).join(name), name).unwrap();
        }
        let ways: &[NewName] = &[unsupported, rename_folder, link_then_remove, copy_then_remove];
        let taken = first_that_works(ways, &at("a"), &at("b")).unwrap_err();
        assert_eq!(taken.kind(), io::ErrorKind::AlreadyExists);
        first_that_works(ways, &at("a"), &at("c")).unwrap();
        assert!(at("c/a").is_file() && at("b/b").is_file() && !at("a").exists());
    }

    /// Nor over a link, and nothing is left if the disk fills up.
    #[test]
    fn a_copy_that_fails_leaves_the_name_free() {
        crate::testing::with_room_for(20_000, "fsx::tests::a_copy_that_fails_leaves_the_name_free", || {
            let d = TempDir::new("fsx-fails");
            let (from, to, link) = (d.path().join("a"), d.path().join("b"), d.path().join("c"));
            let sparse = File::create(&from).unwrap();
            sparse.set_len(20_000).unwrap();
            std::os::unix::fs::symlink(&to, &link).unwrap();
            for way in NEW_NAME {
                assert_eq!(way(&from, &link).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            }
            assert!(!to.exists());
            // From now on no file may be as long as that one.
            let limit = libc::rlimit { rlim_cur: 10_000, rlim_max: 20_000 };
            // SAFETY: a plain call.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
            assert!(copy_then_remove(&from, &to).is_err());
            assert!(name_taken(&from));
            assert!(!name_taken(&to));
        });
    }

    /// Without a rename that refuses a taken name, a file is moved by a second name for it.
    #[test]
    fn a_file_is_moved_by_a_link() {
        let d = TempDir::new("fsx-by-link");
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        assert_eq!(RENAME[1](&a, &b).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!((fs::read(&a).unwrap(), fs::read(&b).unwrap()), (b"a".to_vec(), b"b".to_vec()));
        fs::remove_file(&b).unwrap();
        assert!(matches!(RENAME[1](&a, &b), Ok(Moved::Whole)));
        assert!(!a.exists() && fs::read(&b).unwrap() == b"a");
    }

    #[test]
    fn write_atomic_keeps_or_sets_permissions() {
        let d = TempDir::new("fsx-write");
        let p = d.path().join("x.txt");
        fs::write(&p, "old").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&p, b"new").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);
        write_atomic_as(&p, b"newer", 0o600).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1, "no temporary file left");
    }

    /// The files in a folder, hidden ones too.
    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir).unwrap().flatten().map(|e| name_of(&e.path())).collect();
        v.sort();
        v
    }

    /// To another disk: the whole file, with its date, permissions and extended attributes.
    #[test]
    fn a_move_to_another_disk_keeps_everything() {
        let d = TempDir::new("fsx-disk");
        let Some(other) = TempDir::on_another_disk("fsx-disk") else { return };
        let (a, b) = (d.path().join("a.jpg"), other.path().join("a.jpg"));
        let bytes: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&a, &bytes).unwrap();
        let date = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_436_000_000);
        File::options().write(true).open(&a).unwrap().set_modified(date).unwrap();
        // (Before it is write-protected, or it can't be set.)
        let tagged =
            set_attribute(&a, "user.xdg.tags", b"boat") && set_attribute(other.path(), "user.x", b"1");
        if !tagged {
            eprintln!("no extended attributes here: not checked");
        }
        fs::set_permissions(&a, fs::Permissions::from_mode(0o440)).unwrap();
        assert!(matches!(move_file(&a, &b), Ok(Moved::Whole)));
        assert!(!a.exists());
        assert!(fs::read(&b).unwrap() == bytes);
        let meta = fs::metadata(&b).unwrap();
        assert_eq!(meta.modified().unwrap(), date);
        assert_eq!(meta.permissions().mode() & 0o777, 0o440);
        if tagged {
            assert_eq!(attribute(&b, "user.xdg.tags").as_deref(), Some(&b"boat"[..]));
        }
        assert_eq!(names(other.path()), ["a.jpg"], "no part left");
    }

    /// One change of the user's files at a time: a move waits until a picture is turned.
    #[test]
    fn a_move_waits_its_turn() {
        let d = TempDir::new("fsx-turn");
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::write(&a, "a").unwrap();
        let turning = change_files();
        let (from, to) = (a.clone(), b.clone());
        let moving = std::thread::spawn(move || move_file(&from, &to));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(a.exists() && !b.exists(), "moved in the middle of another change");
        drop(turning);
        assert!(matches!(moving.join().unwrap(), Ok(Moved::Whole)));
        assert!(b.exists());
    }

    /// The original can't be removed (a write-protected card): the copy is there, and told of.
    #[test]
    fn a_move_from_a_protected_folder_says_the_original_stays() {
        let d = TempDir::new("fsx-card");
        let Some(other) = TempDir::on_another_disk("fsx-card") else { return };
        let card = other.path().join("card");
        fs::create_dir(&card).unwrap();
        fs::write(card.join("a.jpg"), "a").unwrap();
        fs::set_permissions(&card, fs::Permissions::from_mode(0o555)).unwrap();
        if File::create(card.join("root-may-write")).is_ok() {
            return; // run by root: nothing is protected
        }
        let to = d.path().join("a.jpg");
        let moved = move_file(&card.join("a.jpg"), &to);
        fs::set_permissions(&card, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(moved, Ok(Moved::OriginalStays(_))), "{moved:?}");
        assert!(card.join("a.jpg").exists() && to.exists());
    }

    #[test]
    fn a_file_is_removed_only_when_another_holds_all_of_it() {
        let d = TempDir::new("fsx-duplicate");
        let (a, b, link) = (d.path().join("a"), d.path().join("b"), d.path().join("link"));
        // Alike at both ends and in size, not in the middle.
        let mut bytes = vec![7u8; 2_500_000];
        fs::write(&a, &bytes).unwrap();
        bytes[1_200_000] = 8;
        fs::write(&b, &bytes).unwrap();
        assert!(remove_duplicate(&a, &b).is_err());
        assert!(a.exists());
        // Itself, under its own name, through a link, and under a second name.
        std::os::unix::fs::symlink(&a, &link).unwrap();
        fs::hard_link(&a, d.path().join("second")).unwrap();
        for same in ["a", "link", "second"] {
            assert!(remove_duplicate(&a, &d.path().join(same)).is_err(), "{same}");
            assert!(a.exists(), "{same}");
        }
        assert!(remove_duplicate(&a, &d.path().join("nowhere")).is_err());
        fs::copy(&a, d.path().join("copy")).unwrap();
        remove_duplicate(&a, &d.path().join("copy")).unwrap();
        assert!(!a.exists());
    }

    /// A copy that fails halfway (the disk is full) leaves nothing with the file's name. (In a
    /// process of its own: what the limit is on is all its files.)
    #[test]
    fn a_failed_copy_leaves_nothing() {
        let d = TempDir::new("fsx-fail");
        let (a, b) = (d.path().join("a"), d.path().join("b"));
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
            assert_eq!(names(d.path()).len(), if has_room { 2 } else { 1 }, "{:?}", names(d.path()));
            assert_eq!(write_new(&d.path().join("c"), &[7; 900_000]).is_ok(), has_room);
            assert_eq!(names(d.path()).len(), if has_room { 3 } else { 1 }, "{:?}", names(d.path()));
            return;
        }
        for limit in [900_000, 899_999, 450_000, 1] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "fsx::tests::a_failed_copy_leaves_nothing"])
                .env("TIPH_TEST_LIMIT", limit.to_string())
                .output()
                .unwrap();
            assert!(out.status.success(), "{limit}: {}", String::from_utf8_lossy(&out.stdout));
        }
        // Reading a folder fails, once it is open.
        assert!(copy_new(d.path(), &d.path().join("x")).is_err());
        assert!(write_new(&d.path().join("no/folder"), b"x").is_err());
        assert!(names(d.path()).is_empty());
    }

    /// Only what a stopped program left is removed, and only after a day.
    #[test]
    fn what_is_left_over_is_removed() {
        let d = TempDir::new("fsx-left-over");
        // (No process has so high a number.)
        let left = [".tiph-4999999-3.part", ".old-tiph-4999999-3.part"];
        let left_folder = ".tiph-4999999-3.unpacking";
        let ours = format!(".tiph-{}-900000.part", std::process::id());
        let others = [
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
            fs::create_dir(d.path().join(folder)).unwrap();
            fs::write(d.path().join(folder).join("Kick.wav"), "x").unwrap();
        }
        for name in others.iter().chain(&left) {
            fs::write(d.path().join(name), "x").unwrap();
        }
        let now = fs::metadata(d.path().join(left[0])).unwrap().ctime();
        let tidy = |now| {
            for entry in fs::read_dir(d.path()).unwrap().flatten() {
                remove_if_left_over_at(&entry.path(), now);
            }
        };
        tidy(now + KEEP_PART_SECS - 60);
        assert_eq!(names(d.path()).len(), others.len() + 4);
        tidy(now + KEEP_PART_SECS + 60);
        let mut expected: Vec<&str> = others.into_iter().chain([other_folder]).collect();
        expected.sort();
        assert_eq!(names(d.path()), expected);
    }

    #[test]
    fn an_unfinished_folder_goes_unless_it_got_a_name() {
        let d = TempDir::new("fsx-unfinished");
        let dir = d.path().join("Packs");
        for is_done in [false, true] {
            let unfinished = Unfinished::in_folder(&dir).unwrap();
            fs::write(unfinished.path().join("Kick.wav"), "x").unwrap();
            if is_done {
                rename_new(unfinished.path(), &dir.join("Drums")).unwrap();
            }
            drop(unfinished);
            assert_eq!(names(&dir), if is_done { vec!["Drums"] } else { vec![] });
        }
        assert!(dir.join("Drums/Kick.wav").is_file());
    }

    #[test]
    fn endings() {
        let is = |name: &str| has_ending(Path::new(name), &["wav"]);
        assert!(is("a/Kick.wav") && is("Kick.WAV"));
        assert!(!is("._Kick.wav") && !is(".wav") && !is("wav") && !is("Kick.wav.txt"));
        assert_eq!(stem_of(Path::new("a/Kick.1.wav")), "Kick.1");
    }

    /// A link by a relative path isn't moved to where it would lead nowhere; renamed, or moved to
    /// where it leads to the same file, it is. One by a full path goes anywhere.
    #[test]
    fn a_moved_link_leads_to_the_same_file() {
        use std::os::unix::fs::symlink;
        let d = TempDir::new("fsx-links");
        let p = |name: &str| d.path().join(name);
        for folder in ["here", "beside", "beside/below"] {
            fs::create_dir(p(folder)).unwrap();
        }
        fs::write(p("a.jpg"), "a").unwrap();
        symlink("../a.jpg", p("here/link.jpg")).unwrap();
        symlink(p("a.jpg"), p("here/full.jpg")).unwrap();
        let e = move_file(&p("here/link.jpg"), &p("beside/below/link.jpg")).unwrap_err();
        assert!(e.to_string().contains("link.jpg"), "{e}");
        assert_eq!((names(&p("here")).len(), names(&p("beside/below")).len()), (2, 0));
        for (from, to) in [
            ("here/link.jpg", "here/renamed.jpg"),
            ("here/renamed.jpg", "beside/link.jpg"),
            ("here/full.jpg", "beside/below/full.jpg"),
        ] {
            assert!(matches!(move_file(&p(from), &p(to)), Ok(Moved::Whole)), "{from}");
            assert!(p(to).is_symlink() && fs::read(p(to)).unwrap() == b"a", "{to}");
        }
    }

    /// A link that leads nowhere is something of the user's too.
    #[test]
    fn a_dangling_link_is_not_replaced() {
        let d = TempDir::new("fsx-dangling");
        let (a, link) = (d.path().join("a"), d.path().join("link"));
        fs::write(&a, "a").unwrap();
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        assert_eq!(move_file(&a, &link).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(copy_new(&a, &link).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(write_new(&link, b"x").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(a.exists());
        assert_eq!(names(d.path()), ["a", "link"]);
    }

    #[test]
    fn write_atomic_keeps_extended_attributes() {
        let d = TempDir::new("fsx-attributes");
        let p = d.path().join("x.txt");
        fs::write(&p, "old").unwrap();
        if !set_attribute(&p, "user.xdg.tags", b"boat") {
            return;
        }
        write_atomic(&p, b"new").unwrap();
        assert_eq!(attribute(&p, "user.xdg.tags").as_deref(), Some(&b"boat"[..]));
    }

    /// Contents made from a file that was moved away, or changed, in the meantime aren't written.
    #[test]
    fn a_file_that_changed_meanwhile_is_left_alone() {
        let d = TempDir::new("fsx-meanwhile");
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::write(&a, "old").unwrap();
        let read = fs::metadata(&a).unwrap();
        fs::rename(&a, &b).unwrap();
        assert!(write_changed(&a, b"new", &read).is_err());
        assert_eq!(names(d.path()), ["b"]);
        fs::write(&b, "longer").unwrap();
        assert!(write_changed(&b, b"new", &read).is_err());
        assert_eq!(fs::read_to_string(&b).unwrap(), "longer");
        write_changed(&b, b"new", &fs::metadata(&b).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "new");
    }

    /// False where the file system has no extended attributes.
    fn set_attribute(path: &Path, name: &str, value: &[u8]) -> bool {
        let (p, n) = (CString::new(path.as_os_str().as_bytes()).unwrap(), CString::new(name).unwrap());
        // SAFETY: strings that end with a zero byte, and a value as long as it says.
        unsafe { libc::setxattr(p.as_ptr(), n.as_ptr(), value.as_ptr().cast(), value.len(), 0) == 0 }
    }

    fn attribute(path: &Path, name: &str) -> Option<Vec<u8>> {
        let (p, n) = (CString::new(path.as_os_str().as_bytes()).unwrap(), CString::new(name).unwrap());
        let mut v = vec![0u8; 100];
        // SAFETY: as above.
        let got = unsafe { libc::getxattr(p.as_ptr(), n.as_ptr(), v.as_mut_ptr().cast(), v.len()) };
        v.truncate(usize::try_from(got).ok()?);
        Some(v)
    }
}
