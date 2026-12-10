use super::execution::{load_config, Locations};
use crate::{core::header::escape_metadata, store::db::DbError};
use files::{conflict, Image};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

mod files;

const HOOK: &str = "__internal codex-session-start";
const TRUST_FIX: &str = "Open Codex /hooks, approve the zynk-v4 entry, then start a new session.";

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Agent {
    Claude,
    Codex,
    Pi,
}

impl Agent {
    const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Pi];

    pub(super) fn parse(value: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|agent| agent.name() == value)
            .ok_or_else(|| "agent must be claude, codex or pi".into())
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    fn skill_dir(self) -> &'static str {
        match self {
            Self::Claude => ".claude/skills",
            Self::Codex => ".agents/skills",
            Self::Pi => ".pi/agent/skills",
        }
    }

    fn profile_env(self) -> &'static str {
        match self {
            Self::Claude => "CLAUDE_CONFIG_DIR",
            Self::Codex => "CODEX_HOME",
            Self::Pi => "PI_CODING_AGENT_DIR",
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Action {
    Install { agent: Agent, skill_only: bool },
    Uninstall { agent: Agent },
    Status { json: bool, skill_only: bool },
}

impl Action {
    pub(super) fn command(&self) -> &'static str {
        match self {
            Self::Install {
                skill_only: true, ..
            } => "zynk skill install",
            Self::Install { .. } => "zynk integration install",
            Self::Uninstall { .. } => "zynk integration uninstall",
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
        "---\nname: zynk-v4\ndescription: Send, reply to, and read Zynk v4 messages.\n---\n\n\
         Run the installed binary's guide:\n\n```sh\n{binary} --skill\n```\n"
    )
}

fn invocation() -> Result<String, DbError> {
    let binary = std::env::current_exe()
        .map_err(|error| DbError::new("integration_io", format!("current executable: {error}")))?;
    quoted(&binary)
}

pub(super) fn guide() -> Result<String, DbError> {
    let binary = invocation()?;
    Ok(format!(
        "# Zynk v4 message guide ({})\n\n\
         Use {binary} wherever `zynk` appears below, not a v3 binary on PATH.\n\
         For a non-default installation use the v4 service's configured namespace.\n\n\
         - `zynk who` lists current Rex message targets; `zynk whoami` proves your sender.\n\
         - `zynk send TARGET [--type TYPE] [--trace ID] -- TEXT` starts or continues a conversation.\n\
         - `zynk reply TARGET [--type TYPE] -- TEXT` replies in that conversation.\n\
         - `zynk inbox`, `zynk thread ID` and `zynk trace ID` read history.\n\
         - A blocked target needs its operator to answer the dialog. Ordinary sends refuse without typing.\n\
         - For `delivery_unknown`, keep the request ID and reconcile with `--retry-request ID`.\n\
         - On Linux and macOS, run Codex without its shared daemon: `codex --no-daemon` for this session, or `daemon_auto_start = false` in the `[features]` table. Approve the zynk-v4 SessionStart entry in `/hooks` and start a new session.\n\
         - Codex needs an approval policy that permits on-request approval for local zynk access: Unix socket on Linux, Mach lookup on macOS. Approve the specific command once, or use a saved approval limited to the exact zynk command prefix. Keep the sandbox enabled.\n\
         - Use Rex for terminal/session management. This binary cannot reach v3 panes.\n",
        env!("CARGO_PKG_VERSION")
    ))
}

pub(super) struct Assets<'a> {
    locations: &'a Locations,
    home: PathBuf,
    profiles: [Option<PathBuf>; 3],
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
        let mut profiles = [None, None, None];
        for agent in Agent::ALL {
            if let Some(value) =
                std::env::var_os(agent.profile_env()).filter(|value| !value.is_empty())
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
            .map_or_else(
                || self.home.join(agent.skill_dir()),
                |base| base.join("skills"),
            )
            .join("zynk-v4/SKILL.md")
    }

    fn hooks(&self) -> PathBuf {
        self.profiles[Agent::Codex as usize].as_ref().map_or_else(
            || self.home.join(".codex/hooks.json"),
            |base| base.join("hooks.json"),
        )
    }

    fn hook(&self) -> Result<Value, DbError> {
        let socket = self
            .locations
            .socket
            .as_ref()
            .map_err(|error| conflict(error.clone()))?;
        let instance = load_config(self.locations)?.instance;
        Ok(json!({"hooks": [{
            "type": "command",
            "command": format!("{} {HOOK} {} {} >/dev/null 2>&1 || :",
                self.binary, quoted(socket)?, shell_word(&instance)),
            "timeout": 10
        }]}))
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

    fn classify_hook(&self, actual: &Value, expected: &Value) -> &'static str {
        if actual == expected {
            return "installed";
        }
        let Some((_, args)) = actual
            .pointer("/hooks/0/command")
            .and_then(Value::as_str)
            .and_then(quoted_binary)
        else {
            return "modified";
        };
        let mut rewritten = actual.clone();
        rewritten["hooks"][0]["command"] = format!("{}{args}", self.binary).into();
        if &rewritten == expected {
            "stale"
        } else {
            "modified"
        }
    }

    fn hook_state(&self) -> Result<(&'static str, bool), DbError> {
        let Some(file) = files::read(&self.hooks())? else {
            return Ok(("missing", true));
        };
        let Ok(config) = parse_hooks(Some(&file)) else {
            return Ok(("modified", false));
        };
        let Ok(current) = groups(&config) else {
            return Ok(("modified", false));
        };
        let Ok(group) = managed_group(current) else {
            return Ok(("modified", false));
        };
        let Some((index, installed)) = group else {
            return Ok(("missing", true));
        };
        Ok((
            self.classify_hook(installed, &self.hook()?),
            index + 1 == current.len(),
        ))
    }

    pub(super) fn status(&self, skill_only: bool) -> Value {
        let mut rows = serde_json::Map::new();
        for agent in Agent::ALL {
            let path = self.skill(agent);
            let existing = files::read(&path);
            let skill = existing
                .as_ref()
                .map_or("unknown", |image| self.skill_state(image.as_ref()));
            let mut row = json!({"skill":skill,"skill_path":path});
            if let Err(error) = existing {
                row["skill_error"] = error.message.into();
            } else if skill == "installed" {
                row["skill_sha256"] = hash(self.stub.as_bytes()).into();
            } else if skill == "modified" {
                row["skill_fix"] = "Review the modified zynk-v4 skill file and move it aside manually before installing; zynk will not overwrite it.".into();
            } else {
                row["skill_fix"] = format!("{} skill install {}", self.binary, agent.name()).into();
            }
            report_stash(&mut row, "skill", &path);
            if !skill_only {
                if matches!(agent, Agent::Codex) {
                    let (hook, movable) = self.hook_state().unwrap_or_else(|error| {
                        row["hook_error"] = error.message.into();
                        ("unknown", false)
                    });
                    row["hook"] = hook.into();
                    row["hook_path"] = json!(self.hooks());
                    report_stash(&mut row, "hook", &self.hooks());
                    row["trust"] = "unknown".into();
                    row["trust_fix"] = TRUST_FIX.into();
                    if hook == "modified" || (hook == "stale" && !movable) {
                        row["hook_fix"] = "Review the zynk-v4 SessionStart group in hooks.json; leave other groups and trust indices intact. Resolve the local edit or later group manually before using integration install.".into();
                    } else if matches!(hook, "missing" | "stale") {
                        row["hook_fix"] =
                            format!("{} integration install codex", self.binary).into();
                    }
                } else {
                    row["hook"] = "not_required".into();
                }
            }
            rows.insert(agent.name().into(), row);
        }
        Value::Object(rows)
    }

    pub(super) fn change(&self, action: &Action) -> Result<Value, DbError> {
        let (agent, install, edit_hook) = match *action {
            Action::Install { agent, skill_only } => (agent, true, !skill_only),
            Action::Uninstall { agent } => (agent, false, true),
            Action::Status { .. } => return Err(conflict("status does not edit integrations")),
        };
        if self.locations.state.to_str().is_none() {
            return Err(conflict(
                "ZYNK_V4_STATE or XDG_STATE_HOME must resolve to a UTF-8 path before editing integrations",
            ));
        }
        let path = self.skill(agent);
        let file = files::read(&path)?;
        let skill = self.skill_state(file.as_ref());
        if skill == "modified" {
            return Err(conflict(format!(
                "{} has local changes; left alone",
                path.display()
            )));
        }
        let hook_change = if matches!(agent, Agent::Codex) && edit_hook {
            self.change_hook(install)?
        } else {
            None
        };
        let skill_change = match (install, file.as_ref(), skill) {
            (true, previous, "missing" | "stale") => {
                files::write(&path, previous, self.stub.as_bytes())
            }
            (false, Some(file), _) => {
                files::remove(&path, file).and_then(|()| files::remove_managed_skill_dir(&path))
            }
            _ => Ok(()),
        };
        skill_change.map_err(|error| match &hook_change {
            Some(change)=>DbError::new(error.code,format!("partial integration edit: Codex hook change committed ({change}); skill step failed: {}",error.message)),
            None=>error,
        })?;
        let mut result = json!({
            "result": "ok", "command": action.command(), "agent": agent.name(),
            "skill": if install {"installed"} else {"missing"}, "skill_path": path,
        });
        if let Some(change) = hook_change {
            result["hook_change"] = change;
        }
        if install && edit_hook && matches!(agent, Agent::Codex) {
            result["next"] = TRUST_FIX.into();
        }
        Ok(result)
    }

    fn change_hook(&self, install: bool) -> Result<Option<Value>, DbError> {
        let path = self.hooks();
        let before = files::read(&path)?;
        let mut config = parse_hooks(before.as_ref())?;
        if before
            .as_ref()
            .is_some_and(|image| !lossless_normalization(&image.bytes, &config))
        {
            return Err(conflict("hooks.json has duplicate keys or numeric spelling that cannot be preserved; reconcile it manually before editing"));
        }
        let current = groups(&config)?;
        let mut updated = current.to_vec();
        if let Some((index, installed)) = managed_group(current)? {
            let expected = self.hook()?;
            let state = self.classify_hook(installed, &expected);
            if state == "installed" && install {
                return Ok(None);
            }
            if state == "modified" {
                return Err(conflict(
                    "the managed Codex SessionStart group was modified; left alone",
                ));
            }
            if index + 1 != current.len() {
                return Err(conflict("a later Codex SessionStart group exists; removing or replacing ours is a positional trust conflict"));
            }
            if install {
                updated[index] = expected;
            } else {
                updated.remove(index);
            }
        } else if install {
            updated.push(self.hook()?);
        } else {
            return Ok(None);
        }
        if updated.is_empty() {
            if let Some(hooks) = config.get_mut("hooks").and_then(Value::as_object_mut) {
                hooks.remove("SessionStart");
            }
        } else {
            config["hooks"]["SessionStart"] = Value::Array(updated);
        }
        let mut next = serde_json::to_vec_pretty(&config)
            .map_err(|error| conflict(format!("cannot encode hooks.json: {error}")))?;
        next.push(b'\n');
        let backup = before
            .as_ref()
            .map(|image| files::backup(&self.locations.state, &image.bytes))
            .transpose()?;
        files::write(&path, before.as_ref(), &next).map_err(|error| {
            if let Some(backup) = &backup {
                DbError::new(
                    error.code,
                    format!("{}; backup kept at {}", error.message, backup.display()),
                )
            } else {
                error
            }
        })?;
        Ok(Some(json!({
            "path": path,
            "backup": backup,
            "before_sha256": before.as_ref().map(|image| hash(&image.bytes)),
            "after_sha256": hash(&next),
            "json_format": "normalized",
        })))
    }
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

fn parse_hooks(image: Option<&Image>) -> Result<Value, DbError> {
    let value = match image {
        Some(file) => serde_json::from_slice(&file.bytes)
            .map_err(|error| conflict(format!("cannot parse Codex hooks.json: {error}")))?,
        None => json!({"hooks": {}}),
    };
    if !value.is_object() || value.get("hooks").is_some_and(|hooks| !hooks.is_object()) {
        return Err(conflict(
            "Codex hooks.json needs an object and an object-valued hooks field",
        ));
    }
    Ok(value)
}

fn lossless_normalization(bytes: &[u8], parsed: &Value) -> bool {
    fn key_count(value: &Value) -> usize {
        match value {
            Value::Object(map) => map.len() + map.values().map(key_count).sum::<usize>(),
            Value::Array(items) => items.iter().map(key_count).sum(),
            _ => 0,
        }
    }
    // serde_json has already validated the grammar. Inspect only the scalar
    // spellings and key count its Value representation could have lost.
    let mut cursor = 0;
    let mut keys = 0;
    while let Some(&byte) = bytes.get(cursor) {
        cursor += 1;
        match byte {
            b'"' => {
                while let Some(&next) = bytes.get(cursor) {
                    cursor += 1;
                    match next {
                        b'"' => break,
                        b'\\' => cursor += 1,
                        _ => {}
                    }
                }
            }
            b':' => keys += 1,
            b'-' | b'0'..=b'9' => {
                let start = cursor - 1;
                while bytes.get(cursor).is_some_and(|byte| {
                    matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
                }) {
                    cursor += 1;
                }
                let spelling = &bytes[start..cursor];
                if !serde_json::from_slice::<serde_json::Number>(spelling)
                    .is_ok_and(|number| number.to_string().as_bytes() == spelling)
                {
                    return false;
                }
            }
            _ => {}
        }
    }
    keys == key_count(parsed)
}

fn groups(config: &Value) -> Result<&[Value], DbError> {
    match config.pointer("/hooks/SessionStart") {
        Some(Value::Array(groups)) => Ok(groups),
        None => Ok(&[]),
        _ => Err(conflict(
            "Codex SessionStart must be an array; left unchanged",
        )),
    }
}

fn managed_group(groups: &[Value]) -> Result<Option<(usize, &Value)>, DbError> {
    let mut matches = groups.iter().enumerate().filter(|(_, group)| {
        group["hooks"].as_array().is_some_and(|hooks| {
            hooks.iter().any(|hook| {
                hook["command"]
                    .as_str()
                    .is_some_and(|command| command.contains(HOOK))
            })
        })
    });
    let group = matches.next();
    if matches.next().is_some() {
        return Err(conflict(
            "multiple managed Codex SessionStart groups; left unchanged",
        ));
    }
    Ok(group)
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
        if row.get("trust").is_some() {
            output.push_str(&format!(", trust {}", string("trust")));
        }
        output.push('\n');
        for key in [
            "skill_error",
            "hook_error",
            "skill_fix",
            "hook_fix",
            "trust_fix",
        ] {
            if row.get(key).is_some() {
                output.push_str(&format!("  {}\n", string(key)));
            }
        }
        for kind in ["skill", "hook"] {
            if let Some(path) = row[format!("{kind}_stash")].as_str() {
                output.push_str(&format!(
                    "  {kind} staging directory at {} may belong to an in-progress zynk edit; do not remove it while an edit is running\n",
                    escape_metadata(path)
                ));
            } else if let Some(message) = row[format!("{kind}_stash_error")].as_str() {
                output.push_str(&format!(
                    "  {kind} staging check: {}\n",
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
            profiles: [None, None, None],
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

    fn existing_hook(assets: &Assets<'_>) -> PathBuf {
        let path = assets.hooks();
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{\"hooks\":{},\"keep\":true}").unwrap();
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
    fn g3d_d6_new_hook_never_clobbers_a_concurrent_creation() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        inject_write_race(WriteRace::NewFile);
        let error = assets.change_hook(true).unwrap_err();
        assert_eq!(error.code, "integration_conflict");
        assert_eq!(fs::read(assets.hooks()).unwrap(), b"new concurrent image");
    }

    #[test]
    fn g3d_d6_deleted_after_compare_stays_deleted_and_backup_is_reported() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        let path = existing_hook(&assets);
        inject_write_race(WriteRace::Deleted);
        let error = assets.change_hook(true).unwrap_err();
        assert_eq!(error.code, "integration_conflict");
        assert!(error.message.contains("backup kept at"));
        assert!(!path.exists());
    }

    #[test]
    fn g3d_d6_preserved_exchange_names_both_images_without_claiming_no_change() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        let path = existing_hook(&assets);
        inject_write_race(WriteRace::Preserve);
        let error = assets.change_hook(true).unwrap_err();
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
        assert!(error.message.contains("backup kept at"));
        assert!(error.message.contains(held.to_str().unwrap()));
        assert!(!error.message.contains("was not changed"));
    }

    #[test]
    fn g3d_d6_committed_exchange_reports_cleanup_failure_as_changed() {
        let temp = TestTempDir::new();
        let locations = locations(&temp);
        let assets = assets(&temp, &locations);
        let path = existing_hook(&assets);
        inject_write_race(WriteRace::Cleanup);
        let error = assets.change_hook(true).unwrap_err();
        assert_eq!(error.code, "integration_io");
        assert!(fs::read_to_string(&path).unwrap().contains(HOOK));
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
        let path = existing_hook(&assets);
        let before = fs::read(&path).unwrap();
        files::tests::unmapped_ancestor(Some(temp.path()));
        let rows = assets.status(false);
        let refused = assets.change_hook(true);
        files::tests::unmapped_ancestor(None);
        assert_eq!(rows["codex"]["hook"], "unknown");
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
        let hook = existing_hook(&assets);
        let holder = hook.parent().unwrap().join(".zynk-integration-owned");
        fs::create_dir(&holder).unwrap();
        let displaced = holder.join("displaced");
        fs::rename(hook, &displaced).unwrap();
        let rows = assets.status(false);
        assert_eq!(rows["codex"]["hook_stash"], json!(holder));
        let human = human_status(&rows);
        assert!(human.contains(holder.to_str().unwrap()));
        assert!(human.contains("may belong to an in-progress zynk edit"));
        assert!(human.contains("do not remove it"));
        assert_eq!(
            fs::read(displaced).unwrap(),
            b"{\"hooks\":{},\"keep\":true}"
        );
    }
}
