use crate::{core::MAX_REQUEST_BYTES, store::db::DbError};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(PartialEq, Eq)]
pub(super) struct Image {
    pub(super) bytes: Vec<u8>,
    mode: u32,
    device: u64,
    inode: u64,
}

pub(super) fn conflict(message: impl Into<String>) -> DbError {
    DbError::new("integration_conflict", message)
}

fn io(path: &Path, error: impl std::fmt::Display) -> DbError {
    DbError::new("integration_io", format!("{}: {error}", path.display()))
}

fn uid() -> u32 {
    // SAFETY: geteuid requires no arguments.
    unsafe { libc::geteuid() }
}

#[derive(Default)]
struct CreatedDirs(Vec<(PathBuf, u64, u64)>);

impl CreatedDirs {
    fn cleanup(&self) -> Vec<String> {
        let mut failed = Vec::new();
        for (path, device, inode) in self.0.iter().rev() {
            let existing = fs::symlink_metadata(path);
            if matches!(existing,Err(ref error) if error.kind()==ErrorKind::NotFound) {
                continue;
            }
            if !existing
                .is_ok_and(|meta| meta.is_dir() && meta.dev() == *device && meta.ino() == *inode)
            {
                failed.push(format!("directory custody changed: {}", path.display()));
                continue;
            }
            if let Err(error) = fs::remove_dir(path) {
                failed.push(format!("{}: {error}", path.display()));
            }
        }
        failed
    }
}

fn parent(path: &Path, mut created: Option<&mut CreatedDirs>) -> Result<bool, DbError> {
    let dir = path
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| conflict("integration paths must be absolute"))?;
    let mut checked = PathBuf::new();
    for part in dir.components() {
        if !matches!(part, Component::RootDir | Component::Normal(_)) {
            return Err(conflict("integration paths must not contain '..'"));
        }
        checked.push(part);
        let meta = match fs::symlink_metadata(&checked) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let Some(owned) = created.as_deref_mut() else {
                    return Ok(false);
                };
                let made = match fs::DirBuilder::new().mode(0o700).create(&checked) {
                    Ok(()) => true,
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
                    Err(error) => return Err(io(&checked, error)),
                };
                let meta = fs::symlink_metadata(&checked).map_err(|error| io(&checked, error))?;
                if made && meta.is_dir() && meta.uid() == uid() {
                    owned.0.push((checked.clone(), meta.dev(), meta.ino()));
                }
                meta
            }
            Err(error) => return Err(io(&checked, error)),
        };
        let shared_sticky_root = meta.uid() == 0 && meta.mode() & 0o1000 != 0;
        if !meta.is_dir()
            || (meta.uid() != uid() && meta.uid() != 0)
            || (meta.mode() & 0o022 != 0 && !shared_sticky_root)
        {
            return Err(conflict(format!(
                "unsafe integration directory {}; use an owned canonical path",
                checked.display()
            )));
        }
    }
    Ok(true)
}

pub(super) fn read(path: &Path) -> Result<Option<Image>, DbError> {
    if !parent(path, None)? {
        return Ok(None);
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io(path, error)),
    };
    let meta = file.metadata().map_err(|error| io(path, error))?;
    if !meta.is_file() || meta.uid() != uid() || meta.nlink() != 1 || meta.mode() & 0o022 != 0 {
        return Err(conflict(format!(
            "{} must be an owned regular file with one link",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take((MAX_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| io(path, error))?;
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(conflict("integration file exceeds 1 MiB"));
    }
    Ok(Some(Image {
        bytes,
        mode: meta.mode() & 0o777,
        device: meta.dev(),
        inode: meta.ino(),
    }))
}

fn unchanged(path: &Path, before: Option<&Image>) -> Result<(), DbError> {
    if read(path)?.as_ref() != before {
        return Err(conflict(format!(
            "{} changed during the integration edit",
            path.display()
        )));
    }
    Ok(())
}

pub(super) fn write(path: &Path, before: Option<&Image>, bytes: &[u8]) -> Result<(), DbError> {
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(conflict("updated integration file would exceed 1 MiB"));
    }
    with_parents(path, || write_file(path, before, bytes))
}

fn with_parents<T>(path: &Path, write: impl FnOnce() -> Result<T, DbError>) -> Result<T, DbError> {
    let mut created = CreatedDirs::default();
    match parent(path, Some(&mut created)).and_then(|_| write()) {
        Ok(value) => Ok(value),
        Err(error) => {
            let failed = created.cleanup();
            if failed.is_empty() {
                Err(error)
            } else {
                Err(DbError::new(
                    error.code,
                    format!(
                        "{}; new directory cleanup incomplete: {}",
                        error.message,
                        failed.join("; ")
                    ),
                ))
            }
        }
    }
}

fn write_file(path: &Path, before: Option<&Image>, bytes: &[u8]) -> Result<(), DbError> {
    let dir = path
        .parent()
        .ok_or_else(|| conflict("integration path needs a directory"))?;
    let mut scratch = tempfile::NamedTempFile::new_in(dir).map_err(|error| io(path, error))?;
    let mode = before.map_or(0o600, |prior| prior.mode);
    scratch
        .as_file()
        .set_permissions(Permissions::from_mode(mode))
        .and_then(|()| scratch.write_all(bytes))
        .and_then(|()| scratch.as_file().sync_all())
        .map_err(|error| io(path, error))?;
    unchanged(path, before)?;
    if before.is_some() {
        scratch.persist(path)
    } else {
        scratch.persist_noclobber(path)
    }
    .map_err(|error| io(path, error.error))?;
    Ok(())
}

pub(super) fn remove(path: &Path, before: &Image) -> Result<(), DbError> {
    unchanged(path, Some(before))?;
    fs::remove_file(path).map_err(|error| io(path, error))
}

pub(super) fn remove_managed_skill_dir(path: &Path) -> Result<(), DbError> {
    let Some(dir) = path
        .parent()
        .filter(|dir| dir.file_name().is_some_and(|name| name == "zynk-v4"))
    else {
        return Err(conflict("not a managed skill directory"));
    };
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(io(
            dir,
            format!("skill file removed; empty directory cleanup failed: {error}"),
        )),
    }
}

pub(super) fn backup(state: &Path, bytes: &[u8]) -> Result<PathBuf, DbError> {
    let dir = state.join("integration-backups");
    with_parents(&dir.join("hooks.json"), || backup_file(&dir, bytes))
}

fn backup_file(dir: &Path, bytes: &[u8]) -> Result<PathBuf, DbError> {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut file = tempfile::Builder::new()
        .prefix(&format!("hooks-before-{time}-"))
        .tempfile_in(dir)
        .map_err(|error| io(dir, error))?;
    file.write_all(bytes)
        .and_then(|()| File::sync_all(file.as_file()))
        .map_err(|error| io(dir, error))?;
    let (_, path) = file.keep().map_err(|error| io(dir, error.error))?;
    Ok(path)
}
