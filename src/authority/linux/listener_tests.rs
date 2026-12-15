use super::*;
use crate::test_support::TestTempDir;
use std::{path::Path, time::Duration};
use tokio::{
    net::{UnixListener, UnixStream},
    process::Command,
};

const PROC: &str = "Num RefCount Protocol Flags Type St Inode Path\n\
00000000: 00000002 00000000 00010000 0001 01 1101 /tmp/rex probe.sock\n\
00000000: 00000003 00000000 00000000 0001 03 1102 /tmp/rex probe.sock\n\
00000000: 00000002 00000000 00010000 0001 01 1103 /tmp/rex probe.sock-other\n";

#[test]
fn m2_linux_rex_listener_rows_are_exact_listening_streams_and_unique() {
    let path = Path::new("/tmp/rex probe.sock");
    assert_eq!(listening_inode(PROC.as_bytes(), path).unwrap(), 1101);
    let duplicate =
        format!("{PROC}00000000: 00000002 00000000 00010000 0001 01 1104 /tmp/rex probe.sock\n");
    assert!(listening_inode(duplicate.as_bytes(), path).is_err());
    let duplicate_inode =
        format!("{PROC}00000000: 00000002 00000000 00010000 0001 01 1101 /tmp/rex probe.sock\n");
    assert!(listening_inode(duplicate_inode.as_bytes(), path).is_err());
    assert!(listening_inode(PROC.as_bytes(), Path::new("/tmp/rex")).is_err());
}

#[test]
fn m2_linux_rex_peer_must_be_ours_and_the_server_or_its_older_parent() {
    use crate::authority::principal::ProcessPrincipal;
    let uid = 501;
    let server = Snapshot {
        principal: ProcessPrincipal {
            pid: 902,
            start_time: 171,
        },
        parent: 901,
        uid,
    };
    let parent = Snapshot {
        principal: ProcessPrincipal {
            pid: 901,
            start_time: 100,
        },
        parent: 1,
        uid,
    };
    let other = Snapshot {
        principal: ProcessPrincipal {
            pid: 903,
            start_time: 100,
        },
        ..parent
    };
    let late = Snapshot {
        principal: ProcessPrincipal {
            start_time: 171,
            ..parent.principal
        },
        ..parent
    };
    assert!(listener_peer_is_valid(server, server, uid));
    assert!(listener_peer_is_valid(parent, server, uid));
    assert!(!listener_peer_is_valid(other, server, uid));
    assert!(!listener_peer_is_valid(late, server, uid));
    assert!(!listener_peer_is_valid(
        Snapshot { uid: 502, ..parent },
        server,
        uid
    ));
    assert!(!listener_peer_is_valid(parent, server, 502));
}

#[tokio::test]
async fn m2_linux_rex_connected_path_and_actual_listener_fd_are_required() {
    let temp = TestTempDir::new();
    let path = temp.path().join("rex.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let connected = UnixStream::connect(&path).await.unwrap();
    let (_accepted, _) = listener.accept().await.unwrap();
    let current = native::snapshot(std::process::id()).unwrap();
    assert_eq!(
        rex_listener_peer(&connected, &path, current).unwrap(),
        current
    );
    assert!(rex_listener_peer(&connected, &temp.path().join("wrong.sock"), current).is_err());

    let mut child = Command::new("/bin/sleep")
        .arg("10")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let child_pin = native::snapshot(child.id().unwrap()).unwrap();
    let inode = kernel_listener_inode(&path).unwrap();
    require_listener_fd(current.principal.pid, inode).unwrap();
    let fd_result = require_listener_fd(child_pin.principal.pid, inode);
    assert!(rex_listener_peer(&connected, &path, child_pin).is_err());
    child.start_kill().unwrap();
    tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(fd_result.unwrap_err().to_string().contains("does not hold"));
}

#[test]
fn rex_read_cost_vanished_fd_entry_does_not_hide_a_live_listener() {
    let entries = [
        Err(io::Error::from(io::ErrorKind::NotFound)),
        Ok(PathBuf::from("listener")),
    ];
    let mut queried = Vec::new();
    require_listener_fd_in(entries, 42, |path| {
        queried.push(path.to_owned());
        Ok(PathBuf::from("socket:[42]"))
    })
    .expect("an unrelated descriptor disappeared during enumeration");
    assert_eq!(queried, [PathBuf::from("listener")]);
}

#[test]
fn rex_read_cost_fd_vanishes_between_listing_and_readlink() {
    let entries = [Ok(PathBuf::from("gone")), Ok(PathBuf::from("listener"))];
    let mut queried = Vec::new();
    require_listener_fd_in(entries, 42, |path| {
        queried.push(path.to_owned());
        if path == Path::new("gone") {
            Err(io::Error::from(io::ErrorKind::NotFound))
        } else {
            Ok(PathBuf::from("socket:[42]"))
        }
    })
    .expect("the retained listing entry vanished before its query");
    assert_eq!(queried, [PathBuf::from("gone"), PathBuf::from("listener")]);
}

#[test]
fn rex_read_cost_vanished_listener_still_refuses() {
    let error = require_listener_fd_in([Ok(PathBuf::from("listener"))], 42, |_| {
        Err(io::Error::from(io::ErrorKind::NotFound))
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error
        .to_string()
        .contains("does not hold its primary listener inode"));
}

#[test]
fn rex_read_cost_fd_scan_preserves_non_missing_errors() {
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::InvalidData,
        io::ErrorKind::Other,
    ] {
        let error = require_listener_fd_in([Err(io::Error::from(kind))], 42, |_| {
            panic!("query must not run after a listing error")
        })
        .unwrap_err();
        assert_eq!(error.kind(), kind);
        let error = require_listener_fd_in([Ok(PathBuf::from("fd"))], 42, |_| {
            Err(io::Error::from(kind))
        })
        .unwrap_err();
        assert_eq!(error.kind(), kind);
    }
}

#[test]
fn rex_read_cost_vanished_entries_still_count_toward_max_fds() {
    let entries = std::iter::repeat_with(|| Err(io::Error::from(io::ErrorKind::NotFound)))
        .take(MAX_FDS)
        .chain(std::iter::once(Ok(PathBuf::from("listener"))));
    let error = require_listener_fd_in(entries, 42, |_| {
        panic!("a query beyond the descriptor budget is forbidden")
    })
    .unwrap_err();
    assert!(error.to_string().contains("descriptor scan exceeds"));
}
