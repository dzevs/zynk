//! One authenticated Rex control connection. No reconnection or replay.
use super::{
    capabilities::{unusable_help, HelpDocument, HELP, HELP_BYTES},
    catalog::Route,
    cli::Cli,
    endpoint_key,
    fence::FencedInput,
    pin_root, wire, LiveServer, PinnedTerminal,
};
#[cfg(test)]
use crate::authority::fixture_classify as classify;
use crate::{
    adapters::{InputEffect, InputPolicy, ProgramStatus},
    authority::{
        native,
        placement::{is_native_descendant, unverified},
        rex_owner::{records, Classification},
        PinStorage, VerifiedSender,
    },
    core::{endpoint::ResolvedTarget, frame::encode_json, message::SendError, MAX_REQUEST_BYTES},
};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::UnixStream,
    time::{timeout_at, Instant},
};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{
        client::IntoClientRequest,
        http::header::{SEC_WEBSOCKET_EXTENSIONS, SEC_WEBSOCKET_PROTOCOL},
        protocol::WebSocketConfig,
        Error as WebSocketError, Message,
    },
    WebSocketStream,
};

const PROTOCOL: &str = "rex.control.v1";
const EVENTS_PER_REPLY: usize = 256;
const WELCOME_API: &str = "Rex control welcome did not select API31";

#[cfg(test)]
mod tests;

struct Socket {
    stream: UnixStream,
    deadline: Instant,
    paste_effect: Option<InputEffect>,
    #[cfg(test)]
    read_wake: Option<tokio::sync::watch::Sender<usize>>,
}

impl AsyncRead for Socket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        #[cfg(test)]
        if let Some(wake) = self.read_wake.clone() {
            return super::test_readiness::poll_observed(&mut self.stream, cx, buf, wake);
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if Instant::now() >= self.deadline {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        let written = Pin::new(&mut self.stream).poll_write(cx, bytes);
        if matches!(written, Poll::Ready(Ok(n)) if n > 0) {
            if let Some(effect) = &self.paste_effect {
                effect.mark_written();
            }
        }
        written
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

pub(super) struct Control {
    stream: WebSocketStream<Socket>,
    live: LiveServer,
    peer: native::Snapshot,
    next_id: usize,
    limit: usize,
    deadline: Instant,
    closed: bool,
    close_safe: bool,
    scoped: bool,
    probe: Option<tokio::sync::watch::Receiver<usize>>,
    // A read-only connection never records owners. An input attempt uses the
    // same refusal store as the already verified source.
    pins: Option<PinStorage>,
    version: Value,
}

fn native_peer_unchanged(stream: &UnixStream, live: &LiveServer, peer: native::Snapshot) -> bool {
    stream.peer_cred().is_ok_and(|cred| {
        cred.uid() == peer.uid
            && cred.uid() == live.native.uid
            && cred.pid().and_then(|pid| u32::try_from(pid).ok()) == Some(peer.principal.pid)
            && native::snapshot(peer.principal.pid) == Some(peer)
            && native::snapshot(live.record.pid) == Some(live.native)
    })
}

fn pin_native_peer(stream: &UnixStream, live: &LiveServer) -> Result<native::Snapshot, SendError> {
    #[cfg(target_os = "linux")]
    {
        crate::authority::rex_listener_peer(stream, &live.record.socket, live.native).map_err(
            |error| {
                wire::unavailable(&format!(
                    "Rex listener custody could not be proved: {error}"
                ))
            },
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        if native_peer_unchanged(stream, live, live.native) {
            return Ok(live.native);
        }
        Err(wire::unavailable(
            "Rex control socket peer does not match the authenticated server",
        ))
    }
}

pub(super) struct DialGuard {
    pub(super) _permit: super::cli::ReadPermit,
    #[cfg(test)]
    pub(super) scan: Option<Arc<dyn Fn() -> Result<(), SendError> + Send + Sync>>,
}

pub(super) struct Dialed {
    stream: UnixStream,
    peer: native::Snapshot,
    guard: Arc<DialGuard>,
}

// Aborting an unstarted blocking task prevents abandoned scans from entering
// the executor later. Running work cannot be aborted; it retains its lease.
struct ScanWait(tokio::task::AbortHandle);
impl Drop for ScanWait {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Control {
    pub(super) async fn open(
        cli: &Cli,
        live: LiveServer,
        deadline: Instant,
    ) -> Result<Self, SendError> {
        timeout_at(deadline, Self::connect(cli, live, deadline))
            .await
            .unwrap_or_else(|_| {
                Err(wire::unavailable(
                    "Rex control handshake exceeded the attempt deadline",
                ))
            })
            .map_err(|e| super::read::read_context("control.open", None, e))
    }

    #[cfg(test)]
    pub(super) async fn open_fixture(
        live: LiveServer,
        deadline: Instant,
    ) -> Result<Self, SendError> {
        let cli = Cli::fixture_at(std::path::PathBuf::new());
        let mut control = Self::open(&cli, live, deadline).await?;
        control.pins = Some(PinStorage::fixture_without_writer());
        Ok(control)
    }

    async fn connect(cli: &Cli, live: LiveServer, deadline: Instant) -> Result<Self, SendError> {
        let dialed = Self::dial(cli, &live, deadline).await?;
        let control = Self::handshake(live, dialed, deadline, cli.probe_receiver()).await?;
        #[cfg(test)]
        let control = {
            let mut control = control;
            control.stream.get_mut().read_wake = cli.fixture_read_wakes();
            control
        };
        Ok(control)
    }

    pub(super) async fn dial(
        cli: &Cli,
        live: &LiveServer,
        deadline: Instant,
    ) -> Result<Dialed, SendError> {
        if Instant::now() >= deadline {
            return Err(wire::unavailable(
                "Rex control connection exceeded the read deadline",
            ));
        }
        let guard = Arc::new(cli.dial_guard(cli.read_permit(deadline).await?));
        timeout_at(deadline, async {
            if Instant::now() >= deadline {
                return Err(wire::unavailable(
                    "Rex control connection deadline elapsed after admission",
                ));
            }
            let stream = UnixStream::connect(&live.record.socket)
                .await
                .map_err(|_| {
                    wire::unavailable(
                        "could not connect to Rex's authenticated local Unix listener",
                    )
                })?;
            if Instant::now() >= deadline {
                return Err(wire::unavailable(
                    "Rex native peer scan deadline elapsed before scheduling",
                ));
            }
            // Queued work owns no descriptor or lease. Cancellation drops
            // this pending handoff immediately; a running worker atomically
            // takes the stream and retains it through the native scan.
            let pending = Arc::new(Mutex::new(Some((stream, live.clone(), guard))));
            let queued = Arc::downgrade(&pending);
            let job = tokio::task::spawn_blocking(move || {
                // A cancelled waiter must not release admission while the
                // bounded native descriptor scan is still running.
                let pending = queued.upgrade().ok_or_else(|| {
                    wire::unavailable("Rex native peer scan waiter was cancelled")
                })?;
                let (stream, live, guard) = pending
                    .lock()
                    .map_err(|_| wire::unavailable("Rex native peer handoff failed"))?
                    .take()
                    .ok_or_else(|| wire::unavailable("Rex native peer handoff is absent"))?;
                drop(pending);
                if Instant::now() >= deadline {
                    return Err(wire::unavailable(
                        "Rex native peer scan deadline elapsed before execution",
                    ));
                }
                #[cfg(test)]
                if let Some(scan) = &guard.scan {
                    scan()?;
                }
                let peer = pin_native_peer(&stream, &live)?;
                Ok(Dialed {
                    stream,
                    peer,
                    guard,
                })
            });
            let _waiting = ScanWait(job.abort_handle());
            let result = job
                .await
                .map_err(|_| wire::unavailable("Rex native peer scan did not complete"))?;
            drop(pending);
            result
        })
        .await
        .map_err(|_| wire::unavailable("Rex control connection exceeded the read deadline"))?
    }

    pub(super) async fn handshake(
        live: LiveServer,
        dialed: Dialed,
        deadline: Instant,
        probe: Option<tokio::sync::watch::Receiver<usize>>,
    ) -> Result<Self, SendError> {
        Self::handshake_bounded(live, dialed, deadline, probe, MAX_REQUEST_BYTES).await
    }

    async fn handshake_bounded(
        live: LiveServer,
        dialed: Dialed,
        deadline: Instant,
        probe: Option<tokio::sync::watch::Receiver<usize>>,
        max_read: usize,
    ) -> Result<Self, SendError> {
        let Dialed {
            stream,
            peer,
            guard: _guard,
        } = dialed;
        if Instant::now() >= deadline {
            return Err(wire::unavailable(
                "Rex control handshake exceeded the read deadline",
            ));
        }
        timeout_at(
            deadline,
            Self::upgrade(live, stream, peer, deadline, probe, max_read),
        )
        .await
        .map_err(|_| wire::unavailable("Rex control handshake exceeded the read deadline"))?
    }

    pub(super) async fn describe(
        cli: &Cli,
        live: LiveServer,
        deadline: Instant,
    ) -> Result<HelpDocument, SendError> {
        let result = async {
            // tokio-tungstenite fixes its frame budget at connection setup.
            // Keep the larger budget off ordinary and effect connections.
            let dialed = Self::dial(cli, &live, deadline).await?;
            let mut control = Self::handshake_bounded(
                live.clone(),
                dialed,
                deadline,
                cli.probe_receiver(),
                HELP_BYTES,
            )
            .await?;
            let result = async {
                let help = {
                    let _permit = cli.read_permit(deadline).await?;
                    HelpDocument::read(control.call(HELP, json!({})).await)?
                };
                match &help {
                    HelpDocument::Inventory(_) => {
                        let _permit = cli.read_permit(deadline).await?;
                        control.check_instance().await?;
                    }
                    HelpDocument::Unusable(_) => {
                        // An oversize or malformed reply can leave this stream
                        // unusable. Authenticate the same epoch again before
                        // caching the indeterminate admission.
                        control.close().await;
                        Self::open(cli, live, deadline).await?.close().await;
                    }
                }
                Ok(help)
            }
            .await;
            control.close().await;
            result
        }
        .await;
        result.map_err(|error| super::read::read_context(HELP, None, error))
    }

    async fn upgrade(
        live: LiveServer,
        stream: UnixStream,
        peer: native::Snapshot,
        deadline: Instant,
        probe: Option<tokio::sync::watch::Receiver<usize>>,
        max_read: usize,
    ) -> Result<Self, SendError> {
        // The URL selects the WebSocket resource on the already-connected Unix
        // stream. This build has no WebSocket dialer or TCP fallback.
        let mut request = "ws://localhost/api/control"
            .into_client_request()
            .map_err(|_| wire::unavailable("could not encode the Rex control upgrade"))?;
        request.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            PROTOCOL
                .parse()
                .map_err(|_| wire::unavailable("could not encode the Rex control subprotocol"))?,
        );
        let config = WebSocketConfig::default()
            .read_buffer_size(8192)
            .write_buffer_size(0)
            .max_write_buffer_size(MAX_REQUEST_BYTES + 8192)
            .max_message_size(Some(max_read))
            .max_frame_size(Some(max_read));
        let (stream, response) = client_async_with_config(
            request,
            Socket {
                stream,
                deadline,
                paste_effect: None,
                #[cfg(test)]
                read_wake: None,
            },
            Some(config),
        )
        .await
        .map_err(|_| wire::unavailable("Rex control WebSocket upgrade failed"))?;
        if response
            .headers()
            .get(SEC_WEBSOCKET_PROTOCOL)
            .and_then(|v| v.to_str().ok())
            != Some(PROTOCOL)
            || response.headers().contains_key(SEC_WEBSOCKET_EXTENSIONS)
            || !native_peer_unchanged(&stream.get_ref().stream, &live, peer)
        {
            return Err(wire::unavailable(
                "Rex control subprotocol or native socket peer mismatch",
            ));
        }
        let mut control = Self {
            stream,
            live,
            peer,
            next_id: 0,
            limit: MAX_REQUEST_BYTES,
            deadline,
            closed: false,
            close_safe: true,
            scoped: false,
            probe,
            pins: None,
            version: Value::Null,
        };
        control.probe_yield()?;
        control.write(json!({"type":"hello","api_revision":wire::API,"api_min_revision":wire::API,"client":{"kind":"cli","name":"zynk"}}), None).await?;
        let welcome = control.receive(None).await?;
        if welcome["type"] != "welcome"
            || welcome["protocol"] != PROTOCOL
            || welcome["client"]["resumed"] == true
        {
            return Err(wire::unsupported(
                "Rex control welcome is invalid for a fresh rex.control.v1 connection",
            ));
        }
        if welcome["api_revision"] != wire::API {
            return Err(wire::unsupported(WELCOME_API));
        }
        control.limit = welcome
            .pointer("/limits/max_message_bytes")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n >= 65536)
            .map(|n| n.min(MAX_REQUEST_BYTES))
            .ok_or_else(|| wire::unavailable("Rex control welcome has no usable message limit"))?;
        let version = control.call("server.version", json!({})).await?;
        wire::server_range(&version, "server.version")?;
        control.version = version;
        control.check_instance().await?;
        Ok(control)
    }

    async fn write(&mut self, value: Value, effect: Option<&InputEffect>) -> Result<(), SendError> {
        self.check_deadline()?;
        let bytes = encode_json(&value, self.limit).map_err(|_| SendError {
            code: "request_too_large".into(),
            message: "encoded input exceeds the pinned Rex control message limit".into(),
            context: None,
        })?;
        let text = String::from_utf8(bytes)
            .map_err(|_| wire::unavailable("control JSON was not UTF-8"))?;
        // Flush anything previously queued before arming the paste byte observer.
        // The control reader also flushes automatic pong frames outside this window.
        if effect.is_some() {
            self.stream
                .flush()
                .await
                .map_err(|_| wire::unavailable("Rex control socket closed before paste"))?;
        }
        self.check_deadline()?;
        self.stream.get_mut().paste_effect = effect.cloned();
        self.close_safe = false;
        let result = self.stream.send(Message::Text(text.into())).await;
        self.stream.get_mut().paste_effect = None;
        self.close_safe = result.is_ok();
        result.map_err(|_| wire::unavailable("Rex control write did not complete"))
    }

    async fn receive(&mut self, request: Option<(&str, &str)>) -> Result<Value, SendError> {
        let is_help = request.is_some_and(|(method, _)| method == HELP);
        let max = if is_help {
            HELP_BYTES
        } else {
            MAX_REQUEST_BYTES
        };
        for _ in 0..EVENTS_PER_REPLY {
            let error =
                || wire::unavailable("no complete Rex control reply on the pinned connection");
            let reply =
                self.stream
                    .next()
                    .await
                    .ok_or_else(error)?
                    .map_err(|failure| match failure {
                        // A capacity failure exposes no response ID. It proves no help result.
                        WebSocketError::Capacity(_) => error(),
                        _ => error(),
                    })?;
            self.check_deadline()?;
            match reply {
                Message::Text(text) => {
                    if text.len() > max {
                        return Err(error());
                    }
                    let value = if is_help {
                        let parsed = super::capabilities::HelpJson::parse(text.as_bytes())
                            .map_err(|_| error())?;
                        if parsed.ambiguous {
                            let correlated = !parsed.ambiguous_identity
                                && parsed.value["type"] == "response"
                                && request.is_some_and(|(_, id)| parsed.value["id"] == id);
                            return Err(if correlated {
                                unusable_help("ambiguous")
                            } else {
                                error()
                            });
                        }
                        parsed.value
                    } else {
                        serde_json::from_str(text.as_str()).map_err(|_| error())?
                    };
                    self.check_deadline()?;
                    return Ok(value);
                }
                Message::Ping(_) => self.stream.flush().await.map_err(|_| error())?,
                Message::Pong(_) => {}
                _ => return Err(error()),
            }
        }
        Err(wire::unavailable("Rex control message budget exhausted"))
    }

    async fn call(&mut self, method: &str, payload: Value) -> Result<Value, SendError> {
        self.exchange(method, payload, None).await
    }

    pub(super) async fn read(&mut self, read: super::cli::Read<'_>) -> Result<Value, SendError> {
        if matches!(read, super::cli::Read::Version) {
            return Ok(self.version.clone());
        }
        if matches!(
            read,
            super::cli::Read::Blocks(_)
                | super::cli::Read::Process(_)
                | super::cli::Read::ProgramStatus(_)
                | super::cli::Read::Modes(_)
        ) && !self.scoped
        {
            self.call("session.attach_all", json!({"event_scope":"session"}))
                .await
                .map_err(|e| super::cli::read_context("session.attach_all", None, e))?;
            self.scoped = true;
        }
        let (method, payload) = read.request();
        self.call(method, payload).await
    }

    pub(super) async fn read_link(
        &mut self,
        read: super::cli::LinkRead<'_>,
    ) -> Result<Value, SendError> {
        if matches!(read, super::cli::LinkRead::Version) {
            return Ok(self.version.clone());
        }
        if matches!(
            read,
            super::cli::LinkRead::Blocks(_)
                | super::cli::LinkRead::Clients
                | super::cli::LinkRead::Tunnel(_, _)
        ) && !self.scoped
        {
            self.call("session.attach_all", json!({"event_scope":"session"}))
                .await
                .map_err(|e| super::cli::read_context("session.attach_all", None, e))?;
            self.scoped = true;
        }
        let (method, payload) = read
            .request()
            .ok_or_else(|| wire::unavailable("forward inventory requires the Rex CLI"))?;
        self.call(method, payload).await
    }

    async fn exchange(
        &mut self,
        method: &str,
        payload: Value,
        effect: Option<&InputEffect>,
    ) -> Result<Value, SendError> {
        timeout_at(self.deadline, self.exchange_once(method, payload, effect))
            .await
            .map_err(|_| wire::unavailable("Rex control attempt deadline elapsed"))?
    }

    fn probe_yield(&self) -> Result<(), SendError> {
        if self
            .probe
            .as_ref()
            .is_some_and(|probe| *probe.borrow() != 0)
        {
            return Err(wire::unavailable(
                "background Rex link probe yielded to foreground reads",
            ));
        }
        Ok(())
    }

    fn check_deadline(&self) -> Result<(), SendError> {
        if Instant::now() >= self.deadline {
            Err(wire::unavailable("Rex control attempt deadline elapsed"))
        } else {
            Ok(())
        }
    }

    async fn exchange_once(
        &mut self,
        method: &str,
        payload: Value,
        effect: Option<&InputEffect>,
    ) -> Result<Value, SendError> {
        // Do not cancel an issued RPC for foreground arrival. Yield only
        // before the next request, including handshake and prerequisites.
        self.probe_yield()?;
        self.check_deadline()?;
        self.next_id += 1;
        let id = self.next_id.to_string();
        self.write(
            json!({"type":"request","id":id,"method":method,"payload":payload}),
            effect,
        )
        .await?;
        for _ in 0..EVENTS_PER_REPLY {
            let mut reply = self.receive(Some((method, &id))).await?;
            if reply["type"] == "event" {
                continue;
            }
            if reply["type"] == "response" && reply["id"] == id && reply["error"].is_null() {
                return reply
                    .get_mut("payload")
                    .map(Value::take)
                    .ok_or_else(|| wire::unavailable("Rex control response omitted its payload"));
            }
            let reply_kind = if reply["type"] != "response" {
                "unexpected_type"
            } else if reply["id"] != id {
                "id_mismatch"
            } else {
                "error_response"
            };
            let api = super::diagnostics::ApiError::from_value(&reply["error"]);
            if method == HELP && reply_kind == "error_response" {
                match api.code {
                    Some("method_not_found" | "not_found") => {
                        return Err(unusable_help("missing"));
                    }
                    Some("too_large") => {
                        return Err(unusable_help("too_large"));
                    }
                    _ => {}
                }
            }
            tracing::debug!(target: "zynk::rex_control", reply_kind,
                api_status = api.status, api_code = api.code, "Rex control reply refused");
            let mut error =
                wire::unavailable("Rex refused or did not acknowledge the current control request");
            if let ("error_response", Some(_), Some(code)) = (reply_kind, api.status, api.code) {
                error.context = Some(json!({"rex_api_code":code}));
            }
            return Err(error);
        }
        Err(wire::unavailable("Rex control event budget exhausted"))
    }

    async fn check_instance(&mut self) -> Result<(), SendError> {
        let value = self.call("server.status", json!({})).await?;
        let server = wire::control_status(&value)?;
        if wire::server_range(&value, "server.status")?
            != wire::server_range(&self.version, "server.version")?
            || server.epoch != self.live.record.epoch
            || server.pid != self.live.record.pid
            || server.socket != self.live.record.socket
            || !native_peer_unchanged(&self.stream.get_ref().stream, &self.live, self.peer)
        {
            return Err(wire::unavailable("the Rex control server instance changed"));
        }
        Ok(())
    }

    pub(super) async fn close(&mut self) {
        if !self.close_safe {
            // Closing can flush an outstanding paste or key. Never flush
            // cancelled native input during cleanup.
            return;
        }
        let deadline = self
            .deadline
            .min(Instant::now() + std::time::Duration::from_millis(100));
        self.closed = timeout_at(deadline, self.stream.close(None)).await.is_ok();
    }

    async fn block(&mut self, route: &Route, method: &'static str) -> Result<Value, SendError> {
        if !self.scoped {
            // Rex requires a request scope without a per-session attachment.
            self.call("session.attach_all", json!({"event_scope":"session"}))
                .await
                .map_err(|error| super::read::read_context("session.attach_all", None, error))?;
            self.scoped = true;
        }
        self.call(
            "block.method",
            json!({"session_id":route.session,"block_id":route.block,"method":method,"args":{}}),
        )
        .await
    }

    async fn validate(
        &mut self,
        terminal: &PinnedTerminal,
        caller: Option<native::Snapshot>,
        on_status_unavailable: Option<&(dyn Fn() + Sync)>,
    ) -> Result<Value, SendError> {
        let process = self.block(&terminal.route, "process").await?;
        let failed_proof = || {
            if caller.is_some() {
                unverified()
            } else {
                target_error(
                    "target_not_found",
                    "the pinned Rex target root or owner is no longer proven",
                )
            }
        };
        if process.get("last_exit") != Some(&Value::Null)
            || pin_root(&process, &self.live).map_err(|_| failed_proof())? != Some(terminal.root)
        {
            return Err(failed_proof());
        }
        let status = match self.block(&terminal.route, "program_status").await {
            Ok(status) => status,
            Err(error) => {
                if let Some(note) = on_status_unavailable {
                    note();
                }
                return Err(error);
            }
        };
        let pins = self
            .pins
            .as_ref()
            .ok_or_else(|| wire::unavailable("Rex input owner custody is not attached"))?;
        let key = endpoint_key(&self.live.record.epoch, &terminal.route, terminal.root);
        let (owner, observed) = pins
            .observe(&key, terminal.root, caller, &status, native::snapshot)
            .map_err(|_| failed_proof())?;
        if owner != terminal.owner {
            return Err(failed_proof());
        }
        observed.check_capacity()?;
        drop(observed);
        if let (None, Classification::Agent(agent)) = (caller, &owner) {
            let foreground = process.get("foreground").and_then(|record| {
                let pid = u32::try_from(record.get("pid")?.as_u64()?).ok()?;
                let fact = native::snapshot(pid)?;
                (fact.uid == agent.native.uid
                    && record.get("user_id")?.as_u64()? == u64::from(fact.uid))
                .then_some(fact)
            });
            if !foreground.is_some_and(|fact| is_native_descendant(fact, agent.native)) {
                return Err(target_error("target_not_foreground", "the Rex target agent does not own the foreground job; bring it to the foreground before retrying"));
            }
        }
        Ok(status)
    }

    async fn validate_target_before_paste(
        &mut self,
        target: &PinnedTerminal,
        on_status_unavailable: Option<&(dyn Fn() + Sync)>,
    ) -> Result<Value, SendError> {
        let status = self.validate(target, None, on_status_unavailable).await?;
        if target.owner == Classification::Plain {
            let pins = self
                .pins
                .as_ref()
                .ok_or_else(|| wire::unavailable("Rex input owner custody is not attached"))?;
            let key = endpoint_key(&self.live.record.epoch, &target.route, target.root);
            pins.check_plain_terminal(&key, self.deadline).await?;
        }
        Ok(status)
    }

    async fn event(
        &mut self,
        route: &Route,
        kind: &'static str,
        payload: Value,
        effect: Option<&InputEffect>,
    ) -> Result<(), SendError> {
        let ack = self.exchange("block.event", json!({"session_id":route.session,"block_id":route.block,"event":{"type":kind,"payload":payload}}), effect).await?;
        if !ack.as_object().is_some_and(serde_json::Map::is_empty) {
            return Err(wire::unavailable("unexpected Rex input acknowledgement"));
        }
        Ok(())
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        if !self.closed && self.close_safe {
            // There are no session attachments. On cancellation try one
            // nonblocking Close before dropping the pinned connection.
            let _ = self.stream.close(None).now_or_never();
        }
    }
}

fn target_error(code: &'static str, message: &'static str) -> SendError {
    SendError {
        code: code.into(),
        message: message.into(),
        context: None,
    }
}

enum AttemptSource<'a> {
    Local(&'a VerifiedSender),
    Destination,
    #[cfg(test)]
    Fixture,
}

pub(super) struct Attempt<'a> {
    control: Control,
    target: &'a PinnedTerminal,
    source: AttemptSource<'a>,
}

impl<'a> Attempt<'a> {
    pub(super) async fn prepare(
        cli: &Cli,
        live: LiveServer,
        source: &'a VerifiedSender,
        target: &'a ResolvedTarget,
        deadline: Instant,
        policy: &impl InputPolicy,
    ) -> Result<(Self, Option<ProgramStatus>), SendError> {
        let pins = source_pins(&live, source)?;
        Self::prepare_target(
            cli,
            live,
            AttemptSource::Local(source),
            target,
            pins,
            deadline,
            policy,
        )
        .await
    }

    pub(super) async fn prepare_destination(
        cli: &Cli,
        live: LiveServer,
        target: &'a ResolvedTarget,
        pins: PinStorage,
        deadline: Instant,
        policy: &impl InputPolicy,
    ) -> Result<(Self, Option<ProgramStatus>), SendError> {
        Self::prepare_target(
            cli,
            live,
            AttemptSource::Destination,
            target,
            pins,
            deadline,
            policy,
        )
        .await
    }

    async fn prepare_target(
        cli: &Cli,
        live: LiveServer,
        source: AttemptSource<'a>,
        target: &'a ResolvedTarget,
        pins: PinStorage,
        deadline: Instant,
        policy: &impl InputPolicy,
    ) -> Result<(Self, Option<ProgramStatus>), SendError> {
        let to = target
            .rex_pin()
            .ok_or_else(|| wire::unavailable("no pinned Rex target"))?;
        if endpoint_key(&live.record.epoch, &to.route, to.root) != *target.key() {
            return Err(wire::unavailable(
                "Rex server or terminal generation changed before input",
            ));
        }
        let mut control = Control::open(cli, live, deadline).await?;
        control.pins = Some(pins);
        if let AttemptSource::Local(source) = source {
            control.validate_source(source).await?;
        }
        control.check_instance().await?;
        let status = control
            .validate_target_before_paste(to, Some(&|| policy.status_unavailable()))
            .await?;
        let blocked = records(&status)?.iter().find_map(blocked_status);
        Ok((
            Self {
                control,
                target: to,
                source,
            },
            blocked,
        ))
    }

    #[cfg(test)]
    pub(super) fn fixture(control: Control, target: &'a PinnedTerminal) -> Self {
        Self {
            control,
            target,
            source: AttemptSource::Fixture,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_read_wakes(&mut self) -> tokio::sync::watch::Receiver<usize> {
        let (sender, receiver) = tokio::sync::watch::channel(0);
        self.control.stream.get_mut().read_wake = Some(sender);
        receiver
    }

    pub(super) async fn close(&mut self) {
        self.control.close().await;
    }
}

fn source_pins(live: &LiveServer, source: &VerifiedSender) -> Result<PinStorage, SendError> {
    let from = source.rex_pin().ok_or_else(unverified)?;
    if endpoint_key(&live.record.epoch, &from.terminal.route, from.terminal.root)
        != *source.endpoint()
    {
        return Err(wire::unavailable(
            "Rex server or terminal generation changed before input",
        ));
    }
    Ok(from.refusal_store.clone())
}

fn blocked_status(state: &Value) -> Option<ProgramStatus> {
    (state["state"] == "blocked").then(|| ProgramStatus {
        state: "blocked".into(),
        kind: state["kind"].as_str().map(str::to_owned),
        msg: state["msg"].as_str().map(str::to_owned),
    })
}

impl Control {
    pub(super) async fn prove_source(
        cli: &Cli,
        live: LiveServer,
        source: &VerifiedSender,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let pins = source_pins(&live, source)?;
        let mut control = Self::open(cli, live, deadline).await?;
        control.pins = Some(pins);
        let validated = control.validate_source(source).await;
        control.close().await;
        validated
    }

    async fn validate_source(&mut self, source: &VerifiedSender) -> Result<(), SendError> {
        let from = source.rex_pin().ok_or_else(unverified)?;
        self.validate(&from.terminal, Some(from.caller), None)
            .await?;
        if from.terminal.owner == Classification::Plain {
            from.check_plain_owner(source.endpoint(), self.deadline)
                .await?;
        }
        Ok(())
    }
}

impl FencedInput for Attempt<'_> {
    async fn paste(
        &mut self,
        text: String,
        effect: &InputEffect,
    ) -> Result<(), super::fence::PasteError> {
        use super::fence::PasteError;
        self.control.check_instance().await?;
        match self.source {
            AttemptSource::Local(source) => self
                .control
                .validate_source(source)
                .await
                .map_err(PasteError::Gate)?,
            AttemptSource::Destination => {}
            #[cfg(test)]
            AttemptSource::Fixture => {}
        }
        let modes = self.control.block(&self.target.route, "modes").await?;
        let status = self
            .control
            .validate_target_before_paste(self.target, None)
            .await?;
        for blocked in records(&status)?.iter().filter_map(blocked_status) {
            let target = endpoint_key(
                &self.control.live.record.epoch,
                &self.target.route,
                self.target.root,
            );
            effect
                .verify_status(&target.address(), &blocked)
                .map_err(PasteError::Gate)?;
        }
        if !wire::paste_mode(&modes)? && text.contains(['\n', '\r']) {
            return Err(target_error(
                "target_bracketed_paste_required",
                "the target program must enable bracketed paste before receiving this message",
            )
            .into());
        }
        self.control
            .event(
                &self.target.route,
                "paste",
                json!({"text":text}),
                Some(effect),
            )
            .await
            .map_err(PasteError::Native)
    }

    async fn enter(&mut self) -> Result<(), SendError> {
        for action in ["press", "release"] {
            let key = json!({"key":"enter","mods":"","consumed_mods":"","text":"","unshifted_codepoint":0,"composing":false,"action":action});
            self.control
                .event(&self.target.route, "key", key, None)
                .await?;
        }
        Ok(())
    }

    async fn recheck(&mut self) -> Result<(), SendError> {
        self.control.check_instance().await?;
        self.control
            .validate(self.target, None, None)
            .await
            .map(|_| ())
    }
}
