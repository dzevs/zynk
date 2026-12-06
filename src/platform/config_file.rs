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
                    let other = lease
                        ._file
                        .metadata()
                        .map_err(|error| config_lock_error(path, "inspect", error))?;
                    if (metadata.dev(), metadata.ino()) == (other.dev(), other.ino()) {
                        validate_config_lock(path, &metadata)?;
                        return Ok(Arc::clone(lease));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(config_lock_error(path, "inspect", error)),
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| config_lock_error(path, "open", error))?;
    validate_config_lock(
        path,
        &file
            .metadata()
            .map_err(|error| config_lock_error(path, "inspect", error))?,
    )?;
    // The stable lock file is never unlinked; each editor owns a fresh open description.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(config_lock_error(path, "lock", io::Error::last_os_error()));
    }
    Ok(Arc::new(ConfigEditLock { _file: file }))
}

fn validate_config_lock(path: &Path, metadata: &std::fs::Metadata) -> io::Result<()> {
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_file()
        || metadata.len() != 0
        || metadata.nlink() != 1
        || metadata.uid() != uid
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(io::Error::other(format!(
            "invalid config edit lock {}: regular={}, owner uid={} (required {uid}), mode={:04o} (required 0600), bytes={} (required 0), links={} (required 1). After confirming no config edits are running, manually restore this path as an empty regular file owned by your user with mode 0600 and one link. Zynk does not repair or remove it",
            path.display(), metadata.is_file(), metadata.uid(), metadata.mode() & 0o7777,
            metadata.len(), metadata.nlink(),
        )));
    }
    Ok(())
}

fn config_lock_error(path: &Path, operation: &str, error: io::Error) -> io::Error {
    let advice = if error.kind() == io::ErrorKind::WouldBlock {
        "another config edit is in progress; finish that edit before retrying"
    } else if error.kind() == io::ErrorKind::Unsupported
        || error
            .raw_os_error()
            .is_some_and(|code| [libc::ENOSYS, libc::EOPNOTSUPP, libc::ENOTSUP].contains(&code))
    {
        "the filesystem does not support the required flock locking; use a config directory on a filesystem that supports flock; Zynk cannot safely edit configs here"
    } else {
        "check access to this path and its parent. The lock must be an empty regular file owned by your user with mode 0600 and one link, not a symlink. After confirming no config edits are running, manually restore that path or choose an accessible config directory with flock support; Zynk does not repair or remove it"
    };
    io::Error::new(
        error.kind(),
        format!(
            "cannot {operation} config edit lock {}: {error}; {advice}",
            path.display()
        ),
    )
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
    use std::os::unix::fs::PermissionsExt;

    fn assert_actionable_metadata_error(case: &str) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".zynk-config.lock");
        drop(lock_config_edit(&path, &[]).unwrap());
        match case {
            "mode" => {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap()
            }
            "bytes" => std::fs::write(&path, b"do not delete").unwrap(),
            "links" => std::fs::hard_link(&path, directory.path().join("other-link")).unwrap(),
            "regular" => {
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
            }
            _ => unreachable!(),
        }
        let before = std::fs::symlink_metadata(&path).unwrap();
        let error = lock_config_edit(&path, &[]).err().unwrap().to_string();
        let after = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            (before.ino(), before.mode(), before.len(), before.nlink()),
            (after.ino(), after.mode(), after.len(), after.nlink()),
            "the refusal changed the lease"
        );
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains(case), "{error}");
        assert!(error.contains("manually"), "{error}");
        assert!(error.contains("no config edits are running"), "{error}");
        if case == "bytes" {
            assert_eq!(std::fs::read(path).unwrap(), b"do not delete");
        }
    }

    #[test]
    fn a2_config_lease_mode_error_is_actionable() {
        assert_actionable_metadata_error("mode");
    }

    #[test]
    fn a2_config_lease_size_error_is_actionable() {
        assert_actionable_metadata_error("bytes");
    }

    #[test]
    fn a2_config_lease_link_error_is_actionable() {
        assert_actionable_metadata_error("links");
    }

    #[test]
    fn a2_config_lease_type_error_is_actionable() {
        assert_actionable_metadata_error("regular");
    }

    #[test]
    fn a2_config_lease_unsupported_error_names_the_filesystem_requirement() {
        let path = Path::new("/owned/config/.zynk-config.lock");
        for code in [libc::ENOSYS, libc::EOPNOTSUPP, libc::ENOTSUP] {
            let original = io::Error::from_raw_os_error(code);
            let expected_kind = original.kind();
            let error = config_lock_error(path, "lock", original);
            assert_eq!(error.kind(), expected_kind);
            let message = error.to_string();
            assert!(message.contains(&path.display().to_string()), "{message}");
            assert!(message.contains("filesystem does not support"), "{message}");
            assert!(message.contains("supports flock"), "{message}");
            assert!(!message.contains("retry"), "{message}");
        }
    }

    #[test]
    fn a2_config_lease_contention_names_the_held_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".zynk-config.lock");
        let _lease = lock_config_edit(&path, &[]).unwrap();
        let error = lock_config_edit(&path, &[]).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        let message = error.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(
            message.contains("finish that edit before retrying"),
            "{message}"
        );
    }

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
