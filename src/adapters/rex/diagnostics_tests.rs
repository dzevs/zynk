use super::{
    cli::{Cli, Read},
    control::Control,
    link::{PairPaths, Registry},
    wire, LiveServer, RexAdapter,
};
use crate::{authority::native, core::message::SendError, test_support::TestTempDir};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::UnixListener, time::timeout};
use tokio_tungstenite::{accept_hdr_async, tungstenite::Message};
use tracing::instrument::WithSubscriber;

const CANARY: &str = "H4_BACKEND_DOCUMENT_CANARY_7d4b21";
const API_CODES: [(&str, u16); 12] = [
    ("bad_request", 400),
    ("not_found", 404),
    ("method_not_found", 404),
    ("session_not_found", 404),
    ("conflict", 409),
    ("not_supported", 400),
    ("refused", 403),
    ("client_unavailable", 409),
    ("too_large", 413),
    ("revision_too_low", 400),
    ("timeout", 504),
    ("internal", 500),
];

#[derive(Clone, Default)]
pub(super) struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    pub(super) fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        let logs = self.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_env_filter(
                "zynk::rex_cli=debug,zynk::rex_control=debug,zynk::rex_capabilities=warn",
            )
            .with_writer(move || logs.clone())
            .finish()
    }

    pub(super) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

fn fixture(temp: &TestTempDir, script: &str) -> Cli {
    let exe = temp.path().join("rex-fixture");
    std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    Cli::fixture_at(exe)
}

async fn capture(script: &str) -> (Result<Value, SendError>, String) {
    let temp = TestTempDir::new();
    // Complete the request before emitting the intended refusal or signal.
    // An early exit instead races the adapter's stdin write with EPIPE.
    let cli = fixture(&temp, &format!("/bin/cat >/dev/null\n{script}"));
    let logs = Logs::default();
    let result = cli
        .read(Read::Status, RexAdapter::deadline())
        .with_subscriber(logs.subscriber())
        .await;
    (result, logs.text())
}

async fn capture_before_request(script: &str) -> (SendError, String) {
    let temp = TestTempDir::new();
    let cli = fixture(&temp, script);
    let logs = Logs::default();
    // This exceeds the stock Linux x64 and Darwin arm64 pipe capacities.
    // With no stdin reader, the request cannot finish before the child exits.
    let request = "x".repeat(2 * 1024 * 1024);
    let result = timeout(
        Duration::from_secs(10),
        cli.read(Read::Blocks(&request), RexAdapter::deadline())
            .with_subscriber(logs.subscriber()),
    )
    .await
    .expect("capture exceeded its existing deadline and hung");
    (
        result.expect_err("an undelivered request cannot succeed"),
        logs.text(),
    )
}

#[tokio::test]
async fn h4_a1_startup_exit_retains_waitpid_after_a_broken_request_pipe() {
    let (error, logs) = capture_before_request(&format!(
        "printf '%s\\n' '{CANARY} (status=404 code=not_found)' >&2\nexit 3"
    ))
    .await;
    assert_private(&error, &logs);
    assert!(
        error.message.ends_with("Rex refused the operation"),
        "{error:?}"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_exit_code"], 3);
    for field in [
        "exit_code=3",
        "stderr_cause=\"api_error\"",
        "api_status=404",
        "api_code=\"not_found\"",
    ] {
        assert!(logs.contains(field), "missing {field}: {logs}");
    }
}

#[tokio::test]
async fn h4_a1_startup_signal_retains_waitpid_after_a_broken_request_pipe() {
    let (error, logs) =
        capture_before_request(&format!("printf '%s\\n' '{CANARY}' >&2\nkill -TERM \"$$\"")).await;
    assert_private(&error, &logs);
    assert!(
        error.message.ends_with("Rex refused the operation"),
        "{error:?}"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_signal"], 15);
    assert!(error
        .context
        .as_ref()
        .unwrap()
        .get("rex_exit_code")
        .is_none());
    assert!(logs.contains("signal=15"), "{logs}");
    assert!(logs.contains("stderr_cause=\"unknown\""), "{logs}");
}

#[tokio::test]
async fn h4_a1_startup_zero_exit_cannot_accept_an_undelivered_request() {
    let (error, logs) = capture_before_request(&format!(
        "printf '%s\\n' '{CANARY}' >&2\nprintf '{{}}\\n'\nexit 0"
    ))
    .await;
    assert_private(&error, &logs);
    assert!(
        error.message.ends_with("Rex read was interrupted"),
        "{error:?}"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_exit_code"], 0);
    assert!(logs.contains("exit_code=0"), "{logs}");
    assert!(logs.contains("stderr_cause=\"unknown\""), "{logs}");
}

#[tokio::test]
async fn h4_a1_startup_closed_request_with_a_hung_child_keeps_the_deadline() {
    let (error, logs) = capture_before_request("exec 0<&-\nexec /bin/sleep 30").await;
    assert_private(&error, &logs);
    assert!(
        error.message.ends_with("Rex read deadline elapsed"),
        "{error:?}"
    );
    assert!(error
        .context
        .as_ref()
        .unwrap()
        .get("rex_exit_code")
        .is_none());
    assert!(error.context.as_ref().unwrap().get("rex_signal").is_none());
}

fn assert_private(error: &SendError, logs: &str) {
    let envelope = serde_json::to_string(error).unwrap();
    for marker in [CANARY, "ssh://private-host", "/private/backend/document"] {
        assert!(!envelope.contains(marker), "backend text in F4: {envelope}");
        assert!(!logs.contains(marker), "backend text in debug log: {logs}");
    }
    assert_eq!(error.code, "backend_unavailable");
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
}

#[tokio::test]
async fn h4_a1_cli_exit_context_and_debug_are_sanitized() {
    let (result, logs) = capture(&format!(
        "printf '%s\\n' 'Error: {CANARY} ssh://private-host /private/backend/document (status=404 code=session_not_found)' >&2\nexit 3"
    ))
    .await;
    let error = result.unwrap_err();
    assert_private(&error, &logs);
    assert_eq!(
        error.message,
        "server.status on the local Rex server: Rex refused the operation"
    );
    let context = error.context.as_ref().unwrap();
    assert_eq!(context["rex_operation"], "server.status");
    assert_eq!(context["rex_exit_code"], 3);
    assert!(context.get("rex_signal").is_none());
    assert!(context.get("api_code").is_none());
    for field in [
        "zynk::rex_cli",
        "exit_code=3",
        "stderr_cause=\"api_error\"",
        "api_status=404",
        "api_code=\"session_not_found\"",
    ] {
        assert!(logs.contains(field), "missing {field}: {logs}");
    }
}

#[tokio::test]
async fn h4_a1_cli_signal_is_os_context_without_backend_text() {
    let (result, logs) =
        capture(&format!("printf '%s\\n' '{CANARY}' >&2\nkill -TERM \"$$\"")).await;
    let error = result.unwrap_err();
    assert_private(&error, &logs);
    let context = error.context.as_ref().unwrap();
    assert_eq!(context["rex_signal"], 15);
    assert!(context.get("rex_exit_code").is_none());
    assert!(logs.contains("signal=15"), "{logs}");
    assert!(logs.contains("stderr_cause=\"unknown\""), "{logs}");
}

#[tokio::test]
async fn h4_a1_cli_uses_the_pinned_code_allowlist_and_static_causes() {
    for (code, status) in API_CODES.into_iter().chain([
        ("unauthorized", 403),
        ("forbidden", 403),
        ("unavailable", 503),
        (CANARY, 599),
    ]) {
        let (result, logs) = capture(&format!(
            "printf '%s\\n' 'Error: {CANARY} (status={status} code={code})' >&2\nexit 3"
        ))
        .await;
        assert_private(&result.unwrap_err(), &logs);
        let expected = if API_CODES.iter().any(|(known, _)| *known == code) {
            code
        } else {
            "other"
        };
        assert!(logs.contains(&format!("api_code=\"{expected}\"")), "{logs}");
        assert!(logs.contains(&format!("api_status={status}")), "{logs}");
    }
    for (text, cause) in [
        ("", "empty"),
        (
            "rex server is not running at /private/backend/document",
            "server_not_running",
        ),
        (
            "host private-host could not be reached: ssh://private-host",
            "host_unreachable",
        ),
        ("connection refused", "connection_refused"),
        ("context deadline exceeded", "deadline_exceeded"),
        ("interrupted", "interrupted"),
        ("API method private-method not found", "method_not_found"),
        (CANARY, "unknown"),
    ] {
        let script = if text.is_empty() {
            "exit 4".to_owned()
        } else {
            format!("printf '%s\\n' '{text}' >&2\nexit 4")
        };
        let (result, logs) = capture(&script).await;
        assert_private(&result.unwrap_err(), &logs);
        assert!(
            logs.contains(&format!("stderr_cause=\"{cause}\"")),
            "{logs}"
        );
    }
}

#[tokio::test]
async fn h4_a1_noisy_stderr_is_drained_past_the_retained_sample() {
    let noisy = "set -e\n/bin/dd if=/dev/zero bs=1024 count=256 1>&2 2>/dev/null\nprintf '{}\\n'";
    assert_eq!(capture(noisy).await.0.unwrap(), json!({}));
    let (result, logs) = capture(&format!("{noisy}\nexit 3")).await;
    assert_private(&result.unwrap_err(), &logs);
    assert!(logs.contains("stderr_bytes=262144"), "{logs}");
    assert!(logs.contains("stderr_truncated=true"), "{logs}");
    assert!(logs.contains("exit_code=3"), "{logs}");

    // A valid trailer beyond byte 4096 must not enter the classification.
    let (result, logs) = capture(&format!(
        "set -e\n/bin/dd if=/dev/zero bs=4096 count=1 1>&2 2>/dev/null\nprintf '%s' '{CANARY} (status=404 code=not_found)' >&2\nexit 3"
    ))
    .await;
    assert_private(&result.unwrap_err(), &logs);
    assert!(logs.contains("stderr_cause=\"unknown\""), "{logs}");
    assert!(logs.contains("stderr_truncated=true"), "{logs}");
    assert!(!logs.contains("api_status="), "{logs}");
    assert!(!logs.contains("api_code="), "{logs}");
}

#[tokio::test]
async fn h4_g2_01_lingering_stderr_preserves_a_completed_success() {
    let started = std::time::Instant::now();
    let (result, _) = capture("/bin/sleep 6 >/dev/null </dev/null &\nprintf '{}\\n'\nexit 0").await;
    let elapsed = started.elapsed();
    eprintln!("lingering success elapsed_ms={}", elapsed.as_millis());
    assert_eq!(result.unwrap(), json!({}));
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

#[tokio::test]
async fn h4_g2_01_lingering_stderr_keeps_exit_and_trailer_classification() {
    let started = std::time::Instant::now();
    let (result, logs) = capture(&format!(
        "/bin/sleep 6 >/dev/null </dev/null &\nprintf '%s\\n' '{CANARY} (status=404 code=session_not_found)' >&2\nexit 3"
    ))
    .await;
    let elapsed = started.elapsed();
    eprintln!("lingering refusal elapsed_ms={}", elapsed.as_millis());
    let error = result.unwrap_err();
    assert_private(&error, &logs);
    assert!(error.message.ends_with("Rex refused the operation"));
    assert_eq!(error.context.as_ref().unwrap()["rex_exit_code"], 3);
    for field in [
        "exit_code=3",
        "stderr_cause=\"api_error\"",
        "api_status=404",
        "api_code=\"session_not_found\"",
    ] {
        assert!(logs.contains(field), "missing {field}: {logs}");
    }
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

#[tokio::test]
async fn h4_g3_01_stdout_deadline_keeps_an_observed_exit() {
    let (result, logs) = capture(&format!(
        "/bin/sleep 6 </dev/null 2>/dev/null &\nprintf '%s\\n' '{CANARY} (status=404 code=not_found)' >&2\nexit 3"
    ))
    .await;
    let error = result.unwrap_err();
    assert_private(&error, &logs);
    assert!(error.message.ends_with("Rex read deadline elapsed"));
    assert_eq!(error.context.as_ref().unwrap()["rex_exit_code"], 3);
    assert!(logs.contains("exit_code=3"), "{logs}");
    assert!(logs.contains("api_code=\"not_found\""), "{logs}");
}

#[tokio::test]
async fn h4_g3_01_stdout_deadline_keeps_an_observed_signal() {
    let (result, logs) = capture(&format!(
        "/bin/sleep 6 </dev/null 2>/dev/null &\nprintf '%s\\n' '{CANARY}' >&2\nkill -TERM \"$$\""
    ))
    .await;
    let error = result.unwrap_err();
    assert_private(&error, &logs);
    assert!(error.message.ends_with("Rex read deadline elapsed"));
    assert_eq!(error.context.as_ref().unwrap()["rex_signal"], 15);
    assert!(error
        .context
        .as_ref()
        .unwrap()
        .get("rex_exit_code")
        .is_none());
    assert!(logs.contains("signal=15"), "{logs}");
}

#[tokio::test]
async fn h4_g3_01_stdout_budget_keeps_an_observed_exit() {
    // The descendant cannot write until the leader has been reaped. This
    // proves waitpid completed before the stdout budget fails, without sleeps.
    let (result, logs) = capture(&format!(
        "leader=$$\n(while kill -0 \"$leader\" 2>/dev/null; do :; done\nexec /bin/dd if=/dev/zero bs=8192 count=129 2>/dev/null) </dev/null &\nprintf '%s\\n' '{CANARY} (status=404 code=not_found)' >&2\nexit 3"
    ))
    .await;
    let error = result.unwrap_err();
    assert_private(&error, &logs);
    assert!(error
        .message
        .ends_with("Rex read exceeded the response budget"));
    assert_eq!(error.context.as_ref().unwrap()["rex_exit_code"], 3);
    assert!(logs.contains("exit_code=3"), "{logs}");
}

#[tokio::test(start_paused = true)]
async fn h4_g3_02_saved_success_needs_no_stderr_grace_clock() {
    let start = tokio::time::Instant::now();
    let wall = std::time::Instant::now();
    let operation = capture("/bin/sleep 6 >/dev/null </dev/null &\nprintf '{}\\n'\nexit 0");
    tokio::pin!(operation);
    let result = loop {
        tokio::select! {
            biased;
            result = &mut operation => break Some(result),
            // Keep the runtime runnable while real child IO completes. Virtual
            // time cannot advance, so even a 100 ms grace cannot finish here.
            _ = tokio::task::yield_now() => {
                if wall.elapsed() >= Duration::from_secs(2) {
                    break None;
                }
            }
        }
    };
    assert_eq!(tokio::time::Instant::now(), start);
    let (result, _) = result.expect("saved success waited for the stderr grace clock");
    assert_eq!(result.unwrap(), json!({}));
}

#[tokio::test]
async fn h4_a1_long_lived_forward_keeps_null_stderr() {
    let temp = TestTempDir::new();
    let cli = fixture(
        &temp,
        "exec /bin/dd if=/dev/zero bs=1024 count=256 1>&2 2>/dev/null",
    );
    let registry: Registry = serde_json::from_value(
        json!({"hosts":[{"host":{"label":"owned"},"held":false}],"warnings":[]}),
    )
    .unwrap();
    let label = registry.exact("owned").unwrap();
    let paths = PairPaths {
        dial_listen: temp.path().join("out.sock"),
        dial_target: temp.path().join("in.sock"),
        reverse_listen: temp.path().join("peer-out.sock"),
        reverse_target: temp.path().join("peer-in.sock"),
    };
    let mut child = cli.spawn_link(&label, "session:owned", &paths).unwrap();
    let null_stderr = child.stderr.is_none();
    let result = timeout(Duration::from_secs(4), child.wait()).await;
    if result.is_err() {
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
    assert!(
        null_stderr,
        "the long-lived forward acquired an unread stderr pipe"
    );
    assert!(result.unwrap().unwrap().success());
}

async fn refused_control(kind: &str, code: &str, status: Value) -> (SendError, String) {
    let temp = TestTempDir::new();
    let socket = temp.path().join("rex.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let live = LiveServer {
        record: wire::Server {
            epoch: wire::Epoch {
                host_id: "host".into(),
                instance_id: "rex-instance".into(),
            },
            pid: std::process::id(),
            socket,
            session_count: 0,
        },
        native: native::snapshot(std::process::id()).unwrap(),
    };
    let kind = kind.to_owned();
    let code = code.to_owned();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(
            stream,
            |_: &tokio_tungstenite::tungstenite::handshake::server::Request,
             mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    "rex.control.v1".parse().unwrap(),
                );
                Ok(response)
            },
        )
        .await
        .unwrap();
        let hello = ws.next().await.unwrap().unwrap();
        let hello: Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
        assert_eq!(hello["type"], "hello");
        ws.send(Message::Text(json!({"type":"welcome","protocol":"rex.control.v1","api_revision":31,"limits":{"max_message_bytes":1048576}}).to_string().into())).await.unwrap();
        let request = ws.next().await.unwrap().unwrap();
        let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
        assert_eq!(request["method"], "server.version");
        let mut reply = json!({"type":"response","id":request["id"],"seq":0,"error":{"code":code,"message":format!("{CANARY} ssh://private-host /private/backend/document"),"status":status}});
        match kind.as_str() {
            "id_mismatch" => reply["id"] = json!(CANARY),
            "unexpected_type" => reply["type"] = json!(CANARY),
            "malformed_error" => {
                reply["error"] = json!({"code":[CANARY],"status":CANARY,"message":CANARY})
            }
            "error_response" => {}
            _ => panic!("unknown fixture kind"),
        }
        ws.send(Message::Text(reply.to_string().into()))
            .await
            .unwrap();
        let extra = timeout(Duration::from_secs(5), ws.next()).await.unwrap();
        assert!(
            !matches!(extra, Some(Ok(Message::Text(_)))),
            "a refused control issued another RPC"
        );
    });
    let logs = Logs::default();
    let result = Control::open_fixture(live, RexAdapter::deadline())
        .with_subscriber(logs.subscriber())
        .await;
    let error = result.err().expect("the control must refuse the reply");
    server.await.unwrap();
    (error, logs.text())
}

#[tokio::test]
async fn h4_a2_control_errors_are_classified_without_message_text() {
    for (code, status) in API_CODES.into_iter().chain([(CANARY, 599)]) {
        let (error, logs) = refused_control("error_response", code, json!(status)).await;
        assert_private(&error, &logs);
        assert_eq!(error.message, "control.open on the local Rex server: Rex refused or did not acknowledge the current control request");
        assert!(error
            .context
            .as_ref()
            .unwrap()
            .get("rex_exit_code")
            .is_none());
        let expected = if code == CANARY { "other" } else { code };
        for field in [
            "zynk::rex_control".to_owned(),
            "reply_kind=\"error_response\"".to_owned(),
            format!("api_code=\"{expected}\""),
            format!("api_status={status}"),
        ] {
            assert!(logs.contains(&field), "missing {field}: {logs}");
        }
    }
}

#[tokio::test]
async fn h4_a2_control_malformed_and_mismatched_replies_stay_definite_refusals() {
    for kind in ["id_mismatch", "unexpected_type", "malformed_error"] {
        let (error, logs) = refused_control(kind, "not_found", json!(404)).await;
        assert_private(&error, &logs);
        let expected = if kind == "malformed_error" {
            "error_response"
        } else {
            kind
        };
        assert!(
            logs.contains(&format!("reply_kind=\"{expected}\"")),
            "{logs}"
        );
        if kind == "malformed_error" {
            assert!(!logs.contains("api_status="), "{logs}");
            assert!(!logs.contains("api_code="), "{logs}");
        }
    }
}

#[tokio::test]
async fn who_f2_control_preserves_api_code_only_for_a_matching_error_response() {
    let (error, logs) = refused_control("error_response", "not_found", json!(404)).await;
    assert_private(&error, &logs);
    assert_eq!(error.context.as_ref().unwrap()["rex_api_code"], "not_found");
    for kind in ["id_mismatch", "unexpected_type", "malformed_error"] {
        let (error, logs) = refused_control(kind, "not_found", json!(404)).await;
        assert_private(&error, &logs);
        assert!(error
            .context
            .as_ref()
            .unwrap()
            .get("rex_api_code")
            .is_none());
    }
}
