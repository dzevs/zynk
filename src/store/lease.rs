use super::db::{printable_path, DbError};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static HELD: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

pub(super) struct WriterLease {
    path: PathBuf,
    file: Option<File>,
}

impl WriterLease {
    pub(super) fn validate_path(&self) -> Result<(), DbError> {
        let meta = std::fs::symlink_metadata(&self.path)?;
        // SAFETY: geteuid has no pointer arguments or failure mode.
        let uid = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.uid() != uid || meta.nlink() != 1 {
            return Err(DbError::new(
                "db_custody_error",
                "DB must remain an owned regular file with one link; nothing was relocated",
            ));
        }
        Ok(())
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn acquire(path: &Path) -> Result<Self, DbError> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if !parent.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        let parent = parent.canonicalize()?;
        let metadata = std::fs::metadata(&parent)?;
        // SAFETY: geteuid has no pointer arguments or failure mode.
        let uid = unsafe { libc::geteuid() };
        if metadata.uid() != uid || metadata.permissions().mode() & 0o077 != 0 {
            return Err(DbError::new(
                "db_custody_error",
                format!(
                    "{} must be an owned private directory (0700)",
                    printable_path(&parent)
                ),
            ));
        }
        let name = path
            .file_name()
            .ok_or_else(|| DbError::new("db_custody_error", "DB path has no file name"))?;
        let path = parent.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() || meta.uid() != uid || meta.nlink() != 1 => {
                return Err(DbError::new(
                    "db_custody_error",
                    "DB must be an owned regular file with one link",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut held = HELD
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| DbError::new("db_writer_busy", "writer lease registry unavailable"))?;
        if !held.insert(path.clone()) {
            return Err(DbError::new(
                "db_writer_busy",
                "another writer already owns this DB",
            ));
        }
        drop(held);
        let mut lease = Self { path, file: None };
        let lock_path = lease
            .path
            .with_file_name(format!("{}.writer-lock", name.to_string_lossy()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lock_path)?;
        let actual = file.metadata()?;
        let named = std::fs::symlink_metadata(&lock_path)?;
        if !actual.is_file()
            || actual.uid() != uid
            || actual.nlink() != 1
            || actual.len() != 0
            || actual.permissions().mode() & 0o777 != 0o600
            || (actual.dev(), actual.ino()) != (named.dev(), named.ino())
        {
            return Err(DbError::new("db_custody_error", format!("{} must remain an owned 0600 empty regular file with one link; repair manually when no zynk server is running", printable_path(&lock_path))));
        }
        file.try_lock().map_err(|e| {
            DbError::new(
                "db_writer_busy",
                format!("cannot acquire {}: {e}", printable_path(&lock_path)),
            )
        })?;
        lease.file = Some(file);
        Ok(lease)
    }
}

use std::os::unix::fs::DirBuilderExt;

impl Drop for WriterLease {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
        if let Ok(mut held) = HELD.get_or_init(Mutex::default).lock() {
            held.remove(&self.path);
        }
    }
}
