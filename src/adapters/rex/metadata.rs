//! Optional presentation metadata, never identity or a send prerequisite.
use crate::core::message::Party;
use std::{process::Stdio, time::Duration};
use tokio::{
    process::Command,
    time::{timeout_at, Instant},
};

pub(crate) async fn git(party: &mut Party, deadline: Instant) {
    // Measured two-command cost is recorded with the author evidence. Reserve
    // headroom for proof completion; unavailable or slow git simply stays absent.
    if deadline.saturating_duration_since(Instant::now()) < Duration::from_millis(100) {
        return;
    }
    let Some(cwd) = party.cwd.as_deref() else {
        return;
    };
    let cutoff = deadline.min(Instant::now() + Duration::from_millis(25));
    let (branch, sha) = tokio::join!(
        field(cwd, "--abbrev-ref", cutoff),
        field(cwd, "--short", cutoff)
    );
    party.branch = branch.filter(|value| value != "HEAD");
    party.git_sha =
        sha.filter(|value| value.len() >= 4 && value.bytes().all(|c| c.is_ascii_hexdigit()));
}

async fn field(cwd: &str, option: &str, deadline: Instant) -> Option<String> {
    let mut command = Command::new("git");
    command
        .args(["-C", cwd, "rev-parse", option, "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command.env("GIT_NO_REPLACE_OBJECTS", "1");
    let output = timeout_at(deadline, command.output()).await.ok()?.ok()?;
    if Instant::now() >= deadline || !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control))
        .then_some(value)
}
