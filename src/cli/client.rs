use super::execution::Locations;
use crate::{
    core::{
        config::Config,
        frame::{encode_json, read_frame_async, write_frame_async, FrameError},
        peer_fields::{object_strings, valid_party_types, valid_submission_time},
        protocol::{Method, Request, Response, MAJOR, PROTOCOL},
        request_id::RequestId,
        MAX_REPLY_BYTES, MAX_REQUEST_BYTES, TARGET_SLOT_LIMIT,
    },
    store::db::DbError,
};
use std::{borrow::Cow, time::Duration};

const CALL_LIMIT: Duration = Duration::from_secs(35);
mod custody;

#[derive(Debug)]
pub(crate) struct CallError {
    pub code: Cow<'static, str>,
    pub message: String,
    pub reached: bool,
    pub absent: bool,
    pub dispatched: bool,
    pub issued_request_id: bool,
    pub approval_transport: Option<&'static str>,
    reported: bool,
}
impl CallError {
    fn new(code: impl Into<Cow<'static, str>>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            reached: false,
            absent: false,
            dispatched: false,
            issued_request_id: false,
            approval_transport: None,
            reported: false,
        }
    }
}
impl From<DbError> for CallError {
    fn from(error: DbError) -> Self {
        Self::new(error.code, error.message)
    }
}

pub(super) fn call(
    method: &mut Method,
    config: &Config,
    locations: &Locations,
) -> Result<serde_json::Value, CallError> {
    let path = locations
        .socket
        .as_ref()
        .map_err(|message| DbError::new("config_invalid", message))?;
    let capacity = std::mem::size_of::<libc::sockaddr_un>()
        - std::mem::offset_of!(libc::sockaddr_un, sun_path);
    use std::os::unix::ffi::OsStrExt;
    if !path.is_absolute() || path.as_os_str().as_bytes().len() >= capacity {
        return Err(CallError::new(
            "config_invalid",
            "ZYNK_V4_SOCKET must be an absolute Unix socket path within the platform length limit",
        ));
    }
    let namespace = path
        .to_str()
        .ok_or_else(|| DbError::new("config_invalid", "v4 socket namespace must be UTF-8"))?;
    let request = |method| Request {
        protocol: PROTOCOL.into(),
        major: MAJOR,
        instance: config.instance.clone(),
        namespace: namespace.into(),
        method,
    };
    if let Method::Submit(params) = method {
        params.hints = crate::authority::CallerHints::capture()
            .map_err(|error| DbError::new("caller_identity_conflict", error.message))?;
    }
    let mut preflight = method.clone();
    if let Method::Submit(params) = &mut preflight {
        if params.request_id.is_none() {
            params.request_id = Some(format!("req4.{}.{}", "0".repeat(64), "0".repeat(32)));
        }
    }
    encode_json(&request(preflight), MAX_REQUEST_BYTES).map_err(frame_error)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CallError::new("client_unavailable", e.to_string()))?;
    let mut dispatched = false;
    let mut reached = false;
    let mut issued_request_id = false;
    let result = runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + CALL_LIMIT;
        tokio::time::timeout_at(deadline, async {
            #[cfg(target_os = "macos")]
            let native = (!cfg!(test) && method.caller_bound())
                .then(|| crate::authority::darwin::Client::connect(path))
                .transpose()
                .map_err(|error| {
                    if error
                        .get_ref()
                        .is_some_and(|cause| cause.is::<crate::authority::darwin::LookupDenied>())
                    {
                        approval_needed("darwin_mach", error.to_string())
                    } else {
                        CallError::new(
                            "local_zynk_unavailable",
                            format!("Darwin authority: {error}; no daemon was autostarted"),
                        )
                    }
                })?;
            // The Unix handshake and any ID allocation are read-only.
            // Caller-bound methods on Darwin never dispatch over Unix.
            let mut socket = custody::connect(path)
                .await
                .map_err(|error| socket_error(path, error))?;
            let hello = exchange(&mut socket, &request(Method::Hello)).await?;
            if hello["result"] != "ok" {
                return Err(CallError::new("protocol_mismatch", "v4 handshake refused"));
            }
            reached = true;
            if matches!(method,Method::Submit(params) if params.request_id.is_none()) {
                let issued = exchange(&mut socket, &request(Method::IssueId)).await?;
                let id = issued["request_id"].as_str().ok_or_else(|| {
                    DbError::new("invalid_response", "daemon did not issue a request ID")
                })?;
                let parsed =
                    RequestId::parse(id).map_err(|e| DbError::new("invalid_response", e))?;
                if issued["request_epoch"] != parsed.epoch_hex() {
                    return Err(CallError::new(
                        "invalid_response",
                        "issued ID and epoch disagree",
                    ));
                }
                if let Method::Submit(params) = method {
                    params.request_id = Some(id.into());
                    issued_request_id = true;
                }
            }
            let encoded =
                encode_json(&request(method.clone()), MAX_REQUEST_BYTES).map_err(frame_error)?;
            let outbound = request(method.clone());
            let message_request = matches!(method, Method::Submit(_) | Method::Reconcile { .. });
            #[cfg(target_os = "macos")]
            let reply = match native {
                Some(client) => {
                    let bytes = client
                        .request_authority(&outbound, deadline.into_std())
                        .map_err(|failure| {
                            dispatched = failure.uncertain && message_request;
                            CallError::new(
                                "local_zynk_unavailable",
                                format!("Darwin authority: {}", failure.error),
                            )
                        })?;
                    dispatched = message_request;
                    let value = decode_response(&bytes, &outbound)?;
                    if let Some(error) = mach_overload(&value) {
                        dispatched = false;
                        return Err(error);
                    }
                    Some(value)
                }
                None => None,
            };
            #[cfg(not(target_os = "macos"))]
            let reply = None;
            let value = match reply {
                Some(value) => value,
                None => {
                    dispatched = message_request;
                    write_frame_async(&mut socket, &encoded, MAX_REQUEST_BYTES)
                        .await
                        .map_err(frame_error)?;
                    read_response(&mut socket, &outbound).await?
                }
            };
            if !matches!(method, Method::Reconcile { .. }) && value["command"] != method.command() {
                return Err(CallError::new(
                    "invalid_response",
                    "daemon replied for a different command",
                ));
            }
            validate_submission_success(method, &value)?;
            Ok(value)
        })
        .await
        .map_err(|_| {
            CallError::new(
                if reached {
                    "deadline_exceeded"
                } else {
                    "local_zynk_unavailable"
                },
                "v4 call deadline exceeded; no automatic retry occurs",
            )
        })?
    });
    runtime.shutdown_timeout(TARGET_SLOT_LIMIT);
    result.map_err(|mut error| {
        if dispatched && matches!(method, Method::Submit(_)) {
            error = CallError::new(
                "delivery_unknown",
                format!(
                    "{}; reconcile the original request ID; no input was retried",
                    error.message
                ),
            );
        } else if reached && !error.reported && error.code == "local_zynk_unavailable" {
            error.code = "daemon_disconnected".into();
        }
        error.reached = reached;
        error.dispatched = dispatched;
        error.issued_request_id = issued_request_id;
        error
    })
}

fn approval_needed(transport: &'static str, message: String) -> CallError {
    let mut error = CallError::new("authority_approval_required", message);
    error.approval_transport = Some(transport);
    error
}

fn unix_connect_error(path: &std::path::Path, error: std::io::Error) -> CallError {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return approval_needed("unix_socket", format!("permission denied for the local zynk Unix socket {}; check path permissions or approve this exact command in the sandbox",path.display()));
    }
    let absent = matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    );
    let mut error = CallError::new(
        "local_zynk_unavailable",
        format!(
            "connect {}: {error}; no daemon was autostarted",
            path.display()
        ),
    );
    error.absent = absent;
    error
}

fn socket_error(path: &std::path::Path, error: custody::SocketError) -> CallError {
    match error {
        custody::SocketError::Connect(error) => unix_connect_error(path, error),
        custody::SocketError::Custody(error) => CallError::new(
            "local_zynk_unavailable",
            format!(
                "v4 socket custody at {}: {error}; no request bytes sent",
                path.display()
            ),
        ),
    }
}

#[cfg(any(test, target_os = "macos"))]
pub(super) fn mach_overload(value: &serde_json::Value) -> Option<CallError> {
    (value["command"] == "zynk protocol"
        && value["result"] == "failed"
        && value["code"] == "overloaded")
        .then(|| {
            let mut error = CallError::new(
                "overloaded",
                "Mach authority connection limit reached; nothing was dispatched",
            );
            error.reported = true;
            error
        })
}

pub(super) fn codex_session_start(path: &std::path::Path, instance: &str) {
    use crate::core::protocol::CODEX_HOOK_LIMIT;
    let deadline = tokio::time::Instant::now() + CODEX_HOOK_LIMIT;
    let Some(namespace) = path.to_str().filter(|_| path.is_absolute()) else {
        return;
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let request = |method| Request {
        protocol: PROTOCOL.into(),
        major: MAJOR,
        instance: instance.into(),
        namespace: namespace.into(),
        method,
    };
    runtime.block_on(async {
        let _ = tokio::time::timeout_at(deadline, async {
            #[cfg(target_os = "macos")]
            let client = crate::authority::darwin::Client::connect(path).ok()?;
            #[cfg(target_os = "linux")]
            let mut socket = {
                let mut socket = custody::connect(path).await.ok()?;
                if exchange(&mut socket, &request(Method::Hello)).await.ok()?["result"] != "ok" {
                    return None;
                }
                socket
            };
            let session_id = tokio::task::spawn_blocking(read_codex_hook).await.ok()??;
            let outbound = request(Method::CodexSessionStart { session_id });
            #[cfg(target_os = "macos")]
            {
                let bytes = client
                    .request_authority(&outbound, deadline.into_std())
                    .ok()?;
                decode_response(&bytes, &outbound).ok()
            }
            #[cfg(target_os = "linux")]
            exchange(&mut socket, &outbound).await.ok()
        })
        .await;
    });
    // Only the helper process invokes this path. On timeout a blocked stdin
    // worker must not keep the process alive or delay the agent.
    runtime.shutdown_timeout(Duration::ZERO);
}

fn read_codex_hook() -> Option<String> {
    use std::io::Read;
    const LIMIT: usize = 16 * 1024;
    let mut bytes = Vec::new();
    std::io::stdin()
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > LIMIT {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct HookInput {
        hook_event_name: String,
        source: String,
        session_id: String,
    }
    let input: HookInput = serde_json::from_slice(&bytes).ok()?;
    (input.hook_event_name == "SessionStart"
        && matches!(
            input.source.as_str(),
            "startup" | "resume" | "clear" | "compact" | "fork"
        )
        && crate::authority::codex::valid_session_id(&input.session_id))
    .then_some(input.session_id)
}

fn validate_submission_success(
    method: &Method,
    value: &serde_json::Value,
) -> Result<(), CallError> {
    if value["result"] != "ok" {
        return Ok(());
    }
    let (requested_id, command_matches) = match method {
        Method::Submit(params) => (
            params.request_id.as_deref(),
            value["command"] == params.command.as_str(),
        ),
        // Reconciliation returns the original command, which can differ from
        // the spelling used to request the read.
        Method::Reconcile { request_id, .. } => (
            Some(request_id.as_str()),
            matches!(value["command"].as_str(), Some("zynk send" | "zynk reply")),
        ),
        _ => return Ok(()),
    };
    let message_id = value["message_id"]
        .as_str()
        .and_then(|id| id.strip_prefix("msg_"));
    let valid_id = message_id.is_some_and(|id| {
        id.len() == 16
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    if !command_matches
        || requested_id.is_none()
        || value["request_id"].as_str() != requested_id
        || !valid_id
        || value["delivery_status"] != "submitted"
        || !valid_party_types(&value["from"])
        || !valid_party_types(&value["to"])
        || value
            .get("status_override")
            .is_some_and(|record| !object_strings(record, &["state", "kind", "msg"]))
        || value["target_resolution"] != "resolved"
        || !value["next"]
            .as_str()
            .is_some_and(|next| !next.trim().is_empty())
        || value.get("error").is_some()
        || !value["proof"]["proof_source"]
            .as_str()
            .is_some_and(crate::adapters::InputProof::accepts_operation)
        || !value["submitted_at"]
            .as_str()
            .is_some_and(valid_submission_time)
    {
        return Err(CallError::new(
            "invalid_response",
            "message reply did not establish the requested submission",
        ));
    }
    Ok(())
}

async fn exchange(
    socket: &mut tokio::net::UnixStream,
    request: &Request,
) -> Result<serde_json::Value, CallError> {
    let bytes = encode_json(request, MAX_REQUEST_BYTES).map_err(frame_error)?;
    exchange_frame(socket, request, &bytes).await
}

fn early_refusal_write_error(error: &std::io::Error) -> bool {
    // XNU sosend unlocks during copying; AF_UNIX uipc_send can then return
    // ENOTCONN on teardown. EPROTOTYPE remains the Darwin defense in depth.
    #[cfg(target_os = "macos")]
    if matches!(
        error.raw_os_error(),
        Some(libc::EPROTOTYPE | libc::ENOTCONN)
    ) {
        return true;
    }
    matches!(
        error.kind(),
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
    )
}

async fn exchange_frame(
    socket: &mut tokio::net::UnixStream,
    request: &Request,
    bytes: &[u8],
) -> Result<serde_json::Value, CallError> {
    #[cfg(test)]
    let written = match tests::take_write_error() {
        Some(error) => Err(FrameError::Io(error)),
        None => write_frame_async(socket, bytes, MAX_REQUEST_BYTES).await,
    };
    #[cfg(not(test))]
    let written = write_frame_async(socket, bytes, MAX_REQUEST_BYTES).await;
    let value = match written {
        Ok(()) => read_response(socket, request).await?,
        Err(FrameError::Io(error)) if early_refusal_write_error(&error) => {
            // An early refusal can already be queued when the peer closes.
            // Read once under call()'s remaining deadline; never resend.
            match read_response(socket, request).await {
                Ok(value)
                    if value["command"] == request.method.command()
                        && value["result"] == "failed"
                        && value["code"].as_str().is_some_and(|code| !code.is_empty()) =>
                {
                    value
                }
                _ => return Err(frame_error(FrameError::Io(error))),
            }
        }
        Err(error) => return Err(frame_error(error)),
    };
    if value["command"] != request.method.command() {
        return Err(CallError::new(
            "invalid_response",
            "daemon replied for a different pre-dispatch command",
        ));
    }
    if value["result"] == "failed" {
        let code = value["code"]
            .as_str()
            .filter(|code| !code.is_empty())
            .ok_or_else(|| CallError::new("invalid_response", "v4 refusal has no error code"))?;
        let mut error = CallError::new(
            code.to_owned(),
            value["message"]
                .as_str()
                .unwrap_or("v4 pre-dispatch request refused"),
        );
        error.reported = true;
        return Err(error);
    }
    Ok(value)
}
async fn read_response(
    socket: &mut tokio::net::UnixStream,
    request: &Request,
) -> Result<serde_json::Value, CallError> {
    let bytes = read_frame_async(socket, MAX_REPLY_BYTES)
        .await
        .map_err(|error| match error {
            FrameError::TooLarge { .. } => CallError::new("reply_too_large", error.to_string()),
            error => frame_error(error),
        })?;
    decode_response(&bytes, request)
}

fn decode_response(bytes: &[u8], request: &Request) -> Result<serde_json::Value, CallError> {
    let response: Response = serde_json::from_slice(bytes)
        .map_err(|e| CallError::new("invalid_response", e.to_string()))?;
    if response.protocol != PROTOCOL
        || response.major != MAJOR
        || response.instance != request.instance
        || response.namespace != request.namespace
    {
        return Err(CallError::new(
            "protocol_mismatch",
            "wrong v4 protocol, instance or namespace; no method was authorized by this handshake",
        ));
    }
    if !matches!(response.data["result"].as_str(), Some("ok" | "failed")) {
        return Err(CallError::new(
            "invalid_response",
            "response has no complete F4 result",
        ));
    }
    Ok(response.data)
}
fn frame_error(error: FrameError) -> CallError {
    let code = match error {
        FrameError::TooLarge { .. } => "request_too_large",
        FrameError::ProtocolMismatch => "protocol_mismatch",
        _ => "local_zynk_unavailable",
    };
    CallError::new(code, error.to_string())
}

#[cfg(test)]
pub(crate) async fn fixture_exchange_frame(
    socket: &mut tokio::net::UnixStream,
    request: &Request,
    bytes: &[u8],
) -> Result<serde_json::Value, CallError> {
    exchange_frame(socket, request, bytes).await
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        static WRITE_ERROR: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn take_write_error() -> Option<std::io::Error> {
        WRITE_ERROR.take().map(std::io::Error::from_raw_os_error)
    }

    #[test]
    fn early_refusal_write_error_is_narrow_and_platform_specific() {
        let classify = |errno| early_refusal_write_error(&std::io::Error::from_raw_os_error(errno));
        assert!(classify(libc::EPIPE));
        assert!(classify(libc::ECONNRESET));
        for errno in [libc::EINVAL, libc::EACCES, libc::EAGAIN] {
            assert!(
                !classify(errno),
                "unexpected early-refusal read for errno {errno}"
            );
        }
        assert_eq!(
            classify(libc::EPROTOTYPE),
            cfg!(target_os = "macos"),
            "EPROTOTYPE early-refusal classification"
        );
        assert_eq!(
            classify(libc::ENOTCONN),
            cfg!(target_os = "macos"),
            "ENOTCONN early-refusal classification"
        );
    }

    #[cfg(target_os = "macos")]
    async fn enotconn_with_queued_response(bytes: Option<Vec<u8>>) -> CallError {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let request = hello();
        let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
        if let Some(bytes) = bytes {
            write_frame_async(&mut server, &bytes, MAX_REPLY_BYTES)
                .await
                .unwrap();
        }
        server.shutdown().await.unwrap();
        WRITE_ERROR.set(Some(libc::ENOTCONN));
        let error = tokio::time::timeout(TARGET_SLOT_LIMIT, exchange(&mut client, &request))
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            WRITE_ERROR.take().is_none(),
            "write-error seam was not reached"
        );
        client.shutdown().await.unwrap();
        let mut input = Vec::new();
        assert_eq!(
            tokio::time::timeout(TARGET_SLOT_LIMIT, server.read_to_end(&mut input))
                .await
                .unwrap()
                .unwrap(),
            0,
            "a failed write must not resend: {input:?}"
        );
        error
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn m3_f2_enotconn_queued_refusal_is_reported_without_hello_or_resend() {
        let bytes = encode_json(&response(&hello()), MAX_REPLY_BYTES).unwrap();
        let error = enotconn_with_queued_response(Some(bytes)).await;
        assert_eq!(error.code, "overloaded", "{error:?}");
        assert!(
            error.reported && !error.reached && !error.dispatched,
            "{error:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn m3_f2_enotconn_invalid_or_absent_response_keeps_the_original_error() {
        let original = frame_error(FrameError::Io(std::io::Error::from_raw_os_error(
            libc::ENOTCONN,
        )));
        let request = hello();
        let mut cases = vec![("absent", None), ("invalid-json", Some(b"{".to_vec()))];
        for case in [
            "protocol",
            "major",
            "instance",
            "namespace",
            "command",
            "success",
            "missing-code",
            "empty-code",
            "non-string-code",
        ] {
            let mut response = response(&request);
            match case {
                "protocol" => response.protocol = "other".into(),
                "major" => response.major += 1,
                "instance" => response.instance = "other".into(),
                "namespace" => response.namespace = "other".into(),
                "command" => response.data["command"] = "zynk send".into(),
                "success" => response.data["result"] = "ok".into(),
                "missing-code" => {
                    response.data.as_object_mut().unwrap().remove("code");
                }
                "empty-code" => response.data["code"] = "".into(),
                "non-string-code" => response.data["code"] = 57.into(),
                _ => unreachable!(),
            }
            cases.push((case, Some(encode_json(&response, MAX_REPLY_BYTES).unwrap())));
        }
        for (case, bytes) in cases {
            let error = enotconn_with_queued_response(bytes).await;
            assert_eq!(error.code, original.code, "{case}: {error:?}");
            assert_eq!(error.message, original.message, "{case}: {error:?}");
            assert!(
                !error.reported && !error.reached && !error.dispatched,
                "{case}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn gate2_minor7_preserves_the_daemon_code_without_an_allowlist() {
        let request = hello();
        let mut observed = Vec::new();
        for code in [
            "writer_unavailable",
            "request_too_large",
            "future_explicit_refusal",
        ] {
            let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
            let mut response = response(&request);
            response.data["code"] = code.into();
            let (result, ()) = tokio::join!(exchange(&mut client, &request), async {
                read_frame_async(&mut server, MAX_REQUEST_BYTES)
                    .await
                    .unwrap();
                write_frame_async(
                    &mut server,
                    &encode_json(&response, MAX_REPLY_BYTES).unwrap(),
                    MAX_REPLY_BYTES,
                )
                .await
                .unwrap();
            });
            observed.push(result.unwrap_err().code);
        }
        assert_eq!(
            observed,
            [
                "writer_unavailable",
                "request_too_large",
                "future_explicit_refusal"
            ]
        );
    }

    #[tokio::test]
    async fn overload_response_queued_before_broken_pipe_keeps_the_actual_code() {
        let request = hello();
        let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
        let response = response(&request);
        write_frame_async(
            &mut server,
            &encode_json(&response, MAX_REPLY_BYTES).unwrap(),
            MAX_REPLY_BYTES,
        )
        .await
        .unwrap();
        drop(server);
        let error = tokio::time::timeout(TARGET_SLOT_LIMIT, exchange(&mut client, &request))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code, "overloaded", "{error:?}");
    }

    #[tokio::test]
    async fn overload_close_without_a_response_still_reports_unavailable() {
        let request = hello();
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
        drop(server);
        let error = tokio::time::timeout(TARGET_SLOT_LIMIT, exchange(&mut client, &request))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code, "local_zynk_unavailable");
    }

    #[tokio::test]
    async fn overload_recovery_never_accepts_a_misrouted_invalid_or_oversize_response() {
        const CHILD: &str = "ZYNK_V4_TEST_OVERLOAD_RESPONSE";
        if std::env::var_os(CHILD).is_none() {
            // A concurrent test's fork can retain a peer after our drop. Make
            // these close-before-write fixtures in their own exec'd process.
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cli::client::tests::overload_recovery_never_accepts_a_misrouted_invalid_or_oversize_response", "--nocapture"])
                .env(CHILD, "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn().unwrap();
            let limit = std::time::Instant::now() + TARGET_SLOT_LIMIT * 8;
            loop {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                if std::time::Instant::now() >= limit {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("isolated overload fixture exceeded its existing eight-case bound");
                }
                std::thread::sleep(Duration::from_millis(10));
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
        use tokio::io::AsyncWriteExt;
        let request = hello();
        for case in [
            "protocol",
            "major",
            "instance",
            "namespace",
            "command",
            "result",
            "oversize",
            "truncated",
        ] {
            let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
            let mut response = response(&request);
            match case {
                "protocol" => response.protocol = "other".into(),
                "major" => response.major += 1,
                "instance" => response.instance = "other".into(),
                "namespace" => response.namespace = "other".into(),
                "command" => response.data["command"] = "zynk send".into(),
                "result" => response.data["result"] = "unknown".into(),
                _ => {}
            }
            if matches!(case, "oversize" | "truncated") {
                server.write_all(b"ZYN4").await.unwrap();
                let size = if case == "oversize" {
                    MAX_REPLY_BYTES as u32 + 1
                } else {
                    64
                };
                server.write_all(&size.to_be_bytes()).await.unwrap();
            } else {
                write_frame_async(
                    &mut server,
                    &encode_json(&response, MAX_REPLY_BYTES).unwrap(),
                    MAX_REPLY_BYTES,
                )
                .await
                .unwrap();
            }
            drop(server);
            let error = tokio::time::timeout(TARGET_SLOT_LIMIT, exchange(&mut client, &request))
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(error.code, "local_zynk_unavailable", "{case}: {error:?}");
        }
    }

    fn hello() -> Request {
        Request {
            protocol: PROTOCOL.into(),
            major: MAJOR,
            instance: "default".into(),
            namespace: "private-test-namespace".into(),
            method: Method::Hello,
        }
    }

    fn response(request: &Request) -> Response {
        Response {
            protocol: request.protocol.clone(),
            major: request.major,
            instance: request.instance.clone(),
            namespace: request.namespace.clone(),
            data: serde_json::json!({"result":"failed","command":"zynk protocol","code":"overloaded","message":"connection capacity reached"}),
        }
    }
    #[test]
    fn g3d_d1_connect_permission_denied_retains_the_approval_path() {
        let error = socket_error(
            std::path::Path::new("/owned/fixture.sock"),
            custody::SocketError::Connect(std::io::ErrorKind::PermissionDenied.into()),
        );
        assert_eq!(error.code, "authority_approval_required");
        assert_eq!(error.approval_transport, Some("unix_socket"));
        assert!(!error.dispatched);
        assert!(!error.absent);
    }
}
