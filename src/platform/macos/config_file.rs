// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::{
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

#[cfg(test)]
mod tests;

// Public opaque ACL/filesec APIs from the supported SDK's sys/acl.h and sys/fcntl.h.
unsafe extern "C" {
    fn acl_init(count: libc::c_int) -> *mut libc::c_void;
    fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    fn acl_get_flagset_np(acl: *mut libc::c_void, flags: *mut *mut libc::c_void) -> libc::c_int;
    fn acl_add_flag_np(flags: *mut libc::c_void, flag: libc::c_uint) -> libc::c_int;
    fn filesec_init() -> *mut libc::c_void;
    fn filesec_free(security: *mut libc::c_void);
    fn filesec_set_property(
        security: *mut libc::c_void,
        property: libc::c_int,
        value: *const libc::c_void,
    ) -> libc::c_int;
    fn openx_np(
        path: *const libc::c_char,
        flags: libc::c_int,
        security: *mut libc::c_void,
    ) -> libc::c_int;
}

struct Security {
    acl: *mut libc::c_void,
    file: *mut libc::c_void,
}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: these opaque values are owned here; each nonnull allocation is freed once.
        unsafe {
            if !self.file.is_null() {
                filesec_free(self.file);
            }
            if !self.acl.is_null() {
                acl_free(self.acl);
            }
        }
    }
}

pub(crate) fn create_config_temporary(path: &Path, private: bool) -> io::Result<File> {
    if !private {
        return std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path);
    }
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: zero entries allocates a valid empty ACL; Security owns it on every return path.
    let mut security = Security {
        acl: unsafe { acl_init(0) },
        file: std::ptr::null_mut(),
    };
    if security.acl.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: filesec_init returns a fresh opaque allocation, owned by security.
    security.file = unsafe { filesec_init() };
    if security.file.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut flags = std::ptr::null_mut();
    let mode: libc::mode_t = 0o600;
    const FILESEC_MODE: libc::c_int = 4;
    const FILESEC_ACL: libc::c_int = 5;
    const ACL_FLAG_NO_INHERIT: libc::c_uint = 1 << 17;
    // SAFETY: all opaque arguments are live allocations; properties use the SDK's exact types.
    if unsafe { acl_get_flagset_np(security.acl, &mut flags) } != 0
        || unsafe { acl_add_flag_np(flags, ACL_FLAG_NO_INHERIT) } != 0
        || unsafe {
            filesec_set_property(
                security.file,
                FILESEC_MODE,
                std::ptr::from_ref(&mode).cast(),
            )
        } != 0
        || unsafe {
            filesec_set_property(
                security.file,
                FILESEC_ACL,
                std::ptr::from_ref(&security.acl).cast(),
            )
        } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // Suppress inherited grants at creation, before another process can open the temporary.
    // SAFETY: the path is NUL-terminated and Security remains live throughout openx_np.
    let fd = unsafe {
        openx_np(
            path.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            security.file,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the exclusive create returned a new descriptor which File now owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(crate) fn copy_config_access(source: &File, destination: &File) -> io::Result<()> {
    // Copy access controls/xattrs without old data or timestamps, including before any content.
    // SAFETY: both descriptors are owned and live; a null state requests the public default state.
    if unsafe {
        libc::fcopyfile(
            source.as_raw_fd(),
            destination.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
