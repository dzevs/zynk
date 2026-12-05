// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::{
    io::Write,
    path::{Path, PathBuf},
};

use tracing::warn;

use super::snapshot::{
    parse_history_snapshot, parse_snapshot, snapshot_file_version, SessionHistorySnapshot,
    SessionSnapshot, SNAPSHOT_VERSION,
};

fn session_path() -> PathBuf {
    crate::session::data_dir().join("session.json")
}

fn session_history_path() -> PathBuf {
    crate::session::data_dir().join("session-history.json")
}

// Follow symlinks manually so a write through a (possibly dangling) symlink
// lands on the target. `fs::canonicalize` requires the target to exist, which
// excludes the dangling-symlink case stow users hit on the very first save.
fn resolve_write_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..16 {
        let meta = match std::fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(_) => return Ok(current),
        };
        if !meta.file_type().is_symlink() {
            return Ok(current);
        }
        let link = std::fs::read_link(&current)?;
        current = if link.is_absolute() {
            link
        } else {
            current
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(link)
        };
    }
    Ok(current)
}

pub(super) fn save_to_path(path: &Path, snapshot: &SessionSnapshot) -> std::io::Result<()> {
    save_json_to_path(path, snapshot)
}

fn save_json_to_path<T: serde::Serialize>(path: &Path, snapshot: &T) -> std::io::Result<()> {
    save_json_with_ops(path, snapshot, &NativeSaveOps)
}

trait SaveOps {
    fn write_temporary(&self, path: &Path, bytes: &[u8]) -> std::io::Result<std::fs::File>;
    fn sync_temporary(&self, file: &std::fs::File) -> std::io::Result<()>;
    fn replace(&self, temporary: &Path, target: &Path) -> std::io::Result<()>;
    fn sync_parent(&self, directory: &Path) -> std::io::Result<()>;
}

struct NativeSaveOps;

impl SaveOps for NativeSaveOps {
    fn write_temporary(&self, path: &Path, bytes: &[u8]) -> std::io::Result<std::fs::File> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(bytes)?;
        Ok(file)
    }

    fn sync_temporary(&self, file: &std::fs::File) -> std::io::Result<()> {
        file.sync_all()
    }

    fn replace(&self, temporary: &Path, target: &Path) -> std::io::Result<()> {
        std::fs::rename(temporary, target)
    }

    fn sync_parent(&self, directory: &Path) -> std::io::Result<()> {
        crate::platform::sync_parent_directory(directory)
    }
}

fn save_json_with_ops<T: serde::Serialize>(
    path: &Path,
    snapshot: &T,
    ops: &impl SaveOps,
) -> std::io::Result<()> {
    let target = resolve_write_target(path)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(snapshot)?;
    let tmp_path = target.with_extension("json.tmp");
    let result = (|| {
        let temporary = ops.write_temporary(&tmp_path, json.as_bytes())?;
        ops.sync_temporary(&temporary)?;
        drop(temporary);
        ops.replace(&tmp_path, &target)
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    // Replacement is already visible; a durability error must not claim rollback.
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    ops.sync_parent(parent).map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!("session file replaced, but parent directory sync failed: {err}"),
        )
    })
}

pub(super) fn save_to_paths(
    session_path: &Path,
    history_path: &Path,
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
) -> std::io::Result<()> {
    save_to_path(session_path, snapshot)?;
    if let Some(history) = history {
        save_json_to_path(history_path, history)?;
    } else {
        clear_path(history_path)?;
    }
    Ok(())
}

pub(super) fn clear_path(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn save(snapshot: &SessionSnapshot, history: Option<&SessionHistorySnapshot>) {
    let path = session_path();
    let history_path = session_history_path();
    if let Err(err) = save_to_paths(&path, &history_path, snapshot, history) {
        crate::logging::session_save_failed(&path, &err.to_string());
        return;
    }
    crate::logging::session_saved(&path, snapshot.workspaces.len());
}

pub fn clear() {
    let path = session_path();
    if let Err(err) = clear_path(&path) {
        crate::logging::session_clear_failed(&path, &err.to_string());
        return;
    }
    clear_history();
    crate::logging::session_cleared(&path);
}

pub fn clear_history() {
    let path = session_history_path();
    if let Err(err) = clear_path(&path) {
        crate::logging::session_clear_failed(&path, &err.to_string());
    }
}

pub fn load() -> Option<SessionSnapshot> {
    let path = session_path();
    if !path.exists() {
        return None;
    }
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            warn!(err = %err, "failed to read session file");
            return None;
        }
    };
    match parse_snapshot(&content) {
        Ok(snapshot) => Some(snapshot),
        Err(err) => {
            if let Some(version) = snapshot_file_version(&content) {
                if version > SNAPSHOT_VERSION {
                    warn!(
                        file_version = version,
                        supported = SNAPSHOT_VERSION,
                        "session file is from a newer zynk version, ignoring"
                    );
                    return None;
                }
            }
            warn!(err = %err, "failed to parse session file, ignoring");
            None
        }
    }
}

pub fn load_history() -> Option<SessionHistorySnapshot> {
    let path = session_history_path();
    if !path.exists() {
        return None;
    }
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            warn!(err = %err, "failed to read session history file");
            return None;
        }
    };
    match parse_history_snapshot(&content) {
        Ok(snapshot) => Some(snapshot),
        Err(err) => {
            if let Some(version) = snapshot_file_version(&content) {
                if version > SNAPSHOT_VERSION {
                    warn!(
                        file_version = version,
                        supported = SNAPSHOT_VERSION,
                        "session history file is from a newer zynk version, ignoring"
                    );
                    return None;
                }
            }
            warn!(err = %err, "failed to parse session history file, ignoring");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::snapshot::{
        PaneHistorySnapshot, TabHistorySnapshot, WorkspaceHistorySnapshot,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SaveStage {
        Write,
        FileSync,
        Replace,
        ParentSync,
    }

    struct RecordingSaveOps {
        failure: Option<SaveStage>,
        calls: std::cell::RefCell<Vec<SaveStage>>,
        target: PathBuf,
        expected: Vec<u8>,
    }

    impl RecordingSaveOps {
        fn step(&self, stage: SaveStage) -> std::io::Result<()> {
            self.calls.borrow_mut().push(stage);
            if self.failure == Some(stage) {
                Err(std::io::Error::other(format!("injected {stage:?}")))
            } else {
                Ok(())
            }
        }
    }

    impl SaveOps for RecordingSaveOps {
        fn write_temporary(&self, path: &Path, bytes: &[u8]) -> std::io::Result<std::fs::File> {
            assert_eq!(path, self.target.with_extension("json.tmp"));
            assert_eq!(bytes, self.expected);
            if self.failure == Some(SaveStage::Write) {
                std::fs::write(path, b"partial")?;
            }
            self.step(SaveStage::Write)?;
            NativeSaveOps.write_temporary(path, bytes)
        }
        fn sync_temporary(&self, file: &std::fs::File) -> std::io::Result<()> {
            assert_eq!(
                std::fs::read(self.target.with_extension("json.tmp"))?,
                self.expected
            );
            self.step(SaveStage::FileSync)?;
            NativeSaveOps.sync_temporary(file)
        }
        fn replace(&self, temporary: &Path, target: &Path) -> std::io::Result<()> {
            self.step(SaveStage::Replace)?;
            NativeSaveOps.replace(temporary, target)
        }
        fn sync_parent(&self, directory: &Path) -> std::io::Result<()> {
            assert_eq!(directory, self.target.parent().unwrap());
            assert_eq!(std::fs::read(&self.target)?, self.expected);
            self.step(SaveStage::ParentSync)?;
            NativeSaveOps.sync_parent(directory)
        }
    }

    fn durable_save_case(failure: Option<SaveStage>) {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("session.json");
        let old = empty_snapshot();
        save_to_path(&target, &old).unwrap();
        let last_good = std::fs::read(&target).unwrap();
        let mut next = old;
        next.selected = 7;
        let expected = serde_json::to_string_pretty(&next).unwrap().into_bytes();
        let ops = RecordingSaveOps {
            failure,
            calls: Default::default(),
            target: target.clone(),
            expected: expected.clone(),
        };
        let result = save_json_with_ops(&target, &next, &ops);
        if let Some(stage) = failure {
            assert!(result.is_err(), "missing injected {stage:?} failure");
            if stage == SaveStage::ParentSync {
                assert!(result
                    .as_ref()
                    .unwrap_err()
                    .to_string()
                    .contains("file replaced, but parent directory sync failed"));
            }
            assert_eq!(
                std::fs::read(&target).unwrap(),
                if stage == SaveStage::ParentSync {
                    expected
                } else {
                    last_good
                }
            );
        } else {
            result.unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), expected);
            assert_eq!(
                *ops.calls.borrow(),
                [
                    SaveStage::Write,
                    SaveStage::FileSync,
                    SaveStage::Replace,
                    SaveStage::ParentSync
                ]
            );
        }
        assert!(
            !target.with_extension("json.tmp").exists(),
            "failed temporary data must be cleaned"
        );
    }

    #[test]
    fn durable_save_orders_exact_write_sync_replace_and_parent_sync() {
        durable_save_case(None);
    }
    #[test]
    fn durable_save_write_failure_preserves_last_good() {
        durable_save_case(Some(SaveStage::Write));
    }
    #[test]
    fn durable_save_file_sync_failure_preserves_last_good() {
        durable_save_case(Some(SaveStage::FileSync));
    }
    #[test]
    fn durable_save_replace_failure_preserves_last_good() {
        durable_save_case(Some(SaveStage::Replace));
    }
    #[test]
    fn durable_save_parent_sync_failure_reports_already_replaced_data() {
        durable_save_case(Some(SaveStage::ParentSync));
    }

    fn temp_session_path(name: &str) -> PathBuf {
        let unique = format!(
            "zynk-session-tests-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::env::temp_dir().join(unique).join("session.json")
    }

    fn temp_session_paths(name: &str) -> (PathBuf, PathBuf) {
        let session = temp_session_path(name);
        let history = session.with_file_name("session-history.json");
        (session, history)
    }

    fn empty_snapshot() -> SessionSnapshot {
        SessionSnapshot {
            version: SNAPSHOT_VERSION,
            workspaces: vec![],
            active: None,
            selected: 0,
            sidebar_width: Some(26),
            sidebar_section_split: Some(0.5),
            collapsed_space_keys: std::collections::HashSet::new(),
        }
    }

    fn history_snapshot(secret: &str) -> SessionHistorySnapshot {
        SessionHistorySnapshot {
            version: SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceHistorySnapshot {
                tabs: vec![TabHistorySnapshot {
                    panes: std::collections::HashMap::from([(
                        0,
                        PaneHistorySnapshot {
                            ansi: secret.to_string(),
                            lines: 1,
                        },
                    )]),
                }],
            }],
        }
    }

    #[test]
    fn save_to_paths_writes_pane_history_only_to_history_file() {
        let (session_path, history_path) = temp_session_paths("split-history");

        save_to_paths(
            &session_path,
            &history_path,
            &empty_snapshot(),
            Some(&history_snapshot("split-secret")),
        )
        .unwrap();

        let session = std::fs::read_to_string(&session_path).unwrap();
        let history = std::fs::read_to_string(&history_path).unwrap();
        assert!(!session.contains("split-secret"));
        assert!(!session.contains("history"));
        assert!(history.contains("split-secret"));
    }

    #[test]
    fn save_to_paths_removes_stale_history_when_history_is_disabled() {
        let (session_path, history_path) = temp_session_paths("clear-history");
        save_to_paths(
            &session_path,
            &history_path,
            &empty_snapshot(),
            Some(&history_snapshot("stale-secret")),
        )
        .unwrap();

        save_to_paths(&session_path, &history_path, &empty_snapshot(), None).unwrap();

        assert!(session_path.exists());
        assert!(!history_path.exists());
    }

    #[test]
    fn clear_path_removes_existing_session_file() {
        let path = temp_session_path("clear-existing");
        save_to_path(&path, &empty_snapshot()).unwrap();

        clear_path(&path).unwrap();

        assert!(!path.exists());
    }

    #[test]
    fn clear_path_ignores_missing_session_file() {
        let path = temp_session_path("clear-missing");

        clear_path(&path).unwrap();

        assert!(!path.exists());
    }

    #[test]
    fn save_to_path_preserves_existing_symlink() {
        let target = temp_session_path("symlink-target");
        let link = target.with_file_name("link.json");
        save_to_path(&target, &empty_snapshot()).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut snap = empty_snapshot();
        snap.selected = 7;
        save_to_path(&link, &snap).unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let parsed = parse_snapshot(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(parsed.selected, 7);
    }

    #[test]
    fn save_to_path_writes_through_dangling_symlink() {
        let target = temp_session_path("dangling-target");
        let link = target.with_file_name("link.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        save_to_path(&link, &empty_snapshot()).unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(target.exists());
    }

    #[test]
    fn save_to_path_resolves_relative_symlink() {
        let session = temp_session_path("relative-symlink");
        let dir = session.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let target = dir.join("real.json");
        let link = dir.join("link.json");
        std::os::unix::fs::symlink("real.json", &link).unwrap();

        save_to_path(&link, &empty_snapshot()).unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(target.exists());
    }
}
