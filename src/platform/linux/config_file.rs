// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::{
    ffi::CStr,
    fs::File,
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
};

#[cfg(test)]
mod tests;

pub(crate) fn create_config_temporary(path: &Path, private: bool) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(if private { 0o600 } else { 0o666 })
        .open(path)
}

// Linux's VFS limits xattr values and the complete name list to 64 KiB (xattr(7)).
const XATTR_LIMIT: usize = 64 * 1024;

fn names(file: &File) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; XATTR_LIMIT];
    // SAFETY: the owned fd stays open and the output buffer has the advertised size.
    let length =
        unsafe { libc::flistxattr(file.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
    if length < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOTSUP) {
            return Ok(Vec::new());
        }
        return Err(error);
    }
    bytes.truncate(length as usize);
    Ok(bytes)
}

fn value(fd: RawFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; XATTR_LIMIT];
    // SAFETY: caller holds the fd; name is NUL-terminated and bytes is writable.
    let length =
        unsafe { libc::fgetxattr(fd, name.as_ptr(), bytes.as_mut_ptr().cast(), bytes.len()) };
    if length < 0 {
        return Err(io::Error::last_os_error());
    }
    bytes.truncate(length as usize);
    Ok(bytes)
}

pub(crate) fn copy_config_access(source: &File, destination: &File) -> io::Result<()> {
    let original_names = names(source)?;
    // An inherited ACL/label must not survive when it was absent on the source.
    for bytes in names(destination)?.split_inclusive(|byte| *byte == 0) {
        if !original_names
            .split_inclusive(|byte| *byte == 0)
            .any(|name| name == bytes)
        {
            let name = CStr::from_bytes_with_nul(bytes).map_err(io::Error::other)?;
            // SAFETY: the destination is an owned staging inode and name is valid.
            if unsafe { libc::fremovexattr(destination.as_raw_fd(), name.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    for bytes in original_names.split_inclusive(|byte| *byte == 0) {
        let name = CStr::from_bytes_with_nul(bytes).map_err(io::Error::other)?;
        let original = value(source.as_raw_fd(), name)?;
        if value(destination.as_raw_fd(), name).is_ok_and(|current| current == original) {
            continue;
        }
        // SAFETY: the source bytes and name remain live; only the owned staging inode changes.
        if unsafe {
            libc::fsetxattr(
                destination.as_raw_fd(),
                name.as_ptr(),
                original.as_ptr().cast(),
                original.len(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
