use crate::{
    authority::{
        native::Snapshot,
        rex_stream::RexStreamPeer,
        unix_path::{inspect, CheckedPath},
    },
    bridge::wire::{self, Request, Response, REPLY_LIMIT, REQUEST_LIMIT},
    core::{
        frame::{read_frame_async, write_frame_async, FrameError},
        message::SendError,
    },
};
use std::{
    io,
    path::{Path, PathBuf},
};
use tokio::{
    net::UnixStream,
    time::{timeout_at, Instant},
};

/// The principal and paths come from checked Rex operations, not a frame.
pub struct CarrierIdentity {
    native: Snapshot,
    inbound: PathBuf,
    outbound: PathBuf,
}

/// Capture just after binding the dedicated local ingress and hold its
/// directory descriptors until the listener is closed.
pub struct CarrierListenerPin {
    path: PathBuf,
    path_pin: CheckedPath,
}

pub struct CarrierSocket {
    stream: UnixStream,
    peer: RexStreamPeer,
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn bad_path() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Unix socket does not match the checked Rex carrier path",
    )
}

fn unavailable() -> SendError {
    SendError {
        code: "peer_zynk_unavailable".into(),
        message: "the checked Rex carrier did not complete the peer frame".into(),
        context: None,
    }
}

fn read_failure(error: FrameError) -> SendError {
    let (code, message) = match error {
        FrameError::ProtocolMismatch => ("protocol_mismatch", "not a zynk v4 peer frame"),
        FrameError::TooLarge { .. } | FrameError::Json(_) => (
            "peer_record_invalid",
            "peer frame is invalid or outside its budget",
        ),
        FrameError::Io(_) => return unavailable(),
    };
    SendError {
        code: code.into(),
        message: message.into(),
        context: None,
    }
}

impl CarrierListenerPin {
    pub fn capture(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            path_pin: inspect(path, uid())?,
        })
    }
}

impl CarrierIdentity {
    pub(super) fn new(native: Snapshot, inbound: PathBuf, outbound: PathBuf) -> Self {
        Self {
            native,
            inbound,
            outbound,
        }
    }

    pub async fn dial(&self, deadline: Instant) -> io::Result<CarrierSocket> {
        if Instant::now() >= deadline {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        let path_pin = inspect(&self.outbound, uid())?;
        let stream = timeout_at(deadline, UnixStream::connect(&self.outbound))
            .await
            .map_err(io::Error::other)??;
        if stream.peer_addr()?.as_pathname() != Some(&self.outbound) {
            return Err(bad_path());
        }
        let peer = RexStreamPeer::capture(&stream, self.native)?;
        path_pin.verify(&self.outbound, uid())?;
        Ok(CarrierSocket { stream, peer })
    }

    pub fn accept(
        &self,
        listener: &CarrierListenerPin,
        stream: UnixStream,
    ) -> io::Result<CarrierSocket> {
        if listener.path != self.inbound
            || stream.local_addr()?.as_pathname() != Some(&listener.path)
        {
            return Err(bad_path());
        }
        let peer = RexStreamPeer::capture(&stream, self.native)?;
        listener.path_pin.verify(&listener.path, uid())?;
        Ok(CarrierSocket { stream, peer })
    }
}

impl CarrierSocket {
    async fn send<T: serde::Serialize>(
        &mut self,
        value: &T,
        limit: usize,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let bytes = wire::encode(value, limit)?;
        // Do not poll the socket even once once this exchange has expired.
        if Instant::now() >= deadline || !self.peer.current(&self.stream) {
            return Err(unavailable());
        }
        timeout_at(deadline, write_frame_async(&mut self.stream, &bytes, limit))
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())
    }

    async fn receive<T: serde::de::DeserializeOwned>(
        &mut self,
        limit: usize,
        deadline: Instant,
    ) -> Result<T, SendError> {
        if Instant::now() >= deadline || !self.peer.current(&self.stream) {
            return Err(unavailable());
        }
        let read = timeout_at(deadline, read_frame_async(&mut self.stream, limit))
            .await
            .map_err(|_| unavailable())?;
        if !self.peer.current(&self.stream) {
            return Err(unavailable());
        }
        wire::decode(&read.map_err(read_failure)?, limit)
    }

    pub async fn write_request(
        &mut self,
        value: &Request,
        deadline: Instant,
    ) -> Result<(), SendError> {
        self.send(value, REQUEST_LIMIT, deadline).await
    }

    pub async fn read_response(&mut self, deadline: Instant) -> Result<Response, SendError> {
        self.receive(REPLY_LIMIT, deadline).await
    }

    pub async fn read_request(&mut self, deadline: Instant) -> Result<Request, SendError> {
        self.receive(REQUEST_LIMIT, deadline).await
    }

    pub async fn write_response(
        &mut self,
        value: &Response,
        deadline: Instant,
    ) -> Result<(), SendError> {
        self.send(value, REPLY_LIMIT, deadline).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        authority::native,
        bridge::wire::{CarrierIds, Hello, Role, Scope},
        test_support::TestTempDir,
    };
    use std::{os::unix::fs::PermissionsExt, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
    };

    fn bind(path: &Path) -> UnixListener {
        let listen = UnixListener::bind(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        listen
    }

    fn identity(path: &Path) -> CarrierIdentity {
        CarrierIdentity::new(
            native::snapshot(std::process::id()).unwrap(),
            path.to_owned(),
            path.to_owned(),
        )
    }

    #[tokio::test]
    async fn m3_native_carrier_listener_swap_refuses_before_any_bytes() {
        let dir = TestTempDir::new();
        let path = dir.path().join("peer.sock");
        let listener = bind(&path);
        let path_pin = CarrierListenerPin::capture(&path).unwrap();
        let identity = identity(&path);
        let mut connector = UnixStream::connect(&path).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        std::fs::rename(&path, dir.path().join("old.sock")).unwrap();
        let _replacement = bind(&path);
        assert!(identity.accept(&path_pin, stream).is_err());
        assert_eq!(connector.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn m3_native_carrier_frames_preserve_protocol_refusals_and_expired_writes_send_zero() {
        let dir = TestTempDir::new();
        let path = dir.path().join("peer.sock");
        let listener = bind(&path);
        let path_pin = CarrierListenerPin::capture(&path).unwrap();
        let identity = identity(&path);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut dial = identity.dial(deadline).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut receive = identity.accept(&path_pin, stream).unwrap();
        let from = Scope {
            host_id: "origin".into(),
            rex_instance_id: "first".into(),
            zynk_instance_id: "origin-store".into(),
        };
        let to = Scope {
            host_id: "dest".into(),
            rex_instance_id: "other".into(),
            zynk_instance_id: "dest-store".into(),
        };
        let hello = Hello {
            from,
            to,
            role: Role::Holder,
            carrier: CarrierIds {
                session: "session:00000000-0000-0000-0000-000000000001".into(),
                dial: "block:00000000-0000-0000-0000-000000000001".into(),
                listen: "block:00000000-0000-0000-0000-000000000002".into(),
                owner: "client:00000000-0000-0000-0000-000000000001".into(),
            },
        };
        assert!(dial
            .write_request(&Request::Hello(hello.clone()), Instant::now())
            .await
            .is_err());
        assert_eq!(
            receive.stream.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        dial.write_request(&Request::Hello(hello.clone()), deadline)
            .await
            .unwrap();
        assert!(
            matches!(receive.read_request(deadline).await, Ok(Request::Hello(h)) if h == hello)
        );
        dial.stream.write_all(b"REX1\0\0\0\0").await.unwrap();
        assert_eq!(
            receive.read_request(deadline).await.unwrap_err().code,
            "protocol_mismatch"
        );
    }
}
