//! Local peer custody for a live Rex carrier, not origin-agent authority.
use super::native::Snapshot;
use std::io;
use tokio::net::UnixStream;

pub(crate) struct RexStreamPeer {
    expected: Snapshot,
    #[cfg(target_os = "linux")]
    peer: super::linux::PinnedPeer,
}

impl RexStreamPeer {
    #[cfg(test)]
    pub(crate) fn fixture_stale(&mut self) {
        self.expected.principal.start_time += 1;
    }

    pub(crate) fn capture(stream: &UnixStream, expected: Snapshot) -> io::Result<Self> {
        if expected.uid == 0 || expected.uid != unsafe { libc::geteuid() } {
            return Err(mismatch());
        }
        #[cfg(target_os = "macos")]
        {
            let pid = expected.principal.pid;
            if super::native::snapshot(pid) != Some(expected) {
                return Err(mismatch());
            }
            let (peer_pid, peer_uid) = darwin_live_peer(stream)?;
            if peer_uid != expected.uid || peer_pid != pid {
                return Err(mismatch());
            }
        }
        let peer = Self {
            expected,
            #[cfg(target_os = "linux")]
            peer: super::linux::PinnedPeer::capture(stream)?,
        };
        if peer.current() {
            Ok(peer)
        } else {
            Err(mismatch())
        }
    }

    pub(crate) fn current(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.peer.current() == Some(self.expected)
        }
        #[cfg(target_os = "macos")]
        {
            // CarrierSocket retains the same authenticated fd. Darwin may
            // deny LOCAL_PEERPID once the peer closes that socket, even with
            // a complete reply queued. The fd cannot acquire a new peer.
            super::native::snapshot(self.expected.principal.pid) == Some(self.expected)
        }
    }
}

#[cfg(target_os = "macos")]
fn darwin_live_peer(stream: &UnixStream) -> io::Result<(u32, libc::uid_t)> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let mut uid = 0;
    let mut gid = 0;
    let mut pid: libc::pid_t = 0;
    let mut length = std::mem::size_of_val(&pid) as libc::socklen_t;
    // SAFETY: we own a live fd and provide correctly sized native outputs.
    if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0
        || unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut length,
            )
        } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if length as usize != std::mem::size_of_val(&pid) || pid <= 1 {
        return Err(mismatch());
    }
    Ok((pid as u32, uid))
}

fn mismatch() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Unix carrier peer differs from the live Rex PID, birth or UID",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{authority::native, test_support::TestTempDir};
    use std::os::unix::fs::PermissionsExt;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
    };

    #[cfg(target_os = "macos")]
    #[test]
    fn m3_g2_l4_darwin_carrier_uses_peerpid_not_the_effective_pid_option() {
        let implementation = include_str!("rex_stream.rs")
            .split("mod tests")
            .next()
            .unwrap();
        assert!(implementation.contains("libc::LOCAL_PEERPID"));
        assert!(implementation.contains("libc::getpeereid"));
        assert!(!implementation.contains("stream.peer_cred()"));
    }

    #[tokio::test]
    async fn m3_native_carrier_both_ends_require_the_real_peer_generation() {
        let actual = native::snapshot(std::process::id()).unwrap();
        let dir = TestTempDir::new();
        let path = dir.path().join("peer.sock");
        let socket = UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut client = UnixStream::connect(&path).await.unwrap();
        let (mut accepted, _) = socket.accept().await.unwrap();
        assert!(RexStreamPeer::capture(&client, actual).unwrap().current());
        assert!(RexStreamPeer::capture(&accepted, actual).unwrap().current());
        client.write_all(b"ok").await.unwrap();
        let mut positive = [0; 2];
        accepted.read_exact(&mut positive).await.unwrap();
        assert_eq!(&positive, b"ok");
        drop((client, accepted));

        let mut stale = actual;
        stale.principal.start_time += 1;
        let mut wrong_uid = actual;
        wrong_uid.uid = wrong_uid.uid.wrapping_add(1);
        let mut wrong_pid = actual;
        wrong_pid.principal.pid = wrong_pid.principal.pid.wrapping_add(1);
        for pin in [stale, wrong_uid, wrong_pid] {
            let mut client = UnixStream::connect(&path).await.unwrap();
            let (mut accepted, _) = socket.accept().await.unwrap();
            let outbound = RexStreamPeer::capture(&client, pin);
            let inbound = RexStreamPeer::capture(&accepted, pin);
            client.shutdown().await.unwrap();
            accepted.shutdown().await.unwrap();
            assert_eq!(accepted.read(&mut [0]).await.unwrap(), 0);
            assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
            assert!(outbound.is_err(), "outbound admitted the wrong native pin");
            assert!(inbound.is_err(), "inbound admitted the wrong native pin");
        }
    }
}
