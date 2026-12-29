//! The folders whose contents are in the library: told of when something changes in them, and whether
//! one that was away is back. And how long to wait before a scan, and after one that failed.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::IS_TEST;
use crate::fsx::lock;

/// Wait this long after a change in the folders before scanning, so a copy of many files is
/// one scan.
pub const SETTLE: Duration = Duration::from_millis(800);

/// But no longer than this in all: a file that is written to for an hour (a recording being made) doesn't
/// keep what came meanwhile from showing.
pub const LONGEST_SETTLE: Duration = Duration::from_secs(if IS_TEST { 3 } else { 30 });

/// How often to look whether a folder that isn't there has come back: nothing tells of that.
pub const LOOK_AGAIN: Duration = Duration::from_secs(if IS_TEST { 1 } else { 30 });

/// Wait this long after a scan that failed (another program has the library locked), and twice as long
/// after each more, but never longer than the second: it may fail for ever (a full disk).
pub const TRY_AGAIN: Duration = Duration::from_millis(if IS_TEST { 300 } else { 5000 });
const LONGEST_WAIT: Duration = Duration::from_secs(5 * 60);

/// The scans that failed since one worked.
#[derive(Default)]
pub struct Failures {
    count: u32,
    /// When to try again.
    next: Option<Instant>,
}

impl Failures {
    fn wait(&self) -> Duration {
        let doubled = 2u32.saturating_pow(self.count.saturating_sub(1));
        TRY_AGAIN.saturating_mul(doubled).min(LONGEST_WAIT)
    }

    /// Another one failed. Whether it is the first.
    pub fn add(&mut self) -> bool {
        self.count += 1;
        self.next = Some(Instant::now() + self.wait());
        self.count == 1
    }

    /// Something changed in the folders: no reason to think that it works now, but the user may wait
    /// for what is new. As soon as after the first failure, however many changes there are.
    pub fn folders_changed(&mut self) {
        if let Some(next) = &mut self.next {
            *next = (*next).min(Instant::now() + TRY_AGAIN);
        }
    }

    /// Till the next try. None: the last scan worked.
    pub fn time_left(&self) -> Option<Duration> {
        self.next.map(|next| next.saturating_duration_since(Instant::now()))
    }
}

/// Whether a folder isn't there now: it can't be read, or is empty (the place where a disk that is
/// unplugged was). What was in it isn't gone then.
pub fn is_away(folder: &Path) -> bool {
    std::fs::read_dir(folder).map_or(true, |mut entries| entries.next().is_none())
}

/// What is looked at of all that happens in the folders.
#[derive(Default)]
struct Wanted {
    /// Folders with all that is in them, but what is hidden there.
    roots: HashSet<PathBuf>,
    /// Files elsewhere.
    files: HashSet<PathBuf>,
}

impl Wanted {
    fn has(&self, path: &Path) -> bool {
        self.files.contains(path) || self.roots.iter().any(|root| is_shown_in(root, path))
    }
}

/// Whether `path` is in the folder `root`, and not hidden there. (A folder that is hidden itself, chosen by the
/// user, is no reason to look away.)
pub fn is_shown_in(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|below| !is_hidden(below))
}

fn is_hidden(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::Normal(n) if n.to_string_lossy().starts_with('.')))
}

/// The folders that are watched. Dropped, it stops.
pub struct Watched {
    /// None: the system can't watch. The folders that are away are known all the same.
    watcher: Option<RecommendedWatcher>,
    folders: HashMap<PathBuf, RecursiveMode>,
    away: HashSet<PathBuf>,
    wanted: Arc<Mutex<Wanted>>,
}

impl Watched {
    /// `tell`: called, on another thread, with the folders of the files that something happened to.
    /// It says nothing of a disk that is plugged in: ask [`is_one_back`](Watched::is_one_back) now and then
    /// ([`LOOK_AGAIN`]), and [`set`](Watched::set) them again.
    pub fn start(tell: impl Fn(Vec<PathBuf>) + Send + 'static) -> Watched {
        let wanted = Arc::<Mutex<Wanted>>::default();
        let wanted_now = wanted.clone();
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if event.kind.is_access() {
                return;
            }
            let wanted = lock(&wanted_now);
            let changed = event.paths.iter().filter(|p| wanted.has(p));
            let folders: Vec<PathBuf> = changed.filter_map(|p| p.parent().map(Into::into)).collect();
            drop(wanted);
            if !folders.is_empty() {
                tell(folders);
            }
        });
        Watched { watcher: watcher.ok(), folders: HashMap::new(), away: HashSet::new(), wanted }
    }

    /// Watches `roots`, with all that is in them, and `files` elsewhere, and nothing else any more. Those that
    /// were away are watched anew.
    pub fn set(&mut self, roots: HashSet<PathBuf>, files: HashSet<PathBuf>) {
        // (But for those in one of the roots: that is watched as a whole.)
        let mut folders: HashMap<PathBuf, RecursiveMode> = files
            .iter()
            .filter_map(|file| file.parent())
            .filter(|f| f.is_absolute() && !roots.iter().any(|root| f.starts_with(root)))
            .map(|f| (f.to_path_buf(), RecursiveMode::NonRecursive))
            .collect();
        folders.extend(roots.iter().map(|root| (root.clone(), RecursiveMode::Recursive)));
        *lock(&self.wanted) = Wanted { roots, files };
        let now_away = folders.keys().filter(|f| is_away(f)).cloned().collect();
        if let Some(watcher) = &mut self.watcher {
            // One that is back is another folder than the one watched: its disk's.
            self.folders.retain(|folder, how| {
                let stays = folders.get(folder) == Some(how) && !self.away.contains(folder);
                if !stays {
                    let _ = watcher.unwatch(folder);
                }
                stays
            });
            for (new, how) in folders {
                if !self.folders.contains_key(&new) && watcher.watch(&new, how).is_ok() {
                    self.folders.insert(new, how);
                }
            }
        }
        self.away = now_away;
    }

    /// Those that weren't there, or were empty, when they were [`set`](Watched::set).
    pub fn away(&self) -> &HashSet<PathBuf> {
        &self.away
    }

    /// Whether one of those is there now. To be `set` again then.
    pub fn is_one_back(&self) -> bool {
        self.away.iter().any(|folder| !is_away(folder))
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
        let wait = |count| Failures { count, next: None }.wait();
        assert_eq!([1, 2, 3].map(wait), [TRY_AGAIN, TRY_AGAIN * 2, TRY_AGAIN * 4]);
        assert_eq!([12, 40, u32::MAX].map(wait), [LONGEST_WAIT; 3]);
        // A change in the folders shortens a long one, and many changes don't put it off.
        let mut failures = Failures { count: 11, next: None };
        failures.add();
        assert!(failures.time_left().unwrap() > TRY_AGAIN * 2);
        failures.folders_changed();
        let next = failures.next.unwrap();
        assert!(failures.time_left().unwrap() <= TRY_AGAIN);
        std::thread::sleep(Duration::from_millis(20));
        failures.folders_changed();
        assert_eq!(failures.next, Some(next));
        assert_eq!(failures.wait(), LONGEST_WAIT, "it goes on growing from there");
    }

    /// The folders told of until nothing more comes.
    fn told(changes: &Receiver<Vec<PathBuf>>) -> HashSet<PathBuf> {
        let mut all = HashSet::new();
        while let Ok(folders) = changes.recv_timeout(Duration::from_millis(500)) {
            all.extend(folders);
        }
        all
    }

    #[test]
    fn only_what_is_wanted_is_told() {
        let d = TempDir::new("watch");
        let at = |name: &str| d.path().join(name);
        for folder in [".root/sub/.hidden", "elsewhere"] {
            fs::create_dir_all(at(folder)).unwrap();
        }
        for file in [".root/a", "elsewhere/mine", "elsewhere/other"] {
            fs::write(at(file), "a").unwrap();
        }
        let (tell, changes) = channel();
        let mut watched = Watched::start(move |folders| drop(tell.send(folders)));
        watched.set([at(".root")].into(), [at("elsewhere/mine")].into());
        assert!(watched.away().is_empty());
        for quiet in [".root/sub/.hidden/b", ".root/.b", "elsewhere/other"] {
            fs::write(at(quiet), "b").unwrap();
        }
        drop(fs::read(at(".root/a")).unwrap());
        assert_eq!(told(&changes), HashSet::new());
        fs::write(at(".root/sub/b"), "b").unwrap();
        fs::write(at("elsewhere/mine"), "b").unwrap();
        assert_eq!(told(&changes), [at(".root/sub"), at("elsewhere")].into());
        watched.set([at("elsewhere")].into(), HashSet::new());
        fs::write(at(".root/sub/c"), "c").unwrap();
        fs::write(at("elsewhere/other"), "c").unwrap();
        assert_eq!(told(&changes), [at("elsewhere")].into());
    }

    /// Unplugged and plugged in again: the folder there now is watched, not the one that was.
    #[test]
    fn a_folder_that_was_away_is_watched_again() {
        let d = TempDir::new("watch-away");
        let (disk, unplugged) = (d.path().join("disk"), d.path().join("unplugged"));
        fs::create_dir(&disk).unwrap();
        fs::write(disk.join("a"), "a").unwrap();
        let (tell, changes) = channel();
        let mut watched = Watched::start(move |folders| drop(tell.send(folders)));
        let set = |watched: &mut Watched| watched.set([disk.clone()].into(), HashSet::new());
        set(&mut watched);
        fs::rename(&disk, &unplugged).unwrap();
        fs::create_dir(&disk).unwrap();
        set(&mut watched);
        assert_eq!(*watched.away(), [disk.clone()].into());
        assert!(!watched.is_one_back());
        fs::remove_dir(&disk).unwrap();
        fs::rename(&unplugged, &disk).unwrap();
        assert!(watched.is_one_back());
        set(&mut watched);
        assert!(watched.away().is_empty() && !watched.is_one_back());
        told(&changes);
        fs::write(disk.join("b"), "b").unwrap();
        assert_eq!(told(&changes), [disk].into());
    }
}
