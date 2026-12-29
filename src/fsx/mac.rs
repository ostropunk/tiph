//! What `fsx` needs that is macOS's own.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::read_sized;

pub const UNSUPPORTED: &[i32] =
    &[libc::EINVAL, libc::ENOSYS, libc::ENOTSUP, libc::EOPNOTSUPP, libc::EPERM, libc::EMLINK];

pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other);
    let (from, to) = (c(from)?, c(to)?);
    // SAFETY: two strings that end with a zero byte and live through the call.
    let done = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// (`sync_all` has the disk empty its own memory too, which a network disk can't be asked for.)
pub fn sync(file: &File) -> io::Result<()> {
    match file.sync_all() {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL)) => {
            // SAFETY: the file is open.
            let done = unsafe { libc::fsync(file.as_raw_fd()) };
            if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        }
        result => result,
    }
}

/// (A Mac can't be asked for that. But its `sync` waits until the disk itself has the file.)
pub fn forget_in_memory(_: &File) {}

pub fn is_running(process: u32) -> bool {
    let Ok(process) = libc::pid_t::try_from(process) else { return false };
    // SAFETY: signal 0 is never sent: it only asks. (Refused: it is another user's.)
    unsafe { libc::kill(process, 0) == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

/// (All: tags, where a download came from, and that it is to be asked about before it is opened.)
pub fn is_copied(_: &CStr) -> bool {
    true
}

pub fn attribute_names(of: &File) -> Option<Vec<u8>> {
    // SAFETY: the file is open, and `read_sized` gives a buffer of the size it says. So below.
    read_sized(|p, n| unsafe { libc::flistxattr(of.as_raw_fd(), p.cast(), n, 0) })
}

pub fn attribute(of: &File, name: &CStr) -> Option<Vec<u8>> {
    read_sized(|p, n| unsafe { libc::fgetxattr(of.as_raw_fd(), name.as_ptr(), p, n, 0, 0) })
}

/// Whether it could.
pub fn set_attribute(of: &File, name: &CStr, value: &[u8]) -> bool {
    // SAFETY: the file is open, and the value is as long as it says.
    unsafe { libc::fsetxattr(of.as_raw_fd(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) == 0 }
}
