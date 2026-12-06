// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::{
    fs::File,
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    sync::Arc,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigTargetIdentity {
    device: u64,
    inode: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    changed: (i64, i64),
    modified: (i64, i64),
    length: u64,
}

pub(crate) struct ConfigEditLock {
    _file: File,
}

impl ConfigEditLock {
    pub(crate) fn is_file(&self, file: &File) -> io::Result<bool> {
        let held = self._file.metadata()?;
        let target = file.metadata()?;
        Ok((held.dev(), held.ino()) == (target.dev(), target.ino()))
    }
}

pub(crate) fn lock_config_edit(
    path: &Path,
    held: &[Arc<ConfigEditLock>],
) -> io::Result<Arc<ConfigEditLock>> {
    // A transient open/close can release NFS-emulated POSIX locks; reuse before opening.
    if !held.is_empty() {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                for lease in held {
                    let other = lease._file.metadata()?;
                    if (metadata.dev(), metadata.ino()) == (other.dev(), other.ino()) {
                        validate_config_lock(&metadata)?;
                        return Ok(Arc::clone(lease));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)?;
    validate_config_lock(&file.metadata()?)?;
    // The stable lock file is never unlinked; each editor owns a fresh open description.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        return Err(io::Error::new(
            error.kind(),
            format!("config edit is already in progress or unavailable; retry: {error}"),
        ));
    }
    Ok(Arc::new(ConfigEditLock { _file: file }))
}

fn validate_config_lock(metadata: &std::fs::Metadata) -> io::Result<()> {
    if !metadata.is_file()
        || metadata.len() != 0
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(io::Error::other(
            "config edit lock is not a private owned regular file",
        ));
    }
    Ok(())
}

pub(crate) fn config_target_identity(file: &File) -> io::Result<ConfigTargetIdentity> {
    let metadata = file.metadata()?;
    Ok(ConfigTargetIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        mode: metadata.mode(),
        uid: metadata.uid(),
        gid: metadata.gid(),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        length: metadata.len(),
    })
}

pub(crate) fn open_config_target(path: &Path) -> io::Result<Option<File>> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other(format!(
            "cannot update {}: config is not a regular file",
            path.display()
        )));
    }
    if metadata.nlink() != 1 {
        return Err(io::Error::other(format!(
            "cannot update {}: config has multiple hard links; use a separate file or a symlink before retrying",
            path.display()
        )));
    }
    Ok(Some(file))
}

pub(crate) fn prepare_config_metadata(source: &File, destination: &File) -> io::Result<()> {
    let original = source.metadata()?;
    let current = destination.metadata()?;
    if (original.uid(), original.gid()) != (current.uid(), current.gid()) {
        // SAFETY: both descriptors stay owned and open; chown precedes mode/ACL restoration.
        if unsafe { libc::fchown(destination.as_raw_fd(), original.uid(), original.gid()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    finish_config_metadata(source, destination)
}

pub(crate) fn finish_config_metadata(source: &File, destination: &File) -> io::Result<()> {
    let original = source.metadata()?;
    // Content writes can clear privileged attributes or mode bits. Reapply after data too.
    super::copy_config_access(source, destination)?;
    destination.set_permissions(original.permissions())?;
    let current = destination.metadata()?;
    if (current.mode(), current.uid(), current.gid())
        != (original.mode(), original.uid(), original.gid())
    {
        return Err(io::Error::other(
            "config mode or ownership cannot be preserved",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posix_write_lock(file: &File) -> io::Result<()> {
        // SAFETY: the zeroed structure contains only integer fields; the owned fd stays open.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[test]
    fn a2_config_lease_posix_probe() {
        let Some(path) = std::env::var_os("ZYNK_TEST_CONFIG_LOCK_PROBE") else {
            return;
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let error =
            posix_write_lock(&file).expect_err("the parent lost its process-associated lock");
        assert!(
            matches!(error.raw_os_error(), Some(libc::EACCES | libc::EAGAIN)),
            "{error}"
        );
    }

    fn assert_posix_contender_blocked(path: &Path) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "platform::config_file::tests::a2_config_lease_posix_probe",
                "--nocapture",
            ])
            .env("ZYNK_TEST_CONFIG_LOCK_PROBE", path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "owned contender failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn a2_config_lease_reuse_preserves_process_associated_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".zynk-config.lock");
        let lease = lock_config_edit(&path, &[]).unwrap();
        // Model NFS's POSIX backing lock without requiring a network filesystem.
        assert_eq!(
            unsafe { libc::flock(lease._file.as_raw_fd(), libc::LOCK_UN) },
            0
        );
        posix_write_lock(&lease._file).unwrap();
        assert_posix_contender_blocked(&path);
        let reused = lock_config_edit(&path, &[Arc::clone(&lease)]).unwrap();
        assert!(Arc::ptr_eq(&lease, &reused));
        assert_posix_contender_blocked(&path);
    }
}
