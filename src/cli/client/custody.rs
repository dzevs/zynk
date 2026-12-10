use std::{
    ffi::CString,
    fs::{File, Metadata},
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path},
};
use tokio::net::UnixStream;

pub(super) enum SocketError {
    Connect(io::Error),
    Custody(io::Error),
}

struct CheckedPath {
    directories: Vec<(File, (u64, u64))>,
    socket: (libc::dev_t, libc::ino_t),
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub(super) async fn connect(path: &Path) -> Result<UnixStream, SocketError> {
    connect_with_peer(path, |stream| {
        #[cfg(test)]
        tests::write_early_refusal();
        peer_uid(stream)
    })
    .await
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    // Custody needs the UID, not a live peer PID after an early refusal.
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // The stream owns the descriptor; both outputs are valid for the call.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0 {
        Ok(uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    stream.peer_cred().map(|credentials| credentials.uid())
}

async fn connect_with_peer(
    path: &Path,
    peer_uid: impl FnOnce(&UnixStream) -> io::Result<u32>,
) -> Result<UnixStream, SocketError> {
    let uid = unsafe { libc::geteuid() };
    let before = inspect(path, uid).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            SocketError::Connect(error)
        } else {
            SocketError::Custody(error)
        }
    })?;
    let stream = UnixStream::connect(path)
        .await
        .map_err(SocketError::Connect)?;
    if peer_uid(&stream).map_err(SocketError::Custody)? != uid {
        return Err(SocketError::Custody(invalid(
            "v4 socket peer UID differs from this effective UID",
        )));
    }
    // Hold the original directory descriptors across connect. Rewalk from /
    // before releasing the stream: neither path custody nor the leaf inode
    // may change between inspection and connecting.
    let after = inspect(path, uid).map_err(SocketError::Custody)?;
    if before.socket != after.socket
        || !before
            .directories
            .iter()
            .map(|(_, id)| id)
            .eq(after.directories.iter().map(|(_, id)| id))
    {
        return Err(SocketError::Custody(invalid(
            "v4 socket or its directory changed while connecting",
        )));
    }
    Ok(stream)
}

fn inspect(path: &Path, uid: u32) -> io::Result<CheckedPath> {
    inspect_with_owner(path, uid, MetadataExt::uid)
}

fn inspect_with_owner(
    path: &Path,
    uid: u32,
    directory_owner: impl Fn(&Metadata) -> u32,
) -> io::Result<CheckedPath> {
    let parent = path
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| invalid("v4 socket requires an absolute path"))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("v4 socket requires a filename"))?;
    let root = File::open("/")?;
    let root_id = directory(&root, uid, parent == Path::new("/"), &directory_owner)?;
    let mut directories = vec![(root, root_id)];
    let mut components = parent.components();
    if components.next() != Some(Component::RootDir) {
        return Err(invalid("expected an absolute v4 directory"));
    }
    let mut components = components.peekable();
    while let Some(component) = components.next() {
        let Component::Normal(part) = component else {
            return Err(invalid("v4 socket cannot traverse '..'"));
        };
        if directories.len() == 64 {
            return Err(invalid("v4 socket directory traversal exceeds its bound"));
        }
        let (current, _) = directories
            .last()
            .ok_or_else(|| invalid("missing directory custody"))?;
        let part = CString::new(part.as_bytes())?;
        // Check the final directory's mode even when it cannot be opened for
        // reading. openat(O_NOFOLLOW) then pins the actual directory.
        let last = components.peek().is_none();
        if last {
            let entry = stat_at(current, &part)?;
            if entry.st_mode & libc::S_IFMT == libc::S_IFLNK {
                return Err(invalid("v4 socket path contains a symlinked directory"));
            }
            if entry.st_mode & libc::S_IFMT != libc::S_IFDIR
                || entry.st_uid != uid
                || entry.st_mode & 0o7777 != 0o700
            {
                return Err(invalid("v4 socket parent must be an owned 0700 directory"));
            }
        }
        #[cfg(target_os = "linux")]
        let access = libc::O_PATH;
        #[cfg(target_os = "macos")]
        let access = libc::O_RDONLY;
        let fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                part.as_ptr(),
                access | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                return Err(invalid(
                    "v4 socket path has a symlink or non-directory component",
                ));
            }
            return Err(error);
        }
        let opened = unsafe { File::from_raw_fd(fd) };
        let id = directory(&opened, uid, last, &directory_owner)?;
        directories.push((opened, id));
    }
    let (parent, _) = directories
        .last()
        .ok_or_else(|| invalid("missing v4 socket parent"))?;
    let leaf = stat_at(parent, &CString::new(name.as_bytes())?)?;
    if leaf.st_mode & libc::S_IFMT != libc::S_IFSOCK
        || leaf.st_uid != uid
        || leaf.st_mode & 0o7777 != 0o600
    {
        return Err(invalid(
            "v4 socket must be owned by this user, non-symlink and mode 0600",
        ));
    }
    Ok(CheckedPath {
        directories,
        socket: (leaf.st_dev, leaf.st_ino),
    })
}

fn directory(
    file: &File,
    uid: u32,
    private: bool,
    owner: &impl Fn(&Metadata) -> u32,
) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    if !meta.is_dir() || !directory_mode(owner(&meta), meta.mode(), uid, private) {
        return Err(invalid("v4 socket parent must be an owned 0700 directory"));
    }
    Ok((meta.dev(), meta.ino()))
}

fn directory_mode(owner: u32, mode: u32, uid: u32, private: bool) -> bool {
    // Only the immediate parent has an owner/mode contract. Ancestors
    // still need a no-follow walk and matching inode on both sides of connect.
    !private || owner == uid && mode & 0o7777 == 0o700
}

fn stat_at(dir: &File, name: &CString) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        Ok(unsafe { stat.assume_init() })
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        frame::{encode_json, write_frame},
        protocol::Response,
        MAX_REPLY_BYTES, TARGET_SLOT_LIMIT,
    };
    use std::{
        cell::RefCell,
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    thread_local! {
        static EARLY_REFUSAL: RefCell<Option<(UnixListener, Vec<u8>)>> = const { RefCell::new(None) };
    }

    pub(super) fn write_early_refusal() {
        if let Some((listener, bytes)) = EARLY_REFUSAL.take() {
            let (mut peer, _) = listener.accept().unwrap();
            write_frame(&mut peer, &bytes, MAX_REPLY_BYTES).unwrap();
        }
    }

    #[test]
    fn closed_peer_before_uid_lookup_preserves_status_overload() {
        use crate::cli::execution::{run_with, Locations};
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("api.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let reply = Response::for_exchange(
            "default",
            path.to_str().unwrap(),
            serde_json::json!({"command":"zynk protocol","result":"failed","code":"overloaded",
                "message":"v4 connection limit reached; nothing was dispatched"}),
        );
        let bytes = encode_json(&reply, MAX_REPLY_BYTES).unwrap();
        let locations = Locations {
            config: temp.path().join("config.toml"),
            state: temp.path().join("state"),
            socket: Ok(path),
        };
        let run = |args: &[&str]| {
            // The CLI uses a current-thread runtime. Close the accepted peer
            // at the actual UID lookup, without a timer or another thread.
            EARLY_REFUSAL.set(Some((listener.try_clone().unwrap(), bytes.clone())));
            let output = run_with(
                &args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>(),
                &locations,
            );
            assert!(EARLY_REFUSAL.take().is_none(), "UID lookup was not reached");
            output
        };
        let json = run(&["status", "--json"]);
        let human = run(&["status"]);
        let status: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        assert_eq!(json.code, 1);
        assert_eq!(human.code, 1);
        assert!(json.stderr.is_empty() && human.stderr.is_empty());
        assert_eq!(
            status["code"], "overloaded",
            "JSON: {status}\nhuman: {}",
            human.stdout
        );
        assert!(status.get("running").is_none());
        assert_eq!(status["ready"], false);
        assert_eq!(
            human.stdout.lines().next(),
            Some("daemon: unknown [overloaded]")
        );
    }

    fn call_with_queued_hello(
        mut method: crate::core::protocol::Method,
        data: serde_json::Value,
    ) -> crate::cli::client::CallError {
        use crate::cli::execution::Locations;
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("api.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let config = crate::core::config::Config::default();
        let reply = Response::for_exchange(&config.instance, path.to_str().unwrap(), data);
        EARLY_REFUSAL.set(Some((
            listener,
            encode_json(&reply, MAX_REPLY_BYTES).unwrap(),
        )));
        let locations = Locations {
            config: temp.path().join("config.toml"),
            state: temp.path().join("state"),
            socket: Ok(path),
        };
        let result = super::super::call(&mut method, &config, &locations);
        assert!(EARLY_REFUSAL.take().is_none(), "UID lookup was not reached");
        result.expect_err("peer closed before the Hello write")
    }

    fn is_original_write_error(error: &crate::cli::client::CallError) -> bool {
        use super::super::{early_refusal_write_error, frame_error};
        use crate::core::frame::FrameError;
        error.code == "local_zynk_unavailable"
            && !error.reached
            && !error.dispatched
            && !error.reported
            && [libc::EPIPE, libc::ECONNRESET, libc::EPROTOTYPE]
                .into_iter()
                .map(io::Error::from_raw_os_error)
                .filter(early_refusal_write_error)
                .any(|original| error.message == frame_error(FrameError::Io(original)).message)
    }

    #[test]
    fn hf1_unsolicited_hello_success_never_reaches_or_dispatches() {
        use crate::core::{message::SendCommand, protocol::Method};
        let error = call_with_queued_hello(
            Method::Reconcile {
                command: SendCommand::ZynkSend,
                request_id: format!("req4.{}.{}", "1".repeat(64), "2".repeat(32)),
            },
            serde_json::json!({"command":"zynk protocol","result":"ok"}),
        );
        assert!(is_original_write_error(&error), "{error:?}");
    }

    #[test]
    fn hf1_invalid_refusal_codes_preserve_the_write_error() {
        use crate::core::protocol::Method;
        let outcomes = [
            (
                "missing",
                serde_json::json!({"command":"zynk protocol","result":"failed"}),
            ),
            (
                "empty",
                serde_json::json!({"command":"zynk protocol","result":"failed","code":""}),
            ),
            (
                "non-string",
                serde_json::json!({"command":"zynk protocol","result":"failed","code":17}),
            ),
        ]
        .map(|(case, data)| (case, call_with_queued_hello(Method::Status, data)));
        assert!(
            outcomes
                .iter()
                .all(|(_, error)| is_original_write_error(error)),
            "{outcomes:?}"
        );
    }

    #[test]
    fn hf1_recovery_keeps_valid_refusals_without_an_allowlist() {
        use crate::core::protocol::Method;
        for code in ["overloaded", "future_explicit_refusal"] {
            let error = call_with_queued_hello(
                Method::Status,
                serde_json::json!({"command":"zynk protocol","result":"failed","code":code,
                    "message":"fixture refusal"}),
            );
            assert_eq!(error.code, code, "{error:?}");
            assert_eq!(error.message, "fixture refusal");
            assert!(
                error.reported && !error.reached && !error.dispatched,
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn peer_uid_query_failure_sends_zero_request_bytes() {
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("api.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let result =
            connect_with_peer(&path, |_| Err(io::Error::from_raw_os_error(libc::ENOTCONN))).await;
        assert!(
            matches!(result, Err(SocketError::Custody(error)) if error.raw_os_error() == Some(libc::ENOTCONN))
        );
        tokio::time::timeout(TARGET_SLOT_LIMIT, async {
            let (mut peer, _) = listener.accept().await.unwrap();
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }

    #[test]
    fn g3e_e9_inspect_walk_keeps_an_overflow_owned_ancestor_descriptor() {
        let temp = crate::test_support::TestTempDir::new();
        let parent = temp.path().join("private");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = parent.join("api.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let meta = std::fs::metadata(temp.path()).unwrap();
        let ancestor = (meta.dev(), meta.ino());
        let inspected = std::cell::Cell::new(false);
        let actual = inspect_with_owner(&socket, unsafe { libc::geteuid() }, |dir| {
            if (dir.dev(), dir.ino()) == ancestor {
                inspected.set(true);
                65534
            } else {
                dir.uid()
            }
        })
        .unwrap();
        assert!(inspected.get());
        assert!(actual.directories.iter().any(|(_, id)| *id == ancestor));
    }

    #[test]
    fn g3d_d1_overflow_uid_is_allowed_only_on_an_ancestor() {
        assert!(directory_mode(65534, 0o755, 1000, false));
        assert!(!directory_mode(65534, 0o700, 1000, true));
        assert!(!directory_mode(1000, 0o755, 1000, true));
        assert!(directory_mode(1000, 0o700, 1000, true));
    }

    #[tokio::test]
    async fn g3_r4_foreign_peer_uid_never_yields_a_stream_that_can_write() {
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("safe.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let result =
            connect_with_peer(&path, |_| Ok(unsafe { libc::geteuid() }.wrapping_add(1))).await;
        assert!(
            matches!(result, Err(SocketError::Custody(error)) if error.to_string().contains("peer UID"))
        );
        let (mut socket, _) = listener.accept().await.unwrap();
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn g3f_f3_post_connect_leaf_or_parent_swap_refuses_without_request_bytes() {
        for parent_swap in [false, true] {
            let temp = crate::test_support::TestTempDir::new();
            let parent = temp.path().join("private");
            std::fs::create_dir(&parent).unwrap();
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            let path = parent.join("api.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let result = connect_with_peer(&path, |_| {
                if parent_swap {
                    let previous = temp.path().join("old");
                    std::fs::rename(&parent, &previous).unwrap();
                    std::fs::create_dir(&parent).unwrap();
                    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                    // Keep the same socket inode; only its parent has changed.
                    std::fs::rename(previous.join("api.sock"), &path).unwrap();
                } else {
                    std::fs::rename(&path, parent.join("old.sock")).unwrap();
                    let _replacement = std::os::unix::net::UnixListener::bind(&path).unwrap();
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                        .unwrap();
                }
                Ok(unsafe { libc::geteuid() })
            })
            .await;
            assert!(
                matches!(result, Err(SocketError::Custody(error)) if error.to_string().contains("changed while connecting"))
            );
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn g3f_f3_unchanged_socket_releases_the_verified_stream() {
        let temp = crate::test_support::TestTempDir::new();
        let path = temp.path().join("api.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let Ok(mut client) = connect_with_peer(&path, |_| Ok(unsafe { libc::geteuid() })).await
        else {
            panic!("unchanged owned path was refused");
        };
        let (mut stream, _) = listener.accept().await.unwrap();
        client.write_all(b"owned fixture").await.unwrap();
        let mut request = [0; 13];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"owned fixture");
    }
}
