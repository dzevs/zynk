use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

const STDERR_SAMPLE_BYTES: usize = 4096;
pub(super) const STDERR_EXIT_GRACE: Duration = Duration::from_millis(100);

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

// Raw bytes stay private to this classifier, including when its drain is
// cancelled. Only the closed StderrClass can be extracted.
pub(super) struct StderrCapture {
    sample: Vec<u8>,
    bytes: usize,
    interrupted: bool,
}

impl StderrCapture {
    pub(super) fn new() -> Self {
        Self {
            sample: Vec::with_capacity(STDERR_SAMPLE_BYTES),
            bytes: 0,
            interrupted: false,
        }
    }

    pub(super) async fn drain(&mut self, mut input: impl AsyncRead + Unpin) {
        let mut scratch = vec![0u8; 1024];
        loop {
            match input.read(&mut scratch).await {
                Ok(0) => return,
                Ok(n) => {
                    self.bytes = self.bytes.saturating_add(n);
                    let retained = n.min(STDERR_SAMPLE_BYTES - self.sample.len());
                    self.sample.extend_from_slice(&scratch[..retained]);
                }
                // Diagnostics never replace the stdout/waitpid outcome.
                Err(_) => {
                    self.interrupted = true;
                    return;
                }
            }
        }
    }

    pub(super) fn classify(self) -> StderrClass {
        let text = String::from_utf8_lossy(&self.sample);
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
        } else if self.interrupted || text.contains("interrupted") {
            "interrupted"
        } else if text.contains("API method ") && text.contains(" not found") {
            "method_not_found"
        } else if self.bytes == 0 {
            "empty"
        } else {
            "unknown"
        };
        // Only closed vocabulary and scalars leave this bounded parser. The raw
        // sample is discarded after EOF or the bounded post-completion grace.
        StderrClass {
            cause,
            api: api.unwrap_or_default(),
            bytes: self.bytes,
            truncated: self.bytes > STDERR_SAMPLE_BYTES,
        }
    }
}
