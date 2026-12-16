//! Shared local Rex block target selector rules and ambiguity formatting.
//!
//! Used by both `send`/`reply` (`adapters::rex`) and `pane`/`wait` (`cli::pane`)
//! so local selector matching, v3 pane ID detection, candidate JSON shape
//! (`{id, label, session}`), control-character escaping, and error-budget sizing
//! stay identical across the CLI and daemon.

use crate::core::{header::escape_metadata, message::SendError};
use serde_json::{json, Value};

pub const MAX_AMBIGUOUS_CANDIDATES: usize = 32;
pub const UNRESOLVED_ERROR_BUDGET_BYTES: usize = 4096;
pub(crate) const LOCAL_REX_TERMINAL_NOT_FOUND: &str = "there is no matching local Rex terminal";
pub const V3_PANE_ID_ERROR_MESSAGE: &str =
    "v3 pane ids no longer exist; use `zynk pane list` for Rex block ids or labels";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct AmbiguousCandidate {
    pub id: String,
    pub label: String,
    pub session: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmbiguousSummary {
    pub candidates: Vec<AmbiguousCandidate>,
    pub total: usize,
    pub truncated: bool,
    pub message: String,
}

pub fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
}

pub fn is_short_hex_id(selector: &str) -> bool {
    selector.len() >= 6 && selector.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn block_uuid_hex(block_id: &str) -> Option<String> {
    let rest = block_id.strip_prefix("block:")?;
    if !rest.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return None;
    }
    let hex: String = rest
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (hex.len() >= 6).then_some(hex)
}

/// Returns the 6-character lowercase short ID for a Rex UUID block, or a
/// char-safe tail of up to 6 Unicode scalar values for non-UUID block IDs.
pub fn short_id(block_id: &str) -> String {
    if let Some(hex) = block_uuid_hex(block_id) {
        return hex[hex.len() - 6..].to_owned();
    }
    let raw = block_id.strip_prefix("block:").unwrap_or(block_id);
    let tail: Vec<char> = raw.chars().rev().take(6).collect();
    tail.into_iter().rev().collect()
}

pub fn is_v3_pane_id(raw: &str) -> bool {
    let trimmed = raw
        .strip_prefix("pane:")
        .or_else(|| {
            raw.get(..5)
                .filter(|p| p.eq_ignore_ascii_case("pane:"))
                .map(|_| &raw[5..])
        })
        .unwrap_or(raw);
    let parts: Vec<&str> = trimmed.split(':').collect();
    let prefixed_digits = |part: &str, prefix: u8| {
        let bytes = part.as_bytes();
        bytes.len() >= 2
            && bytes[0].eq_ignore_ascii_case(&prefix)
            && bytes[1..].iter().all(u8::is_ascii_digit)
    };
    match parts.as_slice() {
        [w, p] => prefixed_digits(w, b'w') && prefixed_digits(p, b'p'),
        [w, t, p] => {
            prefixed_digits(w, b'w') && prefixed_digits(t, b't') && prefixed_digits(p, b'p')
        }
        _ => false,
    }
}

pub fn matches_local_block(block_id: &str, block_label: &str, selector: &str) -> bool {
    if selector.is_empty() {
        return false;
    }
    let block_uuid = block_id.strip_prefix("block:");
    let full_id_match = selector == block_id
        || block_uuid.is_some_and(|u| {
            selector
                .strip_prefix("block:")
                .is_some_and(|rest| rest.eq_ignore_ascii_case(u))
                || (is_uuid(selector) && selector.eq_ignore_ascii_case(u))
        });
    let label_match = !block_label.is_empty() && selector == block_label;
    let suffix_match = is_short_hex_id(selector)
        && block_uuid_hex(block_id).is_some_and(|hex| {
            hex.len() >= selector.len()
                && hex[hex.len() - selector.len()..].eq_ignore_ascii_case(selector)
        });
    full_id_match || label_match || suffix_match
}

pub(crate) fn unique_suffix(block: &str, matches_other: impl Fn(&str) -> bool) -> Option<String> {
    let hex = block_uuid_hex(block)?;
    (6..=hex.len())
        .map(|len| &hex[hex.len() - len..])
        .find(|token| !matches_other(token))
        .map(str::to_owned)
}

pub fn format_candidate_human(candidate: &AmbiguousCandidate) -> String {
    format!(
        "{{id: {}, label: {}, session: {}}}",
        escape_metadata(&candidate.id),
        escape_metadata(if candidate.label.is_empty() {
            "-"
        } else {
            &candidate.label
        }),
        escape_metadata(&candidate.session),
    )
}

fn format_ambiguous_message(
    prefix: &str,
    suffix_tail: &str,
    shown: &[AmbiguousCandidate],
    total: usize,
) -> String {
    let summary = shown
        .iter()
        .map(format_candidate_human)
        .collect::<Vec<_>>()
        .join(", ");
    let more = if total > shown.len() {
        let omitted = total - shown.len();
        if summary.is_empty() {
            format!("(+{omitted} more)")
        } else {
            format!(" (+{omitted} more)")
        }
    } else {
        String::new()
    };
    format!("{prefix}{summary}{more}{suffix_tail}")
}

fn candidate_context(shown: &[AmbiguousCandidate], total: usize) -> Value {
    let mut context = json!({ "candidates": shown });
    if total > shown.len() {
        context["truncated"] = true.into();
        context["total"] = total.into();
    }
    context
}

/// Builds a `SendError` for an ambiguous target selector sized to fit within
/// `max_bytes` when serialized as JSON (preventing `unresolved.rs`'s 4096-byte
/// fallback from wiping out candidate details).
pub fn build_ambiguous_send_error(
    code: &str,
    prefix: &str,
    suffix_tail: &str,
    all_candidates: &[AmbiguousCandidate],
    max_bytes: usize,
) -> SendError {
    let total = all_candidates.len();
    let cap = total.min(MAX_AMBIGUOUS_CANDIDATES);
    let build = |shown_count: usize| -> SendError {
        let shown = &all_candidates[..shown_count];
        SendError {
            code: code.to_owned(),
            message: format_ambiguous_message(prefix, suffix_tail, shown, total),
            context: Some(candidate_context(shown, total)),
        }
    };
    let fits = |err: &SendError| {
        serde_json::to_vec(err)
            .map(|bytes| bytes.len() <= max_bytes)
            .unwrap_or(false)
    };

    let mut lo = 0usize;
    let mut hi = cap;
    let mut best = 0usize;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if fits(&build(mid)) {
            best = mid;
            lo = mid + 1;
        } else {
            let Some(next_hi) = mid.checked_sub(1) else {
                break;
            };
            hi = next_hi;
        }
    }
    build(best)
}

/// Formats an ambiguity summary capped at `MAX_AMBIGUOUS_CANDIDATES` (and
/// `UNRESOLVED_ERROR_BUDGET_BYTES` for parity with `send`/`reply`).
pub fn build_ambiguous_summary(
    prefix: &str,
    suffix_tail: &str,
    all_candidates: &[AmbiguousCandidate],
) -> AmbiguousSummary {
    let err = build_ambiguous_send_error(
        "pane_ambiguous",
        prefix,
        suffix_tail,
        all_candidates,
        UNRESOLVED_ERROR_BUDGET_BYTES,
    );
    let total = all_candidates.len();
    let shown_count = err
        .context
        .as_ref()
        .and_then(|ctx| ctx.get("candidates"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    AmbiguousSummary {
        candidates: all_candidates[..shown_count].to_vec(),
        total,
        truncated: total > shown_count,
        message: err.message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_matches_full_bare_label_and_hyphen_free_suffix() {
        let id = "block:01a27a24-f2b7-7010-a98c-f23916301fae";
        assert!(matches_local_block(id, "lead", id));
        assert!(matches_local_block(
            id,
            "lead",
            "block:01A27A24-F2B7-7010-A98C-F23916301FAE"
        ));
        assert!(matches_local_block(
            id,
            "lead",
            "01A27A24-F2B7-7010-A98C-F23916301FAE"
        ));
        assert!(matches_local_block(id, "lead", "lead"));
        assert!(matches_local_block(id, "lead", "301fae"));
        assert!(matches_local_block(id, "lead", "301FAE"));
        assert!(matches_local_block(id, "lead", "a98cf23916301fae"));
        assert!(!matches_local_block(id, "lead", "01fae"));
        assert!(!matches_local_block(id, "lead", ""));
        assert!(!matches_local_block(id, "", ""));
    }

    #[test]
    fn v3_pane_id_handles_case_tabs_and_prefix() {
        for raw in ["w4:p10", "W4:P10", "w1:t2:p3", "pane:w4:p10", "PANE:w1:p2"] {
            assert!(is_v3_pane_id(raw), "{raw}");
        }
        for raw in ["301fae", "w1", "p2", "w1:p", "block:w1:p1"] {
            assert!(!is_v3_pane_id(raw), "{raw}");
        }
    }

    #[test]
    fn short_id_is_lowercase_for_uuids_and_char_safe_for_unicode() {
        assert_eq!(
            short_id("block:01A27A24-F2B7-7010-A98C-F23916301FAE"),
            "301fae"
        );
        assert_eq!(short_id("block:αβγδεζηθ"), "γδεζηθ");
        assert_eq!(short_id("block:αβ"), "αβ");
    }

    #[test]
    fn ambiguous_send_error_stays_under_budget_and_escapes_control_chars() {
        let candidates: Vec<AmbiguousCandidate> = (0..30)
            .map(|i| AmbiguousCandidate {
                id: format!("block:00000000-0000-0000-0000-00000001{i:04x}"),
                label: format!("shell\x1b[31m-{i}"),
                session: format!("long-session-name-for-budget-sizing-{i:02}-abcdefghijkl"),
            })
            .collect();
        let err = build_ambiguous_send_error(
            "target_ambiguous",
            "selector matched multiple local Rex terminals: ",
            "; use a full block id",
            &candidates,
            UNRESOLVED_ERROR_BUDGET_BYTES,
        );
        let encoded = serde_json::to_vec(&err).unwrap();
        assert!(
            encoded.len() <= UNRESOLVED_ERROR_BUDGET_BYTES,
            "len={} > 4096",
            encoded.len()
        );
        assert!(!err.message.contains('\x1b'), "unescaped ESC in message");
        assert!(err.message.contains("more)"), "{}", err.message);
        let ctx = err.context.unwrap();
        let shown = ctx["candidates"].as_array().unwrap();
        assert!(!shown.is_empty() && shown.len() < 30);
        assert_eq!(ctx["truncated"], true);
        assert_eq!(ctx["total"], 30);
    }
}
