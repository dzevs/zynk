//! One authenticated Rex control connection. No reconnection or replay.
use super::{
    catalog::Route, endpoint_key, fence::FencedInput, pin_root, wire, LiveServer, PinnedTerminal,
};
use crate::{
    adapters::{InputEffect, InputPolicy, ProgramStatus},
    authority::{
        native,
        placement::unverified,
        rex_owner::{classify, records, reported_session, Classification},
        VerifiedSender,
    },
    core::{endpoint::ResolvedTarget, frame::encode_json, message::SendError, MAX_REQUEST_BYTES},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    io,
    pin::Pin,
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
        Message,
    },
    WebSocketStream,
};

const PROTOCOL: &str = "rex.control.v1";
const EVENTS_PER_REPLY: usize = 256;

#[cfg(test)]
mod tests;

struct Socket {
    stream: UnixStream,
    paste_effect: Option<InputEffect>,
}

impl AsyncRead for Socket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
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

impl Control {
    pub(super) async fn open(live: LiveServer, deadline: Instant) -> Result<Self, SendError> {
        timeout_at(deadline, Self::connect(live, deadline))
            .await
            .map_err(|_| wire::unavailable("Rex control handshake exceeded the attempt deadline"))?
    }

    async fn connect(live: LiveServer, deadline: Instant) -> Result<Self, SendError> {
        let stream = UnixStream::connect(&live.record.socket)
            .await
            .map_err(|_| {
                wire::unavailable("could not connect to Rex's authenticated local Unix listener")
            })?;
        let peer = pin_native_peer(&stream, &live)?;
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
            .max_message_size(Some(MAX_REQUEST_BYTES))
            .max_frame_size(Some(MAX_REQUEST_BYTES));
        let (stream, response) = client_async_with_config(
            request,
            Socket {
                stream,
                paste_effect: None,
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
        };
        control.write(json!({"type":"hello","api_revision":wire::API,"api_min_revision":wire::API,"client":{"kind":"cli","name":"zynk"}}), None).await?;
        let welcome = control.receive().await?;
        if welcome["type"] != "welcome"
            || welcome["protocol"] != PROTOCOL
            || welcome["api_revision"] != wire::API
            || welcome["client"]["resumed"] == true
        {
            return Err(wire::unsupported());
        }
        control.limit = welcome
            .pointer("/limits/max_message_bytes")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n >= 65536)
            .map(|n| n.min(MAX_REQUEST_BYTES))
            .ok_or_else(|| wire::unavailable("Rex control welcome has no usable message limit"))?;
        wire::pin_server_version(&control.call("server.version", json!({})).await?)?;
        control.check_instance().await?;
        Ok(control)
    }

    async fn write(&mut self, value: Value, effect: Option<&InputEffect>) -> Result<(), SendError> {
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
        self.stream.get_mut().paste_effect = effect.cloned();
        let result = self.stream.send(Message::Text(text.into())).await;
        self.stream.get_mut().paste_effect = None;
        result.map_err(|_| wire::unavailable("Rex control write did not complete"))
    }

    async fn receive(&mut self) -> Result<Value, SendError> {
        for _ in 0..EVENTS_PER_REPLY {
            let error =
                || wire::unavailable("no complete Rex control reply on the pinned connection");
            match self
                .stream
                .next()
                .await
                .ok_or_else(error)?
                .map_err(|_| error())?
            {
                Message::Text(text) => {
                    return serde_json::from_str(text.as_str()).map_err(|_| error())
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

    async fn exchange_once(
        &mut self,
        method: &str,
        payload: Value,
        effect: Option<&InputEffect>,
    ) -> Result<Value, SendError> {
        self.next_id += 1;
        let id = self.next_id.to_string();
        self.write(
            json!({"type":"request","id":id,"method":method,"payload":payload}),
            effect,
        )
        .await?;
        for _ in 0..EVENTS_PER_REPLY {
            let mut reply = self.receive().await?;
            if reply["type"] == "event" {
                continue;
            }
            if reply["type"] == "response" && reply["id"] == id && reply["error"].is_null() {
                return reply
                    .get_mut("payload")
                    .map(Value::take)
                    .ok_or_else(|| wire::unavailable("Rex control response omitted its payload"));
            }
            return Err(wire::unavailable(
                "Rex refused or did not acknowledge the current control request",
            ));
        }
        Err(wire::unavailable("Rex control event budget exhausted"))
    }

    async fn check_instance(&mut self) -> Result<(), SendError> {
        let value = self.call("server.status", json!({})).await?;
        let server = wire::control_status(&value)?;
        if server.epoch != self.live.record.epoch
            || server.pid != self.live.record.pid
            || server.socket != self.live.record.socket
            || !native_peer_unchanged(&self.stream.get_ref().stream, &self.live, self.peer)
        {
            return Err(wire::unavailable("the Rex control server instance changed"));
        }
        Ok(())
    }

    async fn attach(&mut self, route: &Route) -> Result<(), SendError> {
        self.call("session.attach", json!({"session_id":route.session}))
            .await
            .map(|_| ())
    }

    async fn block(&mut self, route: &Route, method: &'static str) -> Result<Value, SendError> {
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
        policy: Option<&dyn InputPolicy>,
    ) -> Result<Value, SendError> {
        let process = self.block(&terminal.route, "process").await?;
        if process.get("last_exit") != Some(&Value::Null)
            || pin_root(&process, &self.live)? != Some(terminal.root)
        {
            return Err(wire::unavailable(
                "the pinned Rex terminal root is missing or changed",
            ));
        }
        let status = match self.block(&terminal.route, "program_status").await {
            Ok(status) => status,
            Err(error) => {
                if let Some(policy) = policy {
                    policy.status_unavailable();
                }
                return Err(error);
            }
        };
        let owner = classify(
            caller,
            terminal.root,
            self.live.native.uid,
            &status,
            native::snapshot,
        )?;
        if owner != terminal.owner {
            return Err(wire::unavailable(
                "the pinned Rex terminal program owner changed",
            ));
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

pub(super) struct Attempt<'a> {
    control: Control,
    target: &'a PinnedTerminal,
}

impl<'a> Attempt<'a> {
    pub(super) async fn prepare(
        live: LiveServer,
        source: &'a VerifiedSender,
        target: &'a ResolvedTarget,
        deadline: Instant,
        policy: &impl InputPolicy,
    ) -> Result<(Self, Option<ProgramStatus>), SendError> {
        let from = source.rex_pin().ok_or_else(unverified)?;
        let to = target
            .rex_pin()
            .ok_or_else(|| wire::unavailable("no pinned Rex target"))?;
        if endpoint_key(&live.record.epoch, &from.terminal.route, from.terminal.root)
            != *source.endpoint()
            || endpoint_key(&live.record.epoch, &to.route, to.root) != *target.key()
        {
            return Err(wire::unavailable(
                "Rex server or terminal generation changed before input",
            ));
        }
        let mut control = Control::open(live, deadline).await?;
        control.attach(&from.terminal.route).await?;
        if from.terminal.route.session != to.route.session {
            control.attach(&to.route).await?;
        }
        control
            .validate(&from.terminal, Some(from.caller), Some(policy))
            .await?;
        let resume = control
            .block(&from.terminal.route, "program_resume_records")
            .await?;
        match &from.terminal.owner {
            Classification::Plain => {
                if records(&resume)?
                    .iter()
                    .any(|entry| entry.get("source").is_none())
                {
                    return Err(unverified());
                }
            }
            Classification::Agent(owner) => {
                let session = reported_session(owner.agent, owner.native.principal.pid, &resume)?;
                let agrees = source.party().agent_session.as_ref().is_some_and(|actual| {
                    if owner.agent == crate::authority::rex_owner::AgentKind::Codex {
                        from.codex.as_ref().is_some_and(|binding| {
                            binding.current()
                                && actual["kind"] == "id"
                                && actual["value"] == binding.session
                        })
                    } else {
                        session.as_ref().is_some_and(|session| {
                            actual["kind"] == session.kind && actual["value"] == session.value
                        })
                    }
                });
                if !agrees {
                    return Err(unverified());
                }
            }
        }
        control
            .validate(&from.terminal, Some(from.caller), Some(policy))
            .await?;
        control.check_instance().await?;
        let modes = control.block(&to.route, "modes").await?;
        wire::paste_mode(&modes)?;
        let status = control.validate(to, None, Some(policy)).await?;
        if from
            .codex
            .as_ref()
            .is_some_and(|binding| !binding.current())
        {
            return Err(unverified());
        }
        let blocked = records(&status)?
            .iter()
            .find(|state| state["state"] == "blocked")
            .map(|state| ProgramStatus {
                state: "blocked".into(),
                kind: state["kind"].as_str().map(str::to_owned),
                msg: state["msg"].as_str().map(str::to_owned),
            });
        Ok((
            Self {
                control,
                target: to,
            },
            blocked,
        ))
    }
}

impl FencedInput for Attempt<'_> {
    async fn paste(&mut self, text: String, effect: &InputEffect) -> Result<(), SendError> {
        self.control
            .event(
                &self.target.route,
                "paste",
                json!({"text":text}),
                Some(effect),
            )
            .await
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
