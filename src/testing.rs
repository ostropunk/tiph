//! Helpers for tests, here and in the programs.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub mod names;
pub mod texts;

static TEMP_DIR_COUNT: AtomicUsize = AtomicUsize::new(0);

/// A fresh folder under the system's temp folder, removed again when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        let number = TEMP_DIR_COUNT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("tiph-test-{name}-{}-{number}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    /// Makes a folder on another disk than the one with the system's temp folder. It is in the
    /// folder that `TIPH_TEST_DISK` names, or else in `/dev/shm`, which Linux keeps in memory. None if there is no
    /// `/dev/shm`, or if both are the same disk: then the test is skipped.
    pub fn on_another_disk(name: &str) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let chosen_folder = std::env::var_os("TIPH_TEST_DISK");
        let memory_disk = chosen_folder.as_deref().map_or(Path::new("/dev/shm"), Path::new);
        let disk_number = |path: &Path| std::fs::metadata(path).map(|meta| meta.dev()).ok();
        if disk_number(memory_disk).is_none()
            || disk_number(memory_disk) == disk_number(&std::env::temp_dir())
        {
            assert!(chosen_folder.is_none(), "TIPH_TEST_DISK isn't another disk");
            eprintln!("no second disk here: skipped");
            return None;
        }
        let number = TEMP_DIR_COUNT.fetch_add(1, Ordering::Relaxed);
        let path = memory_disk.join(format!("tiph-test-{name}-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&path).ok()?;
        Some(TempDir(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `test` where no file can become larger than `max_bytes`, much as on a disk that is nearly full. The
/// limit goes for a whole process, so the test runs in a new one. `test_name` is the name of the test
/// function with its modules, such as "fsx::tests::a_copy": the new process runs only that one.
pub fn run_with_file_size_limit(max_bytes: u64, test_name: &str, test: impl FnOnce()) {
    const LIMITED_TEST_VAR: &str = "TIPH_TEST_LITTLE_SPACE";
    if std::env::var_os(LIMITED_TEST_VAR).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        let output = child.args(["--exact", test_name]).env(LIMITED_TEST_VAR, "1").output().unwrap();
        let test_output = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && test_output.contains("1 passed"), "{test_output}");
        return;
    }
    let limit = libc::rlimit { rlim_cur: max_bytes, rlim_max: max_bytes };
    // SAFETY: these calls only read `limit`, and the test hasn't begun. The signal is ignored so that writing
    // too much gives an error, and doesn't end the process.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
    test();
}

/// The Rust files in `code_folders` and the folders in them: their paths and text.
fn source_files(code_folders: &[&str]) -> Vec<(String, String)> {
    let mut files = vec![];
    let mut dirs: Vec<PathBuf> = code_folders.iter().map(Into::into).collect();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())).flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push((path.display().to_string(), std::fs::read_to_string(&path).unwrap()));
            }
        }
    }
    files
}
