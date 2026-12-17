use super::execution::Locations;
use crate::{core::header::escape_metadata, store::db::DbError};
use files::{conflict, Image};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

mod files;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Agent {
    Claude,
    Codex,
    Pi,
    Agy,
}

impl Agent {
    pub(super) const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Pi, Self::Agy];

    pub(super) fn parse(value: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|agent| agent.name() == value)
            .ok_or_else(|| "agent must be claude, codex, pi or agy".into())
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Agy => "agy",
        }
    }

    fn skill_dir(self) -> &'static str {
        match self {
            Self::Claude => ".claude/skills",
            Self::Codex | Self::Pi => ".agents/skills",
            Self::Agy => ".gemini/config/skills",
        }
    }

    pub(super) fn shared_with(self) -> Option<Self> {
        match self {
            Self::Codex => Some(Self::Pi),
            Self::Pi => Some(Self::Codex),
            _ => None,
        }
    }

    fn profile_env(self) -> Option<&'static str> {
        match self {
            Self::Claude => Some("CLAUDE_CONFIG_DIR"),
            Self::Codex => Some("CODEX_HOME"),
            Self::Pi => Some("PI_CODING_AGENT_DIR"),
            Self::Agy => None,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Action {
    Install { agent: Agent, skill_only: bool },
    Uninstall { agent: Agent },
    UninstallShared,
    Status { json: bool, skill_only: bool },
}

impl Action {
    pub(super) fn command(&self) -> &'static str {
        match self {
            Self::Install {
                skill_only: true, ..
            } => "zynk skill install",
            Self::Install { .. } => "zynk integration install",
            Self::Uninstall { .. } | Self::UninstallShared => "zynk integration uninstall",
            Self::Status {
                skill_only: true, ..
            } => "zynk skill status",
            Self::Status { .. } => "zynk integration status",
        }
    }
}

fn quoted(path: &Path) -> Result<String, DbError> {
    let text = path
        .to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .filter(|_| path.is_absolute())
        .ok_or_else(|| {
            conflict("integration commands require absolute UTF-8 paths without controls")
        })?;
    Ok(shell_word(text))
}

fn shell_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

// Accept only the exact single-word encoding emitted by shell_word; this
// identifies an asset without executing or inspecting the old executable.
fn quoted_binary(input: &str) -> Option<(&str, &str)> {
    let mut rest = input.strip_prefix('\'')?;
    let mut path = String::new();
    loop {
        let (part, after) = rest.split_once('\'')?;
        path.push_str(part);
        if let Some(next) = after.strip_prefix("\"'\"'") {
            path.push('\'');
            rest = next;
        } else {
            let word = &input[..input.len() - after.len()];
            return (quoted(Path::new(&path)).ok()?.as_str() == word).then_some((word, after));
        }
    }
}

fn skill_stub(binary: &str) -> String {
    format!(
        "---\nname: zynk\ndescription: Send, reply to, and read Zynk v4 messages.\n---\n\n\
         Run the installed binary's guide:\n\n```sh\n{binary} --skill\n```\n"
    )
}

fn current_executable() -> Result<PathBuf, DbError> {
    std::env::current_exe()
        .map_err(|error| DbError::new("integration_io", format!("current executable: {error}")))
}

fn invocation() -> Result<String, DbError> {
    quoted(&current_executable()?)
}

fn is_executable_file(path: &Path) -> bool {
    if !std::fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: c_path is a valid NUL-terminated path for access(2).
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

fn path_resolves_to(current: &Path, path_env: Option<&std::ffi::OsStr>) -> bool {
    let Some(path_env) = path_env.filter(|value| !value.is_empty()) else {
        return false;
    };
    let Ok(canonical_current) = std::fs::canonicalize(current) else {
        return false;
    };
    for dir in std::env::split_paths(path_env) {
        let candidate = if dir.as_os_str().is_empty() {
            PathBuf::from("zynk")
        } else {
            dir.join("zynk")
        };
        if is_executable_file(&candidate) {
            return std::fs::canonicalize(&candidate)
                .is_ok_and(|resolved| resolved == canonical_current);
        }
    }
    false
}

pub(super) fn guide() -> Result<String, DbError> {
    let current = current_executable()?;
    let binary = quoted(&current)?;
    let command_line = if path_resolves_to(&current, std::env::var_os("PATH").as_deref()) {
        "Use `zynk` directly for the commands below.".to_string()
    } else {
        format!("Use {binary} wherever `zynk` appears below.")
    };
    Ok(format!(
        "# Zynk v4 message guide ({})\n\n\
         {command_line}\n\
         For a non-default installation use the v4 service's configured namespace.\n\n\
         - `zynk who` lists local participants and their copyable pane tokens. `zynk who --linked` also lists the configured Rex peer on either host and reports an unavailable peer explicitly. `zynk whoami` shows your pane, instance and working directory. Use `--json` for structured identity output.\n\
         - `zynk send TARGET [--type TYPE] [--trace ID|inherit] [--] TEXT` starts or continues a conversation. Local TARGET accepts `block:<uuid>`, bare `<uuid>`, exact Rex pane label, or a >=6-char hex UUID suffix (ambiguous matches refuse with candidates; session names are never selectors; linked targets keep qualified syntax).\n\
         - `zynk reply TARGET [--type TYPE] [--trace ID|inherit] [--] TEXT` replies in that conversation. A send or reply carries a trace only with `--trace`, and `--trace inherit` copies the trace of the latest message `TARGET` sent you in that conversation when that message exists and has a trace. Local headers show `<agent> <label> (<short>)` (or `<agent> <short>` for empty/`shell`). Stored pane fields retain their canonical address.\n\
         - For a linked target use `NAME::SELECTOR` with the configured peer instance or the holder's registered label. To reply across hosts, copy only the `NAME::<short>` or canonical `HOST/rex/block:<uuid>` token in the header or history. A label appears before a parenthesized token. Copy the Pane token from `who --linked` to send. You can also use `from_target.address` from inbox or thread JSON.\n\
         - Put send and reply options before the body. Unknown leading options are refused. Put `--` before text that starts with `-`.\n\
         - `zynk inbox`, `zynk thread ID`, `zynk trace ID` and `zynk query TEXT` read history. `zynk query` treats text as plain text by default (`--exact` for a phrase, `--fts-syntax` for raw FTS5).\n\
         - A blocked target needs its operator to answer the dialog. Ordinary sends refuse without typing. `--force` types into a blocked target and its Enter can answer the dialog shown there; use it only deliberately.\n\
         - For `delivery_unknown`, keep the request ID and reconcile with `--retry-request ID`.\n\
         - Claude, Codex, Pi and agy use native pane attribution and live Rex program_status. Agent session IDs are absent from whoami, who, status and headers; resume belongs to Rex.\n\
         - The label is the kind in the Rex status record. Zynk pins the current PID, birth and UID of that record's owner, with sender-specific descent. This provides no historical generation continuity with the process that existed at report time. Labeling has no current-foreground equality. Separately, the unchanged target input fence requires the current foreground to be the owner or its descendant. Supported use requires the agent to be the foreground owner when it reports: launch directly (from a shell or as the pane command) or via exec, including npm shims. A surviving non-exec wrapper is outside that boundary: Rex may retain its exited child's done/error or idle label until the next status change, so another branch can inherit that label and a message can be typed into the wrapper's terminal. Zynk adds no process-name, hook, session or environment heuristic for this case.\n\
         - Codex integration is skill-only (hook=not_required); the legacy codex-session-start command is a harmless no-op. A shared daemon cannot identify its requesting pane; run `codex --no-daemon` or run without the shared daemon (`daemon_auto_start = false` in `[features]`). On macOS, changing that setting while a Codex daemon is already running can open an `incompatible feature settings` dialog.\n\
         - agy is a supported label. With AGY_CLI_OSC7501=off it is a plain endpoint and receives body only. In agy 1.5.30, Ctrl-Z followed by fg can leave bracketed paste (2004) disabled. While it is disabled, Zynk refuses multiline input (including agent headers) with target_bracketed_paste_required before typing (not_submitted, zero input). To restore it, restart agy.\n\
         - Both hosts must run peer revision 3 together. Mixed peer revisions refuse before input.\n\
         - Codex needs an approval policy that permits on-request approval for local zynk access: Unix socket on Linux, Mach lookup on macOS. Approve the specific command once, or use a saved approval limited to the exact zynk command prefix. Keep the sandbox enabled.\n\
         - `zynk pane list [--workspace SESSION] [--json]`, `pane get ID`, `pane read ID [--source visible|recent|recent-unwrapped|detection] [--lines N] [--format text|ansi]`, `pane run ID COMMAND...`, `pane split ID [--direction right|down] [--cwd DIR] [--json] [-- COMMAND...]`, `pane send-text ID TEXT`, `pane send-keys ID KEY...`, and `pane close ID` are client-side wrappers over `rex` on PATH. Targets are resolved across all local terminal blocks by full `block:<uuid>` or bare `<uuid>`, exact pane label, or unique hyphen-free hex suffix of 6+ chars (case-insensitive); ambiguous selectors refuse before input and list `{{id, label, session}}` candidates, session names are never selectors, and v3 pane IDs like `w4:p10` no longer exist. For `pane read`, `detection` maps to `visible` (current screen rows), `recent` includes scrollback, and `recent-unwrapped` adds `--unwrap`.\n\
         - `zynk wait output ID (--match S | --regex R) [--source ...] [--lines N] [--timeout MS] [--raw]` polls `rex capture` until a line matches (`--raw` captures ANSI via `--format vt`). `zynk wait agent-status ID --status idle|working|blocked|done|unknown [--timeout MS]` polls Rex `program_status` (mapping Rex `idle`->`idle`, `working`->`working`, `blocked`->`blocked`, `done`/`error`->`done`, empty/unknown->`unknown`; any `blocked` record takes precedence over the root record).\n\
         - Use Rex directly for tabs, sessions, or layout moves (`tab`, `workspace`, `pane move`, `pane focus` are not in zynk). This binary cannot reach v3 panes.\n",
        env!("CARGO_PKG_VERSION")
    ))
}

pub(super) struct Assets<'a> {
    locations: &'a Locations,
    home: PathBuf,
    profiles: [Option<PathBuf>; Agent::ALL.len()],
    binary: String,
    stub: String,
}

impl<'a> Assets<'a> {
    pub(super) fn discover(locations: &'a Locations) -> Result<Self, DbError> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or_else(|| conflict("integration commands require an absolute HOME"))?;
        quoted(&home)?;
        let mut profiles = std::array::from_fn(|_| None);
        for agent in Agent::ALL {
            if let Some(value) = agent
                .profile_env()
                .and_then(std::env::var_os)
                .filter(|value| !value.is_empty())
            {
                let path = PathBuf::from(value);
                let path = path
                    .strip_prefix("~")
                    .map_or_else(|_| path.clone(), |suffix| home.join(suffix));
                quoted(&path)?;
                profiles[agent as usize] = Some(path);
            }
        }
        let binary = invocation()?;
        let stub = skill_stub(&binary);
        Ok(Self {
            locations,
            home,
            profiles,
            binary,
            stub,
        })
    }

    fn skill(&self, agent: Agent) -> PathBuf {
        self.profiles[agent as usize]
            .as_ref()
            .filter(|_| agent.shared_with().is_none())
            .map_or_else(
                || self.home.join(agent.skill_dir()),
                |base| base.join("skills"),
            )
            .join("zynk/SKILL.md")
    }

    fn legacy_skills(&self, shared: &Path) -> Vec<(Agent, PathBuf)> {
        [Agent::Codex, Agent::Pi]
            .into_iter()
            .filter_map(|agent| {
                let profile = self.profiles[agent as usize]
                    .clone()
                    .or_else(|| (agent == Agent::Pi).then(|| self.home.join(".pi/agent")))?;
                let path = profile.join("skills/zynk/SKILL.md");
                (path != shared).then_some((agent, path))
            })
            .collect()
    }

    fn skill_state(&self, file: Option<&Image>) -> &'static str {
        match file {
            None => "missing",
            Some(image) if image.bytes == self.stub.as_bytes() => "installed",
            Some(image)
                if std::str::from_utf8(&image.bytes)
                    .ok()
                    .and_then(|text| {
                        text.split_once("```sh\n")
                            .and_then(|(_, line)| quoted_binary(line))
                            .map(|(binary, _)| text == skill_stub(binary))
                    })
                    .unwrap_or(false) =>
            {
                "stale"
            }
            Some(_) => "modified",
        }
    }

    pub(super) fn status(&self, skill_only: bool) -> Value {
        let mut rows = serde_json::Map::new();
        let shared_path = self.skill(Agent::Codex);
        let shared = files::read(&shared_path);
        let active = shared.as_ref().ok().and_then(Option::as_ref);
        let legacy: Vec<_> = self
            .legacy_skills(&shared_path)
            .into_iter()
            .filter_map(|(owner, path)| {
                let existing = files::read(&path);
                let alias = existing
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .zip(active)
                    .is_some_and(|(old, active)| old.same_file(active));
                (!alias).then_some((owner, path, existing))
            })
            .collect();
        for agent in Agent::ALL {
            let path = self.skill(agent);
            let individual;
            let existing = if agent.shared_with().is_some() {
                &shared
            } else {
                individual = files::read(&path);
                &individual
            };
            let skill = existing
                .as_ref()
                .map_or("unknown", |image| self.skill_state(image.as_ref()));
            let mut row = json!({"skill":skill,"skill_path":path});
            if let Err(error) = existing {
                row["skill_error"] = json!(error.message);
            } else if skill == "installed" {
                row["skill_sha256"] = hash(self.stub.as_bytes()).into();
            } else if skill == "modified" {
                row["skill_fix"] = "Review the modified zynk skill file and move it aside manually before installing; zynk will not overwrite it.".into();
            } else {
                row["skill_fix"] = format!("{} skill install {}", self.binary, agent.name()).into();
            }
            report_stash(&mut row, "skill", &path);
            if let Some(other) = agent.shared_with() {
                row["skill_shared_with"] = other.name().into();
                for (owner, old, existing) in &legacy {
                    self.report_legacy_skill(&mut row, *owner, old, existing, agent == *owner);
                }
            }
            if !skill_only {
                row["hook"] = "not_required".into();
            }
            rows.insert(agent.name().into(), row);
        }
        Value::Object(rows)
    }

    pub(super) fn change(&self, action: &Action) -> Result<Value, DbError> {
        let (agent, install, remove_shared) = match *action {
            Action::Install { agent, .. } => (agent, true, false),
            Action::Uninstall { agent } => (agent, false, false),
            Action::UninstallShared => (Agent::Codex, false, true),
            Action::Status { .. } => return Err(conflict("status does not edit integrations")),
        };
        if self.locations.state.to_str().is_none() {
            return Err(conflict(
                "ZYNK_STATE or XDG_STATE_HOME must resolve to a UTF-8 path before editing integrations",
            ));
        }
        let path = self.skill(agent);
        let file = self.editable_skill(&path)?;
        let skill = self.skill_state(file.as_ref());
        let shared = agent.shared_with().is_some();
        if shared && file.is_some() && !install && !remove_shared {
            return Err(shared_uninstall_required(&path));
        }
        let legacy_paths = if shared {
            self.legacy_skills(&path)
        } else {
            Vec::new()
        };
        let mut legacy: Vec<(&Path, Image)> = Vec::new();
        for (owner, old) in &legacy_paths {
            if !install && !remove_shared && *owner != agent {
                continue;
            }
            let Some(image) = self.editable_skill(old)? else {
                continue;
            };
            if file.as_ref().is_some_and(|active| active.same_file(&image))
                || legacy.iter().any(|(_, known)| known.same_file(&image))
            {
                continue;
            }
            if !install
                && !remove_shared
                && legacy_paths.iter().any(|(other, name)| {
                    *other != agent
                        && (name == old
                            || files::read(name)
                                .is_ok_and(|seen| seen.is_some_and(|seen| seen.same_file(&image))))
                })
            {
                return Err(shared_uninstall_required(old));
            }
            legacy.push((old, image));
        }
        // Publish the shared skill before retiring old copies.
        if install && matches!(skill, "missing" | "stale") {
            files::write(&path, file.as_ref(), self.stub.as_bytes())?;
        }
        let mut removed = Vec::new();
        let result = (|| {
            for (old, image) in &legacy {
                files::remove(old, image)?;
                removed.push(*old);
                files::remove_managed_skill_dir(old)?;
            }
            if let (false, Some(image)) = (install, file.as_ref()) {
                remove_skill(&path, image)?;
            }
            if remove_shared {
                for asset in std::iter::once(path.as_path())
                    .chain(legacy_paths.iter().map(|(_, path)| path.as_path()))
                {
                    if files::read(asset)?.is_some() {
                        return Err(conflict(format!(
                            "{} is still present after uninstall",
                            asset.display()
                        )));
                    }
                }
            }
            Ok(())
        })();
        result.map_err(|error| {
            if removed.is_empty() && legacy.is_empty() {
                return error;
            }
            let state = files::read(&path)
                .as_ref()
                .map_or("unknown", |image| self.skill_state(image.as_ref()));
            let mut details = vec![error.message];
            details.extend(
                removed
                    .iter()
                    .map(|old| format!("{} removed", old.display())),
            );
            details.push(format!("shared skill at {} is {state}", path.display()));
            DbError::new(error.code, details.join(". "))
        })?;
        let mut result = json!({
            "result": "ok", "command": action.command(),
            "skill": if install {"installed"} else {"missing"}, "skill_path": path,
        });
        if remove_shared {
            result["agents"] = json!([Agent::Codex, Agent::Pi]);
        } else {
            result["agent"] = json!(agent);
        }
        Ok(result)
    }

    fn editable_skill(&self, path: &Path) -> Result<Option<Image>, DbError> {
        let file = files::read(path)?;
        if self.skill_state(file.as_ref()) == "modified" {
            return Err(conflict(format!(
                "{} has local changes; left alone",
                path.display()
            )));
        }
        Ok(file)
    }

    fn report_legacy_skill(
        &self,
        row: &mut Value,
        owner: Agent,
        path: &Path,
        existing: &Result<Option<Image>, DbError>,
        show: bool,
    ) {
        let state = match existing {
            Ok(None) => "missing",
            Ok(Some(file)) if self.skill_state(Some(file)) == "modified" => "modified",
            Ok(Some(_)) => "managed",
            Err(_) => "unknown",
        };
        if matches!(state, "modified" | "unknown")
            && matches!(row["skill"].as_str(), Some("missing" | "stale"))
        {
            row["skill_fix"] = format!(
                "Review the {state} {} at {} before installing the shared skill.",
                legacy_label(owner),
                path.display()
            )
            .into();
        }
        if show {
            if state != "missing" {
                row["legacy_skill"] = json!({"path": path, "state": state});
            }
            if let Err(error) = existing {
                row["legacy_skill"]["error"] = json!(error.message);
            }
            report_stash(row, "legacy_skill", path);
        }
    }
}

fn shared_uninstall_required(path: &Path) -> DbError {
    conflict(format!(
        "{} serves both Codex and Pi. Use zynk integration uninstall codex pi to remove it from both.",
        path.display()
    ))
}

fn legacy_label(agent: Agent) -> &'static str {
    if agent == Agent::Codex {
        "legacy Codex skill"
    } else {
        "legacy Pi skill"
    }
}

fn remove_skill(path: &Path, image: &Image) -> Result<(), DbError> {
    files::remove(path, image)?;
    files::remove_managed_skill_dir(path)
}

fn report_stash(row: &mut Value, kind: &str, path: &std::path::Path) {
    match files::leftover_stash(path) {
        Ok(Some(stash)) => row[format!("{kind}_stash")] = json!(stash),
        Ok(None) => {}
        Err(error) => row[format!("{kind}_stash_error")] = error.message.into(),
    }
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn human_status(rows: &Value) -> String {
    let mut output = String::new();
    for agent in Agent::ALL {
        let row = &rows[agent.name()];
        let string = |key: &str| escape_metadata(row[key].as_str().unwrap_or("unknown"));
        output.push_str(&format!("{}: skill {}", agent.name(), string("skill")));
        if let Some(hook) = row["hook"].as_str() {
            output.push_str(&format!(", hook {}", hook.replace('_', " ")));
        }
        output.push('\n');
        for key in ["skill_error", "skill_fix"] {
            if row.get(key).is_some() {
                output.push_str(&format!("  {}\n", string(key)));
            }
        }
        if let Some(other) = row["skill_shared_with"].as_str() {
            output.push_str(&format!(
                "  shared with {} at {}\n",
                escape_metadata(other),
                string("skill_path")
            ));
        }
        if let Some(legacy) = row["legacy_skill"].as_object() {
            let state = legacy["state"].as_str().unwrap_or("unknown");
            let path = legacy["path"].as_str().unwrap_or("unknown");
            output.push_str(&format!(
                "  {} {state} at {}\n",
                legacy_label(agent),
                escape_metadata(path)
            ));
            if let Some(error) = legacy.get("error").and_then(Value::as_str) {
                output.push_str(&format!("  {}\n", escape_metadata(error)));
            }
        }
        for (kind, label) in [("skill", "skill"), ("legacy_skill", legacy_label(agent))] {
            if let Some(path) = row[format!("{kind}_stash")].as_str() {
                output.push_str(&format!(
                    "  {label} staging directory at {} may belong to an in-progress zynk edit; do not remove it while an edit is running\n",
                    escape_metadata(path)
                ));
            } else if let Some(message) = row[format!("{kind}_stash_error")].as_str() {
                output.push_str(&format!(
                    "  {label} staging check: {}\n",
                    escape_metadata(message)
                ));
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTempDir;
    use files::tests::{inject_write_race, WriteRace};
    use std::fs;

    fn assets<'a>(temp: &TestTempDir, locations: &'a Locations) -> Assets<'a> {
        Assets {
            locations,
            home: temp.path().into(),
            profiles: std::array::from_fn(|_| None),
            binary: "'/owned/zynk'".into(),
            stub: "fixture".into(),
        }
    }

    fn locations(temp: &TestTempDir) -> Locations {
        Locations {
            config: temp.path().join("config.toml"),
            state: temp.path().join("state"),
            socket: Ok(temp.path().join("zynk.sock")),
        }
    }

    fn existing_skill(assets: &Assets<'_>) -> PathBuf {
        let path = assets.skill(Agent::Codex);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, skill_stub("'/old/zynk'")).unwrap();
        path
    }

    fn stash(path: &std::path::Path) -> PathBuf {
        fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|entry| {
                entry
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(".zynk-integration-")
            })
            .unwrap()
    }

    #[test]
    fn g3d_d6_new_skill_never_clobbers_a_concurrent_creation() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        inject_write_race(WriteRace::NewFile);
        let error = assets
            .change(&Action::Install {
                agent: Agent::Codex,
                skill_only: true,
            })
            .unwrap_err();
        assert_eq!(error.code, "integration_conflict");
        assert_eq!(
            fs::read(assets.skill(Agent::Codex)).unwrap(),
            b"new concurrent image"
        );
    }

    #[test]
    fn g3d_d6_skill_deleted_after_compare_stays_deleted() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        let path = existing_skill(&assets);
        inject_write_race(WriteRace::Deleted);
        let error = assets
            .change(&Action::Install {
                agent: Agent::Codex,
                skill_only: true,
            })
            .unwrap_err();
        assert_eq!(error.code, "integration_conflict");
        assert!(!path.exists());
    }

    #[test]
    fn g3d_d6_preserved_exchange_names_both_images_without_claiming_no_change() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        let path = existing_skill(&assets);
        inject_write_race(WriteRace::Preserve);
        let error = assets
            .change(&Action::Install {
                agent: Agent::Codex,
                skill_only: true,
            })
            .unwrap_err();
        assert_eq!(error.code, "integration_conflict");
        assert_eq!(fs::read(&path).unwrap(), b"second concurrent image");
        let stash = stash(&path);
        let held = fs::read_dir(&stash)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(fs::read(&held).unwrap(), b"first concurrent image");
        assert!(error.message.contains(held.to_str().unwrap()));
        assert!(!error.message.contains("was not changed"));
    }

    #[test]
    fn g3d_d6_committed_exchange_reports_cleanup_failure_as_changed() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        let path = existing_skill(&assets);
        inject_write_race(WriteRace::Cleanup);
        let error = assets
            .change(&Action::Install {
                agent: Agent::Codex,
                skill_only: true,
            })
            .unwrap_err();
        assert_eq!(error.code, "integration_io");
        assert_eq!(fs::read(&path).unwrap(), assets.stub.as_bytes());
        assert!(error.message.contains("updated"));
        assert!(error.message.contains("cleanup failed"));
        assert!(error.message.contains(stash(&path).to_str().unwrap()));
        assert!(!error.message.contains("was not changed"));
    }

    #[test]
    fn g3e_e6_unmapped_ancestor_reports_unknown_without_editing_the_profile() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        let path = existing_skill(&assets);
        let before = fs::read(&path).unwrap();
        files::tests::unmapped_ancestor(Some(temp.path()));
        let rows = assets.status(false);
        let refused = assets.change(&Action::Install {
            agent: Agent::Codex,
            skill_only: true,
        });
        files::tests::unmapped_ancestor(None);
        assert_eq!(rows["codex"]["hook"], "not_required");
        assert_eq!(rows["codex"]["skill"], "unknown");
        assert!(human_status(&rows).contains("custody"));
        assert!(rows["codex"].get("hook_fix").is_none());
        assert!(refused.unwrap_err().message.contains("custody"));
        assert_eq!(fs::read(path).unwrap(), before);
        assert!(!locations.state.exists());
    }

    #[test]
    fn g3d_d8_status_reports_a_leftover_removal_stash_without_touching_it() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        let hook = existing_skill(&assets);
        let holder = hook.parent().unwrap().join(".zynk-integration-owned");
        fs::create_dir(&holder).unwrap();
        let displaced = holder.join("displaced");
        fs::rename(hook, &displaced).unwrap();
        let rows = assets.status(false);
        assert_eq!(rows["codex"]["skill_stash"], json!(holder));
        let human = human_status(&rows);
        assert!(human.contains(holder.to_str().unwrap()));
        assert!(human.contains("may belong to an in-progress zynk edit"));
        assert!(human.contains("do not remove it"));
        assert_eq!(
            fs::read(displaced).unwrap(),
            skill_stub("'/old/zynk'").as_bytes()
        );
    }
}
