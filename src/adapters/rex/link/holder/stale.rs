//! A receipt-backed permission to let Rex reclaim one proved-dead local node.
//! Zynk never unlinks a socket, and this proof cannot be made on a healthy path.
use super::*;
use crate::{adapters::rex::link::custody::record_error, authority::unix_path};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) struct StaleSocket {
    path: PathBuf,
    uid: u32,
    pin: CheckedPath,
}

impl StaleSocket {
    pub(super) async fn prove(
        path: &Path,
        uid: u32,
        deadline: Instant,
    ) -> Result<Option<Self>, SendError> {
        Self::prove_with(path, uid, deadline, || {
            tokio::time::sleep(Duration::from_millis(25))
        })
        .await
    }

    async fn prove_with<F, W>(
        path: &Path,
        uid: u32,
        deadline: Instant,
        between: F,
    ) -> Result<Option<Self>, SendError>
    where
        F: FnOnce() -> W,
        W: std::future::Future<Output = ()>,
    {
        if require_absent_leaf(path, uid).is_ok() {
            return Ok(None);
        }
        let pin = unix_path::inspect(path, uid).map_err(path_error)?;
        refused(path, deadline).await?;
        pin.verify(path, uid).map_err(path_error)?;
        timeout_at(deadline, between()).await.map_err(|_| {
            record_error(
                "stale outbound proof expired between connects; preserved",
                false,
            )
        })?;
        pin.verify(path, uid).map_err(path_error)?;
        refused(path, deadline).await?;
        pin.verify(path, uid).map_err(path_error)?;
        Ok(Some(Self {
            path: path.into(),
            uid,
            pin,
        }))
    }

    pub(super) fn verify(&self, path: &Path, uid: u32) -> Result<(), SendError> {
        if path != self.path || uid != self.uid {
            return Err(record_error(
                "stale outbound proof does not match the configured path; preserved",
                true,
            ));
        }
        self.pin.verify(path, uid).map_err(path_error)
    }
}

async fn refused(path: &Path, deadline: Instant) -> Result<(), SendError> {
    match timeout_at(deadline, tokio::net::UnixStream::connect(path)).await {
        Ok(Err(error)) if error.raw_os_error() == Some(libc::ECONNREFUSED) => Ok(()),
        Ok(Ok(_)) => Err(record_error(
            "recorded outbound socket has a live listener; preserved",
            false,
        )),
        Ok(Err(_)) => Err(record_error(
            "recorded outbound connect did not prove ECONNREFUSED; preserved",
            false,
        )),
        Err(_) => Err(record_error(
            "recorded outbound connect timed out; preserved",
            false,
        )),
    }
}

fn path_error(error: io::Error) -> SendError {
    record_error(
        "recorded outbound socket or private parent changed or is insecure; preserved",
        error.kind() == io::ErrorKind::InvalidData,
    )
}

pub(super) fn require_free_or_proved_stale(
    path: &Path,
    uid: u32,
    stale: Option<&StaleSocket>,
) -> Result<(), SendError> {
    match stale {
        Some(stale) => stale.verify(path, uid),
        None => require_absent_leaf(path, uid)
            .map_err(|_| uncertain("the local outbound Rex socket path is not free and private")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTempDir;
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    #[tokio::test]
    async fn auto_recovery_inode_swap_between_probes_refuses() {
        let root = TestTempDir::new();
        let path = root.path().join("out.sock");
        drop(UnixListener::bind(&path).unwrap());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let old = root.path().join("old.sock");
        let result = StaleSocket::prove_with(
            &path,
            unsafe { libc::geteuid() },
            RexAdapter::deadline(),
            || async {
                fs::rename(&path, &old).unwrap();
                drop(UnixListener::bind(&path).unwrap());
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            },
        )
        .await;
        assert!(
            result.is_err(),
            "inode replacement acquired stale authority"
        );
        assert!(path.exists() && old.exists());
    }

    #[tokio::test]
    async fn auto_recovery_stale_proof_does_not_follow_changed_path_or_owner() {
        let root = TestTempDir::new();
        let path = root.path().join("out.sock");
        drop(UnixListener::bind(&path).unwrap());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let uid = unsafe { libc::geteuid() };
        let proof = StaleSocket::prove(&path, uid, RexAdapter::deadline())
            .await
            .unwrap()
            .unwrap();
        assert!(proof
            .verify(&root.path().join("different.sock"), uid)
            .is_err());
        assert!(proof.verify(&path, uid.wrapping_add(1)).is_err());
        assert!(path.exists(), "the proof must not unlink");
    }
}
