//! Durable creation provenance. Every destructive action still needs live proof.
use super::{uncertain, PairPaths, ServerStamp};
use crate::{
    bridge::wire::rex_id,
    core::{config::RexLinkConfig, message::SendError},
    store::StoreIdentity,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

const LIMIT: u64 = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub(super) format_version: u32,
    pub(super) holder: HolderIdentity,
    pub(super) registered_label: String,
    pub(super) peer_stamp: ServerStamp,
    pub(super) session_id: String,
    pub(super) dial_block_id: String,
    pub(super) listen_block_id: String,
    pub(super) paths: PairPaths,
    pub(super) display_label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HolderIdentity {
    pub(super) host_id: String,
    pub(super) zynk_instance_id: String,
}

impl Receipt {
    pub(crate) fn session(&self) -> &str {
        &self.session_id
    }
    pub(crate) fn peer_host(&self) -> &str {
        &self.peer_stamp.host_id
    }

    pub(crate) fn validate(
        &self,
        config: &RexLinkConfig,
        store: &StoreIdentity,
    ) -> Result<(), SendError> {
        if self.format_version != 1
            || !rex_id(&self.session_id, "session:")
            || !rex_id(&self.dial_block_id, "block:")
            || !rex_id(&self.listen_block_id, "block:")
            || self.dial_block_id == self.listen_block_id
            || self.display_label.len() > 256
            || self.display_label.is_empty()
            || self.peer_stamp.validate().is_err()
        {
            return Err(self.refusal("invalid custody record", true));
        }
        if self.holder.host_id != store.backend_host_id
            || self.holder.zynk_instance_id != store.zynk_instance_id
            || config.label.as_deref() != Some(self.registered_label.as_str())
            || self.paths != PairPaths::from(config)
        {
            return Err(self.refusal(
                "custody record does not match the holder configuration",
                true,
            ));
        }
        Ok(())
    }

    pub(super) fn refusal(&self, reason: &'static str, terminal: bool) -> SendError {
        let mut error = record_error(reason, terminal);
        error.context = Some(serde_json::json!({
            "carrier_recovery_terminal":terminal,"carrier_recovery_retry":!terminal,
            "session_id":self.session_id,"outbound_path":self.paths.dial_listen,
        }));
        error
    }

    pub(super) fn read_failure(&self, mut error: SendError) -> SendError {
        let terminal = terminal(&error)
            || error
                .context
                .as_ref()
                .is_some_and(|c| c["carrier_scope_changed"] == true);
        let context = error.context.get_or_insert_with(|| serde_json::json!({}));
        if !context.is_object() {
            *context = serde_json::json!({});
        }
        context["carrier_recovery_terminal"] = terminal.into();
        context["carrier_recovery_retry"] = (!terminal).into();
        context["session_id"] = self.session_id.clone().into();
        context["outbound_path"] = self.paths.dial_listen.display().to_string().into();
        error
    }
}

pub(crate) fn record_error(reason: &'static str, terminal: bool) -> SendError {
    let mut error = uncertain(reason);
    error.context = Some(serde_json::json!({
        "carrier_recovery_terminal":terminal,
        "carrier_recovery_retry":!terminal,
    }));
    error
}

pub(crate) fn retrying(error: &SendError) -> bool {
    error
        .context
        .as_ref()
        .is_some_and(|c| c["carrier_recovery_retry"] == true)
}

pub(crate) fn terminal(error: &SendError) -> bool {
    error
        .context
        .as_ref()
        .is_some_and(|c| c["carrier_recovery_terminal"] == true)
}

pub(crate) struct ReceiptFile {
    state: PathBuf,
    path: PathBuf,
    expected: Mutex<Option<Receipt>>,
    #[cfg(test)]
    fail_stage: std::sync::atomic::AtomicU8,
}

impl ReceiptFile {
    pub(crate) fn new(state: &Path) -> Self {
        Self {
            state: state.into(),
            path: state.join("rex-link/holder-custody.json"),
            expected: Mutex::new(None),
            #[cfg(test)]
            fail_stage: std::sync::atomic::AtomicU8::new(0),
        }
    }

    fn directory(&self, create: bool) -> Result<bool, SendError> {
        let parent = self.parent()?;
        let mut current = PathBuf::new();
        if !self.state.is_absolute() {
            return Err(record_error(
                "custody record state path is not absolute",
                true,
            ));
        }
        for component in parent.components() {
            if matches!(component, Component::ParentDir) {
                return Err(record_error("custody record path is not canonical", true));
            }
            current.push(component);
            let (metadata, created) = match fs::symlink_metadata(&current) {
                Ok(metadata) => (metadata, false),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(false);
                    }
                    fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&current)
                        .map_err(|_| {
                            record_error("cannot create the private custody directory", false)
                        })?;
                    (
                        fs::symlink_metadata(&current).map_err(|_| {
                            record_error("cannot inspect the custody directory", false)
                        })?,
                        true,
                    )
                }
                Err(_) => return Err(record_error("cannot inspect the custody directory", false)),
            };
            if !metadata.is_dir()
                || metadata.file_type().is_symlink()
                || ((current == self.state || current == parent)
                    && (metadata.uid() != unsafe { libc::geteuid() }
                        || metadata.mode() & 0o7777 != 0o700))
            {
                return Err(record_error(
                    "insecure custody record directory; preserved",
                    true,
                ));
            }
            // Retry a failed directory sync too: an entry can exist before
            // its containing directory has been durably synced.
            if create && (created || current == self.state || current == parent) {
                let containing = current.parent().ok_or_else(|| {
                    record_error("custody directory has no containing directory", true)
                })?;
                File::open(containing)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|_| {
                        record_error("cannot sync the containing custody directory", false)
                    })?;
            }
        }
        Ok(true)
    }

    fn read(&self) -> Result<Option<Receipt>, SendError> {
        if !self.directory(false)? {
            return Ok(None);
        }
        // A positive no-follow observation can prove an insecure entry.
        // Failure to obtain evidence cannot prove insecurity.
        match fs::symlink_metadata(&self.path) {
            Ok(metadata) => Self::check_metadata(&metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(record_error("cannot inspect the custody record", false)),
        }
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(record_error(
                    "cannot open the custody record safely; preserved",
                    false,
                ))
            }
        };
        let metadata = file
            .metadata()
            .map_err(|_| record_error("cannot inspect the custody record", false))?;
        Self::check_metadata(&metadata)?;
        let mut bytes = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| record_error("cannot read the custody record", false))?;
        if bytes.len() as u64 > LIMIT {
            return Err(record_error("oversized custody record; preserved", true));
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| record_error("corrupt or unsupported custody record; preserved", true))
    }

    fn check_metadata(metadata: &fs::Metadata) -> Result<(), SendError> {
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o7777 != 0o600
            || metadata.len() > LIMIT
        {
            return Err(record_error(
                "insecure or oversized custody record; preserved",
                true,
            ));
        }
        Ok(())
    }

    pub(crate) fn load(&self) -> Result<Option<Receipt>, SendError> {
        let receipt = self.read()?;
        *self
            .expected
            .lock()
            .map_err(|_| record_error("custody record state is unavailable", false))? =
            receipt.clone();
        Ok(receipt)
    }

    pub(super) fn save(&self, receipt: &Receipt) -> Result<(), SendError> {
        let mut expected = self
            .expected
            .lock()
            .map_err(|_| record_error("custody record state is unavailable", false))?;
        self.directory(true)?;
        if self.read()? != *expected {
            return Err(
                receipt.refusal("custody record changed before replacement; preserved", true)
            );
        }
        let mut file = tempfile::NamedTempFile::new_in(self.parent()?)
            .map_err(|_| receipt.refusal("cannot stage custody record", false))?;
        let bytes = serde_json::to_vec(receipt)
            .map_err(|_| receipt.refusal("cannot encode custody record", true))?;
        if bytes.len() as u64 > LIMIT {
            return Err(receipt.refusal("custody record exceeds its bound", true));
        }
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .and_then(|()| file.write_all(&bytes))
            .and_then(|()| file.as_file().sync_all())
            .map_err(|_| receipt.refusal("cannot durably write custody record", false))?;
        #[cfg(test)]
        self.fail_at(1)?;
        file.persist(&self.path)
            .map_err(|_| receipt.refusal("cannot replace custody record", false))?;
        // Keep the published bytes as expected even if syncing the directory
        // fails: a retry must not overwrite an unrelated record.
        *expected = Some(receipt.clone());
        #[cfg(test)]
        self.fail_at(2)?;
        File::open(self.parent()?)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| receipt.refusal("cannot sync custody record directory", false))?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fixture_fail_stage(&self, stage: u8) {
        self.fail_stage
            .store(stage, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    fn fail_at(&self, stage: u8) -> Result<(), SendError> {
        if self.fail_stage.load(std::sync::atomic::Ordering::SeqCst) == stage {
            Err(record_error("injected custody durability failure", false))
        } else {
            Ok(())
        }
    }

    pub(crate) fn clear(&self, session: &str) -> Result<(), SendError> {
        let mut expected = self
            .expected
            .lock()
            .map_err(|_| record_error("custody record state is unavailable", false))?;
        let current = self.read()?;
        if current.as_ref().is_some_and(|r| r.session() == session) {
            if current != *expected {
                return Err(record_error(
                    "custody record changed before cleanup; preserved",
                    true,
                ));
            }
            fs::remove_file(&self.path)
                .map_err(|_| record_error("cannot remove cleaned custody record", false))?;
            File::open(self.parent()?)
                .and_then(|dir| dir.sync_all())
                .map_err(|_| record_error("cannot sync cleaned custody directory", false))?;
            *expected = None;
        }
        Ok(())
    }

    fn parent(&self) -> Result<&Path, SendError> {
        self.path
            .parent()
            .ok_or_else(|| record_error("custody record path has no parent", true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTempDir;

    #[test]
    fn auto_recovery_atomic_failures_keep_a_complete_old_or_new_receipt() {
        let root = TestTempDir::new();
        let file = ReceiptFile::new(&root.path().join("state"));
        let old = Receipt {
            format_version:1,
            holder:HolderIdentity{host_id:"host".into(),zynk_instance_id:"holder".into()},
            registered_label:"peer".into(),
            peer_stamp:serde_json::from_value(serde_json::json!({"host_id":"peer","instance_id":"epoch","pid":1,"api_revision":31})).unwrap(),
            session_id:"session:00000000-0000-0000-0000-000000000001".into(),
            dial_block_id:"block:00000000-0000-0000-0000-000000000001".into(),
            listen_block_id:"block:00000000-0000-0000-0000-000000000002".into(),
            paths:PairPaths{dial_listen:"/owned/out".into(),dial_target:"/peer/in".into(),reverse_listen:"/peer/out".into(),reverse_target:"/owned/in".into()},
            display_label:"zynk-link-holder-peer-owned_abc".into(),
        };
        file.save(&old).unwrap();
        let mut new = old.clone();
        new.session_id = "session:00000000-0000-0000-0000-000000000003".into();
        file.fixture_fail_stage(1);
        assert!(file.save(&new).is_err());
        assert_eq!(file.read().unwrap(), Some(old));
        file.fixture_fail_stage(2);
        assert!(file.save(&new).is_err());
        assert_eq!(file.read().unwrap(), Some(new.clone()));
        file.fixture_fail_stage(0);
        file.save(&new).unwrap();
        file.clear(new.session()).unwrap();
        assert!(file.read().unwrap().is_none());
    }
}
