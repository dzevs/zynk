//! Carried message values, body hashing and F4; v4 boundary amendments follow.
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SendCommand {
    #[serde(rename = "zynk send")]
    ZynkSend,
    #[serde(rename = "zynk reply")]
    ZynkReply,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryStatus {
    Submitted,
}

/// Positive message outcomes mean submitted only, never received or understood.
pub fn delivery_status_for(cmd: SendCommand) -> DeliveryStatus {
    match cmd {
        SendCommand::ZynkSend | SendCommand::ZynkReply => DeliveryStatus::Submitted,
    }
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Party {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<serde_json::Value>,
    // Durable anchors (ADR 0003): workspace/tab at send time, the source cwd, and the
    // git branch/sha resolved from that cwd. Filled best-effort; absent fields are omitted.
    // M2/M4 persist + thread these; M1 only populates them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    /// Present only when Codex exported a session hint. Hints constrain the
    /// pane selected by ZYNK_PANE_ID; they never select or reroute a pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) identity_verification: Option<crate::authority::hints::CodexHintVerification>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_provenance: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SendResult {
    Ok,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetResolution {
    Resolved,
    NotFound,
    Ambiguous,
    /// Resolution could NOT be determined because the transport never reached the
    /// server (a dead/missing socket, an IO error). This is NOT a `not_found` (we
    /// never asked the server) and NOT a `resolved` (we proved nothing). It maps to
    /// the F4 `transport_failed` error code and MUST send nothing.
    Unknown,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Proof {
    pub proof_source: &'static str,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SendError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
}

/// F4 response (ADR 0002 §5). On success: delivery_status+proof+submitted_at set, error None.
/// On failure: error set, and delivery_status/proof/submitted_at ABSENT (never claim a delivery).
#[derive(Clone, Debug, serde::Serialize)]
pub struct SendOutcome {
    pub result: SendResult,
    #[serde(serialize_with = "ser_command")]
    pub command: SendCommand,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_override: Option<serde_json::Value>,
    pub from: Party,
    pub to: Party,
    pub target_resolution: TargetResolution,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub message_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_status: Option<DeliveryStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof: Option<Proof>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<SendError>,
    pub next: String,
}

fn ser_command<S: serde::Serializer>(c: &SendCommand, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(c.as_str())
}

/// Format a UNIX timestamp (seconds since the epoch) as an RFC3339 UTC string
/// (`YYYY-MM-DDThh:mm:ssZ`), with no external date/time dependency. Uses Howard
/// Hinnant's civil-from-days algorithm. Negative timestamps (pre-1970) are
/// clamped to the epoch — M1 only ever passes "now".
pub fn rfc3339_utc(unix_secs: i64) -> String {
    let secs = unix_secs.max(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Convert a count of days since 1970-01-01 to a `(year, month, day)` civil date
/// (proleptic Gregorian). Howard Hinnant, "chrono-Compatible Low-Level Date Algorithms".
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Current wall-clock time as an RFC3339 UTC string. Used for `submitted_at`.
pub fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    rfc3339_utc(secs)
}

pub fn lowercase_hex_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn body_hash(body: &str) -> String {
    lowercase_hex_sha256(body.as_bytes())
}

/// Unique-enough id without a uuid/rand dep: prefix + time-nanos + pid + a
/// process-local counter, sha256-folded to a short hex token.
pub fn new_prefixed_id(prefix: &str) -> String {
    use sha2::{Digest, Sha256};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut h = Sha256::new();
    h.update(prefix.as_bytes());
    h.update(nanos.to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    h.update(seq.to_le_bytes());
    let d = h.finalize();
    let hex: String = d[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}_{hex}")
}

pub fn new_message_id() -> String {
    new_prefixed_id("msg")
}

/// Parse the optional leading `--type <value>` option from a send's args, returning the
/// `(type, body)` pair. `--type` is recognized ONLY while scanning LEADING options: scan from
/// the front — if the next token is `--type`, consume `--type <value>`; if it is `--`, consume it
/// and STOP option scanning; otherwise option scanning STOPS and the text begins at this token.
/// The body is the remaining tokens joined with a single space, so a literal `--type` inside the
/// message body (once text has started, or after `--`) is preserved verbatim.
pub fn parse_type_and_text(args: &[String]) -> (Option<String>, String) {
    let mut message_type: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--type" {
            if let Some(value) = args.get(i + 1) {
                message_type = Some(value.clone());
                i += 2;
            } else {
                // `--type` with no value: not a valid leading option; treat as body start.
                break;
            }
        } else if args[i] == "--" {
            i += 1;
            break;
        } else {
            break;
        }
    }
    (message_type, args[i..].join(" "))
}

/// The trace spec parsed from a leading `--trace <value>` option (feature #107).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TraceSpec {
    /// `--trace <id>`: an explicit, NOT-yet-validated trace id (validated downstream
    /// via [`validate_trace_id`], which surfaces an explicit CLI error on bad input).
    Explicit(String),
    /// `--trace inherit`: copy the trace from the derived parent at send time.
    Inherit,
}

/// Parse leading `--type <T>` and `--trace <V>` options from a send's args, returning
/// `(type, trace, body)`. Generalizes [`parse_type_and_text`]: scan from the FRONT while
/// the next token is a recognized leading option (`--type <v>` or `--trace <v>`); on `--`,
/// consume it and STOP option scanning; on any other token, option scanning STOPS and the
/// body begins there. The body is the remaining tokens joined by a single space, so a
/// literal `--type`/`--trace` inside the body (once text starts, or after `--`) is verbatim.
///
/// `--trace` and `--type` may appear in either order. For a repeated option, LAST-WINS
/// (the final leading `--trace`/`--type` is the effective one) — so `--trace <id>` and
/// `--trace inherit` are alternatives resolved last-wins. The trace value is NOT validated
/// here; an `inherit` literal maps to [`TraceSpec::Inherit`], anything else to
/// [`TraceSpec::Explicit`].
pub fn parse_type_trace_and_text(args: &[String]) -> (Option<String>, Option<TraceSpec>, String) {
    let mut message_type: Option<String> = None;
    let mut trace: Option<TraceSpec> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--type" {
            if let Some(value) = args.get(i + 1) {
                message_type = Some(value.clone());
                i += 2;
            } else {
                // `--type` with no value: not a valid leading option; body starts here.
                break;
            }
        } else if args[i] == "--trace" {
            if let Some(value) = args.get(i + 1) {
                trace = Some(if value == "inherit" {
                    TraceSpec::Inherit
                } else {
                    TraceSpec::Explicit(value.clone())
                });
                i += 2;
            } else {
                // `--trace` with no value: not a valid leading option; body starts here.
                break;
            }
        } else if args[i] == "--" {
            i += 1;
            break;
        } else {
            break;
        }
    }
    (message_type, trace, args[i..].join(" "))
}

/// Maximum length of an explicit `--trace <id>`. A trace_id is a free-form,
/// single-line printable token; 128 chars is generous for a propagated id while
/// keeping the meta_json small. (Locked decision: max 128 chars.)
pub const MAX_TRACE_ID_LEN: usize = 128;

/// Validate + normalize an explicitly provided `--trace <id>` value.
///
/// Locked decisions (feature #107):
/// - Free-form PRINTABLE single-line string; `--trace` is ONLY for explicit input,
///   so this is never called for the absent case — the caller passes `None` then.
/// - `trim` surrounding whitespace; an EMPTY-after-trim value is REJECTED (an
///   explicit `--trace ""`/`--trace "   "` is an error, never a silent no-trace).
/// - REJECT if longer than [`MAX_TRACE_ID_LEN`] chars (counted AFTER trim).
/// - REJECT any ASCII control char (incl. `\t`/`\n`/`\r`) or other Unicode control
///   / non-printable code point — explicit error, NOT a silent strip.
///
/// On success returns the cleaned (trimmed) string. On failure returns a
/// `(code, message)` pair the CLI maps onto its F4 `SendError` surface.
pub fn validate_trace_id(raw: &str) -> Result<String, (&'static str, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err((
            "invalid_trace_id",
            "--trace was given an empty value; provide a printable trace id or omit --trace".into(),
        ));
    }
    let char_count = trimmed.chars().count();
    if char_count > MAX_TRACE_ID_LEN {
        return Err((
            "invalid_trace_id",
            format!("--trace id is {char_count} chars; the maximum is {MAX_TRACE_ID_LEN}"),
        ));
    }
    // Reject ASCII control chars AND any other control / non-printable code point
    // (this also rejects embedded newlines/tabs — a trace id is a single-line token).
    if let Some(bad) = trimmed.chars().find(|c| c.is_control()) {
        return Err((
            "invalid_trace_id",
            format!(
                "--trace id contains a disallowed control character (U+{:04X}); use printable chars only",
                bad as u32
            ),
        ));
    }
    Ok(trimmed.to_string())
}

impl SendCommand {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ZynkSend => "zynk send",
            Self::ZynkReply => "zynk reply",
        }
    }
}

#[allow(clippy::too_many_arguments)]
impl SendOutcome {
    pub fn ok(
        command: SendCommand,
        message_id: String,
        from: Party,
        to: Party,
        target_resolution: TargetResolution,
        message_type: Option<String>,
        proof: Proof,
        submitted_at: String,
    ) -> Self {
        let ds = delivery_status_for(command);
        SendOutcome {
            result: SendResult::Ok,
            command,
            message_id: Some(message_id),
            attempt_id: None,
            conversation_id: None,
            conversation_seq: None,
            body_hash: None,
            runtime_session_id: None,
            socket_namespace: None,
            request_id: None,
            force: None,
            status_override: None,
            from,
            to,
            target_resolution,
            message_type,
            delivery_status: Some(ds),
            proof: Some(proof),
            submitted_at: Some(submitted_at),
            error: None,
            next: match ds {
                DeliveryStatus::Submitted => {
                    "delivered (submitted); agent targets receive a visible Zynk header and can reply via `zynk reply`"
                        .into()
                }
            },
        }
    }

    pub fn failed(
        command: SendCommand,
        message_id: Option<String>,
        from: Party,
        to: Party,
        target_resolution: TargetResolution,
        message_type: Option<String>,
        error: SendError,
    ) -> Self {
        SendOutcome {
            result: SendResult::Failed,
            command,
            message_id,
            attempt_id: None,
            conversation_id: None,
            conversation_seq: None,
            body_hash: None,
            runtime_session_id: None,
            socket_namespace: None,
            request_id: None,
            force: None,
            status_override: None,
            from,
            to,
            target_resolution,
            message_type,
            delivery_status: None,
            proof: None,
            submitted_at: None,
            error: Some(error),
            next: "inspect the error; reconcile an uncertain request without retyping".into(),
        }
    }

    pub fn with_persistence(
        mut self,
        conversation_id: String,
        conversation_seq: i64,
        body_hash: String,
        runtime_session_id: String,
        socket_namespace: String,
    ) -> Self {
        self.conversation_id = Some(conversation_id);
        self.conversation_seq = Some(conversation_seq);
        self.body_hash = Some(body_hash);
        self.runtime_session_id = Some(runtime_session_id);
        self.socket_namespace = Some(socket_namespace);
        self
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
    }

    #[allow(dead_code)]
    pub fn human(&self) -> String {
        let status = self
            .delivery_status
            .map(|d| {
                serde_json::to_string(&d)
                    .unwrap_or_default()
                    .trim_matches('"')
                    .to_string()
            })
            .or_else(|| self.error.as_ref().map(|e| format!("failed:{}", e.code)))
            .unwrap_or_default();
        format!(
            "{} [{}] {} -> {} ({}) id={}",
            serde_json::to_string(&self.result)
                .unwrap_or_default()
                .trim_matches('"'),
            self.command.as_str(),
            self.from.agent.as_deref().unwrap_or("?"),
            self.to.agent.as_deref().unwrap_or("?"),
            status,
            self.message_id.as_deref().unwrap_or("?")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc3339_utc_formats_known_epochs() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        // 2026-06-10T12:34:56Z == 1_781_094_896 seconds since the epoch.
        assert_eq!(rfc3339_utc(1_781_094_896), "2026-06-10T12:34:56Z");
        // Leap-day boundary: 2024-02-29T00:00:00Z.
        assert_eq!(rfc3339_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn now_rfc3339_is_well_formed_zulu() {
        let s = now_rfc3339();
        assert_eq!(s.len(), 20, "len of YYYY-MM-DDThh:mm:ssZ: {s}");
        assert!(s.ends_with('Z'), "UTC suffix: {s}");
        assert!(s.starts_with("20"), "21st-century year: {s}");
        // Round-trips the digit/separator shape.
        let (date, time) = s[..s.len() - 1].split_once('T').expect("T separator");
        assert_eq!(date.split('-').count(), 3, "Y-M-D: {s}");
        assert_eq!(time.split(':').count(), 3, "h:m:s: {s}");
    }

    #[test]
    fn message_id_is_unique_and_nonempty() {
        let a = new_message_id();
        let b = new_message_id();
        assert!(!a.is_empty());
        assert_ne!(a, b);
    }

    fn party(agent: &str, pane: &str) -> Party {
        Party {
            agent: Some(agent.into()),
            pane: Some(pane.into()),
            ..Party::default()
        }
    }

    #[test]
    fn ok_outcome_json_is_stable() {
        let o = SendOutcome::ok(
            SendCommand::ZynkSend,
            "m1".into(),
            party("claude", "w1-2"),
            party("codex", "w1-1"),
            TargetResolution::Resolved,
            Some("review".into()),
            Proof {
                proof_source: "fake.block.event+write",
            },
            "2026-06-10T00:00:00Z".into(),
        );
        let v: serde_json::Value = serde_json::from_str(&o.to_json()).unwrap();
        assert_eq!(v["result"], "ok");
        assert_eq!(v["command"], "zynk send");
        assert_eq!(v["delivery_status"], "submitted");
        assert_eq!(v["proof"]["proof_source"], "fake.block.event+write");
        assert_eq!(v["target_resolution"], "resolved");
        assert_eq!(v["type"], "review");
        for k in ["message_id", "from", "to", "next"] {
            assert!(v.get(k).is_some(), "missing {k}: {v}");
        }
        // A submitted send is TRUTHFUL about `next`: there is no auto-receipt, so it must
        // NOT promise a received state (no "await received"). It states the agent-visible
        // header + the `zynk reply` affordance.
        let next = v["next"].as_str().expect("next is a string");
        assert!(
            !next.contains("await received") && !next.contains("received"),
            "submitted `next` must not promise a received state: {next:?}"
        );
        assert!(
            next.contains("submitted") && next.contains("header") && next.contains("zynk reply"),
            "submitted `next` should describe the header + reply affordance: {next:?}"
        );
        assert!(v.get("error").is_none(), "ok must have no error: {v}");
        assert!(o.human().contains("zynk send") && o.human().contains("m1"));
    }

    #[test]
    fn failed_outcome_claims_no_delivery() {
        let o = SendOutcome::failed(
            SendCommand::ZynkSend,
            Some("m2".into()),
            Party::default(),
            Party::default(),
            TargetResolution::NotFound,
            Some("review".into()),
            SendError {
                code: "target_not_found".into(),
                message: "no agent 'ghost'".into(),
                context: None,
            },
        );
        let v: serde_json::Value = serde_json::from_str(&o.to_json()).unwrap();
        assert_eq!(v["result"], "failed");
        assert_eq!(v["target_resolution"], "not_found");
        assert_eq!(v["error"]["code"], "target_not_found");
        // a FAILED send must NOT claim a delivery happened (ADR 0002/0024 honesty):
        assert!(
            v.get("delivery_status").is_none(),
            "failed must not claim delivery_status: {v}"
        );
        assert!(v.get("proof").is_none(), "failed must not claim proof: {v}");
        assert!(
            v.get("submitted_at").is_none(),
            "failed must not claim submitted_at: {v}"
        );
    }

    #[test]
    fn type_leading_is_parsed() {
        let (t, b) = parse_type_and_text(&[
            "--type".into(),
            "review".into(),
            "hello".into(),
            "world".into(),
        ]);
        assert_eq!(t.as_deref(), Some("review"));
        assert_eq!(b, "hello world");
    }

    #[test]
    fn literal_dashdashtype_in_body_is_preserved() {
        let (t, b) = parse_type_and_text(&["say".into(), "--type".into(), "later".into()]);
        assert_eq!(t, None);
        assert_eq!(b, "say --type later");
    }

    #[test]
    fn double_dash_ends_options() {
        let (t, b) = parse_type_and_text(&["--".into(), "--type".into(), "x".into()]);
        assert_eq!(t, None);
        assert_eq!(b, "--type x");
    }

    #[test]
    fn type_then_double_dash_then_literal() {
        let (t, b) = parse_type_and_text(&[
            "--type".into(),
            "review".into(),
            "--".into(),
            "--foo".into(),
        ]);
        assert_eq!(t.as_deref(), Some("review"));
        assert_eq!(b, "--foo");
    }

    #[test]
    fn no_type_no_dashdash() {
        let (t, b) = parse_type_and_text(&["plain".into(), "body".into()]);
        assert_eq!(t, None);
        assert_eq!(b, "plain body");
    }

    #[test]
    fn validate_trace_id_accepts_a_normal_token() {
        assert_eq!(
            validate_trace_id("review-2026-06-16-a").unwrap(),
            "review-2026-06-16-a"
        );
        // Surrounding whitespace is trimmed.
        assert_eq!(validate_trace_id("  trace-1  ").unwrap(), "trace-1");
        // Printable unicode is allowed.
        assert_eq!(validate_trace_id("café—99").unwrap(), "café—99");
    }

    #[test]
    fn validate_trace_id_rejects_empty_after_trim() {
        assert!(validate_trace_id("").is_err());
        assert!(validate_trace_id("   ").is_err());
    }

    #[test]
    fn validate_trace_id_rejects_over_128_chars() {
        let ok = "a".repeat(MAX_TRACE_ID_LEN);
        assert_eq!(validate_trace_id(&ok).unwrap().len(), MAX_TRACE_ID_LEN);
        let too_long = "a".repeat(MAX_TRACE_ID_LEN + 1);
        let err = validate_trace_id(&too_long).unwrap_err();
        assert_eq!(err.0, "invalid_trace_id");
        assert!(err.1.contains("maximum"));
    }

    #[test]
    fn validate_trace_id_rejects_control_chars_with_explicit_error() {
        for bad in ["a\tb", "a\nb", "a\rb", "a\u{0007}b", "a\u{0000}b"] {
            let err = validate_trace_id(bad).unwrap_err();
            assert_eq!(err.0, "invalid_trace_id", "{bad:?} must be rejected");
            assert!(
                err.1.contains("control"),
                "error should mention control char: {:?}",
                err.1
            );
        }
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_trace_explicit_and_inherit() {
        let (t, trace, body) =
            parse_type_trace_and_text(&strs(&["--trace", "x9", "hello", "world"]));
        assert_eq!(t, None);
        assert_eq!(trace, Some(TraceSpec::Explicit("x9".into())));
        assert_eq!(body, "hello world");

        let (_, trace, body) = parse_type_trace_and_text(&strs(&["--trace", "inherit", "hi"]));
        assert_eq!(trace, Some(TraceSpec::Inherit));
        assert_eq!(body, "hi");
    }

    #[test]
    fn parse_trace_interleaves_with_type_either_order() {
        let (t, trace, body) =
            parse_type_trace_and_text(&strs(&["--type", "review", "--trace", "t1", "body"]));
        assert_eq!(t.as_deref(), Some("review"));
        assert_eq!(trace, Some(TraceSpec::Explicit("t1".into())));
        assert_eq!(body, "body");

        let (t, trace, body) =
            parse_type_trace_and_text(&strs(&["--trace", "t1", "--type", "review", "body"]));
        assert_eq!(t.as_deref(), Some("review"));
        assert_eq!(trace, Some(TraceSpec::Explicit("t1".into())));
        assert_eq!(body, "body");
    }

    #[test]
    fn parse_trace_last_wins() {
        // `--trace <id>` then `--trace inherit`: alternatives, last-wins.
        let (_, trace, body) =
            parse_type_trace_and_text(&strs(&["--trace", "first", "--trace", "inherit", "msg"]));
        assert_eq!(trace, Some(TraceSpec::Inherit));
        assert_eq!(body, "msg");
    }

    #[test]
    fn parse_trace_double_dash_and_literal_in_body_preserved() {
        // After `--`, a literal `--trace` is body text, not an option.
        let (_, trace, body) = parse_type_trace_and_text(&strs(&["--", "--trace", "x"]));
        assert_eq!(trace, None);
        assert_eq!(body, "--trace x");
        // Once text has started, `--trace` is verbatim.
        let (_, trace, body) = parse_type_trace_and_text(&strs(&["say", "--trace", "y"]));
        assert_eq!(trace, None);
        assert_eq!(body, "say --trace y");
    }

    #[test]
    fn parse_trace_dangling_flag_is_body_start() {
        // `--trace` with no following token is not a valid leading option; body starts there.
        let (_, trace, body) = parse_type_trace_and_text(&strs(&["--trace"]));
        assert_eq!(trace, None);
        assert_eq!(body, "--trace");
    }

    #[test]
    fn parse_type_and_text_unchanged_baseline() {
        // The new parser does not regress the original `--type` extraction.
        let (t, b) = parse_type_and_text(&strs(&["--type", "review", "hello"]));
        assert_eq!(t.as_deref(), Some("review"));
        assert_eq!(b, "hello");
    }
}
