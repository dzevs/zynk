use super::holder::HolderPair;
use crate::{
    authority::{
        native::Snapshot,
        rex_stream::RexStreamPeer,
        unix_path::{inspect, CheckedPath},
    },
    bridge::wire::{
        self, CarrierIds, Request, Response, REPLY_LIMIT, REQUEST_LIMIT, ROSTER_REPLY_LIMIT,
    },
    core::{
        frame::{read_frame_async, write_frame_async, FrameError},
        message::SendError,
    },
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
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
    carrier: CarrierScope,
}

enum CarrierScope {
    Attached(CarrierIds),
    Held(Arc<HolderPair>),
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
    carrier: CarrierIds,
    native: Snapshot,
    path: PathBuf,
    #[cfg(test)]
    read_wakes: Option<tokio::sync::watch::Sender<usize>>,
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

fn stale_forwarder() -> SendError {
    SendError {
        code: "backend_host_unreachable".into(),
        message: "the pinned local Rex forwarder is no longer current".into(),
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
    pub(super) fn new(
        native: Snapshot,
        inbound: PathBuf,
        outbound: PathBuf,
        carrier: CarrierIds,
    ) -> Self {
        Self {
            native,
            inbound,
            outbound,
            carrier: CarrierScope::Attached(carrier),
        }
    }

    pub(super) fn for_holder(
        native: Snapshot,
        inbound: PathBuf,
        outbound: PathBuf,
        pair: Arc<HolderPair>,
    ) -> Self {
        Self {
            native,
            inbound,
            outbound,
            carrier: CarrierScope::Held(pair),
        }
    }

    pub(super) fn holder_pair(&self, native: Snapshot) -> Option<&Arc<HolderPair>> {
        match &self.carrier {
            CarrierScope::Held(pair) if self.native == native => Some(pair),
            _ => None,
        }
    }

    #[cfg(test)]
    pub async fn dial(&self, deadline: Instant) -> io::Result<CarrierSocket> {
        self.dial_pinned(deadline).await.map(|(socket, _)| socket)
    }

    pub(crate) async fn dial_pinned(
        &self,
        deadline: Instant,
    ) -> io::Result<(CarrierSocket, CheckedPath)> {
        self.dial_then_verify(deadline, || {}).await
    }

    async fn dial_then_verify(
        &self,
        deadline: Instant,
        before_verify: impl FnOnce(),
    ) -> io::Result<(CarrierSocket, CheckedPath)> {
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
        before_verify();
        path_pin.verify(&self.outbound, uid())?;
        Ok((self.bind(stream, peer, &self.outbound), path_pin))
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
        Ok(self.bind(stream, peer, &self.inbound))
    }

    fn ids(&self) -> &CarrierIds {
        match &self.carrier {
            CarrierScope::Attached(ids) => ids,
            CarrierScope::Held(pair) => &pair.ids,
        }
    }

    fn bind(&self, stream: UnixStream, peer: RexStreamPeer, path: &Path) -> CarrierSocket {
        CarrierSocket {
            stream,
            peer,
            carrier: self.ids().clone(),
            native: self.native,
            path: path.to_owned(),
            #[cfg(test)]
            read_wakes: None,
        }
    }
}

impl CarrierSocket {
    #[cfg(test)]
    pub(crate) fn fixture_read_wakes(&mut self) -> tokio::sync::watch::Receiver<usize> {
        let (tx, rx) = tokio::sync::watch::channel(0);
        self.read_wakes = Some(tx);
        rx
    }

    #[cfg(test)]
    pub(crate) fn fixture_stream(&mut self) -> &mut UnixStream {
        &mut self.stream
    }

    pub fn carrier(&self) -> &CarrierIds {
        &self.carrier
    }

    pub(crate) fn native_audit(&self) -> serde_json::Value {
        serde_json::json!({
            "pid":self.native.principal.pid,
            "birth": self.native.principal.start_time,
            "uid": self.native.uid,
            "path": self.path
        })
    }

    async fn send<T: serde::Serialize>(
        &mut self,
        value: &T,
        limit: usize,
        deadline: Instant,
        begin: impl FnOnce(),
    ) -> Result<(), SendError> {
        let bytes = wire::encode(value, limit)?;
        self.send_frame(&bytes, limit, deadline, begin).await
    }

    async fn send_frame(
        &mut self,
        bytes: &[u8],
        limit: usize,
        deadline: Instant,
        begin: impl FnOnce(),
    ) -> Result<(), SendError> {
        // Do not poll the socket even once once this exchange has expired.
        if !self.peer.current() {
            return Err(stale_forwarder());
        }
        if Instant::now() >= deadline {
            return Err(unavailable());
        }
        begin();
        timeout_at(deadline, write_frame_async(&mut self.stream, bytes, limit))
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())
    }

    async fn receive<T: wire::PeerFrame>(
        &mut self,
        limit: usize,
        deadline: Instant,
        expired: fn() -> SendError,
    ) -> Result<T, SendError> {
        if !self.peer.current() {
            return Err(stale_forwarder());
        }
        if Instant::now() >= deadline {
            return Err(expired());
        }
        #[cfg(not(test))]
        let read = timeout_at(deadline, read_frame_async(&mut self.stream, limit)).await;
        #[cfg(test)]
        let read = timeout_at(
            deadline,
            read_frame_async(
                &mut super::super::test_readiness::Reader {
                    stream: &mut self.stream,
                    wakes: self.read_wakes.clone(),
                },
                limit,
            ),
        )
        .await;
        if !self.peer.current() {
            return Err(stale_forwarder());
        }
        // timeout_at can poll the completed read before its timer. A
        // frame first read or decoded at expiry cannot settle this exchange.
        if Instant::now() >= deadline {
            return Err(expired());
        }
        let read = read.map_err(|_| expired())?;
        let frame = wire::decode(&read.map_err(read_failure)?, limit);
        if Instant::now() >= deadline {
            return Err(expired());
        }
        frame
    }

    pub async fn write_request(
        &mut self,
        value: &Request,
        deadline: Instant,
    ) -> Result<(), SendError> {
        self.send(value, REQUEST_LIMIT, deadline, || {}).await
    }

    pub(crate) async fn write_dispatch(
        &mut self,
        value: Request,
        deadline: Instant,
        effect: &crate::adapters::InputEffect,
    ) -> Result<(), SendError> {
        let bytes = wire::encode_dispatch(value, REQUEST_LIMIT)?;
        self.send_frame(&bytes, REQUEST_LIMIT, deadline, || effect.mark_written())
            .await
    }

    pub async fn read_response(&mut self, deadline: Instant) -> Result<Response, SendError> {
        self.receive(REPLY_LIMIT, deadline, unavailable).await
    }

    pub(crate) async fn read_roster_response(
        &mut self,
        deadline: Instant,
    ) -> Result<Response, SendError> {
        self.receive(ROSTER_REPLY_LIMIT, deadline, unavailable)
            .await
    }

    pub async fn read_request(&mut self, deadline: Instant) -> Result<Request, SendError> {
        self.receive(REQUEST_LIMIT, deadline, unavailable).await
    }

    pub(crate) async fn read_resolved_action(
        &mut self,
        deadline: Instant,
    ) -> Result<Request, SendError> {
        self.receive(REQUEST_LIMIT, deadline, || SendError {
            code: "deadline_exceeded".into(),
            message: "destination slot expired waiting for Submit; no input was attempted".into(),
            context: None,
        })
        .await
    }

    pub async fn write_response(
        &mut self,
        value: &Response,
        deadline: Instant,
    ) -> Result<(), SendError> {
        self.send(value, REPLY_LIMIT, deadline, || {}).await
    }

    pub(crate) async fn write_roster_response(
        &mut self,
        value: &Response,
        deadline: Instant,
    ) -> Result<(), SendError> {
        self.send(value, ROSTER_REPLY_LIMIT, deadline, || {}).await
    }
}

#[cfg(test)]
#[tokio::test]
async fn m3_g2_e4a_stale_forwarder_refuses_before_writing_instead_of_blame_peer_zynk() {
    use tokio::io::AsyncReadExt;
    let (_temp, mut dial, mut receive) = fixture_pair(CarrierIds {
        session: "fixture".into(),
        dial: "d".into(),
        listen: "l".into(),
        owner: "o".into(),
    })
    .await;
    dial.peer.fixture_stale();
    let deadline = Instant::now() + crate::core::TARGET_SLOT_LIMIT;
    let error = dial
        .write_request(
            &Request::Resolve {
                selector: "owned".into(),
            },
            deadline,
        )
        .await
        .unwrap_err();
    let read_error = dial.read_response(deadline).await.unwrap_err();
    drop(dial);
    assert_eq!(receive.stream.read(&mut [0; 1]).await.unwrap(), 0);
    assert_eq!(
        [error.code, read_error.code],
        ["backend_host_unreachable", "backend_host_unreachable"]
    );
}

#[cfg(test)]
pub(crate) async fn fixture_pair(
    carrier: CarrierIds,
) -> (
    crate::test_support::TestTempDir,
    CarrierSocket,
    CarrierSocket,
) {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::test_support::TestTempDir::new();
    let path = dir.path().join("peer.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let pin = CarrierListenerPin::capture(&path).unwrap();
    let native = crate::authority::native::snapshot(std::process::id()).unwrap();
    let identity = CarrierIdentity::new(native, path.clone(), path, carrier);
    let dial = identity
        .dial(Instant::now() + crate::core::TARGET_SLOT_LIMIT)
        .await
        .unwrap();
    let (incoming, _) = listener.accept().await.unwrap();
    let receive = identity.accept(&pin, incoming).unwrap();
    (dir, dial, receive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        authority::native,
        bridge::wire::{Hello, Role, Scope},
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
            CarrierIds {
                session: "session:00000000-0000-0000-0000-000000000001".into(),
                dial: "block:00000000-0000-0000-0000-000000000001".into(),
                listen: "block:00000000-0000-0000-0000-000000000002".into(),
                owner: "client:00000000-0000-0000-0000-000000000001".into(),
            },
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
    async fn m3_g3_ins01_native_outbound_swaps_are_refused_before_hello() {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        for mode in ["unchanged", "leaf", "parent"] {
            let dir = TestTempDir::new();
            let parent = dir.path().join("d");
            let path = parent.join("s");
            let old_parent = dir.path().join("x");
            let mkdir = |path: &Path| std::fs::DirBuilder::new().mode(0o700).create(path);
            mkdir(&parent).unwrap();
            let listener = bind(&path);
            let leaf_ino = path.symlink_metadata().unwrap().ino();
            let identity = identity(&path);
            let deadline = Instant::now() + Duration::from_secs(2);
            let scope = Scope {
                host_id: "owned-origin".into(),
                rex_instance_id: "owned-rex".into(),
                zynk_instance_id: "owned-store".into(),
            };
            let hello = Hello {
                from: scope.clone(),
                to: scope,
                role: Role::Holder,
                carrier: identity.ids().clone(),
            };
            let mut replacement = None;
            let (result, bytes) = tokio::join!(
                async {
                    let dial = identity
                        .dial_then_verify(deadline, || match mode {
                            "leaf" => {
                                std::fs::rename(&path, parent.join("old")).unwrap();
                                replacement = Some(bind(&path));
                                assert_ne!(path.symlink_metadata().unwrap().ino(), leaf_ino);
                            }
                            "parent" => {
                                std::fs::rename(&parent, &old_parent).unwrap();
                                mkdir(&parent).unwrap();
                                std::fs::rename(old_parent.join("s"), &path).unwrap();
                                assert_eq!(path.symlink_metadata().unwrap().ino(), leaf_ino);
                            }
                            _ => (),
                        })
                        .await;
                    match dial {
                        Ok((mut client, _)) => {
                            client
                                .write_request(&Request::Hello(hello.clone()), deadline)
                                .await
                                .unwrap();
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                },
                async {
                    let (mut server, _) = timeout_at(deadline, listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                    let mut bytes = Vec::new();
                    timeout_at(deadline, server.read_to_end(&mut bytes))
                        .await
                        .unwrap()
                        .unwrap();
                    bytes
                },
            );
            if mode == "unchanged" {
                result.unwrap();
                let bytes = read_frame_async(&mut bytes.as_slice(), REQUEST_LIMIT)
                    .await
                    .unwrap();
                assert!(matches!(wire::decode::<Request>(&bytes, REQUEST_LIMIT),
                    Ok(Request::Hello(received)) if received == hello));
            } else {
                assert!(bytes.is_empty(), "{mode} replacement received Hello bytes");
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "v4 socket or its directory changed while connecting",
                );
            }
        }
    }

    #[tokio::test]
    async fn m3_native_carrier_reads_a_queued_reply_after_socket_close_not_process_exit() {
        let carrier = identity(Path::new("/unused")).ids().clone();
        let (_dir, mut client, mut server) = fixture_pair(carrier).await;
        let deadline = Instant::now() + Duration::from_secs(2);
        server
            .write_response(
                &Response::Refused(SendError {
                    code: "peer_record_invalid".into(),
                    message: "fixture refusal".into(),
                    context: None,
                }),
                deadline,
            )
            .await
            .unwrap();
        drop(server);
        let peer_pid_readback = client.stream.peer_cred().map(|cred| cred.pid());
        eprintln!("after socket close, native peer PID readback: {peer_pid_readback:?}");
        assert_eq!(native::snapshot(std::process::id()), Some(client.native));
        assert!(matches!(
            client.read_response(deadline).await,
            Ok(Response::Refused(error)) if error.code == "peer_record_invalid"
        ));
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
            carrier: identity.ids().clone(),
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
