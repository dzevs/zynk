use crate::store::db::DbError;
use std::{
    collections::HashMap,
    fs::{File, Metadata, OpenOptions},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::{Mutex, OnceLock},
};

static HELD: OnceLock<Mutex<HashMap<PathBuf, (u64, u64)>>> = OnceLock::new();

#[derive(Debug)]
struct NamespaceLease {
    path: PathBuf,
    file: Option<File>,
}

impl Drop for NamespaceLease {
    fn drop(&mut self) {
        let mut held = HELD
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
            drop(file);
        }
        held.remove(&self.path);
    }
}

#[derive(Debug)]
pub(super) struct BoundSocket {
    pub listener: tokio::net::UnixListener,
    path: PathBuf,
    inode: (u64, u64),
    _lease: NamespaceLease,
}

impl BoundSocket {
    pub async fn bind(path: &Path) -> Result<Self, DbError> {
        let capacity = std::mem::size_of::<libc::sockaddr_un>()
            - std::mem::offset_of!(libc::sockaddr_un, sun_path);
        if !path.is_absolute()
            || path.to_str().is_none()
            || path.as_os_str().as_bytes().len() >= capacity
        {
            return Err(DbError::new(
                "config_invalid",
                "v4 socket must be an absolute UTF-8 path within the platform Unix socket limit",
            ));
        }
        let parent = private_parent(path)?;
        let name = path
            .file_name()
            .ok_or_else(|| custody("socket path has no filename"))?;
        let path = parent.join(name);
        let previous = socket_metadata(&path)?;
        let lease =
            acquire_lease(&parent.join(format!("{}.namespace-lock", name.to_string_lossy())))?;
        if let Some(previous) = previous {
            match tokio::time::timeout(
                crate::core::TARGET_SLOT_LIMIT,
                tokio::net::UnixStream::connect(&path),
            )
            .await
            {
                Ok(Err(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) => {}
                Ok(Ok(_)) => return Err(DbError::new(
                    "namespace_busy",
                    "socket liveness connect succeeded; a listener is active; nothing was removed",
                )),
                Ok(Err(error)) => return Err(DbError::new(
                    "namespace_busy",
                    format!("socket liveness connect returned an unexpected error: {error}; liveness is uncertain; nothing was removed"),
                )),
                Err(_) => return Err(DbError::new(
                    "namespace_busy",
                    "socket liveness check timed out; liveness is uncertain; nothing was removed",
                )),
            }
            let current = socket_metadata(&path)?;
            if current.as_ref().map(inode) != Some(inode(&previous)) {
                return Err(custody(
                    "socket changed during stale-listener verification; nothing was removed",
                ));
            }
            std::fs::remove_file(&path)?;
        }
        let listener = tokio::net::UnixListener::bind(&path)?;
        let metadata = std::fs::symlink_metadata(&path)?;
        let bound = Self {
            listener,
            path,
            inode: inode(&metadata),
            _lease: lease,
        };
        std::fs::set_permissions(&bound.path, std::fs::Permissions::from_mode(0o600))?;
        if socket_metadata(&bound.path)?.as_ref().map(inode) != Some(bound.inode) {
            return Err(custody("socket changed after bind"));
        }
        Ok(bound)
    }
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path) {
            if metadata.file_type().is_socket()
                && metadata.uid() == uid()
                && inode(&metadata) == self.inode
            {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

fn inode(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}
fn custody(message: impl Into<String>) -> DbError {
    DbError::new("namespace_custody_error", message)
}
fn uid() -> u32 {
    // SAFETY: geteuid has no pointers or failure mode; this is file custody,
    // never a caller-to-agent authentication mechanism.
    unsafe { libc::geteuid() }
}

pub(super) fn private_parent(path: &Path) -> Result<PathBuf, DbError> {
    let parent = path
        .parent()
        .ok_or_else(|| custody("socket needs a private parent"))?;
    let mut current = PathBuf::new();
    for component in parent.components() {
        if matches!(component, Component::ParentDir) {
            return Err(custody("socket parents cannot contain '..'"));
        }
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
                return Err(custody(format!(
                    "{} is not a non-symlink directory; choose a private canonical v4 path",
                    current.display()
                )))
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::DirBuilder::new().mode(0o700).create(&current)?
            }
            Err(error) => return Err(error.into()),
        }
    }
    let metadata = std::fs::symlink_metadata(parent)?;
    if metadata.uid() != uid() || metadata.mode() & 0o7777 != 0o700 {
        return Err(custody(format!(
            "{} must be owned by this user and mode 0700; choose or repair the directory manually",
            parent.display()
        )));
    }
    Ok(parent.canonicalize()?)
}

fn socket_metadata(path: &Path) -> Result<Option<Metadata>, DbError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() && metadata.uid() == uid() && metadata.mode() & 0o777 == 0o600 => Ok(Some(metadata)),
        Ok(_) => Err(custody(format!("{} must be an owned 0600 socket, never a symlink or another file; nothing was repaired", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn validate_lease(path: &Path, metadata: &Metadata) -> Result<(), DbError> {
    if !metadata.is_file()
        || metadata.uid() != uid()
        || metadata.mode() & 0o777 != 0o600
        || metadata.nlink() != 1
        || metadata.len() != 0
    {
        return Err(custody(format!("{} must be an owned empty 0600 regular file with one link; repair manually only when no v4 daemon is running",path.display())));
    }
    Ok(())
}

fn acquire_lease(path: &Path) -> Result<NamespaceLease, DbError> {
    let mut held = HELD
        .get_or_init(Mutex::default)
        .lock()
        .map_err(|_| custody("namespace lease registry unavailable"))?;
    let named = match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            validate_lease(path, &metadata)?;
            Some(metadata)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    // Check before opening: closing a second descriptor must not release an
    // existing process lock on filesystems emulating flock with POSIX locks.
    if held.contains_key(path)
        || named
            .as_ref()
            .is_some_and(|metadata| held.values().any(|id| *id == inode(metadata)))
    {
        return Err(DbError::new(
            "namespace_busy",
            "another v4 daemon owns this namespace",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    validate_lease(path, &metadata)?;
    let named = std::fs::symlink_metadata(path)?;
    if inode(&metadata) != inode(&named) {
        return Err(custody("namespace lease path changed while opening"));
    }
    file.try_lock().map_err(|error| DbError::new("namespace_busy",format!("cannot lock {}: {error}; another daemon may own it or the filesystem may not support locking",path.display())))?;
    held.insert(path.into(), inode(&metadata));
    Ok(NamespaceLease {
        path: path.into(),
        file: Some(file),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTempDir;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    #[tokio::test]
    async fn namespace_live_listener_refusal_names_connect_success_and_keeps_the_socket() {
        let temp = TestTempDir::new();
        let path = temp.path().join("api.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let before = std::fs::symlink_metadata(&path).unwrap();
        let error = BoundSocket::bind(&path).await.unwrap_err();
        assert_eq!(error.code, "namespace_busy");
        assert!(error.message.contains("connect succeeded"), "{error:?}");
        let after = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(inode(&before), inode(&after));
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
        drop(listener);
    }

    #[tokio::test]
    async fn namespace_socket_is_private_single_owner_and_removed_on_owned_drop() {
        let temp = TestTempDir::new();
        let path = temp.path().join("ns/api.sock");
        let bound = BoundSocket::bind(&path).await.unwrap();
        assert_eq!(
            std::fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let error = BoundSocket::bind(&path).await.unwrap_err();
        assert_eq!(error.code, "namespace_busy");
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
        drop(bound);
        assert!(!path.exists());
        let rebound = BoundSocket::bind(&path).await.unwrap();
        drop(rebound);
    }

    #[tokio::test]
    async fn namespace_only_reclaims_a_stale_owned_socket_and_never_unlinks_a_replacement() {
        const CHILD: &str = "ZYNK_V4_TEST_STALE_SOCKET";
        if std::env::var_os(CHILD).is_none() {
            // A sibling test can fork while the listener is alive. CLOEXEC
            // closes its inherited copy only at exec, not at our drop below.
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "service::socket::tests::namespace_only_reclaims_a_stale_owned_socket_and_never_unlinks_a_replacement", "--nocapture"])
                .env(CHILD, "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn().unwrap();
            let limit = std::time::Instant::now() + crate::core::TARGET_SLOT_LIMIT;
            loop {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                if std::time::Instant::now() >= limit {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("isolated stale-socket fixture exceeded its bound");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let temp = TestTempDir::new();
        let path = temp.path().join("api.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let bound = BoundSocket::bind(&path).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        let replacement = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let before = std::fs::symlink_metadata(&path).unwrap();
        drop(bound);
        let after = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
        drop(replacement);
    }

    #[tokio::test]
    async fn namespace_unsafe_paths_refuse_without_repair_or_following_links() {
        let temp = TestTempDir::new();
        let sentinel = temp.path().join("sentinel");
        std::fs::write(&sentinel, "do not change").unwrap();
        let path = temp.path().join("api.sock");
        symlink(&sentinel, &path).unwrap();
        assert_eq!(
            BoundSocket::bind(&path).await.unwrap_err().code,
            "namespace_custody_error"
        );
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "do not change");
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        let public = temp.path().join("public");
        std::fs::create_dir(&public).unwrap();
        std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            BoundSocket::bind(&public.join("api.sock"))
                .await
                .unwrap_err()
                .code,
            "namespace_custody_error"
        );
        assert_eq!(std::fs::metadata(&public).unwrap().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read_dir(&public).unwrap().count(), 0);
        assert_eq!(
            BoundSocket::bind(&temp.path().join("x".repeat(120)))
                .await
                .unwrap_err()
                .code,
            "config_invalid"
        );
    }

    #[tokio::test]
    async fn g3e_e7_server_refuses_a_setgid_socket_parent_without_repair() {
        let temp = TestTempDir::new();
        let parent = temp.path().join("setgid");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o2700)).unwrap();
        assert_eq!(std::fs::metadata(&parent).unwrap().mode() & 0o7777, 0o2700);
        let error = BoundSocket::bind(&parent.join("api.sock"))
            .await
            .unwrap_err();
        assert_eq!(error.code, "namespace_custody_error");
        assert!(error.message.contains("mode 0700"));
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
        assert_eq!(std::fs::metadata(&parent).unwrap().mode() & 0o7777, 0o2700);
    }

    #[tokio::test]
    async fn namespace_rejects_an_explicit_symlinked_parent_with_canonical_path_hint() {
        let temp = TestTempDir::new();
        let actual = temp.path().join("actual");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&actual)
            .unwrap();
        let alias = temp.path().join("alias");
        symlink(&actual, &alias).unwrap();

        let error = BoundSocket::bind(&alias.join("api.sock"))
            .await
            .unwrap_err();
        assert_eq!(error.code, "namespace_custody_error");
        assert!(
            error.message.contains("choose a private canonical v4 path"),
            "{error:?}"
        );
        assert_eq!(std::fs::read_link(&alias).unwrap(), actual);
        assert!(!actual.join("api.sock").exists());
    }
}
