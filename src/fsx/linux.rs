//! What `fsx` needs that is Linux's own.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::read_sized;

pub const UNSUPPORTED: &[i32] = &[libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP, libc::EPERM, libc::EMLINK];

pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let to_c_string = |path: &Path| CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other);
    let (c_from, c_to) = (to_c_string(from)?, to_c_string(to)?);
    // SAFETY: two strings that end with a zero byte and live through the call.
    let status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            c_from.as_ptr(),
            libc::AT_FDCWD,
            c_to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if status == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

pub fn sync(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Makes the system forget what it has of the file in memory, so that it is read from the disk.
pub fn avoid_memory(file: &File) {
    // SAFETY: the file is open, and this is only advice.
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
}

pub fn is_running(process_id: u32) -> bool {
    Path::new("/proc").join(process_id.to_string()).exists()
}

/// (Those of the user and of programs begin so, such as tags. The others are the system's.)
pub fn is_copied(name: &CStr) -> bool {
    name.to_bytes().starts_with(b"user.")
}

pub fn attribute_names(file: &File) -> Option<Vec<u8>> {
    // SAFETY: the file is open, and `read_sized` gives a buffer of the size it says. So below.
    read_sized(|buffer, size| unsafe { libc::flistxattr(file.as_raw_fd(), buffer.cast(), size) })
}

pub fn attribute(file: &File, name: &CStr) -> Option<Vec<u8>> {
    read_sized(|buffer, size| unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), buffer, size) })
}

/// Gives whether it worked.
pub fn set_attribute(file: &File, name: &CStr, value: &[u8]) -> bool {
    // SAFETY: the file is open, and the value is as long as it says.
    unsafe { libc::fsetxattr(file.as_raw_fd(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0) == 0 }
}
