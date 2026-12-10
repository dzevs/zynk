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
            let record = stream.peer_cred()?;
            if record.uid() != expected.uid
                || record.pid().and_then(|pid| u32::try_from(pid).ok()) != Some(pid)
            {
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
