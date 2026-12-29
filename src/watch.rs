//! Watches the folders whose contents are in the library: tells when something changes in them, and knows
//! whether a folder that was missing has come back. Also says how long to wait before a scan, and after one
//! that has failed.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::fsx::lock_mutex;
use crate::{IS_TEST, app};

/// How long the folders must be left alone after a change before they are scanned. So when many files are
/// copied, there is one scan and not many.
pub const SCAN_DELAY: Duration = Duration::from_millis(800);

/// The longest wait for the folders to be left alone. After this they are scanned anyway: else a file that is
/// written to for an hour, such as a recording, would keep other new files from showing.
pub const MAX_SCAN_DELAY: Duration = Duration::from_secs(if IS_TEST { 3 } else { 30 });

/// How often to check whether a folder that is missing or empty has come back. The system doesn't tell when
/// that happens.
pub const FOLDER_CHECK_INTERVAL: Duration = Duration::from_secs(if IS_TEST { 1 } else { 30 });

/// How long to wait before trying again after a scan has failed, perhaps because another program has the
/// library locked. The wait doubles with each failure in a row, up to `MAX_RETRY_DELAY`: some faults last,
/// such as a full disk.
pub const RETRY_DELAY: Duration = Duration::from_millis(if IS_TEST { 300 } else { 5000 });
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);

/// The scans that have failed since the last one that worked. After one that works, start again with a new,
/// empty `Failures`.
#[derive(Default)]
pub struct Failures {
    count: u32,
    /// When to try again.
    next_try: Option<Instant>,
}

impl Failures {
    fn retry_delay(&self) -> Duration {
        let factor = 2u32.saturating_pow(self.count.saturating_sub(1));
        RETRY_DELAY.saturating_mul(factor).min(MAX_RETRY_DELAY)
    }

    /// Counts a failed scan and decides when to try again. Gives whether it is the first since one worked.
    pub fn add(&mut self) -> bool {
        self.count += 1;
        self.next_try = Some(Instant::now() + self.retry_delay());
        self.count == 1
    }

    /// Tries again sooner, because something changed in the folders and the user may be waiting for new
    /// files. The wait is then at most `RETRY_DELAY`, as after a first failure. More changes don't put it
    /// off.
    pub fn bring_retry_forward(&mut self) {
        if let Some(next_try) = &mut self.next_try {
            *next_try = (*next_try).min(Instant::now() + RETRY_DELAY);
        }
    }

    /// How long it is until the next try. None if no scan has failed.
    pub fn time_to_next_try(&self) -> Option<Duration> {
        self.next_try.map(|next_try| next_try.saturating_duration_since(Instant::now()))
    }
}

/// Whether a folder seems to be missing just now: it can't be read, or it is empty. That is how the folder of
/// a disk looks when the disk is unplugged, so the files that were in it must not be taken for deleted.
pub fn is_away(folder: &Path) -> bool {
    std::fs::read_dir(folder).map_or(true, |mut entries| entries.next().is_none())
}

/// The paths whose changes the program wants to know about.
#[derive(Default)]
struct WantedPaths {
    /// Folders, with everything in them that isn't hidden.
    roots: HashSet<PathBuf>,
    /// Single files outside those folders.
    files: HashSet<PathBuf>,
}

impl WantedPaths {
    fn includes(&self, path: &Path) -> bool {
        self.files.contains(path) || self.roots.iter().any(|root| is_shown_in(root, path))
    }
}

/// Whether `path` is in the folder `root` and isn't hidden there. (`root` itself may be hidden: the user has
/// chosen it.)
pub fn is_shown_in(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|below| !is_in_hidden(below))
}

fn is_in_hidden(path: &Path) -> bool {
    path.components().any(
        |component| matches!(component, Component::Normal(name) if name.to_string_lossy().starts_with('.')),
    )
}

/// Watches folders until it is dropped.
pub struct FolderWatcher {
    /// None if the system can't watch folders. `away` is right all the same.
    watcher: Option<RecommendedWatcher>,
    folders: HashMap<PathBuf, RecursiveMode>,
    away: HashSet<PathBuf>,
    /// The folders that are there, but that the system refuses to watch.
    refused: HashSet<PathBuf>,
    wanted_paths: Arc<Mutex<WantedPaths>>,
}

impl FolderWatcher {
    /// Starts without any folders: give them to [`set_watched`](FolderWatcher::set_watched). When a file is
    /// changed, `on_change` is called on another thread with the folder that the file is in.
    ///
    /// It isn't called when a disk is plugged in. So ask [`is_one_back`](FolderWatcher::is_one_back) every
    /// [`FOLDER_CHECK_INTERVAL`], and if one is back, call `set_watched` again.
    pub fn start(on_change: impl Fn(Vec<PathBuf>) + Send + 'static) -> FolderWatcher {
        #[cfg(target_os = "macos")]
        raise_open_file_limit();
        let wanted_paths = Arc::<Mutex<WantedPaths>>::default();
        let shared_wanted_paths = wanted_paths.clone();
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if event.kind.is_access() {
                return;
            }
            let wanted_paths = lock_mutex(&shared_wanted_paths);
            let changed = event.paths.iter().filter(|path| wanted_paths.includes(path));
            let folders: Vec<PathBuf> = changed.filter_map(|path| path.parent().map(Into::into)).collect();
            drop(wanted_paths);
            if !folders.is_empty() {
                on_change(folders);
            }
        });
        if let Err(e) = &watcher {
            glib::g_warning!(app().command, "new files show only after the next scan: {e}");
        }
        FolderWatcher {
            watcher: watcher.ok(),
            folders: HashMap::new(),
            away: HashSet::new(),
            refused: HashSet::new(),
            wanted_paths,
        }
    }

    /// Watches `roots`, with everything in them, and `files`, which may be anywhere. What was watched before
    /// and isn't among these is no longer watched. Folders that were away are watched anew.
    pub fn set_watched(&mut self, roots: HashSet<PathBuf>, files: HashSet<PathBuf>) {
        // (The folders of `files`, but not those in one of the roots: a root is watched with all its
        // folders.)
        let mut folders: HashMap<PathBuf, RecursiveMode> = files
            .iter()
            .filter_map(|file| file.parent())
            .filter(|folder| folder.is_absolute() && !roots.iter().any(|root| folder.starts_with(root)))
            .map(|folder| (folder.to_path_buf(), RecursiveMode::NonRecursive))
            .collect();
        folders.extend(roots.iter().map(|root| (root.clone(), RecursiveMode::Recursive)));
        *lock_mutex(&self.wanted_paths) = WantedPaths { roots, files };
        let now_away: HashSet<PathBuf> = folders.keys().filter(|folder| is_away(folder)).cloned().collect();
        if let Some(watcher) = &mut self.watcher {
            // (When a disk is plugged in again, its folder is another one than the empty one that was
            // watched, though the path is the same. So a folder that was away must be watched anew.)
            self.folders.retain(|folder, mode| {
                let stays = folders.get(folder) == Some(mode) && !self.away.contains(folder);
                if !stays {
                    let _ = watcher.unwatch(folder);
                }
                stays
            });
            for (folder, mode) in folders {
                if self.folders.contains_key(&folder) {
                    continue;
                }
                match watcher.watch(&folder, mode) {
                    Ok(()) => {
                        self.refused.remove(&folder);
                        self.folders.insert(folder, mode);
                    }
                    Err(_) if now_away.contains(&folder) => {}
                    // (The system has a limit on how many folders can be watched. Said once for each folder.)
                    Err(e) => {
                        if self.refused.insert(folder.clone()) {
                            let shown_folder = folder.display();
                            glib::g_warning!(
                                app().command,
                                "new files in {shown_folder} show only after the next scan: {e}"
                            );
                        }
                    }
                }
            }
        }
        self.away = now_away;
    }

    /// The folders that were missing or empty at the last call of
    /// [`set_watched`](FolderWatcher::set_watched).
    pub fn away(&self) -> &HashSet<PathBuf> {
        &self.away
    }

    /// Whether one of the folders that were [`away`](FolderWatcher::away) is there now. Then call
    /// `set_watched` again.
    pub fn is_one_back(&self) -> bool {
        self.away.iter().any(|folder| !is_away(folder))
    }
}

/// A Mac lets a program that is started from the Finder have 256 files open, and `notify` watches one folder for
/// every twelve of them: about 21 folders. Programs may raise the limit themselves.
#[cfg(target_os = "macos")]
fn raise_open_file_limit() {
    const WANTED_FILES: libc::rlim_t = 10_240; // (the most that macOS takes)
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: the calls only write to and read `limit`.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < WANTED_FILES {
            limit.rlim_cur = WANTED_FILES.min(limit.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::fs;
    use std::sync::mpsc::{Receiver, channel};

    #[test]
    fn the_wait_after_failures_grows_to_some_minutes() {
        let delay_after = |count| Failures { count, next_try: None }.retry_delay();
        assert_eq!([1, 2, 3].map(delay_after), [RETRY_DELAY, RETRY_DELAY * 2, RETRY_DELAY * 4]);
        assert_eq!([12, 40, u32::MAX].map(delay_after), [MAX_RETRY_DELAY; 3]);
        // A change in the folders shortens a long one, and many changes don't put it off.
        let mut failures = Failures { count: 11, next_try: None };
        failures.add();
        assert!(failures.time_to_next_try().unwrap() > RETRY_DELAY * 2);
        failures.bring_retry_forward();
        let next_try = failures.next_try.unwrap();
        assert!(failures.time_to_next_try().unwrap() <= RETRY_DELAY);
        std::thread::sleep(Duration::from_millis(20));
        failures.bring_retry_forward();
        assert_eq!(failures.next_try, Some(next_try));
        assert_eq!(failures.retry_delay(), MAX_RETRY_DELAY, "it goes on growing from there");
    }

    /// All folders that the watcher tells of, until it has been silent for half a second.
    fn receive_folders(change_receiver: &Receiver<Vec<PathBuf>>) -> HashSet<PathBuf> {
        let mut received = HashSet::new();
        while let Ok(folders) = change_receiver.recv_timeout(Duration::from_millis(500)) {
            received.extend(folders);
        }
        received
    }

    #[test]
    fn only_what_is_wanted_is_told() {
        let temp_dir = TempDir::new("watch");
        let path_to = |name: &str| temp_dir.path().join(name);
        for folder in [".root/sub/.hidden", "elsewhere"] {
            fs::create_dir_all(path_to(folder)).unwrap();
        }
        for file in [".root/a", "elsewhere/mine", "elsewhere/other"] {
            fs::write(path_to(file), "a").unwrap();
        }
        let (change_sender, change_receiver) = channel();
        let mut watcher = FolderWatcher::start(move |folders| drop(change_sender.send(folders)));
        watcher.set_watched([path_to(".root")].into(), [path_to("elsewhere/mine")].into());
        assert!(watcher.away().is_empty());
        // (A Mac may also tell of what was changed just before the watching began.)
        receive_folders(&change_receiver);
        for unwatched_file in [".root/sub/.hidden/b", ".root/.b", "elsewhere/other"] {
            fs::write(path_to(unwatched_file), "b").unwrap();
        }
        drop(fs::read(path_to(".root/a")).unwrap());
        assert_eq!(receive_folders(&change_receiver), HashSet::new());
        fs::write(path_to(".root/sub/b"), "b").unwrap();
        fs::write(path_to("elsewhere/mine"), "b").unwrap();
        assert_eq!(receive_folders(&change_receiver), [path_to(".root/sub"), path_to("elsewhere")].into());
        watcher.set_watched([path_to("elsewhere")].into(), HashSet::new());
        fs::write(path_to(".root/sub/c"), "c").unwrap();
        fs::write(path_to("elsewhere/other"), "c").unwrap();
        assert_eq!(receive_folders(&change_receiver), [path_to("elsewhere")].into());
    }

    /// Unplugged and plugged in again: the folder there now is watched, not the one that was.
    #[test]
    fn a_folder_that_was_away_is_watched_again() {
        let temp_dir = TempDir::new("watch-away");
        let (disk, unplugged) = (temp_dir.path().join("disk"), temp_dir.path().join("unplugged"));
        fs::create_dir(&disk).unwrap();
        fs::write(disk.join("a"), "a").unwrap();
        let (change_sender, change_receiver) = channel();
        let mut watcher = FolderWatcher::start(move |folders| drop(change_sender.send(folders)));
        let watch_disk =
            |watcher: &mut FolderWatcher| watcher.set_watched([disk.clone()].into(), HashSet::new());
        watch_disk(&mut watcher);
        fs::rename(&disk, &unplugged).unwrap();
        fs::create_dir(&disk).unwrap();
        watch_disk(&mut watcher);
        assert_eq!(*watcher.away(), [disk.clone()].into());
        assert!(is_away(&temp_dir.path().join("nowhere")));
        assert!(!watcher.is_one_back());
        fs::remove_dir(&disk).unwrap();
        fs::rename(&unplugged, &disk).unwrap();
        assert!(watcher.is_one_back());
        watch_disk(&mut watcher);
        assert!(watcher.away().is_empty() && !watcher.is_one_back());
        receive_folders(&change_receiver);
        fs::write(disk.join("b"), "b").unwrap();
        assert_eq!(receive_folders(&change_receiver), [disk].into());
    }
}
