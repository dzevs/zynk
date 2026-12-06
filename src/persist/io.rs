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

#[cfg(test)]
pub(super) fn save_to_path(path: &Path, snapshot: &SessionSnapshot) -> std::io::Result<()> {
    save_json_to_path(path, snapshot)
}

#[cfg(test)]
fn save_json_to_path<T: serde::Serialize>(path: &Path, snapshot: &T) -> std::io::Result<()> {
    save_json_with_ops(path, snapshot, &NativeSaveOps).map_err(SaveFailure::into_io)
}

#[derive(Debug)]
enum SaveFailure {
    BeforeReplace(std::io::Error),
    AfterReplace(std::io::Error),
}

impl SaveFailure {
    fn into_io(self) -> std::io::Error {
        match self {
            Self::BeforeReplace(err) | Self::AfterReplace(err) => err,
        }
    }
}

impl From<std::io::Error> for SaveFailure {
    fn from(err: std::io::Error) -> Self {
        Self::BeforeReplace(err)
    }
}

trait SaveOps {
    fn write_temporary(
        &self,
        temporary: &mut tempfile::NamedTempFile,
        bytes: &[u8],
    ) -> std::io::Result<()>;
    fn sync_temporary(&self, file: &std::fs::File) -> std::io::Result<()>;
    fn replace(&self, temporary: tempfile::NamedTempFile, target: &Path) -> std::io::Result<()>;
    fn sync_parent(&self, directory: &Path) -> std::io::Result<()>;
}

struct NativeSaveOps;

impl SaveOps for NativeSaveOps {
    fn write_temporary(
        &self,
        temporary: &mut tempfile::NamedTempFile,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        temporary.as_file_mut().write_all(bytes)
    }

    fn sync_temporary(&self, file: &std::fs::File) -> std::io::Result<()> {
        file.sync_all()
    }

    fn replace(&self, temporary: tempfile::NamedTempFile, target: &Path) -> std::io::Result<()> {
        temporary
            .persist(target)
            .map(|_| ())
            .map_err(|err| err.error)
    }

    fn sync_parent(&self, directory: &Path) -> std::io::Result<()> {
        crate::platform::sync_parent_directory(directory)
    }
}

fn save_json_with_ops<T: serde::Serialize>(
    path: &Path,
    snapshot: &T,
    ops: &impl SaveOps,
) -> Result<(), SaveFailure> {
    let target = resolve_write_target(path)?;
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let json = serde_json::to_string_pretty(snapshot).map_err(std::io::Error::from)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".zynk-save-")
        .suffix(".tmp")
        // Keep File::create's permissions, but require exclusive creation and retain its handle.
        .make_in(parent, |path| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
        })?;
    ops.write_temporary(&mut temporary, json.as_bytes())?;
    ops.sync_temporary(temporary.as_file())?;
    ops.replace(temporary, &target)?;
    // Replacement is already visible; a durability error must not claim rollback.
    ops.sync_parent(parent).map_err(|err| {
        SaveFailure::AfterReplace(std::io::Error::new(
            err.kind(),
            format!("session file replaced, but parent directory sync failed: {err}"),
        ))
    })
}

pub(super) fn save_to_paths(
    session_path: &Path,
    history_path: &Path,
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
) -> std::io::Result<()> {
    save_to_paths_with_ops(
        session_path,
        history_path,
        snapshot,
        history,
        &NativeSaveOps,
    )
}

fn save_to_paths_with_ops(
    session_path: &Path,
    history_path: &Path,
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    ops: &impl SaveOps,
) -> std::io::Result<()> {
    let session_error = match save_json_with_ops(session_path, snapshot, ops) {
        Ok(()) => None,
        Err(SaveFailure::BeforeReplace(err)) => return Err(err),
        Err(SaveFailure::AfterReplace(err)) => Some(err),
    };
    let history_result = if let Some(history) = history {
        save_json_with_ops(history_path, history, ops).map_err(SaveFailure::into_io)
    } else {
        clear_path(history_path)
    };
    match session_error {
        Some(err) => Err(err),
        None => history_result,
    }
}

pub(super) fn clear_path(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn save(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    report_failure: bool,
) -> std::io::Result<()> {
    let path = session_path();
    let history_path = session_history_path();
    if let Err(err) = save_to_paths(&path, &history_path, snapshot, history) {
        if report_failure {
            crate::logging::session_save_failed(&path, &err.to_string());
        }
        return Err(err);
    }
    crate::logging::session_saved(&path, snapshot.workspaces.len());
    Ok(())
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
        temporary: std::cell::RefCell<Option<PathBuf>>,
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
        fn write_temporary(
            &self,
            temporary: &mut tempfile::NamedTempFile,
            bytes: &[u8],
        ) -> std::io::Result<()> {
            let path = temporary.path();
            assert_eq!(path.parent(), self.target.parent());
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with(".zynk-save-") && name.ends_with(".tmp"));
            self.temporary.replace(Some(path.to_owned()));
            assert_eq!(bytes, self.expected);
            if self.failure == Some(SaveStage::Write) {
                temporary.as_file_mut().write_all(b"partial")?;
            }
            self.step(SaveStage::Write)?;
            NativeSaveOps.write_temporary(temporary, bytes)
        }
        fn sync_temporary(&self, file: &std::fs::File) -> std::io::Result<()> {
            assert_eq!(
                std::fs::read(self.temporary.borrow().as_ref().unwrap())?,
                self.expected
            );
            self.step(SaveStage::FileSync)?;
            NativeSaveOps.sync_temporary(file)
        }
        fn replace(
            &self,
            temporary: tempfile::NamedTempFile,
            target: &Path,
        ) -> std::io::Result<()> {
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
        let foreign = dir.path().join(".zynk-save-foreign.tmp");
        std::fs::write(&foreign, b"another writer").unwrap();
        let expected = serde_json::to_string_pretty(&next).unwrap().into_bytes();
        let ops = RecordingSaveOps {
            failure,
            calls: Default::default(),
            temporary: Default::default(),
            target: target.clone(),
            expected: expected.clone(),
        };
        let result = save_json_with_ops(&target, &next, &ops);
        if let Some(stage) = failure {
            let err = result
                .expect_err(&format!("missing injected {stage:?} failure"))
                .into_io();
            if stage == SaveStage::ParentSync {
                assert!(err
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
            !ops.temporary.borrow().as_ref().unwrap().exists(),
            "failed temporary data must be cleaned"
        );
        assert_eq!(std::fs::read(foreign).unwrap(), b"another writer");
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

    #[test]
    fn durable_save_preserves_creation_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let control = std::fs::File::create(directory.path().join("control")).unwrap();
        let target = directory.path().join("session.json");
        save_to_path(&target, &empty_snapshot()).unwrap();
        assert_eq!(
            std::fs::metadata(target).unwrap().permissions(),
            control.metadata().unwrap().permissions()
        );
    }

    struct HistorySaveOps {
        session: PathBuf,
        failure: SaveStage,
        promoted: std::cell::RefCell<Option<PathBuf>>,
    }

    impl SaveOps for HistorySaveOps {
        fn write_temporary(
            &self,
            temporary: &mut tempfile::NamedTempFile,
            bytes: &[u8],
        ) -> std::io::Result<()> {
            NativeSaveOps.write_temporary(temporary, bytes)
        }

        fn sync_temporary(&self, file: &std::fs::File) -> std::io::Result<()> {
            NativeSaveOps.sync_temporary(file)
        }

        fn replace(
            &self,
            temporary: tempfile::NamedTempFile,
            target: &Path,
        ) -> std::io::Result<()> {
            if target == self.session && self.failure == SaveStage::Replace {
                return Err(std::io::Error::other(
                    "injected session replacement failure",
                ));
            }
            NativeSaveOps.replace(temporary, target)?;
            self.promoted.replace(Some(target.to_owned()));
            Ok(())
        }

        fn sync_parent(&self, directory: &Path) -> std::io::Result<()> {
            if self.promoted.borrow().as_ref() == Some(&self.session)
                && self.failure == SaveStage::ParentSync
            {
                return Err(std::io::Error::other(
                    "injected session directory-sync failure",
                ));
            }
            NativeSaveOps.sync_parent(directory)
        }
    }

    fn history_after_session_failure(failure: SaveStage, keep_history: bool) {
        let directory = tempfile::tempdir().unwrap();
        let session = directory.path().join("session.json");
        let history = directory.path().join("session-history.json");
        save_to_paths(
            &session,
            &history,
            &empty_snapshot(),
            Some(&history_snapshot("last-good-history")),
        )
        .unwrap();
        let previous_session = std::fs::read(&session).unwrap();
        let previous_history = std::fs::read(&history).unwrap();
        let mut next = empty_snapshot();
        next.selected = 7;
        let next_history = history_snapshot("updated-history");
        let ops = HistorySaveOps {
            session: session.clone(),
            failure,
            promoted: Default::default(),
        };
        let err = save_to_paths_with_ops(
            &session,
            &history,
            &next,
            keep_history.then_some(&next_history),
            &ops,
        )
        .unwrap_err();
        if failure == SaveStage::ParentSync {
            assert_eq!(
                std::fs::read(&session).unwrap(),
                serde_json::to_vec_pretty(&next).unwrap()
            );
            if keep_history {
                assert_eq!(
                    std::fs::read(&history).unwrap(),
                    serde_json::to_vec_pretty(&next_history).unwrap(),
                    "visible replacement must still update history after a durability error"
                );
            } else {
                assert!(
                    !history.exists(),
                    "visible replacement must still clear disabled history after a durability error"
                );
            }
            assert!(err.to_string().contains(
                "session file replaced, but parent directory sync failed: injected session directory-sync failure"
            ));
        } else {
            assert_eq!(std::fs::read(session).unwrap(), previous_session);
            assert_eq!(std::fs::read(history).unwrap(), previous_history);
            assert_eq!(err.to_string(), "injected session replacement failure");
        }
    }

    #[test]
    fn durable_save_post_replace_error_still_saves_history() {
        history_after_session_failure(SaveStage::ParentSync, true);
    }

    #[test]
    fn durable_save_post_replace_error_still_clears_history() {
        history_after_session_failure(SaveStage::ParentSync, false);
    }

    #[test]
    fn durable_save_pre_replace_error_leaves_history_unchanged() {
        for keep_history in [false, true] {
            history_after_session_failure(SaveStage::Replace, keep_history);
        }
    }

    struct ConcurrentSaveOps {
        partial: bool,
        fail: bool,
        started: std::sync::mpsc::Sender<PathBuf>,
        resume: std::sync::mpsc::Receiver<()>,
        temporary: std::cell::RefCell<Option<PathBuf>>,
    }

    impl SaveOps for ConcurrentSaveOps {
        fn write_temporary(
            &self,
            temporary: &mut tempfile::NamedTempFile,
            bytes: &[u8],
        ) -> std::io::Result<()> {
            let path = temporary.path().to_owned();
            self.temporary.replace(Some(path.to_owned()));
            if !self.partial {
                return NativeSaveOps.write_temporary(temporary, bytes);
            }
            let file = temporary.as_file_mut();
            let split = bytes.len() / 2;
            file.write_all(&bytes[..split])?;
            self.started.send(path.to_owned()).unwrap();
            self.resume
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            if self.fail {
                return Err(std::io::Error::other("writer B failed before replacement"));
            }
            file.write_all(&bytes[split..])?;
            Ok(())
        }

        fn sync_temporary(&self, file: &std::fs::File) -> std::io::Result<()> {
            NativeSaveOps.sync_temporary(file)?;
            if !self.partial {
                self.started
                    .send(self.temporary.borrow().as_ref().unwrap().clone())
                    .unwrap();
                self.resume
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            }
            Ok(())
        }

        fn replace(
            &self,
            temporary: tempfile::NamedTempFile,
            target: &Path,
        ) -> std::io::Result<()> {
            NativeSaveOps.replace(temporary, target)
        }

        fn sync_parent(&self, directory: &Path) -> std::io::Result<()> {
            NativeSaveOps.sync_parent(directory)
        }
    }

    fn concurrent_save_case(symlink: bool, fail_b: bool, fail_before_a: bool) {
        use std::sync::mpsc;
        use std::time::Duration;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.json");
        let last_good = empty_snapshot();
        save_to_path(&target, &last_good).unwrap();
        let previous = std::fs::read(&target).unwrap();
        let b_target = if symlink {
            let link = directory.path().join("linked-session.json");
            std::os::unix::fs::symlink("session.json", &link).unwrap();
            link
        } else {
            target.clone()
        };
        let mut a = empty_snapshot();
        a.selected = 111;
        let a_bytes = serde_json::to_vec_pretty(&a).unwrap();
        let mut b = last_good;
        b.selected = 222;
        let b_bytes = serde_json::to_vec_pretty(&b).unwrap();
        let (a_started_tx, a_started) = mpsc::channel();
        let (a_resume, a_resume_rx) = mpsc::channel();
        let (b_started_tx, b_started) = mpsc::channel();
        let (b_resume, b_resume_rx) = mpsc::channel();
        let a_target = target.clone();
        let writer_a = std::thread::spawn(move || {
            save_json_with_ops(
                &a_target,
                &a,
                &ConcurrentSaveOps {
                    partial: false,
                    fail: false,
                    started: a_started_tx,
                    resume: a_resume_rx,
                    temporary: Default::default(),
                },
            )
        });
        let a_temporary = a_started.recv_timeout(Duration::from_secs(5)).unwrap();
        let writer_b = std::thread::spawn(move || {
            save_json_with_ops(
                &b_target,
                &b,
                &ConcurrentSaveOps {
                    partial: true,
                    fail: fail_b,
                    started: b_started_tx,
                    resume: b_resume_rx,
                    temporary: Default::default(),
                },
            )
        });
        let b_temporary = b_started.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut samples = vec![std::fs::read(&target).unwrap()];
        let a_temporary_after_b;
        let (a_result, b_result) = if fail_before_a {
            b_resume.send(()).unwrap();
            let b_result = writer_b.join().unwrap();
            a_temporary_after_b = std::fs::read(&a_temporary).ok();
            samples.push(std::fs::read(&target).unwrap());
            a_resume.send(()).unwrap();
            (writer_a.join().unwrap(), b_result)
        } else {
            a_resume.send(()).unwrap();
            let a_result = writer_a.join().unwrap();
            samples.push(std::fs::read(&target).unwrap());
            b_resume.send(()).unwrap();
            a_temporary_after_b = None;
            (a_result, writer_b.join().unwrap())
        };
        samples.push(std::fs::read(&target).unwrap());
        // Release and join both writers before assertions, including on the old shared-path bug.
        for sample in samples {
            assert!(
                [&previous, &a_bytes, &b_bytes].contains(&&sample),
                "a competing save exposed partial or empty bytes: {sample:?}"
            );
        }
        if fail_before_a {
            assert_eq!(
                a_temporary_after_b.as_ref(),
                Some(&a_bytes),
                "failed B removed or altered A's synced temporary"
            );
        }
        a_result.unwrap();
        assert_eq!(b_result.is_err(), fail_b, "{b_result:?}");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            if fail_b { a_bytes } else { b_bytes }
        );
        assert_ne!(a_temporary, b_temporary);
        assert!(!a_temporary.exists());
        assert!(!b_temporary.exists());
        if symlink {
            assert!(
                std::fs::symlink_metadata(directory.path().join("linked-session.json"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
    }

    #[test]
    fn durable_save_two_writers_never_publish_partial_bytes() {
        concurrent_save_case(false, false, false);
    }

    #[test]
    fn durable_save_two_writers_never_publish_partial_bytes_through_symlink() {
        concurrent_save_case(true, false, false);
    }

    #[test]
    fn durable_save_two_writers_failed_write_keeps_exact_promoted_bytes() {
        concurrent_save_case(false, true, false);
    }

    #[test]
    fn durable_save_two_writers_failed_write_keeps_exact_promoted_bytes_through_symlink() {
        concurrent_save_case(true, true, false);
    }

    #[test]
    fn durable_save_two_writers_failure_removes_only_its_own_temporary() {
        concurrent_save_case(false, true, true);
    }

    #[test]
    fn durable_save_two_writers_failure_removes_only_its_own_temporary_through_symlink() {
        concurrent_save_case(true, true, true);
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
            layout_fingerprint: None,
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
