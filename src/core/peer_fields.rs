//! Common type checks for local F4 and checked peer outcomes.

pub(crate) fn bound_refusal_context(value: serde_json::Value) -> serde_json::Value {
    use serde_json::json;
    if crate::core::frame::encode_json(&value, 16 * 1024).is_ok() {
        return value;
    }
    let mut bounded = json!({"details_omitted":true});
    if matches!(value["effect"].as_str(), Some("not_submitted" | "unknown")) {
        bounded["effect"] = value["effect"].clone();
    }
    if matches!(
        value["peer_code"].as_str(),
        Some("backend_unavailable" | "backend_unsupported")
    ) {
        bounded["peer_code"] = value["peer_code"].clone();
    }
    if let Some(withheld) = value["enter_withheld"].as_bool() {
        bounded["enter_withheld"] = withheld.into();
    }
    bounded
}

pub(crate) fn object_strings(value: &serde_json::Value, known: &[&str]) -> bool {
    value.as_object().is_some_and(|fields| {
        known
            .iter()
            .all(|key| fields.get(*key).is_none_or(serde_json::Value::is_string))
    })
}

pub(crate) fn valid_party_types(party: &serde_json::Value) -> bool {
    object_strings(
        party,
        &[
            "agent",
            "pane",
            "terminal_id",
            "identity_verification",
            "workspace",
            "tab",
            "cwd",
            "branch",
            "git_sha",
            "host",
            "backend",
            "endpoint",
            "generation",
            "identity_tier",
            "session_provenance",
        ],
    ) && party
        .get("agent_session")
        .is_none_or(|session| object_strings(session, &["agent", "source", "kind", "value"]))
}

pub(crate) fn valid_submission_time(value: &str) -> bool {
    // Both local and peer writers use the canonical UTC second format.
    let b = value.as_bytes();
    if b.len() != 20
        || !b.is_ascii()
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return false;
    }
    let numeric = |from, to| {
        value
            .get(from..to)
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u32>().ok())
    };
    let (Some(year), Some(month), Some(day)) = (numeric(0, 4), numeric(5, 7), numeric(8, 10))
    else {
        return false;
    };
    let days = match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return false,
    };
    (1..=days).contains(&day)
        && numeric(11, 13).is_some_and(|h| h < 24)
        && numeric(14, 16).is_some_and(|m| m < 60)
        && numeric(17, 19).is_some_and(|s| s < 60)
}
