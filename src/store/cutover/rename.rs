//! Owner-authored no-replace syscall wrappers; no platform subsystem.
#[cfg(target_os = "macos")]
use std::{io, path::Path};
#[cfg(target_os = "linux")]
pub(crate) fn atomic_rename_noreplace(
    from: &std::path::Path,
    to: &std::path::Path,
) -> std::io::Result<()> {
    let (from_c, to_c) = (c_path(from)?, c_path(to)?);
    // SAFETY: both pointers are valid NUL-terminated strings that outlive the call; the kernel
    // copies them. `AT_FDCWD` resolves relative paths against the working directory, as
    // `std::fs::rename` does; `RENAME_NOREPLACE` makes the kernel fail with EEXIST instead of
    // replacing whatever entry exists at `to`.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from_c.as_ptr(),
            libc::AT_FDCWD,
            to_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn atomic_rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (c_path(from)?, c_path(to)?);
    // SAFETY: both pointers name valid NUL-terminated paths for this call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn c_path(path: &std::path::Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains a NUL byte")
    })
}

pub(crate) fn atomic_rename_exchange(
    from: &std::path::Path,
    to: &std::path::Path,
) -> std::io::Result<()> {
    let (from, to) = (c_path(from)?, c_path(to)?);
    // The kernel exchanges both directory entries or leaves both intact.
    #[cfg(target_os = "linux")]
    // SAFETY: both CString paths are NUL-terminated and live through the call.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    #[cfg(target_os = "macos")]
    // SAFETY: both CString paths are NUL-terminated and live through the call.
    let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
