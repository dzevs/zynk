use serde_json::Value;
use std::{future::Future, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::{timeout_at, Instant},
};

const STDERR_SAMPLE_BYTES: usize = 4096;
const STDERR_EXIT_GRACE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Default)]
pub(super) struct ApiError {
    pub(super) status: Option<u16>,
    pub(super) code: Option<&'static str>,
}

impl ApiError {
    pub(super) fn from_value(error: &Value) -> Self {
        Self {
            status: error
                .get("status")
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok()),
            code: error.get("code").and_then(Value::as_str).and_then(api_code),
        }
    }
}

// Rex 1.0.1's server-owned /llms.txt, Errors. Unknown backend tokens must
// never become dynamic log values, including codes added by later versions.
fn api_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "bad_request" => "bad_request",
        "not_found" => "not_found",
        "method_not_found" => "method_not_found",
        "session_not_found" => "session_not_found",
        "conflict" => "conflict",
        "not_supported" => "not_supported",
        "refused" => "refused",
        "client_unavailable" => "client_unavailable",
        "too_large" => "too_large",
        "revision_too_low" => "revision_too_low",
        "timeout" => "timeout",
        "internal" => "internal",
        "" => return None,
        _ => "other",
    })
}

#[derive(Clone, Copy)]
pub(super) struct StderrClass {
    pub(super) cause: &'static str,
    pub(super) api: ApiError,
    pub(super) bytes: usize,
    pub(super) truncated: bool,
}

pub(super) async fn drain_stderr(
    mut input: impl AsyncRead + Unpin,
    completed: impl Future<Output = ()>,
    deadline: Instant,
) -> StderrClass {
    let mut scratch = vec![0u8; 1024];
    let mut sample = Vec::with_capacity(STDERR_SAMPLE_BYTES);
    let mut bytes = 0usize;
    let interrupted = {
        let drain = async {
            loop {
                match input.read(&mut scratch).await {
                    Ok(0) => break false,
                    Ok(n) => {
                        bytes = bytes.saturating_add(n);
                        let retained = n.min(STDERR_SAMPLE_BYTES - sample.len());
                        sample.extend_from_slice(&scratch[..retained]);
                    }
                    // Diagnostics must not fail an otherwise valid stdout/exit read.
                    Err(_) => break true,
                }
            }
        };
        tokio::pin!(drain);
        tokio::select! {
            interrupted = &mut drain => interrupted,
            _ = completed => {
                // A descendant may retain stderr after waitpid and stdout EOF.
                // Finish the available sample without gating the read outcome.
                let until = deadline.min(Instant::now() + STDERR_EXIT_GRACE);
                timeout_at(until, &mut drain).await.unwrap_or(false)
            }
        }
    };
    let text = String::from_utf8_lossy(&sample);
    let api = text.match_indices("(status=").find_map(|(start, _)| {
        let (trailer, _) = text[start + "(status=".len()..].split_once(')')?;
        let (status, code) = trailer.split_once(" code=")?;
        Some(ApiError {
            status: Some(status.parse::<u16>().ok()?),
            code: api_code(code),
        })
    });
    let cause = if api.is_some() {
        "api_error"
    } else if text.contains("rex server is not running")
        || text.contains("no Rex server is running")
    {
        "server_not_running"
    } else if text.contains("could not be reached") {
        "host_unreachable"
    } else if text.contains("connection refused") {
        "connection_refused"
    } else if text.contains("context deadline exceeded") {
        "deadline_exceeded"
    } else if interrupted || text.contains("interrupted") {
        "interrupted"
    } else if text.contains("API method ") && text.contains(" not found") {
        "method_not_found"
    } else if bytes == 0 {
        "empty"
    } else {
        "unknown"
    };
    // Only closed vocabulary and scalars leave this bounded parser. The raw
    // sample is discarded after EOF or the bounded post-completion grace.
    StderrClass {
        cause,
        api: api.unwrap_or_default(),
        bytes,
        truncated: bytes > STDERR_SAMPLE_BYTES,
    }
}
