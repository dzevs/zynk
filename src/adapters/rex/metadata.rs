//! Optional presentation metadata, never identity or a send prerequisite.
use crate::core::message::Party;
use serde_json::Value;
use std::path::Path;
use std::{process::Stdio, time::Duration};
use tokio::{
    process::Command,
    time::{timeout_at, Instant},
};

fn valid_cwd(cwd: &str) -> bool {
    cwd.len() <= 4096 && Path::new(cwd).is_absolute() && !cwd.chars().any(char::is_control)
}

pub(crate) fn reported_cwd(process: &Value, kind: &str) -> Option<String> {
    process[kind]["cwd"]
        .as_str()
        .filter(|cwd| valid_cwd(cwd))
        .map(str::to_owned)
}

#[cfg(target_os = "linux")]
pub(crate) fn native_cwd(pid: u32) -> Option<String> {
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()?
        .into_os_string()
        .into_string()
        .ok()?;
    valid_cwd(&cwd).then_some(cwd)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn native_cwd(_pid: u32) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn foreground_child_cwd(process: &Value) -> Option<String> {
    let pid = u32::try_from(process["foreground"]["pid"].as_u64()?).ok()?;
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    let mut children = Vec::new();
    for entry in tasks.flatten() {
        if let Ok(ids) = std::fs::read_to_string(entry.path().join("children")) {
            children.extend(
                ids.split_ascii_whitespace()
                    .filter_map(|id| id.parse::<u32>().ok()),
            );
        }
    }
    children.sort_unstable();
    children.dedup();
    children.into_iter().find_map(native_cwd)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn foreground_child_cwd(_process: &Value) -> Option<String> {
    None
}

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
