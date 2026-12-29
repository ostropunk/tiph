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
    let to_c_string = |path: &Path| CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other);
    let (c_from, c_to) = (to_c_string(from)?, to_c_string(to)?);
    // SAFETY: two strings that end with a zero byte and live through the call.
    let status = unsafe { libc::renamex_np(c_from.as_ptr(), c_to.as_ptr(), libc::RENAME_EXCL) };
    if status == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// (`sync_all` has the disk empty its own memory too, which a network disk can't be asked for.)
pub fn sync(file: &File) -> io::Result<()> {
    match file.sync_all() {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL)) => {
            // SAFETY: the file is open.
            let status = unsafe { libc::fsync(file.as_raw_fd()) };
            if status == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        }
        result => result,
    }
}

/// Asks the system to read the file from the disk when it is read through `file`. (It may still use what it has in
/// memory already. But `sync`, which comes before this, waits until the disk itself has the file.)
pub fn avoid_memory(file: &File) {
    // SAFETY: the file is open, and this only changes how it is read.
    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) };
}

pub fn is_running(process_id: u32) -> bool {
    let Ok(process_id) = libc::pid_t::try_from(process_id) else { return false };
    // SAFETY: signal 0 is never sent: it only asks. (Refused: it is another user's.)
    unsafe {
        libc::kill(process_id, 0) == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

/// (All are: tags, where a download came from, and that it is to be asked about before it is opened.)
pub fn is_copied(_: &CStr) -> bool {
    true
}

pub fn attribute_names(file: &File) -> Option<Vec<u8>> {
    // SAFETY: the file is open, and `read_sized` gives a buffer of the size it says. So below.
    read_sized(|buffer, size| unsafe { libc::flistxattr(file.as_raw_fd(), buffer.cast(), size, 0) })
}

pub fn attribute(file: &File, name: &CStr) -> Option<Vec<u8>> {
    read_sized(|buffer, size| unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), buffer, size, 0, 0) })
}

/// Gives whether it worked.
pub fn set_attribute(file: &File, name: &CStr, value: &[u8]) -> bool {
    // SAFETY: the file is open, and the value is as long as it says.
    unsafe { libc::fsetxattr(file.as_raw_fd(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) == 0 }
}
