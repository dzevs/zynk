use crate::{
    core::MAX_REQUEST_BYTES,
    store::{
        cutover::rename::{atomic_rename_exchange, atomic_rename_noreplace},
        db::DbError,
    },
};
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
        let owner = meta.uid();
        #[cfg(test)]
        let owner = tests::reported_ancestor_owner(&checked, owner);
        let shared_sticky_root = owner == 0 && meta.mode() & 0o1000 != 0;
        if !meta.is_dir()
            || (owner != uid() && owner != 0)
            || (meta.mode() & 0o022 != 0 && !shared_sticky_root)
        {
            return Err(conflict(format!(
                "cannot verify integration directory custody at {}; use an owned canonical path outside the sandbox",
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
    #[cfg(test)]
    tests::after_compare(path);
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
    let stash = private_stash(dir, path)?;
    let mut scratch =
        tempfile::NamedTempFile::new_in(stash.path()).map_err(|error| io(path, error))?;
    let mode = before.map_or(0o600, |prior| prior.mode);
    scratch
        .as_file()
        .set_permissions(Permissions::from_mode(mode))
        .and_then(|()| scratch.write_all(bytes))
        .and_then(|()| scratch.as_file().sync_all())
        .map_err(|error| io(path, error))?;
    unchanged(path, before)?;
    let Some(before) = before else {
        return scratch
            .persist_noclobber(path)
            .map(|_| ())
            .map_err(|error| race_or_io(path, error.error));
    };
    let staged =
        read(scratch.path())?.ok_or_else(|| conflict("staged integration file disappeared"))?;
    let held = scratch
        .into_temp_path()
        .keep()
        .map_err(|error| io(path, error.error))?;
    // From exchange onward the private path can contain the user's bytes.
    // Do not let temporary-path Drop unlink an unverified displaced file.
    let stash = stash.keep();
    #[cfg(test)]
    tests::dirty_stash(&stash);
    if let Err(error) = atomic_rename_exchange(path, &held) {
        cleanup_after_change(
            path,
            &stash,
            &held,
            &format!("was not changed by zynk (exchange failed: {error})"),
        )?;
        return Err(race_or_io(path, error));
    }
    #[cfg(test)]
    tests::after_exchange(path, &stash);
    if matches_image(&held, before) {
        return cleanup_after_change(path, &stash, &held, "was updated");
    }
    if !matches_image(path, &staged)
        || restore_exchange(path, &held).is_err()
        || !matches_image(&held, &staged)
    {
        return Err(preserved(path, &held, matches_image(path, &staged)));
    }
    cleanup_after_change(
        path,
        &stash,
        &held,
        "changed concurrently; concurrent bytes were restored",
    )?;
    Err(conflict(format!(
        "{} changed during the integration edit; concurrent bytes restored",
        path.display()
    )))
}

pub(super) fn remove(path: &Path, before: &Image) -> Result<(), DbError> {
    let dir = path
        .parent()
        .ok_or_else(|| conflict("integration path needs a directory"))?;
    let stash = private_stash(dir, path)?;
    unchanged(path, Some(before))?;
    let held = stash.path().join("displaced");
    atomic_rename_noreplace(path, &held).map_err(|error| race_or_io(path, error))?;
    let stash = stash.keep();
    #[cfg(test)]
    tests::dirty_stash(&stash);
    #[cfg(test)]
    tests::after_move(path);
    if matches_image(&held, before) {
        return cleanup_after_change(path, &stash, &held, "was removed");
    }
    if atomic_rename_noreplace(&held, path).is_err() {
        return Err(preserved(path, &held, false));
    }
    cleanup_outcome(
        path,
        &stash,
        "changed concurrently; concurrent bytes were restored",
        fs::remove_dir(&stash).map_err(|error| io(&stash, error)),
    )?;
    Err(conflict(format!(
        "{} changed during removal; concurrent bytes restored",
        path.display()
    )))
}

fn private_stash(dir: &Path, path: &Path) -> Result<tempfile::TempDir, DbError> {
    tempfile::Builder::new()
        .prefix(".zynk-integration-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(dir)
        .map_err(|error| io(path, error))
}

fn matches_image(path: &Path, image: &Image) -> bool {
    read(path).is_ok_and(|actual| actual.as_ref() == Some(image))
}

fn race_or_io(path: &Path, error: std::io::Error) -> DbError {
    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::AlreadyExists) {
        conflict(format!(
            "{} changed during the integration edit: {error}",
            path.display()
        ))
    } else {
        io(path, error)
    }
}

fn restore_exchange(path: &Path, held: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::deny_rollback() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    atomic_rename_exchange(path, held)
}

fn preserved(path: &Path, held: &Path, staged_is_active: bool) -> DbError {
    let active = if staged_is_active {
        "the active path holds zynk's staged bytes; "
    } else {
        ""
    };
    conflict(format!(
        "concurrent change at {}; {active}displaced entry preserved at {}; inspect both paths manually",
        path.display(),
        held.display()
    ))
}

fn discard_verified(stash: &Path, held: &Path) -> Result<(), DbError> {
    fs::remove_file(held).map_err(|error| io(held, error))?;
    fs::remove_dir(stash).map_err(|error| io(stash, error))
}

fn cleanup_after_change(
    path: &Path,
    stash: &Path,
    held: &Path,
    outcome: &str,
) -> Result<(), DbError> {
    cleanup_outcome(path, stash, outcome, discard_verified(stash, held))
}

fn cleanup_outcome(
    path: &Path,
    stash: &Path,
    outcome: &str,
    result: Result<(), DbError>,
) -> Result<(), DbError> {
    result.map_err(|error| {
        DbError::new(
            error.code,
            format!(
                "{} {outcome}; staging cleanup failed at {}: {}",
                path.display(),
                stash.display(),
                error.message
            ),
        )
    })
}

pub(super) fn leftover_stash(path: &Path) -> Result<Option<PathBuf>, DbError> {
    if !parent(path, None)? {
        return Ok(None);
    }
    let dir = path
        .parent()
        .ok_or_else(|| conflict("integration path needs a directory"))?;
    for (index, entry) in fs::read_dir(dir)
        .map_err(|error| io(dir, error))?
        .enumerate()
    {
        if index == 1024 {
            return Err(conflict(format!(
                "integration staging scan limit reached at {}",
                dir.display()
            )));
        }
        let entry = entry.map_err(|error| io(dir, error))?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".zynk-integration-"))
            && entry.file_type().map_err(|error| io(dir, error))?.is_dir()
        {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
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

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    thread_local! { static CHANGE: Cell<Option<bool>> = const {Cell::new(None)}; }
    thread_local! { static RECREATE: Cell<bool> = const { Cell::new(false) }; }
    thread_local! { static WRITE_RACE: Cell<Option<WriteRace>> = const { Cell::new(None) }; }
    thread_local! { static UNMAPPED_ANCESTOR: RefCell<Option<PathBuf>> = const { RefCell::new(None) }; }
    thread_local! { static DIRTY_STASH: Cell<bool> = const { Cell::new(false) }; }
    thread_local! { static DENY_ROLLBACK: Cell<bool> = const { Cell::new(false) }; }

    #[derive(Clone, Copy)]
    pub(in crate::cli::integrations) enum WriteRace {
        NewFile,
        Deleted,
        Preserve,
        Cleanup,
    }

    pub(in crate::cli::integrations) fn inject_write_race(race: WriteRace) {
        WRITE_RACE.set(Some(race));
    }

    pub(in crate::cli::integrations) fn unmapped_ancestor(path: Option<&Path>) {
        UNMAPPED_ANCESTOR.replace(path.map(Path::to_owned));
    }

    pub(super) fn reported_ancestor_owner(path: &Path, actual: u32) -> u32 {
        if UNMAPPED_ANCESTOR.with(|ancestor| ancestor.borrow().as_deref() == Some(path)) {
            65534
        } else {
            actual
        }
    }

    pub(super) fn dirty_stash(stash: &Path) {
        if DIRTY_STASH.replace(false) {
            fs::write(stash.join("keeper"), b"owned cleanup fixture").unwrap();
        }
    }

    pub(super) fn deny_rollback() -> bool {
        DENY_ROLLBACK.replace(false)
    }

    pub(super) fn after_exchange(path: &Path, stash: &Path) {
        match WRITE_RACE.take() {
            Some(WriteRace::Preserve) => replace_with(path, b"second concurrent image"),
            Some(WriteRace::Cleanup) => fs::write(stash.join("keeper"), b"fixture").unwrap(),
            _ => {}
        }
    }

    pub(super) fn after_move(path: &Path) {
        if RECREATE.replace(false) {
            assert!(!path.exists());
            fs::write(path, b"recreated").unwrap();
        }
    }
    pub(super) fn after_compare(path: &Path) {
        match WRITE_RACE.get() {
            Some(WriteRace::NewFile) => {
                WRITE_RACE.set(None);
                fs::write(path, b"new concurrent image").unwrap();
            }
            Some(WriteRace::Deleted) => {
                WRITE_RACE.set(None);
                fs::remove_file(path).unwrap();
            }
            Some(WriteRace::Preserve) => replace_with(path, b"first concurrent image"),
            _ => {}
        }
        let Some(replace) = CHANGE.take() else {
            return;
        };
        if replace {
            replace_with(path, b"concurrent bytes");
        } else {
            fs::write(path, b"concurrent bytes").unwrap();
        }
    }

    fn replace_with(path: &Path, bytes: &[u8]) {
        let new = path.with_extension("external");
        fs::write(&new, bytes).unwrap();
        fs::rename(&new, path).unwrap();
    }

    fn concurrent_edit(remove_file: bool, replace: bool) {
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("owned.json");
        fs::write(&path, b"original").unwrap();
        let original = read(&path).unwrap().unwrap();
        CHANGE.set(Some(replace));
        let result = if remove_file {
            remove(&path, &original)
        } else {
            write(&path, Some(&original), b"managed payload")
        };
        assert!(matches!(result, Err(ref error) if error.code == "integration_conflict"),
            "concurrent edit after compare was not refused: remove={remove_file}, replace={replace}");
        assert_eq!(fs::read(&path).unwrap(), b"concurrent bytes");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn g3_r5_write_preserves_concurrent_replacement() {
        concurrent_edit(false, true);
    }
    #[test]
    fn g3_r5_write_preserves_concurrent_in_place_edit() {
        concurrent_edit(false, false);
    }
    #[test]
    fn g3_r5_remove_preserves_concurrent_replacement() {
        concurrent_edit(true, true);
    }
    #[test]
    fn g3_r5_remove_preserves_concurrent_in_place_edit() {
        concurrent_edit(true, false);
    }

    #[test]
    fn g3_r5_remove_preserves_both_images_when_restore_would_clobber() {
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("owned.json");
        fs::write(&path, b"original").unwrap();
        let original = read(&path).unwrap().unwrap();
        CHANGE.set(Some(true));
        RECREATE.set(true);
        let error = remove(&path, &original).unwrap_err();
        assert_eq!(error.code, "integration_conflict");
        assert_eq!(fs::read(&path).unwrap(), b"recreated");
        let stash = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|entry| entry.is_dir())
            .unwrap();
        assert_eq!(fs::metadata(&stash).unwrap().mode() & 0o777, 0o700);
        let preserved = stash.join("displaced");
        assert_eq!(fs::read(&preserved).unwrap(), b"concurrent bytes");
        assert!(error.message.contains(preserved.to_str().unwrap()));
    }

    #[test]
    fn g3e_e8_exchange_failure_names_its_no_change_cleanup_outcome() {
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("owned.json");
        fs::write(&path, b"original").unwrap();
        let original = read(&path).unwrap().unwrap();
        inject_write_race(WriteRace::Deleted);
        DIRTY_STASH.set(true);
        let error = write(&path, Some(&original), b"managed payload").unwrap_err();
        assert!(!path.exists());
        assert!(
            error.message.contains("was not changed by zynk"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("staging cleanup failed at"),
            "{}",
            error.message
        );
    }

    #[test]
    fn g3e_e8_restored_write_and_remove_name_restoration_if_cleanup_fails() {
        for remove_file in [false, true] {
            let temp = crate::test_support::TestTempDir::new();
            let path = temp.path().join("owned.json");
            fs::write(&path, b"original").unwrap();
            let original = read(&path).unwrap().unwrap();
            CHANGE.set(Some(true));
            DIRTY_STASH.set(true);
            let result = if remove_file {
                remove(&path, &original)
            } else {
                write(&path, Some(&original), b"managed payload")
            };
            let error = result.unwrap_err();
            assert_eq!(fs::read(&path).unwrap(), b"concurrent bytes");
            assert!(
                error.message.contains("concurrent bytes were restored"),
                "{}",
                error.message
            );
            assert!(
                error.message.contains("staging cleanup failed at"),
                "{}",
                error.message
            );
        }
    }

    #[test]
    fn g3e_e8_preserved_failure_says_when_zynk_bytes_are_at_the_active_path() {
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("owned.json");
        fs::write(&path, b"original").unwrap();
        let original = read(&path).unwrap().unwrap();
        CHANGE.set(Some(true));
        DENY_ROLLBACK.set(true);
        let error = write(&path, Some(&original), b"managed payload").unwrap_err();
        assert_eq!(error.code, "integration_conflict");
        assert!(error
            .message
            .contains("the active path holds zynk's staged bytes"));
        assert_eq!(fs::read(&path).unwrap(), b"managed payload");
        let stash = leftover_stash(&path).unwrap().unwrap();
        let held = fs::read_dir(&stash)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(fs::read(&held).unwrap(), b"concurrent bytes");
        assert!(error.message.contains(held.to_str().unwrap()));
    }

    #[test]
    fn g3e_e9_removed_file_discloses_failed_staging_cleanup() {
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("owned.json");
        fs::write(&path, b"original").unwrap();
        let original = read(&path).unwrap().unwrap();
        DIRTY_STASH.set(true);
        let error = remove(&path, &original).unwrap_err();
        assert!(!path.exists());
        assert!(
            error
                .message
                .contains("was removed; staging cleanup failed at"),
            "{}",
            error.message
        );
    }
}
